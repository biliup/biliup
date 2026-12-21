use super::{
    DownloaderHint, LiveCredentials, LiveError, LivePlugin, LiveRequest, LiveResult, LiveStatus,
    LiveStream, RuntimeOptions, YtDlpBackend, YtDlpOptions, media_ext_from_url,
    parse_ytdlp_stdout as parse_ytdlp_stdout_with_label, string_field, validate_external_http_url,
};
use crate::downloader::vod::types::{MAX_VOD_M3U8_BYTES, read_text_bounded};
use crate::downloader::vod::{self, VodCredentials, VodRequest, VodStreamKind};
use crate::tools;
use async_trait::async_trait;
use chrono::Utc;
use regex::Regex;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, RANGE, REFERER, USER_AGENT};
use serde_json::Value;
use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tracing::debug;

pub struct General {
    re: Regex,
}

impl Default for General {
    fn default() -> Self {
        Self::new()
    }
}

impl General {
    pub fn new() -> Self {
        Self {
            re: Regex::new(r"^https?://\S+$").unwrap(),
        }
    }
}

#[async_trait]
impl LivePlugin for General {
    fn name(&self) -> &'static str {
        "General"
    }

    fn matches(&self, url: &str) -> bool {
        self.re.is_match(url) && validate_external_http_url(url).is_ok()
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        GeneralLive::new(request).check_stream().await
    }
}

struct GeneralLive {
    client: reqwest::Client,
    url: String,
    name: String,
    credentials: LiveCredentials,
    #[cfg(test)]
    force_pure_rust: bool,
}

#[derive(Clone)]
struct GeneralSelection {
    webpage_url: String,
    download_url: Option<String>,
    title: String,
    thumbnail: String,
    raw_stream_url: String,
    stream_headers: HashMap<String, String>,
    suffix: String,
    is_live: bool,
    use_stream_url: bool,
}

impl GeneralLive {
    fn new(request: LiveRequest) -> Self {
        Self {
            client: request.client,
            url: request.url,
            name: request.name,
            credentials: request.credentials,
            #[cfg(test)]
            force_pure_rust: false,
        }
    }

