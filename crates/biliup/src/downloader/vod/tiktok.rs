use super::types::*;
use async_trait::async_trait;

pub struct TikTokVod;
impl Default for TikTokVod { fn default() -> Self { Self::new() } }
impl TikTokVod { pub fn new() -> Self { Self } }

#[async_trait]
impl VodPlugin for TikTokVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "tiktok",
            name: "TikTok",
            display_name: "TikTok",
            example_urls: &["https://www.tiktok.com/@user/video/7000000000000000000"],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }
    fn matches(&self, _url: &str) -> bool { false }
    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        Err(VodError::UnsupportedUrl(request.url))
    }
}
