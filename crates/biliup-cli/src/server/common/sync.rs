use crate::server::common::downloaded::HookFile;
use crate::server::common::upload::{
    UploadContext, aid_from_submit, build_studio, complete_byte_stream, edit_to_bilibili,
    execute_postprocessor, initialize_upload_context, submit_to_bilibili, upload_byte_stream_parts,
    upload_single_file,
};
use crate::server::common::upload_observation::{FileObservation, TaskObservation};
use crate::server::common::util::Recorder;
use crate::server::core::downloader::sync_downloader::{
    PumpResult, SyncDownloader, align_file_size,
};
use crate::server::core::downloader::{DanmakuClient, DownloadConfig, DownloadStatus};
use crate::server::core::slots::{Slot, Slots};
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::context::{Context, Stage, WorkerStatus};
use crate::server::infrastructure::models::upload_streamer::UploadStreamer;
use crate::server::workbench::recorder::{ClosedSegment, RecorderHandle};
use async_trait::async_trait;
use biliup::bilibili::{BiliBili, Studio, Video};
use biliup::uploader::line::{StreamParcel, UploadedStream};
use bytes::Bytes;
use error_stack::ResultExt;
use futures::StreamExt;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const MIN_MEDIA_BYTES: u64 = 100;
const MAX_EMPTY_RETRIES: u32 = 5;
const STREAM_QUEUE_CAPACITY: usize = 6;
const MAX_UNCOMMITTED_SEGMENTS: usize = 2;

/// 解析非空的 `sync_save_dir` 配置路径。
pub(crate) fn resolve_sync_save_dir(sync_save_dir: Option<&str>) -> Option<PathBuf> {
    sync_save_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// 判定当前下载任务是否应当落盘录制 `.xml` 弹幕。
///
/// 零落盘边录边传（`sync_save_dir` 为空）不保存本地视频副本以供烧录或后处理，
/// 若启动弹幕写盘会在当前工作目录残留未滚动的孤儿 `.xml` 文件，因此仅在显式配置
/// `sync_save_dir` 且目录可用时启用弹幕落盘。
pub(crate) fn should_record_danmaku(
    is_sync: bool,
    sync_save_dir: Option<&Path>,
    output_dir: &Path,
) -> bool {
    if is_sync {
        sync_save_dir.is_some_and(Path::is_dir)
    } else {
        output_dir.is_dir()
    }
}

async fn acquire_sync_upload_slot(
    slots: Option<&Arc<Slots>>,
    token: &CancellationToken,
) -> Result<Option<Slot>, ()> {
    if token.is_cancelled() {
        return Err(());
    }
    let Some(slots) = slots else {
        return Ok(None);
    };
    tokio::select! {
        biased;
        _ = token.cancelled() => Err(()),
        slot = slots.acquire() => Ok(Some(slot)),
    }
}

struct UploadedStreamInfo<U> {
    pub inner: U,
    pub uploaded_size: u64,
    pub declared_size: u64,
}

#[async_trait]
trait SyncUploadBackend: Clone + Send + Sync + 'static {
    type Parcel: Send + 'static;
    type Uploaded: Send + 'static;

    async fn pre_upload_stream(
        &self,
        file_name: &str,
        total_size: u64,
    ) -> AppResult<(Self::Parcel, usize)>;

    async fn upload_stream_parts(
        &self,
        parcel: Self::Parcel,
        rx: async_channel::Receiver<Bytes>,
        observation: Option<FileObservation>,
    ) -> AppResult<UploadedStreamInfo<Self::Uploaded>>;

    async fn complete_stream(
        &self,
        uploaded: Self::Uploaded,
        observation: Option<&FileObservation>,
    ) -> AppResult<Video>;

    async fn upload_local_file(&self, path: &Path) -> AppResult<Video>;
}

#[async_trait]
impl SyncUploadBackend for UploadContext {
    type Parcel = StreamParcel;
    type Uploaded = UploadedStream;

    async fn pre_upload_stream(
        &self,
        file_name: &str,
        total_size: u64,
    ) -> AppResult<(Self::Parcel, usize)> {
        let parcel = self
            .line
            .pre_upload_stream(&self.bilibili, file_name, total_size)
            .await
            .change_context(AppError::Unknown)?;
        let chunk_size = parcel.chunk_size();
        Ok((parcel, chunk_size))
    }

    async fn upload_stream_parts(
        &self,
        parcel: Self::Parcel,
        rx: async_channel::Receiver<Bytes>,
        observation: Option<FileObservation>,
    ) -> AppResult<UploadedStreamInfo<Self::Uploaded>> {
        let Ok(first) = rx.recv().await else {
            return Err(AppError::Custom("流式上传未产生分块".into()).into());
        };
        let first_len = first.len();
        let stream = futures::stream::once(async move { Ok((first, first_len)) }).chain(rx.map(
            |chunk: Bytes| {
                let len = chunk.len();
                Ok((chunk, len))
            },
        ));
        let uploaded = upload_byte_stream_parts(self, parcel, stream, observation).await?;
        Ok(UploadedStreamInfo {
            uploaded_size: uploaded.uploaded_size(),
            declared_size: uploaded.declared_size(),
            inner: uploaded,
        })
    }

    async fn complete_stream(
        &self,
        uploaded: Self::Uploaded,
        observation: Option<&FileObservation>,
    ) -> AppResult<Video> {
        complete_byte_stream(uploaded, observation).await
    }

    async fn upload_local_file(&self, path: &Path) -> AppResult<Video> {
        upload_single_file(path, self).await
    }
}

#[derive(Default)]
pub(crate) struct SyncSession {
    studio: Option<Studio>,
    videos: Vec<Video>,
    files: Vec<Option<PathBuf>>,
    danmaku_files: Vec<Option<PathBuf>>,
    confirmed_parts: usize,
    cleaned_parts: usize,
    first_submit_uncertain: bool,
    postprocess_files: Vec<HookFile>,
    recorder: Option<RecorderHandle>,
}