    async fn check_stream(&self) -> LiveResult<LiveStatus> {
        validate_external_http_url(&self.url)?;

        #[cfg(any(target_os = "android", target_os = "ios"))]
        let selection = match self.probe_pure_rust().await? {
            Some(sel) => sel,
            None => return Ok(LiveStatus::Offline),
        };

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let selection = {
            #[cfg(test)]
            let skip_cli = self.force_pure_rust;
            #[cfg(not(test))]
            let skip_cli = false;

            if skip_cli {
                match self.probe_pure_rust().await? {
                    Some(sel) => sel,
                    None => return Ok(LiveStatus::Offline),
                }
            } else {
                let info = self.extract_info(&self.url).await?;
                if let Some(info) = info
                    && let Some(entry) = self.select_entry(&info)
                {
                    let entry = self.resolve_entry(entry).await?;
                    self.selection(&entry)?
                } else if let Some(raw_stream_url) = self.streamlink_url().await {
                    GeneralSelection {
                        webpage_url: self.url.clone(),
                        download_url: Some(self.url.clone()),
                        title: self.name.clone(),
                        thumbnail: String::new(),
                        suffix: media_ext_from_url(&raw_stream_url)
                            .unwrap_or_else(|| "flv".to_string()),
                        raw_stream_url,
                        stream_headers: HashMap::new(),
                        is_live: true,
                        use_stream_url: true,
                    }
                } else if let Some(sel) = self.probe_pure_rust().await? {
                    sel
                } else {
                    return Ok(LiveStatus::Offline);
                }
            }
        };

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name: self.name.clone(),
                url: self.url.clone(),
                title: selection.title.clone(),
                date: Utc::now(),
                live_cover_url: selection.thumbnail.clone(),
                avatar_url: None,
                raw_stream_url: selection.raw_stream_url.clone(),
                platform: "general".to_string(),
                stream_headers: selection.stream_headers,
                suffix: selection.suffix.clone(),
                danmaku: None,
                downloader_hint: if selection.use_stream_url {
                    DownloaderHint::StreamGears
                } else {
                    DownloaderHint::YtDlp
                },
                runtime_options: Some(RuntimeOptions::YtDlp(YtDlpOptions {
                    webpage_url: selection.webpage_url,
                    download_url: selection.download_url,
                    backend: YtDlpBackend::YtDlp,
                    is_live: selection.is_live,
                    use_live_cover: false,
                    cover_url: (!selection.thumbnail.is_empty()).then_some(selection.thumbnail),
                    cookies_file: None,
                    prefer_vcodec: None,
                    prefer_acodec: None,
                    max_filesize: None,
                    max_height: None,
                    download_archive: None,
                    extra_ytdlp_args: Vec::new(),
                })),
            }),
        })
    }

    /// Pure-Rust fallback powered by `vod::probe_vod` (12 dedicated VOD extractors + `DirectVod`
    /// MIME / `#EXTM3U` / HTML `<video>` & `og:video` probing).
    /// - Live HLS (no `#EXT-X-ENDLIST`) and continuous HTTP-FLV/TS -> `DownloaderHint::StreamGears`.
    /// - Finite VOD (MP4/WebM/DASH/finite HLS) -> `DownloaderHint::YtDlp` (handled by `NativeVod` on mobile).
    async fn probe_pure_rust(&self) -> LiveResult<Option<GeneralSelection>> {
        let vod_req = VodRequest {
            client: self.client.clone(),
            url: self.url.clone(),
            page: None,
            credentials: vod_credentials_from_live(&self.credentials),
        };
        let info = match vod::probe_vod(vod_req).await {
            Ok(info) => info,
            Err(err) => {
                debug!(url = %self.url, error = %err, "General 纯 Rust 探测未命中可用流");
                return Ok(None);
            }
        };
        let Some(best) = vod::select_format(&info.formats, Some("best"))
            .ok()
            .or_else(|| info.formats.first())
            .cloned()
        else {
            return Ok(None);
        };

        let webpage_url = validate_external_http_url(&info.webpage_url)
            .map(str::to_string)
            .unwrap_or_else(|_| self.url.clone());
        let title = if info.title.trim().is_empty() {
            self.name.clone()
        } else {
            info.title.clone()
        };
        let thumbnail = info
            .cover_url
            .as_deref()
            .filter(|u| validate_external_http_url(u).is_ok())
            .unwrap_or_default()
            .to_string();

        match best.kind {
            VodStreamKind::Hls {
                manifest_url,
                audio_manifest_url,
            } => {
                if validate_external_http_url(&manifest_url).is_err() {
                    return Ok(None);
                }
                let is_live = audio_manifest_url.is_none()
                    && is_live_hls_playlist(&self.client, &manifest_url, &best.headers).await;
                if is_live {
                    let suffix = media_ext_from_url(&manifest_url)
                        .unwrap_or_else(|| "m3u8".to_string());
                    Ok(Some(GeneralSelection {
                        webpage_url: webpage_url.clone(),
                        download_url: Some(webpage_url),
                        title,
                        thumbnail,
                        raw_stream_url: manifest_url,
                        stream_headers: strip_cookie_headers(best.headers),
                        suffix,
                        is_live: true,
                        use_stream_url: true,
                    }))
                } else {
                    Ok(Some(GeneralSelection {
                        webpage_url: webpage_url.clone(),
                        download_url: Some(webpage_url.clone()),
                        title,
                        thumbnail,
                        raw_stream_url: webpage_url,
                        stream_headers: HashMap::new(),
                        suffix: "mp4".to_string(),
                        is_live: false,
                        use_stream_url: false,
                    }))
                }
            }
            VodStreamKind::Progressive { url, .. } => {
                if validate_external_http_url(&url).is_err() {
                    return Ok(None);
                }
                let mut effective_size = best.filesize;
                if info.platform == "direct" {
                    let Some(probe) =
                        verify_direct_progressive_reachable(&self.client, &url, &best.headers)
                            .await
                    else {
                        return Ok(None);
                    };
                    if effective_size.is_none() {
                        effective_size = probe.content_length;
                    }
                    if probe.is_html {
                        return Ok(None);
                    }
                }
                let is_live =
                    matches!(best.ext.as_str(), "flv" | "ts") && effective_size.is_none();
                if is_live {
                    Ok(Some(GeneralSelection {
                        webpage_url: webpage_url.clone(),
                        download_url: Some(webpage_url),
                        title,
                        thumbnail,
                        raw_stream_url: url,
                        stream_headers: strip_cookie_headers(best.headers),
                        suffix: best.ext,
                        is_live: true,
                        use_stream_url: true,
                    }))
                } else {
                    let suffix = if best.ext.is_empty() {
                        "mp4".to_string()
                    } else {
                        best.ext
                    };
                    Ok(Some(GeneralSelection {
                        webpage_url: webpage_url.clone(),
                        download_url: Some(webpage_url.clone()),
                        title,
                        thumbnail,
                        raw_stream_url: webpage_url,
                        stream_headers: HashMap::new(),
                        suffix,
                        is_live: false,
                        use_stream_url: false,
                    }))
                }
            }
            VodStreamKind::Dash { .. } => Ok(Some(GeneralSelection {
                webpage_url: webpage_url.clone(),
                download_url: Some(webpage_url.clone()),
                title,
                thumbnail,
                raw_stream_url: webpage_url,
                stream_headers: HashMap::new(),
                suffix: "mp4".to_string(),
                is_live: false,
                use_stream_url: false,
            })),
        }
    }

    #[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
    async fn extract_info(&self, url: &str) -> LiveResult<Option<Value>> {
        let mut command = build_ytdlp_info_command(url)?;
        let output = match command.output().await {
            Ok(output) => output,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                debug!(url, "未检测到 yt-dlp，将继续尝试 streamlink 与内置纯 Rust 探测");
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

    #[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
    async fn streamlink_url(&self) -> Option<String> {
        let mut command = build_streamlink_url_command(&self.url).ok()?;
        let output = command.output().await.ok()?;

        if !output.status.success() {
            return None;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        stdout
            .lines()
            .next()
            .map(str::trim)
            .filter(|url| validate_external_http_url(url).is_ok())
            .map(str::to_string)
    }

    #[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
    fn select_entry<'a>(&self, value: &'a Value) -> Option<&'a Value> {
        let object = value.as_object()?;
        if self.entry_allowed(value) {
            return Some(value);
        }

        object
            .get("entries")
            .and_then(Value::as_array)
            .and_then(|entries| entries.iter().find_map(|entry| self.select_entry(entry)))
    }

    #[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
    fn entry_allowed(&self, entry: &Value) -> bool {
        if entry.get("live_status").and_then(Value::as_str) == Some("is_upcoming") {
            return false;
        }
        if entry.get("_type").and_then(Value::as_str) == Some("playlist") {
            return false;
        }

        string_field(entry, &["webpage_url", "original_url", "url"]).is_some()
            || entry.get("formats").and_then(Value::as_array).is_some()
    }

    #[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
    async fn resolve_entry(&self, entry: &Value) -> LiveResult<Value> {
        if entry.get("_type").and_then(Value::as_str) != Some("url") {
            return Ok(entry.clone());
        }

        let Some(url) = string_field(entry, &["webpage_url", "url"]) else {
            return Ok(entry.clone());
        };
        let url = validate_external_http_url(&url)?;

        Ok(self
            .extract_info(url)
            .await?
            .unwrap_or_else(|| entry.clone()))
    }

    #[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
    fn selection(&self, entry: &Value) -> LiveResult<GeneralSelection> {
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
        let use_stream_url = stream_url.is_some();
        let raw_stream_url = stream_url.unwrap_or_else(|| webpage_url.clone());
        let suffix = if use_stream_url {
            media_ext_from_url(&raw_stream_url).unwrap_or_else(|| "flv".to_string())
        } else {
            "mp4".to_string()
        };

        Ok(GeneralSelection {
            webpage_url: webpage_url.clone(),
            download_url: Some(webpage_url),
            title,
            thumbnail,
            raw_stream_url,
            stream_headers: HashMap::new(),
            suffix,
            is_live,
            use_stream_url,
        })
    }

    #[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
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
}

