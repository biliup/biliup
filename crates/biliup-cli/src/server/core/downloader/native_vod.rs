//! In-process pure-Rust VOD downloader runtime (`DownloaderRuntime::Vod`).
//!
//! Replaces external `yt-dlp` for YouTube playback/VOD, Twitch Videos/Clips, and General VOD
//! monitoring on Android, iOS, and desktops without `yt-dlp`. Uses `biliup::downloader::vod`
//! (`probe_vod` + `download_format` + pure-Rust ISO-BMFF `vod/muxer.rs`), SSRF-safe public DNS
//! pinning (`PublicDnsResolver`), live `ByteCounter` reporting, cooperative `CancelToken`, and
//! crash-safe `download_archive` commit on clean completion.

use crate::downloader::{load_user_cookie, resolve_ffmpeg_external_mux_hook};
use crate::server::common::public_http::{
    PublicDnsResolver, resolve_public_addrs, validate_public_http_url,
};
use crate::server::core::downloader::{
    DownloadConfig as RuntimeDownloadConfig, DownloadStatus, SegmentEvent, SegmentInfo,
};
use crate::server::errors::{AppError, AppResult};
use crate::uploader::{build_stateless_client, normalize_proxy};
use biliup::downloader::vod::{
    CancelToken, VodCredentials, VodDownloadOptions, VodError, VodFormat, VodInfo, VodRequest,
    VodStreamKind, download_format, probe_vod, select_format,
};
use error_stack::{ResultExt, bail};
use reqwest::header::HeaderMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};
use url::Url;

const VOD_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const VOD_READ_TIMEOUT: Duration = Duration::from_secs(60);
const VOD_DNS_TIMEOUT: Duration = Duration::from_secs(10);
const VOD_MAX_REDIRECT_HOPS: usize = 10;
const VOD_CLIENT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

#[derive(Clone, Default)]
pub struct NativeVodConfig {
    pub webpage_url: String,
    pub download_url: Option<String>,
    pub cookies_file: Option<PathBuf>,
    pub proxy: Option<String>,
    pub prefer_vcodec: Option<String>,
    pub prefer_acodec: Option<String>,
    pub max_filesize: Option<String>,
    pub max_height: Option<u32>,
    pub download_archive: Option<PathBuf>,
    pub use_live_cover: bool,
    pub cover_url: Option<String>,
}

impl std::fmt::Debug for NativeVodConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeVodConfig")
            .field("webpage_url", &self.webpage_url)
            .field("has_download_url", &self.download_url.is_some())
            .field("has_cookies_file", &self.cookies_file.is_some())
            .field("has_proxy", &self.proxy.is_some())
            .field("prefer_vcodec", &self.prefer_vcodec)
            .field("prefer_acodec", &self.prefer_acodec)
            .field("max_filesize", &self.max_filesize)
            .field("max_height", &self.max_height)
            .field("download_archive", &self.download_archive)
            .field("use_live_cover", &self.use_live_cover)
            .finish()
    }
}

pub struct NativeVodDownloader {
    cfg: NativeVodConfig,
    cancel: CancelToken,
    #[cfg(test)]
    allow_private_urls: bool,
}

