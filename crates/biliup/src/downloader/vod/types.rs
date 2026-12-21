use async_trait::async_trait;
use reqwest::Client;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, COOKIE, LOCATION, REFERER, USER_AGENT};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;

/// Maximum buffered HTML / JSON response size (16 MiB) to prevent OOM DoS on mobile.
pub(crate) const MAX_VOD_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum buffered HLS M3U8 playlist size (4 MiB).
pub(crate) const MAX_VOD_M3U8_BYTES: usize = 4 * 1024 * 1024;
/// Maximum redirect hops when resolving platform short links.
pub(crate) const MAX_SHORT_LINK_HOPS: usize = 8;

pub type VodResult<T> = Result<T, VodError>;

#[derive(Debug, thiserror::Error)]
pub enum VodError {
    #[error("{0}")]
    Custom(String),
    #[error("不支持的视频链接: {0}")]
    UnsupportedUrl(String),
    #[error("视频需要登录或 Cookie 才能解析/下载: {0}")]
    LoginRequired(String),
    #[error("未找到匹配的清晰度: {0}")]
    FormatNotFound(String),
    #[error("下载已取消")]
    Cancelled,
    #[error("封装失败: {0}")]
    Mux(String),
    #[error(transparent)]
    Reqwest(#[from] reqwest::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Url(#[from] url::ParseError),
}

impl VodError {
    pub fn custom(message: impl Into<String>) -> Self {
        Self::Custom(message.into())
    }
}

/// Cooperative cancellation token backed by `tokio::sync::watch` (no extra deps).
#[derive(Clone, Debug)]
pub struct CancelToken {
    tx: Arc<watch::Sender<bool>>,
    rx: watch::Receiver<bool>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            tx: Arc::new(tx),
            rx,
        }
    }

    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.rx.clone();
        if *rx.borrow() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
    }
}

/// Platform credentials for VOD extraction. `Debug` never prints secret values or paths.
#[derive(Clone, Default)]
pub struct VodCredentials {
    pub bilibili_cookie: Option<String>,
    pub bilibili_cookie_file: Option<PathBuf>,
    pub youtube_cookie: Option<String>,
    pub douyin_cookie: Option<String>,
    pub tiktok_cookie: Option<String>,
    pub kuaishou_cookie: Option<String>,
    pub xiaohongshu_cookie: Option<String>,
    pub weibo_cookie: Option<String>,
    pub twitter_cookie: Option<String>,
    pub twitch_cookie: Option<String>,
    pub acfun_cookie: Option<String>,
    /// Generic fallback cookie header supplied explicitly by the user for the current request.
    pub raw_cookie: Option<String>,
}

impl VodCredentials {
    /// Returns the best matching Cookie header for a platform name (explicit `raw_cookie` wins).
    pub fn cookie_for(&self, platform: &str) -> Option<&str> {
        if let Some(raw) = self
            .raw_cookie
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(raw);
        }
        let candidate = match platform.to_ascii_lowercase().as_str() {
            "bilibili" => self.bilibili_cookie.as_deref(),
            "youtube" => self.youtube_cookie.as_deref(),
            "douyin" => self.douyin_cookie.as_deref(),
            "tiktok" => self.tiktok_cookie.as_deref(),
            "kuaishou" => self.kuaishou_cookie.as_deref(),
            "xiaohongshu" => self.xiaohongshu_cookie.as_deref(),
            "weibo" => self.weibo_cookie.as_deref(),
            "twitter" | "twitter/x" | "x" => self.twitter_cookie.as_deref(),
            "twitch" => self.twitch_cookie.as_deref(),
            "acfun" => self.acfun_cookie.as_deref(),
            _ => None,
        };
        candidate.map(str::trim).filter(|s| !s.is_empty())
    }
}

impl std::fmt::Debug for VodCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VodCredentials")
            .field("has_bilibili_cookie", &self.bilibili_cookie.is_some())
            .field(
                "has_bilibili_cookie_file",
                &self.bilibili_cookie_file.is_some(),
            )
            .field("has_youtube_cookie", &self.youtube_cookie.is_some())
            .field("has_douyin_cookie", &self.douyin_cookie.is_some())
            .field("has_tiktok_cookie", &self.tiktok_cookie.is_some())
            .field("has_kuaishou_cookie", &self.kuaishou_cookie.is_some())
            .field("has_xiaohongshu_cookie", &self.xiaohongshu_cookie.is_some())
            .field("has_weibo_cookie", &self.weibo_cookie.is_some())
            .field("has_twitter_cookie", &self.twitter_cookie.is_some())
            .field("has_twitch_cookie", &self.twitch_cookie.is_some())
            .field("has_acfun_cookie", &self.acfun_cookie.is_some())
            .field("has_raw_cookie", &self.raw_cookie.is_some())
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct VodRequest {
    pub client: Client,
    pub url: String,
    /// Optional 1-based page/part index for multi-P videos (e.g. Bilibili `?p=2`).
    pub page: Option<usize>,
    pub credentials: VodCredentials,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VodPage {
    /// 1-based page index.
    pub index: usize,
    pub title: String,
    pub duration_secs: Option<f64>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VodStreamKind {
    /// Single combined stream (e.g. progressive MP4 / WebM / FLV).
    Progressive {
        url: String,
        #[serde(default)]
        backup_urls: Vec<String>,
    },
    /// Separate video + audio streams (e.g. Bilibili DASH / YouTube adaptive).
    /// When `audio_url` is `None`, the format is audio-only or video-only as indicated by `vcodec`/`acodec`.
    Dash {
        video_url: String,
        #[serde(default)]
        video_backup_urls: Vec<String>,
        audio_url: Option<String>,
        #[serde(default)]
        audio_backup_urls: Vec<String>,
    },
    /// HLS media or variant playlist (`.m3u8`).
    Hls {
        manifest_url: String,
        audio_manifest_url: Option<String>,
    },
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct VodFormat {
    pub format_id: String,
    pub label: String,
    /// Higher means better quality; audio-only tracks should use low rank (e.g. 1..=99).
    pub quality_rank: u32,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f32>,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub bitrate_kbps: Option<u32>,
    pub filesize: Option<u64>,
    pub ext: String,
    pub kind: VodStreamKind,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub requires_login: bool,
    #[serde(default)]
    pub audio_only: bool,
}

struct RedactedHeaderMap<'a>(&'a HashMap<String, String>);

impl std::fmt::Debug for RedactedHeaderMap<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut map = f.debug_map();
        for (k, v) in self.0 {
            if k.eq_ignore_ascii_case("cookie")
                || k.eq_ignore_ascii_case("authorization")
                || k.eq_ignore_ascii_case("set-cookie")
                || k.eq_ignore_ascii_case("proxy-authorization")
            {
                map.entry(k, &"[REDACTED]");
            } else {
                map.entry(k, v);
            }
        }
        map.finish()
    }
}