fn vod_credentials_from_live(creds: &LiveCredentials) -> VodCredentials {
    VodCredentials {
        bilibili_cookie: creds.bilibili_cookie.clone(),
        bilibili_cookie_file: creds.bilibili_cookie_file.clone(),
        douyin_cookie: creds.douyin_cookie.clone(),
        twitch_cookie: creds.twitch_cookie.clone(),
        ..VodCredentials::default()
    }
}

fn strip_cookie_headers(headers: HashMap<String, String>) -> HashMap<String, String> {
    headers
        .into_iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("cookie"))
        .collect()
}

fn apply_safe_probe_headers(
    mut req: reqwest::RequestBuilder,
    headers: &HashMap<String, String>,
) -> reqwest::RequestBuilder {
    // 严禁把 Cookie 发送到任意 CDN 清单或直链探测请求。
    if let Some(ua) = headers.get("User-Agent") {
        req = req.header(USER_AGENT, ua);
    }
    if let Some(referer) = headers.get("Referer") {
        req = req.header(REFERER, referer);
    }
    req
}

async fn is_live_hls_playlist(
    client: &reqwest::Client,
    manifest_url: &str,
    headers: &HashMap<String, String>,
) -> bool {
    let Ok(resp) = apply_safe_probe_headers(client.get(manifest_url), headers)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| e.without_url())
    else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    let Ok(text) = read_text_bounded(resp, MAX_VOD_M3U8_BYTES).await else {
        return false;
    };
    is_live_hls_manifest_text(&text)
}