impl NativeVodDownloader {
    pub fn new(cfg: NativeVodConfig) -> Self {
        Self {
            cfg,
            cancel: CancelToken::new(),
            #[cfg(test)]
            allow_private_urls: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn proxy(&self) -> Option<&str> {
        self.cfg.proxy.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn with_allow_private_urls_for_test(mut self, allow: bool) -> Self {
        self.allow_private_urls = allow;
        self
    }

    pub async fn stop(&self) -> AppResult<()> {
        self.cancel.cancel();
        Ok(())
    }

    pub async fn download<'a>(
        &self,
        mut callback: Box<dyn FnMut(SegmentEvent) + Send + Sync + 'a>,
        runtime_cfg: RuntimeDownloadConfig,
    ) -> AppResult<DownloadStatus> {
        if self.cancel.is_cancelled() {
            return Ok(DownloadStatus::StreamEnded);
        }

        let target_url = self
            .cfg
            .download_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.cfg.webpage_url.trim())
            .to_string();
        if target_url.is_empty() {
            bail!(AppError::Custom("内置点播下载缺少有效的视频地址".into()));
        }

        let raw_proxy = self.cfg.proxy.clone().or_else(|| {
            runtime_cfg
                .mesio_media_proxy
                .as_ref()
                .map(|p| p.as_str().to_string())
        });
        let proxy = normalize_proxy(raw_proxy.as_deref())
            .map_err(|err| AppError::Custom(err.to_string()))?
            .map(ToOwned::to_owned);
        let enforce_public = self.should_enforce_public_urls(proxy.as_deref());

        if enforce_public {
            ensure_public_url(&target_url).await?;
        }
        let client = build_vod_client(proxy.as_deref(), enforce_public)?;
        let credentials = load_scoped_credentials(self.cfg.cookies_file.as_deref(), &target_url);

        let probed = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Ok(DownloadStatus::StreamEnded),
            res = probe_vod(VodRequest {
                client: client.clone(),
                url: target_url.clone(),
                page: None,
                credentials,
            }) => res,
        };
        let info = match probed {
            Ok(info) => info,
            Err(VodError::Cancelled) => return Ok(DownloadStatus::StreamEnded),
            Err(err) => {
                if self.cancel.is_cancelled() {
                    return Ok(DownloadStatus::StreamEnded);
                }
                return Err(AppError::Custom(format!("内置点播解析失败: {err}")).into());
            }
        };

        let archive_entry = canonical_archive_entry(&info, &target_url);
        if let Some(archive_path) = self.cfg.download_archive.as_deref()
            && archive_contains(archive_path, &archive_entry).await
        {
            info!(
                entry = %archive_entry,
                archive = %archive_path.display(),
                "内置点播命中 archive，跳过重复下载"
            );
            return Ok(DownloadStatus::StreamEnded);
        }

        let external_mux = resolve_ffmpeg_external_mux_hook(true).await;
        let selected = select_native_vod_format(&info.formats, &self.cfg, external_mux.is_some())
            .map_err(|err| AppError::Custom(format!("未找到匹配的点播格式: {err}")))?
            .clone();

        if enforce_public {
            ensure_public_format(&selected).await?;
        }

        fs::create_dir_all(&runtime_cfg.output_dir)
            .await
            .change_context(AppError::Unknown)?;

        let ext = sanitize_ext(&selected.ext);
        let stem = runtime_cfg.recorder.generate_filename_in(
            &runtime_cfg.output_dir,
            &["mp4", "flv", "ts", "mkv", "webm", "m4a"],
        );
        let final_path = runtime_cfg.output_dir.join(format!("{stem}.{ext}"));
        let staging_path = runtime_cfg
            .output_dir
            .join(format!(".{stem}.biliup-vod.part.{ext}"));
        let _ = fs::remove_file(&staging_path).await;

        callback(SegmentEvent::Start {
            next_file_path: final_path.clone(),
        });

        let byte_counter = runtime_cfg.bytes_written.clone();
        let reported_bytes = Arc::new(AtomicU64::new(0));
        let mut opts = VodDownloadOptions::new(staging_path.clone());
        opts.cancel = self.cancel.clone();
        opts.external_mux = external_mux;
        opts.on_progress = Some(Arc::new(move |progress| {
            let prev = reported_bytes.fetch_max(progress.downloaded_bytes, Ordering::Relaxed);
            if progress.downloaded_bytes > prev {
                byte_counter.add(progress.downloaded_bytes - prev);
            }
        }));

        let download_res = download_format(&client, &selected, opts).await;
        let res = match download_res {
            Ok(res) => res,
            Err(VodError::Cancelled) => {
                let _ = fs::remove_file(&staging_path).await;
                return Ok(DownloadStatus::StreamEnded);
            }
            Err(err) => {
                let _ = fs::remove_file(&staging_path).await;
                if self.cancel.is_cancelled() {
                    return Ok(DownloadStatus::StreamEnded);
                }
                return Err(AppError::Custom(format!("内置点播下载失败: {err}")).into());
            }
        };

        if self.cancel.is_cancelled() {
            let _ = fs::remove_file(&res.output_path).await;
            let _ = fs::remove_file(&staging_path).await;
            return Ok(DownloadStatus::StreamEnded);
        }

        // Preserve the actual extension produced by `download_format` (e.g. HLS TS stays `.ts`
        // when no external FFmpeg remux hook is active on mobile).
        let actual_ext = res
            .output_path
            .extension()
            .and_then(|e| e.to_str())
            .map(sanitize_ext)
            .unwrap_or_else(|| ext.clone());
        let final_path = runtime_cfg.output_dir.join(format!("{stem}.{actual_ext}"));
        if final_path.exists() {
            let _ = fs::remove_file(&res.output_path).await;
            bail!(AppError::Custom(format!(
                "输出文件已存在，取消覆盖: {}",
                final_path.display()
            )));
        }

        fs::rename(&res.output_path, &final_path)
            .await
            .change_context(AppError::Custom("重命名点播临时文件失败".into()))?;

        let size_bytes = fs::metadata(&final_path)
            .await
            .map(|m| m.len())
            .unwrap_or(res.bytes_written);
        let mut segment = SegmentInfo::new(final_path.clone(), None, None, 0);
        if let Some(duration) = info.duration_secs.filter(|d| d.is_finite() && *d > 0.0) {
            segment = segment.with_stats(duration, size_bytes);
        } else {
            segment.size_bytes = Some(size_bytes);
        }
        callback(SegmentEvent::Segment(segment));

        if let Some(archive_path) = self.cfg.download_archive.as_deref()
            && let Err(err) = commit_archive_entry(archive_path, &archive_entry).await
        {
            warn!(
                archive = %archive_path.display(),
                entry = %archive_entry,
                error = ?err,
                "写入点播归档记录失败（视频已交付上传流程）"
            );
        }

        info!(
            platform = %info.platform,
            entry = %archive_entry,
            output = %final_path.display(),
            bytes = size_bytes,
            muxed_in_process = res.muxed_in_process,
            "内置点播下载完成"
        );
        Ok(DownloadStatus::StreamEnded)
    }