impl SyncSession {
    pub(crate) fn committed_parts(&self) -> usize {
        self.confirmed_parts
    }

    /// 把分段记进切片工作台的场次时间轴。
    pub(crate) fn set_recorder(&mut self, recorder: RecorderHandle) {
        self.recorder = Some(recorder);
    }
}

impl Drop for SyncSession {
    /// 外层放弃重试后会话随任务销毁；已入列但没确认投稿的分段文件必须留下线索，
    /// 否则用户只会看到稿件少了几 P，却找不到录好的视频在哪。
    fn drop(&mut self) {
        let unconfirmed: Vec<String> = self.files[self.cleaned_parts.min(self.files.len())..]
            .iter()
            .flatten()
            .map(|file| file.display().to_string())
            .collect();
        if !unconfirmed.is_empty() {
            warn!(
                aid = self.studio.as_ref().and_then(|studio| studio.aid),
                files = ?unconfirmed,
                "边录边传会话结束时仍有分段未确认投稿，文件已保留，可手动补传"
            );
        }
    }
}

struct PendingSegment<U = UploadedStream> {
    seq: u64,
    file: Option<PathBuf>,
    danmaku: Option<PathBuf>,
    pump: PumpResult,
    upload: JoinHandle<AppResult<UploadedStreamInfo<U>>>,
    observation: Option<FileObservation>,
}

struct ReadySegment {
    seq: u64,
    file: Option<PathBuf>,
    danmaku: Option<PathBuf>,
    video: Video,
}

pub(crate) async fn run_sync_pipeline(
    downloader: &SyncDownloader,
    token: CancellationToken,
    ctx: &Context,
    download_config: DownloadConfig,
    danmaku_client: Option<Arc<dyn DanmakuClient + Send + Sync>>,
    session: Arc<Mutex<SyncSession>>,
) -> AppResult<DownloadStatus> {
    let Some(upload_config) = ctx.upload_config().clone() else {
        return Err(AppError::Custom("边录边传需要先为主播设定上传模板".into()).into());
    };
    if upload_config.is_noop_uploader() {
        return Err(AppError::Custom("边录边传不支持 Noop 上传器".into()).into());
    }
    let ffmpeg = crate::tools::ffmpeg_status().await;
    if !ffmpeg.available {
        let reason = ffmpeg.error.unwrap_or_else(|| "找不到 FFmpeg".into());
        return Err(AppError::Custom(format!(
            "边录边传需要 FFmpeg，当前不可用：{reason}；请改用内置 Mesio 下载器"
        ))
        .into());
    }

    let guard = crate::server::common::upload::observe_context(ctx, "sync", "sync", false);
    if let Some(guard) = &guard {
        guard.observation().phase("waiting_slot");
    }
    ctx.change_status(Stage::Upload, WorkerStatus::Pending)
        .await;
    let _upload_slot = match acquire_sync_upload_slot(ctx.upload_slots(), &token).await {
        Ok(slot) => slot,
        Err(()) => {
            ctx.change_status(Stage::Upload, WorkerStatus::Idle).await;
            if let Some(guard) = guard {
                guard.finish("cancelled", None, None);
            }
            return Ok(DownloadStatus::StreamEnded);
        }
    };
    if let Some(guard) = &guard {
        guard.observation().phase("initializing");
    }
    let result = if let Some(guard) = &guard {
        guard
            .scope(run_inner(
                downloader,
                token,
                ctx,
                download_config,
                &upload_config,
                danmaku_client,
                session,
            ))
            .await
    } else {
        run_inner(
            downloader,
            token,
            ctx,
            download_config,
            &upload_config,
            danmaku_client,
            session,
        )
        .await
    };
    ctx.change_status(Stage::Upload, WorkerStatus::Idle).await;
    if let Some(guard) = guard {
        let telemetry_result = result
            .as_ref()
            .map(|_| ())
            .map_err(|error| format!("{error:#}"));
        guard.finish_result(&telemetry_result);
    }
    result
}

async fn run_inner(
    downloader: &SyncDownloader,
    token: CancellationToken,
    ctx: &Context,
    download_config: DownloadConfig,
    upload_config: &UploadStreamer,
    danmaku_client: Option<Arc<dyn DanmakuClient + Send + Sync>>,
    session: Arc<Mutex<SyncSession>>,
) -> AppResult<DownloadStatus> {
    let result = super::webhook::on_failure(
        ctx,
        run_upload_session(
            downloader,
            token,
            ctx,
            download_config,
            upload_config,
            danmaku_client,
            session.clone(),
        )
        .await,
    )
    .await;
    let publication = {
        let state = session.lock().await;
        state.studio.as_ref().and_then(|s| s.aid).map(|aid| {
            (
                aid,
                state
                    .files
                    .iter()
                    .take(state.confirmed_parts)
                    .enumerate()
                    .filter_map(|(i, p)| p.clone().map(|p| (p, Some(i as i64 + 1))))
                    .collect::<Vec<_>>(),
            )
        })
    };
    if let Some((aid, parts)) = publication {
        super::upload::remember_parts(ctx, &format!("av{aid}"), parts.iter().map(|(p, i)| (p, *i)))
            .await;
    }
    let result = result?;
    // Keep the paths available for a subsequent attempt if the callback fails.
    let files = session.lock().await.postprocess_files.clone();
    if !super::downloaded::configured(ctx) {
        let paths = files.iter().flat_map(HookFile::paths).collect();
        postprocess_saved_copies(paths, ctx).await?;
        session.lock().await.postprocess_files.clear();
    }
    Ok(result)
}