impl std::fmt::Debug for VodFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VodFormat")
            .field("format_id", &self.format_id)
            .field("label", &self.label)
            .field("quality_rank", &self.quality_rank)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("fps", &self.fps)
            .field("vcodec", &self.vcodec)
            .field("acodec", &self.acodec)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("filesize", &self.filesize)
            .field("ext", &self.ext)
            .field("kind", &self.kind)
            .field("headers", &RedactedHeaderMap(&self.headers))
            .field("requires_login", &self.requires_login)
            .field("audio_only", &self.audio_only)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VodInfo {
    pub platform: String,
    pub id: String,
    pub title: String,
    pub uploader: Option<String>,
    pub duration_secs: Option<f64>,
    pub cover_url: Option<String>,
    pub webpage_url: String,
    pub description: Option<String>,
    /// Current 1-based page index when multi-P.
    pub current_page: Option<usize>,
    #[serde(default)]
    pub pages: Vec<VodPage>,
    /// Selectable qualities sorted best-to-worst (video formats first, audio-only last).
    pub formats: Vec<VodFormat>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct VodPlatformMeta {
    pub id: &'static str,
    pub name: &'static str,
    pub display_name: &'static str,
    pub example_urls: &'static [&'static str],
    pub supports_quality_selection: bool,
    pub supports_multi_page: bool,
}

#[async_trait]
pub trait VodPlugin: Send + Sync {
    fn meta(&self) -> VodPlatformMeta;
    fn name(&self) -> &'static str {
        self.meta().name
    }
    fn matches(&self, url: &str) -> bool;
    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo>;
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VodStage {
    Probing,
    DownloadingVideo,
    DownloadingAudio,
    DownloadingSegments,
    Muxing,
    Completed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VodProgress {
    pub stage: VodStage,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bytes_per_sec: u64,
    pub segments_done: Option<usize>,
    pub segments_total: Option<usize>,
}

pub type ProgressCallback = Arc<dyn Fn(VodProgress) + Send + Sync>;

/// Optional external FFmpeg fallback hook for containers not handled by the pure-Rust ISO-BMFF muxer
/// (e.g. WebM VP9+Opus or MPEG-TS -> MP4 remux). On mobile without FFmpeg this stays `None` and the
/// pure-Rust muxer / container assembler handles MP4/fMP4/TS directly in-process.
pub type ExternalMuxHook = Arc<
    dyn Fn(
            PathBuf,
            Option<PathBuf>,
            PathBuf,
        ) -> futures::future::BoxFuture<'static, VodResult<()>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct VodDownloadOptions {
    pub output_path: PathBuf,
    pub cancel: CancelToken,
    pub on_progress: Option<ProgressCallback>,
    pub external_mux: Option<ExternalMuxHook>,
    pub hls_concurrency: usize,
    pub max_retries: usize,
}

impl VodDownloadOptions {
    pub fn new(output_path: PathBuf) -> Self {
        Self {
            output_path,
            cancel: CancelToken::new(),
            on_progress: None,
            external_mux: None,
            hls_concurrency: 4,
            max_retries: 4,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VodDownloadResult {
    /// Actual output file path written on disk. May differ in extension from
    /// `VodDownloadOptions::output_path` when single-stream MPEG-TS HLS is saved
    /// without an external remuxer (rewritten from `.mp4` to `.ts`).
    pub output_path: PathBuf,
    pub bytes_written: u64,
    pub muxed_in_process: bool,
}

/// Validates an external HTTP/HTTPS URL before passing it to any VOD extractor or downloader.
pub fn validate_vod_url(raw: &str) -> VodResult<&str> {
    crate::downloader::live::validate_external_http_url(raw)
        .map_err(|err| VodError::UnsupportedUrl(err.to_string()))
}

/// Reads an HTTP response body into memory up to `max_bytes`, failing immediately if the body
/// exceeds the cap so untrusted servers cannot trigger mobile OOM crashes.
pub(crate) async fn read_bytes_bounded(
    resp: reqwest::Response,
    max_bytes: usize,
) -> VodResult<Vec<u8>> {
    crate::read_response_bytes_bounded(resp, max_bytes)
        .await
        .map_err(|err| match err {
            crate::BoundedReadError::Reqwest(e) => VodError::Reqwest(e),
            crate::BoundedReadError::ContentLengthTooLarge {
                content_length,
                max_bytes,
            } => VodError::custom(format!(
                "响应体过大 ({content_length} bytes > {max_bytes} bytes 上限)"
            )),
            crate::BoundedReadError::ExceededLimit { max_bytes } => {
                VodError::custom(format!("响应体超过最大允许大小 ({max_bytes} bytes)"))
            }
        })
}

/// Fetches a platform HTML page with cookie-scoping validation across manual and automatic
/// cross-domain redirects, returning `(final_url, html)`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_vod_page_with_cookie(
    client: &reqwest::Client,
    url: &str,
    cookie: Option<&str>,
    user_agent: &str,
    referer: &str,
    accept_language: &str,
    http_err_prefix: &str,
    redirect_err: &str,
    can_send_cookie: impl Fn(&url::Url) -> bool,
) -> VodResult<(String, String)> {
    validate_vod_url(url)?;
    let mut current = url.to_string();
    for _ in 0..MAX_SHORT_LINK_HOPS {
        let parsed = url::Url::parse(&current)?;
        if !can_send_cookie(&parsed) {
            return Err(VodError::UnsupportedUrl(current));
        }
        let initial_host = parsed
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase());
        let mut req = client
            .get(&current)
            .header(USER_AGENT, user_agent)
            .header(REFERER, referer)
            .header(
                ACCEPT,
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header(ACCEPT_LANGUAGE, accept_language);
        if let Some(c) = cookie {
            req = req.header(COOKIE, c);
        }
        let resp = req.send().await?;
        if resp.status().is_redirection()
            && let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
        {
            let loc = loc.trim();
            if loc.is_empty() || loc.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(VodError::UnsupportedUrl(loc.to_string()));
            }
            let next = parsed.join(loc)?;
            let next_str = next.to_string();
            validate_vod_url(&next_str)?;
            if !can_send_cookie(&next) {
                return Err(VodError::UnsupportedUrl(next_str));
            }
            current = next_str;
            continue;
        }
        let final_parsed = resp.url().clone();
        let final_url = final_parsed.to_string();
        validate_vod_url(&final_url)?;
        if !can_send_cookie(&final_parsed) {
            return Err(VodError::UnsupportedUrl(final_url));
        }
        let final_host = final_parsed
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase());
        if cookie.is_some() && initial_host != final_host && current != final_url {
            current = final_url;
            continue;
        }
        let status = resp.status();
        if !status.is_success() {
            return Err(VodError::custom(format!("{http_err_prefix}: HTTP {status}")));
        }
        let html = read_text_bounded(resp, MAX_VOD_RESPONSE_BYTES).await?;
        return Ok((final_url, html));
    }
    Err(VodError::custom(redirect_err))
}

