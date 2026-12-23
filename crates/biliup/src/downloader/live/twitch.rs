use super::archive;
use super::{
    BatchCheckRequest, DanmakuSource, DownloaderHint, LiveError, LivePlugin, LiveRequest,
    LiveResult, LiveStatus, LiveStream, RuntimeOptions, StreamlinkOptions, StreamlinkPlatform,
    YtDlpOptions, media_ext_from_url, parse_ytdlp_stdout as parse_ytdlp_stdout_with_label,
    string_field, validate_external_http_url,
};
use crate::tools;
use async_trait::async_trait;
use chrono::Utc;
use libsm::sm3::hash::Sm3Hash;
use regex::Regex;
use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::Duration;
use tracing::{debug, warn};

const CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const GQL_URL: &str = "https://gql.twitch.tv/gql";
/// 单次 GQL 批量请求的最大操作数（对齐 twitch.py TwitchUtils.post_gql limit=30）
const GQL_BATCH_LIMIT: usize = 30;
const MAX_INVALID_AUTH_TOKENS: usize = 256;

struct InvalidAuthTokenSet {
    order: VecDeque<[u8; 32]>,
    set: HashSet<[u8; 32]>,
    cap: usize,
}

impl InvalidAuthTokenSet {
    fn with_capacity(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            order: VecDeque::with_capacity(cap),
            set: HashSet::with_capacity(cap),
            cap,
        }
    }

    fn contains(&self, auth_token: &str) -> bool {
        let digest = sm3_digest(auth_token.as_bytes());
        self.set.contains(&digest)
    }

    fn insert(&mut self, auth_token: &str) -> bool {
        let digest = sm3_digest(auth_token.as_bytes());
        if self.set.contains(&digest) {
            if let Some(pos) = self.order.iter().position(|item| item == &digest) {
                self.order.remove(pos);
            }
            self.order.push_back(digest);
            return false;
        }
        if self.order.len() >= self.cap
            && let Some(evicted) = self.order.pop_front()
        {
            self.set.remove(&evicted);
        }
        self.order.push_back(digest);
        self.set.insert(digest);
        true
    }
}

fn sm3_digest(bytes: &[u8]) -> [u8; 32] {
    let mut hash = Sm3Hash::new(bytes);
    hash.get_hash()
}

/// Twitch 已失效的 auth_token 摘要集合（Twitch 与 TwitchVideos 共享，有界 LRU 防多失效账号抖动）。
static INVALID_AUTH_TOKENS: OnceLock<RwLock<InvalidAuthTokenSet>> = OnceLock::new();
static TWITCH_COOKIE_NONCE: OnceLock<u64> = OnceLock::new();
static TWITCH_COOKIE_FILE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn invalid_auth_tokens() -> &'static RwLock<InvalidAuthTokenSet> {
    INVALID_AUTH_TOKENS
        .get_or_init(|| RwLock::new(InvalidAuthTokenSet::with_capacity(MAX_INVALID_AUTH_TOKENS)))
}

/// 返回可用的 auth_token：未配置、为空或已被记为失效时返回 None。
fn effective_auth_token(auth_token: Option<&str>) -> Option<String> {
    let auth_token = auth_token.filter(|token| !token.is_empty())?;
    let invalid = invalid_auth_tokens()
        .read()
        .unwrap_or_else(|err| err.into_inner());
    (!invalid.contains(auth_token)).then(|| auth_token.to_string())
}

/// 将 auth_token 记为失效，后续请求跳过；每个失效 token 首次记录时告警。
fn mark_auth_token_invalid(auth_token: &str) {
    if auth_token.is_empty() {
        return;
    }
    let mut invalid = invalid_auth_tokens()
        .write()
        .unwrap_or_else(|err| err.into_inner());
    if invalid.insert(auth_token) {
        warn!("Twitch Cookie已失效请及时更换，后续操作将忽略Twitch Cookie");
    }
}

pub struct TwitchVideos {
    re: Regex,
}

impl Default for TwitchVideos {
    fn default() -> Self {
        Self::new()
    }
}

impl TwitchVideos {
    pub fn new() -> Self {
        Self {
            re: Regex::new(
                r"^https?://(?:(?:www|go|m)\.)?twitch\.tv/(?P<id>[^/?#]+)/(?:videos|profile|clips)(?:[/?#]|$)",
            )
            .unwrap(),
        }
    }
}

#[async_trait]
impl LivePlugin for TwitchVideos {
    fn name(&self) -> &'static str {
        "TwitchVideos"
    }

    fn matches(&self, url: &str) -> bool {
        validate_external_http_url(url).is_ok() && self.re.is_match(url)
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        if !self.matches(&request.url) {
            return Err(LiveError::custom(format!(
                "无效的 Twitch 视频链接: {}",
                request.url
            )));
        }
        TwitchVideosLive::new(request).check_stream().await
    }
}

pub struct Twitch {
    re: Regex,
}

impl Default for Twitch {
    fn default() -> Self {
        Self::new()
    }
}

impl Twitch {
    pub fn new() -> Self {
        Self {
            re: Regex::new(
                r"^https?://(?:(?:www|go|m)\.)?twitch\.tv/(?P<id>[0-9_a-zA-Z]+)/?(?:[?#]|$)",
            )
            .unwrap(),
        }
    }
}

#[async_trait]
impl LivePlugin for Twitch {
    fn name(&self) -> &'static str {
        "Twitch"
    }

    fn matches(&self, url: &str) -> bool {
        validate_external_http_url(url).is_ok() && self.re.is_match(url)
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        TwitchLive::new(request, self.re.clone())
            .check_stream()
            .await
    }

    fn supports_batch_check(&self) -> bool {
        true
    }

    /// 批量检测：一次 GQL 请求最多判定 30 个直播间（对齐 twitch.py:159-184）。
    async fn batch_check(&self, request: BatchCheckRequest) -> LiveResult<Vec<String>> {
        let auth_token = request.credentials.twitch_cookie.clone();
        let mut live_urls = Vec::new();

        for chunk in request.urls.chunks(GQL_BATCH_LIMIT) {
            // 无法解析出频道名的 URL 保留占位，保证响应下标与 chunk 对齐
            let ops: Vec<Value> = chunk
                .iter()
                .map(|url| match self.batch_channel_name(url) {
                    Some(channel_name) => json!({
                        "query": r#"
                            query query($login:String!) {
                                user(login: $login){
                                    stream {
                                      type
                                    }
                                }
                            }
                        "#,
                        "variables": { "login": channel_name }
                    }),
                    None => Value::Null,
                })
                .collect();

            let responses = post_gql_batch(&request.client, auth_token.as_deref(), &ops).await?;

            for (index, url) in chunk.iter().enumerate() {
                let is_live = responses
                    .get(index)
                    .and_then(|resp| resp.data.as_ref())
                    .and_then(|data| data.user.as_ref())
                    .and_then(|user| user.stream.as_ref())
                    .is_some_and(|stream| stream.stream_type.as_deref() == Some("live"));
                if is_live {
                    live_urls.push(url.clone());
                }
            }
        }

        Ok(live_urls)
    }
}

