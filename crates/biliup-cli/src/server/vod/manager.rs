use super::store::{self, NewVodTaskRecord, VodTaskRecord};
use crate::downloader::{
    apply_cookie_to_vod_credentials, load_user_cookie, parse_cookie_content,
    resolve_ffmpeg_external_mux_hook, sanitize_download_title,
};
use crate::server::config::Config;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::uploader::build_stateless_client;
use biliup::downloader::vod::{
    CancelToken, VodCredentials, VodDownloadOptions, VodError, VodFormat, VodInfo, VodRequest,
    VodStage, download_format, probe_vod, select_format,
};
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tracing::{info, warn};

pub const STALE_RESTART_ERROR: &str = "服务重启导致下载中断，可点击重试继续";
const MAX_CONCURRENT_DOWNLOADS: usize = 2;
const PROGRESS_DB_FLUSH_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum VodManagerError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Vod(#[from] VodError),
    #[error("数据库错误: {0}")]
    Db(#[from] sqlx::Error),
    #[error("{0}")]
    Internal(String),
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateVodTaskRequest {
    pub url: String,
    #[serde(default)]
    pub quality: Option<String>,
    #[serde(default)]
    pub format_id: Option<String>,
    #[serde(default)]
    pub page: Option<usize>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub cookie: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct VodTaskView {
    pub id: i64,
    pub url: String,
    pub platform: String,
    pub title: String,
    pub uploader: Option<String>,
    pub cover_url: Option<String>,
    pub duration_secs: Option<f64>,
    pub page_index: Option<usize>,
    pub format_id: String,
    pub format_label: String,
    pub ext: String,
    pub status: String,
    pub stage: Option<String>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bytes_per_sec: u64,
    pub segments_done: Option<usize>,
    pub segments_total: Option<usize>,
    pub file_name: Option<String>,
    pub output_path: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

struct LiveTaskState {
    cancel: CancelToken,
    stage: Option<String>,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    speed_bytes_per_sec: u64,
    segments_done: Option<usize>,
    segments_total: Option<usize>,
    last_db_flush: Instant,
    last_stage_name: Option<String>,
}

impl LiveTaskState {
    fn new(cancel: CancelToken, total_bytes: Option<u64>) -> Self {
        Self {
            cancel,
            stage: None,
            downloaded_bytes: 0,
            total_bytes,
            speed_bytes_per_sec: 0,
            segments_done: None,
            segments_total: None,
            last_db_flush: Instant::now() - PROGRESS_DB_FLUSH_INTERVAL,
            last_stage_name: None,
        }
    }
}

pub struct VodDownloadManager {
    pool: ConnectionPool,
    config: Arc<RwLock<Config>>,
    semaphore: Arc<Semaphore>,
    live: Arc<Mutex<HashMap<i64, LiveTaskState>>>,
}

impl VodDownloadManager {
    pub fn new(pool: ConnectionPool, config: Arc<RwLock<Config>>) -> Self {
        Self {
            pool,
            config,
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_DOWNLOADS)),
            live: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn initialize(&self) -> Result<u64, sqlx::Error> {
        let recovered = store::recover_stale_tasks(&self.pool, STALE_RESTART_ERROR).await?;
        if recovered > 0 {
            info!(recovered, "已将上次服务中断时未完成的 VOD 下载任务标记为失败");
        }
        Ok(recovered)
    }

    pub async fn shutdown(&self) {
        let tokens: Vec<CancelToken> = {
            let guard = self.live.lock().unwrap_or_else(PoisonError::into_inner);
            guard.values().map(|s| s.cancel.clone()).collect()
        };
        for token in tokens {
            token.cancel();
        }
    }

    pub fn downloads_dir(&self) -> PathBuf {
        self.config.read().unwrap().recording_root().join("downloads")
    }

    pub fn pool(&self) -> &ConnectionPool {
        &self.pool
    }

    pub fn config(&self) -> &Arc<RwLock<Config>> {
        &self.config
    }

    fn effective_proxy(&self) -> Option<String> {
        self.config
            .read()
            .unwrap()
            .effective_proxy()
            .map(ToOwned::to_owned)
    }

    fn credentials_for(&self, url: &str, request_cookie: Option<&str>) -> VodCredentials {
        let cfg = self.config.read().unwrap().clone();
        build_vod_credentials(&cfg, url, request_cookie)
    }

    fn build_client(&self) -> Result<reqwest::Client, VodManagerError> {
        let proxy = self.effective_proxy();
        build_stateless_client(HeaderMap::new(), proxy.as_deref())
            .map(|c| c.client)
            .map_err(|err| VodManagerError::Internal(err.to_string()))
    }

    pub async fn probe(
        &self,
        url: &str,
        page: Option<usize>,
        cookie: Option<&str>,
    ) -> Result<VodInfo, VodManagerError> {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return Err(VodManagerError::BadRequest("视频链接不能为空".into()));
        }
        if page == Some(0) {
            return Err(VodManagerError::BadRequest("分 P 序号必须从 1 开始".into()));
        }
        let client = self.build_client()?;
        let credentials = self.credentials_for(trimmed, cookie);
        let info = probe_vod(VodRequest {
            client,
            url: trimmed.to_string(),
            page,
            credentials,
        })
        .await?;
        Ok(info)
    }

    pub async fn list_tasks(&self) -> Result<Vec<VodTaskView>, VodManagerError> {
        let rows = store::list_tasks(&self.pool).await?;
        let live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(rows
            .into_iter()
            .map(|row| {
                let id = row.id;
                merge_live_state(row, live.get(&id))
            })
            .collect())
    }

    pub async fn get_task(&self, id: i64) -> Result<VodTaskView, VodManagerError> {
        let row = store::get_task(&self.pool, id)
            .await?
            .ok_or_else(|| VodManagerError::NotFound("下载任务不存在".into()))?;
        let live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(merge_live_state(row, live.get(&id)))
    }

    pub async fn get_task_record(&self, id: i64) -> Result<VodTaskRecord, VodManagerError> {
        store::get_task(&self.pool, id)
            .await?
            .ok_or_else(|| VodManagerError::NotFound("下载任务不存在".into()))
    }

    pub fn resolve_task_file(&self, output_path: &str) -> Result<PathBuf, VodManagerError> {
        resolve_download_file_under_root(&self.downloads_dir(), output_path)
    }

    pub async fn create_task(
        self: &Arc<Self>,
        req: CreateVodTaskRequest,
    ) -> Result<VodTaskView, VodManagerError> {
        let url = req.url.trim().to_string();
        if url.is_empty() {
            return Err(VodManagerError::BadRequest("视频链接不能为空".into()));
        }
        if req.page == Some(0) {
            return Err(VodManagerError::BadRequest("分 P 序号必须从 1 开始".into()));
        }
        let info = self.probe(&url, req.page, req.cookie.as_deref()).await?;
        let selector = req
            .format_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| req.quality.as_deref().map(str::trim).filter(|s| !s.is_empty()));
        let format = select_format(&info.formats, selector)?.clone();

        let record = store::insert_task(
            &self.pool,
            &NewVodTaskRecord {
                url: url.clone(),
                platform: info.platform.clone(),
                title: info.title.clone(),
                uploader: info.uploader.clone(),
                cover_url: info.cover_url.clone(),
                duration_secs: info.duration_secs,
                page_index: info.current_page.or(req.page),
                format_id: format.format_id.clone(),
                format_label: format.label.clone(),
                ext: format.ext.clone(),
                status: "queued".to_string(),
                total_bytes: format.filesize,
            },
        )
        .await?;

        let cancel = CancelToken::new();
        {
            let mut guard = self.live.lock().unwrap_or_else(PoisonError::into_inner);
            guard.insert(
                record.id,
                LiveTaskState::new(cancel.clone(), format.filesize),
            );
        }

        let manager = Arc::clone(self);
        let preferred_filename = req.filename;
        let task_id = record.id;
        tokio::spawn(async move {
            manager
                .run_download_job(
                    task_id,
                    Some((info, format)),
                    preferred_filename,
                    None,
                    cancel,
                )
                .await;
        });

        self.get_task(record.id).await
    }

    pub async fn cancel_task(&self, id: i64) -> Result<VodTaskView, VodManagerError> {
        let row = self.get_task_record(id).await?;
        if matches!(row.status.as_str(), "completed" | "failed" | "cancelled") {
            return self.get_task(id).await;
        }
        if let Some(state) = self
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
        {
            state.cancel.cancel();
        }
        store::update_status(&self.pool, id, "cancelled", None).await?;
        self.get_task(id).await
    }

    pub async fn retry_task(self: &Arc<Self>, id: i64) -> Result<VodTaskView, VodManagerError> {
        let row = self.get_task_record(id).await?;
        if matches!(
            row.status.as_str(),
            "queued" | "probing" | "downloading" | "muxing"
        ) {
            return Err(VodManagerError::Conflict("任务正在进行中，无法重试".into()));
        }
        if row.status == "completed" {
            return Err(VodManagerError::Conflict("任务已完成，无需重试".into()));
        }
        store::reset_for_retry(&self.pool, id).await?;

        let cancel = CancelToken::new();
        {
            let mut guard = self.live.lock().unwrap_or_else(PoisonError::into_inner);
            guard.insert(
                id,
                LiveTaskState::new(
                    cancel.clone(),
                    row.total_bytes.and_then(|b| u64::try_from(b).ok()),
                ),
            );
        }

        let manager = Arc::clone(self);
        tokio::spawn(async move {
            manager.run_download_job(id, None, None, None, cancel).await;
        });

        self.get_task(id).await
    }

    pub async fn delete_task(
        &self,
        id: i64,
        delete_file: bool,
    ) -> Result<(), VodManagerError> {
        let row = self.get_task_record(id).await?;
        if let Some(state) = self
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id)
        {
            state.cancel.cancel();
        }
        store::delete_task(&self.pool, id).await?;

        if delete_file
            && let Some(output_path) = row.output_path.as_deref().filter(|s| !s.trim().is_empty())
        {
            match self.resolve_task_file(output_path) {
                Ok(canonical) => {
                    if let Err(err) = tokio::fs::remove_file(&canonical).await
                        && err.kind() != std::io::ErrorKind::NotFound
                    {
                        warn!(task_id = id, path = %canonical.display(), %err, "删除 VOD 文件失败");
                    }
                }
                Err(err) => {
                    warn!(task_id = id, %err, "跳过越界或不存在的 VOD 文件删除");
                }
            }
        }
        Ok(())
    }

    async fn run_download_job(
        self: Arc<Self>,
        task_id: i64,
        preprobed: Option<(VodInfo, VodFormat)>,
        preferred_filename: Option<String>,
        request_cookie: Option<String>,
        cancel: CancelToken,
    ) {
        let permit = tokio::select! {
            _ = cancel.cancelled() => {
                self.finish_cancelled(task_id).await;
                return;
            }
            permit = self.semaphore.clone().acquire_owned() => match permit {
                Ok(p) => p,
                Err(_) => {
                    self.finish_failed(task_id, "下载调度器已关闭").await;
                    return;
                }
            }
        };
        let _permit = permit;

        if cancel.is_cancelled() {
            self.finish_cancelled(task_id).await;
            return;
        }

        let client = match self.build_client() {
            Ok(c) => c,
            Err(err) => {
                self.finish_failed(task_id, &err.to_string()).await;
                return;
            }
        };

        let (info, format) = match preprobed {
            Some(pair) => pair,
            None => {
                let row = match store::get_task(&self.pool, task_id).await {
                    Ok(Some(r)) => r,
                    _ => {
                        self.remove_live(task_id);
                        return;
                    }
                };
                let _ = store::update_status_if_not_cancelled(&self.pool, task_id, "probing", None)
                    .await;
                self.set_live_stage(task_id, "probing");
                let page = row.page_index.and_then(|p| usize::try_from(p).ok());
                let creds = self.credentials_for(&row.url, request_cookie.as_deref());
                let info = match probe_vod(VodRequest {
                    client: client.clone(),
                    url: row.url.clone(),
                    page,
                    credentials: creds,
                })
                .await
                {
                    Ok(info) => info,
                    Err(VodError::Cancelled) => {
                        self.finish_cancelled(task_id).await;
                        return;
                    }
                    Err(err) => {
                        self.finish_failed(task_id, &err.to_string()).await;
                        return;
                    }
                };
                let selected = match select_format(&info.formats, Some(&row.format_id)) {
                    Ok(fmt) => fmt.clone(),
                    Err(err) => {
                        self.finish_failed(task_id, &err.to_string()).await;
                        return;
                    }
                };
                let _ = store::update_metadata_after_probe(
                    &self.pool,
                    task_id,
                    &info.platform,
                    &info.title,
                    info.uploader.as_deref(),
                    info.cover_url.as_deref(),
                    info.duration_secs,
                    info.current_page.or(page),
                    &selected.format_id,
                    &selected.label,
                    &selected.ext,
                    selected.filesize,
                )
                .await;
                (info, selected)
            }
        };

        if cancel.is_cancelled() {
            self.finish_cancelled(task_id).await;
            return;
        }

        let downloads_dir = self.downloads_dir();
        if let Err(err) = tokio::fs::create_dir_all(&downloads_dir).await {
            self.finish_failed(task_id, &format!("无法创建下载目录: {err}"))
                .await;
            return;
        }

        let stem_source = preferred_filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&info.title);
        let output_path = build_unique_download_path(&downloads_dir, stem_source, &format.ext, task_id);
        let output_path_str = output_path.to_string_lossy().into_owned();
        let _ = store::set_output_path(&self.pool, task_id, &output_path_str).await;
        let _ = store::update_status_if_not_cancelled(&self.pool, task_id, "downloading", None)
            .await;

        let live_ref = Arc::clone(&self.live);
        let pool_ref = self.pool.clone();
        let mut opts = VodDownloadOptions::new(output_path.clone());
        opts.cancel = cancel.clone();
        opts.external_mux = resolve_ffmpeg_external_mux_hook(true).await;
        opts.on_progress = Some(Arc::new(move |progress| {
            let stage_name = vod_stage_str(progress.stage);
            let db_status = match progress.stage {
                VodStage::Probing => "probing",
                VodStage::Muxing => "muxing",
                VodStage::Completed => "completed",
                VodStage::DownloadingVideo
                | VodStage::DownloadingAudio
                | VodStage::DownloadingSegments => "downloading",
            };
            let should_flush = {
                let mut guard = live_ref.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(state) = guard.get_mut(&task_id) {
                    state.stage = Some(stage_name.to_string());
                    state.downloaded_bytes = progress.downloaded_bytes;
                    if progress.total_bytes.is_some() {
                        state.total_bytes = progress.total_bytes;
                    }
                    state.speed_bytes_per_sec = progress.speed_bytes_per_sec;
                    state.segments_done = progress.segments_done;
                    state.segments_total = progress.segments_total;
                    let stage_changed =
                        state.last_stage_name.as_deref() != Some(stage_name);
                    let elapsed = state.last_db_flush.elapsed() >= PROGRESS_DB_FLUSH_INTERVAL;
                    if stage_changed || elapsed {
                        state.last_stage_name = Some(stage_name.to_string());
                        state.last_db_flush = Instant::now();
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if should_flush {
                let pool = pool_ref.clone();
                let dl = progress.downloaded_bytes;
                let total = progress.total_bytes;
                tokio::spawn(async move {
                    let _ = store::update_progress(&pool, task_id, db_status, dl, total).await;
                });
            }
        }));

        match download_format(&client, &format, opts).await {
            Ok(res) => {
                let final_path = res.output_path.to_string_lossy().into_owned();
                if cancel.is_cancelled() {
                    let _ = tokio::fs::remove_file(&res.output_path).await;
                    self.finish_cancelled(task_id).await;
                    return;
                }
                let updated = store::mark_completed(
                    &self.pool,
                    task_id,
                    &final_path,
                    res.bytes_written,
                )
                .await
                .unwrap_or(false);
                if !updated {
                    let _ = tokio::fs::remove_file(&res.output_path).await;
                }
                self.remove_live(task_id);
                info!(
                    task_id,
                    output = %final_path,
                    bytes = res.bytes_written,
                    muxed_in_process = res.muxed_in_process,
                    "VOD 下载任务完成"
                );
            }
            Err(VodError::Cancelled) => {
                let _ = tokio::fs::remove_file(&output_path).await;
                self.finish_cancelled(task_id).await;
            }
            Err(err) => {
                if cancel.is_cancelled() {
                    self.finish_cancelled(task_id).await;
                } else {
                    warn!(task_id, %err, "VOD 下载任务失败");
                    self.finish_failed(task_id, &err.to_string()).await;
                }
            }
        }
    }

    fn set_live_stage(&self, task_id: i64, stage: &str) {
        let mut guard = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(state) = guard.get_mut(&task_id) {
            state.stage = Some(stage.to_string());
            state.last_stage_name = Some(stage.to_string());
        }
    }

    fn remove_live(&self, task_id: i64) {
        self.live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&task_id);
    }

    async fn finish_cancelled(&self, task_id: i64) {
        let _ = store::update_status(&self.pool, task_id, "cancelled", None).await;
        self.remove_live(task_id);
    }

    async fn finish_failed(&self, task_id: i64, message: &str) {
        let _ =
            store::update_status_if_not_cancelled(&self.pool, task_id, "failed", Some(message))
                .await;
        self.remove_live(task_id);
    }
}

fn vod_stage_str(stage: VodStage) -> &'static str {
    match stage {
        VodStage::Probing => "probing",
        VodStage::DownloadingVideo => "downloading_video",
        VodStage::DownloadingAudio => "downloading_audio",
        VodStage::DownloadingSegments => "downloading_segments",
        VodStage::Muxing => "muxing",
        VodStage::Completed => "completed",
    }
}

fn merge_live_state(row: VodTaskRecord, live: Option<&LiveTaskState>) -> VodTaskView {
    let file_name = row.output_path.as_deref().and_then(|p| {
        Path::new(p)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
    });
    let downloaded_bytes = live
        .map(|s| s.downloaded_bytes)
        .unwrap_or_else(|| u64::try_from(row.downloaded_bytes.max(0)).unwrap_or(0));
    let total_bytes = live
        .and_then(|s| s.total_bytes)
        .or_else(|| row.total_bytes.and_then(|b| u64::try_from(b).ok()));
    let speed_bytes_per_sec = live.map(|s| s.speed_bytes_per_sec).unwrap_or(0);
    let stage = live.and_then(|s| s.stage.clone()).or_else(|| match row.status.as_str() {
        "completed" => Some("completed".to_string()),
        "probing" => Some("probing".to_string()),
        "muxing" => Some("muxing".to_string()),
        _ => None,
    });
    let segments_done = live.and_then(|s| s.segments_done);
    let segments_total = live.and_then(|s| s.segments_total);

    VodTaskView {
        id: row.id,
        url: row.url,
        platform: row.platform,
        title: row.title,
        uploader: row.uploader,
        cover_url: row.cover_url,
        duration_secs: row.duration_secs,
        page_index: row.page_index.and_then(|p| usize::try_from(p).ok()),
        format_id: row.format_id,
        format_label: row.format_label,
        ext: row.ext,
        status: row.status,
        stage,
        downloaded_bytes,
        total_bytes,
        speed_bytes_per_sec,
        segments_done,
        segments_total,
        file_name,
        output_path: row.output_path,
        error: row.error,
        created_at: row.created_at,
        updated_at: row.updated_at,
        completed_at: row.completed_at,
    }
}

pub fn build_vod_credentials(
    config: &Config,
    url: &str,
    request_cookie: Option<&str>,
) -> VodCredentials {
    let mut creds = VodCredentials::default();

    if let Some(user) = &config.user {
        if let Some(raw) = user
            .bili_cookie
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            creds.bilibili_cookie = Some(raw.to_string());
        }
        if let Some(path) = user.bili_cookie_file.as_ref().filter(|p| p.is_file()) {
            creds.bilibili_cookie_file = Some(path.clone());
            if creds.bilibili_cookie.is_none()
                && let Some(loaded) = load_user_cookie(Some(path.as_path()), url)
            {
                creds.bilibili_cookie = Some(loaded.header_value);
            }
        }
        if let Some(raw) = user
            .douyin_cookie
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            creds.douyin_cookie = Some(raw.to_string());
        }
        if let Some(raw) = user
            .twitch_cookie
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            creds.twitch_cookie = Some(raw.to_string());
        }
        if let Some(path) = user.youtube_cookie.as_ref().filter(|p| p.is_file())
            && let Some(loaded) = load_user_cookie(Some(path.as_path()), url)
            && !loaded.is_bilibili_login_file
        {
            creds.youtube_cookie = Some(loaded.header_value);
        }
    }

    if let Some(raw) = config
        .kuaishou_cookie
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        creds.kuaishou_cookie = Some(raw.to_string());
    }

    // Fallback to default cookies.json for Bilibili when present.
    let default_cookie = Path::new("cookies.json");
    if creds.bilibili_cookie_file.is_none() && default_cookie.is_file() {
        creds.bilibili_cookie_file = Some(default_cookie.to_path_buf());
        if creds.bilibili_cookie.is_none()
            && let Some(loaded) = load_user_cookie(Some(default_cookie), url)
        {
            creds.bilibili_cookie = Some(loaded.header_value);
        }
    }

    if let Some(req_cookie) = request_cookie.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(loaded) = parse_cookie_content(req_cookie, url) {
            if loaded.is_bilibili_login_file {
                creds.bilibili_cookie = Some(loaded.header_value);
            } else {
                apply_cookie_to_vod_credentials(url, None, Some(&loaded), &mut creds);
            }
        } else {
            creds.raw_cookie = Some(req_cookie.to_string());
        }
    }

    creds
}

