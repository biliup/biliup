//! 给非超管看的配置与主播数据脱敏。
//!
//! 配置按字段**白名单**输出：不在名单里的键一律置 `null`，所以新增的配置字段默认不外露，
//! 要让操作员 / 只读用户看到必须显式加进来。

use crate::server::config::Config;
use serde_json::Value;

/// 非超管可见的全局配置字段：都是录制与投稿参数，不含凭据、路径形式的凭据或钩子。
/// Fleet 也只下发这些字段（D11），名单外的键只留在各节点本地。
pub const VISIBLE_CONFIG_KEYS: &[&str] = &[
    "downloader",
    "recording_dir",
    "sync_save_dir",
    "ffmpeg_path",
    "render_fonts_dir",
    "file_size",
    "segment_time",
    "filtering_threshold",
    "filename_prefix",
    "segment_processor_parallel",
    "uploader",
    "submit_api",
    "lines",
    "threads",
    "max_upload_limit",
    "max_rate_limit_retries",
    "delay",
    "event_loop_interval",
    "checker_sleep",
    "pool1_size",
    "pool2_size",
    "live_merge_minutes",
    "retention_hours",
    "min_free_space",
    "preview_transport",
    "preview_max_minutes",
    "use_live_cover",
    "douyu_cdn",
    "douyu_force_hs",
    "douyu_danmaku",
    "douyu_rate",
    "douyu_codec",
    "douyu_disable_interactive_game",
    "huya_cdn",
    "huya_cdn_fallback",
    "huya_danmaku",
    "huya_max_ratio",
    "huya_protocol",
    "huya_imgplus",
    "huya_mobile_api",
    "huya_codec",
    "douyin_danmaku",
    "douyin_quality",
    "douyin_protocol",
    "douyin_double_screen",
    "douyin_true_origin",
    "cc_protocol",
    "kila_protocol",
    "bilibili_danmaku",
    "bilibili_danmaku_detail",
    "bilibili_danmaku_raw",
    "bilibili_danmaku_preview",
    "bili_protocol",
    "bili_cdn",
    "bili_force_source",
    "bili_liveapi",
    "bili_fallback_api",
    "bili_cdn_fallback",
    "bili_hls_transcode_timeout",
    "bili_replace_cn01",
    "bili_qn",
    "bili_anonymous_origin",
    "youtube_prefer_vcodec",
    "youtube_prefer_acodec",
    "youtube_max_resolution",
    "youtube_max_videosize",
    "youtube_after_date",
    "youtube_before_date",
    "youtube_enable_download_live",
    "youtube_enable_download_playback",
    "youtube_danmaku",
    "ytb_danmaku",
    "twitch_danmaku",
    "twitch_disable_ads",
    "twitcasting_danmaku",
    "twitcasting_quality",
    "loggers_level",
];

/// 主播上等同服务器 shell 的字段：没有 `streamer.hooks` 的人看不到，保存时也改不动。
pub const STREAMER_HOOK_KEYS: &[&str] = &[
    "override",
    "preprocessor",
    "segment_processor",
    "downloaded_processor",
    "postprocessor",
    "opt_args",
];

/// 自动切片的 API key 对所有人都只给掩码（包括有 `config.edit` 的人），保存时收到掩码保留原值，
/// 见 [`crate::server::auto_clip::settings`]。所有返回配置的接口在输出前都要调它。
pub fn mask_api_keys(config: &mut Config) {
    if let Some(auto_clip) = &mut config.auto_clip {
        *auto_clip = auto_clip.masked();
    }
}

pub fn config(config: &impl serde::Serialize) -> Value {
    let mut value = serde_json::to_value(config).unwrap_or(Value::Null);
    if let Value::Object(map) = &mut value {
        for (key, field) in map.iter_mut() {
            if !VISIBLE_CONFIG_KEYS.contains(&key.as_str()) {
                *field = Value::Null;
            }
        }
    }
    value
}

