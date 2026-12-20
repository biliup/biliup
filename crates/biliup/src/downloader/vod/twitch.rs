use super::types::*;
use async_trait::async_trait;

pub struct TwitchVod;
impl Default for TwitchVod { fn default() -> Self { Self::new() } }
impl TwitchVod { pub fn new() -> Self { Self } }

#[async_trait]
impl VodPlugin for TwitchVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "twitch",
            name: "Twitch",
            display_name: "Twitch",
            example_urls: &["https://www.twitch.tv/videos/1234567890"],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }
    fn matches(&self, _url: &str) -> bool { false }
    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        Err(VodError::UnsupportedUrl(request.url))
    }
}
