use super::types::*;
use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, ORIGIN, REFERER, USER_AGENT};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use url::Url;

const TWITCH_GQL_URL: &str = "https://gql.twitch.tv/gql";
const TWITCH_USHER_BASE: &str = "https://usher.ttvnw.net";
const TWITCH_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const TWITCH_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

pub struct TwitchVod;

impl Default for TwitchVod {
    fn default() -> Self {
        Self::new()
    }
}

impl TwitchVod {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl VodPlugin for TwitchVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "twitch",
            name: "Twitch",
            display_name: "Twitch",
            example_urls: &[
                "https://www.twitch.tv/videos/1234567890",
                "https://clips.twitch.tv/AwkwardHelplessSalamanderSwiftRage",
            ],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }

    fn matches(&self, url: &str) -> bool {
        validate_vod_url(url).is_ok() && parse_twitch_target(url).is_some()
    }

    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        extract_with_endpoints(&request, TWITCH_GQL_URL, TWITCH_USHER_BASE).await
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TwitchTarget {
    Vod(String),
    Clip(String),
}

fn is_valid_clip_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn parse_twitch_target(raw: &str) -> Option<TwitchTarget> {
    let parsed = Url::parse(raw.trim()).ok()?;
    let host = parsed.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();

    if host == "clips.twitch.tv" {
        let first = segments.first().copied()?;
        if first.eq_ignore_ascii_case("embed") {
            let clip_slug = parsed
                .query_pairs()
                .find(|(k, _)| k.eq_ignore_ascii_case("clip"))
                .map(|(_, v)| v.trim().to_string())?;
            if is_valid_clip_slug(&clip_slug) {
                return Some(TwitchTarget::Clip(clip_slug));
            }
            return None;
        }
        if is_valid_clip_slug(first) {
            return Some(TwitchTarget::Clip(first.to_string()));
        }
        return None;
    }

    if matches!(host.as_str(), "twitch.tv" | "www.twitch.tv" | "m.twitch.tv") {
        if segments.len() >= 2
            && segments[0].eq_ignore_ascii_case("videos")
            && segments[1].bytes().all(|b| b.is_ascii_digit())
            && !segments[1].is_empty()
        {
            return Some(TwitchTarget::Vod(segments[1].to_string()));
        }
        if segments.len() >= 3 && segments[1].eq_ignore_ascii_case("clip") {
            let slug = segments[2];
            if is_valid_clip_slug(slug) {
                return Some(TwitchTarget::Clip(slug.to_string()));
            }
        }
    }

    None
}

fn extract_oauth_token(credential: &str) -> Option<String> {
    let trimmed = credential.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("OAuth ").or_else(|| trimmed.strip_prefix("oauth ")) {
        let tok = rest.trim();
        return (!tok.is_empty()).then(|| tok.to_string());
    }
    if !trimmed.contains('=') {
        return Some(trimmed.to_string());
    }
    for part in trimmed.split(';') {
        if let Some((k, v)) = part.trim().split_once('=')
            && k.trim().eq_ignore_ascii_case("auth-token")
        {
            let val = v.trim().trim_matches('"');
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn twitch_media_headers() -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), TWITCH_USER_AGENT.to_string());
    headers.insert("Referer".to_string(), "https://www.twitch.tv/".to_string());
    headers.insert("Origin".to_string(), "https://www.twitch.tv".to_string());
    headers
}

async fn extract_with_endpoints(
    request: &VodRequest,
    gql_url: &str,
    usher_base: &str,
) -> VodResult<VodInfo> {
    validate_vod_url(&request.url)?;
    let target = parse_twitch_target(&request.url)
        .ok_or_else(|| VodError::UnsupportedUrl(request.url.clone()))?;
    let oauth_token = request
        .credentials
        .cookie_for("twitch")
        .and_then(extract_oauth_token);

    match target {
        TwitchTarget::Vod(video_id) => {
            extract_vod(&request.client, gql_url, usher_base, &video_id, oauth_token.as_deref())
                .await
        }
        TwitchTarget::Clip(slug) => {
            extract_clip(&request.client, gql_url, &slug, oauth_token.as_deref()).await
        }
    }
}

