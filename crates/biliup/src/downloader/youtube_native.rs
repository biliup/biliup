//! Pure-Rust YouTube Innertube + HTML resolver shared by `vod/youtube.rs` and `live/youtube.rs`.
//!
//! Enables full YouTube Live HLS, Channel `/live` / `/streams` / `/videos`, Playlist, and
//! RSS entry resolution on Android, iOS, and desktop environments without requiring `yt-dlp`.

use crate::ReqwestClientBuilderExt;
use crate::downloader::live::{LiveError, LiveResult, validate_external_http_url};
use crate::downloader::vod::types::{
    MAX_SHORT_LINK_HOPS, MAX_VOD_M3U8_BYTES, MAX_VOD_RESPONSE_BYTES, VodError, VodResult,
    VodStreamKind, effective_height, extract_balanced_json, normalize_codec,
    parse_hls_master_qualities, read_json_bounded, read_text_bounded,
};
use regex::Regex;
use reqwest::Client;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, COOKIE, LOCATION, ORIGIN, REFERER, USER_AGENT};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{debug, warn};
use url::Url;

pub(crate) const DEFAULT_YOUTUBE_BASE: &str = "https://www.youtube.com";
pub(crate) const DEFAULT_YOUTUBE_ORIGIN: &str = "https://www.youtube.com";
pub(crate) const WEB_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

const CONSENT_COOKIE: &str = "CONSENT=YES+cb";
const MAX_COOKIE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy)]
pub(crate) struct InnertubeClient {
    pub(crate) name: &'static str,
    pub(crate) version: &'static str,
    pub(crate) client_id_header: &'static str,
    pub(crate) user_agent: &'static str,
}

/// Ordered Innertube client profiles for VOD extraction (`ANDROID_VR` first for clean ISO-BMFF DASH).
pub(crate) const INNERTUBE_CLIENTS: &[InnertubeClient] = &[
    InnertubeClient {
        name: "ANDROID_VR",
        version: "1.60.19",
        client_id_header: "28",
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.60.19 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
    },
    InnertubeClient {
        name: "IOS",
        version: "20.10.4",
        client_id_header: "5",
        user_agent: "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
    },
    InnertubeClient {
        name: "ANDROID",
        version: "20.10.38",
        client_id_header: "3",
        user_agent: "com.google.android.youtube/20.10.38 (Linux; U; Android 14) gzip",
    },
    InnertubeClient {
        name: "TVHTML5_SIMPLY_EMBEDDED_PLAYER",
        version: "2.0",
        client_id_header: "85",
        user_agent: WEB_USER_AGENT,
    },
];

/// Ordered Innertube client profiles for Live stream resolution (`IOS` first because Apple HLS
/// manifests are consistently populated in `streamingData.hlsManifestUrl`).
const LIVE_INNERTUBE_CLIENTS: &[InnertubeClient] = &[
    INNERTUBE_CLIENTS[1], // IOS
    INNERTUBE_CLIENTS[0], // ANDROID_VR
    INNERTUBE_CLIENTS[2], // ANDROID
    INNERTUBE_CLIENTS[3], // TVHTML5_SIMPLY_EMBEDDED_PLAYER
];

pub(crate) fn build_innertube_payload(client: InnertubeClient, video_id: &str) -> Value {
    let client_obj = match client.name {
        "ANDROID_VR" => json!({
            "clientName": client.name,
            "clientVersion": client.version,
            "deviceMake": "Oculus",
            "deviceModel": "Quest 3",
            "osName": "Android",
            "osVersion": "12L",
            "androidSdkVersion": 32,
            "hl": "en",
            "gl": "US",
            "userAgent": client.user_agent,
        }),
        "IOS" => json!({
            "clientName": client.name,
            "clientVersion": client.version,
            "deviceMake": "Apple",
            "deviceModel": "iPhone16,2",
            "osName": "iPhone",
            "osVersion": "18.3.2.22D82",
            "hl": "en",
            "gl": "US",
            "userAgent": client.user_agent,
        }),
        "ANDROID" => json!({
            "clientName": client.name,
            "clientVersion": client.version,
            "androidSdkVersion": 34,
            "osName": "Android",
            "osVersion": "14",
            "hl": "en",
            "gl": "US",
            "userAgent": client.user_agent,
        }),
        "TVHTML5_SIMPLY_EMBEDDED_PLAYER" => json!({
            "clientName": client.name,
            "clientVersion": client.version,
            "hl": "en",
            "gl": "US",
        }),
        _ => json!({
            "clientName": client.name,
            "clientVersion": client.version,
            "hl": "en",
            "gl": "US",
        }),
    };

    let mut context = json!({ "client": client_obj });
    if client.name == "TVHTML5_SIMPLY_EMBEDDED_PLAYER" {
        context["thirdParty"] = json!({ "embedUrl": "https://www.youtube.com/" });
    }

    json!({
        "videoId": video_id,
        "context": context,
        "contentCheckOk": true,
        "racyCheckOk": true,
    })
}

pub(crate) fn is_valid_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn is_valid_channel_id(s: &str) -> bool {
    s.len() == 24
        && s.starts_with("UC")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn extract_video_id(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw.trim()).ok()?;
    let host = parsed.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();

    if host == "youtu.be" || host == "www.youtu.be" {
        let id = segments.first()?;
        return is_valid_video_id(id).then(|| (*id).to_string());
    }

    let is_yt_host = matches!(
        host.as_str(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com"
    );
    let is_nocookie = matches!(
        host.as_str(),
        "youtube-nocookie.com" | "www.youtube-nocookie.com"
    );

    if is_yt_host {
        if segments.first().copied() == Some("watch") {
            if let Some((_, v)) = parsed.query_pairs().find(|(k, _)| k == "v")
                && is_valid_video_id(&v)
            {
                return Some(v.into_owned());
            }
            return None;
        }
        if matches!(
            segments.first().copied(),
            Some("shorts") | Some("embed") | Some("live") | Some("v")
        ) && let Some(id) = segments.get(1)
            && is_valid_video_id(id)
        {
            return Some((*id).to_string());
        }
        return None;
    }

    if is_nocookie
        && segments.first().copied() == Some("embed")
        && let Some(id) = segments.get(1)
        && is_valid_video_id(id)
    {
        return Some((*id).to_string());
    }

    None
}

pub(crate) fn is_youtube_cookie_domain(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    normalized == "youtube.com"
        || normalized.ends_with(".youtube.com")
        || normalized == "youtu.be"
        || normalized == "www.youtu.be"
}

fn cookie_domain_matches_youtube(raw_domain: &str) -> bool {
    let normalized = raw_domain
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    normalized == "youtube.com"
        || normalized.ends_with(".youtube.com")
        || normalized == "youtu.be"
        || normalized == "www.youtu.be"
}

fn is_safe_cookie_token(text: &str) -> bool {
    !text.is_empty()
        && !text
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b == b';' || b == b'\r' || b == b'\n')
}