impl Twitch {
    fn batch_channel_name(&self, url: &str) -> Option<String> {
        validate_external_http_url(url).ok()?;
        self.re
            .captures(url)
            .and_then(|caps| caps.name("id"))
            .map(|m| m.as_str().to_lowercase())
    }
}

struct TwitchLive {
    client: Client,
    url: String,
    name: String,
    re: Regex,
    twitch_danmaku: bool,
    twitch_disable_ads: bool,
    twitch_auth_token: Option<String>,
}

impl TwitchLive {
    fn new(request: LiveRequest, re: Regex) -> Self {
        let options = request.options.twitch;
        Self {
            client: request.client,
            url: request.url,
            name: request.name,
            re,
            twitch_danmaku: options.danmaku,
            twitch_disable_ads: options.disable_ads,
            twitch_auth_token: request.credentials.twitch_cookie,
        }
    }

    async fn check_stream(&self) -> LiveResult<LiveStatus> {
        let channel_name = self.channel_name(&self.url)?;
        let gql: GqlResponse = self
            .post_gql(json!({
                "query": r#"
                        query query($channel_name:String!) {
                            user(login: $channel_name){
                                stream {
                                    title
                                    type
                                    previewImageURL(width: 0,height: 0)
                                    playbackAccessToken(
                                        params: {
                                            platform: "web",
                                            playerBackend: "mediaplayer",
                                            playerType: "site"
                                        }
                                    ) {
                                        signature
                                        value
                                    }
                                }
                            }
                        }
                    "#,
                "variables": { "channel_name": channel_name }
            }))
            .await?;

        let user = gql
            .data
            .and_then(|data| data.user)
            .ok_or_else(|| LiveError::custom("获取 Twitch 用户信息失败"))?;
        let Some(stream) = user
            .stream
            .filter(|stream| stream.stream_type.as_deref() == Some("live"))
        else {
            return Ok(LiveStatus::Offline);
        };
        let token = stream
            .playback_access_token
            .ok_or_else(|| LiveError::custom("Twitch playback access token 为空"))?;
        let raw_stream_url = format!(
            "https://usher.ttvnw.net/api/channel/hls/{}.m3u8?{}",
            channel_name,
            serde_urlencoded::to_string([
                ("player", "twitchweb".to_string()),
                ("p", rand::random::<u32>().to_string()),
                ("allow_source", "true".to_string()),
                ("allow_audio_only", "true".to_string()),
                ("allow_spectre", "false".to_string()),
                ("fast_bread", "true".to_string()),
                ("sig", token.signature),
                ("token", token.value),
            ])
            .map_err(|err| LiveError::custom(format!("构造 Twitch HLS 参数失败: {err}")))?
        );

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name: self.name.clone(),
                url: self.url.clone(),
                title: stream.title.unwrap_or_default(),
                date: Utc::now(),
                live_cover_url: stream.preview_image_url.unwrap_or_default(),
                avatar_url: None,
                suffix: media_ext_from_url(&raw_stream_url).unwrap_or_else(|| "m3u8".to_string()),
                raw_stream_url,
                platform: "twitch".to_string(),
                stream_headers: HashMap::new(),
                danmaku: self.danmaku_source(),
                downloader_hint: DownloaderHint::StreamGears,
                runtime_options: Some(RuntimeOptions::Streamlink(StreamlinkOptions {
                    url: Some(self.url.clone()),
                    platform: StreamlinkPlatform::Twitch {
                        disable_ads: self.twitch_disable_ads,
                        auth_token: effective_auth_token(self.twitch_auth_token.as_deref()),
                    },
                })),
            }),
        })
    }

    fn channel_name(&self, url: &str) -> LiveResult<String> {
        validate_external_http_url(url)?;
        self.re
            .captures(url)
            .and_then(|caps| caps.name("id"))
            .map(|m| m.as_str().to_lowercase())
            .ok_or_else(|| LiveError::custom("Twitch 直播间地址错误"))
    }

    async fn post_gql<T: Serialize>(&self, ops: T) -> LiveResult<GqlResponse> {
        let mut auth_token = effective_auth_token(self.twitch_auth_token.as_deref());
        loop {
            let resp = self
                .client
                .post(GQL_URL)
                .headers(gql_headers(auth_token.as_deref())?)
                .json(&ops)
                .timeout(Duration::from_secs(15))
                .send()
                .await
                .map_err(|err| LiveError::custom(format!("请求 Twitch GQL 失败: {err}")))?;
            if !resp.status().is_success() {
                return Err(LiveError::custom(format!(
                    "请求 Twitch GQL 错误: {}",
                    resp.status()
                )));
            }
            let gql: GqlResponse = resp
                .json()
                .await
                .map_err(|err| LiveError::custom(format!("解析 Twitch GQL 失败: {err}")))?;
            if gql.error.as_deref() == Some("Unauthorized") {
                // 带 token 被拒时记为失效并改用匿名请求重试一次
                if let Some(token) = auth_token.take() {
                    mark_auth_token_invalid(&token);
                    continue;
                }
                return Err(LiveError::custom("请求 Twitch GQL 错误: Unauthorized"));
            }
            return Ok(gql);
        }
    }

    fn danmaku_source(&self) -> Option<DanmakuSource> {
        if !self.twitch_danmaku {
            return None;
        }
        Some(DanmakuSource {
            platform: "twitch".to_string(),
            url: self.url.clone(),
            room_id: None,
            cookie: None,
            raw: false,
            detail: false,
            extra: HashMap::new(),
            movie_id: None,
            password: None,
        })
    }
}

