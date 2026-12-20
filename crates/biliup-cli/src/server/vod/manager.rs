use super::store::{self, NewVodTaskRecord, VodTaskRecord};
use crate::downloader::{
    apply_cookie_to_vod_credentials, build_mux_temp_path, load_user_cookie, parse_cookie_content,
    resolve_ffmpeg_external_mux_hook, sanitize_download_title,
};
use crate::server::common::live_image::{
    is_disallowed_hostname, is_public_ip, validate_public_http_url,
};
use crate::server::config::Config;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::uploader::{build_stateless_client, normalize_proxy};
use biliup::downloader::vod::{
    CancelToken, VodCredentials, VodDownloadOptions, VodError, VodFormat, VodInfo, VodRequest,
    VodStage, VodStreamKind, download_format, probe_vod, select_format,
};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tracing::{info, warn};

pub const STALE_RESTART_ERROR: &str = "服务重启导致下载中断，可点击重试继续";
pub const ENV_VOD_DOWNLOADS_DIR: &str = "BILIUP_VOD_DOWNLOADS_DIR";
const MAX_CONCURRENT_DOWNLOADS: usize = 2;
const PROGRESS_DB_FLUSH_INTERVAL: Duration = Duration::from_secs(1);
const VOD_DNS_TIMEOUT: Duration = Duration::from_secs(15);
const VOD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const VOD_READ_TIMEOUT: Duration = Duration::from_secs(60);
const VOD_MAX_REDIRECT_HOPS: usize = 10;
const VOD_CLIENT_UA: &str =
    "Mozilla/5.0 (X11; Linux x86_64; rv:60.1) Gecko/20100101 Firefox/60.1";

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

#[derive(Clone, Deserialize)]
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