/// Streaming submission has already happened; its session hook runs once when
/// recording ends, before postprocessing any explicitly saved local files.
pub(crate) async fn finish_downloaded_session(
    session: &Arc<Mutex<SyncSession>>,
    ctx: &Context,
) -> AppResult<()> {
    if !super::downloaded::configured(ctx) {
        return Ok(());
    }
    let files = session.lock().await.postprocess_files.clone();
    let files = super::downloaded::run(files, ctx).await?;
    postprocess_saved_copies(files.iter().flat_map(HookFile::paths).collect(), ctx).await?;
    session.lock().await.postprocess_files.clear();
    Ok(())
}

// sync_save_dir explicitly requests a copy. Only a user-configured postprocessor
// may remove it; ordinary file uploads still have their original default rm.
pub(super) async fn postprocess_saved_copies(paths: Vec<PathBuf>, ctx: &Context) -> AppResult<()> {
    if ctx.live_streamer().postprocessor.is_none() {
        Ok(())
    } else {
        execute_postprocessor(paths, ctx).await
    }
}

async fn run_upload_session(
    downloader: &SyncDownloader,
    token: CancellationToken,
    ctx: &Context,
    download_config: DownloadConfig,
    upload_config: &UploadStreamer,
    danmaku_client: Option<Arc<dyn DanmakuClient + Send + Sync>>,
    session: Arc<Mutex<SyncSession>>,
) -> AppResult<DownloadStatus> {
    let upload_ctx =
        initialize_upload_context(&ctx.config(), ctx.stateless_client(), upload_config).await?;
    let total_size = align_file_size(download_config.file_size);
    info!(max_file_size_mb = total_size / 1024 / 1024, "启动边录边传");

    let mut recorder = ctx.recorder(ctx.streamer_info().clone());
    recorder.filename_prefix = upload_config.title.clone();
    let prefix = download_config.recorder.generate_filename("mkv");
    let save_dir = resolve_sync_save_dir(ctx.config().sync_save_dir.as_deref());
    let mut pending = VecDeque::new();
    let mut ready = BTreeMap::new();

    // 上一轮若 edit 失败，先用同一份有序 videos 快照重试，不能先录新段。
    commit_unconfirmed(
        &session,
        &upload_ctx.bilibili,
        upload_config,
        ctx.config().submit_api.as_deref(),
        &recorder,
    )
    .await?;

    let result = run_loop(
        downloader,
        &token,
        ctx,
        &download_config,
        upload_config,
        &upload_ctx,
        danmaku_client.as_deref(),
        &recorder,
        &prefix,
        save_dir.as_ref(),
        total_size,
        &session,
        &mut pending,
        &mut ready,
    )
    .await;

    let _ = downloader.stop().await;
    // 正常结束（含取消）时 run_loop 已排空队列；这里只处理出错后残留的分段。
    abandon_pending(&mut pending, &mut ready).await;

    result
}

#[allow(clippy::too_many_arguments)]
async fn run_loop(
    downloader: &SyncDownloader,
    token: &CancellationToken,
    ctx: &Context,
    download_config: &DownloadConfig,
    upload_config: &UploadStreamer,
    upload_ctx: &UploadContext,
    danmaku_client: Option<&(dyn DanmakuClient + Send + Sync)>,
    recorder: &Recorder,
    prefix: &str,
    save_dir: Option<&PathBuf>,
    total_size: u64,
    session: &Arc<Mutex<SyncSession>>,
    pending: &mut VecDeque<PendingSegment>,
    ready: &mut BTreeMap<u64, ReadySegment>,
) -> AppResult<DownloadStatus> {
    // 录制阶段出错也要先把已录分段的上传/投稿收尾，再向上报告错误；
    // 否则一次 preupload 失败就会连带丢掉前面正在上传的分段。
    let recorded = record_segments(
        downloader,
        token,
        ctx,
        download_config,
        upload_config,
        upload_ctx,
        danmaku_client,
        recorder,
        prefix,
        save_dir,
        total_size,
        session,
        pending,
        ready,
    )
    .await;
    // 出错路径上 ffmpeg 可能还在跑（如 preupload 失败），收尾前先停掉
    let _ = downloader.stop().await;
    let drained = drain_pending(
        pending,
        ready,
        session,
        upload_ctx,
        upload_config,
        ctx.config().submit_api.as_deref(),
        recorder,
    )
    .await;
    recorded?;
    drained?;
    Ok(DownloadStatus::StreamEnded)
}