struct TwitchVideosLive {
    client: Client,
    url: String,
    name: String,
    twitch_auth_token: Option<String>,
    gql_url: String,
    used_ytdlp: AtomicBool,
}

impl TwitchVideosLive {
    fn new(request: LiveRequest) -> Self {
        Self {
            client: request.client,
            url: request.url,
            name: request.name,
            twitch_auth_token: request.credentials.twitch_cookie,
            gql_url: GQL_URL.to_string(),
            used_ytdlp: AtomicBool::new(false),
        }
    }

    async fn check_stream(&self) -> LiveResult<LiveStatus> {
        validate_external_http_url(&self.url)?;
        let Some(info) = self.extract_info(&self.url, true).await? else {
            return Ok(LiveStatus::Offline);
        };
        let archive_ids = self.archive_ids().await;
        let Some(entry) = self.select_entry(&info, &archive_ids) else {
            return Ok(LiveStatus::Offline);
        };
        let entry = self.resolve_entry(entry).await?;
        let selection = self.selection(&entry)?;
        let raw_stream_url = selection
            .download_url
            .clone()
            .unwrap_or_else(|| selection.webpage_url.clone());
        let download_archive = self.prepare_download_archive_path().await;

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name: self.name.clone(),
                url: self.url.clone(),
                title: selection.title,
                date: Utc::now(),
                live_cover_url: selection.thumbnail.clone(),
                avatar_url: None,
                suffix: "mp4".to_string(),
                raw_stream_url,
                platform: "twitch".to_string(),
                stream_headers: HashMap::new(),
                danmaku: None,
                downloader_hint: if self.used_ytdlp.load(Ordering::Relaxed) {
                    DownloaderHint::YtDlp
                } else {
                    DownloaderHint::NativeVod
                },
                runtime_options: Some(RuntimeOptions::YtDlp(YtDlpOptions {
                    webpage_url: selection.webpage_url,
                    download_url: selection.download_url,
                    backend: super::YtDlpBackend::YtDlp,
                    is_live: false,
                    use_live_cover: false,
                    cover_url: (!selection.thumbnail.is_empty()).then_some(selection.thumbnail),
                    cookies_file: self.auth_cookie_file().await,
                    prefer_vcodec: None,
                    prefer_acodec: None,
                    max_filesize: None,
                    max_height: None,
                    download_archive: Some(download_archive),
                    extra_ytdlp_args: Vec::new(),
                })),
            }),
        })
    }

    /// 全平台统一优先走纯 Rust Twitch GQL 解析视频 / 剪辑列表；
    /// 仅当 URL 不在 GQL 覆盖范围或 GQL 请求失败且当前环境允许外部子进程时，才可选回退 `yt-dlp`。
    async fn extract_info(&self, url: &str, flat: bool) -> LiveResult<Option<Value>> {
        let url = validate_external_http_url(url)?;

        if parse_twitch_videos_url(url).is_some() {
            match self.extract_info_gql(url).await {
                Ok(val) => return Ok(val),
                Err(gql_err) => {
                    if !tools::can_spawn_subprocesses() {
                        return Err(gql_err);
                    }
                    debug!(
                        url,
                        error = %gql_err,
                        "纯 Rust Twitch GQL 视频列表查询失败，尝试回退 yt-dlp"
                    );
                    return match self.extract_info_ytdlp(url, flat).await {
                        Ok(Some(val)) => {
                            self.used_ytdlp.store(true, Ordering::Relaxed);
                            Ok(Some(val))
                        }
                        Ok(None) => Ok(None),
                        Err(_) => Err(gql_err),
                    };
                }
            }
        }

        if !tools::can_spawn_subprocesses() {
            return Ok(None);
        }
        let val = self.extract_info_ytdlp(url, flat).await?;
        if val.is_some() {
            self.used_ytdlp.store(true, Ordering::Relaxed);
        }
        Ok(val)
    }

    async fn extract_info_ytdlp(&self, url: &str, flat: bool) -> LiveResult<Option<Value>> {
        let mut auth_token = effective_auth_token(self.twitch_auth_token.as_deref());
        loop {
            let cookie_file = match auth_token.as_deref() {
                Some(token) => write_cookie_file(token).await,
                None => None,
            };
            let mut command = Self::build_ytdlp_command(url, flat, cookie_file.as_deref())?;

            let output = match command.output().await {
                Ok(output) => output,
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                    ) =>
                {
                    debug!(url, "未检测到可用的 yt-dlp，跳过 Twitch 外部回退");
                    return Ok(None);
                }
                Err(err) => {
                    return Err(LiveError::custom(format!(
                        "运行 yt-dlp 获取 Twitch 视频信息失败: {err}"
                    )));
                }
            };
            if output.status.success() {
                return parse_ytdlp_stdout(&output.stdout);
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("Unauthorized")
                && let Some(token) = auth_token.take()
            {
                // 带 token 被拒时记为失效并改用匿名请求重试一次
                mark_auth_token_invalid(&token);
                continue;
            }
            return Ok(None);
        }
    }

    /// 纯 Rust Twitch GQL 频道视频 / 剪辑列表查询，返回 yt-dlp 兼容的 playlist JSON。
    async fn extract_info_gql(&self, url: &str) -> LiveResult<Option<Value>> {
        let Some((login, tab)) = parse_twitch_videos_url(url) else {
            return Ok(None);
        };

        let body = match &tab {
            TwitchVideosTab::Videos { broadcast_type } => json!({
                "query": r#"
                    query ChannelVideos($login: String!, $first: Int!, $type: BroadcastType) {
                        user(login: $login) {
                            videos(first: $first, type: $type, sort: TIME) {
                                edges {
                                    node {
                                        id
                                        title
                                        createdAt
                                        previewThumbnailURL(width: 640, height: 360)
                                    }
                                }
                            }
                        }
                    }
                "#,
                "variables": {
                    "login": login,
                    "first": 20,
                    "type": broadcast_type,
                }
            }),
            TwitchVideosTab::Clips { period } => json!({
                "query": r#"
                    query ChannelClips($login: String!, $first: Int!, $period: ClipsPeriod!) {
                        user(login: $login) {
                            clips(first: $first, criteria: { period: $period }) {
                                edges {
                                    node {
                                        id
                                        slug
                                        title
                                        url
                                        createdAt
                                        thumbnailURL
                                    }
                                }
                            }
                        }
                    }
                "#,
                "variables": {
                    "login": login,
                    "first": 20,
                    "period": period,
                }
            }),
        };

        let gql = post_gql_value(
            &self.client,
            &self.gql_url,
            self.twitch_auth_token.as_deref(),
            &body,
        )
        .await?;

        let entries = match tab {
            TwitchVideosTab::Videos { .. } => parse_gql_video_entries(&gql),
            TwitchVideosTab::Clips { .. } => parse_gql_clip_entries(&gql, &login),
        };
        if entries.is_empty() {
            return Ok(None);
        }

        Ok(Some(json!({
            "_type": "playlist",
            "entries": entries,
        })))
    }

    fn build_ytdlp_command(
        url: &str,
        flat: bool,
        cookie_file: Option<&Path>,
    ) -> LiveResult<Command> {
        let url = validate_external_http_url(url)?;
        let mut command = tools::command("yt-dlp");
        command
            .stdin(Stdio::null())
            .arg("--dump-single-json")
            .arg("--skip-download")
            .arg("--ignore-errors")
            .arg("--extractor-retries")
            .arg("0")
            .arg("--no-warnings");
        if flat {
            command.arg("--flat-playlist");
        } else {
            command.arg("--no-playlist");
        }
        if let Some(cookie_file) = cookie_file.filter(|path| !path.as_os_str().is_empty()) {
            let mut arg = std::ffi::OsString::from("--cookies=");
            arg.push(cookie_file.as_os_str());
            command.arg(arg);
        }
        command.arg("--").arg(url).kill_on_drop(true);
        Ok(command)
    }

    /// auth_token 可用时生成 Netscape cookie 文件，返回其路径传给 yt-dlp --cookies。
    async fn auth_cookie_file(&self) -> Option<PathBuf> {
        let auth_token = effective_auth_token(self.twitch_auth_token.as_deref())?;
        write_cookie_file(&auth_token).await
    }

    async fn archive_ids(&self) -> HashSet<String> {
        archive::load_archive_ids("twitch", &self.url, &self.name).await
    }

    async fn prepare_download_archive_path(&self) -> PathBuf {
        archive::prepare_download_archive_path("twitch", &self.url, &self.name).await
    }

    fn select_entry<'a>(
        &self,
        value: &'a Value,
        archive_ids: &HashSet<String>,
    ) -> Option<&'a Value> {
        if let Some(entries) = value.get("entries").and_then(Value::as_array) {
            entries.iter().find(|entry| {
                entry
                    .get("id")
                    .and_then(Value::as_str)
                    .is_none_or(|id| !archive_contains(archive_ids, id))
            })
        } else {
            Some(value)
        }
    }

    async fn resolve_entry(&self, entry: &Value) -> LiveResult<Value> {
        let url = match string_field(entry, &["url", "webpage_url"]) {
            Some(url) => validate_external_http_url(&url)?.to_string(),
            None => validate_external_http_url(&self.url)?.to_string(),
        };
        if entry.get("_type").and_then(Value::as_str) == Some("video") {
            return Ok(entry.clone());
        }
        Ok(self
            .extract_info(&url, false)
            .await?
            .unwrap_or_else(|| entry.clone()))
    }

    fn selection(&self, entry: &Value) -> LiveResult<TwitchVideosSelection> {
        let webpage_url = match string_field(entry, &["webpage_url", "original_url", "url"]) {
            Some(url) => validate_external_http_url(&url)?.to_string(),
            None => validate_external_http_url(&self.url)?.to_string(),
        };
        let download_url = Some(webpage_url.clone());
        let title =
            string_field(entry, &["fulltitle", "title"]).unwrap_or_else(|| self.name.clone());
        let thumbnail = entry
            .get("thumbnails")
            .and_then(Value::as_array)
            .and_then(|thumbnails| thumbnails.last())
            .and_then(|thumbnail| thumbnail.get("url"))
            .and_then(Value::as_str)
            .filter(|url| validate_external_http_url(url).is_ok())
            .map(str::to_string)
            .or_else(|| {
                string_field(entry, &["thumbnail"])
                    .filter(|url| validate_external_http_url(url).is_ok())
            })
            .unwrap_or_default();

        Ok(TwitchVideosSelection {
            webpage_url,
            download_url,
            title,
            thumbnail,
        })
    }
}