impl std::fmt::Debug for CreateVodTaskRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateVodTaskRequest")
            .field("url", &self.url)
            .field("quality", &self.quality)
            .field("format_id", &self.format_id)
            .field("page", &self.page)
            .field("filename", &self.filename)
            .field(
                "has_cookie",
                &self.cookie.as_deref().is_some_and(|s| !s.trim().is_empty()),
            )
            .finish()
    }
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
    attempt_id: u64,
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
    fn new(attempt_id: u64, cancel: CancelToken, total_bytes: Option<u64>) -> Self {
        Self {
            attempt_id,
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

struct ReservedDownloadPath {
    path: PathBuf,
    reserved: Arc<Mutex<HashSet<PathBuf>>>,
}

impl ReservedDownloadPath {
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ReservedDownloadPath {
    fn drop(&mut self) {
        let mut guard = self
            .reserved
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.remove(&self.path);
    }
}

#[cfg(test)]
static TEST_VOD_DNS_RECORDS: std::sync::LazyLock<Mutex<HashMap<String, Vec<IpAddr>>>> =
    std::sync::LazyLock::new(Default::default);

#[cfg(test)]
pub(crate) fn register_test_vod_dns_records(host: &str, ips: Vec<IpAddr>) {
    TEST_VOD_DNS_RECORDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(host.trim_end_matches('.').to_ascii_lowercase(), ips);
}

async fn resolve_public_vod_host(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err("地址不能指向本机、内网或保留网络".to_string());
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    if is_disallowed_hostname(host) {
        return Err("地址不能指向本机、内网或保留网络".to_string());
    }

    #[cfg(test)]
    {
        let key = host.trim_end_matches('.').to_ascii_lowercase();
        if let Some(ips) = TEST_VOD_DNS_RECORDS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned()
        {
            if ips.is_empty() || ips.iter().any(|&ip| !is_public_ip(ip)) {
                return Err("地址解析结果包含本机、内网或保留网络 IP".to_string());
            }
            return Ok(ips
                .into_iter()
                .map(|ip| SocketAddr::new(ip, port))
                .collect());
        }
    }

    let resolved: Vec<SocketAddr> =
        tokio::time::timeout(VOD_DNS_TIMEOUT, tokio::net::lookup_host((host, port)))
            .await
            .map_err(|_| "DNS 解析超时".to_string())?
            .map_err(|_| "无法解析上游主机地址".to_string())?
            .collect();

    if resolved.is_empty() || resolved.iter().any(|addr| !is_public_ip(addr.ip())) {
        return Err("地址解析结果包含本机、内网或保留网络 IP".to_string());
    }
    Ok(resolved)
}

struct PublicVodDnsResolver;

impl Resolve for PublicVodDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs = resolve_public_vod_host(&host, 0)
                .await
                .map_err(std::io::Error::other)?;
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

pub struct VodDownloadManager {
    pool: ConnectionPool,
    config: Arc<RwLock<Config>>,
    semaphore: Arc<Semaphore>,
    live: Arc<Mutex<HashMap<i64, LiveTaskState>>>,
    reserved_paths: Arc<Mutex<HashSet<PathBuf>>>,
    next_attempt_id: AtomicU64,
    #[cfg(test)]
    allow_private_urls: std::sync::atomic::AtomicBool,
}

impl VodDownloadManager {
    pub fn new(pool: ConnectionPool, config: Arc<RwLock<Config>>) -> Self {
        Self {
            pool,
            config,
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_DOWNLOADS)),
            live: Arc::new(Mutex::new(HashMap::new())),
            reserved_paths: Arc::new(Mutex::new(HashSet::new())),
            next_attempt_id: AtomicU64::new(1),
            #[cfg(test)]
            allow_private_urls: std::sync::atomic::AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    pub fn set_allow_private_urls_for_test(&self, allow: bool) {
        self.allow_private_urls.store(allow, Ordering::Relaxed);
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
        let env_val = std::env::var(ENV_VOD_DOWNLOADS_DIR).ok();
        let cfg = self.config.read().unwrap();
        resolve_vod_downloads_dir(env_val.as_deref(), &cfg)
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

    fn should_enforce_public_urls(&self, proxy: Option<&str>) -> bool {
        let normalized = proxy.map(str::trim).filter(|s| !s.is_empty());
        if normalized.is_some() {
            return false;
        }
        #[cfg(test)]
        if self.allow_private_urls.load(Ordering::Relaxed) {
            return false;
        }
        true
    }

    async fn ensure_public_vod_url(
        &self,
        raw: &str,
        proxy: Option<&str>,
    ) -> Result<(), VodManagerError> {
        if !self.should_enforce_public_urls(proxy) {
            return Ok(());
        }
        let parsed = validate_public_http_url(raw).map_err(VodManagerError::BadRequest)?;
        if let Some(url::Host::Domain(domain)) = parsed.host() {
            let port = parsed
                .port_or_known_default()
                .ok_or_else(|| VodManagerError::BadRequest("请求地址端口无效".into()))?;
            resolve_public_vod_host(domain, port)
                .await
                .map_err(VodManagerError::BadRequest)?;
        }
        Ok(())
    }

    async fn ensure_public_vod_info(
        &self,
        info: &VodInfo,
        proxy: Option<&str>,
    ) -> Result<(), VodManagerError> {
        if !self.should_enforce_public_urls(proxy) {
            return Ok(());
        }
        let mut urls_to_check: Vec<&str> = Vec::new();
        if !info.webpage_url.trim().is_empty() {
            urls_to_check.push(info.webpage_url.trim());
        }
        for fmt in &info.formats {
            collect_format_urls(fmt, &mut urls_to_check);
        }

        let mut domains_to_resolve: HashSet<(String, u16)> = HashSet::new();
        for raw_url in urls_to_check {
            let parsed = validate_public_http_url(raw_url).map_err(VodManagerError::BadRequest)?;
            if let Some(url::Host::Domain(domain)) = parsed.host() {
                let port = parsed
                    .port_or_known_default()
                    .ok_or_else(|| VodManagerError::BadRequest("请求地址端口无效".into()))?;
                domains_to_resolve.insert((domain.to_ascii_lowercase(), port));
            }
        }
        for (domain, port) in domains_to_resolve {
            resolve_public_vod_host(&domain, port)
                .await
                .map_err(VodManagerError::BadRequest)?;
        }
        Ok(())
    }

    fn credentials_for(&self, url: &str, request_cookie: Option<&str>) -> VodCredentials {
        let cfg = self.config.read().unwrap().clone();
        build_vod_credentials(&cfg, url, request_cookie)
    }

    fn build_client(&self) -> Result<(reqwest::Client, Option<String>), VodManagerError> {
        let raw_proxy = self.effective_proxy();
        let proxy = normalize_proxy(raw_proxy.as_deref())
            .map_err(|err| VodManagerError::Internal(err.to_string()))?
            .map(ToOwned::to_owned);
        if !self.should_enforce_public_urls(proxy.as_deref()) {
            let client = build_stateless_client(HeaderMap::new(), proxy.as_deref())
                .map(|c| c.client)
                .map_err(|err| VodManagerError::Internal(err.to_string()))?;
            return Ok((client, proxy));
        }

        let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= VOD_MAX_REDIRECT_HOPS {
                return attempt.error("上游重定向次数过多");
            }
            match validate_public_http_url(attempt.url().as_str()) {
                Ok(_) => attempt.follow(),
                Err(reason) => attempt.error(reason),
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .user_agent(VOD_CLIENT_UA)
            .connect_timeout(VOD_CONNECT_TIMEOUT)
            .read_timeout(VOD_READ_TIMEOUT)
            .redirect(redirect_policy)
            .dns_resolver(Arc::new(PublicVodDnsResolver))
            .build()
            .map_err(|err| VodManagerError::Internal(format!("初始化 HTTP 客户端失败: {err}")))?;
        Ok((client, None))
    }

    async fn probe_with_client(
        &self,
        client: &reqwest::Client,
        proxy: Option<&str>,
        url: &str,
        page: Option<usize>,
        cookie: Option<&str>,
    ) -> Result<VodInfo, VodManagerError> {
        self.ensure_public_vod_url(url, proxy).await?;
        let credentials = self.credentials_for(url, cookie);
        let info = probe_vod(VodRequest {
            client: client.clone(),
            url: url.to_string(),
            page,
            credentials,
        })
        .await?;
        self.ensure_public_vod_info(&info, proxy).await?;
        Ok(info)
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
        let (client, proxy) = self.build_client()?;
        self.probe_with_client(&client, proxy.as_deref(), trimmed, page, cookie)
            .await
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

        let preferred_filename = req
            .filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        if let Some(ref custom_name) = preferred_filename {
            let clean_stem = sanitize_preferred_vod_stem(custom_name, &format.ext);
            let clean_ext = sanitize_ext(&format.ext);
            let seeded = self
                .downloads_dir()
                .join(format!("{clean_stem}.{clean_ext}"));
            let seeded_str = seeded.to_string_lossy().into_owned();
            store::set_output_path(&self.pool, record.id, &seeded_str).await?;
        }

        let cancel = CancelToken::new();
        let attempt_id = self.next_attempt_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut guard = self.live.lock().unwrap_or_else(PoisonError::into_inner);
            guard.insert(
                record.id,
                LiveTaskState::new(attempt_id, cancel.clone(), format.filesize),
            );
        }

        let manager = Arc::clone(self);
        let task_id = record.id;
        tokio::spawn(async move {
            manager
                .run_download_job(
                    task_id,
                    attempt_id,
                    Some((info, format)),
                    preferred_filename,
                    None,
                    false,
                    cancel,
                )
                .await;
        });

        self.get_task(record.id).await
    }

    pub async fn cancel_task(&self, id: i64) -> Result<VodTaskView, VodManagerError> {
        let row = self.get_task_record(id).await?;
        if matches!(
            row.status.as_str(),
            "completed" | "failed" | "canceled" | "cancelled"
        ) {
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
        store::mark_canceled(&self.pool, id).await?;
        self.get_task(id).await
    }

    pub async fn retry_task(self: &Arc<Self>, id: i64) -> Result<VodTaskView, VodManagerError> {
        let row = self.get_task_record(id).await?;
        let had_partial_bytes = row.downloaded_bytes > 0;
        let reset = store::reset_for_retry(&self.pool, id).await?;
        if !reset {
            let latest = self.get_task_record(id).await?;
            if latest.status == "completed" {
                return Err(VodManagerError::Conflict("任务已完成，无需重试".into()));
            }
            return Err(VodManagerError::Conflict("任务正在进行中，无法重试".into()));
        }

        let cancel = CancelToken::new();
        let attempt_id = self.next_attempt_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut guard = self.live.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(prev) = guard.get(&id) {
                prev.cancel.cancel();
            }
            guard.insert(
                id,
                LiveTaskState::new(
                    attempt_id,
                    cancel.clone(),
                    row.total_bytes.and_then(|b| u64::try_from(b).ok()),
                ),
            );
        }

        let manager = Arc::clone(self);
        tokio::spawn(async move {
            manager
                .run_download_job(
                    id,
                    attempt_id,
                    None,
                    None,
                    None,
                    had_partial_bytes,
                    cancel,
                )
                .await;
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
            cleanup_task_files_under_root(&self.downloads_dir(), output_path, id).await;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_download_job(
        self: Arc<Self>,
        task_id: i64,
        attempt_id: u64,
        preprobed: Option<(VodInfo, VodFormat)>,
        preferred_filename: Option<String>,
        request_cookie: Option<String>,
        had_partial_bytes: bool,
        cancel: CancelToken,
    ) {
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                self.finish_canceled(task_id, attempt_id).await;
                return;
            }
            permit = self.semaphore.clone().acquire_owned() => match permit {
                Ok(p) => p,
                Err(_) => {
                    self.finish_failed(task_id, attempt_id, "下载调度器已关闭").await;
                    return;
                }
            }
        };
        let _permit = permit;

        if cancel.is_cancelled() || !self.is_current_attempt(task_id, attempt_id) {
            self.finish_canceled(task_id, attempt_id).await;
            return;
        }

        let (client, proxy) = match self.build_client() {
            Ok(pair) => pair,
            Err(err) => {
                self.finish_failed(task_id, attempt_id, &err.to_string())
                    .await;
                return;
            }
        };

        let mut persisted_output_path: Option<String> = None;

        let (info, format) = match preprobed {
            Some((info, fmt)) => {
                if let Err(err) = self.ensure_public_vod_info(&info, proxy.as_deref()).await {
                    self.finish_failed(task_id, attempt_id, &err.to_string())
                        .await;
                    return;
                }
                (info, fmt)
            }
            None => {
                let row = match store::get_task(&self.pool, task_id).await {
                    Ok(Some(r)) => r,
                    _ => {
                        self.remove_live_if_attempt(task_id, attempt_id);
                        return;
                    }
                };
                persisted_output_path = row.output_path.clone();
                if !self.is_current_attempt(task_id, attempt_id) {
                    return;
                }
                let _ = store::update_status_if_not_canceled(&self.pool, task_id, "probing", None)
                    .await;
                self.set_live_stage(task_id, attempt_id, "probing");
                let page = row.page_index.and_then(|p| usize::try_from(p).ok());
                let probed = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(VodManagerError::Vod(VodError::Cancelled)),
                    res = self.probe_with_client(
                        &client,
                        proxy.as_deref(),
                        &row.url,
                        page,
                        request_cookie.as_deref(),
                    ) => res,
                };
                let info = match probed {
                    Ok(info) => info,
                    Err(VodManagerError::Vod(VodError::Cancelled)) => {
                        self.finish_canceled(task_id, attempt_id).await;
                        return;
                    }
                    Err(err) => {
                        if cancel.is_cancelled() {
                            self.finish_canceled(task_id, attempt_id).await;
                        } else {
                            self.finish_failed(task_id, attempt_id, &err.to_string())
                                .await;
                        }
                        return;
                    }
                };
                let selected = match select_format(&info.formats, Some(&row.format_id)) {
                    Ok(fmt) => fmt.clone(),
                    Err(err) => {
                        self.finish_failed(task_id, attempt_id, &err.to_string())
                            .await;
                        return;
                    }
                };
                if !self.is_current_attempt(task_id, attempt_id) || cancel.is_cancelled() {
                    self.finish_canceled(task_id, attempt_id).await;
                    return;
                }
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

        if cancel.is_cancelled() || !self.is_current_attempt(task_id, attempt_id) {
            self.finish_canceled(task_id, attempt_id).await;
            return;
        }

        let downloads_dir = self.downloads_dir();
        if let Err(err) = tokio::fs::create_dir_all(&downloads_dir).await {
            self.finish_failed(task_id, attempt_id, &format!("无法创建下载目录: {err}"))
                .await;
            return;
        }

        let persisted_stem = persisted_output_path
            .as_deref()
            .and_then(|p| Path::new(p).file_stem())
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let stem_source = preferred_filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|custom| sanitize_preferred_vod_stem(custom, &format.ext))
            .or_else(|| persisted_stem.map(ToOwned::to_owned))
            .unwrap_or_else(|| info.title.clone());

        let own_resumable = persisted_output_path
            .as_deref()
            .filter(|_| had_partial_bytes)
            .map(Path::new);

        let reserved_output =
            self.reserve_download_path(&downloads_dir, &stem_source, &format.ext, task_id, own_resumable);
        let output_path = reserved_output.path().to_path_buf();
        let output_path_str = output_path.to_string_lossy().into_owned();
        if !self.is_current_attempt(task_id, attempt_id) || cancel.is_cancelled() {
            self.finish_canceled(task_id, attempt_id).await;
            return;
        }
        let _ = store::set_output_path(&self.pool, task_id, &output_path_str).await;
        let _ =
            store::update_status_if_not_canceled(&self.pool, task_id, "downloading", None).await;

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
                if let Some(state) = guard
                    .get_mut(&task_id)
                    .filter(|s| s.attempt_id == attempt_id)
                {
                    state.stage = Some(stage_name.to_string());
                    state.downloaded_bytes = progress.downloaded_bytes;
                    if progress.total_bytes.is_some() {
                        state.total_bytes = progress.total_bytes;
                    }
                    state.speed_bytes_per_sec = progress.speed_bytes_per_sec;
                    state.segments_done = progress.segments_done;
                    state.segments_total = progress.segments_total;
                    if progress.stage == VodStage::Completed {
                        false
                    } else {
                        let stage_changed = state.last_stage_name.as_deref() != Some(stage_name);
                        let elapsed = state.last_db_flush.elapsed() >= PROGRESS_DB_FLUSH_INTERVAL;
                        if stage_changed || elapsed {
                            state.last_stage_name = Some(stage_name.to_string());
                            state.last_db_flush = Instant::now();
                            true
                        } else {
                            false
                        }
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
                if cancel.is_cancelled() || !self.is_current_attempt(task_id, attempt_id) {
                    let _ = tokio::fs::remove_file(&res.output_path).await;
                    self.finish_canceled(task_id, attempt_id).await;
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
                self.remove_live_if_attempt(task_id, attempt_id);
                drop(reserved_output);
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
                self.finish_canceled(task_id, attempt_id).await;
            }
            Err(err) => {
                if cancel.is_cancelled() {
                    self.finish_canceled(task_id, attempt_id).await;
                } else {
                    warn!(task_id, %err, "VOD 下载任务失败");
                    self.finish_failed(task_id, attempt_id, &err.to_string())
                        .await;
                }
            }
        }
    }

    fn reserve_download_path(
        &self,
        dir: &Path,
        stem_source: &str,
        ext: &str,
        task_id: i64,
        own_resumable: Option<&Path>,
    ) -> ReservedDownloadPath {
        let mut guard = self
            .reserved_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let chosen = build_unique_download_path_inner(
            dir,
            stem_source,
            ext,
            task_id,
            &guard,
            own_resumable,
        );
        guard.insert(chosen.clone());
        ReservedDownloadPath {
            path: chosen,
            reserved: Arc::clone(&self.reserved_paths),
        }
    }

    fn is_current_attempt(&self, task_id: i64, attempt_id: u64) -> bool {
        self.live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&task_id)
            .is_some_and(|s| s.attempt_id == attempt_id)
    }

    fn set_live_stage(&self, task_id: i64, attempt_id: u64, stage: &str) {
        let mut guard = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(state) = guard
            .get_mut(&task_id)
            .filter(|s| s.attempt_id == attempt_id)
        {
            state.stage = Some(stage.to_string());
            state.last_stage_name = Some(stage.to_string());
        }
    }

    fn remove_live_if_attempt(&self, task_id: i64, attempt_id: u64) -> bool {
        let mut guard = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        if guard
            .get(&task_id)
            .is_some_and(|s| s.attempt_id == attempt_id)
        {
            guard.remove(&task_id);
            true
        } else {
            false
        }
    }

    async fn finish_canceled(&self, task_id: i64, attempt_id: u64) {
        if self.remove_live_if_attempt(task_id, attempt_id) {
            let _ = store::mark_canceled(&self.pool, task_id).await;
        }
    }

    async fn finish_failed(&self, task_id: i64, attempt_id: u64, message: &str) {
        if self.remove_live_if_attempt(task_id, attempt_id) {
            let _ = store::update_status_if_not_canceled(
                &self.pool,
                task_id,
                "failed",
                Some(message),
            )
            .await;
        }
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
    let status = if row.status == "cancelled" {
        "canceled".to_string()
    } else {
        row.status
    };
    let is_terminal = matches!(status.as_str(), "completed" | "failed" | "canceled");
    let active_live = if is_terminal { None } else { live };

    let file_name = row.output_path.as_deref().and_then(|p| {
        Path::new(p)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
    });
    let downloaded_bytes = active_live
        .map(|s| s.downloaded_bytes)
        .unwrap_or_else(|| u64::try_from(row.downloaded_bytes.max(0)).unwrap_or(0));
    let total_bytes = active_live
        .and_then(|s| s.total_bytes)
        .or_else(|| row.total_bytes.and_then(|b| u64::try_from(b).ok()));
    let speed_bytes_per_sec = active_live.map(|s| s.speed_bytes_per_sec).unwrap_or(0);
    let stage = active_live
        .and_then(|s| s.stage.clone())
        .or_else(|| match status.as_str() {
            "completed" => Some("completed".to_string()),
            "probing" => Some("probing".to_string()),
            "muxing" => Some("muxing".to_string()),
            _ => None,
        });
    let segments_done = active_live.and_then(|s| s.segments_done);
    let segments_total = active_live.and_then(|s| s.segments_total);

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
        status,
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

pub(crate) fn resolve_vod_downloads_dir(env_override: Option<&str>, config: &Config) -> PathBuf {
    if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            return path;
        }
    }
    config.recording_root().join("downloads")
}

fn collect_format_urls<'a>(fmt: &'a VodFormat, out: &mut Vec<&'a str>) {
    match &fmt.kind {
        VodStreamKind::Progressive { url, backup_urls } => {
            if !url.trim().is_empty() {
                out.push(url.trim());
            }
            for b in backup_urls {
                if !b.trim().is_empty() {
                    out.push(b.trim());
                }
            }
        }
        VodStreamKind::Dash {
            video_url,
            video_backup_urls,
            audio_url,
            audio_backup_urls,
        } => {
            if !video_url.trim().is_empty() {
                out.push(video_url.trim());
            }
            for b in video_backup_urls {
                if !b.trim().is_empty() {
                    out.push(b.trim());
                }
            }
            if let Some(aud) = audio_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                out.push(aud);
            }
            for b in audio_backup_urls {
                if !b.trim().is_empty() {
                    out.push(b.trim());
                }
            }
        }
        VodStreamKind::Hls {
            manifest_url,
            audio_manifest_url,
        } => {
            if !manifest_url.trim().is_empty() {
                out.push(manifest_url.trim());
            }
            if let Some(aud) = audio_manifest_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push(aud);
            }
        }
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

    if let Some(req_cookie) = request_cookie.map(str::trim).filter(|s| !s.is_empty())
        && let Some(loaded) = parse_cookie_content(req_cookie, url)
    {
        apply_cookie_to_vod_credentials(url, None, Some(&loaded), &mut creds);
    }

    creds
}

fn sanitize_preferred_vod_stem(raw: &str, ext: &str) -> String {
    let trimmed = raw.trim();
    let clean_ext = sanitize_ext(ext);
    let suffix = format!(".{clean_ext}");
    let without_ext = if trimmed.len() > suffix.len()
        && trimmed[trimmed.len() - suffix.len()..].eq_ignore_ascii_case(&suffix)
    {
        &trimmed[..trimmed.len() - suffix.len()]
    } else {
        trimmed
    };
    sanitize_vod_filename_stem(without_ext)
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

fn part_path_for(output_path: &Path) -> PathBuf {
    let mut os = output_path.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn sibling_part_path(output_path: &Path, suffix: &str) -> PathBuf {
    let stem = output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("vod");
    let name = format!("{stem}.{suffix}");
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

fn is_matching_part_filename(entry_name: &str, file_name: &str, stem: &str) -> bool {
    entry_name == format!("{file_name}.part")
        || entry_name == format!("{stem}.video.part")
        || entry_name == format!("{stem}.audio.part")
        || (entry_name.starts_with(&format!("{file_name}.")) && entry_name.ends_with(".part"))
}

fn dir_has_matching_part_files(dir: &Path, candidate: &Path) -> bool {
    let Some(file_name) = candidate.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(stem) = candidate.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str()
            && is_matching_part_filename(name, file_name, stem)
        {
            return true;
        }
    }
    false
}

fn candidate_has_artifacts(candidate: &Path, own_resumable: Option<&Path>) -> bool {
    if candidate.exists() || candidate.with_extension("ts").exists() {
        return true;
    }
    if build_mux_temp_path(candidate).exists() {
        return true;
    }
    if own_resumable.is_some_and(|own| own == candidate) {
        return false;
    }
    if part_path_for(candidate).exists()
        || sibling_part_path(candidate, "video.part").exists()
        || sibling_part_path(candidate, "audio.part").exists()
    {
        return true;
    }
    candidate
        .parent()
        .is_some_and(|dir| dir_has_matching_part_files(dir, candidate))
}

fn reserved_conflicts(reserved: &HashSet<PathBuf>, candidate: &Path) -> bool {
    if reserved.contains(candidate) {
        return true;
    }
    let cand_parent = candidate.parent();
    let cand_stem = candidate.file_stem();
    reserved.iter().any(|r| {
        r.parent() == cand_parent && cand_stem.is_some() && r.file_stem() == cand_stem
    })
}

fn build_unique_download_path_inner(
    dir: &Path,
    title: &str,
    ext: &str,
    task_id: i64,
    reserved: &HashSet<PathBuf>,
    own_resumable: Option<&Path>,
) -> PathBuf {
    let stem = sanitize_vod_filename_stem(title);
    let ext = sanitize_ext(ext);
    let candidate = dir.join(format!("{stem}.{ext}"));
    if !reserved_conflicts(reserved, &candidate)
        && !candidate_has_artifacts(&candidate, own_resumable)
    {
        return candidate;
    }
    for n in 1..=99 {
        let numbered = dir.join(format!("{stem} ({n}).{ext}"));
        if !reserved_conflicts(reserved, &numbered)
            && !candidate_has_artifacts(&numbered, None)
        {
            return numbered;
        }
    }
    let fallback = dir.join(format!("{stem}-{task_id}.{ext}"));
    if !reserved_conflicts(reserved, &fallback) && !candidate_has_artifacts(&fallback, None) {
        return fallback;
    }
    for n in 1..=999 {
        let extra = dir.join(format!("{stem}-{task_id}-{n}.{ext}"));
        if !reserved_conflicts(reserved, &extra) && !candidate_has_artifacts(&extra, None) {
            return extra;
        }
    }
    fallback
}

pub fn build_unique_download_path(dir: &Path, title: &str, ext: &str, task_id: i64) -> PathBuf {
    build_unique_download_path_inner(dir, title, ext, task_id, &HashSet::new(), None)
}

async fn cleanup_task_files_under_root(downloads_root: &Path, output_path: &str, task_id: i64) {
    if let Ok(canonical) = resolve_download_file_under_root(downloads_root, output_path)
        && let Err(err) = tokio::fs::remove_file(&canonical).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        warn!(task_id, path = %canonical.display(), %err, "删除 VOD 文件失败");
    }

    let Ok(root) = downloads_root.canonicalize() else {
        return;
    };
    let trimmed = output_path.trim();
    if trimmed.is_empty() {
        return;
    }
    let requested = Path::new(trimmed);
    if requested
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return;
    }
    let Some(file_name) = requested.file_name().filter(|n| !n.is_empty()) else {
        return;
    };
    let confined_base = if requested.is_absolute() {
        let Some(parent) = requested.parent().and_then(|p| p.canonicalize().ok()) else {
            return;
        };
        if !parent.starts_with(&root) {
            return;
        }
        parent.join(file_name)
    } else {
        root.join(file_name)
    };

    let mut siblings = vec![
        part_path_for(&confined_base),
        sibling_part_path(&confined_base, "video.part"),
        sibling_part_path(&confined_base, "audio.part"),
        build_mux_temp_path(&confined_base),
    ];
    if let (Some(parent_dir), Some(fname_str), Some(stem_str)) = (
        confined_base.parent(),
        confined_base.file_name().and_then(|n| n.to_str()),
        confined_base.file_stem().and_then(|s| s.to_str()),
    ) && let Ok(entries) = std::fs::read_dir(parent_dir)
    {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && is_matching_part_filename(name, fname_str, stem_str)
            {
                siblings.push(entry.path());
            }
        }
    }

    for sib in siblings {
        let is_regular = tokio::fs::symlink_metadata(&sib)
            .await
            .is_ok_and(|m| m.file_type().is_file() && !m.file_type().is_symlink());
        if !is_regular {
            continue;
        }
        if let Ok(canon) = sib.canonicalize()
            && canon.starts_with(&root)
            && canon.is_file()
        {
            let _ = tokio::fs::remove_file(&canon).await;
        }
    }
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

        // Cross-site JSON/Netscape exports with 0 domain matches MUST NOT fall back to raw_cookie!
        let bili_json = r#"[{"domain":".bilibili.com","name":"SESSDATA","value":"secret_sess"}]"#;
        let yt_creds = build_vod_credentials(
            &Config::default(),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            Some(bili_json),
        );
        assert!(yt_creds.raw_cookie.is_none());
        assert!(yt_creds.youtube_cookie.is_none());

        let netscape_bili =
            ".bilibili.com\tTRUE\t/\tTRUE\t2000000000\tSESSDATA\tsecret_netscape";
        let direct_creds = build_vod_credentials(
            &Config::default(),
            "https://cdn.example.com/video.mp4",
            Some(netscape_bili),
        );
        assert!(direct_creds.raw_cookie.is_none());

        // Redacted Debug on CreateVodTaskRequest never prints cookie secret.
        let create_req = CreateVodTaskRequest {
            url: "https://example.com/v.mp4".into(),
            quality: None,
            format_id: None,
            page: None,
            filename: Some("demo".into()),
            cookie: Some("SESSDATA=ultra_secret_token".into()),
        };
        let dbg = format!("{create_req:?}");
        assert!(!dbg.contains("ultra_secret_token"), "{dbg}");
        assert!(dbg.contains("has_cookie: true"), "{dbg}");
    }

    #[tokio::test]
    async fn ssrf_rejects_private_loopback_metadata_and_dns_rebinding_urls() {
        let (dir, pool) = temp_pool().await;
        let config = Arc::new(RwLock::new(Config {
            recording_dir: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }));
        let manager = Arc::new(VodDownloadManager::new(pool, config));

        for blocked in [
            "http://127.0.0.1:8080/video.mp4",
            "http://[::1]:8080/video.mp4",
            "http://localhost:8080/video.mp4",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal.mp4",
            "http://192.168.1.1/router.mp4",
            "http://100.64.0.1/cgnat.mp4",
            "file:///etc/passwd",
        ] {
            let err = manager.probe(blocked, None, None).await.unwrap_err();
            assert!(
                matches!(err, VodManagerError::BadRequest(_)),
                "expected BadRequest SSRF block for {blocked}, got {err:?}"
            );
        }

        // Domain resolving to loopback / metadata IP is also blocked.
        register_test_vod_dns_records(
            "rebind-vod.example",
            vec!["169.254.169.254".parse().unwrap()],
        );
        let rebind_err = manager
            .probe("https://rebind-vod.example/video.mp4", None, None)
            .await
            .unwrap_err();
        assert!(matches!(rebind_err, VodManagerError::BadRequest(_)));

        // Post-probe format URL validation also blocks private stream / backup URLs.
        let poisoned_info = VodInfo {
            platform: "direct".into(),
            id: "1".into(),
            title: "poison".into(),
            uploader: None,
            duration_secs: None,
            cover_url: None,
            webpage_url: "https://93.184.216.34/watch".into(),
            description: None,
            current_page: None,
            pages: vec![],
            formats: vec![VodFormat {
                format_id: "1".into(),
                label: "1080P".into(),
                quality_rank: 1080,
                width: Some(1920),
                height: Some(1080),
                fps: None,
                vcodec: None,
                acodec: None,
                bitrate_kbps: None,
                filesize: None,
                ext: "mp4".into(),
                kind: VodStreamKind::Dash {
                    video_url: "https://93.184.216.34/v.m4s".into(),
                    video_backup_urls: vec!["http://127.0.0.1:9000/internal".into()],
                    audio_url: None,
                    audio_backup_urls: vec![],
                },
                headers: HashMap::new(),
                requires_login: false,
                audio_only: false,
            }],
        };
        assert!(matches!(
            manager.ensure_public_vod_info(&poisoned_info, None).await,
            Err(VodManagerError::BadRequest(_))
        ));
    }

    #[tokio::test]
    async fn canceled_status_progress_terminal_guard_and_ext_update_work() {
        let (dir, pool) = temp_pool().await;
        let config = Arc::new(RwLock::new(Config {
            recording_dir: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }));
        let manager = Arc::new(VodDownloadManager::new(pool.clone(), config));

        let task = store::insert_task(
            &pool,
            &NewVodTaskRecord {
                url: "https://www.bilibili.com/video/BV1xx411c7mD".into(),
                platform: "bilibili".into(),
                title: "进度竞态测试".into(),
                uploader: None,
                cover_url: None,
                duration_secs: None,
                page_index: None,
                format_id: "80".into(),
                format_label: "1080P".into(),
                ext: "mp4".into(),
                status: "downloading".into(),
                total_bytes: Some(1000),
            },
        )
        .await
        .unwrap();

        // Active task accepts progress updates.
        assert!(
            store::update_progress(&pool, task.id, "downloading", 500, Some(1000))
                .await
                .unwrap()
        );

        // Mark completed with .ts extension rewrite (e.g. single-stream MPEG-TS HLS).
        assert!(
            store::mark_completed(&pool, task.id, "downloads/rewritten_stream.ts", 1000)
                .await
                .unwrap()
        );

        // Delayed update_progress MUST NOT overwrite 'completed' back to 'downloading' or 'muxing'!
        assert!(
            !store::update_progress(&pool, task.id, "downloading", 600, Some(1000))
                .await
                .unwrap()
        );
        assert!(
            !store::update_progress(&pool, task.id, "muxing", 1000, Some(1000))
                .await
                .unwrap()
        );

        let completed_view = manager.get_task(task.id).await.unwrap();
        assert_eq!(completed_view.status, "completed");
        assert_eq!(completed_view.ext, "ts");
        assert_eq!(completed_view.file_name.as_deref(), Some("rewritten_stream.ts"));
        assert_eq!(completed_view.downloaded_bytes, 1000);
        assert!(completed_view.completed_at.is_some());

        // Canceled spelling is strictly single-'l' "canceled", and legacy 'cancelled' normalizes too.
        let task2 = store::insert_task(
            &pool,
            &NewVodTaskRecord {
                url: "https://www.bilibili.com/video/BV2xx411c7mD".into(),
                platform: "bilibili".into(),
                title: "取消测试".into(),
                uploader: None,
                cover_url: None,
                duration_secs: None,
                page_index: None,
                format_id: "80".into(),
                format_label: "1080P".into(),
                ext: "mp4".into(),
                status: "downloading".into(),
                total_bytes: None,
            },
        )
        .await
        .unwrap();
        let canceled_view = manager.cancel_task(task2.id).await.unwrap();
        assert_eq!(canceled_view.status, "canceled");
        assert!(
            !store::update_progress(&pool, task2.id, "downloading", 100, None)
                .await
                .unwrap()
        );

        store::update_status(&pool, task2.id, "cancelled", None)
            .await
            .unwrap();
        assert_eq!(manager.get_task(task2.id).await.unwrap().status, "canceled");
    }

    #[tokio::test]
    async fn concurrent_retry_returns_conflict_and_stale_attempt_cannot_clobber_new_attempt() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let (dir, pool) = temp_pool().await;
        let config = Arc::new(RwLock::new(Config {
            recording_dir: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }));
        let manager = Arc::new(VodDownloadManager::new(pool.clone(), config));
        manager.set_allow_private_urls_for_test(true);

        let payload = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isomdata".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload_clone = payload.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let body = payload_clone.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let is_head = String::from_utf8_lossy(&buf[..n]).starts_with("HEAD ");
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    if !is_head {
                        let _ = stream.write_all(&body).await;
                    }
                });
            }
        });

        let created = manager
            .create_task(CreateVodTaskRequest {
                url: format!("http://{addr}/lecture.mp4"),
                quality: None,
                format_id: None,
                page: None,
                filename: Some("my_custom_lecture".into()),
                cookie: None,
            })
            .await
            .unwrap();

        // Wait briefly or force failed state to test concurrent retry + custom filename preservation.
        for _ in 0..50 {
            let cur = manager.get_task(created.id).await.unwrap();
            if cur.status == "completed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let first_done = manager.get_task(created.id).await.unwrap();
        assert_eq!(first_done.status, "completed");
        assert_eq!(first_done.file_name.as_deref(), Some("my_custom_lecture.mp4"));

        // Remove the first completed file and simulate a failed task before retry.
        let first_file = PathBuf::from(first_done.output_path.as_deref().unwrap());
        std::fs::remove_file(&first_file).unwrap();
        store::update_status(&pool, created.id, "failed", Some("network glitch"))
            .await
            .unwrap();

        // Fire two concurrent retry_task calls: exactly ONE wins, the other returns Conflict!
        let m1 = Arc::clone(&manager);
        let m2 = Arc::clone(&manager);
        let (r1, r2) = tokio::join!(m1.retry_task(created.id), m2.retry_task(created.id));
        let successes = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
        let conflicts = [&r1, &r2]
            .iter()
            .filter(|r| matches!(r, Err(VodManagerError::Conflict(_))))
            .count();
        assert_eq!(successes, 1, "expected 1 retry winner: {r1:?} vs {r2:?}");
        assert_eq!(conflicts, 1, "expected 1 retry 409 conflict: {r1:?} vs {r2:?}");

        // Simulate stale attempt_id 1 finishing canceled/failed AFTER attempt 2 is active: must be ignored!
        manager.finish_canceled(created.id, 1).await;
        manager.finish_failed(created.id, 1, "stale error").await;

        for _ in 0..50 {
            let cur = manager.get_task(created.id).await.unwrap();
            if cur.status == "completed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let retried_done = manager.get_task(created.id).await.unwrap();
        assert_eq!(retried_done.status, "completed");
        assert_eq!(
            retried_done.file_name.as_deref(),
            Some("my_custom_lecture.mp4"),
            "preferred custom filename must survive retry"
        );
    }

    #[tokio::test]
    async fn path_reservation_delete_part_cleanup_and_downloads_dir_env_override() {
        let (dir, pool) = temp_pool().await;
        let cfg = Config {
            recording_dir: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        };
        let config = Arc::new(RwLock::new(cfg.clone()));
        let manager = VodDownloadManager::new(pool.clone(), config);
        let downloads = manager.downloads_dir();
        std::fs::create_dir_all(&downloads).unwrap();

        // 1. Concurrent reservations for the same title never collide even before files exist.
        let r1 = manager.reserve_download_path(&downloads, "Same Title", "mp4", 10, None);
        let r2 = manager.reserve_download_path(&downloads, "Same Title", "mp4", 11, None);
        assert_eq!(r1.path(), downloads.join("Same Title.mp4"));
        assert_eq!(r2.path(), downloads.join("Same Title (1).mp4"));
        drop(r1);
        drop(r2);

        // 2. Existing .part / .video.part / .audio.part siblings prevent collision too,
        // and delete_task(id, true) removes confined .part siblings while sparing outside files.
        let base = downloads.join("Partial Video.mp4");
        let part1 = downloads.join("Partial Video.mp4.part");
        let part2 = downloads.join("Partial Video.video.part");
        let part3 = downloads.join("Partial Video.audio.part");
        let part4 = downloads.join("Partial Video.mp4.deadbeef.part");
        let mux_tmp = downloads.join("Partial Video.muxing.mp4");
        for p in [&part1, &part2, &part3, &part4, &mux_tmp] {
            std::fs::write(p, b"partial").unwrap();
        }
        let next = build_unique_download_path(&downloads, "Partial Video", "mp4", 12);
        assert_eq!(next, downloads.join("Partial Video (1).mp4"));

        let row = store::insert_task(
            &pool,
            &NewVodTaskRecord {
                url: "https://www.bilibili.com/video/BV9xx411c7mD".into(),
                platform: "bilibili".into(),
                title: "Partial Video".into(),
                uploader: None,
                cover_url: None,
                duration_secs: None,
                page_index: None,
                format_id: "80".into(),
                format_label: "1080P".into(),
                ext: "mp4".into(),
                status: "failed".into(),
                total_bytes: None,
            },
        )
        .await
        .unwrap();
        store::set_output_path(&pool, row.id, base.to_str().unwrap())
            .await
            .unwrap();

        manager.delete_task(row.id, true).await.unwrap();
        for p in [&part1, &part2, &part3, &part4, &mux_tmp] {
            assert!(!p.exists(), "expected {} to be deleted", p.display());
        }

        // 3. BILIUP_VOD_DOWNLOADS_DIR honors absolute non-empty paths and ignores relative/empty.
        let abs_override = dir.path().join("ios_documents_downloads");
        assert_eq!(
            resolve_vod_downloads_dir(abs_override.to_str(), &cfg),
            abs_override
        );
        assert_eq!(
            resolve_vod_downloads_dir(Some("relative/downloads"), &cfg),
            cfg.recording_root().join("downloads")
        );
        assert_eq!(
            resolve_vod_downloads_dir(Some("   "), &cfg),
            cfg.recording_root().join("downloads")
        );
    }
}
