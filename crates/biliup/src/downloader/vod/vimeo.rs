use super::types::*;
use async_trait::async_trait;

pub struct VimeoVod;
impl Default for VimeoVod { fn default() -> Self { Self::new() } }
impl VimeoVod { pub fn new() -> Self { Self } }

#[async_trait]
impl VodPlugin for VimeoVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "vimeo",
            name: "Vimeo",
            display_name: "Vimeo",
            example_urls: &["https://vimeo.com/76979871"],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }
    fn matches(&self, _url: &str) -> bool { false }
    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        Err(VodError::UnsupportedUrl(request.url))
    }
}