pub fn sanitize_vod_filename_stem(raw: &str) -> String {
    let base = sanitize_download_title(raw);
    let truncated: String = base.chars().take(120).collect();
    let trimmed = truncated.trim_end_matches([' ', '.']);
    if trimmed.is_empty() || trimmed == "." {
        "video".to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_ext(raw: &str) -> String {
    let clean: String = raw
        .trim()
        .trim_start_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    if clean.is_empty() {
        "mp4".to_string()
    } else {
        clean
    }
}

pub fn build_unique_download_path(dir: &Path, title: &str, ext: &str, task_id: i64) -> PathBuf {
    let stem = sanitize_vod_filename_stem(title);
    let ext = sanitize_ext(ext);
    let candidate = dir.join(format!("{stem}.{ext}"));
    if !candidate.exists() {
        return candidate;
    }
    for n in 1..=99 {
        let numbered = dir.join(format!("{stem} ({n}).{ext}"));
        if !numbered.exists() {
            return numbered;
        }
    }
    dir.join(format!("{stem}-{task_id}.{ext}"))
}

/// Strictly resolves `output_path` as an existing regular file confined inside `downloads_root`.
pub fn resolve_download_file_under_root(
    downloads_root: &Path,
    output_path: &str,
) -> Result<PathBuf, VodManagerError> {
    let trimmed = output_path.trim();
    if trimmed.is_empty() {
        return Err(VodManagerError::NotFound("下载文件不存在".into()));
    }
    let root = downloads_root
        .canonicalize()
        .map_err(|_| VodManagerError::NotFound("下载目录不存在".into()))?;
    let requested = Path::new(trimmed);
    let candidate = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        // Reject explicit traversal components even before canonicalize.
        if requested
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(VodManagerError::BadRequest("无效的下载文件路径".into()));
        }
        // Handle paths stored either as `downloads/file.mp4` or just `file.mp4`.
        let file_name = requested.file_name();
        if requested.exists() {
            requested.to_path_buf()
        } else if let Some(name) = file_name {
            root.join(name)
        } else {
            return Err(VodManagerError::BadRequest("无效的下载文件路径".into()));
        }
    };
    let canonical = candidate
        .canonicalize()
        .map_err(|_| VodManagerError::NotFound("下载文件不存在".into()))?;
    if !canonical.starts_with(&root) || !canonical.is_file() {
        return Err(VodManagerError::BadRequest("文件路径超出下载目录".into()));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::infrastructure::connection_pool::ConnectionManager;

    async fn temp_pool() -> (tempfile::TempDir, ConnectionPool) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        (dir, pool)
    }

    #[tokio::test]
    async fn vod_store_crud_and_stale_task_recovery() {
        let (dir, pool) = temp_pool().await;
        let config = Arc::new(RwLock::new(Config {
            recording_dir: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }));
        let manager = VodDownloadManager::new(pool.clone(), config);

        let queued = store::insert_task(
            &pool,
            &NewVodTaskRecord {
                url: "https://www.bilibili.com/video/BV1xx411c7mD".into(),
                platform: "bilibili".into(),
                title: "测试视频".into(),
                uploader: Some("测试作者".into()),
                cover_url: None,
                duration_secs: Some(60.0),
                page_index: Some(1),
                format_id: "80".into(),
                format_label: "1080P 高清".into(),
                ext: "mp4".into(),
                status: "downloading".into(),
                total_bytes: Some(1024),
            },
        )
        .await
        .unwrap();
        let completed = store::insert_task(
            &pool,
            &NewVodTaskRecord {
                url: "https://www.bilibili.com/video/BV2xx411c7mD".into(),
                platform: "bilibili".into(),
                title: "已完成视频".into(),
                uploader: None,
                cover_url: None,
                duration_secs: None,
                page_index: None,
                format_id: "64".into(),
                format_label: "720P 清晰".into(),
                ext: "mp4".into(),
                status: "queued".into(),
                total_bytes: None,
            },
        )
        .await
        .unwrap();
        store::mark_completed(&pool, completed.id, "downloads/done.mp4", 2048)
            .await
            .unwrap();

        let recovered = manager.initialize().await.unwrap();
        assert_eq!(recovered, 1);

        let after_q = manager.get_task(queued.id).await.unwrap();
        assert_eq!(after_q.status, "failed");
        assert_eq!(after_q.error.as_deref(), Some(STALE_RESTART_ERROR));

        let after_c = manager.get_task(completed.id).await.unwrap();
        assert_eq!(after_c.status, "completed");
        assert_eq!(after_c.file_name.as_deref(), Some("done.mp4"));
        assert_eq!(after_c.downloaded_bytes, 2048);

        let all = manager.list_tasks().await.unwrap();
        assert_eq!(all.len(), 2);

        manager.delete_task(queued.id, false).await.unwrap();
        assert!(manager.get_task(queued.id).await.is_err());
    }

    #[test]
    fn unique_filename_and_path_traversal_confinement() {
        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();

        let outside = dir.path().join("secret.mp4");
        std::fs::write(&outside, b"secret").unwrap();

        let inside = build_unique_download_path(&downloads, "../../evil:name?", "mp4", 7);
        assert!(inside.starts_with(&downloads));
        std::fs::write(&inside, b"ok").unwrap();

        let second = build_unique_download_path(&downloads, "../../evil:name?", "mp4", 8);
        assert_ne!(inside, second);
        assert!(second.starts_with(&downloads));

        assert_eq!(
            resolve_download_file_under_root(&downloads, inside.to_str().unwrap()).unwrap(),
            inside.canonicalize().unwrap()
        );
        assert!(resolve_download_file_under_root(&downloads, outside.to_str().unwrap()).is_err());
        assert!(resolve_download_file_under_root(&downloads, "../secret.mp4").is_err());

        #[cfg(unix)]
        {
            let link = downloads.join("escape.mp4");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(resolve_download_file_under_root(&downloads, link.to_str().unwrap()).is_err());
        }
    }

    #[test]
    fn credentials_merge_config_and_request_cookie() {
        let mut config = Config::default();
        config.kuaishou_cookie = Some("ks=1".into());
        config.user = Some(crate::server::config::UserConfig {
            bili_cookie: Some("SESSDATA=cfg".into()),
            douyin_cookie: Some("dy=cfg".into()),
            twitch_cookie: Some("tw=cfg".into()),
            ..Default::default()
        });
        let creds = build_vod_credentials(
            &config,
            "https://www.bilibili.com/video/BV1xx411c7mD",
            None,
        );
        assert_eq!(creds.bilibili_cookie.as_deref(), Some("SESSDATA=cfg"));
        assert_eq!(creds.douyin_cookie.as_deref(), Some("dy=cfg"));
        assert_eq!(creds.twitch_cookie.as_deref(), Some("tw=cfg"));
        assert_eq!(creds.kuaishou_cookie.as_deref(), Some("ks=1"));

        let overridden = build_vod_credentials(
            &config,
            "https://www.bilibili.com/video/BV1xx411c7mD",
            Some("SESSDATA=req"),
        );
        assert_eq!(overridden.bilibili_cookie.as_deref(), Some("SESSDATA=req"));
    }
}
