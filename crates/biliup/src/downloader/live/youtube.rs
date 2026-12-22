use super::archive;
use super::{
    DanmakuSource, DownloaderHint, LiveError, LivePlugin, LiveRequest, LiveResult, LiveStatus,
    LiveStream, RuntimeOptions, YtDlpBackend, YtDlpOptions, media_ext_from_url,
    parse_ytdlp_stdout as parse_ytdlp_stdout_with_label, string_field, validate_external_http_url,
};
use crate::downloader::youtube_native::{
    self, DEFAULT_YOUTUBE_BASE, NativeExtractOptions,
};
use crate::tools;
use async_trait::async_trait;
use chrono::Utc;
use quick_xml::Reader;
use quick_xml::events::Event;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use tokio::fs;
use tokio::process::Command;
use tracing::debug;

pub struct Youtube {
    re: Regex,
}

impl Default for Youtube {
    fn default() -> Self {
        Self::new()
    }
}

impl Youtube {
    pub fn new() -> Self {
        Self {
            re: Regex::new(r"^https?://(?:(?:(?:www|m)\.)?youtube\.com|youtu\.be)/").unwrap(),
        }
    }
}

#[async_trait]
impl LivePlugin for Youtube {
    fn name(&self) -> &'static str {
        "Youtube"
    }

    fn matches(&self, url: &str) -> bool {
        validate_external_http_url(url).is_ok() && self.re.is_match(url)
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        YoutubeLive::new(request).check_stream().await
    }
}

struct YoutubeLive {
    url: String,
    name: String,
    client: reqwest::Client,
    cookie_file: Option<std::path::PathBuf>,
    live_url: bool,
    enable_download_live: bool,
    enable_download_playback: bool,
    after_date: Option<String>,
    before_date: Option<String>,
    prefer_vcodec: Option<String>,
    prefer_acodec: Option<String>,
    max_resolution: Option<u32>,
    max_videosize: Option<String>,
    youtube_danmaku: bool,
    proxy: Option<String>,
    /// Optional API base override for offline unit tests (defaults to `https://www.youtube.com`).
    native_api_base: String,
    /// Set when the optional `yt-dlp` fallback resolved an entry after native extraction failed.
    used_ytdlp: AtomicBool,
}

#[derive(Clone)]
struct YoutubeSelection {
    webpage_url: String,
    download_url: Option<String>,
    title: String,
    thumbnail: String,
    stream_url: Option<String>,
    is_live: bool,
}

/// 从 RSS XML 解析出的单条视频条目。
#[derive(Default, Debug, Clone)]
struct RssEntry {
    id: String,
    title: String,
    webpage_url: String,
    thumbnail: String,
    /// `YYYYMMDD` 格式，解析失败时为空字符串。
    upload_date: String,
}

/// 条目筛选结果，对齐 Python `loop_entries` 的 dict / None / 'stop' 三态。
#[derive(Debug, PartialEq)]
enum EntryDecision {
    /// 命中待下载条目
    Select(Value),
    /// 跳过当前条目，继续扫描
    Skip,
    /// 条目早于 after_date，列表按时间倒序，无需继续扫描当前列表
    Stop,
}

impl YoutubeLive {
    fn new(request: LiveRequest) -> Self {
        let options = request.options.youtube;
        let live_url = is_youtube_live_url(&request.url);
        Self {
            url: request.url,
            name: request.name,
            client: request.client,
            cookie_file: request.credentials.youtube_cookie,
            live_url,
            enable_download_live: options.enable_download_live,
            enable_download_playback: options.enable_download_playback,
            after_date: options.after_date,
            before_date: options.before_date,
            prefer_vcodec: options.prefer_vcodec,
            prefer_acodec: options.prefer_acodec,
            max_resolution: options.max_resolution,
            max_videosize: options.max_videosize,
            youtube_danmaku: options.danmaku,
            proxy: options.proxy,
            native_api_base: DEFAULT_YOUTUBE_BASE.to_string(),
            used_ytdlp: AtomicBool::new(false),
        }
    }

