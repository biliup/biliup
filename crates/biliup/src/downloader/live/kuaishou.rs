use super::{
    DownloaderHint, LiveError, LivePlugin, LiveRequest, LiveResult, LiveStatus, LiveStream,
    media_ext_from_url,
};
use async_trait::async_trait;
use chrono::Utc;
use regex::Regex;
use reqwest::header::{COOKIE, HeaderMap, HeaderValue, REFERER, USER_AGENT};
use serde::Deserialize;
use std::collections::HashMap;
use url::Url;

const KUAISHOU_HOME_URL: &str = "https://live.kuaishou.com";
const KUAISHOU_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

pub struct Kuaishou {
    re: Regex,
}

impl Default for Kuaishou {
    fn default() -> Self {
        Self::new()
    }
}

impl Kuaishou {
    pub fn new() -> Self {
        Self {
            re: Regex::new(
                r"^(?:(?:https?://)?(?:(?:live|www|v)\.)?kuaishou\.com|(?:https?://)?(?:(?:livev)\.m\.)?chenzhongtech\.com)(?:[/?#]|$)",
            )
            .unwrap(),
        }
    }
}

#[async_trait]
impl LivePlugin for Kuaishou {
    fn name(&self) -> &'static str {
        "Kuaishou"
    }

    fn matches(&self, url: &str) -> bool {
        self.re.is_match(url)
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        KuaishouLive::new(request).check_stream().await
    }
}

struct KuaishouLive {
    client: reqwest::Client,
    url: String,
    name: String,
    cookie: Option<String>,
}

impl KuaishouLive {
    fn new(request: LiveRequest) -> Self {
        Self {
            client: request.client,
            url: request.url,
            name: request.name,
            cookie: request.options.kuaishou.cookie,
        }
    }

    async fn check_stream(&self) -> LiveResult<LiveStatus> {
        self.check_stream_with_base(KUAISHOU_HOME_URL).await
    }

    async fn check_stream_with_base(&self, base_url: &str) -> LiveResult<LiveStatus> {
        let room_id = self.resolve_room_id().await?;
        if self.get_room_page(&room_id, base_url).await?.is_none() {
            return Ok(LiveStatus::Offline);
        }
        let Some(live_stream) = self.get_room_info(&room_id, base_url).await? else {
            return Ok(LiveStatus::Offline);
        };
        let raw_stream_url = self.select_stream_url(&live_stream)?;
        let title = if live_stream.caption.is_empty() {
            room_id
        } else {
            live_stream.caption
        };

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name: self.name.clone(),
                url: self.url.clone(),
                title,
                date: Utc::now(),
                live_cover_url: live_stream.cover_url.unwrap_or_default(),
                avatar_url: None,
                suffix: media_ext_from_url(&raw_stream_url).unwrap_or_else(|| "flv".to_string()),
                raw_stream_url,
                platform: "kuaishou".to_string(),
                stream_headers: HashMap::from([
                    ("referer".to_string(), KUAISHOU_HOME_URL.to_string()),
                    ("user-agent".to_string(), KUAISHOU_USER_AGENT.to_string()),
                ]),
                danmaku: None,
                downloader_hint: DownloaderHint::StreamGears,
                runtime_options: None,
            }),
        })
    }

    fn headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(KUAISHOU_USER_AGENT));
        headers.insert(REFERER, HeaderValue::from_static(KUAISHOU_HOME_URL));
        if let Some(cookie) = &self.cookie
            && let Ok(cookie) = HeaderValue::from_str(cookie)
        {
            headers.insert(COOKIE, cookie);
        }
        headers
    }

    async fn resolve_room_id(&self) -> LiveResult<String> {
        if let Some(room_id) = extract_room_id(&self.url) {
            return Ok(room_id);
        }

        let resp = self
            .client
            .get(&self.url)
            .headers(self.headers())
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("解析快手跳转地址失败: {err}")))?;

        extract_room_id(resp.url().as_str()).ok_or_else(|| LiveError::custom("快手直播间地址错误"))
    }

    async fn get_room_page(&self, room_id: &str, base_url: &str) -> LiveResult<Option<String>> {
        let text = self
            .client
            .get(format!("{base_url}/u/{room_id}"))
            .headers(self.headers())
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("获取快手直播间页面失败: {err}")))?
            .text()
            .await
            .map_err(|err| LiveError::custom(format!("读取快手直播间页面失败: {err}")))?;

        if ["错误代码22", "主播尚未开播"]
            .iter()
            .any(|key| text.contains(key))
        {
            return Ok(None);
        }

        Ok(Some(text))
    }

    async fn get_room_info(
        &self,
        room_id: &str,
        base_url: &str,
    ) -> LiveResult<Option<KuaishouLiveStream>> {
        let response: KuaishouLiveDetailResponse = self
            .client
            .get(format!(
                "{base_url}/live_api/liveroom/livedetail?principalId={room_id}"
            ))
            .headers(self.headers())
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("获取快手直播间信息失败: {err}")))?
            .json()
            .await
            .map_err(|err| LiveError::custom(format!("解析快手直播间信息失败: {err}")))?;

        match response.data.result {
            1 => response
                .data
                .live_stream
                .map(Some)
                .ok_or_else(|| LiveError::custom("快手直播流数据为空")),
            22 | 671 => Ok(None),
            _ => Ok(None),
        }
    }

    fn select_stream_url(&self, live_stream: &KuaishouLiveStream) -> LiveResult<String> {
        live_stream
            .play_urls
            .first()
            .and_then(|play_url| play_url.adaptation_set.representation.last())
            .map(|representation| representation.url.clone())
            .filter(|url| !url.is_empty())
            .ok_or_else(|| LiveError::custom("快手可用直播流为空"))
    }
}

