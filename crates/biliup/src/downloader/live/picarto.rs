use super::{
    BatchCheckRequest, DownloaderHint, LiveError, LivePlugin, LiveRequest, LiveResult, LiveStatus,
    LiveStream, media_ext_from_url,
};
use async_trait::async_trait;
use chrono::Utc;
use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;

const PICARTO_API_CHANNEL: &str = "https://ptvintern.picarto.tv/api/channel/detail";
const PICARTO_HLS_URL: &str = "https://{origin}.picarto.tv/stream/hls/{stream_name}/index.m3u8";
/// 批量检测的 explore 接口：按观看人数倒序、每页 100 条、含成人内容。
const PICARTO_API_EXPLORE: &str = "https://ptvintern.picarto.tv/api/explore?first=100&page={page}&filter_params%5Badult%5D=true&order_by%5Bfield%5D=viewers&order_by%5Border%5D=DESC&type=stream";
const PICARTO_MAX_EXPLORE_PAGES: u32 = 10;

pub struct Picarto {
    re: Regex,
}

impl Default for Picarto {
    fn default() -> Self {
        Self::new()
    }
}

impl Picarto {
    pub fn new() -> Self {
        Self {
            re: Regex::new(r"^(?:https?://)?(?:www\.)?picarto\.tv/(?P<id>[^/?&#]+)").unwrap(),
        }
    }
}

#[async_trait]
impl LivePlugin for Picarto {
    fn name(&self) -> &'static str {
        "Picarto"
    }

    fn matches(&self, url: &str) -> bool {
        self.re.is_match(url)
    }

    async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
        PicartoLive::new(request).check_stream().await
    }

    fn supports_batch_check(&self) -> bool {
        true
    }

    /// 批量检测：分页拉取 explore 列表（当前正在直播的频道），
    /// 返回其中用户名命中待检测 URL 的那些 URL（对齐 picarto.py:61-78）。
    async fn batch_check(&self, request: BatchCheckRequest) -> LiveResult<Vec<String>> {
        self.batch_check_with_template(request, PICARTO_API_EXPLORE)
            .await
    }
}

impl Picarto {
    async fn batch_check_with_template(
        &self,
        request: BatchCheckRequest,
        explore_template: &str,
    ) -> LiveResult<Vec<String>> {
        // 用户名（小写）-> 原始待检测 URL，便于用 explore 结果反查
        let mut wanted: HashMap<String, String> = HashMap::new();
        for url in &request.urls {
            if let Some(name) = self.username_of(url) {
                wanted.insert(name.to_lowercase(), url.clone());
            }
        }
        if wanted.is_empty() {
            return Ok(Vec::new());
        }

        let mut live_urls = Vec::new();
        let mut page = 1u32;
        loop {
            let explore: PicartoExplore = request
                .client
                .get(explore_template.replace("{page}", &page.to_string()))
                .send()
                .await
                .map_err(|err| LiveError::custom(format!("获取 Picarto explore 失败: {err}")))?
                .json()
                .await
                .map_err(|err| LiveError::custom(format!("解析 Picarto explore 失败: {err}")))?;

            if explore.data.is_empty() {
                break;
            }

            for entry in &explore.data {
                if let Some(url) = wanted.remove(&entry.name.to_lowercase()) {
                    live_urls.push(url);
                }
            }

            let has_next_page = explore
                .next_page_url
                .as_deref()
                .is_some_and(|next| !next.trim().is_empty());
            if wanted.is_empty() || !has_next_page || page >= PICARTO_MAX_EXPLORE_PAGES {
                break;
            }
            page += 1;
        }

        Ok(live_urls)
    }

    fn username_of(&self, url: &str) -> Option<String> {
        self.re
            .captures(url)
            .and_then(|caps| caps.name("id"))
            .map(|m| m.as_str().to_string())
    }
}

struct PicartoLive {
    client: reqwest::Client,
    url: String,
    name: String,
}

impl PicartoLive {
    fn new(request: LiveRequest) -> Self {
        Self {
            client: request.client,
            url: request.url,
            name: request.name,
        }
    }

    async fn check_stream(&self) -> LiveResult<LiveStatus> {
        let username = self.username()?;
        let response = self.channel_detail(&username).await?;
        let Some(channel) = response.channel else {
            return Ok(LiveStatus::Offline);
        };
        if channel.private {
            return Ok(LiveStatus::Offline);
        }

        let Some(loadbalancer) = response.get_load_balancer_url else {
            return Ok(LiveStatus::Offline);
        };
        let Some(multistreams) = response.get_multi_streams else {
            return Ok(LiveStatus::Offline);
        };
        let Some(stream) = multistreams
            .streams
            .into_iter()
            .find(|stream| stream.channel_id == channel.id)
        else {
            return Ok(LiveStatus::Offline);
        };

        let raw_stream_url = PICARTO_HLS_URL
            .replace("{origin}", &loadbalancer.origin)
            .replace("{stream_name}", &stream.stream_name);
        let title = channel.title.unwrap_or(username);

        Ok(LiveStatus::Live {
            stream: Box::new(LiveStream {
                name: self.name.clone(),
                url: self.url.clone(),
                title,
                date: Utc::now(),
                live_cover_url: stream.thumbnail_image.unwrap_or_default(),
                avatar_url: None,
                suffix: media_ext_from_url(&raw_stream_url).unwrap_or_else(|| "m3u8".to_string()),
                raw_stream_url,
                platform: "picarto".to_string(),
                stream_headers: HashMap::new(),
                danmaku: None,
                downloader_hint: DownloaderHint::StreamGears,
                runtime_options: None,
            }),
        })
    }