#[derive(Clone)]
struct TwitchVideosSelection {
    webpage_url: String,
    download_url: Option<String>,
    title: String,
    thumbnail: String,
}

#[derive(Debug, Deserialize)]
struct GqlResponse {
    data: Option<GqlData>,
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GqlData {
    user: Option<UserData>,
}

#[derive(Debug, Deserialize)]
struct UserData {
    stream: Option<StreamData>,
}

#[derive(Debug, Deserialize)]
struct StreamData {
    #[serde(rename = "type")]
    stream_type: Option<String>,
    title: Option<String>,
    #[serde(rename = "previewImageURL")]
    preview_image_url: Option<String>,
    #[serde(rename = "playbackAccessToken")]
    playback_access_token: Option<PlaybackAccessToken>,
}

#[derive(Debug, Deserialize)]
struct PlaybackAccessToken {
    signature: String,
    value: String,
}

fn gql_headers(auth_token: Option<&str>) -> LiveResult<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(
        "Content-Type",
        HeaderValue::from_static("text/plain;charset=UTF-8"),
    );
    headers.insert("Client-ID", HeaderValue::from_static(CLIENT_ID));
    if let Some(auth_token) = auth_token {
        headers.insert(
            "Authorization",
            HeaderValue::from_str(&format!("OAuth {auth_token}"))?,
        );
    }
    Ok(headers)
}