pub(crate) fn sibling_path(output_path: &std::path::Path, name: String) -> PathBuf {
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

pub(crate) fn extract_segment_after<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(prefix)?;
    let seg = rest.split('/').next()?.trim();
    (!seg.is_empty()).then_some(seg)
}

/// Finds `var_name` followed by `=` and extracts the balanced JSON object `{...}`,
/// respecting string literals and backslash escapes.
pub(crate) fn extract_js_assigned_json<'a>(html: &'a str, var_name: &str) -> Option<&'a str> {
    let mut from = 0usize;
    while let Some(rel) = html[from..].find(var_name) {
        let after_var = from + rel + var_name.len();
        let rest = html[after_var..].trim_start();
        if let Some(after_eq) = rest.strip_prefix('=') {
            let trimmed = after_eq.trim_start();
            if trimmed.starts_with('{')
                && let Some(json) = extract_balanced_json(trimmed, '{', '}')
            {
                return Some(json);
            }
        }
        from = after_var;
    }
    None
}

pub(crate) fn extract_balanced_json(input: &str, open: char, close: char) -> Option<&str> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut started = false;

    for (idx, ch) in input.char_indices() {
        if !started {
            if ch == open {
                started = true;
                depth = 1;
            } else {
                return None;
            }
            continue;
        }
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
        } else if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                return Some(&input[..idx + ch.len_utf8()]);
            }
        }
    }
    None
}

/// Reads an HTTP text response up to `max_bytes`, returning an error if the body exceeds `max_bytes`.
pub(crate) async fn read_text_bounded(
    resp: reqwest::Response,
    max_bytes: usize,
) -> VodResult<String> {
    let bytes = read_bytes_bounded(resp, max_bytes).await?;
    Ok(match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(err) => String::from_utf8_lossy(&err.into_bytes()).into_owned(),
    })
}

/// Reads and deserializes an HTTP JSON response up to `max_bytes`.
pub(crate) async fn read_json_bounded<T: DeserializeOwned>(
    resp: reqwest::Response,
    max_bytes: usize,
) -> VodResult<T> {
    let bytes = read_bytes_bounded(resp, max_bytes).await?;
    serde_json::from_slice(&bytes)
        .map_err(|err| VodError::custom(format!("解析 JSON 响应失败: {err}")))
}

/// Replaces bare JS `undefined` identifier tokens outside JSON string literals with `null`,
/// scanning UTF-8 bytes directly without `Vec<char>` allocation.
pub(crate) fn sanitize_js_undefined(raw: &str) -> String {
    fn is_js_ident_char(ch: char) -> bool {
        ch.is_alphanumeric() || ch == '_' || ch == '$'
    }

    let bytes = raw.as_bytes();
    let mut out = String::new();
    let mut last_copy = 0usize;
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'u' && bytes.get(i..i + 9) == Some(b"undefined") {
            let prev_ok = raw[..i].chars().next_back().is_none_or(|c| !is_js_ident_char(c));
            let next_ok = raw[i + 9..].chars().next().is_none_or(|c| !is_js_ident_char(c));
            if prev_ok && next_ok {
                if out.is_empty() && last_copy == 0 {
                    out.reserve(raw.len());
                }
                out.push_str(&raw[last_copy..i]);
                out.push_str("null");
                i += 9;
                last_copy = i;
                continue;
            }
        }
        i += 1;
    }

    if last_copy == 0 {
        return raw.to_string();
    }
    out.push_str(&raw[last_copy..]);
    out
}

/// Returns `true` when the URL path (excluding query/fragment) ends with `.m3u8` (case-insensitive).
pub(crate) fn is_hls_m3u8_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if let Ok(parsed) = url::Url::parse(trimmed) {
        return parsed.path().to_ascii_lowercase().ends_with(".m3u8");
    }
    let before_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    before_query.to_ascii_lowercase().ends_with(".m3u8")
}

/// Resolves a platform short-link URL without ever sending user `Cookie` headers.
///
/// Works seamlessly with both `reqwest::redirect::Policy::none()` (manual hop-by-hop) and default
/// auto-redirecting `reqwest::Client` instances, validating every hop and final destination via
/// `validate_vod_url` and `is_allowed_target`.
pub(crate) async fn resolve_short_link(
    client: &Client,
    start_url: &str,
    user_agent: &str,
    accept_language: Option<&str>,
    is_short_url: fn(&url::Url) -> bool,
    is_allowed_target: fn(&url::Url) -> bool,
    capture_unauth_body: bool,
) -> VodResult<(String, Option<String>)> {
    validate_vod_url(start_url)?;
    let mut current = start_url.to_string();

    for _ in 0..MAX_SHORT_LINK_HOPS {
        let mut req = client.get(&current).header(USER_AGENT, user_agent);
        if let Some(lang) = accept_language {
            req = req.header(ACCEPT_LANGUAGE, lang);
        }
        let resp = req.send().await?;
        if resp.status().is_redirection() {
            let loc = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| VodError::custom("短链接重定向响应缺少 Location 头"))?;
            if loc.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(VodError::UnsupportedUrl(loc.to_string()));
            }
            let next = url::Url::parse(&current)?.join(loc)?;
            let next_str = next.to_string();
            validate_vod_url(&next_str)?;
            if is_short_url(&next) {
                current = next_str;
                continue;
            }
            if !is_allowed_target(&next) {
                return Err(VodError::UnsupportedUrl(next_str));
            }
            return Ok((next_str, None));
        }

        let final_parsed = resp.url().clone();
        let final_url = final_parsed.to_string();
        validate_vod_url(&final_url)?;
        if !is_allowed_target(&final_parsed) {
            return Err(VodError::UnsupportedUrl(final_url));
        }
        let body = if capture_unauth_body && resp.status().is_success() {
            Some(read_text_bounded(resp, MAX_VOD_RESPONSE_BYTES).await?)
        } else {
            None
        };
        return Ok((final_url, body));
    }

    Err(VodError::custom("短链接重定向次数过多"))
}

/// Returns the short-edge resolution height for quality tier labeling and resolution matching so
/// portrait 9:16 videos (e.g. `1080x1920` -> `1080`, `720x1280` -> `720`) are never misclassified
/// as `2K` or `1080P`.
pub(crate) fn effective_height(width: Option<u32>, height: Option<u32>) -> Option<u32> {
    match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 && w < h => Some(w.min(h)),
        (_, Some(h)) if h > 0 => Some(h),
        _ => None,
    }
}