    fn username(&self) -> LiveResult<String> {
        Regex::new(r"^(?:https?://)?(?:www\.)?picarto\.tv/([^/?&#]+)")
            .unwrap()
            .captures(&self.url)
            .map(|captures| captures[1].to_string())
            .ok_or_else(|| LiveError::custom("Picarto 直播间地址错误"))
    }

    async fn channel_detail(&self, username: &str) -> LiveResult<PicartoResponse> {
        self.client
            .get(format!("{PICARTO_API_CHANNEL}/{username}"))
            .send()
            .await
            .map_err(|err| LiveError::custom(format!("获取 Picarto 直播间信息失败: {err}")))?
            .json()
            .await
            .map_err(|err| LiveError::custom(format!("解析 Picarto 直播间信息失败: {err}")))
    }
}

#[derive(Deserialize)]
struct PicartoResponse {
    channel: Option<PicartoChannel>,
    #[serde(rename = "getLoadBalancerUrl")]
    get_load_balancer_url: Option<PicartoLoadBalancer>,
    #[serde(rename = "getMultiStreams")]
    get_multi_streams: Option<PicartoMultiStreams>,
}

#[derive(Deserialize)]
struct PicartoChannel {
    id: i64,
    #[serde(default)]
    private: bool,
    title: Option<String>,
}

#[derive(Deserialize)]
struct PicartoLoadBalancer {
    origin: String,
}

#[derive(Deserialize)]
struct PicartoMultiStreams {
    #[serde(default)]
    streams: Vec<PicartoStream>,
}

#[derive(Deserialize)]
struct PicartoStream {
    #[serde(rename = "channelId")]
    channel_id: i64,
    stream_name: String,
    thumbnail_image: Option<String>,
}

#[derive(Deserialize)]
struct PicartoExplore {
    #[serde(default)]
    data: Vec<PicartoExploreEntry>,
    #[serde(default)]
    next_page_url: Option<String>,
}

#[derive(Deserialize)]
struct PicartoExploreEntry {
    #[serde(default)]
    name: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::live::{LiveCredentials, LiveOptions};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn matches_picarto_urls_with_start_anchor() {
        let plugin = Picarto::new();
        assert!(plugin.matches("https://picarto.tv/ArtistOne"));
        assert!(plugin.matches("https://www.picarto.tv/ArtistOne?tab=about#live"));
        assert!(plugin.matches("picarto.tv/ArtistOne"));
        assert!(!plugin.matches("https://example.com/?u=https://picarto.tv/ArtistOne"));
        assert_eq!(
            plugin.username_of("https://picarto.tv/ArtistOne#chat"),
            Some("ArtistOne".to_string())
        );
    }

    #[tokio::test]
    async fn batch_check_stops_on_empty_string_next_page_and_caps_offline_pages() {
        let empty_next_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = empty_next_hits.clone();
        let app = axum::Router::new().route(
            "/explore",
            axum::routing::get(move || {
                let hits = hits_clone.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "data": [{"name": "someone_else"}],
                        "next_page_url": "   "
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let plugin = Picarto::new();
        let res = plugin
            .batch_check_with_template(
                BatchCheckRequest {
                    client: reqwest::Client::new(),
                    urls: vec!["https://picarto.tv/offline_artist".to_string()],
                    options: LiveOptions::default(),
                    credentials: LiveCredentials::default(),
                },
                &format!("{origin}/explore?page={{page}}"),
            )
            .await
            .unwrap();
        assert!(res.is_empty());
        assert_eq!(empty_next_hits.load(Ordering::SeqCst), 1);
        server.abort();

        let endless_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = endless_hits.clone();
        let endless_app = axum::Router::new().route(
            "/explore",
            axum::routing::get(move || {
                let hits = hits_clone.clone();
                async move {
                    let page = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    axum::Json(serde_json::json!({
                        "data": [{"name": format!("other_{page}")}],
                        "next_page_url": format!("https://ptvintern.picarto.tv/api/explore?page={}", page + 1)
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, endless_app).await.unwrap();
        });

        let res = plugin
            .batch_check_with_template(
                BatchCheckRequest {
                    client: reqwest::Client::new(),
                    urls: vec!["https://picarto.tv/never_online".to_string()],
                    options: LiveOptions::default(),
                    credentials: LiveCredentials::default(),
                },
                &format!("{origin}/explore?page={{page}}"),
            )
            .await
            .unwrap();
        assert!(res.is_empty());
        assert_eq!(
            endless_hits.load(Ordering::SeqCst),
            PICARTO_MAX_EXPLORE_PAGES as usize
        );
        server.abort();
    }
}
