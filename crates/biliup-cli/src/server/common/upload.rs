use crate::UploadLine;
use crate::server::common::upload_observation::{
    FileObservation, NewTask, TaskGuard, TaskObservation, UploadLineMode,
};
use crate::server::common::util::Recorder;
use crate::server::config::{Config, TemplateCredit};
use crate::server::core::downloader::SegmentInfo;
use crate::server::core::slots::Slots;
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::context::{Context, Stage, WorkerStatus};
use crate::server::infrastructure::models::InsertFileItem;
use crate::server::infrastructure::models::hook_step::{
    HookStep, process_video, process_video_paths_with_source,
};
use crate::server::infrastructure::models::upload_streamer::UploadStreamer;
use crate::server::workbench::retention::Retention;
use async_channel::Receiver;
use biliup::bilibili::{BiliBili, Credit, ResponseData, Studio, Video};
use biliup::client::StatelessClient;
use biliup::credential::login_by_cookies;
use biliup::error::Kind;
use biliup::uploader::line::{Line, Probe, StreamParcel, UploadObserver, UploadedStream};
use biliup::uploader::util::SubmitOption;
use biliup::uploader::{VideoFile, line};
use bytes::Bytes;
use error_stack::{Report, ResultExt};
use futures::Stream;
use futures::StreamExt;
use futures::stream::Inspect;
use ormlite::Insert;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::pin;
use tokio::task::{JoinError, JoinSet};
use tracing::{error, info, warn};

// 辅助结构体
#[derive(Clone)]
pub(crate) struct UploadContext {
    pub(crate) bilibili: BiliBili,
    pub(crate) line: Line,
    pub(crate) threads: usize,
    pub(crate) client: StatelessClient,
}

#[derive(Default)]
pub(crate) struct UploadedVideos {
    pub(crate) videos: Vec<Video>,
    pub(crate) part_paths: Vec<PathBuf>,
    pub(crate) paths: Vec<PathBuf>,
}

pub async fn process_with_upload<F>(
    rx: Inspect<Receiver<SegmentInfo>, F>,
    ctx: &Context,
    upload_config: &UploadStreamer,
) -> AppResult<()>
where
    F: FnMut(&SegmentInfo),
{
    info!(upload_config=?upload_config, "Starting process with upload");
    if let Some(plan) = crate::server::fleet::ha::upload_plan(ctx).await {
        if let Some(task) = TaskObservation::current() {
            task.source("ha");
        }
        return plan.run(rx, ctx, upload_config).await;
    }
    let paths =
        super::webhook::on_failure(ctx, upload_and_submit(rx, ctx, upload_config).await).await?;
    execute_postprocessor(paths, ctx).await
}

/// Record only an acknowledged archive and exact registered paths, before postprocessing removes them.
/// Failing to save viewing metadata must never retry a successful submission.
pub(crate) async fn remember_parts<'a>(
    ctx: &Context,
    archive: &str,
    parts: impl Iterator<Item = (&'a PathBuf, Option<i64>)>,
) {
    // Some successful APIs omit the archive number; do not invent a playable link.
    if !(archive
        .strip_prefix("BV")
        .is_some_and(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_alphanumeric()))
        || archive
            .strip_prefix("av")
            .is_some_and(|v| v.parse::<u64>().is_ok_and(|n| n > 0)))
    {
        return;
    }
    let Some(task) = TaskObservation::current() else {
        return;
    };
    let mut receipts = Vec::new();
    for (path, part) in parts {
        let path = crate::server::workbench::segment_path(path);
        match sqlx::query_scalar::<_, i64>("SELECT id FROM segments WHERE session_id=? AND path=?")
            .bind(ctx.id())
            .bind(path.to_string_lossy().as_ref())
            .fetch_optional(ctx.pool())
            .await
        {
            Ok(Some(id)) => receipts.push((id, part)),
            Ok(None) => (),
            Err(e) => tracing::warn!(%e, "无法匹配已投稿的录像分段"),
        }
    }
    if !receipts.is_empty() {
        task.published_parts(ctx.id(), archive, receipts).await;
    }
}

async fn upload_and_submit<F>(
    rx: Inspect<Receiver<SegmentInfo>, F>,
    ctx: &Context,
    upload_config: &UploadStreamer,
) -> AppResult<Vec<PathBuf>>
where
    F: FnMut(&SegmentInfo),
{
    // 1. 初始化上传环境
    // A session hook must still run when login fails. Initialize only when the
    // processed file list is ready to upload.
    let upload_context = tokio::sync::OnceCell::new();
    if !super::downloaded::configured(ctx) {
        let context =
            initialize_upload_context(&ctx.config(), ctx.stateless_client(), upload_config).await?;
        let _ = upload_context.set(context);
    }
    if let Some(task) = TaskObservation::current() {
        task.phase("waiting_segment");
    }

    // 2. 获取插件列表

    // 3. 流水线处理视频上传（插件 + segment_processor 在每段上传前执行）
    let segment_processors: Vec<HookStep> = ctx
        .live_streamer()
        .segment_processor
        .clone()
        .unwrap_or_default();
    let uploaded_videos = pipeline_upload_videos(rx, &segment_processors, ctx, |path| {
        let upload_context = &upload_context;
        async move {
            let context = upload_context
                .get_or_try_init(|| async {
                    initialize_upload_context(&ctx.config(), ctx.stateless_client(), upload_config)
                        .await
                })
                .await?;
            upload_owned_file(
                path,
                context,
                upload_retries(ctx.config().max_upload_limit),
                ctx.config().max_rate_limit_retries.unwrap_or(1),
            )
            .await
        }
    })
    .await?;

    // 4. 提交到B站（提交阶段同样可能被 601/"您投稿的频率过快" 限流拒绝：
    //    按阶梯等待后重新提交，与分段重传共用 max_rate_limit_retries；已上传的分段不会因此重传）
    if !uploaded_videos.videos.is_empty() {
        let upload_context = upload_context
            .get()
            .expect("uploaded files have an upload context");
        let rate_limit_retries = ctx.config().max_rate_limit_retries.unwrap_or(1);
        let last_part = uploaded_videos.paths.last().cloned().unwrap_or_default();
        let upload_context = &upload_context;
        let uploaded_videos = &uploaded_videos;
        let receipt = match retry_upload(last_part.as_path(), 0, rate_limit_retries, || {
            let mut recorder = ctx.recorder(ctx.streamer_info().clone()).clone();
            recorder.filename_prefix = upload_config.title.clone();
            async move {
                let studio = build_studio(
                    upload_config,
                    &upload_context.bilibili,
                    uploaded_videos.videos.clone(),
                    &recorder,
                )
                .await?;
                let submit_api = ctx.config().submit_api.clone();
                if let Some(task) = TaskObservation::current() {
                    task.title(&studio.title);
                }
                submit_to_bilibili(&upload_context.bilibili, &studio, submit_api.as_deref()).await
            }
        })
        .await
        {
            Ok(receipt) => receipt,
            Err(error) => {
                // 601 是平台明确拒绝，重试耗尽后按失败收场；否则收尾会因 submitting 状态判成 unknown
                if is_rate_limit_error(&error) {
                    if let Some(task) = TaskObservation::current() {
                        task.finish("failed", Some(&format!("{error:#}")), None);
                    }
                }
                return Err(error);
            }
        };
        if let Some(data) = receipt.data {
            let archive = data
                .get("bvid")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .or_else(|| {
                    data.get("aid")
                        .and_then(|v| v.as_i64())
                        .map(|id| format!("av{id}"))
                });
            if let Some(a) = archive {
                remember_parts(
                    ctx,
                    &a,
                    uploaded_videos
                        .part_paths
                        .iter()
                        .enumerate()
                        .map(|(i, p)| (p, Some(i as i64 + 1))),
                )
                .await;
            }
        }
    } else if TaskObservation::current().is_some() {
        return Err(AppError::Custom("没有一个分段上传成功".into()).into());
    }

    Ok(uploaded_videos.paths)
}

async fn process_without_upload<F>(
    rx: Inspect<Receiver<SegmentInfo>, F>,
    ctx: &Context,
) -> AppResult<()>
where
    F: FnMut(&SegmentInfo),
{
    // Noop still means "do not publish to Bilibili"; it must not bypass
    // mandatory masking or leave a raw segment as the postprocessor input.
    let processed = pipeline_upload_videos(
        rx,
        &ctx.live_streamer()
            .segment_processor
            .clone()
            .unwrap_or_default(),
        ctx,
        |path| async move { Ok(Video::new(&path.to_string_lossy())) },
    )
    .await;
    let processed = super::webhook::on_failure(ctx, processed).await?;
    execute_postprocessor(processed.paths, ctx).await
}

pub(crate) async fn initialize_upload_context(
    config: &Config,
    client: &StatelessClient,
    upload_config: &UploadStreamer,
) -> AppResult<UploadContext> {
    // 登录处理
    let cookie_file = upload_config
        .user_cookie
        .clone()
        .unwrap_or("cookies.json".to_string());
    let bilibili = login_by_cookies(&cookie_file, None).await;
    let bilibili = match bilibili {
        Err(Kind::IO(_)) => bilibili.change_context_lazy(|| {
            AppError::Custom(format!("open cookies file: {cookie_file}"))
        })?,
        _ => bilibili.change_context_lazy(|| {
            AppError::Custom(format!("login by cookies file failed: {cookie_file}"))
        })?,
    };

    // 获取上传线路
    let fixed_line = parse_upload_line(&config.lines);
    let line = select_upload_line(&client.client, fixed_line).await;

    Ok(UploadContext {
        bilibili,
        line,
        threads: config.threads as usize,
        client: client.clone(),
    })
}

fn parse_upload_line(raw: &str) -> Option<UploadLine> {
    use clap::ValueEnum;

    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return None;
    }
    match UploadLine::from_str(trimmed, true) {
        Ok(line) => Some(line),
        Err(_) => {
            warn!(line = %trimmed, "未知的上传线路配置，回退为 AUTO 自动测速选线");
            None
        }
    }
}

async fn select_upload_line(client: &reqwest::Client, fixed: Option<UploadLine>) -> Line {
    let (line, mode) = if let Some(fixed) = fixed {
        let line = match fixed {
            UploadLine::Bldsa => line::bldsa(),
            UploadLine::Cnbldsa => line::cnbldsa(),
            UploadLine::Andsa => line::andsa(),
            UploadLine::Atdsa => line::atdsa(),
            UploadLine::Bda2 => line::bda2(),
            UploadLine::Cnbd => line::cnbd(),
            UploadLine::Anbd => line::anbd(),
            UploadLine::Atbd => line::atbd(),
            UploadLine::Tx => line::tx(),
            UploadLine::Cntx => line::cntx(),
            UploadLine::Antx => line::antx(),
            UploadLine::Attx => line::attx(),
            UploadLine::Txa => line::txa(),
            UploadLine::Alia => line::alia(),
            UploadLine::Estx => line::estx(),
            UploadLine::Akbd => line::akbd(),
        };
        (line, UploadLineMode::Manual)
    } else {
        match Probe::probe(client).await {
            Ok(line) => (line, UploadLineMode::Auto),
            Err(e) => {
                let fallback = Line::default();
                warn!(error = %e, ?fallback, "AUTO 线路测速失败，回退到默认线路");
                (fallback, UploadLineMode::Fallback)
            }
        }
    };
    if let Some(task) = TaskObservation::current() {
        task.selected_line(line.upcdn(), mode);
    }
    line
}

pub(crate) fn segment_paths(event: &SegmentInfo) -> Vec<PathBuf> {
    let mut paths = vec![event.prev_file_path.clone()];
    if let Some(danmaku_file_path) = &event.danmaku_file_path {
        paths.push(danmaku_file_path.clone());
    }
    paths
}

/// Check a completed recording before any uploader, retry, HA handoff, or
/// postprocessor can consume it. The audio helper is a no-op for non-FLV and
/// already-valid files; when it replaces a file in place, invalidate the
/// byte-offset index because AAC re-encoding changes packet sizes.
pub(crate) async fn prepare_segment_audio(ctx: &Context, path: &Path) -> AppResult<()> {
    if crate::server::common::processing::audio::repair_file_if_needed(path).await? {
        crate::server::workbench::index::remove(path);
        // Keep the persisted byte count in sync without changing the path. The
        // recorder has settled before this function is called, so no writer can
        // race the replacement.
        let bytes = std::fs::metadata(path)
            .ok()
            .map(|metadata| metadata.len() as i64);
        sqlx::query(
            "UPDATE segments SET bytes = ?, index_path = NULL WHERE session_id = ? AND path = ?",
        )
        .bind(bytes)
        .bind(ctx.id())
        .bind(
            crate::server::workbench::segment_path(path)
                .to_string_lossy()
                .into_owned(),
        )
        .execute(ctx.pool())
        .await
        .change_context(AppError::Unknown)?;
    }
    Ok(())
}

async fn prepare_upload_audio(path: &Path) -> AppResult<()> {
    if crate::server::common::processing::audio::repair_file_if_needed(path).await? {
        crate::server::workbench::index::remove(path);
    }
    Ok(())
}