/// Parses a Netscape `cookies.txt` (or single-line `k=v; ...` cookie header) into a `Cookie`
/// header containing only non-expired YouTube-domain cookies. Never logs cookie values.
pub(crate) fn parse_netscape_youtube_cookie_header(content: &str) -> Option<String> {
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut seen_tab_lines = false;

    for raw_line in stripped.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let line = if let Some(rest) = line.strip_prefix("#HttpOnly_") {
            rest
        } else if line.starts_with('#') {
            continue;
        } else {
            line
        };

        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() >= 7 {
            seen_tab_lines = true;
            let domain = fields[0].trim();
            let expires = fields[4].trim().parse::<u64>().unwrap_or(0);
            let name = fields[5].trim();
            let value = fields[6].trim();
            if !cookie_domain_matches_youtube(domain) {
                continue;
            }
            if expires != 0 && expires <= now_unix {
                continue;
            }
            if !is_safe_cookie_token(name) || !is_safe_cookie_token(value) || name.contains('=') {
                continue;
            }
            pairs.retain(|(existing, _)| existing != name);
            pairs.push((name.to_string(), value.to_string()));
        }
    }

    if !seen_tab_lines {
        for raw_line in stripped.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            for part in line.split(';') {
                let Some((name, value)) = part.trim().split_once('=') else {
                    continue;
                };
                let name = name.trim();
                let value = value.trim();
                if is_safe_cookie_token(name) && is_safe_cookie_token(value) {
                    pairs.retain(|(existing, _)| existing != name);
                    pairs.push((name.to_string(), value.to_string()));
                }
            }
        }
    }

    if pairs.is_empty() {
        return None;
    }

    Some(
        pairs
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

pub(crate) async fn load_youtube_cookie_header(path: &Path) -> Option<String> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let metadata = match tokio::fs::metadata(path).await {
        Ok(m) if m.is_file() && m.len() <= MAX_COOKIE_FILE_BYTES => m,
        Ok(_) => {
            warn!("YouTube cookie 文件无效或超过大小限制，将以匿名方式请求");
            return None;
        }
        Err(_) => return None,
    };
    let _ = metadata;
    let content = tokio::fs::read_to_string(path).await.ok()?;
    parse_netscape_youtube_cookie_header(&content)
}

pub(crate) async fn fetch_innertube_player(
    http: &Client,
    api_base: &str,
    video_id: &str,
    client: InnertubeClient,
    cookie: Option<&str>,
) -> VodResult<Value> {
    let url = format!("{}/youtubei/v1/player?prettyPrint=false", api_base.trim_end_matches('/'));
    let body = build_innertube_payload(client, video_id);

    let mut req = http
        .post(url)
        .timeout(HTTP_TIMEOUT)
        .header(CONTENT_TYPE, "application/json")
        .header(USER_AGENT, client.user_agent)
        .header("X-YouTube-Client-Name", client.client_id_header)
        .header("X-YouTube-Client-Version", client.version)
        .header(ORIGIN, DEFAULT_YOUTUBE_ORIGIN)
        .header(REFERER, format!("https://www.youtube.com/watch?v={video_id}"))
        .json(&body);

    if let Some(c) = cookie {
        req = req.header(COOKIE, c);
    }

    let resp = req
        .send()
        .await
        .map_err(|err| VodError::Reqwest(err.without_url()))?;
    if !resp.status().is_success() {
        return Err(VodError::custom(format!(
            "YouTube Innertube ({}) HTTP {}",
            client.name,
            resp.status()
        )));
    }
    read_json_bounded(resp, MAX_VOD_RESPONSE_BYTES).await
}

pub(crate) async fn fetch_web_player_response(
    http: &Client,
    web_base: &str,
    video_id: &str,
    cookie: Option<&str>,
) -> VodResult<Value> {
    let url = format!(
        "{}/watch?v={video_id}&bpctr=9999999999&has_verified=1&hl=en",
        web_base.trim_end_matches('/')
    );
    let mut req = http
        .get(url)
        .timeout(HTTP_TIMEOUT)
        .header(USER_AGENT, WEB_USER_AGENT)
        .header("Accept-Language", "en-US,en;q=0.9");
    if let Some(c) = cookie {
        req = req.header(COOKIE, c);
    }
    let resp = req
        .send()
        .await
        .map_err(|err| VodError::Reqwest(err.without_url()))?;
    if !resp.status().is_success() {
        return Err(VodError::custom(format!(
            "YouTube 网页回退请求失败 HTTP {}",
            resp.status()
        )));
    }
    let html = read_text_bounded(resp, MAX_VOD_RESPONSE_BYTES).await?;
    extract_initial_player_response(&html)
        .ok_or_else(|| VodError::custom("YouTube 网页中未找到 ytInitialPlayerResponse"))
}

pub(crate) fn extract_initial_player_response(html: &str) -> Option<Value> {
    const MARKERS: &[&str] = &[
        "var ytInitialPlayerResponse =",
        "window[\"ytInitialPlayerResponse\"] =",
        "window['ytInitialPlayerResponse'] =",
        "ytInitialPlayerResponse =",
    ];
    extract_marked_json_object(html, MARKERS)
}

pub(crate) fn extract_initial_data(html: &str) -> Option<Value> {
    const MARKERS: &[&str] = &[
        "var ytInitialData =",
        "window[\"ytInitialData\"] =",
        "window['ytInitialData'] =",
        "ytInitialData =",
    ];
    extract_marked_json_object(html, MARKERS)
}

fn extract_marked_json_object(html: &str, markers: &[&str]) -> Option<Value> {
    for marker in markers {
        let mut search_from = 0;
        while let Some(pos) = html[search_from..].find(marker) {
            let after_marker = search_from + pos + marker.len();
            let rest = html[after_marker..].trim_start();
            if rest.starts_with('{')
                && let Some(json_str) = extract_balanced_json(rest, '{', '}')
                && let Ok(val) = serde_json::from_str::<Value>(json_str)
            {
                return Some(val);
            }
            search_from = after_marker;
        }
    }
    None
}

// ========== Pure-Rust Live / Channel / Playlist Extraction ==========

#[derive(Debug, Clone)]
pub(crate) struct NativeExtractOptions<'a> {
    pub(crate) api_base: &'a str,
    pub(crate) cookie: Option<&'a str>,
    pub(crate) proxy: Option<&'a str>,
    pub(crate) enable_download_live: bool,
    pub(crate) prefer_vcodec: Option<&'a str>,
    pub(crate) max_resolution: Option<u32>,
    pub(crate) need_upload_date: bool,
    /// When `true` (tests only), allow cookies to be sent to `api_base`'s host even if non-YouTube.
    pub(crate) allow_api_base_cookie_host: bool,
}

