use super::types::*;
use async_trait::async_trait;

pub struct WeiboVod;
impl Default for WeiboVod { fn default() -> Self { Self::new() } }
impl WeiboVod { pub fn new() -> Self { Self } }

#[async_trait]
impl VodPlugin for WeiboVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "weibo",
            name: "Weibo",
            display_name: "微博",
            example_urls: &["https://weibo.com/tv/show/1034:4900000000000000"],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }
    fn matches(&self, _url: &str) -> bool { false }
    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        Err(VodError::UnsupportedUrl(request.url))
    }
}
