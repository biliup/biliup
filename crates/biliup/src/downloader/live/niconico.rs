use super::{
    DownloaderHint, LiveError, LivePlugin, LiveRequest, LiveResult, LiveStatus, LiveStream,
    RuntimeOptions, StreamlinkOptions, StreamlinkPlatform, validate_external_http_url,
};
use crate::tools;
use async_trait::async_trait;
use chrono::Utc;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::process::Stdio;
use tokio::process::Command;

pub struct Niconico {
    re: Regex,
}

impl Default for Niconico {
    fn default() -> Self {
        Self::new()
    }
}

impl Niconico {
    pub fn new() -> Self {
        Self {
            re: Regex::new(r"^https?://(?:(?:www|m|live)\.)?nicovideo\.jp(?:[/?#]|$)").unwrap(),
        }
    }
}

#[async_trait]
impl LivePlugin for Niconico {
    fn name(&self) -> &'static str {
        "Niconico"
    }

    fn matches(&self, url: &str) -> bool {
        validate_external_http_url(url).is_ok() && self.re.is_match(url)
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        NiconicoLive::new(request).check_stream().await
    }
}

struct NiconicoLive {
    client: reqwest::Client,
    url: String,
    name: String,
    email: Option<String>,
    password: Option<String>,
    user_session: Option<String>,
    purge_credentials: Option<String>,
}

impl NiconicoLive {
    fn new(request: LiveRequest) -> Self {
        Self {
            client: request.client,
            url: request.url,
            name: request.name,
            email: request.credentials.niconico_email,
            password: request.credentials.niconico_password,
            user_session: request.credentials.niconico_user_session,
            purge_credentials: request.credentials.niconico_purge_credentials,
        }
    }

    async fn check_stream(&self) -> LiveResult<LiveStatus> {
        let url = validate_external_http_url(&self.url)?.to_string();
        if !self.streamlink_available().await? {
            return Ok(LiveStatus::Offline);
        }
        let title = self.title().await;

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name: self.name.clone(),
                url: url.clone(),
                title,
                date: Utc::now(),
                live_cover_url: String::new(),
                avatar_url: None,
                raw_stream_url: url.clone(),
                platform: "niconico".to_string(),
                stream_headers: HashMap::new(),
                suffix: "ts".to_string(),
                danmaku: None,
                downloader_hint: DownloaderHint::Streamlink,
                runtime_options: Some(RuntimeOptions::Streamlink(StreamlinkOptions {
                    url: Some(url),
                    platform: StreamlinkPlatform::Niconico {
                        email: self.email.clone(),
                        password: self.password.clone(),
                        user_session: self.user_session.clone(),
                        purge_credentials: self.purge_credentials.clone(),
                    },
                })),
            }),
        })
    }

    async fn streamlink_available(&self) -> LiveResult<bool> {
        if !tools::can_spawn_subprocesses() {
            return Err(niconico_subprocess_unavailable_error());
        }
        let mut command = self.build_streamlink_command()?;
        let output = command.output().await.map_err(|err| {
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) {
                niconico_streamlink_missing_error()
            } else {
                LiveError::custom(format!(
                    "运行 Niconico streamlink 失败，请确认已安装并在 PATH 中: {err}"
                ))
            }
        })?;

        Ok(output.status.success() && !String::from_utf8_lossy(&output.stdout).trim().is_empty())
    }

    fn build_streamlink_command(&self) -> LiveResult<Command> {
        let url = validate_external_http_url(&self.url)?;
        let mut command = tools::command("streamlink");
        command.stdin(Stdio::null()).arg("--stream-url");
        self.apply_streamlink_args(&mut command)?;
        command.arg("--").arg(url).arg("best");
        Ok(command)
    }

    fn apply_streamlink_args(&self, command: &mut Command) -> LiveResult<()> {
        if let Some(email) = self.email.as_deref().filter(|value| !value.is_empty()) {
            command.arg(format!("--niconico-email={email}"));
        }
        if let Some(password) = self.password.as_deref().filter(|value| !value.is_empty()) {
            command.arg(format!("--niconico-password={password}"));
        }
        if let Some(user_session) = self
            .user_session
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            command.arg(format!("--niconico-user-session={user_session}"));
        }
        if let Some(purge_credentials) = self
            .purge_credentials
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            if purge_credentials.starts_with('-') {
                return Err(LiveError::custom("无效的 Niconico purge-credentials 参数"));
            }
            command
                .arg("--niconico-purge-credentials")
                .arg(purge_credentials);
        }
        Ok(())
    }

    async fn title(&self) -> String {
        let Ok(response) = self
            .client
            .get(&self.url)
            .send()
            .await
            .map_err(|err| err.without_url())
        else {
            return self.name.clone();
        };
        let Ok(text) = response.text().await.map_err(|err| err.without_url()) else {
            return self.name.clone();
        };
        if let Some(title) = Regex::new(r#""name":"(.*?)","description":"(.*?)""#)
            .unwrap()
            .captures(&text)
            .map(|captures| captures[1].to_string())
        {
            return title;
        }
        extract_json_string(&text, "name").unwrap_or_else(|| self.name.clone())
    }
}