impl<'a> NativeExtractOptions<'a> {
    fn cookie_allowed_for(&self, parsed: &Url) -> bool {
        if is_youtube_cookie_domain(parsed) {
            return true;
        }
        if self.allow_api_base_cookie_host
            && let Ok(base) = Url::parse(self.api_base)
        {
            return base.scheme() == parsed.scheme()
                && base.host_str() == parsed.host_str()
                && base.port_or_known_default() == parsed.port_or_known_default();
        }
        false
    }
}

/// Pure-Rust replacement for `yt-dlp --dump-single-json [--flat-playlist]` on YouTube URLs.
///
/// Returns yt-dlp-compatible JSON (`_type: "video"` or `_type: "playlist"`) so `YoutubeLive`'s
/// selection, archive filtering, date-range filtering, and danmaku wiring stay 100% unified.
pub(crate) async fn extract_live_or_playlist_info(
    http: &Client,
    url: &str,
    flat: bool,
    opts: &NativeExtractOptions<'_>,
) -> LiveResult<Option<Value>> {
    let url = validate_external_http_url(url)?;

    // 1. Direct video URL (/watch?v=..., youtu.be/..., /live/<id>, /shorts/<id>, /embed/<id>)
    if let Some(video_id) = extract_video_id(url) {
        return resolve_video_entry(http, &video_id, opts).await;
    }

    // 2. Channel /live URL (/@handle/live, /channel/UC.../live, /c/.../live, /user/.../live)
    if is_channel_live_path(url) {
        return extract_channel_live_page(http, url, opts).await;
    }

    // 3. Channel / tab / playlist URL
    extract_channel_or_playlist_page(http, url, flat, opts).await
}

async fn resolve_video_entry(
    http: &Client,
    video_id: &str,
    opts: &NativeExtractOptions<'_>,
) -> LiveResult<Option<Value>> {
    let api_base_url = Url::parse(opts.api_base)
        .map_err(|err| LiveError::custom(format!("无效的 YouTube API 地址: {err}")))?;
    let scoped_cookie = opts
        .cookie
        .filter(|_| opts.cookie_allowed_for(&api_base_url));

    let mut best_player: Option<Value> = None;

    for &client in LIVE_INNERTUBE_CLIENTS {
        match fetch_innertube_player(http, opts.api_base, video_id, client, scoped_cookie).await {
            Ok(player) => {
                if !has_usable_player_metadata(&player) {
                    debug!(client = client.name, video_id, "YouTube Innertube player lacks metadata");
                    continue;
                }
                let live_status = infer_player_live_status(&player);
                let has_hls = player_hls_manifest_url(&player).is_some();
                best_player = Some(player);
                // For ongoing live streams, keep trying clients until we obtain hlsManifestUrl.
                if live_status != "is_live" || has_hls {
                    break;
                }
                debug!(
                    client = client.name,
                    video_id,
                    "YouTube live response lacked hlsManifestUrl, trying next Innertube client"
                );
            }
            Err(err) => {
                debug!(client = client.name, video_id, error = %err, "YouTube Innertube request failed");
            }
        }
    }

    let need_web_fallback = match best_player.as_ref() {
        None => true,
        Some(player) => {
            let live_status = infer_player_live_status(player);
            (live_status == "is_live" && player_hls_manifest_url(player).is_none())
                || (opts.need_upload_date && extract_player_upload_date(player).is_none())
        }
    };

    if need_web_fallback {
        match fetch_web_player_response(http, opts.api_base, video_id, scoped_cookie).await {
            Ok(web_player) if has_usable_player_metadata(&web_player) => {
                match best_player.as_mut() {
                    Some(existing) => merge_player_supplement(existing, &web_player),
                    None => best_player = Some(web_player),
                }
            }
            Ok(_) => {}
            Err(err) => {
                debug!(video_id, error = %err, "YouTube WEB watch page fallback failed");
            }
        }
    }

    let Some(player) = best_player else {
        return Ok(None);
    };

    build_video_value(http, video_id, &player, opts).await
}

async fn extract_channel_live_page(
    http: &Client,
    url: &str,
    opts: &NativeExtractOptions<'_>,
) -> LiveResult<Option<Value>> {
    let Some((_final_url, html)) = fetch_youtube_html(url, opts).await? else {
        return Ok(None);
    };

    if let Some(player) = extract_initial_player_response(&html)
        && let Some(video_id) = player
            .pointer("/videoDetails/videoId")
            .and_then(Value::as_str)
            .filter(|id| is_valid_video_id(id))
            .map(str::to_string)
    {
        let status = infer_player_live_status(&player);
        if status == "is_live" {
            if player_hls_manifest_url(&player).is_some() {
                return build_video_value(http, &video_id, &player, opts).await;
            }
            // WEB `/live` page found the live videoId but omitted hlsManifestUrl -> query Innertube.
            return resolve_video_entry(http, &video_id, opts).await;
        }
        return build_video_value(http, &video_id, &player, opts).await;
    }

    if let Some(video_id) = extract_live_video_id_from_html(&html) {
        return resolve_video_entry(http, &video_id, opts).await;
    }

    Ok(None)
}

async fn extract_channel_or_playlist_page(
    http: &Client,
    url: &str,
    _flat: bool,
    opts: &NativeExtractOptions<'_>,
) -> LiveResult<Option<Value>> {
    let Some((final_url, html)) = fetch_youtube_html(url, opts).await? else {
        return Ok(None);
    };

    // Sometimes a channel URL redirects directly to a watch page or embeds an active player.
    if let Some(video_id) = extract_video_id(&final_url) {
        return resolve_video_entry(http, &video_id, opts).await;
    }

    let mut entries: Vec<Value> = extract_initial_data(&html)
        .map(|data| collect_initial_data_entries(&data))
        .unwrap_or_default();

    let has_live_entry = entries
        .iter()
        .any(|e| e.get("live_status").and_then(Value::as_str) == Some("is_live"));

    // For a bare channel root (e.g. `/@handle` or `/channel/UC...`), also probe `/live` when live
    // recording is enabled so an active stream is never missed if hidden on the Home tab.
    if opts.enable_download_live
        && !has_live_entry
        && let Some(live_probe_url) = channel_live_probe_url(&final_url)
        && let Ok(Some(live_entry)) = extract_channel_live_page(http, &live_probe_url, opts).await
        && live_entry.get("live_status").and_then(Value::as_str) == Some("is_live")
    {
        let live_id = live_entry.get("id").and_then(Value::as_str).map(str::to_string);
        if let Some(id) = live_id.as_deref() {
            entries.retain(|e| e.get("id").and_then(Value::as_str) != Some(id));
        }
        entries.insert(0, live_entry);
    }

    // If HTML yielded zero video renderers (e.g. minimal shell), fall back to public channel Atom RSS.
    if entries.is_empty()
        && let Some(channel_id) = extract_channel_id_from_html(&html)
    {
        let rss_url = format!(
            "{}/feeds/videos.xml?channel_id={channel_id}",
            opts.api_base.trim_end_matches('/')
        );
        if let Ok(rss_entries) = fetch_channel_rss_fallback(http, &rss_url).await {
            entries = rss_entries;
        }
    }

    if entries.is_empty() {
        return Ok(None);
    }

    Ok(Some(json!({
        "_type": "playlist",
        "entries": entries,
    })))
}

