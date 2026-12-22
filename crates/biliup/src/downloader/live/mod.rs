use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

mod acfun;
mod afreecatv;
mod archive;
mod bigo;
mod bilibili;
mod cc;
mod douyin;
mod douyu;
mod general;
mod huya;
mod huya_wup;
mod inke;
mod kilakila;
mod kuaishou;
mod missevan;
mod niconico;
mod picarto;
mod ttinglive;
mod twitcasting;
mod twitch;
pub(crate) mod wbi;
mod youtube;
mod yy;

pub use acfun::Acfun;
pub use afreecatv::AfreecaTV;
pub use bigo::Bigo;
pub use bilibili::Bilibili;
pub use cc::CC;
pub use douyin::Douyin;
pub use douyu::{
    Douyu, DouyuCookieInput, DouyuCookieRefresh, DouyuLoginIdentity, DouyuRefreshClient,
    DouyuRefreshError, strip_ws_expire_override,
};
pub use general::General;
pub use huya::Huya;
pub use inke::Inke;
pub use kilakila::Kilakila;
pub use kuaishou::Kuaishou;
pub use missevan::Missevan;
pub use niconico::Niconico;
pub use picarto::Picarto;
pub use ttinglive::TTingLive;
pub use twitcasting::Twitcasting;
pub use twitch::{Twitch, TwitchVideos};
pub use youtube::Youtube;
pub use yy::YY;

pub type LiveResult<T> = Result<T, LiveError>;

#[derive(Debug, thiserror::Error)]
pub enum LiveError {
    #[error("{0}")]
    Custom(String),
    #[error(transparent)]
    Reqwest(#[from] reqwest::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Header(#[from] reqwest::header::InvalidHeaderValue),
}

impl LiveError {
    pub fn custom(message: impl Into<String>) -> Self {
        Self::Custom(message.into())
    }
}

#[async_trait]
pub trait LivePlugin: Send + Sync {
    fn name(&self) -> &'static str;
    fn matches(&self, url: &str) -> bool;
    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus>;

    /// 是否支持批量直播检测。默认 false。
    /// 支持的平台可用一次请求判定多个直播间的开播状态（对齐 Python `BatchCheck`），
    /// 监控侧据此先批量过滤，未开播的房间跳过逐间检测。
    fn supports_batch_check(&self) -> bool {
        false
    }

