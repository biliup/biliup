use super::types::*;
use async_trait::async_trait;

pub struct KuaishouVod;
impl Default for KuaishouVod { fn default() -> Self { Self::new() } }
impl KuaishouVod { pub fn new() -> Self { Self } }

#[async_trait]
impl VodPlugin for KuaishouVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "kuaishou",
            name: "Kuaishou",
            display_name: "快手",
            example_urls: &["https://www.kuaishou.com/short-video/3xabcdef"],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }
    fn matches(&self, _url: &str) -> bool { false }
    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        Err(VodError::UnsupportedUrl(request.url))
    }
}