/// 循环录制分段直到直播结束、取消或出错。返回 `Ok` 表示正常停止（含取消），
/// 队列里剩余的分段交给 [`drain_pending`] 收尾。
#[allow(clippy::too_many_arguments)]
async fn record_segments(
    downloader: &SyncDownloader,
    token: &CancellationToken,
    ctx: &Context,
    download_config: &DownloadConfig,
    upload_config: &UploadStreamer,
    upload_ctx: &UploadContext,
    danmaku_client: Option<&(dyn DanmakuClient + Send + Sync)>,
    recorder: &Recorder,
    prefix: &str,
    save_dir: Option<&PathBuf>,
    total_size: u64,
    session: &Arc<Mutex<SyncSession>>,
    pending: &mut VecDeque<PendingSegment>,
    ready: &mut BTreeMap<u64, ReadySegment>,
) -> AppResult<()> {
    let mut empty_retries = 0u32;
    let mut recorded_segments = 0u32;
    let mut next_seq = session.lock().await.videos.len() as u64 + 1;

    loop {
        // 取消只表示停止拉流：已录分段由 drain_pending 上传并投稿，而不是丢弃
        if token.is_cancelled() {
            return Ok(());
        }
        if recorded_segments > 0
            && !crate::server::common::timerange::is_within(download_config.time_range.as_deref())
        {
            info!("边录边传已到达录制时间范围结束边界，停止继续切段");
            return Ok(());
        }

        collect_finished(pending, ready, upload_ctx).await?;
        commit_ready(
            ready,
            session,
            &upload_ctx.bilibili,
            upload_config,
            ctx.config().submit_api.as_deref(),
            recorder,
        )
        .await?;

        while pending.len() + ready.len() >= MAX_UNCOMMITTED_SEGMENTS {
            let work = pending
                .pop_front()
                .ok_or_else(|| AppError::Custom("边录边传待提交队列状态错误".into()))?;
            let segment = finish_pending(work, upload_ctx).await?;
            ready.insert(segment.seq, segment);
            commit_ready(
                ready,
                session,
                &upload_ctx.bilibili,
                upload_config,
                ctx.config().submit_api.as_deref(),
                recorder,
            )
            .await?;
        }

        let file_name = format!("{prefix}_{next_seq}.mkv");
        let path = save_dir.map(|dir| dir.join(&file_name));
        info!(seq = next_seq, file_name, "准备边录边传分段");

        // 先确认 ffmpeg 真的产出了数据，再向 UPOS 申请上传：直播结束或直链失效时
        // 不会每次重试都留下一个只 preupload、从未写入的孤儿上传会话。
        let Some(segment) = downloader
            .start_segment(download_config, total_size, token)
            .await?
        else {
            if token.is_cancelled() {
                return Ok(());
            }
            // 已经录出过分段，说明直链此前有效，此刻拉不到数据多半是直播结束或直链过期
            // （B 站直链约 1 小时有效）。直接交回外层用 check_stream 刷新直链，
            // 不再拿同一个失效地址重试。
            if recorded_segments > 0 {
                warn!("ffmpeg 没有输出数据，结束本轮边录边传，等待重新获取直链");
                return Ok(());
            }
            empty_retries += 1;
            warn!(empty_retries, "ffmpeg 没有输出数据，重试边录边传拉流");
            if empty_retries >= MAX_EMPTY_RETRIES {
                return Ok(());
            }
            tokio::select! {
                _ = token.cancelled() => return Ok(()),
                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
            }
            continue;
        };
        empty_retries = 0;

        let workbench = session.lock().await.recorder.clone();
        if let (Some(workbench), Some(path)) = (&workbench, &path) {
            workbench.opened(path);
        }
        let observation = TaskObservation::current();
        let file_observation = observation.as_ref().map(|task| task.file(&file_name, None));

        let save_path_ref = path.as_ref();
        let streamed = stream_one_segment(
            upload_ctx,
            &file_name,
            total_size,
            save_path_ref,
            file_observation.clone(),
            |chunk_size, tx| async move {
                let res = segment
                    .pump(chunk_size, total_size, save_path_ref, tx, token)
                    .await;
                let _ = downloader.stop().await;
                res
            },
        )
        .await?;

        let (pump, upload) = match streamed {
            SegmentStreamOutcome::Media { pump, upload } => (pump, upload),
            SegmentStreamOutcome::TooShort { actual_size } => {
                info!(seq = next_seq, actual_size, "本段录制过短，跳过上传");
                if let (Some(workbench), Some(path)) = (&workbench, &path) {
                    workbench.closed(
                        path,
                        ClosedSegment {
                            bytes: Some(actual_size),
                            discard: true,
                            ..Default::default()
                        },
                    );
                }
                return Ok(());
            }
        };

        info!(
            seq = next_seq,
            actual_size = pump.actual_size,
            streamed_size = pump.streamed_size,
            stream_complete = pump.stream_complete,
            "本段录制结束"
        );
        let danmaku = roll_segment_danmaku(danmaku_client, path.as_ref());
        if let (Some(workbench), Some(path)) = (&workbench, &path) {
            workbench.closed(
                path,
                ClosedSegment {
                    bytes: Some(pump.actual_size),
                    danmaku_path: danmaku.clone(),
                    ..Default::default()
                },
            );
        }

        pending.push_back(PendingSegment {
            seq: next_seq,
            file: path,
            danmaku,
            pump,
            upload,
            observation: file_observation,
        });
        next_seq += 1;
        recorded_segments += 1;
    }
}

enum SegmentStreamOutcome<U> {
    Media {
        pump: PumpResult,
        upload: JoinHandle<AppResult<UploadedStreamInfo<U>>>,
    },
    TooShort {
        actual_size: u64,
    },
}

async fn stream_one_segment<B, P, F>(
    backend: &B,
    file_name: &str,
    total_size: u64,
    path: Option<&PathBuf>,
    file_observation: Option<FileObservation>,
    pump_fn: P,
) -> AppResult<SegmentStreamOutcome<B::Uploaded>>
where
    B: SyncUploadBackend,
    P: FnOnce(usize, async_channel::Sender<Bytes>) -> F,
    F: std::future::Future<Output = AppResult<PumpResult>>,
{
    let (parcel, chunk_size) = backend.pre_upload_stream(file_name, total_size).await?;
    if chunk_size == 0 {
        return Err(AppError::Custom("preupload 未返回 chunk_size".into()).into());
    }

    let (tx, rx) = async_channel::bounded::<Bytes>(STREAM_QUEUE_CAPACITY);
    let mut upload = spawn_backend_upload(backend, parcel, rx, file_observation.clone());

    let mut pump = match pump_fn(chunk_size, tx).await {
        Ok(pump) => pump,
        Err(error) => {
            upload.abort();
            let _ = upload.await;
            if let Some(observation) = &file_observation {
                observation.finish(Some(&format!("{error:#}")));
            }
            warn_unsent(path);
            return Err(error);
        }
    };

    if pump.actual_size < MIN_MEDIA_BYTES {
        upload.abort();
        let _ = upload.await;
        if let Some(observation) = &file_observation {
            observation.cancel();
        }
        return Ok(SegmentStreamOutcome::TooShort {
            actual_size: pump.actual_size,
        });
    }

    if let Some(single_chunk) = pump.single_chunk.take() {
        // 整段不足单个 chunk_size：丢弃未实际发送分片的 2.5 GiB 会话，按精确长度重开 preupload
        upload.abort();
        let _ = upload.await;

        let exact_size = single_chunk.len() as u64;
        let (exact_parcel, exact_chunk_size) =
            backend.pre_upload_stream(file_name, exact_size).await?;
        if exact_chunk_size == 0 {
            return Err(AppError::Custom("精确长度 preupload 未返回 chunk_size".into()).into());
        }
        let slices: Vec<Bytes> = (0..single_chunk.len())
            .step_by(exact_chunk_size)
            .map(|start| {
                let end = (start + exact_chunk_size).min(single_chunk.len());
                single_chunk.slice(start..end)
            })
            .collect();
        let (exact_tx, exact_rx) = async_channel::bounded::<Bytes>(slices.len().max(1));
        for slice in slices {
            let _ = exact_tx.try_send(slice);
        }
        drop(exact_tx);
        pump.streamed_size = exact_size;
        upload = spawn_backend_upload(backend, exact_parcel, exact_rx, file_observation);
    }

    Ok(SegmentStreamOutcome::Media { pump, upload })
}

