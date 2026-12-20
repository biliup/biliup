use super::types::*;
use async_trait::async_trait;

pub struct XiaohongshuVod;
impl Default for XiaohongshuVod { fn default() -> Self { Self::new() } }
impl XiaohongshuVod { pub fn new() -> Self { Self } }

#[async_trait]
impl VodPlugin for XiaohongshuVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "xiaohongshu",
            name: "Xiaohongshu",
            display_name: "小红书",
            example_urls: &["https://www.xiaohongshu.com/explore/650000000000000000000000"],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }
    fn matches(&self, _url: &str) -> bool { false }
    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        Err(VodError::UnsupportedUrl(request.url))
    }
}