async fn fetch_youtube_html(
    start_url: &str,
    opts: &NativeExtractOptions<'_>,
) -> LiveResult<Option<(String, String)>> {
    validate_external_http_url(start_url)?;
    // Use an explicit `Policy::none()` client (preserving configured proxy + fail-closed invalid
    // proxy resolver) so reqwest NEVER auto-follows 3xx redirects before per-hop domain/SSRF and
    // cookie-scope validation runs below.
    let no_redirect_http = match Client::proxy_builder(opts.proxy)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(HTTP_TIMEOUT)
        .read_timeout(HTTP_TIMEOUT)
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            debug!(error = %err.without_url(), "构造无自动重定向的 YouTube HTTP 客户端失败");
            return Ok(None);
        }
    };
    let mut current = start_url.to_string();

    for _ in 0..MAX_SHORT_LINK_HOPS {
        let parsed = Url::parse(&current)
            .map_err(|err| LiveError::custom(format!("无效的 YouTube URL: {err}")))?;
        let send_cookie = opts.cookie_allowed_for(&parsed);
        let cookie_header = if send_cookie {
            build_web_cookie_header(opts.cookie)
        } else {
            None
        };

        let mut req = no_redirect_http
            .get(&current)
            .timeout(HTTP_TIMEOUT)
            .header(USER_AGENT, WEB_USER_AGENT)
            .header(
                ACCEPT,
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9");
        if let Some(cookie) = cookie_header.as_deref() {
            req = req.header(COOKIE, cookie);
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(err) => {
                let err = err.without_url();
                debug!(error = %err, "YouTube 页面请求失败");
                return Ok(None);
            }
        };

        if resp.status().is_redirection()
            && let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
        {
            let loc = loc.trim();
            if loc.is_empty() || loc.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Ok(None);
            }
            let Ok(next) = parsed.join(loc) else {
                return Ok(None);
            };
            let next_str = next.to_string();
            if validate_external_http_url(&next_str).is_err() || !opts.cookie_allowed_for(&next) {
                debug!("YouTube 页面重定向离开允许域名，已中止");
                return Ok(None);
            }
            current = next_str;
            continue;
        }

        let final_url = resp.url().to_string();
        if validate_external_http_url(&final_url).is_err() {
            return Ok(None);
        }
        if !resp.status().is_success() {
            debug!(status = %resp.status(), "YouTube 页面 HTTP 错误");
            return Ok(None);
        }
        let html = match read_text_bounded(resp, MAX_VOD_RESPONSE_BYTES).await {
            Ok(text) => text,
            Err(err) => {
                debug!(error = %err, "读取 YouTube 页面响应失败");
                return Ok(None);
            }
        };
        return Ok(Some((final_url, html)));
    }

    Ok(None)
}

fn build_web_cookie_header(user_cookie: Option<&str>) -> Option<String> {
    match user_cookie.map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) if c.contains("CONSENT=") => Some(c.to_string()),
        Some(c) => Some(format!("{c}; {CONSENT_COOKIE}")),
        None => Some(CONSENT_COOKIE.to_string()),
    }
}

async fn fetch_channel_rss_fallback(http: &Client, rss_url: &str) -> LiveResult<Vec<Value>> {
    validate_external_http_url(rss_url)?;
    // Never attach user cookies to public Atom RSS feeds.
    let resp = http
        .get(rss_url)
        .timeout(HTTP_TIMEOUT)
        .header(USER_AGENT, WEB_USER_AGENT)
        .send()
        .await
        .map_err(|err| LiveError::Reqwest(err.without_url()))?;
    if !resp.status().is_success() {
        return Ok(Vec::new());
    }
    let xml = read_text_bounded(resp, MAX_VOD_RESPONSE_BYTES)
        .await
        .map_err(|err| LiveError::custom(err.to_string()))?;

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    static RE_ENTRY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<yt:videoId>([A-Za-z0-9_-]{11})</yt:videoId>").unwrap());
    for caps in RE_ENTRY.captures_iter(&xml) {
        let id = caps[1].to_string();
        if !seen.insert(id.clone()) {
            continue;
        }
        let webpage_url = format!("https://www.youtube.com/watch?v={id}");
        out.push(json!({
            "_type": "url",
            "id": id,
            "url": webpage_url,
            "webpage_url": webpage_url,
            "thumbnail": format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"),
            "live_status": Value::Null,
        }));
    }
    Ok(out)
}

async fn build_video_value(
    http: &Client,
    video_id: &str,
    player: &Value,
    opts: &NativeExtractOptions<'_>,
) -> LiveResult<Option<Value>> {
    let playability = player
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str);
    if matches!(playability, Some("ERROR" | "UNPLAYABLE" | "LOGIN_REQUIRED"))
        && player.get("videoDetails").is_none()
    {
        return Ok(None);
    }

    let live_status = infer_player_live_status(player);
    let webpage_url = format!("https://www.youtube.com/watch?v={video_id}");
    let title = player
        .pointer("/videoDetails/title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("youtube-{video_id}"));
    let thumbnail = extract_best_thumbnail(player.pointer("/videoDetails/thumbnail/thumbnails"))
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));
    let upload_date = extract_player_upload_date(player);

    let manifest_url = if live_status == "is_live" {
        match player_hls_manifest_url(player) {
            Some(master_url) => {
                if opts.max_resolution.is_some() || opts.prefer_vcodec.is_some() {
                    select_live_hls_variant(
                        http,
                        &master_url,
                        opts.max_resolution,
                        opts.prefer_vcodec,
                    )
                    .await
                    .unwrap_or(master_url)
                } else {
                    master_url
                }
            }
            None => String::new(),
        }
    } else {
        String::new()
    };

    let mut obj = Map::new();
    obj.insert("_type".to_string(), Value::String("video".to_string()));
    obj.insert("id".to_string(), Value::String(video_id.to_string()));
    obj.insert("title".to_string(), Value::String(title));
    obj.insert("webpage_url".to_string(), Value::String(webpage_url.clone()));
    obj.insert("url".to_string(), Value::String(webpage_url));
    obj.insert("thumbnail".to_string(), Value::String(thumbnail));
    obj.insert(
        "live_status".to_string(),
        Value::String(live_status.to_string()),
    );
    if let Some(date) = upload_date {
        obj.insert("upload_date".to_string(), Value::String(date));
    }
    if !manifest_url.is_empty() {
        obj.insert("manifest_url".to_string(), Value::String(manifest_url));
    }
    Ok(Some(Value::Object(obj)))
}