async fn post_gql(
    http: &reqwest::Client,
    gql_url: &str,
    body: &Value,
    oauth_token: Option<&str>,
) -> VodResult<Value> {
    let mut req = http
        .post(gql_url)
        .header("Client-ID", TWITCH_CLIENT_ID)
        .header(CONTENT_TYPE, "application/json")
        .header(USER_AGENT, TWITCH_USER_AGENT)
        .header(ORIGIN, "https://www.twitch.tv")
        .header(REFERER, "https://www.twitch.tv/")
        .json(body);

    if let Some(tok) = oauth_token {
        req = req.header(AUTHORIZATION, format!("OAuth {tok}"));
    }

    let resp = req.send().await?;
    if !resp.status().is_success() {
        return Err(VodError::custom(format!("Twitch GQL HTTP {}", resp.status())));
    }
    read_json_bounded(resp, MAX_VOD_RESPONSE_BYTES).await
}

async fn extract_vod(
    http: &reqwest::Client,
    gql_url: &str,
    usher_base: &str,
    video_id: &str,
    oauth_token: Option<&str>,
) -> VodResult<VodInfo> {
    let query = json!({
        "query": r#"query VodInfoAndToken($id: ID!) {
            video(id: $id) {
                id
                title
                lengthSeconds
                description
                previewThumbnailURL(width: 1280, height: 720)
                owner {
                    displayName
                    login
                }
            }
            videoPlaybackAccessToken(id: $id, params: { platform: "web", playerBackend: "mediaplayer", playerType: "site" }) {
                value
                signature
            }
        }"#,
        "variables": { "id": video_id },
    });

    let gql_json = post_gql(http, gql_url, &query, oauth_token).await?;
    let video = gql_json
        .pointer("/data/video")
        .filter(|v| !v.is_null())
        .ok_or_else(|| VodError::custom(format!("未找到 Twitch VOD: {video_id}")))?;
    let token_obj = gql_json
        .pointer("/data/videoPlaybackAccessToken")
        .filter(|v| !v.is_null())
        .ok_or_else(|| VodError::custom("Twitch 未返回 VOD 播放令牌"))?;

    let token_val = token_obj
        .get("value")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| VodError::custom("Twitch VOD 令牌 value 为空"))?;
    let signature = token_obj
        .get("signature")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| VodError::custom("Twitch VOD 令牌 signature 为空"))?;

    let mut usher_url = Url::parse(&format!("{}/vod/{video_id}.m3u8", usher_base.trim_end_matches('/')))?;
    usher_url
        .query_pairs_mut()
        .append_pair("allow_source", "true")
        .append_pair("allow_audio_only", "true")
        .append_pair("sig", signature)
        .append_pair("token", token_val);

    let resp = http
        .get(usher_url.clone())
        .header(USER_AGENT, TWITCH_USER_AGENT)
        .header(REFERER, "https://www.twitch.tv/")
        .header(ORIGIN, "https://www.twitch.tv")
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(VodError::custom(format!(
            "Twitch Usher playlist HTTP {}",
            resp.status()
        )));
    }
    let manifest_text = read_text_bounded(resp, MAX_VOD_M3U8_BYTES).await?;
    let headers = twitch_media_headers();
    let formats = parse_twitch_usher_manifest(usher_url.as_str(), &manifest_text, &headers);
    if formats.is_empty() {
        return Err(VodError::custom(format!(
            "Twitch VOD {video_id} 未解析出任何可用清晰度"
        )));
    }

    let title = video
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("twitch-{video_id}"));
    let uploader = video
        .pointer("/owner/displayName")
        .or_else(|| video.pointer("/owner/login"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let duration_secs = video
        .get("lengthSeconds")
        .and_then(|v| v.as_f64().or_else(|| v.as_u64().map(|n| n as f64)));
    let cover_url = video
        .get("previewThumbnailURL")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok())
        .map(ToOwned::to_owned);
    let description = video
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let webpage_url = format!("https://www.twitch.tv/videos/{video_id}");
    validate_vod_url(&webpage_url)?;

    Ok(VodInfo {
        platform: "twitch".to_string(),
        id: video_id.to_string(),
        title,
        uploader,
        duration_secs,
        cover_url,
        webpage_url,
        description,
        current_page: None,
        pages: Vec::new(),
        formats,
    })
}

fn parse_twitch_usher_manifest(
    master_url: &str,
    manifest_text: &str,
    headers: &HashMap<String, String>,
) -> Vec<VodFormat> {
    let mut formats = parse_hls_master_qualities(master_url, manifest_text, headers);
    // Replace generic HLS audio-only stream with Twitch's explicit `hls-audio-only` `.ts` entry
    formats.retain(|f| !f.audio_only && !(f.height.is_none() && f.vcodec.is_none() && f.acodec.is_some()));

    if let Some(audio_fmt) = extract_twitch_audio_only(master_url, manifest_text, headers) {
        formats.push(audio_fmt);
    }

    sort_formats(&mut formats);
    formats
}

