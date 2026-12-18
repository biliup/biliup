use super::{
    DownloaderHint, LiveError, LivePlugin, LiveRequest, LiveResult, LiveStatus, LiveStream,
    RuntimeOptions, YtDlpBackend, YtDlpOptions, media_ext_from_url, validate_external_http_url,
};
use crate::tools;
use async_trait::async_trait;
use chrono::Utc;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::process::Stdio;
use tokio::process::Command;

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
    url: String,
    name: String,
}

#[derive(Clone)]
struct GeneralSelection {
    webpage_url: String,
    download_url: Option<String>,
    title: String,
    thumbnail: String,
    raw_stream_url: String,
    suffix: String,
    is_live: bool,
    use_stream_url: bool,
}

impl GeneralLive {
    fn new(request: LiveRequest) -> Self {
        Self {
            url: request.url,
            name: request.name,
        }
    }

    async fn check_stream(&self) -> LiveResult<LiveStatus> {
        validate_external_http_url(&self.url)?;
        let info = self.extract_info(&self.url).await?;
        let selection = if let Some(info) = info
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
                suffix: media_ext_from_url(&raw_stream_url).unwrap_or_else(|| "flv".to_string()),
                raw_stream_url,
                is_live: true,
                use_stream_url: true,
            }
        } else {
            return Ok(LiveStatus::Offline);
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
                stream_headers: HashMap::new(),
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

    async fn extract_info(&self, url: &str) -> LiveResult<Option<Value>> {
        let mut command = build_ytdlp_info_command(url)?;
        let output = command.output().await.map_err(|err| {
            LiveError::custom(format!("运行 yt-dlp 失败，请确认已安装并在 PATH 中: {err}"))
        })?;

        if !output.status.success() {
            return Ok(None);
        }

        parse_ytdlp_stdout(&output.stdout)
    }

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
            suffix,
            is_live,
            use_stream_url,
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
}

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

fn parse_ytdlp_stdout(stdout: &[u8]) -> LiveResult<Option<Value>> {
    let stdout = String::from_utf8_lossy(stdout);
    let stdout = stdout.trim();
    if stdout.is_empty() || stdout == "null" {
        return Ok(None);
    }
    serde_json::from_str(stdout)
        .map(Some)
        .map_err(|err| LiveError::custom(format!("解析通用下载信息失败: {err}")))
}

fn string_field(entry: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        entry
            .get(*key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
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
            client: reqwest::Client::new(),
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
}