    fn should_enforce_public_urls(&self, proxy: Option<&str>) -> bool {
        if proxy.is_some_and(|p| !p.trim().is_empty()) {
            return false;
        }
        #[cfg(test)]
        if self.allow_private_urls {
            return false;
        }
        true
    }
}

/// Computes the canonical `archive.txt` entry line matching `live/youtube.rs`, `live/twitch.rs`,
/// and `yt-dlp --download-archive` conventions:
/// - YouTube: `youtube <video_id>`
/// - Twitch VOD: `twitch v<video_id>`
/// - Twitch Clip: `twitch <slug>`
/// - Other: `vod <id_or_url>`
pub fn canonical_archive_entry(info: &VodInfo, fallback_url: &str) -> String {
    let platform = info.platform.trim().to_ascii_lowercase();
    let url = if info.webpage_url.trim().is_empty() {
        fallback_url.trim()
    } else {
        info.webpage_url.trim()
    };

    if platform == "youtube" || is_youtube_url(url) {
        if let Some(id) = extract_youtube_id(&info.id, url) {
            return format!("youtube {id}");
        }
    }

    if platform == "twitch" || is_twitch_url(url) {
        if let Some(entry) = extract_twitch_archive_entry(&info.id, url) {
            return entry;
        }
    }

    let id = info.id.trim();
    if !id.is_empty() && !id.chars().any(char::is_whitespace) {
        format!("vod {id}")
    } else {
        format!("vod {}", url.split_whitespace().next().unwrap_or(url))
    }
}

