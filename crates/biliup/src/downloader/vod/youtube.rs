use super::types::*;
use async_trait::async_trait;
use reqwest::header::{CONTENT_TYPE, COOKIE, ORIGIN, REFERER, USER_AGENT};
use serde_json::{Value, json};
use std::collections::HashMap;
use tracing::{debug, warn};
use url::Url;

const DEFAULT_API_BASE: &str = "https://www.youtube.com";
const DEFAULT_ORIGIN: &str = "https://www.youtube.com";
const WEB_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";
/// Rank tier ensuring ISO-BMFF MP4 / HLS streams (muxable in-process on iOS & Android without FFmpeg)
/// always sort ahead of WebM VP9+Opus DASH streams for `"best"` selection.
const ISOBMFF_MUXABLE_RANK_TIER: u32 = 1_000_000;

pub struct YouTubeVod;

impl Default for YouTubeVod {
    fn default() -> Self {
        Self::new()
    }
}

impl YouTubeVod {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl VodPlugin for YouTubeVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "youtube",
            name: "YouTube",
            display_name: "YouTube",
            example_urls: &[
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "https://youtu.be/dQw4w9WgXcQ",
                "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            ],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }

    fn matches(&self, url: &str) -> bool {
        validate_vod_url(url).is_ok() && extract_video_id(url).is_some()
    }

    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        extract_with_base(&request, DEFAULT_API_BASE).await
    }
}

#[derive(Debug, Clone, Copy)]
struct InnertubeClient {
    name: &'static str,
    version: &'static str,
    client_id_header: &'static str,
    user_agent: &'static str,
}

const INNERTUBE_CLIENTS: &[InnertubeClient] = &[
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

fn build_innertube_payload(client: InnertubeClient, video_id: &str) -> Value {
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

fn is_valid_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn extract_video_id(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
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
        )
            && let Some(id) = segments.get(1)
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

async fn extract_with_base(request: &VodRequest, api_base: &str) -> VodResult<VodInfo> {
    validate_vod_url(&request.url)?;
    let video_id =
        extract_video_id(&request.url).ok_or_else(|| VodError::UnsupportedUrl(request.url.clone()))?;
    let cookie = request.credentials.cookie_for("youtube");
    let canonical_url = format!("https://www.youtube.com/watch?v={video_id}");
    let api_base = api_base.trim_end_matches('/');

    let mut login_reason: Option<String> = None;
    let mut last_error: Option<VodError> = None;

    for &client in INNERTUBE_CLIENTS {
        match fetch_innertube_player(&request.client, api_base, &video_id, client, cookie).await {
            Ok(player_json) => {
                let headers = default_media_headers(client.user_agent, &canonical_url);
                match parse_player_with_hls(
                    &request.client,
                    &video_id,
                    &canonical_url,
                    &player_json,
                    &headers,
                )
                .await
                {
                    Ok(info) => return Ok(info),
                    Err(err @ VodError::UnsupportedUrl(_)) => return Err(err),
                    Err(VodError::LoginRequired(msg)) => {
                        debug!(client = client.name, "YouTube Innertube returned LOGIN_REQUIRED");
                        login_reason = Some(msg);
                    }
                    Err(err) => {
                        debug!(client = client.name, error = %err, "YouTube Innertube client unusable, trying next");
                        last_error = Some(err);
                    }
                }
            }
            Err(err) => {
                debug!(client = client.name, error = %err, "YouTube Innertube request failed, trying next");
                last_error = Some(err);
            }
        }
    }

    // Fallback: WEB watch page HTML `ytInitialPlayerResponse` extraction.
    match fetch_web_player_response(&request.client, api_base, &video_id, cookie).await {
        Ok(player_json) => {
            let headers = default_media_headers(WEB_USER_AGENT, &canonical_url);
            match parse_player_with_hls(
                &request.client,
                &video_id,
                &canonical_url,
                &player_json,
                &headers,
            )
            .await
            {
                Ok(info) => return Ok(info),
                Err(err @ VodError::UnsupportedUrl(_)) => return Err(err),
                Err(VodError::LoginRequired(msg)) => {
                    login_reason = Some(msg);
                }
                Err(err) => {
                    last_error = Some(err);
                }
            }
        }
        Err(err) => {
            debug!(error = %err, "YouTube WEB fallback failed");
            last_error = Some(err);
        }
    }

    if let Some(reason) = login_reason {
        return Err(VodError::LoginRequired(reason));
    }

    Err(last_error.unwrap_or_else(|| {
        VodError::custom(format!("未能从 YouTube 解析出可用的视频流: {video_id}"))
    }))
}

fn default_media_headers(user_agent: &str, referer: &str) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), user_agent.to_string());
    headers.insert("Referer".to_string(), referer.to_string());
    headers
}

