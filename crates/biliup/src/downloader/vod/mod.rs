//! Multi-platform general video (VOD) extraction, quality selection, downloading,
//! and pure-Rust in-process MP4/fMP4 muxing for CLI, Desktop, Android, and iOS.

pub mod types;
pub mod muxer;
pub mod engine;

mod acfun;
mod bilibili;
mod direct;
mod douyin;
mod kuaishou;
mod tiktok;
mod twitch;
mod twitter;
mod vimeo;
mod weibo;
mod xiaohongshu;
mod youtube;

pub use acfun::AcfunVod;
pub use bilibili::BilibiliVod;
pub use direct::DirectVod;
pub use douyin::DouyinVod;
pub use engine::download_format;
pub use kuaishou::KuaishouVod;
pub use muxer::mux_isobmff_tracks;
pub use tiktok::TikTokVod;
pub use twitch::TwitchVod;
pub use twitter::TwitterVod;
pub use types::{
    CancelToken, ExternalMuxHook, ProgressCallback, VodCredentials, VodDownloadOptions,
    VodDownloadResult, VodError, VodFormat, VodInfo, VodPage, VodPlatformMeta, VodPlugin,
    VodProgress, VodRequest, VodResult, VodStage, VodStreamKind, format_quality_label,
    normalize_codec, parse_hls_master_qualities, select_format, sort_formats, validate_vod_url,
};
pub use vimeo::VimeoVod;
pub use weibo::WeiboVod;
pub use xiaohongshu::XiaohongshuVod;
pub use youtube::YouTubeVod;

use std::sync::{Arc, LazyLock};

static BUILTIN_VOD_PLUGINS: LazyLock<Vec<Arc<dyn VodPlugin>>> = LazyLock::new(|| {
    vec![
        Arc::new(BilibiliVod::new()),
        Arc::new(YouTubeVod::new()),
        Arc::new(DouyinVod::new()),
        Arc::new(TikTokVod::new()),
        Arc::new(TwitterVod::new()),
        Arc::new(TwitchVod::new()),
        Arc::new(AcfunVod::new()),
        Arc::new(KuaishouVod::new()),
        Arc::new(XiaohongshuVod::new()),
        Arc::new(WeiboVod::new()),
        Arc::new(VimeoVod::new()),
        Arc::new(DirectVod::new()),
    ]
});

/// Returns all built-in VOD extractors ordered from specific platforms to generic direct media.
pub fn builtin_vod_plugins() -> Vec<Arc<dyn VodPlugin>> {
    BUILTIN_VOD_PLUGINS.clone()
}

/// Returns metadata describing all supported VOD platforms (for CLI help & WebUI).
pub fn supported_vod_platforms() -> Vec<VodPlatformMeta> {
    BUILTIN_VOD_PLUGINS.iter().map(|p| p.meta()).collect()
}

/// Returns true when `url` matches a dedicated (non-generic Direct) VOD platform extractor.
pub fn matches_specific_vod_url(url: &str) -> bool {
    BUILTIN_VOD_PLUGINS
        .iter()
        .filter(|p| p.meta().id != "direct")
        .any(|p| p.matches(url))
}

/// Finds the first matching VOD plugin and extracts full video metadata + selectable formats.
pub async fn probe_vod(request: VodRequest) -> VodResult<VodInfo> {
    validate_vod_url(&request.url)?;
    let plugin = BUILTIN_VOD_PLUGINS
        .iter()
        .find(|p| p.matches(&request.url))
        .cloned()
        .ok_or_else(|| VodError::UnsupportedUrl(request.url.clone()))?;
    plugin.extract(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_vod_plugins_reuses_singleton_instances_across_calls() {
        let first = builtin_vod_plugins();
        let second = builtin_vod_plugins();
        assert_eq!(first.len(), 12);
        assert_eq!(first.len(), second.len());
        for (a, b) in first.iter().zip(second.iter()) {
            assert!(
                Arc::ptr_eq(a, b),
                "plugin {} should reuse cached Arc instance",
                a.meta().id
            );
        }
    }

    #[tokio::test]
    async fn probe_vod_future_is_send_across_tokio_spawn() {
        let handle = tokio::spawn(async move {
            let req = VodRequest {
                client: reqwest::Client::new(),
                url: "ftp://invalid.example/video.mp4".to_string(),
                page: None,
                credentials: VodCredentials::default(),
            };
            probe_vod(req).await
        });
        let res = handle.await.unwrap();
        assert!(matches!(res, Err(VodError::UnsupportedUrl(_))));
    }
}