fn is_youtube_url(raw: &str) -> bool {
    Url::parse(raw).ok().and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase())).is_some_and(|h| {
        h == "youtube.com"
            || h.ends_with(".youtube.com")
            || h == "youtu.be"
            || h.ends_with(".youtu.be")
    })
}

fn is_twitch_url(raw: &str) -> bool {
    Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| h == "twitch.tv" || h.ends_with(".twitch.tv"))
}

fn extract_youtube_id(info_id: &str, raw_url: &str) -> Option<String> {
    let id = info_id.trim();
    if !id.is_empty() && !id.chars().any(char::is_whitespace) && !id.contains('/') {
        return Some(id.to_string());
    }
    let parsed = Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "youtu.be" || host.ends_with(".youtu.be") {
        return parsed
            .path_segments()?
            .find(|s| !s.is_empty())
            .map(str::to_string);
    }
    if let Some((_, v)) = parsed.query_pairs().find(|(k, _)| k == "v")
        && !v.trim().is_empty()
    {
        return Some(v.trim().to_string());
    }
    let segs: Vec<&str> = parsed
        .path_segments()?
        .filter(|s| !s.is_empty())
        .collect();
    if segs.len() >= 2 && matches!(segs[0], "shorts" | "live" | "embed") {
        return Some(segs[1].to_string());
    }
    None
}

fn extract_twitch_archive_entry(info_id: &str, raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok();
    let host = parsed
        .as_ref()
        .and_then(|u| u.host_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let segs: Vec<String> = parsed
        .as_ref()
        .and_then(|u| u.path_segments())
        .map(|iter| {
            iter.filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    // Clip URLs: clips.twitch.tv/<slug> or twitch.tv/<login>/clip/<slug>
    if host == "clips.twitch.tv" {
        let slug = segs
            .first()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let id = info_id.trim();
                (!id.is_empty()).then_some(id)
            })?;
        return Some(format!("twitch {slug}"));
    }
    if let Some(pos) = segs.iter().position(|s| s.eq_ignore_ascii_case("clip"))
        && let Some(slug) = segs.get(pos + 1).filter(|s| !s.is_empty())
    {
        return Some(format!("twitch {slug}"));
    }

    // VOD URLs: twitch.tv/videos/<digits>
    if let Some(pos) = segs.iter().position(|s| s.eq_ignore_ascii_case("videos"))
        && let Some(raw_vid) = segs.get(pos + 1).filter(|s| !s.is_empty())
    {
        let digits = raw_vid.trim_start_matches(['v', 'V']);
        if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
            return Some(format!("twitch v{digits}"));
        }
    }

    // Fallback to `info.id`: pure digits or `v<digits>` => VOD, otherwise Clip slug.
    let id = info_id.trim();
    if id.is_empty() || id.chars().any(char::is_whitespace) {
        return None;
    }
    let stripped = id.trim_start_matches(['v', 'V']);
    if !stripped.is_empty() && stripped.chars().all(|c| c.is_ascii_digit()) {
        Some(format!("twitch v{stripped}"))
    } else {
        Some(format!("twitch {id}"))
    }
}

async fn archive_contains(archive_path: &Path, entry: &str) -> bool {
    let Ok(content) = fs::read_to_string(archive_path).await else {
        return false;
    };
    let entry_id = entry.split_whitespace().last().unwrap_or(entry);
    content.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && (trimmed == entry || trimmed.split_whitespace().last() == Some(entry_id))
    })
}

async fn commit_archive_entry(archive_path: &Path, entry: &str) -> AppResult<()> {
    let entry = entry.trim();
    if entry.is_empty() {
        return Ok(());
    }
    let existing = match fs::read(archive_path).await {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).change_context(AppError::Unknown),
    };
    let existing_text = String::from_utf8_lossy(&existing);
    let entry_id = entry.split_whitespace().last().unwrap_or(entry);
    let already_present = existing_text.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && (trimmed == entry || trimmed.split_whitespace().last() == Some(entry_id))
    });
    if already_present {
        return Ok(());
    }
    if let Some(parent) = archive_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .await
            .change_context(AppError::Unknown)?;
    }
    let mut payload = String::new();
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        payload.push('\n');
    }
    payload.push_str(entry);
    payload.push('\n');

    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(archive_path)
        .await
        .change_context(AppError::Unknown)?;
    file.write_all(payload.as_bytes())
        .await
        .change_context(AppError::Unknown)?;
    file.flush().await.change_context(AppError::Unknown)?;
    Ok(())
}