/// Filters non-finite or non-positive frame rates (`NaN`, `inf`, `<= 0.0`).
pub(crate) fn sanitize_fps(fps: Option<f32>) -> Option<f32> {
    fps.filter(|f| f.is_finite() && *f > 0.0)
}

/// Clamps finite positive frame rate into a safe integer rank bonus `0..=max_bonus`.
pub(crate) fn fps_rank_u32(fps: Option<f32>, max_bonus: u32) -> u32 {
    sanitize_fps(fps)
        .map(|f| f.round().clamp(0.0, max_bonus as f32) as u32)
        .unwrap_or(0)
}

/// Compatibility tie-breaker bonus for video codecs (`AVC > HEVC > AV1`).
pub(crate) fn video_codec_rank_bonus(vcodec: Option<&str>) -> u32 {
    match vcodec.map(normalize_codec).as_deref() {
        Some("AVC") => 3,
        Some("HEVC") => 2,
        Some("AV1") => 1,
        _ => 0,
    }
}

/// Normalizes codec strings into concise Apple/media-friendly tokens (`AVC`, `HEVC`, `AV1`, `VP9`, `AAC`, `Opus`, `FLAC`).
pub fn normalize_codec(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.starts_with("avc") || lower.contains("h264") || lower.contains("h.264") {
        "AVC".to_string()
    } else if lower.starts_with("hev")
        || lower.starts_with("hvc")
        || lower.contains("h265")
        || lower.contains("hevc")
        || lower.contains("265")
    {
        "HEVC".to_string()
    } else if lower.starts_with("av01") || lower == "av1" {
        "AV1".to_string()
    } else if lower.starts_with("vp09") || lower.starts_with("vp9") {
        "VP9".to_string()
    } else if lower.starts_with("vp8") {
        "VP8".to_string()
    } else if lower.starts_with("mp4a") || lower.contains("aac") {
        "AAC".to_string()
    } else if lower.contains("opus") {
        "Opus".to_string()
    } else if lower.contains("flac") {
        "FLAC".to_string()
    } else if lower.contains("ec-3") || lower.contains("eac3") || lower.contains("ac-3") {
        "Dolby".to_string()
    } else {
        raw.trim().to_string()
    }
}

/// Builds a concise, consistent quality label such as `"4K (2160p · 60fps · HEVC)"`.
pub fn format_quality_label(
    height: Option<u32>,
    fps: Option<f32>,
    vcodec: Option<&str>,
    audio_only: bool,
    bitrate_kbps: Option<u32>,
) -> String {
    if audio_only {
        return match bitrate_kbps {
            Some(kb) if kb > 0 => format!("仅音频 ({kb} kbps)"),
            _ => "仅音频".to_string(),
        };
    }
    let tier = match height {
        Some(h) if h >= 4320 => "8K 超清 (4320p)".to_string(),
        Some(h) if h >= 2160 => "4K 超清 (2160p)".to_string(),
        Some(h) if h >= 1440 => "2K 超清 (1440p)".to_string(),
        Some(h) if h >= 1080 => "1080P 高清".to_string(),
        Some(h) if h >= 720 => "720P 清晰".to_string(),
        Some(h) if h >= 480 => "480P 标清".to_string(),
        Some(h) if h >= 360 => "360P 流畅".to_string(),
        Some(h) if h > 0 => format!("{h}P"),
        _ => "默认画质".to_string(),
    };
    let mut extras = Vec::new();
    if let Some(f) = sanitize_fps(fps)
        && f >= 50.0
    {
        extras.push(format!("{}fps", f.round().min(9999.0) as u32));
    }
    if let Some(vc) = vcodec.filter(|s| !s.trim().is_empty()) {
        extras.push(normalize_codec(vc));
    }
    if extras.is_empty() {
        tier
    } else {
        format!("{tier} · {}", extras.join(" · "))
    }
}