fn spawn_backend_upload<B: SyncUploadBackend>(
    backend: &B,
    parcel: B::Parcel,
    rx: async_channel::Receiver<Bytes>,
    file_observation: Option<FileObservation>,
) -> JoinHandle<AppResult<UploadedStreamInfo<B::Uploaded>>> {
    let backend = backend.clone();
    let observation = TaskObservation::current();
    tokio::spawn(async move {
        let upload = backend.upload_stream_parts(parcel, rx, file_observation);
        match observation {
            Some(observation) => observation.scope(upload).await,
            None => upload.await,
        }
    })
}

fn roll_segment_danmaku(
    danmaku_client: Option<&(dyn DanmakuClient + Send + Sync)>,
    video_path: Option<&PathBuf>,
) -> Option<PathBuf> {
    let (Some(client), Some(video)) = (danmaku_client, video_path) else {
        return None;
    };
    let danmaku_path = video.with_extension("xml");
    match client.rolling(&danmaku_path.display().to_string()) {
        Ok(true) => Some(danmaku_path),
        Ok(false) => None,
        Err(error) => {
            warn!(path = ?danmaku_path, %error, "边录边传分段弹幕滚动失败");
            None
        }
    }
}

/// 按录制顺序等待所有待处理分段上传完成并投稿。
async fn drain_pending(
    pending: &mut VecDeque<PendingSegment>,
    ready: &mut BTreeMap<u64, ReadySegment>,
    session: &Arc<Mutex<SyncSession>>,
    upload_ctx: &UploadContext,
    upload_config: &UploadStreamer,
    submit_api: Option<&str>,
    recorder: &Recorder,
) -> AppResult<()> {
    while let Some(work) = pending.pop_front() {
        let segment = finish_pending(work, upload_ctx).await?;
        ready.insert(segment.seq, segment);
        commit_ready(
            ready,
            session,
            &upload_ctx.bilibili,
            upload_config,
            submit_api,
            recorder,
        )
        .await?;
    }
    Ok(())
}

async fn collect_finished(
    pending: &mut VecDeque<PendingSegment>,
    ready: &mut BTreeMap<u64, ReadySegment>,
    upload_ctx: &UploadContext,
) -> AppResult<()> {
    let mut index = 0;
    while index < pending.len() {
        if pending[index].upload.is_finished() {
            let work = pending.remove(index).expect("pending index must exist");
            let segment = finish_pending(work, upload_ctx).await?;
            ready.insert(segment.seq, segment);
        } else {
            index += 1;
        }
    }
    Ok(())
}

/// 等待分段的预传结束并拿到可投稿的分 P。
///
/// 这里刻意不响应取消：取消只停止拉流，已录内容必须传完并投稿，否则停止/暂停
/// 一次就会丢掉整段视频。
async fn finish_pending<B: SyncUploadBackend>(
    work: PendingSegment<B::Uploaded>,
    backend: &B,
) -> AppResult<ReadySegment> {
    let uploaded = work
        .upload
        .await
        .change_context(AppError::Unknown)
        .and_then(|res| res);
    let result = match uploaded {
        Ok(uploaded)
            if work.pump.stream_complete
                && uploaded.uploaded_size == work.pump.streamed_size
                && (work.file.is_none() || uploaded.declared_size == work.pump.actual_size) =>
        {
            backend
                .complete_stream(uploaded.inner, work.observation.as_ref())
                .await
        }
        Ok(_) => Err(AppError::Custom("预传未完成或长度不一致".into()).into()),
        Err(error) => Err(error),
    };
    let video = match result {
        Ok(video) => video,
        Err(error) => {
            if let Some(obs) = &work.observation {
                obs.finish(Some(&format!("{error:#}")));
            }
            let Some(path) = &work.file else {
                return Err(error.attach("零落盘分段上传失败，无本地副本"));
            };
            warn!(?path, ?error, "按实际文件长度重新上传");
            backend.upload_local_file(path).await?
        }
    };
    Ok(ReadySegment {
        seq: work.seq,
        file: work.file,
        danmaku: work.danmaku,
        video,
    })
}

/// 只允许提交紧接在已入列分 P 之后的分段，晚完成的前序分段会把后序分段留在 `ready` 中。
fn next_committable(
    ready: &mut BTreeMap<u64, ReadySegment>,
    committed_videos: usize,
) -> Option<ReadySegment> {
    ready.remove(&(committed_videos as u64 + 1))
}