async fn update_processed_path(
    ctx: &Context,
    from: &Path,
    to: &Path,
    replaced: &[PathBuf],
    danmaku: Option<&Path>,
) -> AppResult<()> {
    use crate::server::workbench::{index, segment_path};
    let _lifecycle = crate::server::workbench::retention::MEDIA_LIFECYCLE
        .write()
        .await;
    let from = segment_path(from).to_string_lossy().into_owned();
    let to_path = segment_path(to);
    let to = to_path.to_string_lossy().into_owned();
    let bytes = std::fs::metadata(&to_path).ok().map(|m| m.len() as i64);
    let mut tx = ctx.pool().begin().await.change_context(AppError::Unknown)?;
    crate::server::workbench::retention::record_processed_sources(&mut tx, &to_path, replaced)
        .await
        .change_context(AppError::Unknown)?;
    sqlx::query("UPDATE segments SET path = ?, bytes = ?, index_path = NULL, danmaku_path = COALESCE(danmaku_path, ?) WHERE session_id = ? AND path = ?")
        .bind(&to).bind(bytes)
        .bind(danmaku.map(|path| segment_path(path).to_string_lossy().into_owned()))
        .bind(ctx.id()).bind(&from).execute(&mut *tx).await
        .change_context(AppError::Unknown)?;
    sqlx::query("UPDATE filelist SET file = ? WHERE session_id = ? AND file = ?")
        .bind(&to)
        .bind(ctx.id())
        .bind(&from)
        .execute(&mut *tx)
        .await
        .change_context(AppError::Unknown)?;
    // Protected segments are inserted here synchronously, after publication.
    // An async inspector insert could finish after this update and resurrect a
    // stale raw path in the file list.
    sqlx::query("INSERT INTO filelist (file, session_id) SELECT ?, ? WHERE NOT EXISTS (SELECT 1 FROM filelist WHERE file = ? AND session_id = ?)")
        .bind(&to).bind(ctx.id()).bind(&to).bind(ctx.id()).execute(&mut *tx).await
        .change_context(AppError::Unknown)?;
    tx.commit().await.change_context(AppError::Unknown)?;
    // Transcoding changes byte offsets. Rebuild only after the recorder's
    // shared ready barrier settled; indexes from the original are removed.
    let refreshed = tokio::task::spawn_blocking(move || index::refresh(&to_path, true)).await;
    if let Ok(Ok(_)) = refreshed {
        let index_path = index::index_path(Path::new(&to))
            .to_string_lossy()
            .into_owned();
        sqlx::query("UPDATE segments SET index_path = ? WHERE session_id = ? AND path = ?")
            .bind(index_path)
            .bind(ctx.id())
            .bind(to)
            .execute(ctx.pool())
            .await
            .change_context(AppError::Unknown)?;
    }
    Ok(())
}

/// 逐段跑 segment_processor 再交给 `upload` 上传
pub(crate) async fn pipeline_upload_videos<S, U, Fut>(
    rx: S,
    segment_processors: &[HookStep],
    ctx: &Context,
    upload: U,
) -> AppResult<UploadedVideos>
where
    S: Stream<Item = SegmentInfo>,
    U: Fn(PathBuf) -> Fut,
    Fut: Future<Output = AppResult<Video>>,
{
    let mut uploaded = UploadedVideos::default();
    let deferred = super::downloaded::configured(ctx);
    let mut prepared = Vec::new();
    pin!(rx);
    // 流式处理后续事件
    while let Some(mut event) = rx.next().await {
        if let Some(task) = TaskObservation::current() {
            task.phase("processing");
        }
        if let Some(ready) = event.ready.take() {
            ready.0.await;
        }
        let config = ctx.config();
        let override_cfg = &ctx.live_streamer().override_cfg;
        let protect =
            crate::server::common::processing::masking::masking_required(&config, override_cfg)
                || crate::server::common::processing::requires_masking(segment_processors);
        // Keep the original recording size as the filtering criterion. Encoding
        // can substantially shrink a video; changing the threshold to encoded
        // bytes would filter recordings that were previously eligible.
        let protected_input = protect
            || crate::server::common::processing::masking::is_unmasked(&event.prev_file_path);
        let original_bytes = std::fs::metadata(&event.prev_file_path)
            .ok()
            .map(|m| m.len())
            .or(event.size_bytes);
        let minimum_bytes = config.filtering_threshold.saturating_mul(1_000_000);
        let filtered_after_mask =
            protected_input && original_bytes.is_some_and(|bytes| bytes < minimum_bytes);
        if protect {
            match crate::server::common::processing::masking::quarantine(&event.prev_file_path) {
                Ok(path) => event.prev_file_path = path,
                Err(e) => {
                    error!(file = ?event.prev_file_path, error = %e, "无法隔离未遮挡录像，跳过投稿");
                    continue;
                }
            }
        }
        // Native effects and user hooks are one ordered, path-mutating chain.
        let steps = match crate::server::common::processing::steps(
            &config,
            override_cfg,
            segment_processors,
        ) {
            Ok(steps) => steps,
            Err(error) => {
                error!(%error, "处理配置无效，本段停止投稿");
                continue;
            }
        };
        if protected_input
            && !steps.iter().any(
                |step| matches!(step, HookStep::Render { render } if !render.regions.is_empty()),
            )
        {
            error!(file=?event.prev_file_path, "隔离原片缺少有效遮挡步骤，本段停止处理和投稿");
            continue;
        }
        let original = event.prev_file_path.clone();
        let mut paths = segment_paths(&event);
        let source = if steps.iter().any(|s| matches!(s, HookStep::Render { .. })) {
            let row =
                sqlx::query_as::<_, (i64, i64, Option<i64>, Option<i64>)>("SELECT id,start_ms,end_ms,recorded_at_ms FROM segments WHERE session_id=? AND path=?")
                    .bind(ctx.id()).bind(crate::server::workbench::segment_path(&original).to_string_lossy().as_ref())
                    .fetch_optional(ctx.pool()).await;
            let row = match row {
                Ok(row) => row,
                Err(error) => {
                    error!(%error, "读取分段时间信息失败，本段停止投稿");
                    continue;
                }
            };
            row.and_then(|(id, start, end, origin)| {
                end.filter(|end| *end > start).map(|end| {
                    crate::server::common::processing::model::RenderSource {
                        segment_id: id,
                        source_session_id: ctx.id(),
                        path: original.clone(),
                        danmaku_path: event.danmaku_file_path.clone(),
                        start_ms: start,
                        end_ms: end,
                        source_origin_ms: origin,
                        trim_start_ms: 0,
                        trim_end_ms: end - start,
                    }
                })
            })
        } else {
            None
        };
        let replaced =
            match process_video_paths_with_source(&mut paths, &steps, source.as_ref()).await {
                Ok(replaced) => replaced,
                Err(error) => {
                    error!(%error, file = ?original, "segment_processor 失败，本段停止投稿");
                    if let Some(task) = TaskObservation::current() {
                        task.file(
                            &original.file_name().unwrap_or_default().to_string_lossy(),
                            original_bytes,
                        )
                        .finish(Some(&format!("分段后处理失败：{error}")));
                        task.phase("waiting_segment");
                    }
                    continue;
                }
            };
        if let Some(path) = paths.first() {
            event.prev_file_path = path.clone();
        }
        if crate::server::common::processing::masking::is_unmasked(&event.prev_file_path)
            || (protected_input
                && !steps.iter().any(
                    |s| matches!(s, HookStep::Render { render } if !render.regions.is_empty()),
                ))
        {
            error!(file = ?event.prev_file_path, "本段未完成画面遮挡，已阻止投稿和后处理");
            continue;
        }
        if original != event.prev_file_path {
            if let Err(error) = update_processed_path(
                ctx,
                &original,
                &event.prev_file_path,
                &replaced,
                event.danmaku_file_path.as_deref(),
            )
            .await
            {
                error!(%error, "更新处理后的录像路径失败，本段停止投稿");
                continue;
            }
            if crate::server::common::processing::masking::is_unmasked(&original)
                && let Err(error) = tokio::fs::remove_file(&original).await
            {
                warn!(%error, file=?original, "已发布遮挡视频，但隔离原片清理失败");
            }
        } else if steps.iter().any(|s| matches!(s, HookStep::Remux { .. })) {
            let retained = crate::server::workbench::segment_path(&event.prev_file_path)
                .to_string_lossy()
                .into_owned();
            let _ = sqlx::query(
                "INSERT INTO filelist (file, session_id) SELECT ?, ? WHERE NOT EXISTS (SELECT 1 FROM filelist WHERE file = ? AND session_id = ?)",
            )
            .bind(&retained)
            .bind(ctx.id())
            .bind(&retained)
            .bind(ctx.id())
            .execute(ctx.pool())
            .await;
        }
        if filtered_after_mask {
            // Size filtering still suppresses upload/postprocessors. Apply it
            // only after masking so retention pins never preserve an unmasked
            // original indefinitely. Retention decides whether to delete or keep
            // the safe result exactly as it does for ordinary small segments.
            let paths = segment_paths(&event);
            let refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
            let retention = Retention::without_delay(ctx.pool().clone());
            match crate::server::workbench::retention::remove(&retention, &refs).await {
                Ok(outcome) => info!(
                    streamer_id = ctx.live_streamer().id,
                    file = ?event.prev_file_path,
                    original_bytes,
                    minimum_bytes,
                    ?outcome,
                    "录像遮挡已完成，原始分段小于碎片过滤阈值，跳过投稿与后处理"
                ),
                Err(e) => error!(file = ?event.prev_file_path, error = %e,
                    "遮挡后碎片过滤清理失败，保留安全输出并跳过投稿与后处理"),
            }
            continue;
        }

        if deferred {
            prepared.push(super::downloaded::HookFile::from_paths(paths));
        } else {
            upload_prepared(paths, &upload, &mut uploaded).await;
        }
        if let Some(task) = TaskObservation::current() {
            task.phase("waiting_segment");
        }
    }

    if deferred {
        let prepared = super::downloaded::run(prepared, ctx).await?;
        // Shell results may reorder, merge or split videos. Do not infer segment
        // ownership from positions in the returned list; preserve indexed sources.
        // Native remux/render already updates exact source mappings above.
        for file in prepared {
            upload_prepared(file.paths(), &upload, &mut uploaded).await;
        }
    }
    Ok(uploaded)
}

async fn upload_prepared<U, Fut>(paths: Vec<PathBuf>, upload: &U, uploaded: &mut UploadedVideos)
where
    U: Fn(PathBuf) -> Fut,
    Fut: Future<Output = AppResult<Video>>,
{
    let path = paths[0].clone();
    if crate::server::common::processing::masking::is_unmasked(&path) {
        error!(?path, "未遮挡录像禁止上传");
        return;
    }
    match upload(path.clone()).await {
        Ok(video) => {
            uploaded.part_paths.push(path);
            uploaded.videos.push(video);
            uploaded.paths.extend(paths);
        }
        Err(error) => error!(?path, ?error, "upload_single_file failed, skipping segment"),
    }
}

pub(crate) async fn upload_single_file(
    file_path: &Path,
    context: &UploadContext,
) -> AppResult<Video> {
    upload_single_file_with_progress(file_path, context, |_| true).await
}

/// `max_upload_limit` 没配时，网络类失败下同一分段最多上传几次（含第一次）。
/// `pre_upload` 与分片各自的重试只扛得住十几秒的断网，断得更久就隔一阵从头再传；
/// 6 次的等待共约 12.5 分钟。
const DEFAULT_UPLOAD_ATTEMPTS: u32 = 6;

/// 按 `max_upload_limit`（同一分段最多上传几次，含第一次）算出整段重传几次；0 与 1 都不重传
fn upload_retries(max_upload_limit: Option<u32>) -> u32 {
    max_upload_limit.unwrap_or(DEFAULT_UPLOAD_ATTEMPTS).max(1) - 1
}

/// 第 `retry` 次（从 0 数）整段重传前的等待：30 s 起翻倍，最长 5 分钟
fn retry_delay(retry: u32) -> Duration {
    Duration::from_secs(30 << retry.min(4)).min(Duration::from_secs(300))
}

/// B 站 601 限流后的重传等待：随重试次数递增（10 分钟 → 15 分钟 → 30 分钟 → 1 小时封顶），
/// 限流通常是上传量过大导致的，短间隔反复重试只会一直撞风控
fn rate_limit_retry_delay(retry: u32) -> Duration {
    const LADDER_MINUTES: [u64; 4] = [10, 15, 30, 60];
    let index = (retry as usize).min(LADDER_MINUTES.len() - 1);
    Duration::from_secs(LADDER_MINUTES[index] * 60)
}

async fn upload_owned_file(
    file_path: PathBuf,
    context: &UploadContext,
    retries: u32,
    rate_limit_retries: u32,
) -> AppResult<Video> {
    retry_upload(&file_path, retries, rate_limit_retries, || {
        upload_single_file(&file_path, context)
    })
    .await
}

/// 网络类错误（[`Kind::is_transient`]）按 [`retry_delay`] 等待后重来，最多重来 `retries` 次，
/// 用完返回最后一次的错误；其他错误（限流、风控、本地文件）立即返回。
async fn retry_on_network_error<T, F, Fut>(
    file: &Path,
    retries: u32,
    attempt: F,
) -> AppResult<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = AppResult<T>>,
{
    retry_upload(file, retries, 0, attempt).await
}