/// Sorts VOD formats deterministically: video formats highest quality first, then audio-only highest bitrate first.
pub fn sort_formats(formats: &mut [VodFormat]) {
    formats.sort_by(|a, b| {
        let a_eff_h = effective_height(a.width, a.height).unwrap_or(0);
        let b_eff_h = effective_height(b.width, b.height).unwrap_or(0);
        let a_fps = sanitize_fps(a.fps).unwrap_or(0.0);
        let b_fps = sanitize_fps(b.fps).unwrap_or(0.0);
        a.audio_only
            .cmp(&b.audio_only)
            .then_with(|| b.quality_rank.cmp(&a.quality_rank))
            .then_with(|| b_eff_h.cmp(&a_eff_h))
            .then_with(|| {
                b_fps
                    .partial_cmp(&a_fps)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.bitrate_kbps.unwrap_or(0).cmp(&a.bitrate_kbps.unwrap_or(0)))
            .then_with(|| a.format_id.cmp(&b.format_id))
    });
}

/// Selects a format from `formats` given a user quality string.
///
/// Supported selectors:
/// - `None` / `""` / `"best"` / `"highest"` -> best video format (falls back to first format)
/// - `"worst"` / `"lowest"` -> lowest video format
/// - `"audio"` / `"audio_only"` / `"audio-only"` / `"m4a"` -> best audio-only format (`"m4a"` prefers AAC)
/// - Exact `format_id` (case-insensitive)
/// - Resolution keywords: `"8k"`, `"8k60"`, `"4k"`, `"4k60"`, `"2k"`, `"2k60"`, `"4320p60"`, `"2160p"`, `"1440p"`, `"1080p60"`, `"1080p"`, `"720p"`, `"480p"`, `"360p"`
/// - Upper-bound height: `"<=1080"`, `"<=720p"`, `"max:1080"` -> highest video format with effective height <= N
pub fn select_format<'a>(
    formats: &'a [VodFormat],
    selector: Option<&str>,
) -> VodResult<&'a VodFormat> {
    if formats.is_empty() {
        return Err(VodError::FormatNotFound("未解析到任何可下载清晰度".into()));
    }
    let raw = selector.map(str::trim).unwrap_or("");
    let lower = raw.to_ascii_lowercase();

    if lower.is_empty() || matches!(lower.as_str(), "best" | "highest" | "auto") {
        return formats
            .iter()
            .filter(|f| !f.audio_only)
            .max_by_key(|f| f.quality_rank)
            .or_else(|| formats.first())
            .ok_or_else(|| VodError::FormatNotFound("无可用清晰度".into()));
    }

    if matches!(lower.as_str(), "worst" | "lowest") {
        return formats
            .iter()
            .filter(|f| !f.audio_only)
            .min_by_key(|f| f.quality_rank)
            .or_else(|| formats.last())
            .ok_or_else(|| VodError::FormatNotFound("无可用清晰度".into()));
    }

    if matches!(
        lower.as_str(),
        "audio" | "audio_only" | "audio-only" | "audioonly" | "m4a" | "mp3"
    ) {
        let want_aac_m4a = lower == "m4a";
        return formats
            .iter()
            .filter(|f| f.audio_only)
            .max_by_key(|f| {
                let aac_pref = if want_aac_m4a {
                    let is_aac = f
                        .acodec
                        .as_deref()
                        .is_some_and(|c| normalize_codec(c) == "AAC");
                    let is_m4a_ext = f.ext.eq_ignore_ascii_case("m4a");
                    (is_aac, is_m4a_ext)
                } else {
                    (false, false)
                };
                (aac_pref, f.quality_rank, f.bitrate_kbps.unwrap_or(0))
            })
            .ok_or_else(|| VodError::FormatNotFound("该视频没有独立音频流".into()));
    }

    // 1. Exact format_id match
    if let Some(found) = formats
        .iter()
        .find(|f| f.format_id.eq_ignore_ascii_case(raw))
    {
        return Ok(found);
    }

    let eff_h = |f: &VodFormat| effective_height(f.width, f.height);

    // 2. Upper bound syntax: `<=1080`, `<=720p`, `max:1080`
    if let Some(bound_str) = lower
        .strip_prefix("<=")
        .or_else(|| lower.strip_prefix("max:"))
        .map(|s| s.trim_end_matches('p').trim())
        && let Ok(max_h) = bound_str.parse::<u32>()
    {
        if let Some(best_under) = formats
            .iter()
            .filter(|f| !f.audio_only && eff_h(f).is_some_and(|h| h <= max_h))
            .max_by_key(|f| (eff_h(f).unwrap_or(0), f.quality_rank, f.bitrate_kbps.unwrap_or(0)))
        {
            return Ok(best_under);
        }
        return formats
            .iter()
            .filter(|f| !f.audio_only && eff_h(f).is_some())
            .min_by_key(|f| eff_h(f).unwrap_or(u32::MAX))
            .or_else(|| formats.iter().find(|f| !f.audio_only))
            .or_else(|| formats.first())
            .ok_or_else(|| VodError::FormatNotFound(raw.to_string()));
    }

    // 3. Resolution target: `8k60`, `4k60`, `2k60`, `1080p60`, `1080p`, `720`, etc.
    let want_high_fps = lower.ends_with("p60") || lower.ends_with("k60");
    let target_height: Option<u32> = match lower.as_str() {
        "8k" | "8k60" | "4320" | "4320p" | "4320p60" => Some(4320),
        "4k" | "4k60" | "2160" | "2160p" | "2160p60" => Some(2160),
        "2k" | "2k60" | "1440" | "1440p" | "1440p60" => Some(1440),
        "1080" | "1080p" | "1080p60" | "1080p+" | "fhd" => Some(1080),
        "720" | "720p" | "720p60" | "hd" => Some(720),
        "540" | "540p" | "540p60" => Some(540),
        "480" | "480p" | "480p60" | "sd" => Some(480),
        "360" | "360p" | "360p60" => Some(360),
        "240" | "240p" => Some(240),
        _ => lower
            .trim_end_matches("p60")
            .trim_end_matches('p')
            .parse::<u32>()
            .ok()
            .filter(|h| (144..=8640).contains(h)),
    };

    if let Some(target) = target_height {
        let video_formats: Vec<&VodFormat> = formats.iter().filter(|f| !f.audio_only).collect();
        // Exact effective height match first
        let exact: Vec<&VodFormat> = video_formats
            .iter()
            .copied()
            .filter(|f| eff_h(f) == Some(target))
            .collect();
        if !exact.is_empty() {
            if want_high_fps
                && let Some(hf) = exact
                    .iter()
                    .copied()
                    .filter(|f| sanitize_fps(f.fps).is_some_and(|fps| fps >= 50.0))
                    .max_by_key(|f| f.quality_rank)
            {
                return Ok(hf);
            }
            if let Some(best_exact) = exact.iter().copied().max_by_key(|f| f.quality_rank) {
                return Ok(best_exact);
            }
        }
        // Fallback: closest lower height, then closest higher known height
        if let Some(lower_best) = video_formats
            .iter()
            .copied()
            .filter(|f| eff_h(f).is_some_and(|h| h <= target))
            .max_by_key(|f| (eff_h(f).unwrap_or(0), f.quality_rank))
        {
            return Ok(lower_best);
        }
        if let Some(closest) = video_formats
            .iter()
            .copied()
            .filter(|f| eff_h(f).is_some())
            .min_by_key(|f| {
                (
                    eff_h(f).unwrap_or(u32::MAX).abs_diff(target),
                    std::cmp::Reverse(f.quality_rank),
                )
            })
        {
            return Ok(closest);
        }
        if let Some(any_video) = video_formats.iter().copied().max_by_key(|f| f.quality_rank) {
            return Ok(any_video);
        }
    }

    // 4. Label substring match (e.g. "HEVC", "超清", "杜比")
    if let Some(found) = formats
        .iter()
        .find(|f| f.label.to_ascii_lowercase().contains(&lower))
    {
        return Ok(found);
    }

    Err(VodError::FormatNotFound(raw.to_string()))
}