    /// 批量检测：给定同平台的一批 URL，返回其中正在直播的 URL 子集。
    /// 默认返回空（不支持批量检测的平台不应被调用到）。
    async fn batch_check(&self, request: BatchCheckRequest) -> LiveResult<Vec<String>> {
        let _ = request;
        Ok(Vec::new())
    }
}

/// 批量检测请求。承载同平台待检测的 URL 列表与所需的客户端 / 凭据 / 选项。
#[derive(Debug, Clone)]
pub struct BatchCheckRequest {
    pub client: Client,
    pub urls: Vec<String>,
    pub options: LiveOptions,
    pub credentials: LiveCredentials,
}

#[derive(Debug, Clone)]
pub struct LiveRequest {
    pub client: Client,
    pub url: String,
    pub name: String,
    pub options: LiveOptions,
    pub credentials: LiveCredentials,
}

#[derive(Debug, Clone, Default)]
pub struct LiveOptions {
    pub bilibili: BilibiliOptions,
    pub cc: CcOptions,
    pub douyin: DouyinOptions,
    pub douyu: DouyuOptions,
    pub huya: HuyaOptions,
    pub kilakila: KilakilaOptions,
    pub kuaishou: KuaishouOptions,
    pub twitcasting: TwitcastingOptions,
    pub twitch: TwitchOptions,
    pub youtube: YoutubeOptions,
}

#[derive(Debug, Clone)]
pub struct BilibiliOptions {
    pub qn: u32,
    pub protocol: String,
    pub cdn: Vec<String>,
    pub cdn_fallback: bool,
    pub force_source: bool,
    pub replace_cn01: Vec<String>,
    pub hls_transcode_timeout: u64,
    pub anonymous_origin: bool,
    pub live_api: Option<String>,
    pub fallback_api: Option<String>,
    pub danmaku: bool,
    pub danmaku_raw: bool,
    pub danmaku_detail: bool,
}

impl Default for BilibiliOptions {
    fn default() -> Self {
        Self {
            qn: 25000,
            protocol: "stream".to_string(),
            cdn: Vec::new(),
            cdn_fallback: false,
            force_source: false,
            replace_cn01: Vec::new(),
            hls_transcode_timeout: 60,
            anonymous_origin: false,
            live_api: None,
            fallback_api: None,
            danmaku: false,
            danmaku_raw: false,
            danmaku_detail: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CcOptions {
    pub protocol: String,
}

impl Default for CcOptions {
    fn default() -> Self {
        Self {
            protocol: "hls".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DouyinOptions {
    pub quality: String,
    pub protocol: String,
    pub double_screen: bool,
    pub true_origin: bool,
    pub danmaku: bool,
}

impl Default for DouyinOptions {
    fn default() -> Self {
        Self {
            quality: "origin".to_string(),
            protocol: "flv".to_string(),
            double_screen: false,
            true_origin: false,
            danmaku: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DouyuOptions {
    pub cdn: String,
    pub force_hs: bool,
    pub rate: u32,
    pub device_id: String,
    pub codec: String,
    pub disable_interactive_game: bool,
    pub danmaku: bool,
}

impl Default for DouyuOptions {
    fn default() -> Self {
        Self {
            cdn: "hw-h5".to_string(),
            force_hs: false,
            rate: 0,
            device_id: String::new(),
            codec: String::new(),
            disable_interactive_game: false,
            danmaku: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HuyaOptions {
    pub cdn: String,
    pub cdn_fallback: bool,
    pub max_ratio: u32,
    pub protocol: String,
    pub imgplus: bool,
    pub mobile_api: bool,
    pub codec: String,
    pub danmaku: bool,
}

impl Default for HuyaOptions {
    fn default() -> Self {
        Self {
            cdn: String::new(),
            cdn_fallback: false,
            max_ratio: 0,
            protocol: "Flv".to_string(),
            imgplus: true,
            mobile_api: false,
            codec: "264".to_string(),
            danmaku: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct KilakilaOptions {
    pub protocol: String,
}

impl Default for KilakilaOptions {
    fn default() -> Self {
        Self {
            protocol: "hls".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct KuaishouOptions {
    pub cookie: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TwitcastingOptions {
    pub password: Option<String>,
    pub quality: Option<String>,
    pub danmaku: bool,
}

#[derive(Debug, Clone)]
pub struct TwitchOptions {
    pub danmaku: bool,
    pub disable_ads: bool,
}

impl Default for TwitchOptions {
    fn default() -> Self {
        Self {
            danmaku: false,
            disable_ads: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct YoutubeOptions {
    pub enable_download_live: bool,
    pub enable_download_playback: bool,
    pub after_date: Option<String>,
    pub before_date: Option<String>,
    pub prefer_vcodec: Option<String>,
    pub prefer_acodec: Option<String>,
    pub max_resolution: Option<u32>,
    pub max_videosize: Option<String>,
    pub danmaku: bool,
    pub proxy: Option<String>,
}

impl Default for YoutubeOptions {
    fn default() -> Self {
        Self {
            enable_download_live: true,
            enable_download_playback: true,
            after_date: None,
            before_date: None,
            prefer_vcodec: None,
            prefer_acodec: None,
            max_resolution: None,
            max_videosize: None,
            danmaku: false,
            proxy: None,
        }
    }
}

#[derive(Clone, Default)]
pub struct LiveCredentials {
    pub bilibili_cookie: Option<String>,
    pub bilibili_cookie_file: Option<PathBuf>,
    pub douyin_cookie: Option<String>,
    /// 斗鱼网页版登录 Cookie（请求头字符串或浏览器 JSON 导出）。部分房间的原画需要登录。
    pub douyu_cookie: Option<String>,
    pub twitcasting_cookie: Option<String>,
    pub twitch_cookie: Option<String>,
    pub youtube_cookie: Option<PathBuf>,
    pub afreecatv_username: Option<String>,
    pub afreecatv_password: Option<String>,
    pub niconico_email: Option<String>,
    pub niconico_password: Option<String>,
    pub niconico_user_session: Option<String>,
    pub niconico_purge_credentials: Option<String>,
}

/// Requests derive Debug for diagnostics. Report credential availability only,
/// including cookie-file paths, so formatting a request cannot leak account data.
impl std::fmt::Debug for LiveCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveCredentials")
            .field("has_bilibili_cookie", &self.bilibili_cookie.is_some())
            .field(
                "has_bilibili_cookie_file",
                &self.bilibili_cookie_file.is_some(),
            )
            .field("has_douyin_cookie", &self.douyin_cookie.is_some())
            .field("has_douyu_cookie", &self.douyu_cookie.is_some())
            .field("has_twitcasting_cookie", &self.twitcasting_cookie.is_some())
            .field("has_twitch_cookie", &self.twitch_cookie.is_some())
            .field("has_youtube_cookie", &self.youtube_cookie.is_some())
            .field("has_afreecatv_username", &self.afreecatv_username.is_some())
            .field("has_afreecatv_password", &self.afreecatv_password.is_some())
            .field("has_niconico_email", &self.niconico_email.is_some())
            .field("has_niconico_password", &self.niconico_password.is_some())
            .field(
                "has_niconico_user_session",
                &self.niconico_user_session.is_some(),
            )
            .field(
                "has_niconico_purge_credentials",
                &self.niconico_purge_credentials.is_some(),
            )
            .finish()
    }
}

#[cfg(test)]
mod credential_debug_tests {
    use super::LiveCredentials;
    use std::path::PathBuf;

    #[test]
    fn request_credential_debug_never_contains_secret_values_or_file_paths() {
        let secret = "fixture-private-credential";
        let path = PathBuf::from("/fixture/private/cookie.json");
        let credentials = LiveCredentials {
            bilibili_cookie: Some(secret.into()),
            bilibili_cookie_file: Some(path.clone()),
            douyin_cookie: Some(secret.into()),
            douyu_cookie: Some(format!("acf_auth={secret}; LTP0={secret}; dy_did={secret}")),
            twitcasting_cookie: Some(secret.into()),
            twitch_cookie: Some(secret.into()),
            youtube_cookie: Some(path),
            afreecatv_username: Some(secret.into()),
            afreecatv_password: Some(secret.into()),
            niconico_email: Some(secret.into()),
            niconico_password: Some(secret.into()),
            niconico_user_session: Some(secret.into()),
            niconico_purge_credentials: Some(secret.into()),
        };
        for text in [format!("{credentials:?}"), format!("{credentials:#?}")] {
            assert!(!text.contains(secret));
            assert!(!text.contains("/fixture/private"));
            assert!(!text.contains("acf_auth="));
            assert!(!text.contains("LTP0="));
            assert!(text.contains("has_douyu_cookie: true"));
        }
        assert!(format!("{:?}", LiveCredentials::default()).contains("has_douyu_cookie: false"));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LiveStatus {
    Live { stream: Box<LiveStream> },
    Offline,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveStream {
    pub name: String,
    pub url: String,
    pub title: String,
    pub date: DateTime<Utc>,
    pub live_cover_url: String,
    /// 主播头像地址；平台响应里没有或尚未解析的平台为 `None`。
    #[serde(default)]
    pub avatar_url: Option<String>,
    pub raw_stream_url: String,
    pub platform: String,
    pub stream_headers: HashMap<String, String>,
    pub suffix: String,
    pub danmaku: Option<DanmakuSource>,
    pub downloader_hint: DownloaderHint,
    pub runtime_options: Option<RuntimeOptions>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DanmakuSource {
    pub platform: String,
    pub url: String,
    pub room_id: Option<String>,
    pub cookie: Option<String>,
    pub raw: bool,
    pub detail: bool,
    pub extra: HashMap<String, String>,
    pub movie_id: Option<String>,
    pub password: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RuntimeOptions {
    Streamlink(StreamlinkOptions),
    YtDlp(YtDlpOptions),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamlinkOptions {
    pub url: Option<String>,
    pub platform: StreamlinkPlatform,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StreamlinkPlatform {
    Bilibili,
    Twitch {
        disable_ads: bool,
        auth_token: Option<String>,
    },
    Niconico {
        email: Option<String>,
        password: Option<String>,
        user_session: Option<String>,
        purge_credentials: Option<String>,
    },
    Generic,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum YtDlpBackend {
    YtDlp,
    YtArchive,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YtDlpOptions {
    pub webpage_url: String,
    pub download_url: Option<String>,
    pub backend: YtDlpBackend,
    pub is_live: bool,
    pub use_live_cover: bool,
    pub cover_url: Option<String>,
    pub cookies_file: Option<PathBuf>,
    pub prefer_vcodec: Option<String>,
    pub prefer_acodec: Option<String>,
    pub max_filesize: Option<String>,
    pub max_height: Option<u32>,
    pub download_archive: Option<PathBuf>,
    pub extra_ytdlp_args: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum DownloaderHint {
    StreamGears,
    Ffmpeg,
    Streamlink,
    YtDlp,
    /// Built-in pure-Rust VOD downloader (`DownloaderRuntime::Vod`) usable on all platforms.
    NativeVod,
}

pub fn builtin_plugins() -> Vec<Arc<dyn LivePlugin + Send + Sync>> {
    vec![
        Arc::new(Acfun::new()),
        Arc::new(AfreecaTV::new()),
        Arc::new(Bigo::new()),
        Arc::new(Bilibili::new()),
        Arc::new(CC::new()),
        Arc::new(Douyin::new()),
        Arc::new(Douyu::new()),
        Arc::new(Huya::new()),
        Arc::new(Inke::new()),
        Arc::new(Kilakila::new()),
        Arc::new(Kuaishou::new()),
        Arc::new(Missevan::new()),
        Arc::new(Niconico::new()),
        Arc::new(Picarto::new()),
        Arc::new(TTingLive::new()),
        Arc::new(Twitcasting::new()),
        Arc::new(TwitchVideos::new()),
        Arc::new(Twitch::new()),
        Arc::new(Youtube::new()),
        Arc::new(YY::new()),
        Arc::new(General::new()),
    ]
}

pub fn validate_external_http_url(raw: &str) -> LiveResult<&str> {
    if raw.is_empty()
        || raw.starts_with('-')
        || raw
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
        || raw.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(LiveError::custom("无效的外部 HTTP(S) URL"));
    }

    let rest = if raw
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        &raw[8..]
    } else if raw
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        &raw[7..]
    } else {
        return Err(LiveError::custom("不支持的外部 URL 协议"));
    };

    if rest.is_empty() || rest.starts_with(['/', '\\', '?', '#']) {
        return Err(LiveError::custom("外部 HTTP(S) URL 缺少有效主机名"));
    }

    let parsed = url::Url::parse(raw)
        .map_err(|err| LiveError::custom(format!("无效的外部 HTTP(S) URL: {err}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(LiveError::custom(format!(
            "不支持的外部 URL 协议: {}",
            parsed.scheme()
        )));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(LiveError::custom("外部 HTTP(S) URL 缺少有效主机名"));
    }

    Ok(raw)
}

pub fn media_ext_from_url(input: &str) -> Option<String> {
    fn clean_ext(val: &str) -> Option<String> {
        let ext = val
            .trim()
            .trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_ascii_lowercase();
        matches!(ext.as_str(), "flv" | "ts" | "m3u8" | "mp4" | "m4s").then_some(ext)
    }

    if let Ok(url) = url::Url::parse(input) {
        if let Some(seg) = url.path_segments().and_then(|mut s| s.next_back())
            && let Some((_, ext)) = seg.rsplit_once('.')
            && let Some(ext) = clean_ext(ext)
        {
            return Some(ext);
        }

        let keys = ["format", "type", "ext", "filetype", "fmt"];
        if let Some(ext) = url.query_pairs().find_map(|(k, v)| {
            if keys.iter().any(|t| k.as_ref().eq_ignore_ascii_case(t)) {
                clean_ext(&v)
            } else {
                None
            }
        }) {
            return Some(ext);
        }

        return None;
    }

    let before_q = input.split('?').next().unwrap_or(input);
    if let Some((_, ext)) = before_q.rsplit_once('.') {
        return clean_ext(ext);
    }

    None
}

pub(super) fn parse_ytdlp_stdout(
    stdout: &[u8],
    error_prefix: &str,
) -> LiveResult<Option<serde_json::Value>> {
    let stdout = String::from_utf8_lossy(stdout);
    let stdout = stdout.trim();
    if stdout.is_empty() || stdout == "null" {
        return Ok(None);
    }
    serde_json::from_str(stdout)
        .map(Some)
        .map_err(|err| LiveError::custom(format!("{error_prefix}: {err}")))
}

pub(super) fn string_field(entry: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        entry
            .get(*key)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

#[cfg(test)]
mod external_url_validator_tests {
    use super::validate_external_http_url;

    #[test]
    fn accepts_valid_http_and_https_urls() {
        for valid in [
            "http://example.com",
            "https://example.com/live?token=1&sig=2",
            "http://127.0.0.1:8080/live.flv",
            "http://[::1]:8080/live.m3u8",
            "https://www.youtube.com/@频道/live",
        ] {
            assert_eq!(validate_external_http_url(valid).unwrap(), valid);
        }
    }

    #[test]
    fn rejects_flags_whitespace_controls_non_http_and_missing_host() {
        for invalid in [
            "",
            "-o",
            "--exec=id",
            "--exec=id https://example.com",
            "-https://example.com",
            " https://example.com",
            "https://example.com ",
            "https://example.com --exec=id",
            "https://example.com/live\n--exec=id",
            "https://example.com/live\r--exec=id",
            "https://example.com/live\tfoo",
            "https://example.com/live\0",
            "https://example.com/live\x7f",
            "file:///etc/passwd",
            "ftp://example.com/video.mp4",
            "rtmp://example.com/live",
            "javascript:alert(1)",
            "http://",
            "https:///path",
        ] {
            assert!(
                validate_external_http_url(invalid).is_err(),
                "expected error for {invalid:?}"
            );
        }
    }
}