/// 批量 POST GQL 操作数组。带 token 收到 Unauthorized 时记为失效并匿名重试一次
/// （对齐 twitch.py TwitchUtils.__post_gql 的失效处理）。
async fn post_gql_batch(
    client: &Client,
    auth_token: Option<&str>,
    ops: &[Value],
) -> LiveResult<Vec<GqlResponse>> {
    let mut auth_token = effective_auth_token(auth_token);
    loop {
        let resp = client
            .post(GQL_URL)
            .headers(gql_headers(auth_token.as_deref())?)
            .json(&ops)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("请求 Twitch GQL 失败: {err}")))?;
        if !resp.status().is_success() {
            return Err(LiveError::custom(format!(
                "请求 Twitch GQL 错误: {}",
                resp.status()
            )));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|err| LiveError::custom(format!("解析 Twitch GQL 失败: {err}")))?;
        // 鉴权失败时返回的是 {"error": "Unauthorized"} 对象而非数组
        if body.get("error").and_then(Value::as_str) == Some("Unauthorized") {
            if let Some(token) = auth_token.take() {
                mark_auth_token_invalid(&token);
                continue;
            }
            return Err(LiveError::custom("请求 Twitch GQL 错误: Unauthorized"));
        }
        return serde_json::from_value(body)
            .map_err(|err| LiveError::custom(format!("解析 Twitch GQL 批量响应失败: {err}")));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TwitchVideosTab {
    Videos { broadcast_type: Option<&'static str> },
    Clips { period: &'static str },
}

fn parse_twitch_videos_url(raw: &str) -> Option<(String, TwitchVideosTab)> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    let login = segments.first()?.trim().to_ascii_lowercase();
    if login.is_empty()
        || !login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let section = segments.get(1).copied().unwrap_or("videos").to_ascii_lowercase();
    let filter_param = parsed
        .query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case("filter"))
        .map(|(_, v)| v.to_ascii_lowercase());
    let range_param = parsed
        .query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case("range"))
        .map(|(_, v)| v.to_ascii_lowercase());

    if section == "clips" || filter_param.as_deref() == Some("clips") {
        let period = match range_param.as_deref() {
            Some("24hr" | "1d" | "day") => "LAST_DAY",
            Some("30d" | "month") => "LAST_MONTH",
            Some("all") => "ALL_TIME",
            _ => "LAST_WEEK",
        };
        return Some((login, TwitchVideosTab::Clips { period }));
    }

    let broadcast_type = match filter_param.as_deref() {
        Some("archives" | "past_broadcasts") => Some("ARCHIVE"),
        Some("highlights") => Some("HIGHLIGHT"),
        Some("uploads") => Some("UPLOAD"),
        _ => None,
    };
    Some((login, TwitchVideosTab::Videos { broadcast_type }))
}

fn sanitize_twitch_thumbnail(raw: &str) -> Option<String> {
    let replaced = raw
        .trim()
        .replace("%{width}", "640")
        .replace("%{height}", "360")
        .replace("{width}", "640")
        .replace("{height}", "360");
    validate_external_http_url(&replaced)
        .ok()
        .map(|u| u.to_string())
}

fn parse_gql_video_entries(gql: &Value) -> Vec<Value> {
    let Some(edges) = gql.pointer("/data/user/videos/edges").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for edge in edges {
        let Some(node) = edge.get("node") else {
            continue;
        };
        let Some(raw_id) = node.get("id").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        let digits = raw_id.strip_prefix('v').unwrap_or(raw_id);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let canonical_id = format!("v{digits}");
        let webpage_url = format!("https://www.twitch.tv/videos/{digits}");
        let title = node
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let thumbnail = node
            .get("previewThumbnailURL")
            .and_then(Value::as_str)
            .and_then(sanitize_twitch_thumbnail)
            .unwrap_or_default();
        entries.push(json!({
            "_type": "video",
            "id": canonical_id,
            "title": title,
            "url": webpage_url,
            "webpage_url": webpage_url,
            "thumbnail": thumbnail,
        }));
    }
    entries
}

fn parse_gql_clip_entries(gql: &Value, login: &str) -> Vec<Value> {
    let Some(edges) = gql.pointer("/data/user/clips/edges").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for edge in edges {
        let Some(node) = edge.get("node") else {
            continue;
        };
        let Some(slug) = node.get("slug").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if slug.is_empty()
            || !slug
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            continue;
        }
        let webpage_url = node
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| validate_external_http_url(u).is_ok())
            .map(str::to_string)
            .unwrap_or_else(|| format!("https://www.twitch.tv/{login}/clip/{slug}"));
        let title = node
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let thumbnail = node
            .get("thumbnailURL")
            .and_then(Value::as_str)
            .and_then(sanitize_twitch_thumbnail)
            .unwrap_or_default();
        entries.push(json!({
            "_type": "video",
            "id": slug,
            "title": title,
            "url": webpage_url,
            "webpage_url": webpage_url,
            "thumbnail": thumbnail,
        }));
    }
    entries
}

async fn post_gql_value(
    client: &Client,
    gql_url: &str,
    auth_token: Option<&str>,
    body: &Value,
) -> LiveResult<Value> {
    let mut auth_token = effective_auth_token(auth_token);
    loop {
        let resp = client
            .post(gql_url)
            .headers(gql_headers(auth_token.as_deref())?)
            .json(body)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("请求 Twitch GQL 失败: {}", err.without_url())))?;
        if !resp.status().is_success() {
            return Err(LiveError::custom(format!(
                "请求 Twitch GQL 错误: {}",
                resp.status()
            )));
        }
        let payload: Value = resp
            .json()
            .await
            .map_err(|err| LiveError::custom(format!("解析 Twitch GQL 失败: {}", err.without_url())))?;
        if payload.get("error").and_then(Value::as_str) == Some("Unauthorized") {
            if let Some(token) = auth_token.take() {
                mark_auth_token_invalid(&token);
                continue;
            }
            return Err(LiveError::custom("请求 Twitch GQL 错误: Unauthorized"));
        }
        return Ok(payload);
    }
}

fn parse_ytdlp_stdout(stdout: &[u8]) -> LiveResult<Option<Value>> {
    parse_ytdlp_stdout_with_label(stdout, "解析 Twitch 视频信息失败")
}