/// 整段重传策略：网络类错误最多 `retries` 次，B 站 601 最多 `rate_limit_retries` 次，
/// 其他错误立即返回。
pub(crate) async fn retry_upload<T, F, Fut>(
    file: &Path,
    retries: u32,
    rate_limit_retries: u32,
    mut attempt: F,
) -> AppResult<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = AppResult<T>>,
{
    let mut network_retry = 0;
    let mut rate_limit_retry = 0;
    loop {
        match attempt().await {
            Err(e) if is_network_error(&e) && network_retry < retries => {
                let delay = retry_delay(network_retry);
                network_retry += 1;
                if let Some(task) = TaskObservation::current() {
                    task.retry(delay, &format!("{e:#}"));
                }
                warn!(
                    file = ?file,
                    "上传遇到网络错误，{}s 后整个文件重传（第 {}/{} 次）：{e:#}",
                    delay.as_secs(),
                    network_retry,
                    retries
                );
                tokio::time::sleep(delay).await;
            }
            Err(e) if is_rate_limit_error(&e) && rate_limit_retry < rate_limit_retries => {
                let delay = rate_limit_retry_delay(rate_limit_retry);
                rate_limit_retry += 1;
                if let Some(task) = TaskObservation::current() {
                    task.retry(delay, &format!("{e:#}"));
                }
                warn!(
                    file = ?file,
                    "上传遇到 B 站 601 限流，{}s 后整个文件重传（第 {}/{} 次）：{e:#}",
                    delay.as_secs(),
                    rate_limit_retry,
                    rate_limit_retries
                );
                tokio::time::sleep(delay).await;
            }
            result => return result,
        }
    }
}

fn is_network_error(report: &Report<AppError>) -> bool {
    report
        .frames()
        .filter_map(|frame| frame.downcast_ref::<Kind>())
        .any(Kind::is_transient)
}

fn is_rate_limit_error(report: &Report<AppError>) -> bool {
    if report
        .frames()
        .filter_map(|frame| frame.downcast_ref::<Kind>())
        .any(|kind| matches!(kind, Kind::RateLimit { code: 601, .. }))
    {
        return true;
    }
    // preupload/提交等路径的限流错误可能丢失类型帧、只剩展示文本：按文本兜底识别，
    // 覆盖 601（上传视频过快）与提交阶段的"您投稿的频率过快"
    let text = format!("{report:#}");
    text.contains("upload rate limit (code: 601)")
        || text.contains("上传视频过快")
        || text.contains("您投稿的频率过快")
}

/// 同 [`upload_single_file`]，每一分块收到 UPOS 成功确认后回调 `progress`；
/// 回调返回 `false` 时不再传后面的分块，上传以错误结束。
pub(crate) async fn upload_single_file_with_progress(
    file_path: &Path,
    context: &UploadContext,
    progress: impl Fn(usize) -> bool + Send + Sync,
) -> AppResult<Video> {
    upload_observed_file(file_path, context, progress, true).await
}

/// Completed renders already have their final audio; uploading must not rewrite that artifact.
pub(crate) async fn upload_prepared_file_with_progress(
    file_path: &Path,
    context: &UploadContext,
    progress: impl Fn(usize) -> bool + Send + Sync,
) -> AppResult<Video> {
    upload_observed_file(file_path, context, progress, false).await
}
async fn upload_observed_file(
    file_path: &Path,
    context: &UploadContext,
    progress: impl Fn(usize) -> bool + Send + Sync,
    repair_audio: bool,
) -> AppResult<Video> {
    let name = file_path.file_name().unwrap_or_default().to_string_lossy();
    let observation = TaskObservation::current().map(|task| {
        task.file(
            &name,
            std::fs::metadata(file_path)
                .ok()
                .map(|metadata| metadata.len()),
        )
    });
    let result = upload_file_inner(
        file_path,
        context,
        &progress,
        observation.as_ref(),
        repair_audio,
    )
    .await;
    if let Some(observation) = observation {
        observation.finish(
            result
                .as_ref()
                .err()
                .map(|error| format!("{error:#}"))
                .as_deref(),
        );
    }
    result
}

struct ConfirmedProgress<'a, F> {
    progress: &'a F,
    observation: Option<&'a FileObservation>,
}
impl<F: Fn(usize) -> bool + Send + Sync> UploadObserver for ConfirmedProgress<'_, F> {
    fn can_upload(&self) -> bool {
        (self.progress)(0)
    }
    fn chunk_confirmed(&self, part_number: usize, bytes: usize) -> bool {
        if let Some(observation) = self.observation {
            observation.confirmed(part_number, bytes);
        }
        (self.progress)(bytes)
    }
    fn chunk_confirmed_range(&self, _part_number: usize, start: u64, bytes: usize) -> bool {
        if let Some(observation) = self.observation {
            observation.confirmed_range(start, bytes);
        }
        (self.progress)(bytes)
    }
    fn chunk_request_started(&self) {
        if let Some(file) = self.observation {
            file.request_activity(true);
        }
    }
    fn chunk_request_finished(&self) {
        if let Some(file) = self.observation {
            file.request_activity(false);
        }
    }
    fn chunk_retry(&self, _part_number: usize) {
        if let Some(observation) = self.observation {
            observation.retry();
        }
    }
}
async fn upload_file_inner(
    file_path: &Path,
    context: &UploadContext,
    progress: &(impl Fn(usize) -> bool + Send + Sync),
    observation: Option<&FileObservation>,
    repair_audio: bool,
) -> AppResult<Video> {
    if crate::server::common::processing::masking::is_unmasked(file_path) {
        return Err(AppError::Custom("未遮挡录像禁止上传，请先完成画面遮挡".into()).into());
    }
    let task = TaskObservation::current();
    if repair_audio {
        if let Some(task) = &task {
            task.phase("preparing_file");
        }
        prepare_upload_audio(file_path).await?;
    }
    // 音频准备、等下一段、网络退避和提交稿件都不消费传输槽。
    if let Some(task) = &task {
        task.phase("waiting_slot");
    }
    let _slot = session_transfer_slot().await;
    if let Some(task) = &task {
        task.phase("uploading");
    }
    let video_path = file_path;
    let UploadContext {
        bilibili,
        line,
        threads: limit,
        client,
    } = context;

    info!(
        "开始上传文件：{:?}",
        video_path
            .canonicalize()
            .change_context(AppError::Unknown)?
            .to_str()
    );
    info!("线路选择：{line:?}");
    let video_file = VideoFile::new(video_path).change_context(AppError::Unknown)?;
    let total_size = video_file.total_size;
    if let Some(observation) = observation {
        observation.total_bytes(total_size);
    }
    let file_name = video_file.file_name.clone();
    let uploader = line
        .pre_upload(bilibili, video_file)
        .await
        .change_context(AppError::Unknown)?;

    let instant = Instant::now();

    let video = uploader
        .upload_with_observer(
            client.clone(),
            *limit,
            |vs| {
                vs.map(|vs| {
                    let chunk = vs?;
                    let len = chunk.len();
                    Ok((chunk, len))
                })
            },
            Some(&ConfirmedProgress {
                progress,
                observation,
            }),
        )
        .await
        .change_context(AppError::Unknown)?;
    let t = instant.elapsed().as_millis();
    info!(
        "Upload completed: {file_name} => cost {:.2}s, {:.2} MB/s.",
        t as f64 / 1000.,
        total_size as f64 / 1000. / t as f64
    );
    Ok(video)
}

/// 默认走 Web：app 接口会拿第一个标签自动参加活动（转载稿因此 21071，#1762），也更容易被风控（21566）
fn parse_submit_option(submit_api: Option<&str>) -> SubmitOption {
    submit_api
        .and_then(|submit| SubmitOption::from_str(submit).ok())
        .unwrap_or(SubmitOption::Web)
}

pub async fn submit_to_bilibili(
    bilibili: &BiliBili,
    studio: &Studio,
    submit_api: Option<&str>,
) -> AppResult<ResponseData> {
    if let Some(task) = TaskObservation::current() {
        task.submitting().await;
    }

    let submit_option = parse_submit_option(submit_api);

    let result = match submit_option {
        SubmitOption::BCutAndroid => bilibili
            .submit_by_bcut_android(studio, None)
            .await
            .change_context(AppError::Unknown)?,
        SubmitOption::Web => bilibili
            .submit_by_web(studio, None)
            .await
            .change_context(AppError::Unknown)?,
        _ => bilibili
            .submit_by_app(studio, None)
            .await
            .change_context(AppError::Unknown)?,
    };
    info!("Submit successful");
    if let Some(task) = TaskObservation::current() {
        if let Some(bvid) = result
            .data
            .as_ref()
            .and_then(|data| data.get("bvid"))
            .and_then(serde_json::Value::as_str)
        {
            task.bvid(bvid);
        }
        task.phase("processing");
    }
    Ok(result)
}

pub async fn edit_to_bilibili(
    bilibili: &BiliBili,
    studio: &Studio,
    submit_api: Option<&str>,
) -> AppResult<serde_json::Value> {
    if let Some(task) = TaskObservation::current() {
        task.submitting().await;
    }
    let submit_option = parse_submit_option(submit_api);

    let result = match submit_option {
        SubmitOption::Web => bilibili
            .edit_by_web(studio)
            .await
            .change_context(AppError::Unknown)?,
        _ => bilibili
            .edit_by_app(studio, None)
            .await
            .change_context(AppError::Unknown)?,
    };
    info!("Edit successful");
    if let Some(task) = TaskObservation::current() {
        task.phase("processing");
    }
    Ok(result)
}

pub(crate) fn aid_from_submit(ret: &ResponseData) -> AppResult<u64> {
    ret.data
        .as_ref()
        .and_then(|v| v.get("aid"))
        .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|i| i as u64)))
        .ok_or_else(|| AppError::Custom("投稿成功但未返回 aid".into()).into())
}

/// 边录边传：把内存分片流上传到 UPOS，并发度遵循配置的 `threads`。
pub(crate) async fn upload_byte_stream_parts<S>(
    context: &UploadContext,
    parcel: StreamParcel,
    stream: S,
    observation: Option<FileObservation>,
) -> AppResult<UploadedStream>
where
    S: Stream<Item = biliup::error::Result<(Bytes, usize)>>,
{
    let file_name = parcel.file_name().to_string();
    let total_size = parcel.total_size();
    info!("开始流式上传：{file_name} ({total_size} bytes)");
    info!("线路选择：{:?}", context.line);
    let instant = Instant::now();
    let progress = |_| true;
    let uploaded = parcel
        .upload_parts_with_observer(
            context.client.clone(),
            context.threads.max(1),
            stream,
            Some(&ConfirmedProgress {
                progress: &progress,
                observation: observation.as_ref(),
            }),
        )
        .await
        .change_context(AppError::Unknown);
    if let Some(observation) = &observation
        && let Ok(uploaded) = &uploaded
    {
        observation.total_bytes(uploaded.uploaded_size());
    }
    let uploaded = uploaded?;
    let t = instant.elapsed().as_millis().max(1);
    info!(
        "Stream parts uploaded: {file_name} => cost {:.2}s, {:.2} MB/s.",
        t as f64 / 1000.,
        uploaded.uploaded_size() as f64 / 1000. / t as f64
    );
    Ok(uploaded)
}

pub(crate) async fn complete_byte_stream(
    uploaded: UploadedStream,
    observation: Option<&FileObservation>,
) -> AppResult<Video> {
    let result = uploaded.complete().await.change_context(AppError::Unknown);
    if let Some(observation) = observation {
        observation.finish(
            result
                .as_ref()
                .err()
                .map(|error| format!("{error:#}"))
                .as_deref(),
        );
    }
    result
}

// 解析投稿的「转载来源」(source) 字段。
// 前端表单留空时会把 copyright_source 提交为空字符串 `Some("")`，
// 若直接透传则 B 站接口收到空 source，且不会回退到直播间地址。
// 这里把 None 以及空白字符串都视作「未填写」，统一回退到直播间地址，
pub(crate) fn resolve_source(copyright_source: Option<&str>, fallback_url: &str) -> String {
    match copyright_source.map(str::trim) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => fallback_url.to_string(),
    }
}

/// 把配置里的 `dtime` 转成 B 站要求的 10 位 Unix 时间戳。
///
/// Web UI / Python 版存的是**延迟秒数**（提交后再等这么久公开），B 站接口要的是绝对时间。
/// 已经是 Unix 时间戳（≥ 1_000_000_000）的值原样透传，避免 CLI `--dtime` 被加两次。
pub(crate) fn scheduled_publish_ts(dtime: Option<u32>, now_unix: u64) -> Option<u32> {
    let value = dtime?;
    const UNIX_TS_FLOOR: u32 = 1_000_000_000; // 2001-09-09
    let ts = if value >= UNIX_TS_FLOOR {
        value as u64
    } else {
        now_unix.saturating_add(value as u64)
    };
    u32::try_from(ts).ok()
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

const CREDIT_PLACEHOLDER: &str = "@credit";

/// 读出模板里能用的 credits：用户名去掉首尾空白和误填的 `@`，uid 必须是纯数字。
/// 不合格的项跳过并告警，不占用 `@credit` 占位符，免得一项填错让整次投稿被 B 站拒掉。
fn template_credits(credits: Option<&serde_json::Value>) -> Vec<TemplateCredit> {
    let Some(serde_json::Value::Array(items)) = credits else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let credit = serde_json::from_value::<TemplateCredit>(item.clone())
                .inspect_err(|e| warn!(credit = %item, error = %e, "忽略无法解析的简介 @ 配置"))
                .ok()?;
            let username = credit.username.trim().trim_start_matches('@').trim();
            let uid = credit.uid.trim();
            if username.is_empty() || uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
                warn!(credit = %item, "忽略用户名为空或 uid 不是数字的简介 @ 配置");
                return None;
            }
            Some(TemplateCredit {
                username: username.to_string(),
                uid: uid.to_string(),
            })
        })
        .collect()
}

