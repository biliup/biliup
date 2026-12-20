//! CLI command definitions and `(serde_json::Value, String)` handlers for
//! discovery, search, trending, video reading/understanding, and user/social domains.

pub mod search_cli;
pub mod user_cli;
pub mod video_read_cli;

pub use search_cli::{
    SearchArgs, SearchFilterArgs, SearchSubcommand, TrendingArgs, TrendingSubcommand,
    execute_search, execute_trending,
};
pub use user_cli::{UserArgs, UserSubcommand, execute_user_bili, is_web_admin_action};
pub use video_read_cli::{SubtitleFormatArg, VideoArgs, VideoSubcommand, execute_video};

use biliup::bilibili_api::{BiliApiClient, BiliApiError, BiliApiResult};
use chrono::{FixedOffset, TimeZone};
use std::path::Path;

/// Builds a [`BiliApiClient`] from an optional cookie file.
///
/// When `allow_guest` is `true` and the cookie file does not exist, falls back
/// to unauthenticated guest mode (useful for public search/video/trending commands).
pub fn load_api_client(
    user_cookie: Option<&Path>,
    proxy: Option<&str>,
    allow_guest: bool,
) -> BiliApiResult<BiliApiClient> {
    match user_cookie {
        Some(path) if path.is_file() => BiliApiClient::from_cookie_file(path, proxy),
        Some(path) if !allow_guest => Err(BiliApiError::NotLoggedIn {
            code: -101,
            message: format!("未找到登录凭据文件: {}", path.display()),
        }),
        None if !allow_guest => Err(BiliApiError::NotLoggedIn {
            code: -101,
            message: "该命令需要登录 Cookie，请先执行 `biliup login`".into(),
        }),
        _ => BiliApiClient::new_guest(proxy),
    }
}

/// Formats large counters compactly for human-readable terminal output.
pub fn fmt_count(n: u64) -> String {
    if n >= 100_000_000 {
        format!("{:.2}亿", n as f64 / 100_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}万", n as f64 / 10_000.0)
    } else {
        n.to_string()
    }
}

/// Formats a duration in seconds as `MM:SS` or `HH:MM:SS`.
pub fn fmt_duration(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Formats a Unix timestamp in Asia/Shanghai (UTC+8).
pub fn fmt_timestamp(ts: i64) -> String {
    if ts <= 0 {
        return "-".into();
    }
    let tz = FixedOffset::east_opt(8 * 3600).expect("valid UTC+8 offset");
    tz.timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ts.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use biliup::bilibili_api::WbiSigner;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_api<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str) -> String + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = std::sync::Arc::new(handler);
        let handle = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = handler(path);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn format_helpers_and_load_client_work() {
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(12_300), "1.2万");
        assert_eq!(fmt_count(250_000_000), "2.50亿");
        assert_eq!(fmt_duration(65), "01:05");
        assert_eq!(fmt_duration(3661), "01:01:01");
        assert_eq!(fmt_timestamp(0), "-");
        assert_eq!(fmt_timestamp(1700000000), "2023-11-15 06:13");

        let guest = load_api_client(Some(Path::new("nonexistent_cookies.json")), None, true);
        assert!(guest.is_ok());
        assert!(!guest.unwrap().is_authenticated());

        let denied = load_api_client(Some(Path::new("nonexistent_cookies.json")), None, false);
        assert!(matches!(denied, Err(BiliApiError::NotLoggedIn { .. })));
    }

    #[tokio::test]
    async fn cli_handlers_return_json_and_text_and_write_subtitle_file() {
        let base_holder = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let base_srv = base_holder.clone();
        let (base, handle) = spawn_mock_api(move |path| {
            let srv = base_srv.lock().unwrap().clone();
            if path.starts_with("/x/web-interface/wbi/search/type") {
                r#"{"code":0,"data":{"numResults":1,"numPages":1,"result":[{"type":"video","bvid":"BV1cli12345","aid":1,"title":"<em class=\"keyword\">Rust</em> CLI","author":"UP","play":15000,"duration":"03:20"}]}}"#.into()
            } else if path.starts_with("/x/web-interface/ranking/v2") {
                r#"{"code":0,"data":{"list":[{"bvid":"BV1top12345","aid":2,"title":"热门第一","owner":{"mid":1,"name":"UP"},"stat":{"view":200000,"like":5000},"duration":90}]}}"#.into()
            } else if path.starts_with("/x/web-interface/view") {
                r#"{"code":0,"data":{"bvid":"BV1sub12345","aid":3,"cid":77,"title":"字幕测试","desc":"","pic":"","tid":188,"tname":"科技","duration":30,"pubdate":1700000000,"ctime":1700000000,"owner":{"mid":1,"name":"UP"},"stat":{},"pages":[{"cid":77,"page":1,"part":"P1","duration":30}]}}"#.into()
            } else if path.starts_with("/x/player/wbi/v2") {
                format!(r#"{{"code":0,"data":{{"subtitle":{{"subtitles":[{{"id":1,"lan":"zh-CN","lan_doc":"中文","subtitle_url":"{srv}/sub.json"}}]}},"view_points":[]}}}}"#)
            } else if path == "/sub.json" {
                r#"{"body":[{"from":0.0,"to":2.0,"content":"测试字幕"}]}"#.into()
            } else {
                r#"{"code":-404,"message":"missing"}"#.into()
            }
        })
        .await;
        *base_holder.lock().unwrap() = base.clone();

        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(base)
            .with_wbi_signer(WbiSigner::with_fixed_key("ea1db124af3c7062474693fa704f4ff8"))
            .with_fetch_guest_buvid(false)
            .with_allow_loopback_targets(true);

        let (sv, st) = execute_search(
            &client,
            SearchArgs {
                action: SearchSubcommand::Video(SearchFilterArgs {
                    keyword: "Rust".into(),
                    order: None,
                    days: None,
                    from_date: None,
                    to_date: None,
                    duration: None,
                    category: None,
                    page: 1,
                    page_size: 20,
                }),
            },
        )
        .await
        .unwrap();
        assert_eq!(sv["items"][0]["title"], "Rust CLI");
        assert!(st.contains("Rust CLI"));

        let (tv, tt) = execute_trending(
            &client,
            TrendingArgs {
                action: TrendingSubcommand::Rank {
                    category: Some("technology".into()),
                    rank_type: "all".into(),
                },
            },
        )
        .await
        .unwrap();
        assert_eq!(tv["count"], 1);
        assert!(tt.contains("热门第一"));

        let tmp = tempfile::tempdir().unwrap();
        let out_file = tmp.path().join("cap.vtt");
        let (vv, vt) = execute_video(
            &client,
            VideoArgs {
                action: VideoSubcommand::Subtitle {
                    target: "BV1sub12345".into(),
                    lang: None,
                    page: None,
                    format: SubtitleFormatArg::Vtt,
                    list: false,
                    output: Some(out_file.clone()),
                },
            },
        )
        .await
        .unwrap();
        assert_eq!(vv["line_count"], 1);
        assert!(vt.contains("已导出"));
        let written = std::fs::read_to_string(&out_file).unwrap();
        assert!(written.starts_with("WEBVTT\n\n"));
        assert!(written.contains("测试字幕"));

        let rejected = execute_user_bili(&client, UserSubcommand::List).await;
        assert!(matches!(rejected, Err(BiliApiError::InvalidInput(_))));
        let rejected_pw = execute_user_bili(
            &client,
            UserSubcommand::ResetPassword {
                username: "admin".into(),
            },
        )
        .await;
        assert!(matches!(rejected_pw, Err(BiliApiError::InvalidInput(_))));

        handle.abort();
    }
}