pub fn streamer_hooks(streamer: &mut Value) {
    if let Value::Object(map) = streamer {
        for key in STREAMER_HOOK_KEYS {
            if let Some(field) = map.get_mut(*key) {
                *field = Value::Null;
            }
        }
    }
}

pub fn upload_template(template: &mut Value) {
    if let Value::Object(map) = template {
        for key in ["user_cookie", "cover_path"] {
            if let Some(field) = map.get_mut(key) {
                *field = Value::Null;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::config::{Config, UserConfig};

    #[test]
    fn upload_template_hides_credentials_and_local_paths() {
        let mut template = serde_json::json!({
            "user_cookie": "/data/secret.json",
            "cover_path": "/srv/private-cover.jpg",
            "template_name": "public"
        });
        upload_template(&mut template);
        assert_eq!(template["user_cookie"], Value::Null);
        assert_eq!(template["cover_path"], Value::Null);
        assert_eq!(template["template_name"], "public");
    }

    #[test]
    fn secrets_are_hidden_and_ordinary_settings_are_kept() {
        let config = Config {
            kuaishou_cookie: Some("ks-secret".into()),
            twitcasting_password: Some("tc-secret".into()),
            preview_transport: Some(crate::server::config::PreviewTransport::Direct),
            max_upload_limit: Some(3),
            user: Some(UserConfig {
                bili_cookie: Some("SESSDATA=secret".into()),
                douyin_cookie: Some("dy-secret".into()),
                niconico_password: Some("nico-secret".into()),
                ..Default::default()
            }),
            ..Config::default()
        };
        let redacted = super::config(&config);
        let text = redacted.to_string();
        for secret in [
            "ks-secret",
            "tc-secret",
            "SESSDATA",
            "dy-secret",
            "nico-secret",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert_eq!(redacted["user"], Value::Null);
        assert_eq!(redacted["streamers"], Value::Null);
        assert_eq!(redacted["preview_transport"], "direct");
        assert_eq!(redacted["pool1_size"], 5);
        assert_eq!(redacted["max_upload_limit"], 3);
        // 键本身保留，前端按同一套字段渲染
        assert!(
            redacted
                .as_object()
                .unwrap()
                .contains_key("kuaishou_cookie")
        );
    }

    #[test]
    fn auto_clip_keys_are_masked_and_hidden_from_non_admins() {
        use crate::server::auto_clip::settings::AutoClipConfig;
        let secret = "sk-secret-0123456789";
        let mut config = Config {
            auto_clip: Some(
                AutoClipConfig::builder()
                    .base_url("https://api.example.com/v1".into())
                    .api_key(secret.into())
                    .build(),
            ),
            ..Config::default()
        };
        mask_api_keys(&mut config);
        let full = serde_json::to_string(&config).unwrap();
        assert!(
            !full.contains(secret) && full.contains("sk-…6789"),
            "{full}"
        );
        assert_eq!(super::config(&config)["auto_clip"], Value::Null);

        let mut untouched = Config::default();
        mask_api_keys(&mut untouched);
        assert_eq!(untouched, Config::default());
    }

    #[test]
    fn unknown_fields_default_to_hidden() {
        let redacted = super::config(&serde_json::json!({
            "pool1_size": 5,
            "some_future_token": "secret"
        }));
        assert_eq!(redacted["pool1_size"], 5);
        assert_eq!(redacted["some_future_token"], Value::Null);
    }

    #[test]
    fn streamer_hooks_are_removed() {
        let mut streamer = serde_json::json!({
            "id": 1,
            "remark": "a",
            "override": {"downloader": "ffmpeg"},
            "postprocessor": [{"run": "rclone copy"}],
            "opt_args": ["-ss", "00:00:16"],
        });
        streamer_hooks(&mut streamer);
        assert_eq!(streamer["override"], Value::Null);
        assert_eq!(streamer["postprocessor"], Value::Null);
        assert_eq!(streamer["opt_args"], Value::Null);
        assert_eq!(streamer["remark"], "a");
    }
}