/// 把简介里的 `@credit` 依次换成 `credits`，返回纯文本简介和 B 站的 `desc_v2`。
///
/// 形状与旧 Python 版 `creditsToDesc_v2` 一致（B 站已长期接受）：纯文本里写成
/// `@用户名` 加两个空格；`desc_v2` 里被 @ 的用户是 `type: 2` 节点，其后的文本节点前补一个空格。
/// 与旧版不同的是不产出空文本节点——`@credit` 在开头时，B 站对开头的空 `type: 1`
/// 节点报 21010。没有 credits 或简介里没有占位符时返回 `None`，简介原样提交。
fn credits_to_desc_v2(desc: &str, credits: &[TemplateCredit]) -> Option<(String, Vec<Credit>)> {
    if credits.is_empty() || !desc.contains(CREDIT_PLACEHOLDER) {
        return None;
    }
    fn push_text(nodes: &mut Vec<Credit>, text: &str, after_mention: bool) {
        if text.is_empty() {
            return;
        }
        let raw_text = if after_mention {
            format!(" {text}")
        } else {
            text.to_string()
        };
        nodes.push(Credit {
            type_id: 1,
            raw_text,
            biz_id: Some(String::new()),
        });
    }

    let mut plain = String::with_capacity(desc.len());
    let mut nodes = Vec::new();
    let mut rest = desc;
    let mut used = 0;
    for credit in credits {
        let Some(pos) = rest.find(CREDIT_PLACEHOLDER) else {
            break;
        };
        let before = &rest[..pos];
        push_text(&mut nodes, before, used > 0);
        plain.push_str(before);
        plain.push('@');
        plain.push_str(&credit.username);
        plain.push_str("  ");
        nodes.push(Credit {
            type_id: 2,
            raw_text: credit.username.clone(),
            biz_id: Some(credit.uid.clone()),
        });
        rest = &rest[pos + CREDIT_PLACEHOLDER.len()..];
        used += 1;
    }
    push_text(&mut nodes, rest, true);
    plain.push_str(rest);

    if used < credits.len() {
        warn!(
            credits = credits.len(),
            placeholders = used,
            "简介里的 @credit 少于 credits，多出的 credits 未使用"
        );
    } else if rest.contains(CREDIT_PLACEHOLDER) {
        warn!(
            credits = credits.len(),
            "简介里的 @credit 多于 credits，多出的占位符按原文提交"
        );
    }
    Some((plain, nodes))
}

/// 按模板的 credits 展开简介里的 `@credit`，返回提交用的简介和 `desc_v2`
/// （没有可用的 credits 或占位符时为 `None`，简介原样返回）。
pub(crate) fn desc_with_credits(
    desc: String,
    credits: Option<&serde_json::Value>,
) -> (String, Option<Vec<Credit>>) {
    match credits_to_desc_v2(&desc, &template_credits(credits)) {
        Some((plain, nodes)) => (plain, Some(nodes)),
        None => (desc, None),
    }
}

pub(crate) async fn build_studio(
    upload_config: &UploadStreamer,
    bilibili: &BiliBili,
    videos: Vec<Video>,
    recorder: &Recorder,
) -> AppResult<Studio> {
    let mut studio = studio_from_template(upload_config, videos, recorder);
    // 处理封面上传。
    //
    // 这里必须“读不到就退化成不带封面”，不能把本地路径原样交给投稿接口：
    // 投稿接口只会校验这个字符串是不是可用的图片地址，本地路径会被判为
    // “该封面地址不合法”（21008），导致整次投稿失败、视频白传一遍。
    // 相对路径按进程工作目录解析，日志里一并打出 cwd，方便定位封面脚本
    // 究竟把封面写到了哪里。
    if !studio.cover.is_empty() {
        match tokio::fs::read(&studio.cover).await {
            Ok(bytes) => match bilibili.cover_up(&bytes).await {
                Ok(url) => studio.cover = url,
                Err(e) => {
                    error!(e=?e, cover=%studio.cover, "封面上传失败，本次投稿改用 B 站默认封面");
                    studio.cover.clear();
                }
            },
            Err(e) => {
                let cwd = std::env::current_dir()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                error!(
                    e=?e,
                    cover=%studio.cover,
                    cwd=%cwd,
                    "封面文件不存在或不可读（请确认 downloaded_processor 已生成该文件），本次投稿改用 B 站默认封面"
                );
                studio.cover.clear();
            }
        }
    }

    Ok(studio)
}

/// 按上传模板拼出稿件；`cover` 还是本地路径，由调用方上传。
pub(crate) fn studio_from_template(
    upload_config: &UploadStreamer,
    videos: Vec<Video>,
    recorder: &Recorder,
) -> Studio {
    let (desc, desc_v2) = desc_with_credits(
        recorder.format(&upload_config.description.clone().unwrap_or_default()),
        upload_config.credits.as_ref(),
    );
    // B 站稿件标题上限 80 字。标题模板带上视频原标题后很容易超限，超了投稿会直接报错，
    // 这里按字符数截断（与上传文件名用的 `Video::truncate_title` 同一套规则）。
    let title = Video::truncate_title(&recorder.format_title(), 80);
    Studio::builder()
        .desc(desc)
        .maybe_dtime(scheduled_publish_ts(upload_config.dtime, now_unix()))
        .maybe_copyright(upload_config.copyright)
        .cover(upload_config.cover_path.clone().unwrap_or_default())
        .dynamic(upload_config.dynamic.clone().unwrap_or_default())
        .source(resolve_source(
            upload_config.copyright_source.as_deref(),
            &recorder.streamer_info.url,
        ))
        .tag(upload_config.tags.join(","))
        .maybe_tid(upload_config.tid)
        .maybe_tid_v2(upload_config.tid_v2)
        .title(title)
        .videos(videos)
        .dolby(upload_config.dolby.unwrap_or_default())
        .lossless_music(upload_config.hires.unwrap_or(0))
        .no_reprint(upload_config.no_reprint.unwrap_or_default())
        .charging_pay(upload_config.charging_pay.unwrap_or_default())
        .up_close_reply(upload_config.up_close_reply.unwrap_or_default())
        .up_selection_reply(upload_config.up_selection_reply.unwrap_or_default())
        .up_close_danmu(upload_config.up_close_danmu.unwrap_or_default())
        .maybe_is_only_self(upload_config.is_only_self)
        .maybe_desc_v2(desc_v2)
        .extra_fields(
            serde_json::from_str(&upload_config.extra_fields.clone().unwrap_or_default())
                .unwrap_or_default(), // 处理额外字段
        )
        .build()
}

pub async fn execute_postprocessor(video_paths: Vec<PathBuf>, ctx: &Context) -> AppResult<()> {
    // Like the Python handler, callbacks gate all file operations, regardless
    // of their position in the postprocessor list (including after an rm).
    super::webhook::notify(ctx, None).await?;
    if video_paths.is_empty() {
        return Ok(());
    }
    let default = [HookStep::Remove("rm".into())];
    let processor: Vec<_> = ctx
        .live_streamer()
        .postprocessor
        .as_deref()
        .unwrap_or(&default)
        .iter()
        .filter(|step| !matches!(step, HookStep::Webhook { .. }))
        .cloned()
        .collect();
    let paths: Vec<&Path> = video_paths.iter().map(|p| p.as_path()).collect();
    let retention = Retention::after_upload(ctx.pool().clone(), &ctx.config());
    process_video(&paths, &processor, Some(&retention)).await?;
    Ok(())
}

pub async fn upload(
    cookie_file: impl AsRef<Path>,
    proxy: Option<&str>,
    line: Option<UploadLine>,
    video_paths: &[PathBuf],
    limit: usize,
) -> AppResult<(BiliBili, Vec<Video>)> {
    if video_paths
        .iter()
        .any(|path| crate::server::common::processing::masking::is_unmasked(path))
    {
        return Err(AppError::Custom("未遮挡录像禁止上传，请先完成画面遮挡".into()).into());
    }
    let proxy = crate::uploader::normalize_proxy(proxy)?;
    let bilibili = login_by_cookies(&cookie_file, proxy).await;
    let bilibili = match bilibili {
        Err(Kind::IO(_)) => bilibili.change_context_lazy(|| {
            AppError::Custom(format!(
                "open cookies file: {}",
                &cookie_file.as_ref().to_string_lossy()
            ))
        })?,
        _ => bilibili.change_context_lazy(|| AppError::Unknown)?,
    };

    let client = build_server_upload_client(proxy)?;
    let mut videos = Vec::new();
    let line = select_upload_line(&client.client, line).await;
    let context = UploadContext {
        bilibili: bilibili.clone(),
        line,
        threads: limit,
        client,
    };
    for video_path in video_paths {
        videos.push(upload_single_file(video_path, &context).await?);
    }

    Ok((bilibili, videos))
}

fn build_server_upload_client(proxy: Option<&str>) -> AppResult<StatelessClient> {
    crate::uploader::build_stateless_client(reqwest::header::HeaderMap::new(), proxy)
}

#[cfg(test)]
mod tests {
    use super::*;
    mod downloaded;

    mod cleanup;

    fn observed_test_context(
        observations: Arc<crate::server::common::upload_observation::UploadObservations>,
    ) -> Context {
        use crate::server::infrastructure::context::Worker;
        use crate::server::infrastructure::models::live_streamer::LiveStreamer;
        use crate::server::infrastructure::models::upload_streamer::UploadStreamer;
        let streamer: LiveStreamer = serde_json::from_value(serde_json::json!({
            "id": 1, "url": "https://www.douyu.com/1", "remark": "test"
        }))
        .unwrap();
        let template = UploadStreamer {
            id: 1,
            template_name: "test template".into(),
            title: Some("title".into()),
            tid: Some(1),
            tid_v2: None,
            copyright: Some(1),
            copyright_source: None,
            cover_path: None,
            description: None,
            dynamic: None,
            dtime: None,
            dolby: None,
            hires: None,
            charging_pay: None,
            no_reprint: None,
            is_only_self: None,
            uploader: None,
            user_cookie: Some("cookies.json".into()),
            tags: vec![],
            credits: None,
            up_selection_reply: None,
            up_close_reply: None,
            up_close_danmu: None,
            extra_fields: None,
        };
        let pool = sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let worker = Arc::new(
            Worker::new(
                streamer,
                Some(template),
                Arc::new(std::sync::RwLock::new(Config::default())),
                Default::default(),
            )
            .with_upload_observations(observations),
        );
        let live: biliup::downloader::live::LiveStream = serde_json::from_value(serde_json::json!({
            "name": "test", "url": "https://www.douyu.com/1", "title": "test", "date": chrono::Utc::now(),
            "live_cover_url": "", "raw_stream_url": "", "platform": "douyu", "stream_headers": {}, "suffix": "flv",
            "danmaku": null, "downloader_hint": "StreamGears", "runtime_options": null,
        })).unwrap();
        Context::new(1, worker, pool, live)
    }

    fn test_context(config: Config) -> Context {
        use crate::server::infrastructure::context::Worker;
        use crate::server::infrastructure::models::live_streamer::LiveStreamer;
        let streamer: LiveStreamer = serde_json::from_value(serde_json::json!({
            "id": 1, "url": "https://www.douyu.com/1", "remark": "test"
        }))
        .unwrap();
        let worker = Arc::new(Worker::new(
            streamer,
            None,
            Arc::new(std::sync::RwLock::new(config)),
            Default::default(),
        ));
        let live: biliup::downloader::live::LiveStream =
            serde_json::from_value(serde_json::json!({
                "name": "test", "url": "https://www.douyu.com/1", "title": "test",
                "date": chrono::Utc::now(), "live_cover_url": "", "raw_stream_url": "",
                "platform": "douyu", "stream_headers": {}, "suffix": "flv",
                "danmaku": null, "downloader_hint": "StreamGears", "runtime_options": null,
            }))
            .unwrap();
        Context::new(
            1,
            worker,
            sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap(),
            live,
        )
    }

    #[tokio::test]
    async fn automatic_and_sync_entry_helpers_register_real_scheduler_sources() {
        use crate::server::common::upload_observation::UploadObservations;
        let pool = sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let observations = UploadObservations::new(pool);
        let ctx = observed_test_context(observations.clone());
        for (source, scheduler_group) in [("automatic", "automatic-pool"), ("sync", "sync")] {
            let guard =
                observe_context(&ctx, source, scheduler_group, source == "automatic").unwrap();
            let detail = observations
                .detail_cached(guard.observation().id())
                .unwrap();
            assert_eq!(detail.task.source, source);
            assert_eq!(detail.task.scheduler_group, scheduler_group);
            guard.finish("cancelled", None, None);
        }
    }

