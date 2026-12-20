use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;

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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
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
    if let Some(f) = fps
        && f >= 50.0
    {
        extras.push(format!("{}fps", f.round() as u32));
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
        a.audio_only
            .cmp(&b.audio_only)
            .then_with(|| b.quality_rank.cmp(&a.quality_rank))
            .then_with(|| b.height.unwrap_or(0).cmp(&a.height.unwrap_or(0)))
            .then_with(|| {
                b.fps
                    .unwrap_or(0.0)
                    .partial_cmp(&a.fps.unwrap_or(0.0))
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
/// - `"audio"` / `"audio_only"` / `"audio-only"` / `"m4a"` -> best audio-only format
/// - Exact `format_id` (case-insensitive)
/// - Resolution keywords: `"8k"`, `"4k"`, `"2k"`, `"2160p"`, `"1440p"`, `"1080p60"`, `"1080p"`, `"720p"`, `"480p"`, `"360p"`
/// - Upper-bound height: `"<=1080"`, `"<=720p"`, `"max:1080"` -> highest video format with height <= N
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
            .find(|f| !f.audio_only)
            .or_else(|| formats.first())
            .ok_or_else(|| VodError::FormatNotFound("无可用清晰度".into()));
    }

    if matches!(lower.as_str(), "worst" | "lowest") {
        return formats
            .iter()
            .rev()
            .find(|f| !f.audio_only)
            .or_else(|| formats.last())
            .ok_or_else(|| VodError::FormatNotFound("无可用清晰度".into()));
    }

    if matches!(
        lower.as_str(),
        "audio" | "audio_only" | "audio-only" | "audioonly" | "m4a" | "mp3"
    ) {
        return formats
            .iter()
            .filter(|f| f.audio_only)
            .max_by_key(|f| (f.quality_rank, f.bitrate_kbps.unwrap_or(0)))
            .ok_or_else(|| VodError::FormatNotFound("该视频没有独立音频流".into()));
    }

    // 1. Exact format_id match
    if let Some(found) = formats
        .iter()
        .find(|f| f.format_id.eq_ignore_ascii_case(raw))
    {
        return Ok(found);
    }

    // 2. Upper bound syntax: `<=1080`, `<=720p`, `max:1080`
    if let Some(bound_str) = lower
        .strip_prefix("<=")
        .or_else(|| lower.strip_prefix("max:"))
        .map(|s| s.trim_end_matches('p').trim())
        && let Ok(max_h) = bound_str.parse::<u32>()
    {
        if let Some(best_under) = formats
            .iter()
            .filter(|f| !f.audio_only && f.height.unwrap_or(0) <= max_h)
            .max_by_key(|f| (f.height.unwrap_or(0), f.quality_rank, f.bitrate_kbps.unwrap_or(0)))
        {
            return Ok(best_under);
        }
        return formats
            .iter()
            .filter(|f| !f.audio_only)
            .min_by_key(|f| f.height.unwrap_or(u32::MAX))
            .or_else(|| formats.first())
            .ok_or_else(|| VodError::FormatNotFound(raw.to_string()));
    }

    // 3. Resolution target: `4k`, `2k`, `1080p60`, `1080p`, `720`, etc.
    let want_high_fps = lower.contains("60");
    let target_height: Option<u32> = match lower.as_str() {
        "8k" | "4320" | "4320p" => Some(4320),
        "4k" | "2160" | "2160p" | "2160p60" => Some(2160),
        "2k" | "1440" | "1440p" | "1440p60" => Some(1440),
        "1080" | "1080p" | "1080p60" | "1080p+" | "fhd" => Some(1080),
        "720" | "720p" | "720p60" | "hd" => Some(720),
        "540" | "540p" => Some(540),
        "480" | "480p" | "sd" => Some(480),
        "360" | "360p" => Some(360),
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
        // Exact height match first
        let exact: Vec<&VodFormat> = video_formats
            .iter()
            .copied()
            .filter(|f| f.height == Some(target))
            .collect();
        if !exact.is_empty() {
            if want_high_fps
                && let Some(hf) = exact.iter().copied().find(|f| f.fps.unwrap_or(0.0) >= 50.0)
            {
                return Ok(hf);
            }
            return Ok(exact[0]);
        }
        // Fallback: closest lower height, then closest higher height
        if let Some(lower_best) = video_formats
            .iter()
            .copied()
            .filter(|f| f.height.is_some_and(|h| h <= target))
            .max_by_key(|f| (f.height.unwrap_or(0), f.quality_rank))
        {
            return Ok(lower_best);
        }
        if let Some(closest) = video_formats
            .iter()
            .copied()
            .min_by_key(|f| f.height.unwrap_or(0).abs_diff(target))
        {
            return Ok(closest);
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
    let base = url::Url::parse(master_url).ok();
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
                    .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
                    .map(|(w, h)| (Some(w), Some(h)))
                    .unwrap_or((None, None));
                let fps = map
                    .get("FRAME-RATE")
                    .and_then(|s| s.parse::<f32>().ok());
                let bandwidth = map
                    .get("BANDWIDTH")
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(|b| (b / 1000) as u32);
                let codecs = map.get("CODECS").cloned().unwrap_or_default();
                let (vcodec, acodec) = split_hls_codecs(&codecs);
                let audio_manifest_url = map
                    .get("AUDIO")
                    .and_then(|gid| audio_groups.get(gid))
                    .cloned();
                let format_id = match (height, fps) {
                    (Some(h), Some(f)) if f >= 50.0 => format!("hls-{h}p60-{variant_counter}"),
                    (Some(h), _) => format!("hls-{h}p-{variant_counter}"),
                    _ => format!("hls-variant-{variant_counter}"),
                };
                let label = format_quality_label(
                    height,
                    fps,
                    vcodec.as_deref(),
                    false,
                    bandwidth,
                );
                let quality_rank = height.unwrap_or(0) * 100
                    + fps.map(|f| f.round() as u32).unwrap_or(0)
                    + bandwidth.unwrap_or(0).min(99);
                formats.push(VodFormat {
                    format_id,
                    label,
                    quality_rank,
                    width,
                    height,
                    fps,
                    vcodec,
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
                    audio_only: false,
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

fn resolve_m3u8_uri(base: Option<&url::Url>, uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Some(trimmed.to_string());
    }
    base.and_then(|b| b.join(trimmed).ok()).map(|u| u.to_string())
}

fn parse_m3u8_attrs(raw: &str) -> HashMap<String, String> {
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
}