fn extract_twitch_audio_only(
    master_url: &str,
    manifest_text: &str,
    headers: &HashMap<String, String>,
) -> Option<VodFormat> {
    let base = Url::parse(master_url).ok();
    let lines: Vec<&str> = manifest_text.lines().map(str::trim).collect();
    for (idx, line) in lines.iter().enumerate() {
        if line.starts_with("#EXT-X-STREAM-INF:") {
            let upper = line.to_ascii_uppercase();
            if upper.contains("VIDEO=\"AUDIO_ONLY\"") {
                let bandwidth = extract_attr_value(line, "BANDWIDTH")
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(|b| u32::try_from(b / 1000).unwrap_or(u32::MAX));
                let mut next = idx + 1;
                while next < lines.len() && (lines[next].is_empty() || lines[next].starts_with('#')) {
                    next += 1;
                }
                if next < lines.len() {
                    let uri = resolve_m3u8_uri(base.as_ref(), lines[next])?;
                    return Some(VodFormat {
                        format_id: "hls-audio-only".to_string(),
                        label: format_quality_label(None, None, None, true, bandwidth),
                        quality_rank: (bandwidth.unwrap_or(64) / 4).clamp(1, 99),
                        width: None,
                        height: None,
                        fps: None,
                        vcodec: None,
                        acodec: Some("AAC".to_string()),
                        bitrate_kbps: bandwidth,
                        filesize: None,
                        ext: "ts".to_string(),
                        kind: VodStreamKind::Hls {
                            manifest_url: uri,
                            audio_manifest_url: None,
                        },
                        headers: headers.clone(),
                        requires_login: false,
                        audio_only: true,
                    });
                }
            }
        }
    }
    None
}

fn extract_attr_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let (_, attrs) = line.split_once(':')?;
    for part in attrs.split(',') {
        if let Some((k, v)) = part.split_once('=')
            && k.trim().eq_ignore_ascii_case(key)
        {
            return Some(v.trim().trim_matches('"'));
        }
    }
    None
}

async fn extract_clip(
    http: &reqwest::Client,
    gql_url: &str,
    slug: &str,
    oauth_token: Option<&str>,
) -> VodResult<VodInfo> {
    let query = json!({
        "operationName": "VideoAccessToken_Clip",
        "query": r#"query VideoAccessToken_Clip($slug: ID!) {
            clip(slug: $slug) {
                id
                slug
                title
                durationSeconds
                thumbnailURL
                broadcaster {
                    displayName
                    login
                }
                videoQualities {
                    frameRate
                    quality
                    sourceURL
                }
                playbackAccessToken(params: { platform: "web", playerBackend: "mediaplayer", playerType: "site" }) {
                    signature
                    value
                }
            }
        }"#,
        "variables": { "slug": slug },
    });

    let gql_json = post_gql(http, gql_url, &query, oauth_token).await?;
    parse_clip_response(slug, &gql_json)
}

