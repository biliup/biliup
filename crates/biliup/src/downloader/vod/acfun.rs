use super::types::*;
use async_trait::async_trait;

pub struct AcfunVod;
impl Default for AcfunVod { fn default() -> Self { Self::new() } }
impl AcfunVod { pub fn new() -> Self { Self } }

#[async_trait]
impl VodPlugin for AcfunVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "acfun",
            name: "AcFun",
            display_name: "AcFun",
            example_urls: &["https://www.acfun.cn/v/ac12345678"],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }
    fn matches(&self, _url: &str) -> bool { false }
    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        Err(VodError::UnsupportedUrl(request.url))
    }
}