async fn fetch_innertube_player(
    http: &reqwest::Client,
    api_base: &str,
    video_id: &str,
    client: InnertubeClient,
    cookie: Option<&str>,
) -> VodResult<Value> {
    let url = format!("{api_base}/youtubei/v1/player?prettyPrint=false");
    let body = build_innertube_payload(client, video_id);

    let mut req = http
        .post(url)
        .header(CONTENT_TYPE, "application/json")
        .header(USER_AGENT, client.user_agent)
        .header("X-YouTube-Client-Name", client.client_id_header)
        .header("X-YouTube-Client-Version", client.version)
        .header(ORIGIN, DEFAULT_ORIGIN)
        .header(REFERER, format!("https://www.youtube.com/watch?v={video_id}"))
        .json(&body);

    if let Some(c) = cookie {
        req = req.header(COOKIE, c);
    }

    let resp = req.send().await?;
    if !resp.status().is_success() {
        return Err(VodError::custom(format!(
            "YouTube Innertube ({}) HTTP {}",
            client.name,
            resp.status()
        )));
    }
    read_json_bounded(resp, MAX_VOD_RESPONSE_BYTES).await
}

async fn fetch_web_player_response(
    http: &reqwest::Client,
    web_base: &str,
    video_id: &str,
    cookie: Option<&str>,
) -> VodResult<Value> {
    let url = format!("{web_base}/watch?v={video_id}&bpctr=9999999999&has_verified=1&hl=en");
    let mut req = http
        .get(url)
        .header(USER_AGENT, WEB_USER_AGENT)
        .header("Accept-Language", "en-US,en;q=0.9");
    if let Some(c) = cookie {
        req = req.header(COOKIE, c);
    }
    let resp = req.send().await?;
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

fn extract_initial_player_response(html: &str) -> Option<Value> {
    const MARKERS: &[&str] = &[
        "var ytInitialPlayerResponse =",
        "window[\"ytInitialPlayerResponse\"] =",
        "window['ytInitialPlayerResponse'] =",
        "ytInitialPlayerResponse =",
    ];
    for marker in MARKERS {
        let mut search_from = 0;
        while let Some(pos) = html[search_from..].find(marker) {
            let after_marker = search_from + pos + marker.len();
            let rest = html[after_marker..].trim_start();
            if rest.starts_with('{')
                && let Some(json_str) = extract_balanced_json_object(rest)
                && let Ok(val) = serde_json::from_str::<Value>(json_str)
            {
                return Some(val);
            }
            search_from = after_marker;
        }
    }
    None
}

fn extract_balanced_json_object(input: &str) -> Option<&str> {
    let bytes = input.as_bytes();
    if bytes.first().copied() != Some(b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&input[..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

async fn parse_player_with_hls(
    http: &reqwest::Client,
    video_id: &str,
    webpage_url: &str,
    player: &Value,
    headers: &HashMap<String, String>,
) -> VodResult<VodInfo> {
    let mut info = parse_player_response(video_id, webpage_url, player, headers)?;

    let has_fhd_mp4 = info.formats.iter().any(|f| {
        !f.audio_only
            && f.ext == "mp4"
            && effective_height(f.width, f.height).is_some_and(|h| h >= 1080)
    });

    if !has_fhd_mp4
        && let Some(hls_url) = player
            .pointer("/streamingData/hlsManifestUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        match fetch_hls_formats(http, hls_url, headers).await {
            Ok(mut hls_formats) => {
                for fmt in &mut hls_formats {
                    if !fmt.audio_only {
                        fmt.quality_rank = fmt
                            .quality_rank
                            .saturating_add(ISOBMFF_MUXABLE_RANK_TIER);
                    }
                }
                info.formats.append(&mut hls_formats);
                sort_formats(&mut info.formats);
            }
            Err(err) => {
                warn!(video_id = video_id, error = %err, "Failed to fetch YouTube HLS manifest");
            }
        }
    }

    if info.formats.is_empty() {
        return Err(VodError::custom(format!(
            "YouTube 视频 {video_id} 未包含可直接下载的音视频流"
        )));
    }

    Ok(info)
}

async fn fetch_hls_formats(
    http: &reqwest::Client,
    hls_url: &str,
    headers: &HashMap<String, String>,
) -> VodResult<Vec<VodFormat>> {
    validate_vod_url(hls_url)?;
    let mut req = http.get(hls_url);
    if let Some(ua) = headers.get("User-Agent") {
        req = req.header(USER_AGENT, ua);
    }
    if let Some(rf) = headers.get("Referer") {
        req = req.header(REFERER, rf);
    }
    let resp = req.send().await?;
    if !resp.status().is_success() {
        return Err(VodError::custom(format!(
            "YouTube HLS manifest HTTP {}",
            resp.status()
        )));
    }
    let text = read_text_bounded(resp, MAX_VOD_M3U8_BYTES).await?;
    Ok(parse_hls_master_qualities(hls_url, &text, headers))
}

fn parse_player_response(
    video_id: &str,
    webpage_url: &str,
    player: &Value,
    headers: &HashMap<String, String>,
) -> VodResult<VodInfo> {
    validate_vod_url(webpage_url)?;

    let video_details = player.get("videoDetails");
    let is_currently_live = video_details
        .and_then(|d| d.get("isLive"))
        .and_then(Value::as_bool)
        == Some(true);
    let is_upcoming = video_details
        .and_then(|d| d.get("isUpcoming"))
        .and_then(Value::as_bool)
        == Some(true);
    if is_currently_live || is_upcoming {
        return Err(VodError::UnsupportedUrl(
            "该 YouTube 链接为正在进行的直播或预告，请使用直播录制功能".into(),
        ));
    }

    if let Some(status) = player
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
    {
        let reason = player
            .pointer("/playabilityStatus/reason")
            .and_then(Value::as_str)
            .unwrap_or("需要登录或验证");
        match status {
            "LOGIN_REQUIRED" => {
                return Err(VodError::LoginRequired(format!("YouTube: {reason}")));
            }
            "LIVE_STREAM_OFFLINE" => {
                return Err(VodError::UnsupportedUrl(format!(
                    "YouTube 直播尚未开始或已下播 ({status}): {reason}"
                )));
            }
            "OK" => {}
            other => {
                return Err(VodError::custom(format!(
                    "YouTube 视频不可播放 ({other}): {reason}"
                )));
            }
        }
    }

    let title = video_details
        .and_then(|d| d.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("youtube-{video_id}"));

    let uploader = video_details
        .and_then(|d| d.get("author"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let duration_secs = video_details
        .and_then(|d| d.get("lengthSeconds"))
        .and_then(parse_f64_value);

    let cover_url = video_details
        .and_then(|d| d.pointer("/thumbnail/thumbnails"))
        .and_then(Value::as_array)
        .and_then(|thumbs| {
            thumbs
                .iter()
                .filter_map(|t| {
                    let url = t.get("url")?.as_str()?.trim();
                    if url.is_empty() || validate_vod_url(url).is_err() {
                        return None;
                    }
                    let w = t.get("width").and_then(parse_u64_value).unwrap_or(0);
                    let h = t.get("height").and_then(parse_u64_value).unwrap_or(0);
                    Some((w.saturating_mul(h), url.to_string()))
                })
                .max_by_key(|(area, _)| *area)
                .map(|(_, url)| url)
        });

    let description = video_details
        .and_then(|d| d.get("shortDescription"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let mut formats = Vec::new();
    if let Some(streaming_data) = player.get("streamingData") {
        // 1. Progressive combined formats
        if let Some(prog_list) = streaming_data.get("formats").and_then(Value::as_array) {
            for (idx, item) in prog_list.iter().enumerate() {
                if let Some(fmt) = parse_progressive_format(item, idx, headers) {
                    formats.push(fmt);
                }
            }
        }

        // 2. Adaptive video & audio formats
        if let Some(adaptive) = streaming_data
            .get("adaptiveFormats")
            .and_then(Value::as_array)
        {
            let mut video_mp4 = Vec::new();
            let mut video_webm = Vec::new();
            let mut audio_mp4 = Vec::new();
            let mut audio_webm = Vec::new();

            for (idx, item) in adaptive.iter().enumerate() {
                let Some(parsed) = parse_adaptive_item(item, idx) else {
                    continue;
                };
                match (parsed.is_audio, parsed.container.as_str()) {
                    (false, "mp4") => video_mp4.push(parsed),
                    (false, "webm") => video_webm.push(parsed),
                    (true, "mp4") => audio_mp4.push(parsed),
                    (true, "webm") => audio_webm.push(parsed),
                    _ => {}
                }
            }

            let best_audio_mp4 = pick_best_audio(&audio_mp4);
            let best_audio_webm = pick_best_audio(&audio_webm);

            if best_audio_mp4.is_some() {
                for v in &video_mp4 {
                    formats.push(build_dash_format(v, best_audio_mp4, true, headers));
                }
            }
            if best_audio_webm.is_some() {
                for v in &video_webm {
                    formats.push(build_dash_format(v, best_audio_webm, false, headers));
                }
            }

            for a in &audio_mp4 {
                formats.push(build_audio_only_format(a, "m4a", headers));
            }
            for a in &audio_webm {
                formats.push(build_audio_only_format(a, "webm", headers));
            }
        }
    }

    sort_formats(&mut formats);

    Ok(VodInfo {
        platform: "youtube".to_string(),
        id: video_id.to_string(),
        title,
        uploader,
        duration_secs,
        cover_url,
        webpage_url: webpage_url.to_string(),
        description,
        current_page: None,
        pages: Vec::new(),
        formats,
    })
}

struct ParsedMime {
    is_audio: bool,
    container: String,
    vcodec: Option<String>,
    acodec: Option<String>,
}

fn parse_mime_type(mime: &str) -> Option<ParsedMime> {
    let mut parts = mime.split(';');
    let essence = parts.next()?.trim().to_ascii_lowercase();
    let (is_audio, container) = if essence == "video/mp4" {
        (false, "mp4")
    } else if essence == "video/webm" {
        (false, "webm")
    } else if essence == "audio/mp4" {
        (true, "mp4")
    } else if essence == "audio/webm" {
        (true, "webm")
    } else {
        return None;
    };

    let mut codecs_str = "";
    for param in parts {
        let p = param.trim();
        if let Some((k, v)) = p.split_once('=')
            && k.trim().eq_ignore_ascii_case("codecs")
        {
            codecs_str = v.trim().trim_matches('"').trim_matches('\'');
            break;
        }
    }

    let mut vcodec = None;
    let mut acodec = None;
    for raw_codec in codecs_str.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let lower = raw_codec.to_ascii_lowercase();
        if lower.starts_with("mp4a")
            || lower.starts_with("opus")
            || lower.starts_with("ec-3")
            || lower.starts_with("ac-3")
            || lower.starts_with("flac")
        {
            if acodec.is_none() {
                acodec = Some(normalize_codec(raw_codec));
            }
        } else if vcodec.is_none() {
            vcodec = Some(normalize_codec(raw_codec));
        }
    }

    Some(ParsedMime {
        is_audio,
        container: container.to_string(),
        vcodec,
        acodec,
    })
}

fn parse_progressive_format(
    item: &Value,
    idx: usize,
    headers: &HashMap<String, String>,
) -> Option<VodFormat> {
    let url = item.get("url")?.as_str()?.trim();
    if url.is_empty() || validate_vod_url(url).is_err() {
        return None;
    }
    let mime_raw = item.get("mimeType").and_then(Value::as_str).unwrap_or("");
    let mime = parse_mime_type(mime_raw)?;
    if mime.is_audio {
        return None;
    }

    let itag = item.get("itag").and_then(parse_u64_value);
    let format_id = itag
        .map(|i| i.to_string())
        .unwrap_or_else(|| format!("prog-{idx}"));
    let width = item.get("width").and_then(parse_u64_value).map(|v| v as u32);
    let height = item
        .get("height")
        .and_then(parse_u64_value)
        .map(|v| v as u32);
    let eff_h = effective_height(width, height);
    let fps = sanitize_fps(item.get("fps").and_then(parse_f64_value).map(|v| v as f32));
    let bitrate_kbps = item
        .get("averageBitrate")
        .or_else(|| item.get("bitrate"))
        .and_then(parse_u64_value)
        .map(|b| u32::try_from(b / 1000).unwrap_or(u32::MAX));
    let filesize = item.get("contentLength").and_then(parse_u64_value);

    let is_mp4 = mime.container == "mp4";
    let tier = if is_mp4 { ISOBMFF_MUXABLE_RANK_TIER } else { 0 };
    let container_bonus = if is_mp4 { 4 } else { 1 };
    let codec_bonus = video_codec_rank_bonus(mime.vcodec.as_deref());
    let quality_rank = tier
        .saturating_add(eff_h.unwrap_or(0).saturating_mul(100))
        .saturating_add(fps_rank_u32(fps, 90))
        .saturating_add(container_bonus)
        .saturating_add(codec_bonus);

    let label = format_quality_label(
        eff_h,
        fps,
        mime.vcodec.as_deref(),
        false,
        bitrate_kbps,
    );

    Some(VodFormat {
        format_id,
        label,
        quality_rank,
        width,
        height,
        fps,
        vcodec: mime.vcodec,
        acodec: mime.acodec,
        bitrate_kbps,
        filesize,
        ext: mime.container,
        kind: VodStreamKind::Progressive {
            url: url.to_string(),
            backup_urls: Vec::new(),
        },
        headers: headers.clone(),
        requires_login: false,
        audio_only: false,
    })
}

struct AdaptiveItem {
    format_id: String,
    url: String,
    is_audio: bool,
    container: String,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<f32>,
    vcodec: Option<String>,
    acodec: Option<String>,
    bitrate_kbps: Option<u32>,
    filesize: Option<u64>,
    audio_quality_score: u8,
}

fn parse_adaptive_item(item: &Value, idx: usize) -> Option<AdaptiveItem> {
    let url = item.get("url")?.as_str()?.trim();
    if url.is_empty() || validate_vod_url(url).is_err() {
        return None;
    }
    let mime_raw = item.get("mimeType").and_then(Value::as_str)?;
    let mime = parse_mime_type(mime_raw)?;

    let itag = item.get("itag").and_then(parse_u64_value);
    let prefix = if mime.is_audio { "audio" } else { "dash" };
    let format_id = itag
        .map(|i| i.to_string())
        .unwrap_or_else(|| format!("{prefix}-{idx}"));
    let width = item.get("width").and_then(parse_u64_value).map(|v| v as u32);
    let height = item
        .get("height")
        .and_then(parse_u64_value)
        .map(|v| v as u32);
    let fps = sanitize_fps(item.get("fps").and_then(parse_f64_value).map(|v| v as f32));
    let bitrate_kbps = item
        .get("averageBitrate")
        .or_else(|| item.get("bitrate"))
        .and_then(parse_u64_value)
        .map(|b| u32::try_from(b / 1000).unwrap_or(u32::MAX));
    let filesize = item.get("contentLength").and_then(parse_u64_value);
    let audio_quality_score = match item.get("audioQuality").and_then(Value::as_str) {
        Some("AUDIO_QUALITY_HIGH") => 3,
        Some("AUDIO_QUALITY_MEDIUM") => 2,
        Some("AUDIO_QUALITY_LOW") => 1,
        _ => 0,
    };

    Some(AdaptiveItem {
        format_id,
        url: url.to_string(),
        is_audio: mime.is_audio,
        container: mime.container,
        width,
        height,
        fps,
        vcodec: mime.vcodec,
        acodec: mime.acodec,
        bitrate_kbps,
        filesize,
        audio_quality_score,
    })
}

fn pick_best_audio(items: &[AdaptiveItem]) -> Option<&AdaptiveItem> {
    items
        .iter()
        .max_by_key(|a| (a.audio_quality_score, a.bitrate_kbps.unwrap_or(0)))
}

fn build_dash_format(
    video: &AdaptiveItem,
    audio: Option<&AdaptiveItem>,
    prefer_mp4: bool,
    headers: &HashMap<String, String>,
) -> VodFormat {
    let audio_url = audio.map(|a| a.url.clone());
    let acodec = audio.and_then(|a| a.acodec.clone());
    let bitrate_kbps = match (video.bitrate_kbps, audio.and_then(|a| a.bitrate_kbps)) {
        (Some(v), Some(a)) => Some(v.saturating_add(a)),
        (v, _) => v,
    };
    let filesize = match (video.filesize, audio.and_then(|a| a.filesize)) {
        (Some(v), Some(a)) => Some(v.saturating_add(a)),
        (v, _) => v,
    };
    let eff_h = effective_height(video.width, video.height);
    let tier = if prefer_mp4 {
        ISOBMFF_MUXABLE_RANK_TIER
    } else {
        0
    };
    let container_bonus = if prefer_mp4 { 6 } else { 2 };
    let codec_bonus = video_codec_rank_bonus(video.vcodec.as_deref());
    let quality_rank = tier
        .saturating_add(eff_h.unwrap_or(0).saturating_mul(100))
        .saturating_add(fps_rank_u32(video.fps, 90))
        .saturating_add(container_bonus)
        .saturating_add(codec_bonus);

    let label = format_quality_label(
        eff_h,
        video.fps,
        video.vcodec.as_deref(),
        false,
        bitrate_kbps,
    );

    VodFormat {
        format_id: video.format_id.clone(),
        label,
        quality_rank,
        width: video.width,
        height: video.height,
        fps: video.fps,
        vcodec: video.vcodec.clone(),
        acodec,
        bitrate_kbps,
        filesize,
        ext: video.container.clone(),
        kind: VodStreamKind::Dash {
            video_url: video.url.clone(),
            video_backup_urls: Vec::new(),
            audio_url,
            audio_backup_urls: Vec::new(),
        },
        headers: headers.clone(),
        requires_login: false,
        audio_only: false,
    }
}

fn build_audio_only_format(
    audio: &AdaptiveItem,
    ext: &str,
    headers: &HashMap<String, String>,
) -> VodFormat {
    let mp4_bonus = if ext == "m4a" { 9 } else { 0 };
    let quality_rank = (audio.bitrate_kbps.unwrap_or(0) / 4).clamp(1, 90) + mp4_bonus;
    let label = format_quality_label(None, None, None, true, audio.bitrate_kbps);

    VodFormat {
        format_id: audio.format_id.clone(),
        label,
        quality_rank,
        width: None,
        height: None,
        fps: None,
        vcodec: None,
        acodec: audio.acodec.clone(),
        bitrate_kbps: audio.bitrate_kbps,
        filesize: audio.filesize,
        ext: ext.to_string(),
        kind: VodStreamKind::Progressive {
            url: audio.url.clone(),
            backup_urls: Vec::new(),
        },
        headers: headers.clone(),
        requires_login: false,
        audio_only: true,
    }
}

fn parse_u64_value(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().filter(|n| *n >= 0).map(|n| n as u64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn parse_f64_value(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_server(responses: Vec<(String, String)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut idx = 0usize;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let _ = socket.read(&mut buf).await;
                let (content_type, body) = responses
                    .get(idx)
                    .or_else(|| responses.last())
                    .cloned()
                    .unwrap_or_else(|| ("application/json".to_string(), "{}".to_string()));
                idx += 1;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn matches_youtube_vod_urls_and_rejects_live_channels() {
        let yt = YouTubeVod::new();
        assert!(yt.matches("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(yt.matches("https://youtube.com/watch?v=dQw4w9WgXcQ&t=42s"));
        assert!(yt.matches("https://m.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(yt.matches("https://youtu.be/dQw4w9WgXcQ?si=xyz"));
        assert!(yt.matches("https://www.youtube.com/shorts/dQw4w9WgXcQ"));
        assert!(yt.matches("https://www.youtube.com/embed/dQw4w9WgXcQ"));
        assert!(yt.matches("https://www.youtube.com/live/dQw4w9WgXcQ?si=replay"));
        assert!(yt.matches("https://www.youtube.com/v/dQw4w9WgXcQ"));
        assert!(yt.matches("https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ"));

        // Non-VOD / invalid
        assert!(!yt.matches("https://www.youtube.com/@somechannel/live"));
        assert!(!yt.matches("https://www.youtube.com/channel/UC12345/live"));
        assert!(!yt.matches("https://www.youtube.com/live"));
        assert!(!yt.matches("https://www.youtube.com/watch?list=PL123"));
        assert!(!yt.matches("https://www.youtube.com/watch?v=short"));
        assert!(!yt.matches("https://vimeo.com/76979871"));
        assert!(!yt.matches("http://127.0.0.1/watch?v=dQw4w9WgXcQ"));
    }

    #[test]
    fn parses_progressive_dash_pairing_and_audio_only() {
        let payload = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": {
                "videoId": "dQw4w9WgXcQ",
                "title": "Test Video",
                "author": "Test Channel",
                "lengthSeconds": "212",
                "shortDescription": "Hello world",
                "isLiveContent": false,
                "thumbnail": {
                    "thumbnails": [
                        { "url": "https://i.ytimg.com/small.jpg", "width": 168, "height": 94 },
                        { "url": "https://i.ytimg.com/max.jpg", "width": 1280, "height": 720 }
                    ]
                }
            },
            "streamingData": {
                "formats": [
                    {
                        "itag": 18,
                        "url": "https://cdn.example/prog360.mp4",
                        "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                        "width": 640,
                        "height": 360,
                        "fps": 30,
                        "bitrate": 500000,
                        "contentLength": "10000000"
                    }
                ],
                "adaptiveFormats": [
                    {
                        "itag": 137,
                        "url": "https://cdn.example/v1080.mp4",
                        "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                        "width": 1920,
                        "height": 1080,
                        "fps": 30,
                        "averageBitrate": 4000000,
                        "contentLength": "80000000"
                    },
                    {
                        "itag": 248,
                        "url": "https://cdn.example/v1080.webm",
                        "mimeType": "video/webm; codecs=\"vp9\"",
                        "width": 1920,
                        "height": 1080,
                        "fps": 30,
                        "averageBitrate": 3200000,
                        "contentLength": "64000000"
                    },
                    {
                        "itag": 140,
                        "url": "https://cdn.example/a128.m4a",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "averageBitrate": 128000,
                        "audioQuality": "AUDIO_QUALITY_MEDIUM",
                        "contentLength": "3000000"
                    },
                    {
                        "itag": 251,
                        "url": "https://cdn.example/a160.webm",
                        "mimeType": "audio/webm; codecs=\"opus\"",
                        "averageBitrate": 160000,
                        "audioQuality": "AUDIO_QUALITY_HIGH",
                        "contentLength": "4000000"
                    },
                    {
                        "itag": 299,
                        "signatureCipher": "s=abc&url=https://should-skip",
                        "mimeType": "video/mp4; codecs=\"avc1.64002A\"",
                        "height": 1080
                    }
                ]
            }
        });

        let headers = HashMap::new();
        let info = parse_player_response(
            "dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &payload,
            &headers,
        )
        .unwrap();

        assert_eq!(info.title, "Test Video");
        assert_eq!(info.uploader.as_deref(), Some("Test Channel"));
        assert_eq!(info.duration_secs, Some(212.0));
        assert_eq!(info.cover_url.as_deref(), Some("https://i.ytimg.com/max.jpg"));
        assert_eq!(info.description.as_deref(), Some("Hello world"));

        // 1 prog + 2 dash + 2 audio-only = 5 (signatureCipher skipped)
        assert_eq!(info.formats.len(), 5);
        // MP4 1080p DASH ranked first, followed by in-process-playable Progressive MP4, then WebM DASH
        assert_eq!(info.formats[0].format_id, "137");
        assert_eq!(info.formats[0].ext, "mp4");
        assert_eq!(info.formats[0].filesize, Some(83_000_000));
        assert_eq!(
            info.formats[0].kind,
            VodStreamKind::Dash {
                video_url: "https://cdn.example/v1080.mp4".into(),
                video_backup_urls: vec![],
                audio_url: Some("https://cdn.example/a128.m4a".into()),
                audio_backup_urls: vec![],
            }
        );
        // Progressive 360p MP4 ranks ahead of unmuxable-on-mobile WebM DASH
        assert_eq!(info.formats[1].format_id, "18");
        assert!(matches!(info.formats[1].kind, VodStreamKind::Progressive { .. }));
        // WebM 1080p DASH paired with Opus
        assert_eq!(info.formats[2].format_id, "248");
        assert_eq!(info.formats[2].ext, "webm");
        assert_eq!(
            info.formats[2].kind,
            VodStreamKind::Dash {
                video_url: "https://cdn.example/v1080.webm".into(),
                video_backup_urls: vec![],
                audio_url: Some("https://cdn.example/a160.webm".into()),
                audio_backup_urls: vec![],
            }
        );
        // Audio-only formats last
        assert!(info.formats[3].audio_only);
        assert!(info.formats[4].audio_only);
        assert!(info.formats.iter().any(|f| f.ext == "m4a" && f.audio_only));
        assert!(info.formats.iter().any(|f| f.ext == "webm" && f.audio_only));
    }

    #[test]
    fn login_required_status_returns_error() {
        let payload = json!({
            "playabilityStatus": {
                "status": "LOGIN_REQUIRED",
                "reason": "Sign in to confirm you're not a bot"
            }
        });
        let err = parse_player_response(
            "dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &payload,
            &HashMap::new(),
        )
        .unwrap_err();
        assert!(matches!(err, VodError::LoginRequired(_)));
    }

    #[test]
    fn extracts_initial_player_response_from_html() {
        let html = r#"<html><script>var ytInitialPlayerResponse = {"playabilityStatus":{"status":"OK"},"videoDetails":{"title":"Embedded {Title};"}};</script></html>"#;
        let parsed = extract_initial_player_response(html).unwrap();
        assert_eq!(
            parsed.pointer("/videoDetails/title").and_then(Value::as_str),
            Some("Embedded {Title};")
        );
    }

    #[tokio::test]
    async fn extract_with_mock_server_and_hls_manifest() {
        let hls_manifest = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,FRAME-RATE=60,CODECS=\"avc1.64002a,mp4a.40.2\"\nhttps://cdn.example/1080p60.m3u8\n";

        let req = VodRequest {
            client: reqwest::Client::new(),
            url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string(),
            page: None,
            credentials: VodCredentials::default(),
        };

        // Verify mock server handles LOGIN_REQUIRED across all clients + web fallback cleanly.
        let login_base = spawn_mock_server(vec![(
            "application/json".to_string(),
            json!({
                "playabilityStatus": {
                    "status": "LOGIN_REQUIRED",
                    "reason": "Private video"
                }
            })
            .to_string(),
        )])
        .await;
        let err = extract_with_base(&req, &login_base).await.unwrap_err();
        assert!(matches!(err, VodError::LoginRequired(_)));

        // Verify HLS manifest fetch works end-to-end.
        let hls_only_base = spawn_mock_server(vec![
            ("application/vnd.apple.mpegurl".to_string(), hls_manifest.to_string()),
        ])
        .await;
        let player_json = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": { "videoId": "dQw4w9WgXcQ", "title": "HLS Test" },
            "streamingData": { "hlsManifestUrl": format!("{hls_only_base}/master.m3u8") }
        });
        let info = parse_player_with_hls(
            &req.client,
            "dQw4w9WgXcQ",
            &req.url,
            &player_json,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(info.formats.len(), 1);
        assert_eq!(info.formats[0].height, Some(1080));
        assert!(matches!(info.formats[0].kind, VodStreamKind::Hls { .. }));
    }

    #[test]
    fn best_prefers_mp4_avc_over_av1_and_4k_webm_and_skips_silent_video_mp4() {
        let payload = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": { "videoId": "dQw4w9WgXcQ", "title": "4K Mobile Ranking" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 313,
                        "url": "https://cdn.example/v2160.webm",
                        "mimeType": "video/webm; codecs=\"vp9\"",
                        "width": 3840,
                        "height": 2160,
                        "fps": 30,
                        "averageBitrate": 18000000
                    },
                    {
                        "itag": 271,
                        "url": "https://cdn.example/v1440.webm",
                        "mimeType": "video/webm; codecs=\"vp9\"",
                        "width": 2560,
                        "height": 1440,
                        "fps": 30,
                        "averageBitrate": 9000000
                    },
                    {
                        "itag": 399,
                        "url": "https://cdn.example/v1080-av1.mp4",
                        "mimeType": "video/mp4; codecs=\"av01.0.08M.08\"",
                        "width": 1920,
                        "height": 1080,
                        "fps": 30,
                        "averageBitrate": 2500000
                    },
                    {
                        "itag": 137,
                        "url": "https://cdn.example/v1080-avc.mp4",
                        "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                        "width": 1920,
                        "height": 1080,
                        "fps": 30,
                        "averageBitrate": 4000000
                    },
                    {
                        "itag": 140,
                        "url": "https://cdn.example/a128.m4a",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "averageBitrate": 128000,
                        "audioQuality": "AUDIO_QUALITY_MEDIUM"
                    },
                    {
                        "itag": 251,
                        "url": "https://cdn.example/a160.webm",
                        "mimeType": "audio/webm; codecs=\"opus\"",
                        "averageBitrate": 160000,
                        "audioQuality": "AUDIO_QUALITY_HIGH"
                    }
                ]
            }
        });

        let info = parse_player_response(
            "dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &payload,
            &HashMap::new(),
        )
        .unwrap();

        let best = select_format(&info.formats, Some("best")).unwrap();
        assert_eq!(best.format_id, "137");
        assert_eq!(best.ext, "mp4");
        assert_eq!(best.vcodec.as_deref(), Some("AVC"));
        assert_eq!(info.formats[1].format_id, "399");
        assert_eq!(info.formats[1].vcodec.as_deref(), Some("AV1"));

        // When no MP4 audio track is available, video_mp4 must not emit silent A/V formats
        let no_mp4_audio = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": { "videoId": "dQw4w9WgXcQ", "title": "Silent Guard" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 137,
                        "url": "https://cdn.example/v1080-avc.mp4",
                        "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                        "width": 1920,
                        "height": 1080,
                        "fps": 30
                    },
                    {
                        "itag": 251,
                        "url": "https://cdn.example/a160.webm",
                        "mimeType": "audio/webm; codecs=\"opus\"",
                        "averageBitrate": 160000
                    }
                ]
            }
        });
        let info_no_aud = parse_player_response(
            "dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &no_mp4_audio,
            &HashMap::new(),
        )
        .unwrap();
        assert!(info_no_aud.formats.iter().all(|f| f.format_id != "137"));
    }

    #[tokio::test]
    async fn live_and_upcoming_short_circuit_immediately_after_first_innertube_call() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                hits_clone.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let body = json!({
                    "playabilityStatus": { "status": "OK" },
                    "videoDetails": {
                        "videoId": "dQw4w9WgXcQ",
                        "title": "Currently Live",
                        "isLive": true
                    }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let req = VodRequest {
            client: reqwest::Client::new(),
            url: "https://www.youtube.com/live/dQw4w9WgXcQ".to_string(),
            page: None,
            credentials: VodCredentials::default(),
        };
        let err = extract_with_base(&req, &format!("http://{addr}"))
            .await
            .unwrap_err();
        assert!(matches!(err, VodError::UnsupportedUrl(_)));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Verify isUpcoming == true also returns UnsupportedUrl
        let upcoming_err = parse_player_response(
            "dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &json!({
                "playabilityStatus": { "status": "LIVE_STREAM_OFFLINE", "reason": "Premieres in 10 minutes" },
                "videoDetails": { "videoId": "dQw4w9WgXcQ", "isUpcoming": true }
            }),
            &HashMap::new(),
        )
        .unwrap_err();
        assert!(matches!(upcoming_err, VodError::UnsupportedUrl(_)));

        // Verify hlsManifestUrl is NOT fetched when MP4 adaptiveFormats already cover >=1080p
        let hls_hits = Arc::new(AtomicUsize::new(0));
        let hls_hits_clone = hls_hits.clone();
        let hls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hls_addr = hls_listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = hls_listener.accept().await {
                hls_hits_clone.fetch_add(1, Ordering::SeqCst);
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\n#EXTM3U")
                    .await;
            }
        });
        let fhd_player = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": { "videoId": "dQw4w9WgXcQ", "title": "Skip HLS" },
            "streamingData": {
                "hlsManifestUrl": format!("http://{hls_addr}/should-not-fetch.m3u8"),
                "adaptiveFormats": [
                    {
                        "itag": 137,
                        "url": "https://cdn.example/v1080.mp4",
                        "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                        "width": 1920,
                        "height": 1080,
                        "fps": 30
                    },
                    {
                        "itag": 140,
                        "url": "https://cdn.example/a128.m4a",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let info = parse_player_with_hls(
            &req.client,
            "dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &fhd_player,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(info.formats[0].format_id, "137");
        assert_eq!(hls_hits.load(Ordering::SeqCst), 0);
    }
}
