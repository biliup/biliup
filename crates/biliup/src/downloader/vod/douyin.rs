use super::types::*;
use async_trait::async_trait;

pub struct DouyinVod;
impl Default for DouyinVod { fn default() -> Self { Self::new() } }
impl DouyinVod { pub fn new() -> Self { Self } }

#[async_trait]
impl VodPlugin for DouyinVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "douyin",
            name: "Douyin",
            display_name: "抖音",
            example_urls: &["https://www.douyin.com/video/7000000000000000000"],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }
    fn matches(&self, _url: &str) -> bool { false }
    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        Err(VodError::UnsupportedUrl(request.url))
    }
}