/// Parses an HLS master playlist (`#EXT-X-STREAM-INF`) into selectable `VodFormat` entries.
/// Returns an empty `Vec` if the playlist is already a media playlist (no variant streams).
pub fn parse_hls_master_qualities(
    master_url: &str,
    manifest_text: &str,
    headers: &HashMap<String, String>,
) -> Vec<VodFormat> {
    let master_trimmed = master_url.trim();
    if validate_vod_url(master_trimmed).is_err() {
        return Vec::new();
    }
    let base = url::Url::parse(master_trimmed).ok();
    let mut audio_groups: HashMap<String, String> = HashMap::new();
    let mut formats = Vec::new();

    for line in manifest_text.lines().map(str::trim) {
        if let Some(attrs) = line.strip_prefix("#EXT-X-MEDIA:") {
            let map = parse_m3u8_attrs(attrs);
            if map.get("TYPE").map(String::as_str) == Some("AUDIO")
                && let (Some(group_id), Some(uri)) = (map.get("GROUP-ID"), map.get("URI"))
                && let Some(resolved) = resolve_m3u8_uri(base.as_ref(), uri)
            {
                let is_default = map.get("DEFAULT").map(String::as_str) == Some("YES");
                if is_default || !audio_groups.contains_key(group_id) {
                    audio_groups.insert(group_id.clone(), resolved);
                }
            }
        }
    }

    let lines: Vec<&str> = manifest_text.lines().map(str::trim).collect();
    let mut idx = 0usize;
    let mut variant_counter = 0usize;
    while idx < lines.len() {
        let line = lines[idx];
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let map = parse_m3u8_attrs(attrs);
            let mut next_idx = idx + 1;
            while next_idx < lines.len()
                && (lines[next_idx].is_empty() || lines[next_idx].starts_with('#'))
            {
                next_idx += 1;
            }
            if next_idx < lines.len()
                && let Some(variant_url) = resolve_m3u8_uri(base.as_ref(), lines[next_idx])
            {
                variant_counter += 1;
                let (width, height) = map
                    .get("RESOLUTION")
                    .and_then(|res| res.split_once(['x', 'X']))
                    .and_then(|(w, h)| {
                        let w = w.parse::<u32>().ok().filter(|&v| v > 0)?;
                        let h = h.parse::<u32>().ok().filter(|&v| v > 0)?;
                        Some((w, h))
                    })
                    .map(|(w, h)| (Some(w), Some(h)))
                    .unwrap_or((None, None));
                let fps = sanitize_fps(
                    map.get("FRAME-RATE")
                        .and_then(|s| s.parse::<f32>().ok()),
                );
                let bandwidth = map
                    .get("BANDWIDTH")
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(|b| u32::try_from(b / 1000).unwrap_or(u32::MAX))
                    .filter(|&b| b > 0);
                let codecs = map.get("CODECS").cloned().unwrap_or_default();
                let (vcodec, acodec) = split_hls_codecs(&codecs);
                let video_group_audio_only = map
                    .get("VIDEO")
                    .is_some_and(|v| v.eq_ignore_ascii_case("audio_only"));
                let is_audio_only = video_group_audio_only
                    || (width.is_none() && height.is_none() && vcodec.is_none() && acodec.is_some());

                let audio_manifest_url = if is_audio_only {
                    None
                } else {
                    map.get("AUDIO")
                        .and_then(|gid| audio_groups.get(gid))
                        .cloned()
                };

                let eff_h = effective_height(width, height);
                let format_id = if is_audio_only {
                    format!("hls-audio-{variant_counter}")
                } else {
                    match (eff_h, fps) {
                        (Some(h), Some(f)) if f >= 50.0 => {
                            format!("hls-{h}p60-{variant_counter}")
                        }
                        (Some(h), _) => format!("hls-{h}p-{variant_counter}"),
                        _ => format!("hls-variant-{variant_counter}"),
                    }
                };
                let label = format_quality_label(
                    if is_audio_only { None } else { eff_h },
                    if is_audio_only { None } else { fps },
                    if is_audio_only { None } else { vcodec.as_deref() },
                    is_audio_only,
                    bandwidth,
                );
                let quality_rank = if is_audio_only {
                    (bandwidth.unwrap_or(64) / 4).clamp(1, 99)
                } else {
                    eff_h
                        .unwrap_or(0)
                        .saturating_mul(100)
                        .saturating_add(fps_rank_u32(fps, 90))
                        .saturating_add(bandwidth.unwrap_or(0).min(90))
                        .saturating_add(video_codec_rank_bonus(vcodec.as_deref()))
                };
                formats.push(VodFormat {
                    format_id,
                    label,
                    quality_rank,
                    width: if is_audio_only { None } else { width },
                    height: if is_audio_only { None } else { height },
                    fps: if is_audio_only { None } else { fps },
                    vcodec: if is_audio_only { None } else { vcodec },
                    acodec,
                    bitrate_kbps: bandwidth,
                    filesize: None,
                    ext: "mp4".to_string(),
                    kind: VodStreamKind::Hls {
                        manifest_url: variant_url,
                        audio_manifest_url,
                    },
                    headers: headers.clone(),
                    requires_login: false,
                    audio_only: is_audio_only,
                });
            }
            idx = next_idx + 1;
        } else {
            idx += 1;
        }
    }

    sort_formats(&mut formats);
    formats
}

pub(crate) fn resolve_m3u8_uri(base: Option<&url::Url>, uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    let candidate = if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        || trimmed
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
    {
        trimmed.to_string()
    } else {
        // Explicitly reject non-HTTP URI schemes (e.g. `file:///etc/passwd`, `javascript:`)
        if let Some((scheme, _)) = trimmed.split_once(':')
            && !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return None;
        }
        base.and_then(|b| b.join(trimmed).ok())?.to_string()
    };
    validate_vod_url(&candidate).ok()?;
    Some(candidate)
}

pub(crate) fn parse_m3u8_attrs(raw: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        let key = raw[key_start..i].trim().to_ascii_uppercase();
        i += 1; // skip '='
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            let s = raw[val_start..i].to_string();
            if i < bytes.len() {
                i += 1;
            }
            s
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            raw[val_start..i].trim().to_string()
        };
        if !key.is_empty() {
            out.insert(key, val);
        }
    }
    out
}