    async fn check_stream(&self) -> LiveResult<LiveStatus> {
        validate_external_http_url(&self.url)?;
        // RSS 订阅链接走原生 XML 解析（对齐 Python youtube.py 的 _fetch_rss_video_ids），
        // 其余 URL（普通视频 / 频道 / 播放列表 / 搜索结果）走 yt-dlp --flat-playlist 轻量枚举。
        let info = if is_rss_url(&self.url) {
            self.fetch_rss_entries().await?
        } else {
            self.extract_info(&self.url, true).await?
        };

        let Some(info) = info else {
            return Ok(LiveStatus::Offline);
        };
        let archive_ids = self.archive_ids().await;
        let entry = match self
            .select_entry(&info, &archive_ids, &|entry| self.resolve_entry(entry))
            .await?
        {
            EntryDecision::Select(entry) => entry,
            EntryDecision::Skip | EntryDecision::Stop => return Ok(LiveStatus::Offline),
        };
        let selection = self.selection(&entry)?;
        if selection.is_live && selection.stream_url.is_none() {
            return Ok(LiveStatus::Offline);
        }

        let raw_stream_url = selection
            .stream_url
            .clone()
            .unwrap_or_else(|| selection.webpage_url.clone());
        let suffix = if selection.is_live {
            media_ext_from_url(&raw_stream_url).unwrap_or_else(|| {
                if raw_stream_url.contains("/hls_") || raw_stream_url.contains("m3u8") {
                    "m3u8".to_string()
                } else {
                    "flv".to_string()
                }
            })
        } else {
            "mp4".to_string()
        };
        let download_archive = self.prepare_download_archive_path().await;

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name: self.name.clone(),
                url: self.url.clone(),
                title: selection.title.clone(),
                date: Utc::now(),
                live_cover_url: selection.thumbnail.clone(),
                avatar_url: None,
                raw_stream_url,
                platform: "youtube".to_string(),
                stream_headers: HashMap::new(),
                suffix,
                danmaku: self.danmaku_source(&selection),
                downloader_hint: if selection.is_live {
                    DownloaderHint::StreamGears
                } else if self.used_ytdlp.load(Ordering::Relaxed) {
                    DownloaderHint::YtDlp
                } else {
                    DownloaderHint::NativeVod
                },
                runtime_options: Some(RuntimeOptions::YtDlp(YtDlpOptions {
                    webpage_url: selection.webpage_url,
                    download_url: selection.download_url,
                    backend: YtDlpBackend::YtDlp,
                    is_live: selection.is_live,
                    use_live_cover: false,
                    cover_url: (!selection.thumbnail.is_empty()).then_some(selection.thumbnail),
                    cookies_file: self.cookie_file.clone(),
                    prefer_vcodec: self.prefer_vcodec.clone(),
                    prefer_acodec: self.prefer_acodec.clone(),
                    max_filesize: self.max_videosize.clone(),
                    max_height: self.max_resolution,
                    // 直播完成后 yt-dlp 也会写入独立归档（对齐 youtube.py:312），
                    // 避免直播结束后同一视频被当作回放重复下载，同时隔离多频道并发读写
                    download_archive: Some(download_archive),
                    extra_ytdlp_args: Vec::new(),
                })),
            }),
        })
    }

    // ---------- 原生纯 Rust（主链路）+ 可选 yt-dlp 回退 ----------

    async fn extract_info(&self, url: &str, flat: bool) -> LiveResult<Option<Value>> {
        match self.extract_info_native(url, flat).await {
            Ok(val) => Ok(val),
            Err(native_err) => {
                if !tools::can_spawn_subprocesses() {
                    return Err(native_err);
                }
                debug!(
                    url,
                    error = %native_err,
                    "内置纯 Rust YouTube 解析失败，尝试回退 yt-dlp"
                );
                match self.extract_info_ytdlp(url, flat).await {
                    Ok(Some(val)) => {
                        self.used_ytdlp.store(true, Ordering::Relaxed);
                        Ok(Some(val))
                    }
                    Ok(None) => Ok(None),
                    Err(_) => Err(native_err),
                }
            }
        }
    }

    async fn extract_info_ytdlp(&self, url: &str, flat: bool) -> LiveResult<Option<Value>> {
        let mut command = self.build_ytdlp_command(url, flat)?;
        let output = match command.output().await {
            Ok(output) => output,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                debug!(url, "未检测到可用的 yt-dlp，跳过外部回退");
                return Ok(None);
            }
            Err(err) => {
                return Err(LiveError::custom(format!(
                    "运行 yt-dlp 失败，请确认已安装并在 PATH 中: {err}"
                )));
            }
        };

        if !output.status.success() {
            return Ok(None);
        }

        parse_ytdlp_stdout(&output.stdout)
    }

    async fn extract_info_native(&self, url: &str, flat: bool) -> LiveResult<Option<Value>> {
        let cookie_header = match self.cookie_file.as_deref() {
            Some(path) => youtube_native::load_youtube_cookie_header(path).await,
            None => None,
        };
        #[cfg(test)]
        let allow_api_base_cookie_host = self.native_api_base != DEFAULT_YOUTUBE_BASE;
        #[cfg(not(test))]
        let allow_api_base_cookie_host = false;

        let opts = NativeExtractOptions {
            api_base: &self.native_api_base,
            cookie: cookie_header.as_deref(),
            proxy: self.proxy.as_deref(),
            enable_download_live: self.enable_download_live,
            prefer_vcodec: self.prefer_vcodec.as_deref(),
            max_resolution: self.max_resolution,
            need_upload_date: self.after_date.is_some() || self.before_date.is_some(),
            allow_api_base_cookie_host,
        };
        youtube_native::extract_live_or_playlist_info(&self.client, url, flat, &opts).await
    }

    fn build_ytdlp_command(&self, url: &str, flat: bool) -> LiveResult<Command> {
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
            // 列表页只做轻量枚举，不逐条完整解析；对单视频 URL 无影响
            command.arg("--flat-playlist");
        }

        if let Some(cookie_file) = self
            .cookie_file
            .as_ref()
            .filter(|path| !path.as_os_str().is_empty())
        {
            let mut arg = std::ffi::OsString::from("--cookies=");
            arg.push(cookie_file.as_os_str());
            command.arg(arg);
        }

        command.arg("--").arg(url);
        Ok(command)
    }

    async fn archive_ids(&self) -> HashSet<String> {
        archive::load_archive_ids("youtube", &self.url, &self.name).await
    }

    async fn prepare_download_archive_path(&self) -> PathBuf {
        archive::prepare_download_archive_path("youtube", &self.url, &self.name).await
    }

    // ---------- RSS 原生解析 ----------

    /// 请求 YouTube RSS XML 并解析为 yt-dlp 兼容的播放列表 Value。
    /// 兼容四类 RSS：
    /// - `channel_id=UCxxx`        全内容频道
    /// - `playlist_id=UULFxxx`     纯长视频
    /// - `playlist_id=UUSHxxx`     仅 Shorts
    /// - `playlist_id=UULVxxx`     仅直播回放
    async fn fetch_rss_entries(&self) -> LiveResult<Option<Value>> {
        validate_external_http_url(&self.url)?;
        // RSS 是公开接口；cookie 文件仅交给 yt-dlp 按域名规则使用。
        let req = self
            .client
            .get(&self.url)
            .header("User-Agent", YOUTUBE_UA)
            .timeout(std::time::Duration::from_secs(15));

        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(%e, url = %self.url, "YouTube RSS 请求失败");
                return Ok(None);
            }
        };
        if !resp.status().is_success() {
            tracing::warn!(status = %resp.status(), url = %self.url, "YouTube RSS HTTP 错误");
            return Ok(None);
        }

        let xml = match resp.text().await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(%e, "YouTube RSS 响应读取失败");
                return Ok(None);
            }
        };

        let entries = match parse_rss_xml(&xml) {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(%e, "YouTube RSS XML 解析失败");
                return Ok(None);
            }
        };

        if entries.is_empty() {
            tracing::debug!(url = %self.url, "YouTube RSS 无视频条目");
            return Ok(None);
        }

        let live_status = infer_live_status_from_url(&self.url);
        let json_entries: Vec<Value> = entries
            .iter()
            .map(|e| rss_entry_to_value(e, live_status))
            .collect();

        Ok(Some(serde_json::json!({
            "_type": "playlist",
            "entries": json_entries,
        })))
    }

    // ---------- 条目筛选 ----------

    /// 递归扫描播放列表，返回首个命中的条目（对齐 Python loop_entries）。
    /// Stop 只终止当前列表的扫描，向上层表现为未命中。
    fn select_entry<'a, F, Fut>(
        &'a self,
        value: &'a Value,
        archive_ids: &'a HashSet<String>,
        resolve: &'a F,
    ) -> Pin<Box<dyn Future<Output = LiveResult<EntryDecision>> + Send + 'a>>
    where
        F: Fn(Value) -> Fut + Sync,
        Fut: Future<Output = LiveResult<Option<Value>>> + Send + 'a,
    {
        Box::pin(async move {
            let Some(object) = value.as_object() else {
                return Ok(EntryDecision::Skip);
            };

            if object.get("_type").and_then(Value::as_str) == Some("playlist") {
                let entries = object.get("entries").and_then(Value::as_array);
                for entry in entries.into_iter().flatten() {
                    match self.select_entry(entry, archive_ids, resolve).await? {
                        selected @ EntryDecision::Select(_) => return Ok(selected),
                        EntryDecision::Stop => return Ok(EntryDecision::Skip),
                        EntryDecision::Skip => {}
                    }
                }
                return Ok(EntryDecision::Skip);
            }

            match self.evaluate_entry(value, object, archive_ids).await? {
                EntryDecision::Select(entry) => {
                    let Some(entry) = resolve(entry).await? else {
                        return Ok(EntryDecision::Skip);
                    };
                    // RSS / flat 条目补全后可能变成预告、直播或回放，需重新筛选。
                    if entry
                        .as_object()
                        .is_some_and(|object| self.entry_allowed(object, archive_ids))
                    {
                        Ok(EntryDecision::Select(entry))
                    } else {
                        Ok(EntryDecision::Skip)
                    }
                }
                decision => Ok(decision),
            }
        })
    }

    async fn evaluate_entry(
        &self,
        value: &Value,
        object: &Map<String, Value>,
        archive_ids: &HashSet<String>,
    ) -> LiveResult<EntryDecision> {
        if !self.entry_allowed(object, archive_ids) {
            return Ok(EntryDecision::Skip);
        }

        // 未配置日期范围时无需 upload_date，直接命中
        if self.after_date.is_none() && self.before_date.is_none() {
            return Ok(EntryDecision::Select(value.clone()));
        }

        // flat 条目缺少 upload_date 时单条完整提取后再判定（对齐 youtube.py:259-272）
        let mut candidate = value.clone();
        if candidate
            .get("upload_date")
            .and_then(Value::as_str)
            .is_none()
            && let Some(url) = string_field(&candidate, &["webpage_url", "url"])
        {
            let url = validate_external_http_url(&url)?;
            if let Some(resolved) = self.extract_info(url, true).await? {
                candidate = resolved;
            }
        }

        let Some(upload_date) = candidate
            .get("upload_date")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            // 时间必然存在，补全后仍缺失说明条目异常，暂时跳过（对齐 youtube.py:268-270）
            return Ok(EntryDecision::Skip);
        };

        Ok(self.date_decision(candidate, &upload_date))
    }

    fn entry_allowed(&self, object: &Map<String, Value>, archive_ids: &HashSet<String>) -> bool {
        let live_status = object.get("live_status").and_then(Value::as_str);
        if !self.live_status_allowed(live_status) {
            return false;
        }

        // 已在 archive 中的条目视为已下载；直播中的条目例外（对齐 youtube.py:253-257）
        if live_status != Some("is_live")
            && let Some(id) = object.get("id").and_then(Value::as_str)
            && archive_ids.contains(id)
        {
            return false;
        }

        true
    }

    /// live_status 准入判定：
    /// - is_upcoming 一律跳过；
    /// - is_live 由直播下载开关控制；
    /// - /live URL 只处理直播中的条目，其余状态一律跳过；
    /// - was_live 由回放下载开关控制；
    /// - 其他状态（含普通视频）放行。
    fn live_status_allowed(&self, live_status: Option<&str>) -> bool {
        match live_status {
            Some("is_upcoming") => false,
            Some("is_live") => self.enable_download_live,
            _ if self.live_url => false,
            Some("was_live") => self.enable_download_playback,
            _ => true,
        }
    }

    /// 日期范围判定。早于 after_date 时返回 Stop：
    /// 列表按时间倒序，后续条目只会更旧（对齐 youtube.py:274-275）。
    fn date_decision(&self, candidate: Value, upload_date: &str) -> EntryDecision {
        if let Some(after_date) = &self.after_date
            && upload_date < after_date.as_str()
        {
            return EntryDecision::Stop;
        }
        if let Some(before_date) = &self.before_date
            && upload_date > before_date.as_str()
        {
            return EntryDecision::Skip;
        }
        EntryDecision::Select(candidate)
    }

    async fn resolve_entry(&self, entry: Value) -> LiveResult<Option<Value>> {
        if entry.get("_type").and_then(Value::as_str) != Some("url") {
            if let Some(url) = string_field(&entry, &["webpage_url", "original_url", "url"]) {
                validate_external_http_url(&url)?;
            }
            return Ok(Some(entry));
        }

        let Some(url) = string_field(&entry, &["webpage_url", "url"]) else {
            return Ok(None);
        };
        let url = validate_external_http_url(&url)?;

        // 命中的 flat 条目单条完整提取，获得下载所需字段（对齐 youtube.py:292-293）
        self.extract_info(url, false).await
    }

    fn selection(&self, entry: &Value) -> LiveResult<YoutubeSelection> {
        let webpage_url = match string_field(entry, &["webpage_url", "original_url", "url"]) {
            Some(url) => validate_external_http_url(&url)?.to_string(),
            None => validate_external_http_url(&self.url)?.to_string(),
        };
        let title =
            string_field(entry, &["fulltitle", "title"]).unwrap_or_else(|| self.name.clone());
        let thumbnail = string_field(entry, &["thumbnail"])
            .filter(|url| validate_external_http_url(url).is_ok())
            .unwrap_or_default();
        let is_live = entry.get("live_status").and_then(Value::as_str) == Some("is_live");
        let stream_url = is_live.then(|| self.stream_url(entry)).flatten();

        Ok(YoutubeSelection {
            webpage_url: webpage_url.clone(),
            download_url: Some(webpage_url),
            title,
            thumbnail,
            stream_url,
            is_live,
        })
    }

    fn stream_url(&self, entry: &Value) -> Option<String> {
        if let Some(manifest_url) = entry.get("manifest_url").and_then(Value::as_str)
            && validate_external_http_url(manifest_url).is_ok()
        {
            return Some(manifest_url.to_string());
        }

        entry
            .get("formats")
            .and_then(Value::as_array)
            .and_then(|formats| {
                formats.iter().rev().find_map(|format| {
                    let protocol = format.get("protocol").and_then(Value::as_str).unwrap_or("");
                    if !protocol.contains("m3u8") {
                        return None;
                    }
                    format
                        .get("url")
                        .and_then(Value::as_str)
                        .filter(|url| validate_external_http_url(url).is_ok())
                        .map(str::to_string)
                })
            })
    }

    fn danmaku_source(&self, selection: &YoutubeSelection) -> Option<DanmakuSource> {
        if !self.youtube_danmaku || !selection.is_live {
            return None;
        }
        let url = if selection.webpage_url.trim().is_empty() {
            self.url.clone()
        } else {
            selection.webpage_url.clone()
        };
        Some(DanmakuSource {
            platform: "youtube".to_string(),
            url,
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

// ========== 纯函数工具 ==========

const YOUTUBE_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

#[cfg(test)]
use super::archive::{
    archive_read_paths, ensure_archive_path_writable, read_archive_ids_from_paths,
    resolve_scoped_archive_path,
};

fn parse_ytdlp_stdout(stdout: &[u8]) -> LiveResult<Option<Value>> {
    parse_ytdlp_stdout_with_label(stdout, "解析 YouTube 信息失败")
}

fn is_youtube_live_url(url: &str) -> bool {
    url.trim_end_matches('/').ends_with("/live")
}

/// 判断是否为 YouTube RSS 订阅链接。
fn is_rss_url(url: &str) -> bool {
    if validate_external_http_url(url).is_err() {
        return false;
    }
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url
            .host_str()
            .is_some_and(|host| host == "youtube.com" || host.ends_with(".youtube.com"))
        && url.path() == "/feeds/videos.xml"
}

/// 根据 RSS URL 中的 playlist_id 前缀推断视频类型：
/// - `UULV` → 直播回放（`was_live`）
/// - `UULF` / `UUSH` → 普通视频（`None`）
/// - `channel_id` 或其他 → `None`（交由后续 yt-dlp 补全 live_status）
fn infer_live_status_from_url(url: &str) -> Option<&'static str> {
    let parsed = url::Url::parse(url).ok()?;
    let playlist_id = parsed
        .query_pairs()
        .find_map(|(k, v)| (k == "playlist_id").then_some(v.into_owned()))?;
    if playlist_id.starts_with("UULV") {
        Some("was_live")
    } else {
        None
    }
}

/// 将 RSS 条目转为 yt-dlp 兼容的 JSON Value。
/// `_type: "url"` 使 resolve_entry 对命中条目做完整 yt-dlp 提取以获取流地址。
fn rss_entry_to_value(entry: &RssEntry, live_status: Option<&str>) -> Value {
    let mut obj = Map::new();
    obj.insert("id".to_string(), Value::String(entry.id.clone()));
    obj.insert("title".to_string(), Value::String(entry.title.clone()));
    obj.insert(
        "webpage_url".to_string(),
        Value::String(entry.webpage_url.clone()),
    );
    obj.insert("url".to_string(), Value::String(entry.webpage_url.clone()));
    obj.insert(
        "thumbnail".to_string(),
        Value::String(entry.thumbnail.clone()),
    );
    if !entry.upload_date.is_empty() {
        obj.insert(
            "upload_date".to_string(),
            Value::String(entry.upload_date.clone()),
        );
    }
    match live_status {
        Some(s) => obj.insert("live_status".to_string(), Value::String(s.to_string())),
        None => obj.insert("live_status".to_string(), Value::Null),
    };
    obj.insert("_type".to_string(), Value::String("url".to_string()));
    Value::Object(obj)
}

/// 用 quick-xml 解析 YouTube RSS XML，提取视频条目列表。
fn parse_rss_xml(xml: &str) -> Result<Vec<RssEntry>, LiveError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    reader.config_mut().expand_empty_elements = true;

    let mut entries: Vec<RssEntry> = Vec::new();
    let mut current: Option<RssEntry> = None;
    let mut text_buf = String::new();
    let mut in_media_group = false;

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let local = e.name().local_name();
                match local.as_ref() {
                    b"entry" => {
                        current = Some(RssEntry::default());
                    }
                    b"videoId" | b"title" | b"published" => {
                        text_buf.clear();
                    }
                    b"link" => {
                        if let Some(entry) = current.as_mut() {
                            for attr in e.attributes().flatten() {
                                if attr.key.local_name().as_ref() == b"href" {
                                    let href = attr
                                        .unescape_value()
                                        .map_err(|e| {
                                            LiveError::custom(format!("RSS XML 解析错误: {e}"))
                                        })?
                                        .into_owned();
                                    validate_external_http_url(&href)?;
                                    entry.webpage_url = href;
                                }
                            }
                        }
                    }
                    b"group" => {
                        in_media_group = true;
                    }
                    b"thumbnail" => {
                        if in_media_group && let Some(entry) = current.as_mut() {
                            for attr in e.attributes().flatten() {
                                if attr.key.local_name().as_ref() == b"url" {
                                    let thumb_url = attr
                                        .unescape_value()
                                        .map_err(|e| {
                                            LiveError::custom(format!("RSS XML 解析错误: {e}"))
                                        })?
                                        .into_owned();
                                    if validate_external_http_url(&thumb_url).is_ok() {
                                        entry.thumbnail = thumb_url;
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if let Ok(text) = e.unescape() {
                    text_buf.push_str(&text);
                }
            }
            Ok(Event::End(e)) => {
                let local = e.name().local_name();
                match local.as_ref() {
                    b"entry" => {
                        if let Some(mut entry) = current.take()
                            && !entry.id.is_empty()
                        {
                            if entry.webpage_url.is_empty() {
                                let fallback_url =
                                    format!("https://www.youtube.com/watch?v={}", entry.id);
                                validate_external_http_url(&fallback_url)?;
                                entry.webpage_url = fallback_url;
                            } else {
                                validate_external_http_url(&entry.webpage_url)?;
                            }
                            if entry.thumbnail.is_empty() {
                                let fallback_thumb =
                                    format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", entry.id);
                                if validate_external_http_url(&fallback_thumb).is_ok() {
                                    entry.thumbnail = fallback_thumb;
                                }
                            }
                            entries.push(entry);
                        }
                    }
                    b"videoId" => {
                        if let Some(entry) = current.as_mut() {
                            entry.id = text_buf.trim().to_string();
                        }
                        text_buf.clear();
                    }
                    b"title" => {
                        if let Some(entry) = current.as_mut() {
                            entry.title = text_buf.trim().to_string();
                        }
                        text_buf.clear();
                    }
                    b"published" => {
                        if let Some(entry) = current.as_mut() {
                            // 2024-01-01T00:00:00+00:00 → 20240101
                            entry.upload_date = text_buf
                                .trim()
                                .get(..10)
                                .map(|s| s.replace('-', ""))
                                .unwrap_or_default();
                        }
                        text_buf.clear();
                    }
                    b"group" => {
                        in_media_group = false;
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(LiveError::custom(format!("RSS XML 解析错误: {e}")));
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn keep_entry(entry: Value) -> LiveResult<Option<Value>> {
        Ok(Some(entry))
    }

    fn youtube_live(
        live_url: bool,
        enable_download_live: bool,
        enable_download_playback: bool,
    ) -> YoutubeLive {
        YoutubeLive {
            url: "https://www.youtube.com/@test".to_string(),
            name: "test".to_string(),
            client: crate::http_client(),
            cookie_file: None,
            live_url,
            enable_download_live,
            enable_download_playback,
            after_date: None,
            before_date: None,
            prefer_vcodec: None,
            prefer_acodec: None,
            max_resolution: None,
            max_videosize: None,
            youtube_danmaku: false,
            proxy: None,
            native_api_base: DEFAULT_YOUTUBE_BASE.to_string(),
            used_ytdlp: AtomicBool::new(false),
        }
    }

    #[test]
    fn matches_youtube_urls() {
        let plugin = Youtube::new();

        assert!(plugin.matches("https://www.youtube.com/watch?v=test"));
        assert!(plugin.matches("https://m.youtube.com/watch?v=test"));
        assert!(plugin.matches("https://youtu.be/test"));
        assert!(!plugin.matches("https://example.com/watch?v=test"));
        assert!(
            !plugin.matches("https://evil.example/?next=https://www.youtube.com/feeds/videos.xml")
        );
    }

    #[test]
    fn rss_url_detection() {
        assert!(is_rss_url(
            "https://www.youtube.com/feeds/videos.xml?channel_id=UCxxx"
        ));
        assert!(is_rss_url(
            "https://www.youtube.com/feeds/videos.xml?playlist_id=UULFxxx"
        ));
        assert!(is_rss_url(
            "https://m.youtube.com/feeds/videos.xml?playlist_id=UUSHxxx"
        ));
        assert!(!is_rss_url("https://www.youtube.com/watch?v=test"));
        assert!(!is_rss_url(
            "https://www.youtube.com/results?search_query=test"
        ));
        for url in [
            "https://evil.example/?next=https://www.youtube.com/feeds/videos.xml",
            "https://notyoutube.com/feeds/videos.xml",
            "https://youtube.com.evil.example/feeds/videos.xml",
            "https://www.youtube.com/feeds/videos.xml/extra",
        ] {
            assert!(!is_rss_url(url), "{url}");
        }
    }

    #[test]
    fn infer_live_status_from_playlist_id() {
        assert_eq!(
            infer_live_status_from_url(
                "https://www.youtube.com/feeds/videos.xml?playlist_id=UULVabc"
            ),
            Some("was_live")
        );
        assert_eq!(
            infer_live_status_from_url(
                "https://www.youtube.com/feeds/videos.xml?playlist_id=UULFabc"
            ),
            None
        );
        assert_eq!(
            infer_live_status_from_url(
                "https://www.youtube.com/feeds/videos.xml?playlist_id=UUSHabc"
            ),
            None
        );
        assert_eq!(
            infer_live_status_from_url("https://www.youtube.com/feeds/videos.xml?channel_id=UCabc"),
            None
        );
    }

    #[test]
    fn parse_rss_xml_extracts_entries() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns:yt="http://www.youtube.com/xml/schemas/2015"
      xmlns:media="http://search.yahoo.com/mrss/"
      xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <id>yt:video:abc123</id>
    <yt:videoId>abc123</yt:videoId>
    <yt:channelId>UCtest</yt:channelId>
    <title>Test Video 1</title>
    <link rel="alternate" href="https://www.youtube.com/watch?v=abc123&amp;feature=feed"/>
    <author><name>Test Channel</name></author>
    <published>2024-06-15T12:00:00+00:00</published>
    <media:group>
      <media:title>Test Video 1</media:title>
      <media:thumbnail url="https://i.ytimg.com/vi/abc123/maxresdefault.jpg" width="1280" height="720"/>
    </media:group>
  </entry>
  <entry>
    <id>yt:video:def456</id>
    <yt:videoId>def456</yt:videoId>
    <title>中文标题 Video 2</title>
    <link rel="alternate" href="https://www.youtube.com/watch?v=def456"/>
    <published>2024-07-20T08:30:00+00:00</published>
    <media:group>
      <media:thumbnail url="https://i.ytimg.com/vi/def456/hqdefault.jpg"/>
    </media:group>
  </entry>
</feed>"#;

        let entries = parse_rss_xml(xml).unwrap();
        assert_eq!(entries.len(), 2);

        assert_eq!(entries[0].id, "abc123");
        assert_eq!(entries[0].title, "Test Video 1");
        assert_eq!(
            entries[0].webpage_url,
            "https://www.youtube.com/watch?v=abc123&feature=feed"
        );
        assert_eq!(
            entries[0].thumbnail,
            "https://i.ytimg.com/vi/abc123/maxresdefault.jpg"
        );
        assert_eq!(entries[0].upload_date, "20240615");

        assert_eq!(entries[1].id, "def456");
        assert_eq!(entries[1].title, "中文标题 Video 2");
        assert_eq!(entries[1].upload_date, "20240720");
    }

    #[test]
    fn rss_entry_converts_to_ytdlp_value() {
        let entry = RssEntry {
            id: "abc123".to_string(),
            title: "Test".to_string(),
            webpage_url: "https://www.youtube.com/watch?v=abc123".to_string(),
            thumbnail: "https://i.ytimg.com/vi/abc123/hqdefault.jpg".to_string(),
            upload_date: "20240615".to_string(),
        };

        let value = rss_entry_to_value(&entry, Some("was_live"));
        assert_eq!(value.get("id").and_then(Value::as_str), Some("abc123"));
        assert_eq!(value.get("title").and_then(Value::as_str), Some("Test"));
        assert_eq!(
            value.get("webpage_url").and_then(Value::as_str),
            Some("https://www.youtube.com/watch?v=abc123")
        );
        assert_eq!(
            value.get("upload_date").and_then(Value::as_str),
            Some("20240615")
        );
        assert_eq!(
            value.get("live_status").and_then(Value::as_str),
            Some("was_live")
        );
        assert_eq!(value.get("_type").and_then(Value::as_str), Some("url"));

        // live_status = None 序列化为 null
        let value_null = rss_entry_to_value(&entry, None);
        assert!(value_null.get("live_status").unwrap().is_null());
    }

    #[test]
    fn live_url_allows_ongoing_live() {
        // 回归测试：/live URL 直播中且开启直播下载时应放行，
        // 原 match 会落入 `_ if self.live_url` 臂被误拒
        let live = youtube_live(true, true, true);
        assert!(live.live_status_allowed(Some("is_live")));

        let entry = json!({"id": "abc", "live_status": "is_live"});
        assert!(live.entry_allowed(entry.as_object().unwrap(), &HashSet::new()));
    }

    #[test]
    fn danmaku_source_uses_resolved_webpage_url_with_fallback() {
        let mut live = youtube_live(true, true, true);
        live.url = "https://www.youtube.com/@test/live".to_string();
        live.youtube_danmaku = true;

        let resolved_selection = YoutubeSelection {
            webpage_url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string(),
            download_url: Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string()),
            title: "Live".to_string(),
            thumbnail: String::new(),
            stream_url: Some("https://manifest.googlevideo.com/live.m3u8".to_string()),
            is_live: true,
        };
        let source = live
            .danmaku_source(&resolved_selection)
            .expect("live stream with youtube_danmaku enabled should produce DanmakuSource");
        assert_eq!(source.platform, "youtube");
        assert_eq!(source.url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ");

        let empty_selection = YoutubeSelection {
            webpage_url: "   ".to_string(),
            ..resolved_selection.clone()
        };
        let fallback = live
            .danmaku_source(&empty_selection)
            .expect("empty webpage_url should fall back to configured url");
        assert_eq!(fallback.url, "https://www.youtube.com/@test/live");

        let vod_selection = YoutubeSelection {
            is_live: false,
            ..resolved_selection
        };
        assert!(live.danmaku_source(&vod_selection).is_none());
    }

    #[test]
    fn live_status_matrix() {
        for live_url in [false, true] {
            for enable_live in [false, true] {
                for enable_playback in [false, true] {
                    let live = youtube_live(live_url, enable_live, enable_playback);

                    // 预告一律跳过
                    assert!(!live.live_status_allowed(Some("is_upcoming")));
                    // 直播中仅由直播下载开关控制，与 /live URL 无关
                    assert_eq!(live.live_status_allowed(Some("is_live")), enable_live);
                    // 回放：/live URL 一律跳过，否则由回放开关控制
                    assert_eq!(
                        live.live_status_allowed(Some("was_live")),
                        !live_url && enable_playback
                    );
                    // 普通视频/未知状态：仅 /live URL 跳过
                    assert_eq!(live.live_status_allowed(None), !live_url);
                    assert_eq!(live.live_status_allowed(Some("post_live")), !live_url);
                }
            }
        }
    }

    #[test]
    fn archived_entry_skipped_unless_live() {
        let live = youtube_live(false, true, true);
        let archive: HashSet<String> = ["abc".to_string()].into();

        // 已归档的回放跳过
        let vod = json!({"id": "abc", "live_status": "was_live"});
        assert!(!live.entry_allowed(vod.as_object().unwrap(), &archive));

        // 直播中的条目即使已在 archive 中也不算已下载
        let living = json!({"id": "abc", "live_status": "is_live"});
        assert!(live.entry_allowed(living.as_object().unwrap(), &archive));

        // 未归档的回放放行
        let fresh = json!({"id": "xyz", "live_status": "was_live"});
        assert!(live.entry_allowed(fresh.as_object().unwrap(), &archive));
    }

    #[test]
    fn date_decision_respects_range() {
        let mut live = youtube_live(false, true, true);
        live.after_date = Some("20240101".to_string());
        live.before_date = Some("20241231".to_string());

        assert_eq!(
            live.date_decision(json!({}), "20240601"),
            EntryDecision::Select(json!({}))
        );
        // 早于 after_date：列表按时间倒序，停止扫描
        assert_eq!(
            live.date_decision(json!({}), "20231231"),
            EntryDecision::Stop
        );
        // 晚于 before_date：跳过当前条目继续扫描
        assert_eq!(
            live.date_decision(json!({}), "20250101"),
            EntryDecision::Skip
        );
    }

    #[tokio::test]
    async fn selects_first_allowed_entry_from_flat_playlist() {
        let live = youtube_live(false, true, true);
        let archive: HashSet<String> = ["done".to_string()].into();
        let info = json!({
            "_type": "playlist",
            "entries": [
                {"_type": "url", "id": "up", "url": "https://www.youtube.com/watch?v=up", "live_status": "is_upcoming"},
                {"_type": "url", "id": "done", "url": "https://www.youtube.com/watch?v=done", "live_status": "was_live"},
                {"_type": "url", "id": "vod", "url": "https://www.youtube.com/watch?v=vod", "live_status": "was_live"},
            ]
        });

        match live
            .select_entry(&info, &archive, &keep_entry)
            .await
            .unwrap()
        {
            EntryDecision::Select(entry) => {
                assert_eq!(entry.get("id").and_then(Value::as_str), Some("vod"));
            }
            other => panic!("应命中 vod 条目，实际为 {other:?}"),
        }
    }

    #[tokio::test]
    async fn stops_scanning_when_older_than_after_date() {
        let mut live = youtube_live(false, true, true);
        live.after_date = Some("20240101".to_string());
        let info = json!({
            "_type": "playlist",
            "entries": [
                {"_type": "url", "id": "old", "url": "https://www.youtube.com/watch?v=old", "upload_date": "20230101"},
                {"_type": "url", "id": "new", "url": "https://www.youtube.com/watch?v=new", "upload_date": "20240601"},
            ]
        });

        // 首个条目早于 after_date 即停止扫描当前列表，后续条目不再命中
        assert_eq!(
            live.select_entry(&info, &HashSet::new(), &keep_entry)
                .await
                .unwrap(),
            EntryDecision::Skip
        );
    }

    #[tokio::test]
    async fn rss_playlist_feeds_into_select_entry() {
        // 验证 RSS 解析出的 playlist Value 能被 select_entry 正确遍历
        let live = youtube_live(false, true, true);
        let rss_entries = [
            RssEntry {
                id: "v1".to_string(),
                title: "Video 1".to_string(),
                webpage_url: "https://www.youtube.com/watch?v=v1".to_string(),
                thumbnail: "https://i.ytimg.com/vi/v1/hqdefault.jpg".to_string(),
                upload_date: "20240601".to_string(),
            },
            RssEntry {
                id: "v2".to_string(),
                title: "Video 2".to_string(),
                webpage_url: "https://www.youtube.com/watch?v=v2".to_string(),
                thumbnail: "https://i.ytimg.com/vi/v2/hqdefault.jpg".to_string(),
                upload_date: "20240602".to_string(),
            },
        ];
        let json_entries: Vec<Value> = rss_entries
            .iter()
            .map(|e| rss_entry_to_value(e, None))
            .collect();
        let playlist = json!({
            "_type": "playlist",
            "entries": json_entries,
        });

        match live
            .select_entry(&playlist, &HashSet::new(), &keep_entry)
            .await
            .unwrap()
        {
            EntryDecision::Select(entry) => {
                assert_eq!(entry.get("id").and_then(Value::as_str), Some("v1"));
            }
            other => panic!("应命中 v1，实际为 {other:?}"),
        }
    }

    #[tokio::test]
    async fn rss_selection_rechecks_resolved_status_and_continues() {
        let playlist = json!({
            "_type": "playlist",
            "entries": [
                rss_entry_to_value(&RssEntry { id: "first".into(), ..Default::default() }, None),
                rss_entry_to_value(&RssEntry { id: "next".into(), ..Default::default() }, None),
            ],
        });
        for enable_live in [false, true] {
            for enable_playback in [false, true] {
                let live = youtube_live(false, enable_live, enable_playback);
                for (status, allowed) in [
                    ("is_upcoming", false),
                    ("is_live", enable_live),
                    ("was_live", enable_playback),
                    ("not_live", true),
                ] {
                    let resolve = |mut entry: Value| {
                        assert!(entry["live_status"].is_null());
                        entry["_type"] = json!("video");
                        entry["live_status"] = if entry["id"] == "first" {
                            json!(status)
                        } else {
                            json!("not_live")
                        };
                        std::future::ready(Ok(Some(entry)))
                    };
                    let EntryDecision::Select(entry) = live
                        .select_entry(&playlist, &HashSet::new(), &resolve)
                        .await
                        .unwrap()
                    else {
                        panic!("应继续扫描并命中可下载条目");
                    };
                    assert_eq!(entry["id"], if allowed { "first" } else { "next" });
                }
            }
        }

        let live = youtube_live(false, true, true);
        let resolve = |entry: Value| {
            let resolved = (entry["id"] != "first").then_some(entry);
            std::future::ready(Ok(resolved))
        };
        let EntryDecision::Select(entry) = live
            .select_entry(&playlist, &HashSet::new(), &resolve)
            .await
            .unwrap()
        else {
            panic!("解析失败后应继续扫描下一条");
        };
        assert_eq!(entry["id"], "next");
    }

    #[tokio::test]
    async fn rss_request_does_not_send_cookie_file() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                assert!(!headers.contains_key("cookie"));
                "<feed><entry><videoId>test</videoId><title>Test</title></entry></feed>"
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cookie_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            cookie_file.path(),
            ".youtube.com\tTRUE\t/\tFALSE\t9999999999\tSID\ttest-cookie\n",
        )
        .unwrap();
        let mut live = youtube_live(false, true, true);
        live.url = format!("http://{addr}/");
        live.cookie_file = Some(cookie_file.path().to_path_buf());

        let playlist = live.fetch_rss_entries().await.unwrap().unwrap();
        assert_eq!(playlist["entries"][0]["id"], "test");
        server.abort();
    }

    #[tokio::test]
    async fn rejects_flag_injection_and_non_http_urls() {
        use crate::downloader::live::{LiveCredentials, LiveOptions};

        let plugin = Youtube::new();
        for malicious in [
            "--exec=id https://www.youtube.com/watch?v=test",
            "--exec=id https://example.com",
            "-o /tmp/pwn",
            "https://www.youtube.com/watch?v=test --exec=id",
            "https://www.youtube.com/watch?v=test\n--exec=id",
            "file:///etc/passwd",
        ] {
            assert!(
                !plugin.matches(malicious),
                "Youtube::matches must reject {malicious:?}"
            );
            let req = LiveRequest {
                client: crate::http_client(),
                url: malicious.to_string(),
                name: "test".to_string(),
                options: LiveOptions::default(),
                credentials: LiveCredentials::default(),
            };
            assert!(
                plugin.check_stream(req).await.is_err(),
                "Youtube::check_stream must reject {malicious:?}"
            );
        }
    }

    #[test]
    fn parse_rss_xml_rejects_malicious_link_href_and_video_id() {
        for bad_href in [
            "--exec=calc",
            "-o /tmp/pwn",
            "--exec=id https://www.youtube.com/watch?v=abc",
            "file:///etc/passwd",
            "javascript:alert(1)",
        ] {
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns:yt="http://www.youtube.com/xml/schemas/2015" xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <yt:videoId>abc123</yt:videoId>
    <title>Malicious</title>
    <link rel="alternate" href="{bad_href}"/>
  </entry>
</feed>"#
            );
            assert!(
                parse_rss_xml(&xml).is_err(),
                "parse_rss_xml must reject href={bad_href:?}"
            );
        }

        let bad_id_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns:yt="http://www.youtube.com/xml/schemas/2015" xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <yt:videoId>abc --exec=calc</yt:videoId>
    <title>Malicious ID</title>
  </entry>
</feed>"#;
        assert!(parse_rss_xml(bad_id_xml).is_err());
    }

    #[tokio::test]
    async fn rejects_malicious_playlist_entry_urls() {
        let mut live = youtube_live(false, true, true);
        for bad_entry in [
            json!({"_type": "url", "id": "evil1", "url": "--exec=calc"}),
            json!({"_type": "url", "id": "evil2", "webpage_url": "file:///etc/passwd"}),
            json!({"_type": "url", "id": "evil3", "url": "--exec=id https://example.com"}),
            json!({"_type": "video", "id": "evil4", "webpage_url": "--exec=calc"}),
        ] {
            assert!(
                live.resolve_entry(bad_entry.clone()).await.is_err(),
                "resolve_entry must reject {bad_entry}"
            );
            assert!(
                live.selection(&bad_entry).is_err(),
                "selection must reject {bad_entry}"
            );
        }

        live.after_date = Some("20240101".to_string());
        let playlist = json!({
            "_type": "playlist",
            "entries": [
                {"_type": "url", "id": "evil", "url": "--exec=calc"}
            ]
        });
        assert!(
            live.select_entry(&playlist, &HashSet::new(), &|entry| live
                .resolve_entry(entry))
                .await
                .is_err()
        );
    }

    #[test]
    fn ytdlp_command_places_double_dash_before_url_and_binds_cookie_flag() {
        let mut live = youtube_live(false, true, true);
        live.cookie_file = Some(std::path::PathBuf::from("--exec=calc"));
        let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";

        for flat in [true, false] {
            let cmd = live.build_ytdlp_command(url, flat).unwrap();
            let args: Vec<String> = cmd
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let dash_pos = args.iter().position(|arg| arg == "--").unwrap();
            assert_eq!(&args[dash_pos..], &["--", url]);
            assert!(
                args[..dash_pos]
                    .iter()
                    .any(|arg| arg == "--cookies=--exec=calc")
            );
            assert_eq!(
                args[..dash_pos].iter().any(|arg| arg == "--flat-playlist"),
                flat
            );
        }

        for invalid in ["--exec=id https://example.com", "-v", "file:///etc/passwd"] {
            assert!(live.build_ytdlp_command(invalid, true).is_err());
            assert!(live.build_ytdlp_command(invalid, false).is_err());
        }
    }

    #[tokio::test]
    async fn youtube_scoped_archives_do_not_collide_and_honor_legacy_archive() {
        let plugin = Youtube::new();
        assert!(plugin.matches("https://www.youtube.com/@ChannelA/streams"));
        assert!(!plugin.matches("https://example.com/?u=https://www.youtube.com/@ChannelA"));

        let temp = tempfile::tempdir().unwrap();
        let archive_dir = temp.path().join("archives");
        let legacy = temp.path().join("archive.txt");
        fs::write(&legacy, "youtube legacy_vid_1\n").await.unwrap();

        let path_a = resolve_scoped_archive_path(
            "youtube",
            "https://www.youtube.com/@ChannelA/streams",
            "ChannelA",
            None,
            Some(&archive_dir),
        );
        let path_b = resolve_scoped_archive_path(
            "youtube",
            "https://www.youtube.com/@ChannelB/streams",
            "ChannelB",
            None,
            Some(&archive_dir),
        );
        assert_ne!(path_a, path_b);

        let explicit = temp.path().join("custom").join("override.txt");
        assert_eq!(
            resolve_scoped_archive_path(
                "youtube",
                "https://www.youtube.com/@ChannelA/streams",
                "ChannelA",
                Some(&explicit),
                Some(&archive_dir),
            ),
            explicit
        );

        let writable_a = ensure_archive_path_writable(
            path_a.clone(),
            "youtube",
            "https://www.youtube.com/@ChannelA/streams",
            "ChannelA",
        )
        .await;
        fs::write(&writable_a, "youtube ch_a_vid_2\n")
            .await
            .unwrap();

        let ids_a = read_archive_ids_from_paths(&archive_read_paths(
            "youtube",
            "https://www.youtube.com/@ChannelA/streams",
            "ChannelA",
            None,
            Some(&archive_dir),
            Some(&legacy),
        ))
        .await;
        assert!(ids_a.contains("legacy_vid_1"));
        assert!(ids_a.contains("ch_a_vid_2"));

        let ids_b = read_archive_ids_from_paths(&archive_read_paths(
            "youtube",
            "https://www.youtube.com/@ChannelB/streams",
            "ChannelB",
            None,
            Some(&archive_dir),
            Some(&legacy),
        ))
        .await;
        assert!(ids_b.contains("legacy_vid_1"));
        assert!(!ids_b.contains("ch_a_vid_2"));
    }

    #[tokio::test]
    async fn native_youtube_live_and_channel_streams_work_without_ytdlp() {
        use axum::routing::{get, post};
        use axum::{Json, Router};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_for_handler = base.clone();

        let app = Router::new()
            .route(
                "/@streamer/live",
                get(|| async {
                    r#"<html><script>var ytInitialPlayerResponse = {"playabilityStatus":{"status":"OK"},"videoDetails":{"videoId":"live_abc123","title":"Channel Live Title","isLive":true,"isLiveContent":true}};</script></html>"#
                }),
            )
            .route(
                "/@streamer/streams",
                get(|| async {
                    r#"<html><script>var ytInitialData = {"contents":{"richGridRenderer":{"contents":[
                        {"richItemRenderer":{"content":{"videoRenderer":{"videoId":"up_11111111","title":{"simpleText":"Upcoming"},"upcomingEventData":{"startTime":"1999999999"}}}}},
                        {"richItemRenderer":{"content":{"videoRenderer":{"videoId":"vod_2222222","title":{"simpleText":"Replay VOD"}}}}}
                    ]}}};</script></html>"#
                }),
            )
            .route(
                "/youtubei/v1/player",
                post(move |Json(body): Json<Value>| {
                    let base = base_for_handler.clone();
                    async move {
                        match body["videoId"].as_str().unwrap_or("") {
                            "live_abc123" => Json(json!({
                                "playabilityStatus": {"status": "OK"},
                                "videoDetails": {
                                    "videoId": "live_abc123",
                                    "title": "Channel Live Title",
                                    "isLive": true,
                                    "isLiveContent": true,
                                    "thumbnail": {"thumbnails": [{"url": "https://i.ytimg.com/vi/live_abc123/maxresdefault.jpg", "width": 1280, "height": 720}]}
                                },
                                "streamingData": {
                                    "hlsManifestUrl": format!("{base}/hls/live_abc123/index.m3u8")
                                }
                            })),
                            "vod_2222222" => Json(json!({
                                "playabilityStatus": {"status": "OK"},
                                "videoDetails": {
                                    "videoId": "vod_2222222",
                                    "title": "Replay VOD",
                                    "isLive": false,
                                    "isLiveContent": true
                                },
                                "microformat": {
                                    "playerMicroformatRenderer": {
                                        "publishDate": "2026-06-10"
                                    }
                                }
                            })),
                            _ => Json(json!({
                                "playabilityStatus": {"status": "LIVE_STREAM_OFFLINE"},
                                "videoDetails": {"videoId": "up_11111111", "isUpcoming": true}
                            })),
                        }
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // 1. Channel `/live` resolves live HLS stream + DanmakuSource + StreamGears hint.
        let mut live = youtube_live(true, true, false);
        live.url = format!("{base}/@streamer/live");
        live.youtube_danmaku = true;
        live.native_api_base = base.clone();

        let LiveStatus::Live { stream } = live.check_stream().await.unwrap() else {
            panic!("channel /live should resolve to LiveStatus::Live");
        };
        assert_eq!(stream.title, "Channel Live Title");
        assert_eq!(stream.raw_stream_url, format!("{base}/hls/live_abc123/index.m3u8"));
        assert_eq!(stream.suffix, "m3u8");
        assert!(matches!(stream.downloader_hint, DownloaderHint::StreamGears));
        assert_eq!(
            stream.danmaku.as_ref().map(|d| (d.platform.as_str(), d.url.as_str())),
            Some(("youtube", "https://www.youtube.com/watch?v=live_abc123"))
        );

        // 2. Channel `/streams` skips upcoming and picks replay VOD with NativeVod hint + date check.
        let mut vod_live = youtube_live(false, true, true);
        vod_live.url = format!("{base}/@streamer/streams");
        vod_live.after_date = Some("20260601".to_string());
        vod_live.before_date = Some("20260630".to_string());
        vod_live.native_api_base = base.clone();

        let LiveStatus::Live { stream: vod_stream } = vod_live.check_stream().await.unwrap() else {
            panic!("channel /streams should resolve replay VOD");
        };
        assert_eq!(vod_stream.title, "Replay VOD");
        assert_eq!(
            vod_stream.raw_stream_url,
            "https://www.youtube.com/watch?v=vod_2222222"
        );
        assert_eq!(vod_stream.suffix, "mp4");
        assert!(matches!(vod_stream.downloader_hint, DownloaderHint::NativeVod));
        assert!(vod_stream.danmaku.is_none());

        server.abort();
    }
}