fn load_scoped_credentials(cookies_file: Option<&Path>, target_url: &str) -> VodCredentials {
    let Some(loaded) = load_user_cookie(cookies_file, target_url) else {
        return VodCredentials::default();
    };
    let mut creds = VodCredentials::default();
    if is_youtube_url(target_url) {
        creds.youtube_cookie = Some(loaded.header_value);
    } else if is_twitch_url(target_url) {
        creds.twitch_cookie = Some(loaded.header_value);
    } else if loaded.is_bilibili_login_file {
        creds.bilibili_cookie = Some(loaded.header_value);
        creds.bilibili_cookie_file = cookies_file.map(Path::to_path_buf);
    } else {
        creds.raw_cookie = Some(loaded.header_value);
    }
    creds
}

fn build_vod_client(proxy: Option<&str>, enforce_public: bool) -> AppResult<reqwest::Client> {
    if !enforce_public {
        let client = build_stateless_client(HeaderMap::new(), proxy)
            .map(|c| c.client)
            .map_err(|err| AppError::Custom(err.to_string()))?;
        return Ok(client);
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
    biliup::http_client_builder()
        .no_proxy()
        .user_agent(VOD_CLIENT_UA)
        .connect_timeout(VOD_CONNECT_TIMEOUT)
        .read_timeout(VOD_READ_TIMEOUT)
        .redirect(redirect_policy)
        .dns_resolver(Arc::new(PublicDnsResolver::new(VOD_DNS_TIMEOUT)))
        .build()
        .map_err(|err| AppError::Custom(format!("初始化内置点播 HTTP 客户端失败: {err}")).into())
}

async fn ensure_public_url(raw: &str) -> AppResult<()> {
    let parsed = validate_public_http_url(raw).map_err(AppError::Custom)?;
    if let Some(url::Host::Domain(domain)) = parsed.host() {
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| AppError::Custom("请求地址端口无效".into()))?;
        resolve_public_addrs(domain, port, VOD_DNS_TIMEOUT)
            .await
            .map_err(AppError::Custom)?;
    }
    Ok(())
}

async fn ensure_public_format(fmt: &VodFormat) -> AppResult<()> {
    let mut urls: Vec<&str> = Vec::new();
    match &fmt.kind {
        VodStreamKind::Progressive { url, backup_urls } => {
            urls.push(url);
            urls.extend(backup_urls.iter().map(String::as_str));
        }
        VodStreamKind::Dash {
            video_url,
            video_backup_urls,
            audio_url,
            audio_backup_urls,
        } => {
            urls.push(video_url);
            urls.extend(video_backup_urls.iter().map(String::as_str));
            if let Some(a) = audio_url.as_deref() {
                urls.push(a);
            }
            urls.extend(audio_backup_urls.iter().map(String::as_str));
        }
        VodStreamKind::Hls {
            manifest_url,
            audio_manifest_url,
        } => {
            urls.push(manifest_url);
            if let Some(a) = audio_manifest_url.as_deref() {
                urls.push(a);
            }
        }
    }
    let mut domains = HashSet::new();
    for raw in urls {
        let parsed = validate_public_http_url(raw).map_err(AppError::Custom)?;
        if let Some(url::Host::Domain(domain)) = parsed.host() {
            let port = parsed
                .port_or_known_default()
                .ok_or_else(|| AppError::Custom("请求地址端口无效".into()))?;
            domains.insert((domain.to_ascii_lowercase(), port));
        }
    }
    for (domain, port) in domains {
        resolve_public_addrs(&domain, port, VOD_DNS_TIMEOUT)
            .await
            .map_err(AppError::Custom)?;
    }
    Ok(())
}