    #[tokio::test]
    async fn mosaic_malformed_empty_failed_and_disabled_recovery_never_upload_raw() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        for (i, value) in [
            json!({"enabled": true, "regions": []}),
            json!({"enabled": "yes"}),
            json!({"enabled": true, "regions": [{"id":"x", "x":0.1,"y":0.1,"width":0.2,"height":0.2,"effectType":"mosaic","strength":16}]}),
            json!({"enabled": false, "regions": []}),
        ].into_iter().enumerate() {
            let path = dir.path().join(if i == 3 {
                format!("bad-{i}.unmasked.flv")
            } else { format!("bad-{i}.flv.unmasked") });
            std::fs::write(&path, b"raw recording").unwrap();
            let config = Config {
mosaic_config: Some(value),
..Default::default()
};
            let ctx = test_context(config);
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let result = pipeline_upload_videos(
                futures::stream::iter([SegmentInfo::new(path.clone(), None, None, 0)]),
                &[], &ctx,
                |_| { calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst); async { Ok(Video::new("raw")) } },
            ).await.unwrap();
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(result.videos.is_empty());
            assert!(result.paths.is_empty(), "failed segments cannot reach postprocessors");
            assert_eq!(std::fs::read(&path).unwrap(), b"raw recording");
            assert!(!crate::server::common::processing::masking::masked_path(&path).exists());
        }
    }

    #[tokio::test]
    async fn mosaic_no_upload_waits_for_recorder_and_updates_published_paths() {
        use crate::server::core::downloader::SegmentReady;
        use futures::FutureExt;
        use serde_json::json;
        use std::process::Stdio;
        if crate::tools::ffmpeg_command()
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .is_err()
        {
            crate::tools::note_skipped_test("FFmpeg unavailable");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let name = format!(
            "recording-{}",
            dir.path().file_name().unwrap().to_string_lossy()
        );
        let raw = dir.path().join(format!("{name}.unmasked.flv"));
        // 流水线存相对工作目录的路径；TempPath 会把相对路径解析成绝对路径用于清理。
        let relative = PathBuf::from(crate::server::common::processing::OUTPUT_DIR)
            .join("1")
            .join(format!("{name}.flv"));
        let published = tempfile::TempPath::try_from_path(&relative).unwrap();
        let status = crate::tools::ffmpeg_command()
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=white:s=64x64:d=0.2",
                "-c:v",
                "libx264",
                "-f",
                "flv",
                "-y",
            ])
            .arg(&raw)
            .status()
            .await
            .unwrap();
        if !status.success() {
            crate::tools::note_skipped_test("FFmpeg libx264 unavailable");
            return;
        }
        let config = Config {
            filtering_threshold: 0,
            mosaic_config: Some(
                json!({"enabled": true, "regions": [{"id":"solid","x":0.25,"y":0.25,"width":0.5,"height":0.5,"effectType":"solid","strength":0,"color":"#000000"}]}),
            ),
            ..Default::default()
        };
        let ctx = test_context(config);
        // The fixture needs only the persistence tables used by the processing
        // pipeline, avoiding a network/real uploader dependency in this test.
        // This test inspects the retained result; absent postprocessor now
        // deliberately invokes the v1.0.7 default cleanup.
        let mut room = ctx.live_streamer().clone();
        room.postprocessor = Some(vec![]);
        let worker = crate::server::infrastructure::context::Worker::new(
            room,
            None,
            Arc::new(std::sync::RwLock::new(ctx.config())),
            Default::default(),
        );
        let ctx = Context::new(
            ctx.id(),
            Arc::new(worker),
            ctx.pool().clone(),
            ctx.live_stream().clone(),
        );
        sqlx::raw_sql("CREATE TABLE segments (id INTEGER PRIMARY KEY, session_id INTEGER, path TEXT, bytes INTEGER, index_path TEXT, danmaku_path TEXT, start_ms INTEGER NOT NULL DEFAULT 0, end_ms INTEGER DEFAULT 200, recorded_at_ms INTEGER); CREATE TABLE filelist (id INTEGER PRIMARY KEY, file TEXT, session_id INTEGER)")
            .execute(ctx.pool()).await.unwrap();
        sqlx::query("INSERT INTO segments (session_id, path) VALUES (1, ?)")
            .bind(raw.to_string_lossy().as_ref())
            .execute(ctx.pool())
            .await
            .unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let mut event = SegmentInfo::new(raw.clone(), None, None, 0);
        event.ready = Some(SegmentReady(
            async move {
                let _ = ready_rx.await;
            }
            .boxed()
            .shared(),
        ));
        let (tx, rx) = async_channel::unbounded();
        tx.send(event).await.unwrap();
        drop(tx);
        let task_ctx = ctx.clone();
        let task =
            tokio::spawn(
                async move { process_without_upload(rx.inspect(|_| {}), &task_ctx).await },
            );
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            !task.is_finished(),
            "masking must await the recorder/index barrier"
        );
        assert!(raw.exists());
        ready_tx.send(()).unwrap();
        task.await.unwrap().unwrap();
        assert!(published.exists());
        assert!(!raw.exists());
        let path: String = sqlx::query_scalar("SELECT path FROM segments")
            .fetch_one(ctx.pool())
            .await
            .unwrap();
        assert_eq!(path, relative.to_string_lossy());
        let path: String = sqlx::query_scalar("SELECT file FROM filelist")
            .fetch_one(ctx.pool())
            .await
            .unwrap();
        assert_eq!(path, relative.to_string_lossy());
        let cached: Option<String> = sqlx::query_scalar("SELECT index_path FROM segments")
            .fetch_one(ctx.pool())
            .await
            .unwrap();
        assert!(cached.is_some(), "masked FLV indexes must be rebuilt");
        crate::server::workbench::index::remove(&published);
    }

    #[tokio::test]
    async fn mosaic_small_retained_segments_are_masked_before_filtering_and_never_uploaded() {
        use crate::server::common::download::SegmentEventProcessor;
        use crate::server::infrastructure::connection_pool::ConnectionManager;
        use crate::server::workbench::store;
        use serde_json::json;
        use std::process::Stdio;
        if crate::tools::ffmpeg_command()
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .is_err()
        {
            crate::tools::note_skipped_test("FFmpeg unavailable");
            return;
        }
        for pinned in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let name = format!(
                "small-{}",
                dir.path().file_name().unwrap().to_string_lossy()
            );
            let raw = dir.path().join(format!("{name}.unmasked.flv"));
            let relative = PathBuf::from(crate::server::common::processing::OUTPUT_DIR)
                .join("1")
                .join(format!("{name}.flv"));
            let published = tempfile::TempPath::try_from_path(&relative).unwrap();
            let status = crate::tools::ffmpeg_command()
                .args([
                    "-nostdin",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=white:s=64x64:d=0.2",
                    "-c:v",
                    "libx264",
                    "-f",
                    "flv",
                    "-y",
                ])
                .arg(&raw)
                .status()
                .await
                .unwrap();
            if !status.success() {
                crate::tools::note_skipped_test("FFmpeg libx264 unavailable");
                return;
            }
            let original_bytes = std::fs::metadata(&raw).unwrap().len();
            assert!(original_bytes < 20_000_000);
            let config = Config {
                filtering_threshold: 20,
                mosaic_config: Some(json!({"enabled":true,"regions":[{
                    "id":"solid","x":0.25,"y":0.25,"width":0.5,"height":0.5,
                    "effectType":"solid","strength":0,"color":"#000000"
                }]})),
                ..Default::default()
            };
            let base = test_context(config);
            let pool =
                ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
                    .await
                    .unwrap();
            sqlx::query("INSERT INTO stream_sessions (id,name,url,title,date,live_cover_path,started_at,ended_at) VALUES (1,'test','https://www.douyu.com/1','test','2026-10-09 00:00:00','',1,2)")
                .execute(&pool).await.unwrap();
            let segment_id = store::insert_segment(&pool, 1, raw.to_str().unwrap(), "flv", 0, 0)
                .await
                .unwrap();
            sqlx::query("UPDATE segments SET state='finished',end_ms=200,pin_count=? WHERE id=?")
                .bind(if pinned { 1 } else { 0 })
                .bind(segment_id)
                .execute(&pool)
                .await
                .unwrap();
            let ctx = Context::new(
                1,
                base.worker().clone(),
                pool.clone(),
                base.live_stream().clone(),
            );
            let (uploader, messages) = async_channel::unbounded();
            let mut processor = SegmentEventProcessor::new(uploader, ctx.clone());
            processor
                .process(SegmentInfo::new(raw.clone(), None, None, 0), async {})
                .unwrap();
            let (segments, _, _) = messages.try_recv().unwrap().into_parts();
            drop(processor);
            let upload_calls = std::sync::atomic::AtomicUsize::new(0);
            let result = pipeline_upload_videos(segments, &[], &ctx, |_| {
                upload_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Ok(Video::new("must-not-upload")) }
            })
            .await
            .unwrap();
            assert_eq!(upload_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(
                result.paths.is_empty(),
                "filtered video must never reach postprocessors"
            );
            assert!(!raw.exists());
            assert_eq!(published.exists(), pinned);
            let (path, state): (String, String) =
                sqlx::query_as("SELECT path,state FROM segments WHERE id=?")
                    .bind(segment_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(path, relative.to_string_lossy());
            assert_eq!(state, if pinned { "pending_delete" } else { "deleted" });
            if pinned {
                let frame = crate::tools::ffmpeg_command()
                    .args(["-nostdin", "-loglevel", "error", "-i"])
                    .arg(&published)
                    .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
                    .output()
                    .await
                    .unwrap();
                assert!(frame.status.success());
                let pixel =
                    |x: usize, y: usize| &frame.stdout[(y * 64 + x) * 3..(y * 64 + x) * 3 + 3];
                assert!(
                    pixel(20, 20).iter().all(|c| *c < 30),
                    "retained small segment must contain the mask"
                );
                assert!(pixel(5, 5).iter().all(|c| *c > 220));
            }
            crate::server::workbench::index::remove(&published);
        }
    }

    /// 断网时上传得到的错误：连接被拒与 DNS 解析失败同属连接错误
    async fn network_error() -> Report<AppError> {
        let error = biliup::http_client()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .unwrap_err();
        Report::new(Kind::from(error)).change_context(AppError::Unknown)
    }

    #[tokio::test(start_paused = true)]
    async fn network_errors_retry_the_whole_file_until_it_goes_through() {
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let started = tokio::time::Instant::now();
        let result = retry_on_network_error(Path::new("a.flv"), upload_retries(None), || async {
            match attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 | 1 => Err(network_error().await),
                _ => Ok("uploaded"),
            }
        })
        .await;

        assert_eq!(result.unwrap(), "uploaded");
        assert_eq!(attempts.into_inner(), 3);
        assert_eq!(started.elapsed().as_secs(), 30 + 60);
    }

    #[tokio::test(start_paused = true)]
    async fn network_retries_are_bounded() {
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let started = tokio::time::Instant::now();
        let result: AppResult<()> =
            retry_on_network_error(Path::new("a.flv"), upload_retries(None), || async {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(network_error().await)
            })
            .await;

        assert!(is_network_error(&result.unwrap_err()));
        assert_eq!(attempts.into_inner(), 6);
        assert_eq!(started.elapsed().as_secs(), 30 + 60 + 120 + 240 + 300);
    }

    #[test]
    fn retry_delays_double_from_30_seconds_up_to_5_minutes() {
        let delays: Vec<u64> = (0..7).map(|n| retry_delay(n).as_secs()).collect();
        assert_eq!(delays, [30, 60, 120, 240, 300, 300, 300]);
        assert_eq!(retry_delay(u32::MAX).as_secs(), 300);
    }

    #[test]
    fn rate_limit_retry_delay_follows_ladder() {
        let delays: Vec<u64> = (0..5).map(|n| rate_limit_retry_delay(n).as_secs()).collect();
        assert_eq!(delays, [10 * 60, 15 * 60, 30 * 60, 60 * 60, 60 * 60]);
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_601_retries_follow_ladder_and_can_be_disabled() {
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let started = tokio::time::Instant::now();
        let result: AppResult<()> = retry_upload(Path::new("a.flv"), 0, 2, || async {
            let n = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n < 2 {
                Err(Report::new(Kind::RateLimit {
                    code: 601,
                    message: "upload too fast".into(),
                })
                .change_context(AppError::Unknown))
            } else {
                Ok(())
            }
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(attempts.into_inner(), 3);
        assert_eq!(started.elapsed().as_secs(), 10 * 60 + 15 * 60);

        // 重试耗尽后返回原始限流错误
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let result: AppResult<()> = retry_upload(Path::new("a.flv"), 0, 2, || async {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(Report::new(Kind::RateLimit {
                code: 601,
                message: "upload too fast".into(),
            })
            .change_context(AppError::Unknown))
        })
        .await;
        let error = result.unwrap_err();
        assert!(is_rate_limit_error(&error));
        assert_eq!(attempts.into_inner(), 3);

        // 0 次遇到 601 立即失败，不等待
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let started = tokio::time::Instant::now();
        let result: AppResult<()> = retry_upload(Path::new("a.flv"), 6, 0, || async {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(Report::new(Kind::RateLimit {
                code: 601,
                message: "upload too fast".into(),
            })
            .change_context(AppError::Unknown))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(attempts.into_inner(), 1);
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    /// `max_upload_limit` 是同一分段最多上传几次（含第一次），不填为 6 次，0 与 1 都不重试
    #[tokio::test(start_paused = true)]
    async fn max_upload_limit_caps_the_attempts() {
        for (limit, attempts, waited) in [
            (None, 6, 750),
            (Some(0), 1, 0),
            (Some(1), 1, 0),
            (Some(2), 2, 30),
            (Some(8), 8, 750 + 300 + 300),
        ] {
            let count = std::sync::atomic::AtomicU32::new(0);
            let started = tokio::time::Instant::now();
            let result: AppResult<()> =
                retry_on_network_error(Path::new("a.flv"), upload_retries(limit), || async {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err(network_error().await)
                })
                .await;

            assert!(result.is_err());
            assert_eq!(count.into_inner(), attempts, "{limit:?}");
            assert_eq!(started.elapsed().as_secs(), waited, "{limit:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn rejections_and_local_errors_are_not_retried() {
        let rejections: Vec<fn() -> Report<AppError>> = vec![
            || {
                Report::new(Kind::RateLimit {
                    code: 601,
                    message: "上传过快".into(),
                })
                .change_context(AppError::Unknown)
            },
            || {
                Report::new(Kind::Custom(
                    r#"Failed to pre_upload from {"code":406}"#.into(),
                ))
                .change_context(AppError::Unknown)
            },
            || {
                Report::new(std::io::Error::from(std::io::ErrorKind::NotFound))
                    .change_context(AppError::Unknown)
            },
        ];
        for rejection in rejections {
            let attempts = std::sync::atomic::AtomicUsize::new(0);
            let started = tokio::time::Instant::now();
            let result: AppResult<()> =
                retry_on_network_error(Path::new("a.flv"), upload_retries(None), || async {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err(rejection())
                })
                .await;

            assert!(result.is_err());
            assert_eq!(attempts.into_inner(), 1);
            assert_eq!(started.elapsed(), Duration::ZERO);
        }
    }

    /// #1804：第 2 段上传时断网，网络恢复后补传成功，稿件里三段按顺序都在
    #[tokio::test(start_paused = true)]
    async fn a_segment_hit_by_an_outage_stays_in_the_submission() {
        let ctx = test_context(Config::default());
        let offline_attempts = std::sync::atomic::AtomicUsize::new(0);
        let segments = ["seg1.flv", "seg2.flv", "seg3.flv"]
            .iter()
            .enumerate()
            .map(|(i, name)| SegmentInfo::new(PathBuf::from(name), None, None, i))
            .collect::<Vec<_>>();

        let uploaded = pipeline_upload_videos(futures::stream::iter(segments), &[], &ctx, |path| {
            let offline_attempts = &offline_attempts;
            async move {
                retry_on_network_error(&path, upload_retries(None), || async {
                    if path == Path::new("seg2.flv")
                        && offline_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2
                    {
                        return Err(network_error().await);
                    }
                    Ok(Video::new(path.to_str().unwrap()))
                })
                .await
            }
        })
        .await
        .unwrap();

        let names: Vec<_> = uploaded
            .videos
            .iter()
            .map(|v| v.filename.as_str())
            .collect();
        assert_eq!(names, ["seg1.flv", "seg2.flv", "seg3.flv"]);
        assert_eq!(
            uploaded.paths,
            ["seg1.flv", "seg2.flv", "seg3.flv"].map(PathBuf::from)
        );
    }

    #[test]
    fn segment_paths_keeps_video_only_without_danmaku() {
        let video = PathBuf::from("segment.ts");
        let event = SegmentInfo::new(video.clone(), None, None, 0);

        assert_eq!(segment_paths(&event), vec![video]);
    }

    #[test]
    fn segment_paths_keeps_video_then_danmaku_when_present() {
        let video = PathBuf::from("segment.ts");
        let danmaku = PathBuf::from("segment.xml");
        let event = SegmentInfo::new(video.clone(), Some(danmaku.clone()), None, 0);

        assert_eq!(segment_paths(&event), vec![video, danmaku]);
    }

    const LIVE_URL: &str = "https://live.douyin.com/123456";

    #[test]
    fn resolve_source_falls_back_when_none() {
        // 配置文件未提供 copyright_source
        assert_eq!(resolve_source(None, LIVE_URL), LIVE_URL);
    }

    #[test]
    fn resolve_source_falls_back_when_empty_string() {
        // 前端表单留空 -> Some("")，应回退到直播间地址（核心 bug 场景）
        assert_eq!(resolve_source(Some(""), LIVE_URL), LIVE_URL);
    }

    #[test]
    fn resolve_source_falls_back_when_whitespace_only() {
        // 仅空白同样视作未填写
        assert_eq!(resolve_source(Some("   "), LIVE_URL), LIVE_URL);
    }

    #[test]
    fn resolve_source_keeps_user_value_and_trims() {
        // 用户填写了真实来源则保留（并去除首尾空白）
        assert_eq!(
            resolve_source(Some("  https://b23.tv/abc  "), LIVE_URL),
            "https://b23.tv/abc"
        );
    }

    #[test]
    fn scheduled_publish_ts_adds_delay_seconds() {
        // UI 选 4 小时后公开：存 14400，投稿时应写成 now+14400
        assert_eq!(
            scheduled_publish_ts(Some(4 * 3600), 1_700_000_000),
            Some(1_700_000_000 + 4 * 3600)
        );
    }

    #[test]
    fn scheduled_publish_ts_passes_through_unix_timestamp() {
        assert_eq!(
            scheduled_publish_ts(Some(1_700_014_400), 1_700_000_000),
            Some(1_700_014_400)
        );
    }

    #[test]
    fn scheduled_publish_ts_none_stays_none() {
        assert_eq!(scheduled_publish_ts(None, 1_700_000_000), None);
    }

    #[test]
    fn studio_submit_payload_includes_tid_v2_when_set() {
        // submit_by_app / submit_by_web both POST `.json(studio)`; verify body shape.
        let studio: Studio = serde_json::from_value(serde_json::json!({
            "tid": 95,
            "tid_v2": 2102,
            "title": "payload",
            "copyright": 1,
            "up_selection_reply": false,
            "up_close_reply": false,
            "up_close_danmu": false
        }))
        .unwrap();
        let body = serde_json::to_value(&studio).unwrap();
        assert_eq!(body["tid"], 95);
        assert_eq!(body["tid_v2"], 2102);
    }

    #[test]
    fn studio_submit_payload_omits_tid_v2_for_tid_only() {
        let studio: Studio = serde_json::from_value(serde_json::json!({
            "tid": 171,
            "title": "payload",
            "copyright": 1,
            "up_selection_reply": false,
            "up_close_reply": false,
            "up_close_danmu": false
        }))
        .unwrap();
        let body = serde_json::to_value(&studio).unwrap();
        assert_eq!(body["tid"], 171);
        assert!(body.get("tid_v2").is_none());
    }

    #[test]
    fn aid_from_submit_reads_numeric_aid() {
        let ret: ResponseData = serde_json::from_value(serde_json::json!({
            "code": 0,
            "data": {"aid": 12345, "bvid": "BV1xx"},
            "message": "0",
            "ttl": 1
        }))
        .unwrap();
        assert_eq!(aid_from_submit(&ret).unwrap(), 12345);
    }

    #[test]
    fn aid_from_submit_rejects_missing_data() {
        let ret: ResponseData = serde_json::from_value(serde_json::json!({
            "code": 0,
            "data": {},
            "message": "0",
            "ttl": 1
        }))
        .unwrap();
        assert!(aid_from_submit(&ret).is_err());
    }

    #[tokio::test]
    async fn parse_and_select_upload_line_cover_all_sixteen_variants_case_insensitively() {
        use crate::server::common::upload_observation::UploadObservations;
        use clap::ValueEnum;

        let expected = [
            ("bldsa", UploadLine::Bldsa, line::bldsa()),
            ("cnbldsa", UploadLine::Cnbldsa, line::cnbldsa()),
            ("andsa", UploadLine::Andsa, line::andsa()),
            ("atdsa", UploadLine::Atdsa, line::atdsa()),
            ("bda2", UploadLine::Bda2, line::bda2()),
            ("cnbd", UploadLine::Cnbd, line::cnbd()),
            ("anbd", UploadLine::Anbd, line::anbd()),
            ("atbd", UploadLine::Atbd, line::atbd()),
            ("tx", UploadLine::Tx, line::tx()),
            ("cntx", UploadLine::Cntx, line::cntx()),
            ("antx", UploadLine::Antx, line::antx()),
            ("attx", UploadLine::Attx, line::attx()),
            ("txa", UploadLine::Txa, line::txa()),
            ("alia", UploadLine::Alia, line::alia()),
            ("estx", UploadLine::Estx, line::estx()),
            ("akbd", UploadLine::Akbd, line::akbd()),
        ];
        assert_eq!(UploadLine::value_variants().len(), expected.len());

        let client = biliup::http_client();
        let pool = sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let observations = UploadObservations::new(pool);
        let ctx = observed_test_context(observations.clone());

        for (name, variant, expected_line) in expected {
            let upcdn = expected_line.upcdn();
            assert!(parse_upload_line(name) == Some(variant.clone()), "{name}");
            let upper = name.to_ascii_uppercase();
            assert!(
                parse_upload_line(&upper) == Some(variant.clone()),
                "{upper}"
            );
            let padded = format!("  {upper}  ");
            assert!(
                parse_upload_line(&padded) == Some(variant.clone()),
                "{padded}"
            );

            let guard = observe_context(&ctx, "automatic", "automatic-pool", false).unwrap();
            let obs = guard.observation();
            let chosen = obs
                .scope(select_upload_line(&client, parse_upload_line(&upper)))
                .await;
            assert_eq!(chosen.upcdn(), upcdn, "variant {name}");
            let detail = observations.detail_cached(obs.id()).unwrap();
            let recorded_line = detail
                .task
                .upload_line
                .expect("selected_line should record upload_line");
            assert_eq!(recorded_line.name.as_deref(), upcdn);
            assert_eq!(recorded_line.mode, UploadLineMode::Manual);
            guard.finish("cancelled", None, None);
        }

        for auto_or_unknown in ["", "   ", "auto", "AUTO", "  Auto ", "nonexistent-line"] {
            assert!(
                parse_upload_line(auto_or_unknown).is_none(),
                "{auto_or_unknown}"
            );
        }
    }

    #[test]
    fn studio_from_template_wires_hires_to_lossless_music() {
        use crate::server::infrastructure::models::StreamerInfo;

        let date = chrono::DateTime::parse_from_rfc3339("2026-06-15T12:00:00Z")
            .unwrap()
            .to_utc();
        let recorder = Recorder::new(
            None,
            StreamerInfo::new("test", "https://live.bilibili.com/1", "title", date, ""),
        );
        let mut upload_config: UploadStreamer = serde_json::from_value(serde_json::json!({
            "id": 1,
            "template_name": "hires-test",
            "title": "test",
            "tid": 21,
            "copyright": 1,
            "tags": ["music"],
        }))
        .unwrap();

        upload_config.hires = None;
        let default_studio = studio_from_template(&upload_config, Vec::new(), &recorder);
        assert_eq!(default_studio.lossless_music, 0);
        assert_eq!(
            serde_json::to_value(&default_studio).unwrap()["lossless_music"],
            0
        );

        upload_config.hires = Some(0);
        let disabled_studio = studio_from_template(&upload_config, Vec::new(), &recorder);
        assert_eq!(disabled_studio.lossless_music, 0);

        upload_config.hires = Some(1);
        let enabled_studio = studio_from_template(&upload_config, Vec::new(), &recorder);
        assert_eq!(enabled_studio.lossless_music, 1);
        assert_eq!(
            serde_json::to_value(&enabled_studio).unwrap()["lossless_music"],
            1
        );
    }

    #[tokio::test]
    async fn remux_hook_skips_early_filelist_insert_and_never_resurrects_deleted_ts() {
        use crate::server::infrastructure::connection_pool::ConnectionManager;
        use crate::server::infrastructure::context::Worker;
        use crate::server::workbench::store;

        let plain_ctx = test_context(Config::default());
        assert!(!should_skip_early_filelist_insert(
            &plain_ctx,
            Path::new("segment.ts")
        ));

        let mut remux_room = plain_ctx.live_streamer().clone();
        remux_room.segment_processor = Some(vec![HookStep::Remux {
            remux: "mp4".into(),
        }]);
        let remux_worker = Arc::new(Worker::new(
            remux_room.clone(),
            None,
            Arc::new(std::sync::RwLock::new(Config::default())),
            Default::default(),
        ));
        let remux_ctx = Context::new(
            1,
            remux_worker,
            plain_ctx.pool().clone(),
            plain_ctx.live_stream().clone(),
        );
        assert!(should_skip_early_filelist_insert(
            &remux_ctx,
            Path::new("segment.ts")
        ));
        assert!(should_skip_early_filelist_insert(
            &remux_ctx,
            Path::new("segment.flv")
        ));

        let dir = tempfile::tempdir().unwrap();
        let ts_path = dir.path().join("seg-remux.ts");
        let mp4_path = dir.path().join("seg-remux.mp4");
        let flv_path = dir.path().join("seg-passthrough.flv");
        // Pre-populate source .ts and remuxed .mp4 so HookStep::Remux exercises its
        // path-replacement + update_processed_path + rm pipeline deterministically
        // even on hosts without an external ffmpeg binary in PATH.
        std::fs::write(&ts_path, vec![0x47_u8; 188 * 8]).unwrap();
        std::fs::write(
            &mp4_path,
            b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom",
        )
        .unwrap();
        std::fs::write(&flv_path, b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00").unwrap();

        let pool = ConnectionManager::new_pool(dir.path().join("remux.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        sqlx::query("INSERT INTO stream_sessions (id,name,url,title,date,live_cover_path,started_at,ended_at) VALUES (1,'test','https://www.douyu.com/1','test','2026-10-23 00:00:00','',1,2)")
            .execute(&pool)
            .await
            .unwrap();
        let ts_seg = store::insert_segment(&pool, 1, ts_path.to_str().unwrap(), "ts", 0, 0)
            .await
            .unwrap();
        sqlx::query("UPDATE segments SET state='finished', end_ms=400 WHERE id=?")
            .bind(ts_seg)
            .execute(&pool)
            .await
            .unwrap();

        let mut room = remux_room;
        room.postprocessor = Some(vec![HookStep::Remove("rm".into())]);
        let noop_template: UploadStreamer = serde_json::from_value(serde_json::json!({
            "id": 1,
            "template_name": "noop",
            "uploader": "Noop",
            "tags": [],
        }))
        .unwrap();
        let worker = Arc::new(Worker::new(
            room,
            Some(noop_template),
            Arc::new(std::sync::RwLock::new(Config {
                filtering_threshold: 0,
                ..Default::default()
            })),
            Default::default(),
        ));
        let ctx = Context::new(1, worker, pool.clone(), plain_ctx.live_stream().clone());

        let (tx, rx) = async_channel::unbounded();
        tx.send(SegmentInfo::new(ts_path.clone(), None, None, 0))
            .await
            .unwrap();
        tx.send(SegmentInfo::new(flv_path.clone(), None, None, 1))
            .await
            .unwrap();
        drop(tx);

        handle_message(UploaderMessage::SegmentEvent(rx, ctx)).await;

        assert!(
            !ts_path.exists(),
            "rm postprocessor should remove source .ts"
        );
        assert!(
            !mp4_path.exists(),
            "rm postprocessor should remove remuxed .mp4"
        );
        let files: Vec<String> =
            sqlx::query_scalar("SELECT file FROM filelist WHERE session_id = 1 ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            files,
            vec![
                crate::server::workbench::segment_path(&mp4_path)
                    .to_string_lossy()
                    .into_owned(),
                crate::server::workbench::segment_path(&flv_path)
                    .to_string_lossy()
                    .into_owned(),
            ],
            "filelist must contain only final .mp4 and non-ts passthrough .flv, never resurrecting deleted .ts"
        );
    }
}

/// 上传Actor
/// 负责处理上传相关的消息和任务
pub struct UActor {
    /// 上传消息接收器
    receiver: Receiver<UploaderMessage>,
    /// 上传池槽位（pool2_size）：仅传输分段时占用，等待下一段、退避和提交稿件均不占用
    slots: Arc<Slots>,
}

impl UActor {
    /// 创建新的上传Actor实例
    pub fn new(receiver: Receiver<UploaderMessage>, slots: Arc<Slots>) -> Self {
        Self { receiver, slots }
    }

    /// 运行Actor主循环，处理接收到的消息
    ///
    /// 每个场次独立等待分段，实际传输共享可调的上传池。
    pub(crate) async fn run(self) {
        let _drain = QueuedUploadDrain(self.receiver.clone());
        run_sessions(self.receiver, self.slots, handle_message).await
    }
}

struct QueuedUploadDrain(Receiver<UploaderMessage>);
impl Drop for QueuedUploadDrain {
    fn drop(&mut self) {
        while let Ok(message) = self.0.try_recv() {
            drop(message);
        }
    }
}

// 普通自动投稿、HA 备机与补投共用文件传输槽；不改变手动投稿的独立调度。
tokio::task_local! { static SESSION_TRANSFERS: Arc<Slots>; }

pub(crate) fn with_transfer_pool<F: Future>(
    slots: Arc<Slots>,
    work: F,
) -> impl Future<Output = F::Output> {
    SESSION_TRANSFERS.scope(slots, work)
}

pub(crate) async fn session_transfer_slot() -> Option<crate::server::core::slots::Slot> {
    let slots = SESSION_TRANSFERS.try_with(Arc::clone).ok()?;
    Some(slots.acquire().await)
}

async fn run_sessions<M, F, Fut>(receiver: Receiver<M>, slots: Arc<Slots>, handle: F)
where
    F: Fn(M) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            Some(result) = tasks.join_next(), if !tasks.is_empty() => report_task_exit(result),
            msg = receiver.recv() => match msg {
                Ok(msg) => { tasks.spawn(with_transfer_pool(slots.clone(), handle(msg))); }
                Err(_) => break,
            }
        }
    }
    while let Some(result) = tasks.join_next().await {
        report_task_exit(result);
    }
}

fn report_task_exit(result: Result<(), JoinError>) {
    if let Err(e) = result {
        error!(error = %e, "上传任务异常退出");
    }
}

fn should_skip_early_filelist_insert(ctx: &Context, path: &Path) -> bool {
    crate::server::common::processing::masking::is_unmasked(path)
        || crate::server::common::processing::masking::masking_required(
            &ctx.config(),
            &ctx.live_streamer().override_cfg,
        )
        || ctx
            .live_streamer()
            .segment_processor
            .as_ref()
            .is_some_and(|steps| {
                steps
                    .iter()
                    .any(|s| matches!(s, HookStep::Render { .. } | HookStep::Remux { .. }))
            })
}

/// 处理上传消息
///
/// # 参数
/// * `msg` - 要处理的上传消息
async fn handle_message(msg: UploaderMessage) {
    let (rx, ctx, guard) = msg.into_parts();
    let observation = guard.as_ref().map(TaskGuard::observation);
    let handle = async {
        if let Some(task) = &observation {
            task.phase("initializing");
        }
        ctx.change_status(Stage::Upload, WorkerStatus::Pending)
            .await;
        let inspect = rx.inspect(|f| {
            if should_skip_early_filelist_insert(&ctx, &f.prev_file_path) {
                // The processing pipeline records its final published path
                // after masking/render/remux, with the recorder/index barrier settled.
                return;
            }
            let pool = ctx.pool().clone();
            let session_id = ctx.id();
            let file = f.prev_file_path.display().to_string();
            tokio::spawn(async move {
                let result = InsertFileItem { file, session_id }.insert(&pool).await;
                info!(result=?result, "Insert file");
            });
        });
        let result = match ctx.upload_config() {
            Some(config) if config.is_noop_uploader() => {
                info!(
                    uploader = ?config.uploader,
                    "Skipping upload because uploader is Noop"
                );
                process_without_upload(inspect, &ctx).await
            }
            Some(config) => process_with_upload(inspect, &ctx, config).await,
            None => process_without_upload(inspect, &ctx).await,
        };

        if let Err(e) = &result {
            error!("Process segment event failed: {}", e);
            crate::server::fleet::events::upload_failed(&ctx, e);
            info!(url=ctx.live_streamer().url, result=?result, "处理失败，后处理未执行或未执行完（投稿失败时不会执行后处理）：Finished processing segment event with an error");
        } else {
            info!(url=ctx.live_streamer().url, result=?result, "后处理执行完毕：Finished processing segment event");
        }
        ctx.change_status(Stage::Upload, WorkerStatus::Idle).await;
        result
    };
    let result = match &observation {
        Some(task) => task.scope(handle).await,
        None => handle.await,
    };
    if let Some(guard) = guard {
        guard.finish_result(&result);
    }
}

/// 上传消息枚举
/// 定义上传Actor可以处理的消息类型
#[derive(Debug)]
pub enum UploaderMessage {
    /// 分段事件消息，包含事件、接收器和工作器
    SegmentEvent(Receiver<SegmentInfo>, Context),
    ObservedSegmentEvent(Receiver<SegmentInfo>, Context, TaskGuard),
}

impl UploaderMessage {
    pub(crate) fn segment_event(rx: Receiver<SegmentInfo>, ctx: Context) -> Self {
        match observe_context(&ctx, "automatic", "automatic-pool", true) {
            Some(guard) => Self::ObservedSegmentEvent(rx, ctx, guard),
            None => Self::SegmentEvent(rx, ctx),
        }
    }
    pub(crate) fn into_parts(self) -> (Receiver<SegmentInfo>, Context, Option<TaskGuard>) {
        match self {
            Self::SegmentEvent(rx, ctx) => (rx, ctx, None),
            Self::ObservedSegmentEvent(rx, ctx, guard) => (rx, ctx, Some(guard)),
        }
    }
}
pub(crate) fn observe_context(
    ctx: &Context,
    source: &str,
    group: &str,
    fifo: bool,
) -> Option<TaskGuard> {
    let template = ctx
        .upload_config()
        .as_ref()
        .filter(|template| !template.is_noop_uploader());
    ctx.upload_observations().map(|registry| {
        registry.register(NewTask {
            source: if template.is_some() {
                source
            } else {
                "processing"
            },
            scheduler_group: group,
            title: &ctx.streamer_info().title,
            streamer_name: Some(&ctx.live_streamer().remark),
            session_id: Some(ctx.id()),
            template_name: template.map(|template| template.template_name.as_str()),
            fifo,
        })
    })
}

#[cfg(test)]
mod upload_pool_tests {
    use super::{run_sessions, session_transfer_slot};
    use crate::server::core::slots::Slots;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot};

    /// 等下一个开始处理的消息；超时说明本该开始的没有开始
    async fn next_start<T>(started: &mut mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), started.recv())
            .await
            .expect("应有上传任务开始")
            .unwrap()
    }

    async fn assert_nothing_starts<T: std::fmt::Debug>(started: &mut mpsc::UnboundedReceiver<T>) {
        let next = tokio::time::timeout(Duration::from_millis(100), started.recv()).await;
        assert!(next.is_err(), "不应有新的上传任务开始：{next:?}");
    }

    #[tokio::test]
    async fn idle_session_does_not_block_transfer_or_submit() {
        let (tx, rx) = async_channel::unbounded();
        let slots = Arc::new(Slots::new(1));
        let (events_tx, mut events) = mpsc::unbounded_channel();
        let dispatcher = tokio::spawn(run_sessions(
            rx,
            slots.clone(),
            move |(id, gate): (usize, oneshot::Receiver<()>)| {
                let events = events_tx.clone();
                async move {
                    if id == 0 {
                        {
                            let _slot = session_transfer_slot().await;
                            events.send("A uploaded").unwrap();
                        }
                        let _ = gate.await; // 等待 A 的场次结束，不占网络传输槽。
                        events.send("A submitted").unwrap();
                    } else {
                        let _slot = session_transfer_slot().await;
                        events.send("B uploading").unwrap();
                        let _ = gate.await;
                    }
                }
            },
        ));
        let (end_a, a) = oneshot::channel();
        tx.send((0, a)).await.unwrap();
        assert_eq!(next_start(&mut events).await, "A uploaded");
        let (end_b, b) = oneshot::channel();
        tx.send((1, b)).await.unwrap();
        assert_eq!(next_start(&mut events).await, "B uploading");
        end_a.send(()).unwrap();
        assert_eq!(next_start(&mut events).await, "A submitted");
        assert_eq!(slots.occupied(), 1);
        end_b.send(()).unwrap();
        drop(tx);
        dispatcher.await.unwrap();
    }

    /// 同时处理的消息数不超过上传池容量；扩容 / 缩容都立即生效，缩容不打断在跑的任务
    #[tokio::test]
    async fn uploads_stay_within_the_pool_and_resizing_applies_immediately() {
        let (tx, rx) = async_channel::bounded(16);
        let slots = Arc::new(Slots::new(1));
        let (started_tx, mut started) = mpsc::unbounded_channel();
        let dispatcher = tokio::spawn(run_sessions(
            rx,
            slots.clone(),
            move |(id, release): (usize, oneshot::Receiver<()>)| {
                let started_tx = started_tx.clone();
                async move {
                    let _slot = session_transfer_slot().await;
                    started_tx.send(id).unwrap();
                    let _ = release.await;
                }
            },
        ));

        let mut releases = Vec::new();
        for id in 0..3 {
            let (release, wait) = oneshot::channel();
            tx.send((id, wait)).await.unwrap();
            releases.push(release);
        }
        let mut releases = releases.into_iter();

        // 容量 1：只有第一条在处理
        assert_eq!(next_start(&mut started).await, 0);
        assert_nothing_starts(&mut started).await;

        // 扩容后下一条立即开始，不必等在跑的结束
        slots.resize(2);
        assert_eq!(next_start(&mut started).await, 1);
        assert_nothing_starts(&mut started).await;

        // 缩回 1：在跑的两条照常跑完；结束一条后还占着 1 个，第三条要等占用数低于新容量
        slots.resize(1);
        releases.next().unwrap().send(()).unwrap();
        assert_nothing_starts(&mut started).await;
        releases.next().unwrap().send(()).unwrap();
        assert_eq!(next_start(&mut started).await, 2);

        releases.next().unwrap().send(()).unwrap();
        drop(tx);
        dispatcher.await.unwrap();
    }

    /// 某条消息的处理 panic 只结束它自己，槽位照常归还，后面的消息继续处理
    #[tokio::test]
    async fn a_panicking_upload_returns_its_slot() {
        let (tx, rx) = async_channel::bounded(16);
        let (started_tx, mut started) = mpsc::unbounded_channel();
        let dispatcher = tokio::spawn(run_sessions(
            rx,
            Arc::new(Slots::new(1)),
            move |id: usize| {
                let started_tx = started_tx.clone();
                async move {
                    let _slot = session_transfer_slot().await;
                    started_tx.send(id).unwrap();
                    assert_ne!(id, 0, "第一条消息的处理故意 panic");
                }
            },
        ));

        tx.send(0).await.unwrap();
        tx.send(1).await.unwrap();
        assert_eq!(next_start(&mut started).await, 0);
        assert_eq!(next_start(&mut started).await, 1);

        drop(tx);
        dispatcher.await.unwrap();
    }

    /// DownloadManager 销毁时 abort 上传Actor，在跑的上传任务要一起取消并归还槽位
    #[tokio::test]
    async fn aborting_the_actor_cancels_running_uploads() {
        let (tx, rx) = async_channel::bounded(16);
        let slots = Arc::new(Slots::new(1));
        let (started_tx, mut started) = mpsc::unbounded_channel();
        let dispatcher = tokio::spawn(run_sessions(
            rx,
            slots.clone(),
            move |alive: oneshot::Sender<()>| {
                let started_tx = started_tx.clone();
                async move {
                    let _alive = alive;
                    let _slot = session_transfer_slot().await;
                    started_tx.send(()).unwrap();
                    std::future::pending::<()>().await;
                }
            },
        ));

        let (alive, cancelled) = oneshot::channel();
        tx.send(alive).await.unwrap();
        next_start(&mut started).await;
        assert!(slots.try_acquire().is_none());

        dispatcher.abort();
        tokio::time::timeout(Duration::from_secs(5), cancelled)
            .await
            .expect("在跑的上传任务应随上传Actor一起取消")
            .unwrap_err();
        tokio::time::timeout(Duration::from_secs(5), slots.acquire())
            .await
            .expect("取消的上传任务应归还槽位");
    }
}

#[cfg(test)]
mod credit_tests {
    use super::*;

    fn credits(pairs: &[(&str, &str)]) -> Vec<TemplateCredit> {
        pairs
            .iter()
            .map(|(username, uid)| TemplateCredit {
                username: (*username).into(),
                uid: (*uid).into(),
            })
            .collect()
    }

    fn desc_v2_json(desc: &str, pairs: &[(&str, &str)]) -> (String, serde_json::Value) {
        let (plain, nodes) = credits_to_desc_v2(desc, &credits(pairs)).expect("应生成 desc_v2");
        (plain, serde_json::to_value(nodes).unwrap())
    }

    fn text(raw: &str) -> serde_json::Value {
        serde_json::json!({"type": 1, "raw_text": raw, "biz_id": ""})
    }

    fn mention(name: &str, uid: &str) -> serde_json::Value {
        serde_json::json!({"type": 2, "raw_text": name, "biz_id": uid})
    }

    #[test]
    fn desc_v2_leading_credit_has_no_empty_text_node() {
        let (plain, v2) = desc_v2_json(
            "@credit 2026年09月24日直播回放-游戏日",
            &[("羊腿umer", "22158819")],
        );
        assert_eq!(plain, "@羊腿umer   2026年09月24日直播回放-游戏日");
        assert_eq!(
            v2,
            serde_json::json!([
                mention("羊腿umer", "22158819"),
                text("  2026年09月24日直播回放-游戏日"),
            ])
        );
    }

    #[test]
    fn desc_v2_leading_credit_keeps_following_lines() {
        let desc =
            "@credit2026年09月23日直播录屏\nhttps://live.douyin.com/1\nhttps://live.douyin.com/2";
        let (plain, v2) = desc_v2_json(desc, &[("允崽来啦", "2063092494")]);
        assert_eq!(
            plain,
            "@允崽来啦  2026年09月23日直播录屏\nhttps://live.douyin.com/1\nhttps://live.douyin.com/2"
        );
        assert_eq!(
            v2,
            serde_json::json!([
                mention("允崽来啦", "2063092494"),
                text(
                    " 2026年09月23日直播录屏\nhttps://live.douyin.com/1\nhttps://live.douyin.com/2"
                ),
            ])
        );
    }

    #[test]
    fn desc_v2_credit_in_middle_of_sentence() {
        let (plain, v2) = desc_v2_json("感谢@credit的投喂", &[("花花", "1")]);
        assert_eq!(plain, "感谢@花花  的投喂");
        assert_eq!(
            v2,
            serde_json::json!([text("感谢"), mention("花花", "1"), text(" 的投喂")])
        );
    }

    #[test]
    fn desc_v2_credit_at_end_has_no_trailing_node() {
        let (plain, v2) = desc_v2_json("剪辑：@credit", &[("剪刀手", "2")]);
        assert_eq!(plain, "剪辑：@剪刀手  ");
        assert_eq!(
            v2,
            serde_json::json!([text("剪辑："), mention("剪刀手", "2")])
        );
    }

    #[test]
    fn desc_v2_multiple_credits_replace_in_order() {
        let (plain, v2) = desc_v2_json(
            "主播@credit 剪辑@credit\n【@credit】",
            &[
                ("羊腿umer", "22158819"),
                ("允崽来啦", "2063092494"),
                ("Nya Rime", "3"),
            ],
        );
        assert_eq!(plain, "主播@羊腿umer   剪辑@允崽来啦  \n【@Nya Rime  】");
        assert_eq!(
            v2,
            serde_json::json!([
                text("主播"),
                mention("羊腿umer", "22158819"),
                text("  剪辑"),
                mention("允崽来啦", "2063092494"),
                text(" \n【"),
                mention("Nya Rime", "3"),
                text(" 】"),
            ])
        );
    }

    #[test]
    fn desc_v2_adjacent_credits() {
        let (plain, v2) = desc_v2_json("@credit@credit", &[("a", "1"), ("b", "2")]);
        assert_eq!(plain, "@a  @b  ");
        assert_eq!(
            v2,
            serde_json::json!([mention("a", "1"), mention("b", "2")])
        );
    }

    #[test]
    fn desc_v2_extra_credits_are_ignored() {
        let (plain, v2) = desc_v2_json("by @credit", &[("a", "1"), ("b", "2")]);
        assert_eq!(plain, "by @a  ");
        assert_eq!(v2, serde_json::json!([text("by "), mention("a", "1")]));
    }

    #[test]
    fn desc_v2_extra_placeholders_stay_literal() {
        let (plain, v2) = desc_v2_json("@credit 和 @credit", &[("a", "1")]);
        assert_eq!(plain, "@a   和 @credit");
        assert_eq!(
            v2,
            serde_json::json!([mention("a", "1"), text("  和 @credit")])
        );
    }

    #[test]
    fn desc_v2_absent_without_credits_or_placeholder() {
        assert!(credits_to_desc_v2("@credit 简介", &[]).is_none());
        assert!(credits_to_desc_v2("没有占位符", &credits(&[("a", "1")])).is_none());
    }

    #[test]
    fn template_credits_accepts_web_form_and_config_shapes() {
        let value = serde_json::json!([
            {"uid": "2063092494", "username": "允崽来啦"},
            {"uid": 22158819, "username": " @羊腿umer "},
            {"uid": " 3 ", "username": "Nya Rime"},
        ]);
        assert_eq!(
            template_credits(Some(&value)),
            credits(&[
                ("允崽来啦", "2063092494"),
                ("羊腿umer", "22158819"),
                ("Nya Rime", "3")
            ])
        );
    }

    #[test]
    fn template_credits_skips_unusable_entries() {
        let value = serde_json::json!([
            {"uid": "", "username": "空uid"},
            {"uid": "abc", "username": "非数字"},
            {"uid": "1", "username": "  "},
            {"username": "缺uid"},
            null,
            {"uid": "7", "username": "ok"},
        ]);
        assert_eq!(template_credits(Some(&value)), credits(&[("ok", "7")]));
        assert!(template_credits(None).is_empty());
        assert!(template_credits(Some(&serde_json::Value::Null)).is_empty());
    }

    fn fake_bilibili() -> BiliBili {
        BiliBili {
            client: biliup::http_client(),
            login_info: serde_json::from_value(serde_json::json!({
                "cookie_info": {"cookies": []},
                "sso": [],
                "token_info": {"access_token": "", "expires_in": 0, "mid": 0, "refresh_token": ""},
                "platform": null
            }))
            .unwrap(),
        }
    }

    fn template(description: &str, credits: serde_json::Value) -> UploadStreamer {
        serde_json::from_value(serde_json::json!({
            "id": 3,
            "template_name": "羊",
            "title": "羊腿umer%Y年%m月%d日直播回放",
            "tid": 21,
            "copyright": 1,
            "description": description,
            "tags": ["直播回放"],
            "credits": credits,
        }))
        .unwrap()
    }

    fn recorder() -> Recorder {
        use crate::server::infrastructure::models::StreamerInfo;
        let date = chrono::DateTime::parse_from_rfc3339("2026-06-15T12:00:00Z")
            .unwrap()
            .to_utc();
        Recorder::new(
            None,
            StreamerInfo::new(
                "羊",
                "https://live.bilibili.com/1",
                "游戏日！来博弈了",
                date,
                "",
            ),
        )
    }

    #[tokio::test]
    async fn studio_defaults_and_missing_cover_are_safe() {
        let dir = tempfile::tempdir().unwrap();
        let mut upload_config = template("", serde_json::Value::Null);
        upload_config.copyright = None;
        upload_config.cover_path = Some(
            dir.path()
                .join("missing.jpg")
                .to_string_lossy()
                .into_owned(),
        );
        let mut recorder = recorder();
        recorder.filename_prefix = Some("直播🎬".repeat(40));
        let studio = build_studio(&upload_config, &fake_bilibili(), Vec::new(), &recorder)
            .await
            .unwrap();
        assert_eq!(studio.copyright, 1);
        assert_eq!(studio.title.chars().count(), 80);
        assert!(studio.cover.is_empty());
        for copyright in [1, 2] {
            upload_config.copyright = Some(copyright);
            assert_eq!(
                studio_from_template(&upload_config, Vec::new(), &recorder).copyright,
                copyright
            );
        }
    }

    /// `submit_by_app` / `submit_by_web` / `edit_by_*` 都是 `.json(studio)`，
    /// 这里断言的就是发给 B 站的请求体。
    #[tokio::test]
    async fn build_studio_request_body_carries_credit_mentions() {
        let upload_config = template(
            "@credit %Y年%m月%d日直播回放-{title}",
            serde_json::json!([{"uid": "22158819", "username": "羊腿umer"}]),
        );
        let studio = build_studio(&upload_config, &fake_bilibili(), Vec::new(), &recorder())
            .await
            .unwrap();
        let body = serde_json::to_value(&studio).unwrap();
        assert_eq!(
            body["desc"],
            "@羊腿umer   2026年06月15日直播回放-游戏日！来博弈了"
        );
        assert_eq!(body["desc_format_id"], 0);
        assert_eq!(
            body["desc_v2"],
            serde_json::json!([
                mention("羊腿umer", "22158819"),
                text("  2026年06月15日直播回放-游戏日！来博弈了"),
            ])
        );
    }

    #[tokio::test]
    async fn build_studio_without_credits_keeps_desc_and_null_desc_v2() {
        let upload_config = template("%Y年%m月%d日直播回放-{title}", serde_json::Value::Null);
        let studio = build_studio(&upload_config, &fake_bilibili(), Vec::new(), &recorder())
            .await
            .unwrap();
        let body = serde_json::to_value(&studio).unwrap();
        assert_eq!(body["desc"], "2026年06月15日直播回放-游戏日！来博弈了");
        assert!(body["desc_v2"].is_null());
    }

    #[tokio::test]
    async fn server_upload_rejects_invalid_proxy_and_propagates_proxy_to_client_and_login() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let cookie_path = dir.path().join("cookies.json");
        std::fs::write(
            &cookie_path,
            serde_json::to_string(&fake_bilibili().login_info).unwrap(),
        )
        .unwrap();

        let bad_err = upload(&cookie_path, Some("://bad-proxy"), None, &[], 1).await;
        assert!(bad_err.is_err());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                hits_clone.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0_u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                });
            }
        });

        let proxy_url = format!("http://{addr}");
        let _ = upload(&cookie_path, Some(&proxy_url), None, &[], 1).await;
        let login_hits = hits.load(Ordering::SeqCst);
        assert!(
            login_hits >= 1,
            "server common::upload::upload must route login via configured proxy"
        );

        let upload_client = build_server_upload_client(Some(&proxy_url)).unwrap();
        let _ = select_upload_line(&upload_client.client, None).await;
        assert!(
            hits.load(Ordering::SeqCst) > login_hits,
            "server upload StatelessClient must route line probe & UPOS requests via configured proxy"
        );
    }
}
