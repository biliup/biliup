use super::types::*;
use async_trait::async_trait;

pub struct DirectVod;
impl Default for DirectVod { fn default() -> Self { Self::new() } }
impl DirectVod { pub fn new() -> Self { Self } }

#[async_trait]
impl VodPlugin for DirectVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "direct",
            name: "Direct",
            display_name: "直链 / HLS / 通用网页",
            example_urls: &["https://example.com/video.mp4", "https://example.com/master.m3u8"],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }
    fn matches(&self, _url: &str) -> bool { false }
    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        Err(VodError::UnsupportedUrl(request.url))
    }
}