fn sanitize_ext(ext: &str) -> String {
    let clean: String = ext
        .trim()
        .trim_start_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    if clean.is_empty() {
        "mp4".into()
    } else {
        clean
    }
}

fn parse_max_filesize_bytes(raw: &str) -> Option<u64> {
    let s = raw.trim().to_ascii_uppercase();
    if s.is_empty() {
        return None;
    }
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let num: f64 = s[..split].parse().ok()?;
    if !num.is_finite() || num <= 0.0 {
        return None;
    }
    let unit = s[split..].trim();
    let mult: f64 = match unit {
        "" | "B" => 1.0,
        "K" | "KB" | "KIB" => 1024.0,
        "M" | "MB" | "MIB" => 1024.0 * 1024.0,
        "G" | "GB" | "GIB" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((num * mult).round() as u64)
}

fn codec_matches(actual: Option<&str>, preference: &str) -> bool {
    let Some(actual) = actual.map(|s| s.to_ascii_lowercase()) else {
        return false;
    };
    preference
        .split(['|', ','])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .any(|p| actual.contains(&p.to_ascii_lowercase()))
}

fn is_pure_rust_muxable(fmt: &VodFormat) -> bool {
    match &fmt.kind {
        VodStreamKind::Progressive { .. } | VodStreamKind::Hls { .. } => true,
        VodStreamKind::Dash { audio_url: None, .. } => true,
        VodStreamKind::Dash { audio_url: Some(_), .. } => {
            matches!(
                fmt.ext.trim().to_ascii_lowercase().as_str(),
                "mp4" | "m4v" | "m4a" | "mov"
            )
        }
    }
}

pub(crate) fn select_native_vod_format<'a>(
    formats: &'a [VodFormat],
    cfg: &NativeVodConfig,
    has_external_mux: bool,
) -> Result<&'a VodFormat, VodError> {
    if formats.is_empty() {
        return Err(VodError::FormatNotFound("未解析到任何可下载清晰度".into()));
    }
    let max_bytes = cfg
        .max_filesize
        .as_deref()
        .and_then(parse_max_filesize_bytes);

    let mut video_candidates: Vec<&VodFormat> = formats.iter().filter(|f| !f.audio_only).collect();
    if video_candidates.is_empty() {
        return select_format(formats, Some("best"));
    }

    if !has_external_mux {
        let muxable: Vec<&VodFormat> = video_candidates
            .iter()
            .copied()
            .filter(|f| is_pure_rust_muxable(f))
            .collect();
        if !muxable.is_empty() {
            video_candidates = muxable;
        }
    }

    if let Some(max_h) = cfg.max_height {
        let bounded: Vec<&VodFormat> = video_candidates
            .iter()
            .copied()
            .filter(|f| f.height.is_none_or(|h| h <= max_h))
            .collect();
        if !bounded.is_empty() {
            video_candidates = bounded;
        }
    }

    if let Some(limit) = max_bytes {
        let bounded: Vec<&VodFormat> = video_candidates
            .iter()
            .copied()
            .filter(|f| f.filesize.is_none_or(|sz| sz <= limit))
            .collect();
        if !bounded.is_empty() {
            video_candidates = bounded;
        }
    }

    if let Some(pref_v) = cfg
        .prefer_vcodec
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let matched: Vec<&VodFormat> = video_candidates
            .iter()
            .copied()
            .filter(|f| codec_matches(f.vcodec.as_deref(), pref_v))
            .collect();
        if !matched.is_empty() {
            video_candidates = matched;
        }
    }

    if let Some(pref_a) = cfg
        .prefer_acodec
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let matched: Vec<&VodFormat> = video_candidates
            .iter()
            .copied()
            .filter(|f| codec_matches(f.acodec.as_deref(), pref_a))
            .collect();
        if !matched.is_empty() {
            video_candidates = matched;
        }
    }

    video_candidates
        .into_iter()
        .max_by_key(|f| (f.quality_rank, f.height.unwrap_or(0), f.bitrate_kbps.unwrap_or(0)))
        .ok_or_else(|| VodError::FormatNotFound("best".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::common::util::Recorder;
    use crate::server::infrastructure::models::StreamerInfo;
    use axum::Router;
    use axum::http::header;
    use axum::routing::get;
    use biliup::downloader::util::ByteCounter;
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn sample_info(platform: &str, id: &str, url: &str) -> VodInfo {
        VodInfo {
            platform: platform.into(),
            id: id.into(),
            title: "sample".into(),
            uploader: None,
            duration_secs: Some(12.0),
            cover_url: None,
            webpage_url: url.into(),
            description: None,
            current_page: None,
            pages: Vec::new(),
            formats: Vec::new(),
        }
    }

    #[test]
    fn canonical_archive_entries_match_youtube_twitch_and_fallback_conventions() {
        assert_eq!(
            canonical_archive_entry(
                &sample_info("youtube", "dQw4w9WgXcQ", "https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
            ),
            "youtube dQw4w9WgXcQ"
        );
        assert_eq!(
            canonical_archive_entry(
                &sample_info("youtube", "", "https://youtu.be/abc12345678"),
                "https://youtu.be/abc12345678"
            ),
            "youtube abc12345678"
        );
        assert_eq!(
            canonical_archive_entry(
                &sample_info("twitch", "2183948123", "https://www.twitch.tv/videos/2183948123"),
                "https://www.twitch.tv/videos/2183948123"
            ),
            "twitch v2183948123"
        );
        assert_eq!(
            canonical_archive_entry(
                &sample_info("twitch", "v99887766", "https://www.twitch.tv/videos/99887766"),
                "https://www.twitch.tv/videos/99887766"
            ),
            "twitch v99887766"
        );
        assert_eq!(
            canonical_archive_entry(
                &sample_info(
                    "twitch",
                    "AwesomeClipSlug",
                    "https://www.twitch.tv/streamer/clip/AwesomeClipSlug"
                ),
                "https://www.twitch.tv/streamer/clip/AwesomeClipSlug"
            ),
            "twitch AwesomeClipSlug"
        );
        assert_eq!(
            canonical_archive_entry(
                &sample_info("twitch", "", "https://clips.twitch.tv/AnotherSlug"),
                "https://clips.twitch.tv/AnotherSlug"
            ),
            "twitch AnotherSlug"
        );
        assert_eq!(
            canonical_archive_entry(
                &sample_info("direct", "vid-42", "https://example.com/v/42.mp4"),
                "https://example.com/v/42.mp4"
            ),
            "vod vid-42"
        );
        assert_eq!(
            canonical_archive_entry(
                &sample_info("direct", "", "https://example.com/v/42.mp4"),
                "https://example.com/v/42.mp4"
            ),
            "vod https://example.com/v/42.mp4"
        );
    }

    #[test]
    fn format_selection_respects_max_height_codec_and_pure_rust_muxability() {
        let mk = |id: &str, rank: u32, h: u32, vcodec: &str, ext: &str, dash: bool| VodFormat {
            format_id: id.into(),
            label: id.into(),
            quality_rank: rank,
            width: Some(h * 16 / 9),
            height: Some(h),
            fps: Some(30.0),
            vcodec: Some(vcodec.into()),
            acodec: Some("mp4a".into()),
            bitrate_kbps: Some(2000),
            filesize: Some(50 * 1024 * 1024),
            ext: ext.into(),
            kind: if dash {
                VodStreamKind::Dash {
                    video_url: "https://cdn.example/v".into(),
                    video_backup_urls: vec![],
                    audio_url: Some("https://cdn.example/a".into()),
                    audio_backup_urls: vec![],
                }
            } else {
                VodStreamKind::Progressive {
                    url: "https://cdn.example/p.mp4".into(),
                    backup_urls: vec![],
                }
            },
            headers: HashMap::new(),
            requires_login: false,
            audio_only: false,
        };
        let formats = vec![
            mk("vp9-2160-webm", 900, 2160, "vp9", "webm", true),
            mk("avc-1080-mp4", 800, 1080, "avc1", "mp4", true),
            mk("avc-720-mp4", 700, 720, "avc1", "mp4", false),
        ];

        // Without external FFmpeg muxer, skip WebM DASH and pick ISO-BMFF MP4.
        let picked = select_native_vod_format(&formats, &NativeVodConfig::default(), false).unwrap();
        assert_eq!(picked.format_id, "avc-1080-mp4");

        // Respect max_height = 720.
        let cfg = NativeVodConfig {
            max_height: Some(720),
            ..Default::default()
        };
        let picked = select_native_vod_format(&formats, &cfg, true).unwrap();
        assert_eq!(picked.format_id, "avc-720-mp4");
    }

    #[tokio::test]
    async fn downloads_direct_vod_updates_byte_counter_and_commits_archive_once() {
        let payload = vec![0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm', 0, 0, 0, 0, b'i', b's', b'o', b'm', b'm', b'p', b'4', b'1'];
        let body = payload.clone();
        let app = Router::new().route(
            "/clip.mp4",
            get(move || {
                let body = body.clone();
                async move { ([(header::CONTENT_TYPE, "video/mp4")], body) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("archives").join("vod.txt");
        let url = format!("http://{addr}/clip.mp4");

        let downloader = NativeVodDownloader::new(NativeVodConfig {
            webpage_url: url.clone(),
            download_archive: Some(archive.clone()),
            ..Default::default()
        })
        .with_allow_private_urls_for_test(true);

        let counter = ByteCounter::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let runtime_cfg = RuntimeDownloadConfig {
            url: url.clone(),
            recorder: Recorder::new(
                Some("vod_test".into()),
                StreamerInfo::new("room", &url, "title", chrono::Utc::now(), ""),
            ),
            output_dir: dir.path().to_path_buf(),
            suffix: "mp4".into(),
            bytes_written: counter.clone(),
            ..Default::default()
        };

        let status = downloader
            .download(
                Box::new(move |ev| events_cb.lock().unwrap().push(ev)),
                runtime_cfg.clone(),
            )
            .await
            .unwrap();
        assert_eq!(status, DownloadStatus::StreamEnded);
        assert!(counter.total() >= payload.len() as u64);

        let recorded_segments: Vec<PathBuf> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|ev| match ev {
                SegmentEvent::Segment(seg) => Some(seg.prev_file_path.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(recorded_segments.len(), 1);
        assert_eq!(std::fs::read(&recorded_segments[0]).unwrap(), payload);

        let archive_text = std::fs::read_to_string(&archive).unwrap();
        assert_eq!(archive_text.lines().count(), 1);

        // Second run hits archive and produces 0 segments without overwriting.
        let second_events = Arc::new(Mutex::new(Vec::new()));
        let second_cb = Arc::clone(&second_events);
        let status2 = downloader
            .download(
                Box::new(move |ev| second_cb.lock().unwrap().push(ev)),
                runtime_cfg,
            )
            .await
            .unwrap();
        assert_eq!(status2, DownloadStatus::StreamEnded);
        assert!(second_events.lock().unwrap().is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn cancelled_download_does_not_commit_archive() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("archive.txt");
        let downloader = NativeVodDownloader::new(NativeVodConfig {
            webpage_url: "https://example.com/v.mp4".into(),
            download_archive: Some(archive.clone()),
            ..Default::default()
        });
        downloader.stop().await.unwrap();
        let status = downloader
            .download(
                Box::new(|_| {}),
                RuntimeDownloadConfig {
                    output_dir: dir.path().to_path_buf(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(status, DownloadStatus::StreamEnded);
        assert!(!archive.exists());
    }
}