fn parse_clip_response(slug: &str, gql_json: &Value) -> VodResult<VodInfo> {
    let clip = gql_json
        .pointer("/data/clip")
        .filter(|v| !v.is_null())
        .ok_or_else(|| VodError::custom(format!("未找到 Twitch Clip: {slug}")))?;

    let token_obj = clip
        .get("playbackAccessToken")
        .filter(|v| !v.is_null())
        .ok_or_else(|| VodError::custom("Twitch Clip 未返回播放令牌"))?;
    let sig = token_obj
        .get("signature")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| VodError::custom("Twitch Clip signature 为空"))?;
    let token = token_obj
        .get("value")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| VodError::custom("Twitch Clip token 为空"))?;

    let headers = twitch_media_headers();
    let mut formats = Vec::new();
    let mut used_ids = HashSet::new();
    if let Some(qualities) = clip.get("videoQualities").and_then(Value::as_array) {
        for (idx, q) in qualities.iter().enumerate() {
            let Some(source_url) = q
                .get("sourceURL")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok())
            else {
                continue;
            };
            let Ok(mut signed) = Url::parse(source_url) else {
                continue;
            };
            signed
                .query_pairs_mut()
                .append_pair("sig", sig)
                .append_pair("token", token);
            let signed_str = signed.to_string();
            if validate_vod_url(&signed_str).is_err() {
                continue;
            }

            let quality_str = q.get("quality").and_then(Value::as_str).unwrap_or("");
            let height = quality_str
                .trim_end_matches(|c: char| !c.is_ascii_digit())
                .parse::<u32>()
                .ok()
                .filter(|&h| h > 0);
            let fps = sanitize_fps(q.get("frameRate").and_then(Value::as_f64).map(|f| f as f32));
            let base_id = match (height, fps) {
                (Some(h), Some(f)) if f >= 50.0 => format!("clip-{h}p60"),
                (Some(h), _) => format!("clip-{h}p"),
                _ => format!("clip-{idx}"),
            };
            let mut format_id = base_id.clone();
            if !used_ids.insert(format_id.clone()) {
                let mut n = idx;
                loop {
                    let cand = format!("{base_id}-{n}");
                    if used_ids.insert(cand.clone()) {
                        format_id = cand;
                        break;
                    }
                    n += 1;
                }
            }
            let quality_rank = height
                .unwrap_or(0)
                .saturating_mul(100)
                .saturating_add(fps_rank_u32(fps, 99));
            let label = format_quality_label(height, fps, Some("AVC"), false, None);

            formats.push(VodFormat {
                format_id,
                label,
                quality_rank,
                width: None,
                height,
                fps,
                vcodec: Some("AVC".to_string()),
                acodec: Some("AAC".to_string()),
                bitrate_kbps: None,
                filesize: None,
                ext: "mp4".to_string(),
                kind: VodStreamKind::Progressive {
                    url: signed_str,
                    backup_urls: Vec::new(),
                },
                headers: headers.clone(),
                requires_login: false,
                audio_only: false,
            });
        }
    }

    if formats.is_empty() {
        return Err(VodError::custom(format!("Twitch Clip {slug} 未包含可下载清晰度")));
    }
    sort_formats(&mut formats);

    let title = clip
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("twitch-clip-{slug}"));
    let uploader = clip
        .pointer("/broadcaster/displayName")
        .or_else(|| clip.pointer("/broadcaster/login"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let duration_secs = clip.get("durationSeconds").and_then(Value::as_f64);
    let cover_url = clip
        .get("thumbnailURL")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok())
        .map(ToOwned::to_owned);
    let canonical_slug = clip
        .get("slug")
        .and_then(Value::as_str)
        .filter(|s| is_valid_clip_slug(s))
        .unwrap_or(slug);
    let webpage_url = format!("https://clips.twitch.tv/{canonical_slug}");
    validate_vod_url(&webpage_url)?;

    Ok(VodInfo {
        platform: "twitch".to_string(),
        id: canonical_slug.to_string(),
        title,
        uploader,
        duration_secs,
        cover_url,
        webpage_url,
        description: None,
        current_page: None,
        pages: Vec::new(),
        formats,
    })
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
                let (ct, body) = responses
                    .get(idx)
                    .or_else(|| responses.last())
                    .cloned()
                    .unwrap_or_else(|| ("application/json".to_string(), "{}".to_string()));
                idx += 1;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn matches_twitch_vod_and_clip_urls_only() {
        let tw = TwitchVod::new();
        assert!(tw.matches("https://www.twitch.tv/videos/1234567890"));
        assert!(tw.matches("https://m.twitch.tv/videos/1234567890?t=10s"));
        assert!(tw.matches("https://clips.twitch.tv/AwkwardSlug_123"));
        assert!(tw.matches("https://clips.twitch.tv/embed?clip=AwkwardSlug_123&parent=example.com"));
        assert!(tw.matches("https://www.twitch.tv/shroud/clip/AwkwardSlug_123"));
        assert!(tw.matches("https://m.twitch.tv/shroud/clip/AwkwardSlug_123"));

        // Plain live channel URLs & incomplete embed must NOT match
        assert!(!tw.matches("https://clips.twitch.tv/embed"));
        assert!(!tw.matches("https://www.twitch.tv/shroud"));
        assert!(!tw.matches("https://www.twitch.tv/shroud/videos"));
        assert!(!tw.matches("https://www.twitch.tv/videos/notnumeric"));
        assert!(!tw.matches("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
    }

    #[test]
    fn extracts_oauth_token_from_cookie_or_raw() {
        assert_eq!(
            extract_oauth_token("unique_id=abc; auth-token=secret123; twilight-user=x").as_deref(),
            Some("secret123")
        );
        assert_eq!(extract_oauth_token("rawtoken999").as_deref(), Some("rawtoken999"));
        assert_eq!(extract_oauth_token("OAuth tok42").as_deref(), Some("tok42"));
        assert_eq!(extract_oauth_token("other=1"), None);
    }

    #[tokio::test]
    async fn extracts_vod_via_mock_gql_and_usher() {
        let gql_resp = json!({
            "data": {
                "video": {
                    "id": "1234567890",
                    "title": "Epic Stream VOD",
                    "lengthSeconds": 3600,
                    "description": "Recorded live",
                    "previewThumbnailURL": "https://static-cdn.jtvnw.net/thumb.jpg",
                    "owner": { "displayName": "CoolStreamer", "login": "coolstreamer" }
                },
                "videoPlaybackAccessToken": {
                    "value": "{\"vod_id\":1234567890}",
                    "signature": "sigabc"
                }
            }
        });
        let usher_m3u8 = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=6200000,RESOLUTION=1920x1080,FRAME-RATE=60.0,CODECS=\"avc1.64002A,mp4a.40.2\",VIDEO=\"chunked\"
https://video-edge.example/1080p60/index-dvr.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,FRAME-RATE=30.0,CODECS=\"avc1.4D401F,mp4a.40.2\",VIDEO=\"720p30\"
https://video-edge.example/720p30/index-dvr.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\",VIDEO=\"audio_only\"
https://video-edge.example/audio_only/index-dvr.m3u8
";
        let gql_server = spawn_mock_server(vec![("application/json".to_string(), gql_resp.to_string())]).await;
        let usher_server = spawn_mock_server(vec![(
            "application/vnd.apple.mpegurl".to_string(),
            usher_m3u8.to_string(),
        )])
        .await;

        let req = VodRequest {
            client: reqwest::Client::new(),
            url: "https://www.twitch.tv/videos/1234567890".to_string(),
            page: None,
            credentials: VodCredentials::default(),
        };
        let info = extract_with_endpoints(&req, &gql_server, &usher_server).await.unwrap();
        assert_eq!(info.platform, "twitch");
        assert_eq!(info.id, "1234567890");
        assert_eq!(info.title, "Epic Stream VOD");
        assert_eq!(info.uploader.as_deref(), Some("CoolStreamer"));
        assert_eq!(info.duration_secs, Some(3600.0));
        assert_eq!(info.formats.len(), 3);
        assert_eq!(info.formats[0].height, Some(1080));
        assert_eq!(info.formats[1].height, Some(720));
        assert!(info.formats[2].audio_only);
        assert_eq!(info.formats[2].ext, "ts");
    }

    #[tokio::test]
    async fn extracts_clip_with_signed_mp4_qualities() {
        let clip_resp = json!({
            "data": {
                "clip": {
                    "id": "999",
                    "slug": "GreatPlay123",
                    "title": "Insane Clutch",
                    "durationSeconds": 30.5,
                    "thumbnailURL": "https://clips-media.example/thumb.jpg",
                    "broadcaster": { "displayName": "ProPlayer", "login": "proplayer" },
                    "videoQualities": [
                        { "frameRate": 30.0, "quality": "720", "sourceURL": "https://clips-media.example/clip-720.mp4" },
                        { "frameRate": 60.0, "quality": "1080", "sourceURL": "https://clips-media.example/clip-1080-a.mp4" },
                        { "frameRate": 60.0, "quality": "1080", "sourceURL": "https://clips-media.example/clip-1080-b.mp4" }
                    ],
                    "playbackAccessToken": {
                        "signature": "clipsig",
                        "value": "{\"clip_uri\":\"abc\"}"
                    }
                }
            }
        });
        let gql_server = spawn_mock_server(vec![("application/json".to_string(), clip_resp.to_string())]).await;
        let req = VodRequest {
            client: reqwest::Client::new(),
            url: "https://clips.twitch.tv/embed?clip=GreatPlay123".to_string(),
            page: None,
            credentials: VodCredentials::default(),
        };
        let info = extract_with_endpoints(&req, &gql_server, &gql_server).await.unwrap();
        assert_eq!(info.id, "GreatPlay123");
        assert_eq!(info.title, "Insane Clutch");
        assert_eq!(info.formats.len(), 3);
        assert_ne!(info.formats[0].format_id, info.formats[1].format_id);
        assert_eq!(info.formats[0].height, Some(1080));
        assert_eq!(info.formats[0].fps, Some(60.0));
        match &info.formats[0].kind {
            VodStreamKind::Progressive { url, .. } => {
                assert!(url.contains("sig=clipsig"));
                assert!(url.contains("token="));
            }
            other => panic!("expected Progressive, got {other:?}"),
        }
    }
}