fn niconico_subprocess_unavailable_error() -> LiveError {
    LiveError::custom("Niconico 直播录制需要外部 streamlink，当前运行环境不支持启动外部子进程")
}

fn niconico_streamlink_missing_error() -> LiveError {
    LiveError::custom(
        "Niconico 直播录制需要 streamlink，当前环境未检测到可用的 streamlink，请安装后加入 PATH",
    )
}

fn extract_json_string(text: &str, key: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::live::{LiveCredentials, LiveOptions};

    #[tokio::test]
    async fn matches_and_streamlink_command_places_double_dash_before_url_and_stream() {
        let plugin = Niconico::new();
        let valid_url = "https://live.nicovideo.jp/watch/lv123456";
        assert!(plugin.matches(valid_url));

        for malicious in [
            "--niconico-password=x https://live.nicovideo.jp/watch/lv123456",
            "--exec=id https://example.com",
            "-o /tmp/pwn",
            "https://evil.example/?u=https://live.nicovideo.jp/watch/lv123456",
            "file:///etc/passwd",
        ] {
            assert!(!plugin.matches(malicious));
            let req = LiveRequest {
                client: crate::http_client(),
                url: malicious.to_string(),
                name: "nico".to_string(),
                options: LiveOptions::default(),
                credentials: LiveCredentials::default(),
            };
            assert!(plugin.check_stream(req).await.is_err());
        }

        let live = NiconicoLive::new(LiveRequest {
            client: crate::http_client(),
            url: valid_url.to_string(),
            name: "nico".to_string(),
            options: LiveOptions::default(),
            credentials: LiveCredentials {
                niconico_email: Some("user@example.com".into()),
                niconico_password: Some("-leading-dash-secret".into()),
                niconico_user_session: Some("session_token".into()),
                ..Default::default()
            },
        });
        let cmd = live.build_streamlink_command().unwrap();
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let dash_pos = args.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(&args[dash_pos..], &["--", valid_url, "best"]);
        assert!(args[..dash_pos].contains(&"--stream-url".to_string()));
        assert!(args[..dash_pos].contains(&"--niconico-password=-leading-dash-secret".to_string()));

        let bad_purge = NiconicoLive::new(LiveRequest {
            client: crate::http_client(),
            url: valid_url.to_string(),
            name: "nico".to_string(),
            options: LiveOptions::default(),
            credentials: LiveCredentials {
                niconico_purge_credentials: Some("--player=calc".into()),
                ..Default::default()
            },
        });
        assert!(bad_purge.build_streamlink_command().is_err());
    }

    #[test]
    fn matches_niconico_urls_with_start_anchor() {
        let plugin = Niconico::new();
        assert!(plugin.matches("https://live.nicovideo.jp/watch/lv123456"));
        assert!(plugin.matches("http://www.nicovideo.jp/watch/lv123456"));
        assert!(plugin.matches("https://nicovideo.jp"));
        assert!(!plugin.matches("nicovideo.jp/watch/lv123456"));
        assert!(!plugin.matches("https://example.com/?u=https://live.nicovideo.jp/watch/lv123456"));
        assert!(!plugin.matches("https://live.nicovideo.jp.evil.example/watch/lv123456"));
    }

    #[test]
    fn capability_errors_have_clear_platform_neutral_messages() {
        let no_spawn = niconico_subprocess_unavailable_error().to_string();
        assert!(no_spawn.contains("Niconico"));
        assert!(no_spawn.contains("streamlink"));
        assert!(!no_spawn.contains("移动端"));

        let missing = niconico_streamlink_missing_error().to_string();
        assert!(missing.contains("Niconico"));
        assert!(missing.contains("streamlink"));
        assert!(missing.contains("PATH"));
    }
}