/// Fetches a YouTube master live HLS playlist (never sending user cookies to CDN hosts!) and picks
/// the best muxed variant honoring `max_resolution` and `prefer_vcodec`. Falls back to `None`
/// (caller retains master URL) if all variants have separate audio renditions or fetching fails.
pub(crate) async fn select_live_hls_variant(
    http: &Client,
    master_url: &str,
    max_resolution: Option<u32>,
    prefer_vcodec: Option<&str>,
) -> Option<String> {
    validate_external_http_url(master_url).ok()?;
    let resp = http
        .get(master_url)
        .timeout(HTTP_TIMEOUT)
        .header(USER_AGENT, WEB_USER_AGENT)
        .send()
        .await
        .map_err(|err| {
            let err = err.without_url();
            debug!(error = %err, "拉取 YouTube HLS master 列表失败，回退主清单");
        })
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let manifest = read_text_bounded(resp, MAX_VOD_M3U8_BYTES).await.ok()?;
    pick_live_hls_variant_from_manifest(master_url, &manifest, max_resolution, prefer_vcodec)
}

pub(crate) fn pick_live_hls_variant_from_manifest(
    master_url: &str,
    manifest: &str,
    max_resolution: Option<u32>,
    prefer_vcodec: Option<&str>,
) -> Option<String> {
    if !manifest.contains("#EXT-X-STREAM-INF") {
        return None;
    }
    let formats = parse_hls_master_qualities(master_url, manifest, &HashMap::new());
    // Only select single-URL muxed HLS variants; if audio is split into separate #EXT-X-MEDIA
    // renditions, return None so the downloader consumes the full master playlist with audio.
    let muxed: Vec<_> = formats
        .into_iter()
        .filter(|fmt| {
            !fmt.audio_only
                && matches!(
                    &fmt.kind,
                    VodStreamKind::Hls {
                        audio_manifest_url: None,
                        ..
                    }
                )
        })
        .collect();
    if muxed.is_empty() {
        return None;
    }

    let preferred_codecs: Vec<String> = prefer_vcodec
        .unwrap_or("")
        .split([',', '/', '|', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(normalize_codec)
        .collect();

    let candidates: Vec<_> = if let Some(max_h) = max_resolution {
        let within: Vec<_> = muxed
            .iter()
            .filter(|f| effective_height(f.width, f.height).is_some_and(|h| h <= max_h))
            .collect();
        if !within.is_empty() {
            within
        } else {
            // Every variant exceeds max_resolution: choose the lowest resolution available.
            let min_h = muxed
                .iter()
                .filter_map(|f| effective_height(f.width, f.height))
                .min();
            muxed
                .iter()
                .filter(|f| effective_height(f.width, f.height) == min_h)
                .collect()
        }
    } else {
        muxed.iter().collect()
    };

    let best = candidates.into_iter().max_by_key(|fmt| {
        let codec_priority = if preferred_codecs.is_empty() {
            0usize
        } else {
            let fmt_codec = fmt.vcodec.as_deref().map(normalize_codec);
            fmt_codec
                .as_deref()
                .and_then(|c| preferred_codecs.iter().position(|p| p == c))
                .map(|idx| preferred_codecs.len() - idx)
                .unwrap_or(0)
        };
        let height = effective_height(fmt.width, fmt.height).unwrap_or(0);
        let bitrate = fmt.bitrate_kbps.unwrap_or(0);
        (codec_priority, height, bitrate, fmt.quality_rank)
    })?;

    match &best.kind {
        VodStreamKind::Hls { manifest_url, .. }
            if validate_external_http_url(manifest_url).is_ok() =>
        {
            Some(manifest_url.clone())
        }
        _ => None,
    }
}

fn has_usable_player_metadata(player: &Value) -> bool {
    player
        .pointer("/videoDetails/videoId")
        .and_then(Value::as_str)
        .is_some_and(is_valid_video_id)
}

fn merge_player_supplement(target: &mut Value, supplement: &Value) {
    if player_hls_manifest_url(target).is_none()
        && let Some(hls) = supplement.pointer("/streamingData/hlsManifestUrl").cloned()
        && let Some(obj) = target.as_object_mut()
    {
        let streaming = obj
            .entry("streamingData")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(streaming_obj) = streaming.as_object_mut() {
            streaming_obj.insert("hlsManifestUrl".to_string(), hls);
        }
    }
    if extract_player_upload_date(target).is_none()
        && let Some(microformat) = supplement.get("microformat").cloned()
        && let Some(obj) = target.as_object_mut()
    {
        obj.insert("microformat".to_string(), microformat);
    }
}

pub(crate) fn infer_player_live_status(player: &Value) -> &'static str {
    let details = player.get("videoDetails");
    let is_upcoming = details
        .and_then(|d| d.get("isUpcoming"))
        .and_then(Value::as_bool)
        == Some(true);
    let status = player
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str);
    if is_upcoming || status == Some("LIVE_STREAM_OFFLINE") {
        return "is_upcoming";
    }

    let is_live = details
        .and_then(|d| d.get("isLive"))
        .and_then(Value::as_bool)
        == Some(true)
        || player
            .pointer("/microformat/playerMicroformatRenderer/liveBroadcastDetails/isLiveNow")
            .and_then(Value::as_bool)
            == Some(true);
    if is_live {
        return "is_live";
    }

    let is_live_content = details
        .and_then(|d| d.get("isLiveContent"))
        .and_then(Value::as_bool)
        == Some(true);
    let has_end_ts = player
        .pointer("/microformat/playerMicroformatRenderer/liveBroadcastDetails/endTimestamp")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if is_live_content || has_end_ts {
        return "was_live";
    }

    "not_live"
}

fn player_hls_manifest_url(player: &Value) -> Option<String> {
    player
        .pointer("/streamingData/hlsManifestUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| validate_external_http_url(u).is_ok())
        .map(str::to_string)
}

pub(crate) fn extract_player_upload_date(player: &Value) -> Option<String> {
    for ptr in [
        "/microformat/playerMicroformatRenderer/publishDate",
        "/microformat/playerMicroformatRenderer/uploadDate",
        "/microformat/playerMicroformatRenderer/liveBroadcastDetails/startTimestamp",
    ] {
        if let Some(raw) = player.pointer(ptr).and_then(Value::as_str)
            && let Some(ymd) = normalize_iso_to_yyyymmdd(raw)
        {
            return Some(ymd);
        }
    }
    None
}

fn normalize_iso_to_yyyymmdd(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() >= 10 {
        let head = &trimmed[..10];
        let bytes = head.as_bytes();
        if bytes[4] == b'-'
            && bytes[7] == b'-'
            && bytes[0..4].iter().all(u8::is_ascii_digit)
            && bytes[5..7].iter().all(u8::is_ascii_digit)
            && bytes[8..10].iter().all(u8::is_ascii_digit)
        {
            return Some(head.replace('-', ""));
        }
    }
    if trimmed.len() == 8 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Some(trimmed.to_string());
    }
    None
}