async fn commit_ready(
    ready: &mut BTreeMap<u64, ReadySegment>,
    session: &Arc<Mutex<SyncSession>>,
    bilibili: &BiliBili,
    upload_config: &UploadStreamer,
    submit_api: Option<&str>,
    recorder: &Recorder,
) -> AppResult<()> {
    loop {
        let committed = session.lock().await.videos.len();
        let Some(segment) = next_committable(ready, committed) else {
            break;
        };
        {
            let mut state = session.lock().await;
            state.videos.push(segment.video);
            state.files.push(segment.file);
            state.danmaku_files.push(segment.danmaku);
        }
        commit_unconfirmed(session, bilibili, upload_config, submit_api, recorder).await?;
    }
    Ok(())
}

async fn commit_unconfirmed(
    session: &Arc<Mutex<SyncSession>>,
    bilibili: &BiliBili,
    upload_config: &UploadStreamer,
    submit_api: Option<&str>,
    recorder: &Recorder,
) -> AppResult<()> {
    let committed = {
        let mut state = session.lock().await;
        if state.confirmed_parts == state.videos.len() {
            return Ok(());
        }
        if state.first_submit_uncertain {
            return Err(AppError::Custom(
                "首 P 投稿结果不确定，已停止自动重试以避免生成重复稿件".into(),
            )
            .into());
        }

        let videos = state.videos.clone();
        let videos_len = state.videos.len();
        if let Some(studio) = state.studio.as_mut() {
            studio.videos = videos;
            edit_to_bilibili(bilibili, studio, submit_api).await?;
            let aid = studio.aid;
            state.confirmed_parts = videos_len;
            info!(parts = videos_len, aid, "边录边传追加分P成功");
        } else {
            let mut studio = build_studio(upload_config, bilibili, videos, recorder).await?;
            let ret = match submit_to_bilibili(bilibili, &studio, submit_api).await {
                Ok(ret) => ret,
                Err(error) => {
                    state.first_submit_uncertain = true;
                    return Err(error);
                }
            };
            // 投稿已成功但解析不出 aid 时同样标记不确定：
            // 此时服务端大概率已建稿，再自动重投会产生重复稿件。
            let aid = match aid_from_submit(&ret) {
                Ok(aid) => aid,
                Err(error) => {
                    state.first_submit_uncertain = true;
                    return Err(error);
                }
            };
            studio.aid = Some(aid);
            state.confirmed_parts = videos_len;
            state.studio = Some(studio);
            info!(aid, "边录边传首P投稿成功");
        }

        while state.cleaned_parts < state.confirmed_parts {
            let idx = state.cleaned_parts;
            if let Some(video) = state.files.get(idx).cloned().flatten() {
                let danmaku = state.danmaku_files.get(idx).cloned().flatten();
                state.postprocess_files.push(HookFile { video, danmaku });
            }
            state.cleaned_parts += 1;
        }
        state.confirmed_parts
    };
    info!(committed, "边录边传分P状态已确认");
    Ok(())
}

/// 中止未完成上传；显式保存的录像留下供补传。
async fn abandon_pending<U>(
    pending: &mut VecDeque<PendingSegment<U>>,
    ready: &mut BTreeMap<u64, ReadySegment>,
) {
    while let Some(work) = pending.pop_front() {
        work.upload.abort();
        let _ = work.upload.await;
        warn_unsent(work.file.as_ref());
    }
    for (_, segment) in std::mem::take(ready) {
        warn_unsent(segment.file.as_ref());
    }
}