/// 判断条目 id 是否已归档。yt-dlp 新版对 Twitch VOD 记录的归档 id 为 `v<数字>`
/// （flat 条目 id 同为 `v<数字>`），旧版本归档为纯数字，两种形式都视为已归档。
fn archive_contains(archive_ids: &HashSet<String>, id: &str) -> bool {
    if archive_ids.contains(id) {
        return true;
    }
    if let Some(stripped) = id.strip_prefix('v') {
        !stripped.is_empty()
            && stripped.bytes().all(|byte| byte.is_ascii_digit())
            && archive_ids.contains(stripped)
    } else {
        !id.is_empty()
            && id.bytes().all(|byte| byte.is_ascii_digit())
            && archive_ids.contains(&format!("v{id}"))
    }
}

/// 生成 Netscape 格式 cookie 文件内容（域 .twitch.tv，键 auth-token），
/// 与 Python 版传给 yt-dlp cookiefile 的内容一致。
fn netscape_cookie_file_content(auth_token: &str) -> String {
    format!(
        "# Netscape HTTP Cookie File\n.twitch.tv\tTRUE\t/\tFALSE\t0\tauth-token\t{auth_token}\n"
    )
}

/// cookie 文件放系统临时目录，路径由 token 哈希决定：
/// 同一 token 复用同一路径，token 变化自然写入新文件。
fn cookie_file_path(auth_token: &str) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    auth_token.hash(&mut hasher);
    let nonce = TWITCH_COOKIE_NONCE.get_or_init(rand::random::<u64>);
    std::env::temp_dir().join(format!(
        "biliup-twitch-cookies-{}-{nonce:016x}-{:016x}.txt",
        std::process::id(),
        hasher.finish()
    ))
}

