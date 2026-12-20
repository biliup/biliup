use super::types::*;
use async_trait::async_trait;

pub struct TwitterVod;
impl Default for TwitterVod { fn default() -> Self { Self::new() } }
impl TwitterVod { pub fn new() -> Self { Self } }

#[async_trait]
impl VodPlugin for TwitterVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "twitter",
            name: "Twitter/X",
            display_name: "X (Twitter)",
            example_urls: &["https://x.com/user/status/1800000000000000000"],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }
    fn matches(&self, _url: &str) -> bool { false }
    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        Err(VodError::UnsupportedUrl(request.url))
    }
}