fn warn_unsent(path: Option<&PathBuf>) {
    if let Some(path) = path {
        warn!(?path, "边录边传分段未能投稿，可用本地副本补传");
    } else {
        warn!("边录边传分段未能投稿，未配置本地副本");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::core::downloader::sync_downloader::pump_live;
    use std::sync::Mutex as StdMutex;

    fn segment(seq: u64) -> ReadySegment {
        ReadySegment {
            seq,
            file: Some(PathBuf::from(format!("seg-{seq}.mkv"))),
            danmaku: None,
            video: Video::new(&format!("seg-{seq}")),
        }
    }

    fn dummy_bili() -> BiliBili {
        BiliBili {
            client: biliup::http_client(),
            login_info: serde_json::from_value(serde_json::json!({
                "cookie_info": {},
                "sso": [],
                "token_info": {
                    "access_token": "",
                    "expires_in": 0,
                    "mid": 0,
                    "refresh_token": ""
                },
                "platform": null
            }))
            .expect("构造测试 LoginInfo"),
        }
    }

    fn dummy_upload_config() -> UploadStreamer {
        serde_json::from_value(serde_json::json!({
            "id": 0,
            "template_name": "test",
            "tags": []
        }))
        .expect("构造测试 UploadStreamer")
    }

    #[derive(Clone)]
    struct FakeBackend {
        chunk_size: usize,
        preuploads: Arc<StdMutex<Vec<(String, u64)>>>,
        sessions: Arc<StdMutex<Vec<(u64, Vec<Vec<u8>>)>>>,
    }

    impl FakeBackend {
        fn new(chunk_size: usize) -> Self {
            Self {
                chunk_size,
                preuploads: Arc::new(StdMutex::new(Vec::new())),
                sessions: Arc::new(StdMutex::new(Vec::new())),
            }
        }
    }

    #[async_trait]
    impl SyncUploadBackend for FakeBackend {
        type Parcel = (String, u64);
        type Uploaded = (String, u64, u64);

        async fn pre_upload_stream(
            &self,
            file_name: &str,
            total_size: u64,
        ) -> AppResult<(Self::Parcel, usize)> {
            self.preuploads
                .lock()
                .unwrap()
                .push((file_name.to_string(), total_size));
            Ok(((file_name.to_string(), total_size), self.chunk_size))
        }

        async fn upload_stream_parts(
            &self,
            (file_name, declared_size): Self::Parcel,
            rx: async_channel::Receiver<Bytes>,
            _observation: Option<FileObservation>,
        ) -> AppResult<UploadedStreamInfo<Self::Uploaded>> {
            let mut chunks = Vec::new();
            let mut uploaded_size = 0u64;
            while let Ok(chunk) = rx.recv().await {
                uploaded_size += chunk.len() as u64;
                chunks.push(chunk.to_vec());
            }
            if chunks.is_empty() {
                return Err(AppError::Custom("empty stream".into()).into());
            }
            self.sessions.lock().unwrap().push((declared_size, chunks));
            Ok(UploadedStreamInfo {
                inner: (file_name, declared_size, uploaded_size),
                uploaded_size,
                declared_size,
            })
        }

        async fn complete_stream(
            &self,
            (file_name, _, _): Self::Uploaded,
            _observation: Option<&FileObservation>,
        ) -> AppResult<Video> {
            Ok(Video::new(&file_name))
        }

        async fn upload_local_file(&self, path: &Path) -> AppResult<Video> {
            Ok(Video::new(&path.display().to_string()))
        }
    }

    struct RecordingDanmaku {
        rolled: StdMutex<Vec<String>>,
    }

    #[async_trait]
    impl DanmakuClient for RecordingDanmaku {
        async fn download(&self) -> AppResult<()> {
            Ok(())
        }
        async fn stop(&self) -> AppResult<()> {
            Ok(())
        }
        fn rolling(&self, file_name: &str) -> Result<bool, Box<dyn std::error::Error>> {
            self.rolled.lock().unwrap().push(file_name.to_string());
            Ok(true)
        }
    }

    #[test]
    fn later_segment_finishing_first_waits_for_recording_order() {
        let mut ready = BTreeMap::new();
        ready.insert(2, segment(2));
        assert!(
            next_committable(&mut ready, 0).is_none(),
            "P2 先上传完也不能先投稿"
        );

        ready.insert(1, segment(1));
        assert_eq!(next_committable(&mut ready, 0).unwrap().seq, 1);
        assert_eq!(next_committable(&mut ready, 1).unwrap().seq, 2);
        assert!(next_committable(&mut ready, 2).is_none());
    }

    #[tokio::test]
    async fn abandoning_segments_keeps_explicit_local_copies() {
        let temp = tempfile::tempdir().unwrap();
        let recorded = temp.path().join("recorded.mkv");
        std::fs::write(&recorded, vec![0u8; MIN_MEDIA_BYTES as usize]).unwrap();
        let empty = temp.path().join("empty.mkv");
        std::fs::write(&empty, b"").unwrap();

        let mut ready = BTreeMap::new();
        for (seq, path) in [(1, recorded.clone()), (2, empty.clone())] {
            ready.insert(
                seq,
                ReadySegment {
                    seq,
                    file: Some(path),
                    danmaku: None,
                    video: Video::new("seg"),
                },
            );
        }
        abandon_pending::<UploadedStream>(&mut VecDeque::new(), &mut ready).await;

        assert!(ready.is_empty());
        assert!(recorded.exists(), "上传/投稿失败不能把录好的分段一起删掉");
        assert!(empty.exists(), "显式保留的副本不自动清理");
    }

    #[tokio::test]
    async fn single_short_chunk_discards_oversized_preupload_and_reopens_exact_length() {
        let backend = FakeBackend::new(4096);
        let declared_oversized = 2_621_440_000u64;
        let payload: Vec<u8> = (0..512).map(|i| (i % 251) as u8).collect();
        let token = CancellationToken::new();

        let outcome = stream_one_segment(&backend, "room_1.mkv", declared_oversized, None, None, {
            let payload = payload.clone();
            let token = token.clone();
            move |chunk_size, tx| async move {
                pump_live(
                    &payload[32..],
                    payload[..32].to_vec(),
                    chunk_size,
                    declared_oversized,
                    tx,
                    &token,
                )
                .await
            }
        })
        .await
        .unwrap();

        let SegmentStreamOutcome::Media { pump, upload } = outcome else {
            panic!("expected media segment");
        };
        assert_eq!(pump.actual_size, 512);
        assert_eq!(pump.streamed_size, 512);

        let ready = finish_pending(
            PendingSegment {
                seq: 1,
                file: None,
                danmaku: None,
                pump,
                upload,
                observation: None,
            },
            &backend,
        )
        .await
        .unwrap();
        assert_eq!(ready.video.filename, "room_1.mkv");

        let preuploads = backend.preuploads.lock().unwrap().clone();
        assert_eq!(
            preuploads,
            vec![
                ("room_1.mkv".to_string(), declared_oversized),
                ("room_1.mkv".to_string(), 512),
            ],
            "oversized preupload must be discarded and reopened with exact byte length"
        );
        let sessions = backend.sessions.lock().unwrap().clone();
        assert_eq!(sessions.len(), 1, "zero PUTs sent to oversized session");
        assert_eq!(sessions[0].0, 512);
        assert_eq!(sessions[0].1, vec![payload], "zero padding bytes written");
    }

    #[tokio::test]
    async fn multi_chunk_early_eof_pads_tail_with_ebml_void_on_initial_session() {
        let backend = FakeBackend::new(256);
        let declared_oversized = 65_536u64;
        // 2 full chunks (512B) + 88B remainder (<= 256 - 9)
        let payload: Vec<u8> = (0..600).map(|i| ((i * 7) % 253) as u8).collect();
        let token = CancellationToken::new();

        let outcome = stream_one_segment(&backend, "room_2.mkv", declared_oversized, None, None, {
            let payload = payload.clone();
            let token = token.clone();
            move |chunk_size, tx| async move {
                pump_live(
                    &payload[16..],
                    payload[..16].to_vec(),
                    chunk_size,
                    declared_oversized,
                    tx,
                    &token,
                )
                .await
            }
        })
        .await
        .unwrap();

        let SegmentStreamOutcome::Media { pump, upload } = outcome else {
            panic!("expected media segment");
        };
        assert_eq!(pump.actual_size, 600);
        assert_eq!(pump.streamed_size, 768);

        let ready = finish_pending(
            PendingSegment {
                seq: 2,
                file: None,
                danmaku: None,
                pump,
                upload,
                observation: None,
            },
            &backend,
        )
        .await
        .unwrap();
        assert_eq!(ready.seq, 2);

        let preuploads = backend.preuploads.lock().unwrap().clone();
        assert_eq!(
            preuploads,
            vec![("room_2.mkv".to_string(), declared_oversized)]
        );
        let sessions = backend.sessions.lock().unwrap().clone();
        assert_eq!(sessions.len(), 1);
        let chunks = &sessions[0].1;
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.len() == 256));
        let tail = &chunks[2];
        assert_eq!(&tail[..88], &payload[512..600]);
        // pad_len = 256 - 88 = 168, void_payload_len = 168 - 9 = 159
        assert_eq!(tail[88], 0xEC);
        assert_eq!(&tail[89..97], &[0x01, 0, 0, 0, 0, 0, 0, 159]);
        assert!(tail[97..].iter().all(|&b| b == 0));
    }

    #[tokio::test]
    async fn sync_upload_slot_honors_pool2_size_and_cancels_while_waiting() {
        let slots = Arc::new(Slots::new(1));
        let first_permit = slots.try_acquire().expect("initial slot free");
        assert_eq!(slots.occupied(), 1);

        // Waiting task respects pool2_size == 1 until first_permit is dropped
        let slots_for_waiter = slots.clone();
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_clone = entered.clone();
        let waiter = tokio::spawn(async move {
            let token = CancellationToken::new();
            let slot = acquire_sync_upload_slot(Some(&slots_for_waiter), &token)
                .await
                .expect("should acquire once released");
            entered_clone.notify_one();
            slot
        });

        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "must block while pool2_size is saturated"
        );

        // Cancellation while waiting must abort immediately without leaking occupancy
        let cancel_token = CancellationToken::new();
        let slots_for_cancelled = slots.clone();
        let cancel_clone = cancel_token.clone();
        let cancelled = tokio::spawn(async move {
            acquire_sync_upload_slot(Some(&slots_for_cancelled), &cancel_clone).await
        });
        tokio::task::yield_now().await;
        cancel_token.cancel();
        assert!(cancelled.await.unwrap().is_err());
        assert_eq!(slots.occupied(), 1);

        // Releasing first_permit wakes waiter and transfers occupancy
        drop(first_permit);
        entered.notified().await;
        let second_permit = waiter.await.unwrap();
        assert!(second_permit.is_some());
        assert_eq!(slots.occupied(), 1);
        drop(second_permit);
        assert_eq!(slots.occupied(), 0);
    }

    #[test]
    fn zero_disk_mode_skips_danmaku_while_save_dir_rolls_per_segment() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        assert_eq!(resolve_sync_save_dir(None), None);
        assert_eq!(resolve_sync_save_dir(Some("   ")), None);
        assert!(
            !should_record_danmaku(true, None, cwd),
            "pure 0-disk sync mode must not spawn orphan CWD danmaku files"
        );

        let save_dir = temp.path().join("saved");
        std::fs::create_dir_all(&save_dir).unwrap();
        assert_eq!(
            resolve_sync_save_dir(Some(save_dir.to_str().unwrap())),
            Some(save_dir.clone())
        );
        assert!(should_record_danmaku(true, Some(&save_dir), &save_dir));

        let client = RecordingDanmaku {
            rolled: StdMutex::new(Vec::new()),
        };
        assert_eq!(roll_segment_danmaku(Some(&client), None), None);

        let seg1 = save_dir.join("live_1.mkv");
        let seg2 = save_dir.join("live_2.mkv");
        assert_eq!(
            roll_segment_danmaku(Some(&client), Some(&seg1)),
            Some(save_dir.join("live_1.xml"))
        );
        assert_eq!(
            roll_segment_danmaku(Some(&client), Some(&seg2)),
            Some(save_dir.join("live_2.xml"))
        );
        assert_eq!(
            *client.rolled.lock().unwrap(),
            vec![
                save_dir.join("live_1.xml").display().to_string(),
                save_dir.join("live_2.xml").display().to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn confirmed_session_skips_resubmission_across_reconnects() {
        // 重连后 session 里已确认的分 P 不应触发任何网络提交（否则早就 panic 在请求上）
        let mut confirmed = SyncSession::default();
        confirmed.videos = vec![Video::new("p1")];
        confirmed.confirmed_parts = 1;
        confirmed.cleaned_parts = 1;
        let session = Arc::new(Mutex::new(confirmed));
        commit_unconfirmed(
            &session,
            &dummy_bili(),
            &dummy_upload_config(),
            None,
            &Recorder::default(),
        )
        .await
        .expect("已确认状态必须无副作用地返回");
    }

    #[tokio::test]
    async fn uncertain_first_submit_blocks_further_retries() {
        let mut uncertain = SyncSession::default();
        uncertain.videos = vec![Video::new("p1")];
        uncertain.first_submit_uncertain = true;
        let session = Arc::new(Mutex::new(uncertain));
        let error = commit_unconfirmed(
            &session,
            &dummy_bili(),
            &dummy_upload_config(),
            None,
            &Recorder::default(),
        )
        .await
        .expect_err("首投结果不确定时禁止自动重试");
        assert!(error.to_string().contains("重复稿件"));
    }
}