fn split_hls_codecs(codecs: &str) -> (Option<String>, Option<String>) {
    let mut vcodec = None;
    let mut acodec = None;
    for part in codecs.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let lower = part.to_ascii_lowercase();
        if lower.starts_with("mp4a")
            || lower.starts_with("ac-3")
            || lower.starts_with("ec-3")
            || lower.starts_with("opus")
            || lower.starts_with("flac")
        {
            if acodec.is_none() {
                acodec = Some(normalize_codec(part));
            }
        } else if vcodec.is_none() {
            vcodec = Some(normalize_codec(part));
        }
    }
    (vcodec, acodec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_formats() -> Vec<VodFormat> {
        let mut formats = vec![
            VodFormat {
                format_id: "dash-2160-hevc".into(),
                label: format_quality_label(Some(2160), Some(60.0), Some("hev1"), false, Some(12000)),
                quality_rank: 216060,
                width: Some(3840),
                height: Some(2160),
                fps: Some(60.0),
                vcodec: Some("HEVC".into()),
                acodec: Some("AAC".into()),
                bitrate_kbps: Some(12000),
                filesize: Some(400_000_000),
                ext: "mp4".into(),
                kind: VodStreamKind::Progressive {
                    url: "https://example.invalid/4k.mp4".into(),
                    backup_urls: vec![],
                },
                headers: HashMap::new(),
                requires_login: true,
                audio_only: false,
            },
            VodFormat {
                format_id: "dash-1080-avc".into(),
                label: format_quality_label(Some(1080), Some(30.0), Some("avc1"), false, Some(4000)),
                quality_rank: 108030,
                width: Some(1920),
                height: Some(1080),
                fps: Some(30.0),
                vcodec: Some("AVC".into()),
                acodec: Some("AAC".into()),
                bitrate_kbps: Some(4000),
                filesize: Some(120_000_000),
                ext: "mp4".into(),
                kind: VodStreamKind::Progressive {
                    url: "https://example.invalid/1080.mp4".into(),
                    backup_urls: vec![],
                },
                headers: HashMap::new(),
                requires_login: false,
                audio_only: false,
            },
            VodFormat {
                format_id: "dash-720-avc".into(),
                label: format_quality_label(Some(720), Some(30.0), Some("avc1"), false, Some(2000)),
                quality_rank: 72030,
                width: Some(1280),
                height: Some(720),
                fps: Some(30.0),
                vcodec: Some("AVC".into()),
                acodec: Some("AAC".into()),
                bitrate_kbps: Some(2000),
                filesize: Some(60_000_000),
                ext: "mp4".into(),
                kind: VodStreamKind::Progressive {
                    url: "https://example.invalid/720.mp4".into(),
                    backup_urls: vec![],
                },
                headers: HashMap::new(),
                requires_login: false,
                audio_only: false,
            },
            VodFormat {
                format_id: "audio-192".into(),
                label: format_quality_label(None, None, None, true, Some(192)),
                quality_rank: 50,
                width: None,
                height: None,
                fps: None,
                vcodec: None,
                acodec: Some("AAC".into()),
                bitrate_kbps: Some(192),
                filesize: Some(5_000_000),
                ext: "m4a".into(),
                kind: VodStreamKind::Progressive {
                    url: "https://example.invalid/audio.m4a".into(),
                    backup_urls: vec![],
                },
                headers: HashMap::new(),
                requires_login: false,
                audio_only: true,
            },
        ];
        sort_formats(&mut formats);
        formats
    }

    #[test]
    fn select_format_handles_best_worst_audio_exact_and_resolution_targets() {
        let formats = sample_formats();
        assert_eq!(select_format(&formats, None).unwrap().format_id, "dash-2160-hevc");
        assert_eq!(select_format(&formats, Some("best")).unwrap().format_id, "dash-2160-hevc");
        assert_eq!(select_format(&formats, Some("worst")).unwrap().format_id, "dash-720-avc");
        assert_eq!(select_format(&formats, Some("audio")).unwrap().format_id, "audio-192");
        assert_eq!(select_format(&formats, Some("1080p")).unwrap().format_id, "dash-1080-avc");
        assert_eq!(select_format(&formats, Some("<=1080p")).unwrap().format_id, "dash-1080-avc");
        assert_eq!(select_format(&formats, Some("4k")).unwrap().format_id, "dash-2160-hevc");
        assert_eq!(select_format(&formats, Some("480p")).unwrap().format_id, "dash-720-avc");
        assert!(select_format(&formats, Some("nonexistent-format")).is_err());
    }

    #[test]
    fn credentials_debug_never_leaks_secret_values() {
        let creds = VodCredentials {
            bilibili_cookie: Some("SESSDATA=top-secret-value".into()),
            raw_cookie: Some("sessionid=another-secret".into()),
            ..Default::default()
        };
        let rendered = format!("{creds:?}");
        assert!(!rendered.contains("top-secret-value"));
        assert!(!rendered.contains("another-secret"));
        assert!(rendered.contains("has_bilibili_cookie: true"));
    }

    #[test]
    fn parse_hls_master_extracts_sorted_variants_with_audio_group() {
        let manifest = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="Main",DEFAULT=YES,URI="audio/index.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,FRAME-RATE=30.0,CODECS="avc1.64001f,mp4a.40.2",AUDIO="aud"
720p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,FRAME-RATE=60.0,CODECS="hev1.1.6.L120,mp4a.40.2",AUDIO="aud"
1080p60/index.m3u8
"#;
        let formats = parse_hls_master_qualities(
            "https://cdn.example.invalid/vod/master.m3u8",
            manifest,
            &HashMap::new(),
        );
        assert_eq!(formats.len(), 2);
        assert_eq!(formats[0].height, Some(1080));
        assert_eq!(formats[0].vcodec.as_deref(), Some("HEVC"));
        assert_eq!(formats[1].height, Some(720));
        match &formats[0].kind {
            VodStreamKind::Hls {
                manifest_url,
                audio_manifest_url,
            } => {
                assert_eq!(
                    manifest_url,
                    "https://cdn.example.invalid/vod/1080p60/index.m3u8"
                );
                assert_eq!(
                    audio_manifest_url.as_deref(),
                    Some("https://cdn.example.invalid/vod/audio/index.m3u8")
                );
            }
            other => panic!("unexpected kind: {other:?}"),
        }
    }

    #[test]
    fn parse_hls_master_handles_uppercase_resolution_separator() {
        let manifest = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920X1080\n1080.m3u8\n";
        let formats = parse_hls_master_qualities(
            "https://cdn.example.invalid/vod/master.m3u8",
            manifest,
            &HashMap::new(),
        );
        assert_eq!(formats.len(), 1);
        assert_eq!(formats[0].width, Some(1920));
        assert_eq!(formats[0].height, Some(1080));
    }

    #[test]
    fn vod_format_debug_redacts_cookie_and_authorization_headers() {
        let fmt = VodFormat {
            format_id: "test-1".into(),
            label: "1080P 高清".into(),
            quality_rank: 108000,
            width: Some(1920),
            height: Some(1080),
            fps: Some(30.0),
            vcodec: Some("AVC".into()),
            acodec: Some("AAC".into()),
            bitrate_kbps: Some(2500),
            filesize: None,
            ext: "mp4".into(),
            kind: VodStreamKind::Progressive {
                url: "https://cdn.example.invalid/v.mp4".into(),
                backup_urls: vec![],
            },
            headers: HashMap::from([
                ("Cookie".into(), "SESSDATA=ultra-secret-cookie".into()),
                ("authorization".into(), "Bearer super-secret-token".into()),
                ("Referer".into(), "https://example.invalid/".into()),
            ]),
            requires_login: false,
            audio_only: false,
        };
        for rendered in [format!("{fmt:?}"), format!("{fmt:#?}")] {
            assert!(!rendered.contains("ultra-secret-cookie"));
            assert!(!rendered.contains("super-secret-token"));
            assert!(rendered.contains("[REDACTED]"));
            assert!(rendered.contains("https://example.invalid/"));
        }
    }

    #[test]
    fn portrait_vertical_resolutions_use_short_edge_for_label_and_selection() {
        let mut formats = vec![
            VodFormat {
                format_id: "vertical-1080".into(),
                label: format_quality_label(
                    effective_height(Some(1080), Some(1920)),
                    Some(60.0),
                    Some("hev1"),
                    false,
                    Some(3200),
                ),
                quality_rank: 108060,
                width: Some(1080),
                height: Some(1920),
                fps: Some(60.0),
                vcodec: Some("HEVC".into()),
                acodec: Some("AAC".into()),
                bitrate_kbps: Some(3200),
                filesize: None,
                ext: "mp4".into(),
                kind: VodStreamKind::Progressive {
                    url: "https://cdn.example.invalid/1080x1920.mp4".into(),
                    backup_urls: vec![],
                },
                headers: HashMap::new(),
                requires_login: false,
                audio_only: false,
            },
            VodFormat {
                format_id: "vertical-720".into(),
                label: format_quality_label(
                    effective_height(Some(720), Some(1280)),
                    Some(30.0),
                    Some("avc1"),
                    false,
                    Some(1600),
                ),
                quality_rank: 72030,
                width: Some(720),
                height: Some(1280),
                fps: Some(30.0),
                vcodec: Some("AVC".into()),
                acodec: Some("AAC".into()),
                bitrate_kbps: Some(1600),
                filesize: None,
                ext: "mp4".into(),
                kind: VodStreamKind::Progressive {
                    url: "https://cdn.example.invalid/720x1280.mp4".into(),
                    backup_urls: vec![],
                },
                headers: HashMap::new(),
                requires_login: false,
                audio_only: false,
            },
            VodFormat {
                format_id: "origin-unknown-height".into(),
                label: "原画".into(),
                quality_rank: 1000,
                width: None,
                height: None,
                fps: None,
                vcodec: Some("AVC".into()),
                acodec: Some("AAC".into()),
                bitrate_kbps: None,
                filesize: None,
                ext: "mp4".into(),
                kind: VodStreamKind::Progressive {
                    url: "https://cdn.example.invalid/origin.mp4".into(),
                    backup_urls: vec![],
                },
                headers: HashMap::new(),
                requires_login: false,
                audio_only: false,
            },
        ];
        sort_formats(&mut formats);

        assert!(formats[0].label.starts_with("1080P 高清"));
        assert!(!formats[0].label.contains("2K"));
        assert!(formats[1].label.starts_with("720P 清晰"));

        assert_eq!(
            select_format(&formats, Some("1080p")).unwrap().format_id,
            "vertical-1080"
        );
        assert_eq!(
            select_format(&formats, Some("<=1080p")).unwrap().format_id,
            "vertical-1080"
        );
        assert_eq!(
            select_format(&formats, Some("720p")).unwrap().format_id,
            "vertical-720"
        );
        assert_eq!(
            select_format(&formats, Some("<=720p")).unwrap().format_id,
            "vertical-720"
        );
        // `height: None` must NOT be treated as `0` under `<=480p`
        assert_eq!(
            select_format(&formats, Some("<=480p")).unwrap().format_id,
            "vertical-720"
        );
    }

    #[test]
    fn select_format_supports_k60_selectors_and_prefers_aac_on_m4a() {
        let mut formats = sample_formats();
        formats.push(VodFormat {
            format_id: "audio-flac".into(),
            label: "仅音频 (1200 kbps) · FLAC".into(),
            quality_rank: 95,
            width: None,
            height: None,
            fps: None,
            vcodec: None,
            acodec: Some("FLAC".into()),
            bitrate_kbps: Some(1200),
            filesize: None,
            ext: "m4a".into(),
            kind: VodStreamKind::Progressive {
                url: "https://example.invalid/flac.m4s".into(),
                backup_urls: vec![],
            },
            headers: HashMap::new(),
            requires_login: true,
            audio_only: true,
        });
        sort_formats(&mut formats);

        assert_eq!(
            select_format(&formats, Some("4k60")).unwrap().format_id,
            "dash-2160-hevc"
        );
        assert_eq!(
            select_format(&formats, Some("2k60")).unwrap().format_id,
            "dash-1080-avc"
        );
        assert_eq!(
            select_format(&formats, Some("8k60")).unwrap().format_id,
            "dash-2160-hevc"
        );
        assert_eq!(
            select_format(&formats, Some("4320p60")).unwrap().format_id,
            "dash-2160-hevc"
        );
        // Generic `audio` picks highest quality (FLAC), while `m4a` prefers AAC
        assert_eq!(
            select_format(&formats, Some("audio")).unwrap().format_id,
            "audio-flac"
        );
        assert_eq!(
            select_format(&formats, Some("m4a")).unwrap().format_id,
            "audio-192"
        );
    }

    #[test]
    fn resolve_m3u8_uri_and_hls_parser_block_file_scheme_inf_fps_and_classify_audio_only() {
        let base = url::Url::parse("https://cdn.example.invalid/vod/master.m3u8").unwrap();
        assert_eq!(resolve_m3u8_uri(Some(&base), "file:///etc/passwd"), None);
        assert_eq!(resolve_m3u8_uri(Some(&base), "javascript:alert(1)"), None);
        assert_eq!(
            resolve_m3u8_uri(Some(&base), "https://cdn.example.invalid/seg.ts\n--evil"),
            None
        );
        assert_eq!(
            resolve_m3u8_uri(Some(&base), "sub/seg.m3u8").as_deref(),
            Some("https://cdn.example.invalid/vod/sub/seg.m3u8")
        );

        let manifest = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=99999999x99999999,FRAME-RATE=inf,CODECS=\"avc1.640028,mp4a.40.2\"
https://cdn.example.invalid/vod/video.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"
https://cdn.example.invalid/vod/audio-only.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=1280x720
file:///etc/passwd
";
        let formats = parse_hls_master_qualities(
            "https://cdn.example.invalid/vod/master.m3u8",
            manifest,
            &HashMap::new(),
        );
        // `file:///etc/passwd` rejected; video first, audio-only classified as `audio_only: true` last
        assert_eq!(formats.len(), 2);
        assert!(!formats[0].audio_only);
        assert_eq!(formats[0].fps, None);
        assert!(formats[1].audio_only);
        assert!(formats[1].label.starts_with("仅音频"));
    }

    #[test]
    fn sanitize_js_undefined_handles_utf8_and_strings_without_char_vec() {
        let raw = r#"{"标题":undefined,"desc":"中文 undefined 保留 \"undefined\"","arr":[undefined,1],"变量undefined":2,"my_undefined":3}"#;
        let sanitized = sanitize_js_undefined(raw);
        assert_eq!(
            sanitized,
            r#"{"标题":null,"desc":"中文 undefined 保留 \"undefined\"","arr":[null,1],"变量undefined":2,"my_undefined":3}"#
        );
    }

    #[tokio::test]
    async fn read_text_and_json_bounded_reject_oversized_responses() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let body = "x".repeat(2048);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let client = reqwest::Client::new();
        let resp1 = client.get(format!("http://{addr}/big")).send().await.unwrap();
        assert!(read_text_bounded(resp1, 512).await.is_err());

        let resp2 = client.get(format!("http://{addr}/big")).send().await.unwrap();
        assert!(read_json_bounded::<serde_json::Value>(resp2, 512).await.is_err());
    }
}