fn extract_best_thumbnail(thumbnails: Option<&Value>) -> Option<String> {
    thumbnails?
        .as_array()?
        .iter()
        .filter_map(|t| {
            let url = t.get("url")?.as_str()?.trim();
            validate_external_http_url(url).ok()?;
            let w = t.get("width").and_then(Value::as_u64).unwrap_or(0);
            let h = t.get("height").and_then(Value::as_u64).unwrap_or(0);
            Some((w.saturating_mul(h), url.to_string()))
        })
        .max_by_key(|(area, _)| *area)
        .map(|(_, url)| url)
}

fn is_channel_live_path(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    segments.len() >= 2 && segments.last().copied() == Some("live")
}

fn channel_live_probe_url(url: &str) -> Option<String> {
    let mut parsed = Url::parse(url).ok()?;
    let segments: Vec<String> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).map(str::to_string).collect())
        .unwrap_or_default();
    let is_channel_root = match segments.as_slice() {
        [single] if single.starts_with('@') => true,
        [kind, _id] if matches!(kind.as_str(), "channel" | "c" | "user") => true,
        [single, tab] if single.starts_with('@') && tab == "featured" => true,
        [kind, _id, tab]
            if matches!(kind.as_str(), "channel" | "c" | "user") && tab == "featured" =>
        {
            true
        }
        _ => false,
    };
    if !is_channel_root {
        return None;
    }
    let base_segments: Vec<&str> = match segments.as_slice() {
        [single, tab] if tab == "featured" => vec![single.as_str()],
        [kind, id, tab] if tab == "featured" => vec![kind.as_str(), id.as_str()],
        other => other.iter().map(String::as_str).collect(),
    };
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.set_path(&format!("/{}/live", base_segments.join("/")));
    Some(parsed.to_string())
}

fn extract_channel_id_from_html(html: &str) -> Option<String> {
    if let Some(player) = extract_initial_player_response(html)
        && let Some(id) = player
            .pointer("/videoDetails/channelId")
            .or_else(|| player.pointer("/microformat/playerMicroformatRenderer/externalChannelId"))
            .and_then(Value::as_str)
            .filter(|id| is_valid_channel_id(id))
    {
        return Some(id.to_string());
    }
    if let Some(data) = extract_initial_data(html)
        && let Some(id) = data
            .pointer("/metadata/channelMetadataRenderer/externalId")
            .and_then(Value::as_str)
            .filter(|id| is_valid_channel_id(id))
    {
        return Some(id.to_string());
    }
    static RE_CHANNEL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?:"(?:externalId|channelId|browseId)"\s*:\s*"|/channel/)(UC[A-Za-z0-9_-]{22})"#).unwrap());
    RE_CHANNEL
        .captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

fn extract_live_video_id_from_html(html: &str) -> Option<String> {
    static RE_CANONICAL: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            r#"<link[^>]+rel=["']canonical["'][^>]+href=["']([^"']+)["']"#,
            r#"<link[^>]+href=["']([^"']+)["'][^>]+rel=["']canonical["']"#,
            r#"<meta[^>]+property=["']og:url["'][^>]+content=["']([^"']+)["']"#,
            r#"<meta[^>]+content=["']([^"']+)["'][^>]+property=["']og:url["']"#,
        ]
        .into_iter()
        .map(|p| Regex::new(p).unwrap())
        .collect()
    });
    for re in RE_CANONICAL.iter() {
        if let Some(href) = re.captures(html).and_then(|c| c.get(1)).map(|m| m.as_str())
            && let Some(id) = extract_video_id(href)
        {
            return Some(id);
        }
    }
    if let Some(data) = extract_initial_data(html)
        && let Some(id) = data
            .pointer("/currentVideoEndpoint/watchEndpoint/videoId")
            .and_then(Value::as_str)
            .filter(|id| is_valid_video_id(id))
    {
        return Some(id.to_string());
    }
    None
}

/// Walks `ytInitialData` in document order to extract channel / tab / playlist video entries.
pub(crate) fn collect_initial_data_entries(data: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    walk_initial_data(data, &mut seen, &mut out);
    out
}

fn walk_initial_data(node: &Value, seen: &mut HashSet<String>, out: &mut Vec<Value>) {
    match node {
        Value::Object(map) => {
            for key in ["videoRenderer", "gridVideoRenderer", "playlistVideoRenderer"] {
                if let Some(renderer) = map.get(key)
                    && let Some(entry) = renderer_to_flat_entry(renderer)
                    && let Some(id) = entry.get("id").and_then(Value::as_str)
                    && seen.insert(id.to_string())
                {
                    out.push(entry);
                }
            }
            if let Some(shorts) = map.get("shortsLockupViewModel")
                && let Some(entry) = shorts_model_to_flat_entry(shorts)
                && let Some(id) = entry.get("id").and_then(Value::as_str)
                && seen.insert(id.to_string())
            {
                out.push(entry);
            }
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "videoRenderer"
                        | "gridVideoRenderer"
                        | "playlistVideoRenderer"
                        | "shortsLockupViewModel"
                ) {
                    continue;
                }
                walk_initial_data(v, seen, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                walk_initial_data(item, seen, out);
            }
        }
        _ => {}
    }
}

fn renderer_to_flat_entry(renderer: &Value) -> Option<Value> {
    let video_id = renderer
        .get("videoId")
        .and_then(Value::as_str)
        .filter(|id| is_valid_video_id(id))?;
    let title = extract_youtube_text(renderer.get("title")).unwrap_or_default();
    let thumbnail = extract_best_thumbnail(renderer.pointer("/thumbnail/thumbnails"))
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));
    let live_status = infer_renderer_live_status(renderer);
    let webpage_url = format!("https://www.youtube.com/watch?v={video_id}");

    let mut obj = Map::new();
    obj.insert("_type".to_string(), Value::String("url".to_string()));
    obj.insert("id".to_string(), Value::String(video_id.to_string()));
    obj.insert("title".to_string(), Value::String(title));
    obj.insert("url".to_string(), Value::String(webpage_url.clone()));
    obj.insert("webpage_url".to_string(), Value::String(webpage_url));
    obj.insert("thumbnail".to_string(), Value::String(thumbnail));
    match live_status {
        Some(s) => obj.insert("live_status".to_string(), Value::String(s.to_string())),
        None => obj.insert("live_status".to_string(), Value::Null),
    };
    Some(Value::Object(obj))
}

fn shorts_model_to_flat_entry(model: &Value) -> Option<Value> {
    let video_id = model
        .pointer("/onTap/innertubeCommand/reelWatchEndpoint/videoId")
        .and_then(Value::as_str)
        .filter(|id| is_valid_video_id(id))?;
    let title = model
        .pointer("/overlayMetadata/primaryText/content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let thumbnail = extract_best_thumbnail(model.pointer("/thumbnail/sources"))
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));
    let webpage_url = format!("https://www.youtube.com/watch?v={video_id}");
    Some(json!({
        "_type": "url",
        "id": video_id,
        "title": title,
        "url": webpage_url,
        "webpage_url": webpage_url,
        "thumbnail": thumbnail,
        "live_status": Value::Null,
    }))
}