/// 将 auth_token 写入 Netscape cookie 文件并返回路径；内容未变化时不重写。
/// 写入失败仅告警并返回 None（降级为匿名请求）。
async fn write_cookie_file(auth_token: &str) -> Option<PathBuf> {
    let _guard = TWITCH_COOKIE_FILE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .await;
    let path = cookie_file_path(auth_token);
    let content = netscape_cookie_file_content(auth_token);

    match fs::symlink_metadata(&path).await {
        Ok(metadata) => {
            if !metadata.file_type().is_file() {
                warn!("Twitch cookie 临时路径不是普通文件，拒绝使用");
                return None;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if metadata.permissions().mode() & 0o077 != 0 {
                    warn!("Twitch cookie 临时文件权限过宽，拒绝使用");
                    return None;
                }
            }
            if fs::read_to_string(&path).await.ok().as_deref() == Some(content.as_str()) {
                return Some(path);
            }
            warn!("Twitch cookie 临时路径已存在但内容不匹配，拒绝覆盖");
            return None;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            warn!("无法检查 Twitch cookie 临时文件: {error}");
            return None;
        }
    }

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
    }
    let mut file = match options.open(&path).await {
        Ok(file) => file,
        Err(error) => {
            warn!("无法安全创建 Twitch cookie 临时文件: {error}");
            return None;
        }
    };
    let result = match file.write_all(content.as_bytes()).await {
        Ok(()) => file.sync_all().await,
        Err(error) => Err(error),
    };
    if let Err(error) = result {
        let _ = fs::remove_file(&path).await;
        warn!("写入 Twitch cookie 临时文件失败: {error}");
        return None;
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::archive::{
        archive_read_paths, ensure_archive_path_writable, read_archive_ids_from_paths,
        resolve_scoped_archive_path,
    };
    use super::*;

    #[test]
    fn netscape_cookie_file_content_matches_python_format() {
        assert_eq!(
            netscape_cookie_file_content("abc123"),
            "# Netscape HTTP Cookie File\n.twitch.tv\tTRUE\t/\tFALSE\t0\tauth-token\tabc123\n"
        );
    }

    #[test]
    fn cookie_file_path_is_stable_per_token() {
        assert_eq!(cookie_file_path("token-a"), cookie_file_path("token-a"));
        assert_ne!(cookie_file_path("token-a"), cookie_file_path("token-b"));
        assert!(cookie_file_path("token-a").starts_with(std::env::temp_dir()));
    }

    #[test]
    fn archive_contains_matches_both_id_forms() {
        let archive_ids: HashSet<String> = ["v111", "222", "SomeClipSlug"]
            .into_iter()
            .map(str::to_string)
            .collect();
        // 完全一致
        assert!(archive_contains(&archive_ids, "v111"));
        assert!(archive_contains(&archive_ids, "222"));
        assert!(archive_contains(&archive_ids, "SomeClipSlug"));
        // v 前缀与纯数字互认
        assert!(archive_contains(&archive_ids, "111"));
        assert!(archive_contains(&archive_ids, "v222"));
        // 未归档
        assert!(!archive_contains(&archive_ids, "v333"));
        assert!(!archive_contains(&archive_ids, "333"));
        // 非数字 id 不做前缀换算
        assert!(!archive_contains(&archive_ids, "omeClipSlug"));
        assert!(!archive_contains(&archive_ids, "v"));
        assert!(!archive_contains(&archive_ids, ""));
    }

    #[test]
    fn write_cookie_file_writes_and_reuses_path() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let token = "unit-test-token";
            let path = write_cookie_file(token)
                .await
                .expect("写入 cookie 文件失败");
            assert_eq!(
                fs::read_to_string(&path).await.unwrap(),
                netscape_cookie_file_content(token)
            );
            // 复用同一路径
            assert_eq!(write_cookie_file(token).await.as_deref(), Some(&*path));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(&path).await.unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
            let _ = fs::remove_file(&path).await;
        });
    }

    #[test]
    fn invalid_auth_token_is_remembered_and_skipped() {
        // 共用全局状态，串行放在同一个测试内
        assert_eq!(effective_auth_token(None), None);
        assert_eq!(effective_auth_token(Some("")), None);
        assert_eq!(
            effective_auth_token(Some("token-x")),
            Some("token-x".to_string())
        );
        mark_auth_token_invalid("token-x");
        assert_eq!(effective_auth_token(Some("token-x")), None);
        // 更换 token 后恢复可用
        assert_eq!(
            effective_auth_token(Some("token-y")),
            Some("token-y".to_string())
        );
        // 第二个 token 也失效时，两个失效 token 均保持失效状态，绝不互相覆盖抖动
        mark_auth_token_invalid("token-y");
        assert_eq!(effective_auth_token(Some("token-x")), None);
        assert_eq!(effective_auth_token(Some("token-y")), None);
        assert_eq!(
            effective_auth_token(Some("token-z")),
            Some("token-z".to_string())
        );
    }

    #[test]
    fn bounded_invalid_token_set_evicts_lru_without_oscillation() {
        let mut set = InvalidAuthTokenSet::with_capacity(2);
        assert!(set.insert("expired-a"));
        assert!(set.insert("expired-b"));
        // 重复标记返回 false（避免重复刷屏告警），同时更新近用顺序
        assert!(!set.insert("expired-a"));
        assert!(set.contains("expired-a"));
        assert!(set.contains("expired-b"));

        // 超出上限时淘汰最久未使用的 expired-b，保留刚访问过的 expired-a 与新加入的 expired-c
        assert!(set.insert("expired-c"));
        assert!(set.contains("expired-a"));
        assert!(set.contains("expired-c"));
        assert!(!set.contains("expired-b"));
    }

    #[test]
    fn twitch_url_regexes_are_start_anchored() {
        let live = Twitch::new();
        let videos = TwitchVideos::new();

        assert!(live.matches("https://www.twitch.tv/shroud"));
        assert!(live.matches("https://www.twitch.tv/shroud/"));
        assert!(live.matches("https://m.twitch.tv/shroud?sr=a"));
        assert!(live.matches("https://go.twitch.tv/shroud/?foo=1#chat"));
        assert!(!live.matches("https://www.twitch.tv/shroud/videos"));
        assert!(!live.matches("https://www.twitch.tv/shroud/clips"));
        assert!(!live.matches("https://www.twitch.tv/shroud/profile"));
        assert!(!live.matches("https://example.com/?u=https://www.twitch.tv/shroud"));

        assert!(videos.matches("https://www.twitch.tv/shroud/videos"));
        assert!(videos.matches("https://www.twitch.tv/shroud/profile/"));
        assert!(videos.matches("https://www.twitch.tv/shroud/clips?filter=clips"));
        assert!(!videos.matches("https://example.com/?u=https://www.twitch.tv/shroud/videos"));
    }

    #[tokio::test]
    async fn scoped_archive_paths_isolate_channels_and_preserve_legacy_archive() {
        let temp = tempfile::tempdir().unwrap();
        let archive_dir = temp.path().join("archives");
        let legacy = temp.path().join("legacy_archive.txt");
        fs::write(&legacy, "twitch v10001\n# comment\n")
            .await
            .unwrap();

        let ch_a = resolve_scoped_archive_path(
            "twitch",
            "https://www.twitch.tv/alice/videos",
            "alice",
            None,
            Some(&archive_dir),
        );
        let ch_b = resolve_scoped_archive_path(
            "twitch",
            "https://www.twitch.tv/bob/videos",
            "bob",
            None,
            Some(&archive_dir),
        );
        assert_ne!(ch_a, ch_b);
        assert_eq!(
            ch_a,
            resolve_scoped_archive_path(
                "twitch",
                "https://WWW.TWITCH.TV/alice/videos/",
                "alice",
                None,
                Some(&archive_dir),
            )
        );

        let writable_a = ensure_archive_path_writable(
            ch_a.clone(),
            "twitch",
            "https://www.twitch.tv/alice/videos",
            "alice",
        )
        .await;
        assert_eq!(writable_a, ch_a);
        fs::write(&writable_a, "twitch v20002\n").await.unwrap();

        let paths_a = archive_read_paths(
            "twitch",
            "https://www.twitch.tv/alice/videos",
            "alice",
            None,
            Some(&archive_dir),
            Some(&legacy),
        );
        let ids_a = read_archive_ids_from_paths(&paths_a).await;
        assert!(archive_contains(&ids_a, "10001"));
        assert!(archive_contains(&ids_a, "v20002"));

        let paths_b = archive_read_paths(
            "twitch",
            "https://www.twitch.tv/bob/videos",
            "bob",
            None,
            Some(&archive_dir),
            Some(&legacy),
        );
        let ids_b = read_archive_ids_from_paths(&paths_b).await;
        assert!(archive_contains(&ids_b, "10001"));
        assert!(!archive_contains(&ids_b, "v20002"));
    }

    #[tokio::test]
    async fn matches_and_rejects_malicious_twitch_urls() {
        use crate::downloader::live::{LiveCredentials, LiveOptions};

        let twitch = Twitch::new();
        let twitch_videos = TwitchVideos::new();

        assert!(twitch.matches("https://www.twitch.tv/shroud"));
        assert!(twitch.matches("https://m.twitch.tv/shroud?sr=a"));
        assert!(twitch_videos.matches("https://www.twitch.tv/shroud/videos"));
        assert!(twitch_videos.matches("https://www.twitch.tv/shroud/clips?range=7d"));
        assert_eq!(
            twitch.batch_channel_name("https://www.twitch.tv/Shroud"),
            Some("shroud".to_string())
        );

        for malicious in [
            "--exec=id https://www.twitch.tv/shroud/videos",
            "--exec=id https://www.twitch.tv/shroud",
            "--exec=id https://example.com",
            "-o /tmp/pwn https://www.twitch.tv/shroud",
            "https://evil.example/?u=https://www.twitch.tv/shroud/videos",
            "https://www.twitch.tv/shroud/videos --exec=id",
            "https://www.twitch.tv/shroud\n--exec=id",
            "file:///etc/passwd",
        ] {
            assert!(
                !twitch.matches(malicious),
                "Twitch::matches must reject {malicious:?}"
            );
            assert!(
                !twitch_videos.matches(malicious),
                "TwitchVideos::matches must reject {malicious:?}"
            );
            assert_eq!(twitch.batch_channel_name(malicious), None);

            let req = LiveRequest {
                client: crate::http_client(),
                url: malicious.to_string(),
                name: "test".to_string(),
                options: LiveOptions::default(),
                credentials: LiveCredentials::default(),
            };
            assert!(twitch.check_stream(req.clone()).await.is_err());
            assert!(twitch_videos.check_stream(req).await.is_err());
        }
    }

    #[tokio::test]
    async fn rejects_malicious_playlist_entry_and_selection_urls() {
        use crate::downloader::live::{LiveCredentials, LiveOptions};

        let live = TwitchVideosLive::new(LiveRequest {
            client: crate::http_client(),
            url: "https://www.twitch.tv/shroud/videos".to_string(),
            name: "shroud".to_string(),
            options: LiveOptions::default(),
            credentials: LiveCredentials::default(),
        });

        for bad_entry in [
            json!({"_type": "url", "id": "v1", "url": "--exec=calc"}),
            json!({"_type": "url", "id": "v2", "webpage_url": "file:///etc/passwd"}),
            json!({"_type": "url", "id": "v3", "url": "--exec=id https://example.com"}),
            json!({"_type": "video", "id": "v4", "webpage_url": "-o/tmp/pwn"}),
        ] {
            assert!(
                live.resolve_entry(&bad_entry).await.is_err(),
                "resolve_entry must reject {bad_entry}"
            );
            assert!(
                live.selection(&bad_entry).is_err(),
                "selection must reject {bad_entry}"
            );
        }
    }

    #[test]
    fn ytdlp_command_places_double_dash_before_url_and_binds_cookie_flag() {
        let url = "https://www.twitch.tv/shroud/videos";
        let cookie = Path::new("--exec=calc");

        for (flat, expected_flag) in [(true, "--flat-playlist"), (false, "--no-playlist")] {
            let cmd = TwitchVideosLive::build_ytdlp_command(url, flat, Some(cookie)).unwrap();
            let args: Vec<String> = cmd
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let dash_pos = args.iter().position(|arg| arg == "--").unwrap();
            assert_eq!(&args[dash_pos..], &["--", url]);
            assert!(args[..dash_pos].iter().any(|arg| arg == expected_flag));
            assert!(
                args[..dash_pos]
                    .iter()
                    .any(|arg| arg == "--cookies=--exec=calc")
            );
        }

        for invalid in ["--exec=id https://example.com", "-v", "file:///etc/passwd"] {
            assert!(TwitchVideosLive::build_ytdlp_command(invalid, true, None).is_err());
            assert!(TwitchVideosLive::build_ytdlp_command(invalid, false, None).is_err());
        }
    }

    #[tokio::test]
    async fn twitch_videos_gql_lists_vods_and_clips_and_retries_after_unauthorized() {
        use axum::http::HeaderMap as AxumHeaderMap;
        use axum::routing::post;
        use axum::{Json, Router};
        use crate::downloader::live::{LiveCredentials, LiveOptions};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let gql_endpoint = format!("http://{addr}/gql");

        let app = Router::new().route(
            "/gql",
            post(|headers: AxumHeaderMap, raw_body: String| async move {
                let body: Value = serde_json::from_str(&raw_body).unwrap_or(Value::Null);
                if headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    == Some("OAuth bad-gql-token-test")
                {
                    return Json(json!({"error": "Unauthorized"}));
                }
                let query = body["query"].as_str().unwrap_or("");
                if query.contains("ChannelClips") {
                    Json(json!({
                        "data": {
                            "user": {
                                "clips": {
                                    "edges": [
                                        {
                                            "node": {
                                                "id": "1",
                                                "slug": "ArchivedClipSlug",
                                                "title": "Old Clip",
                                                "url": "https://clips.twitch.tv/ArchivedClipSlug",
                                                "thumbnailURL": "https://clips-media-assets2.twitch.tv/old.jpg"
                                            }
                                        },
                                        {
                                            "node": {
                                                "id": "2",
                                                "slug": "FreshClipSlug",
                                                "title": "Fresh Clip",
                                                "url": "https://clips.twitch.tv/FreshClipSlug",
                                                "thumbnailURL": "https://clips-media-assets2.twitch.tv/fresh.jpg"
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }))
                } else {
                    Json(json!({
                        "data": {
                            "user": {
                                "videos": {
                                    "edges": [
                                        {
                                            "node": {
                                                "id": "1110001",
                                                "title": "Archived VOD",
                                                "previewThumbnailURL": "https://static-cdn.jtvnw.net/cf_vods/111.jpg"
                                            }
                                        },
                                        {
                                            "node": {
                                                "id": "2220002",
                                                "title": "Fresh VOD",
                                                "previewThumbnailURL": "https://static-cdn.jtvnw.net/cf_vods/222.jpg"
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // 1. VODs endpoint retries anonymously after Unauthorized and skips archived v1110001.
        let mut vods = TwitchVideosLive::new(LiveRequest {
            client: crate::http_client(),
            url: "https://www.twitch.tv/shroud/videos?filter=archives".to_string(),
            name: "shroud".to_string(),
            options: LiveOptions::default(),
            credentials: LiveCredentials {
                twitch_cookie: Some("bad-gql-token-test".to_string()),
                ..Default::default()
            },
        });
        vods.gql_url = gql_endpoint.clone();

        let info = vods.extract_info(&vods.url, true).await.unwrap().unwrap();
        assert!(!vods.used_ytdlp.load(Ordering::Relaxed));
        let archive: HashSet<String> = ["v1110001".to_string()].into();
        let selected = vods.select_entry(&info, &archive).unwrap();
        let resolved = vods.resolve_entry(selected).await.unwrap();
        let selection = vods.selection(&resolved).unwrap();
        assert_eq!(resolved["id"], "v2220002");
        assert_eq!(selection.webpage_url, "https://www.twitch.tv/videos/2220002");
        assert_eq!(selection.title, "Fresh VOD");

        // 2. Clips endpoint filters ArchivedClipSlug and selects FreshClipSlug.
        let mut clips = TwitchVideosLive::new(LiveRequest {
            client: crate::http_client(),
            url: "https://www.twitch.tv/shroud/clips?range=7d".to_string(),
            name: "shroud".to_string(),
            options: LiveOptions::default(),
            credentials: LiveCredentials::default(),
        });
        clips.gql_url = gql_endpoint;

        let clip_info = clips.extract_info(&clips.url, true).await.unwrap().unwrap();
        assert!(!clips.used_ytdlp.load(Ordering::Relaxed));
        let clip_archive: HashSet<String> = ["ArchivedClipSlug".to_string()].into();
        let clip_selected = clips.select_entry(&clip_info, &clip_archive).unwrap();
        let clip_sel = clips.selection(clip_selected).unwrap();
        assert_eq!(clip_selected["id"], "FreshClipSlug");
        assert_eq!(clip_sel.webpage_url, "https://clips.twitch.tv/FreshClipSlug");
        assert_eq!(clip_sel.title, "Fresh Clip");

        server.abort();
    }
}