#[derive(Deserialize)]
struct KuaishouLiveDetailResponse {
    data: KuaishouRoomData,
}

#[derive(Deserialize)]
struct KuaishouRoomData {
    result: i32,
    #[serde(default, rename = "liveStream")]
    live_stream: Option<KuaishouLiveStream>,
}

#[derive(Deserialize)]
struct KuaishouLiveStream {
    #[serde(default)]
    caption: String,
    #[serde(default, rename = "coverUrl")]
    cover_url: Option<String>,
    #[serde(default, rename = "playUrls")]
    play_urls: Vec<KuaishouPlayUrl>,
}

#[derive(Deserialize)]
struct KuaishouPlayUrl {
    #[serde(rename = "adaptationSet")]
    adaptation_set: KuaishouAdaptationSet,
}

#[derive(Deserialize)]
struct KuaishouAdaptationSet {
    #[serde(default)]
    representation: Vec<KuaishouRepresentation>,
}

#[derive(Deserialize)]
struct KuaishouRepresentation {
    url: String,
}

fn extract_room_id(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let path = parsed.path();
    ["/profile/", "/fw/live/", "/u/"].iter().find_map(|marker| {
        path.split_once(marker)
            .and_then(|(_, rest)| rest.split('/').next())
            .and_then(|room_id| room_id.split('?').next())
            .filter(|room_id| !room_id.is_empty())
            .map(str::to_string)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::live::{LiveCredentials, LiveOptions};
    use std::time::Instant;

    #[test]
    fn matches_kuaishou_and_chenzhongtech_only_at_start() {
        let plugin = Kuaishou::new();
        assert!(plugin.matches("https://live.kuaishou.com/u/3x123456"));
        assert!(plugin.matches("kuaishou.com/profile/abc"));
        assert!(plugin.matches("https://livev.m.chenzhongtech.com/fw/live/3x123456"));
        assert!(!plugin.matches("https://example.com/?u=https://live.kuaishou.com/u/3x123456"));
        assert!(
            !plugin
                .matches("https://example.com/?u=https://livev.m.chenzhongtech.com/fw/live/3x123")
        );
    }

    #[tokio::test]
    async fn check_stream_polls_directly_without_stateless_warmup_sleep() {
        let app = axum::Router::new()
            .route(
                "/u/{id}",
                axum::routing::get(|| async { "<html>live</html>" }),
            )
            .route(
                "/live_api/liveroom/livedetail",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({
                        "data": {
                            "result": 1,
                            "liveStream": {
                                "caption": "测试直播",
                                "coverUrl": "https://cdn.example/cover.jpg",
                                "playUrls": [{
                                    "adaptationSet": {
                                        "representation": [
                                            {"url": "https://cdn.example/low.flv"},
                                            {"url": "https://cdn.example/origin.flv"}
                                        ]
                                    }
                                }]
                            }
                        }
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let live = KuaishouLive::new(LiveRequest {
            client: reqwest::Client::new(),
            url: "https://live.kuaishou.com/u/test_user".to_string(),
            name: "ks".to_string(),
            options: LiveOptions::default(),
            credentials: LiveCredentials::default(),
        });
        let started = Instant::now();
        let status = live.check_stream_with_base(&base_url).await.unwrap();
        assert!(
            started.elapsed().as_secs_f64() < 2.0,
            "check_stream should not sleep 3-4s on stateless warmup"
        );
        match status {
            LiveStatus::Live { stream } => {
                assert_eq!(stream.raw_stream_url, "https://cdn.example/origin.flv");
                assert_eq!(stream.title, "测试直播");
            }
            LiveStatus::Offline => panic!("expected live status"),
        }
        server.abort();
    }
}
