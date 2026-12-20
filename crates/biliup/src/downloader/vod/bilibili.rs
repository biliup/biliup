use super::types::*;
use async_trait::async_trait;

pub struct BilibiliVod;
impl Default for BilibiliVod { fn default() -> Self { Self::new() } }
impl BilibiliVod { pub fn new() -> Self { Self } }

#[async_trait]
impl VodPlugin for BilibiliVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "bilibili",
            name: "Bilibili",
            display_name: "哔哩哔哩",
            example_urls: &["https://www.bilibili.com/video/BV1xx411c7mD"],
            supports_quality_selection: true,
            supports_multi_page: true,
        }
    }
    fn matches(&self, _url: &str) -> bool { false }
    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        Err(VodError::UnsupportedUrl(request.url))
    }
}