fn is_live_hls_manifest_text(manifest: &str) -> bool {
    if !manifest.contains("#EXTM3U") {
        return false;
    }
    let has_endlist = manifest
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case("#EXT-X-ENDLIST"));
    let is_vod_type = manifest
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case("#EXT-X-PLAYLIST-TYPE:VOD"));
    !has_endlist && !is_vod_type
}

struct DirectReachability {
    content_length: Option<u64>,
    is_html: bool,
}

async fn verify_direct_progressive_reachable(
    client: &reqwest::Client,
    url: &str,
    headers: &HashMap<String, String>,
) -> Option<DirectReachability> {
    let resp = match apply_safe_probe_headers(client.head(url), headers)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| e.without_url())
    {
        Ok(r) if r.status().as_u16() == 405 || r.status().as_u16() == 501 => {
            apply_safe_probe_headers(client.get(url), headers)
                .header(RANGE, "bytes=0-0")
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .map_err(|e| e.without_url())
                .ok()?
        }
        Ok(r) => r,
        Err(_) => return None,
    };
    if !resp.status().is_success() && resp.status().as_u16() != 206 {
        return None;
    }
    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_html = content_type.contains("text/html") || content_type.contains("application/xhtml");
    let content_length = resp
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|len| *len > 0 && resp.status().as_u16() != 206);
    Some(DirectReachability {
        content_length,
        is_html,
    })
}

#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
fn build_ytdlp_info_command(url: &str) -> LiveResult<Command> {
    let url = validate_external_http_url(url)?;
    let mut command = tools::command("yt-dlp");
    command
        .stdin(Stdio::null())
        .arg("--dump-single-json")
        .arg("--skip-download")
        .arg("--ignore-errors")
        .arg("--extractor-retries")
        .arg("0")
        .arg("--no-warnings")
        .arg("--")
        .arg(url);
    Ok(command)
}

#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
fn build_streamlink_url_command(url: &str) -> LiveResult<Command> {
    let url = validate_external_http_url(url)?;
    let mut command = tools::command("streamlink");
    command
        .stdin(Stdio::null())
        .arg("--stream-url")
        .arg("--")
        .arg(url)
        .arg("best");
    Ok(command)
}

