use super::types::*;
use async_trait::async_trait;

pub struct YouTubeVod;
impl Default for YouTubeVod { fn default() -> Self { Self::new() } }
impl YouTubeVod { pub fn new() -> Self { Self } }

#[async_trait]
impl VodPlugin for YouTubeVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "youtube",
            name: "YouTube",
            display_name: "YouTube",
            example_urls: &["https://www.youtube.com/watch?v=dQw4w9WgXcQ"],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }
    fn matches(&self, _url: &str) -> bool { false }
    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        Err(VodError::UnsupportedUrl(request.url))
    }
}