fn extract_youtube_text(val: Option<&Value>) -> Option<String> {
    let val = val?;
    if let Some(simple) = val.get("simpleText").and_then(Value::as_str) {
        return Some(simple.trim().to_string());
    }
    if let Some(runs) = val.get("runs").and_then(Value::as_array) {
        let joined: String = runs
            .iter()
            .filter_map(|r| r.get("text").and_then(Value::as_str))
            .collect();
        if !joined.trim().is_empty() {
            return Some(joined.trim().to_string());
        }
    }
    None
}

fn infer_renderer_live_status(renderer: &Value) -> Option<&'static str> {
    if renderer.get("upcomingEventData").is_some() {
        return Some("is_upcoming");
    }
    if let Some(overlays) = renderer.get("thumbnailOverlays").and_then(Value::as_array) {
        for overlay in overlays {
            if let Some(style) = overlay
                .pointer("/thumbnailOverlayTimeStatusRenderer/style")
                .and_then(Value::as_str)
            {
                if style.eq_ignore_ascii_case("LIVE") {
                    return Some("is_live");
                }
                if style.eq_ignore_ascii_case("UPCOMING") {
                    return Some("is_upcoming");
                }
            }
        }
    }
    if let Some(badges) = renderer.get("badges").and_then(Value::as_array) {
        for badge in badges {
            let style = badge
                .pointer("/metadataBadgeRenderer/style")
                .and_then(Value::as_str)
                .unwrap_or("");
            let icon = badge
                .pointer("/metadataBadgeRenderer/icon/iconType")
                .and_then(Value::as_str)
                .unwrap_or("");
            let label = badge
                .pointer("/metadataBadgeRenderer/label")
                .and_then(Value::as_str)
                .unwrap_or("");
            if style == "BADGE_STYLE_TYPE_LIVE_NOW"
                || icon == "LIVE"
                || label.eq_ignore_ascii_case("LIVE")
                || label.eq_ignore_ascii_case("LIVE NOW")
            {
                return Some("is_live");
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn netscape_cookie_parser_scopes_to_youtube_handles_httponly_and_skips_expired() {
        let content = "\u{feff}# Netscape HTTP Cookie File\n\
            #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t0\tSAPISID\tyt-secret\n\
            .youtube.com\tTRUE\t/\tTRUE\t9999999999\tLOGIN_INFO\tactive-token\n\
            .youtube.com\tTRUE\t/\tTRUE\t1000\tEXPIRED\told-token\n\
            .evil.example\tTRUE\t/\tTRUE\t0\tLEAK\tshould-not-include\n\
            .googlevideo.com\tTRUE\t/\tTRUE\t0\tCDN\tshould-not-include\n";

        let header = parse_netscape_youtube_cookie_header(content).unwrap();
        assert!(header.contains("SAPISID=yt-secret"));
        assert!(header.contains("LOGIN_INFO=active-token"));
        assert!(!header.contains("EXPIRED"));
        assert!(!header.contains("LEAK"));
        assert!(!header.contains("CDN"));
    }

    #[test]
    fn live_hls_variant_selector_honors_max_resolution_and_prefer_vcodec() {
        let manifest = "#EXTM3U\n\
            #EXT-X-STREAM-INF:BANDWIDTH=8000000,RESOLUTION=1920x1080,FRAME-RATE=60,CODECS=\"avc1.64002a,mp4a.40.2\"\n\
            https://cdn.example/1080_avc.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=4500000,RESOLUTION=1280x720,FRAME-RATE=60,CODECS=\"vp9,opus\"\n\
            https://cdn.example/720_vp9.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1280x720,FRAME-RATE=60,CODECS=\"avc1.4d4020,mp4a.40.2\"\n\
            https://cdn.example/720_avc.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1500000,RESOLUTION=854x480,FRAME-RATE=30,CODECS=\"avc1.4d401f,mp4a.40.2\"\n\
            https://cdn.example/480_avc.m3u8\n";

        assert_eq!(
            pick_live_hls_variant_from_manifest(
                "https://manifest.googlevideo.com/master.m3u8",
                manifest,
                Some(720),
                Some("avc"),
            )
            .as_deref(),
            Some("https://cdn.example/720_avc.m3u8")
        );
        assert_eq!(
            pick_live_hls_variant_from_manifest(
                "https://manifest.googlevideo.com/master.m3u8",
                manifest,
                Some(720),
                Some("vp9"),
            )
            .as_deref(),
            Some("https://cdn.example/720_vp9.m3u8")
        );
        // Separate audio rendition -> returns None so caller keeps full master playlist.
        let split_audio = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"main\",URI=\"https://cdn.example/a.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1280x720,CODECS=\"avc1.640020\",AUDIO=\"aud\"\n\
            https://cdn.example/v720.m3u8\n";
        assert_eq!(
            pick_live_hls_variant_from_manifest(
                "https://manifest.googlevideo.com/master.m3u8",
                split_audio,
                Some(720),
                Some("avc"),
            ),
            None
        );
    }

    #[test]
    fn collects_channel_entries_and_live_badges_from_initial_data() {
        let data = json!({
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "richGridRenderer": {
                                    "contents": [
                                        {
                                            "richItemRenderer": {
                                                "content": {
                                                    "videoRenderer": {
                                                        "videoId": "aaaaaaaaaaa",
                                                        "title": {"runs": [{"text": "Live Now"}]},
                                                        "badges": [{"metadataBadgeRenderer": {"style": "BADGE_STYLE_TYPE_LIVE_NOW"}}]
                                                    }
                                                }
                                            }
                                        },
                                        {
                                            "richItemRenderer": {
                                                "content": {
                                                    "videoRenderer": {
                                                        "videoId": "bbbbbbbbbbb",
                                                        "title": {"simpleText": "Scheduled Stream"},
                                                        "upcomingEventData": {"startTime": "1800000000"}
                                                    }
                                                }
                                            }
                                        },
                                        {
                                            "richItemRenderer": {
                                                "content": {
                                                    "videoRenderer": {
                                                        "videoId": "ccccccccccc",
                                                        "title": {"runs": [{"text": "Past VOD"}]}
                                                    }
                                                }
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        });

        let entries = collect_initial_data_entries(&data);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["id"], "aaaaaaaaaaa");
        assert_eq!(entries[0]["live_status"], "is_live");
        assert_eq!(entries[1]["id"], "bbbbbbbbbbb");
        assert_eq!(entries[1]["live_status"], "is_upcoming");
        assert_eq!(entries[2]["id"], "ccccccccccc");
        assert!(entries[2]["live_status"].is_null());
    }

    #[tokio::test]
    async fn resolves_live_vod_upcoming_and_never_leaks_cookie_to_cdn_manifest() {
        let cdn_received_cookie = Arc::new(AtomicBool::new(false));
        let cdn_flag = cdn_received_cookie.clone();
        let cdn_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cdn_addr = cdn_listener.local_addr().unwrap();
        let cdn_base = format!("http://{cdn_addr}");
        let cdn_base_clone = cdn_base.clone();
        let cdn_app = Router::new().route(
            "/master.m3u8",
            get(move |headers: HeaderMap| {
                let cdn_flag = cdn_flag.clone();
                let cdn_base = cdn_base_clone.clone();
                async move {
                    if headers.contains_key(COOKIE) {
                        cdn_flag.store(true, Ordering::SeqCst);
                    }
                    format!(
                        "#EXTM3U\n\
                         #EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,CODECS=\"avc1.64002a,mp4a.40.2\"\n\
                         {cdn_base}/1080.m3u8\n\
                         #EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,CODECS=\"avc1.4d4020,mp4a.40.2\"\n\
                         {cdn_base}/720.m3u8\n"
                    )
                }
            }),
        );
        let cdn_server = tokio::spawn(async move { axum::serve(cdn_listener, cdn_app).await.unwrap() });

        let yt_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let yt_addr = yt_listener.local_addr().unwrap();
        let yt_base = format!("http://{yt_addr}");
        let cdn_for_yt = cdn_base.clone();
        let yt_app = Router::new().route(
            "/youtubei/v1/player",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let cdn_for_yt = cdn_for_yt.clone();
                async move {
                    assert_eq!(
                        headers.get(COOKIE).and_then(|v| v.to_str().ok()),
                        Some("SAPISID=secret123")
                    );
                    let vid = body["videoId"].as_str().unwrap_or("");
                    match vid {
                        "live1111111" => Json(json!({
                            "playabilityStatus": {"status": "OK"},
                            "videoDetails": {
                                "videoId": "live1111111",
                                "title": "My Native Live",
                                "isLive": true,
                                "isLiveContent": true
                            },
                            "microformat": {
                                "playerMicroformatRenderer": {
                                    "publishDate": "2026-05-01"
                                }
                            },
                            "streamingData": {
                                "hlsManifestUrl": format!("{cdn_for_yt}/master.m3u8")
                            }
                        })),
                        "vod22222222" => Json(json!({
                            "playabilityStatus": {"status": "OK"},
                            "videoDetails": {
                                "videoId": "vod22222222",
                                "title": "Past Stream Replay",
                                "isLive": false,
                                "isLiveContent": true
                            },
                            "microformat": {
                                "playerMicroformatRenderer": {
                                    "publishDate": "2026-04-15"
                                }
                            }
                        })),
                        _ => Json(json!({
                            "playabilityStatus": {"status": "LIVE_STREAM_OFFLINE"},
                            "videoDetails": {
                                "videoId": "up333333333",
                                "title": "Upcoming Premiere",
                                "isUpcoming": true
                            }
                        })),
                    }
                }
            }),
        );
        let yt_server = tokio::spawn(async move { axum::serve(yt_listener, yt_app).await.unwrap() });

        let client = crate::http_client();
        let opts = NativeExtractOptions {
            api_base: &yt_base,
            cookie: Some("SAPISID=secret123"),
            proxy: None,
            enable_download_live: true,
            prefer_vcodec: Some("avc"),
            max_resolution: Some(720),
            need_upload_date: true,
            allow_api_base_cookie_host: true,
        };

        let live_val = extract_live_or_playlist_info(
            &client,
            "https://www.youtube.com/watch?v=live1111111",
            false,
            &opts,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(live_val["live_status"], "is_live");
        assert_eq!(live_val["title"], "My Native Live");
        assert_eq!(live_val["upload_date"], "20260501");
        assert_eq!(live_val["manifest_url"], format!("{cdn_base}/720.m3u8"));
        assert!(
            !cdn_received_cookie.load(Ordering::SeqCst),
            "YouTube cookie must NEVER be leaked to CDN HLS manifest host"
        );

        let vod_val = extract_live_or_playlist_info(
            &client,
            "https://www.youtube.com/watch?v=vod22222222",
            false,
            &opts,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(vod_val["live_status"], "was_live");
        assert_eq!(vod_val["upload_date"], "20260415");
        assert!(vod_val.get("manifest_url").is_none());

        let upcoming_val = extract_live_or_playlist_info(
            &client,
            "https://www.youtube.com/watch?v=up333333333",
            false,
            &opts,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(upcoming_val["live_status"], "is_upcoming");

        cdn_server.abort();
        yt_server.abort();
    }

    #[tokio::test]
    async fn fetch_youtube_html_blocks_cross_domain_redirect_without_contacting_target() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;

        let evil_hit = Arc::new(AtomicBool::new(false));
        let evil_hit_clone = evil_hit.clone();
        let evil_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let evil_addr = evil_listener.local_addr().unwrap();
        let evil_url = format!("http://{evil_addr}/steal");
        let evil_app = Router::new().route(
            "/steal",
            get(move || {
                let evil_hit = evil_hit_clone.clone();
                async move {
                    evil_hit.store(true, Ordering::SeqCst);
                    "should never be reached"
                }
            }),
        );
        let evil_server = tokio::spawn(async move { axum::serve(evil_listener, evil_app).await.unwrap() });

        let yt_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let yt_addr = yt_listener.local_addr().unwrap();
        let yt_base = format!("http://{yt_addr}");
        let evil_loc = evil_url.clone();
        let yt_app = Router::new()
            .route(
                "/evil-redirect/live",
                get(move || {
                    let loc = evil_loc.clone();
                    async move { (StatusCode::FOUND, [(LOCATION, loc)]).into_response() }
                }),
            )
            .route(
                "/same-origin-redirect/live",
                get(|| async {
                    (StatusCode::FOUND, [(LOCATION, "/canonical/live")]).into_response()
                }),
            )
            .route("/canonical/live", get(|| async { "<html>ok</html>" }));
        let yt_server = tokio::spawn(async move { axum::serve(yt_listener, yt_app).await.unwrap() });

        let opts = NativeExtractOptions {
            api_base: &yt_base,
            cookie: Some("SAPISID=topsecret"),
            proxy: None,
            enable_download_live: true,
            prefer_vcodec: None,
            max_resolution: None,
            need_upload_date: false,
            allow_api_base_cookie_host: true,
        };

        // 1. Cross-host redirect MUST be intercepted before connecting to evil_server.
        let blocked = fetch_youtube_html(&format!("{yt_base}/evil-redirect/live"), &opts)
            .await
            .unwrap();
        assert!(blocked.is_none(), "cross-domain redirect must return None");
        assert!(
            !evil_hit.load(Ordering::SeqCst),
            "Policy::none() must prevent contacting disallowed redirect target"
        );

        // 2. Same-host redirect MUST still be followed manually by the hop loop.
        let allowed = fetch_youtube_html(&format!("{yt_base}/same-origin-redirect/live"), &opts)
            .await
            .unwrap()
            .expect("same-origin redirect should succeed");
        assert_eq!(allowed.0, format!("{yt_base}/canonical/live"));
        assert_eq!(allowed.1, "<html>ok</html>");

        evil_server.abort();
        yt_server.abort();
    }
}