#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
fn parse_ytdlp_stdout(stdout: &[u8]) -> LiveResult<Option<Value>> {
    parse_ytdlp_stdout_with_label(stdout, "解析通用下载信息失败")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::live::{LiveCredentials, LiveOptions};
    use serde_json::json;

    fn command_args(command: &Command) -> Vec<String> {
        command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn live_request(url: &str) -> LiveRequest {
        LiveRequest {
            client: crate::http_client(),
            url: url.to_string(),
            name: "test".to_string(),
            options: LiveOptions::default(),
            credentials: LiveCredentials::default(),
        }
    }

    #[test]
    fn matches_http_urls() {
        let plugin = General::new();

        assert!(plugin.matches("https://example.com/live"));
        assert!(plugin.matches("http://example.com/video"));
        assert!(plugin.matches("http://[::1]:8080/live.flv"));
        assert!(!plugin.matches("rtmp://example.com/live"));
    }

    #[tokio::test]
    async fn rejects_flag_injection_whitespace_and_non_http_schemes() {
        let plugin = General::new();

        for malicious in [
            "--exec=id https://example.com",
            "-o /tmp/pwn https://example.com",
            "--config-locations=/etc/passwd",
            "https://example.com --exec=id",
            "https://example.com/live\n--exec=id",
            " https://example.com/live",
            "file:///etc/passwd",
            "ftp://example.com/video.mp4",
        ] {
            assert!(
                !plugin.matches(malicious),
                "General::matches must reject {malicious:?}"
            );
            assert!(
                plugin.check_stream(live_request(malicious)).await.is_err(),
                "General::check_stream must reject {malicious:?}"
            );
        }
    }

    #[tokio::test]
    async fn rejects_malicious_playlist_and_selection_urls() {
        let live = GeneralLive::new(live_request("https://example.com/channel"));

        for bad_entry in [
            json!({"_type": "url", "url": "--exec=calc"}),
            json!({"_type": "url", "webpage_url": "--exec=id https://example.com"}),
            json!({"_type": "url", "url": "-o/tmp/out"}),
            json!({"_type": "url", "webpage_url": "file:///etc/passwd"}),
        ] {
            assert!(
                live.resolve_entry(&bad_entry).await.is_err(),
                "resolve_entry must reject {bad_entry}"
            );
        }

        for bad_selection in [
            json!({"_type": "video", "webpage_url": "--exec=calc"}),
            json!({"_type": "video", "original_url": "file:///etc/passwd"}),
            json!({"_type": "video", "url": "--exec=id https://example.com"}),
        ] {
            assert!(
                live.selection(&bad_selection).is_err(),
                "selection must reject {bad_selection}"
            );
        }

        let bad_manifest = json!({
            "_type": "video",
            "webpage_url": "https://example.com/live",
            "live_status": "is_live",
            "manifest_url": "file:///etc/passwd",
            "formats": [{"protocol": "m3u8_native", "url": "--exec=calc"}],
        });
        let selection = live.selection(&bad_manifest).unwrap();
        assert!(!selection.use_stream_url);
        assert_eq!(selection.raw_stream_url, "https://example.com/live");
    }

    #[test]
    fn command_builders_place_double_dash_immediately_before_url() {
        let url = "https://example.com/live?foo=bar";

        let ytdlp_cmd = build_ytdlp_info_command(url).unwrap();
        let ytdlp_args = command_args(&ytdlp_cmd);
        let dash_pos = ytdlp_args.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(&ytdlp_args[dash_pos..], &["--", url]);
        assert!(dash_pos > 0);

        let streamlink_cmd = build_streamlink_url_command(url).unwrap();
        let streamlink_args = command_args(&streamlink_cmd);
        assert_eq!(streamlink_args, vec!["--stream-url", "--", url, "best"]);

        for invalid in ["--exec=id https://example.com", "-v", "file:///etc/passwd"] {
            assert!(build_ytdlp_info_command(invalid).is_err());
            assert!(build_streamlink_url_command(invalid).is_err());
        }
    }

    #[tokio::test]
    async fn pure_rust_general_classifies_live_hls_vod_hls_live_flv_vod_mp4_and_offline() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::{get, head};
        use axum::Router;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");

        let app = Router::new()
            .route(
                "/live.m3u8",
                get(|| async {
                    (
                        [(CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg1.ts\n",
                    )
                }),
            )
            .route(
                "/vod.m3u8",
                get(|| async {
                    (
                        [(CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg1.ts\n#EXT-X-ENDLIST\n",
                    )
                }),
            )
            .route(
                "/live.flv",
                head(|| async { ([(CONTENT_TYPE, "video/x-flv")], StatusCode::OK) }),
            )
            .route(
                "/clip.mp4",
                head(|| async {
                    (
                        [(CONTENT_TYPE, "video/mp4"), (CONTENT_LENGTH, "4096")],
                        StatusCode::OK,
                    )
                }),
            )
            .route("/offline.flv", head(|| async { StatusCode::NOT_FOUND.into_response() }));

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let run_pure = |path: &str| {
            let mut gl = GeneralLive::new(live_request(&format!("{base}{path}")));
            gl.force_pure_rust = true;
            async move { gl.check_stream().await.unwrap() }
        };

        // 1. Live HLS -> StreamGears
        let LiveStatus::Live { stream } = run_pure("/live.m3u8").await else {
            panic!("live.m3u8 should be Live");
        };
        assert!(matches!(stream.downloader_hint, DownloaderHint::StreamGears));
        assert_eq!(stream.raw_stream_url, format!("{base}/live.m3u8"));
        assert_eq!(stream.suffix, "m3u8");

        // 2. Finite HLS VOD -> YtDlp (NativeVod on mobile)
        let LiveStatus::Live { stream } = run_pure("/vod.m3u8").await else {
            panic!("vod.m3u8 should be Live (VOD)");
        };
        assert!(matches!(stream.downloader_hint, DownloaderHint::YtDlp));
        assert_eq!(stream.suffix, "mp4");

        // 3. Continuous HTTP-FLV (no Content-Length) -> StreamGears
        let LiveStatus::Live { stream } = run_pure("/live.flv").await else {
            panic!("live.flv should be Live");
        };
        assert!(matches!(stream.downloader_hint, DownloaderHint::StreamGears));
        assert_eq!(stream.suffix, "flv");

        // 4. Finite MP4 (with Content-Length) -> YtDlp
        let LiveStatus::Live { stream } = run_pure("/clip.mp4").await else {
            panic!("clip.mp4 should be Live (VOD)");
        };
        assert!(matches!(stream.downloader_hint, DownloaderHint::YtDlp));
        assert_eq!(stream.suffix, "mp4");

        // 5. Offline 404 .flv -> Offline (must NOT false-positive as Live!)
        assert!(matches!(run_pure("/offline.flv").await, LiveStatus::Offline));

        server.abort();
    }

    #[test]
    fn probe_and_stream_headers_never_forward_cookies_to_cdn() {
        let mut headers = HashMap::new();
        headers.insert("User-Agent".to_string(), "TestUA/1.0".to_string());
        headers.insert("Referer".to_string(), "https://example.com/".to_string());
        headers.insert("Cookie".to_string(), "SESSDATA=secret".to_string());
        headers.insert("cookie".to_string(), "bili_jct=secret2".to_string());
        headers.insert("COOKIE".to_string(), "token=secret3".to_string());

        let req = apply_safe_probe_headers(
            crate::http_client().get("https://cdn.example.com/live.m3u8"),
            &headers,
        )
        .build()
        .unwrap();
        assert_eq!(
            req.headers().get(USER_AGENT).and_then(|v| v.to_str().ok()),
            Some("TestUA/1.0")
        );
        assert_eq!(
            req.headers().get(REFERER).and_then(|v| v.to_str().ok()),
            Some("https://example.com/")
        );
        assert!(req.headers().get(reqwest::header::COOKIE).is_none());

        let stripped = strip_cookie_headers(headers);
        assert_eq!(stripped.get("User-Agent").map(String::as_str), Some("TestUA/1.0"));
        assert_eq!(
            stripped.get("Referer").map(String::as_str),
            Some("https://example.com/")
        );
        assert!(
            stripped
                .keys()
                .all(|k| !k.eq_ignore_ascii_case("cookie")),
            "stream_headers must never retain Cookie headers"
        );
    }
}
