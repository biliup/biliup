use super::types::*;
use async_trait::async_trait;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, COOKIE, USER_AGENT};
use std::collections::{HashMap, HashSet};

const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "m4a", "webm", "mkv", "mov", "flv", "ts", "mp3", "aac",
];

pub struct DirectVod;

impl Default for DirectVod {
    fn default() -> Self {
        Self::new()
    }
}

impl DirectVod {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl VodPlugin for DirectVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "direct",
            name: "Direct",
            display_name: "直链 / HLS / 通用网页",
            example_urls: &[
                "https://example.com/video.mp4",
                "https://example.com/master.m3u8",
            ],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }

    fn matches(&self, url: &str) -> bool {
        validate_vod_url(url).is_ok()
    }

    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        validate_vod_url(&request.url)?;

        let raw_cookie = request
            .credentials
            .raw_cookie
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let initial_headers = headers_for_target(&request.url, &request.url, raw_cookie);

        let url_ext = ext_from_url(&request.url);

        // 1. Direct .m3u8 URL
        if url_ext.as_deref() == Some("m3u8") {
            return extract_hls(&request.client, &request.url, &request.url, raw_cookie).await;
        }

        // 2. Direct video/audio file URL by extension (unless HEAD reveals an HTML wrapper page)
        if let Some(ext) = url_ext.as_deref().filter(|e| MEDIA_EXTENSIONS.contains(e)) {
            let mut filesize = None;
            let mut head_ct = None;
            let mut head_final_url: Option<String> = None;
            if let Ok(resp) = apply_headers(request.client.head(&request.url), &initial_headers)
                .send()
                .await
                && resp.status().is_success()
            {
                let u = resp.url().to_string();
                if validate_vod_url(&u).is_ok() {
                    head_final_url = Some(u);
                }
                filesize = parse_content_length(resp.headers());
                head_ct = header_content_type(resp.headers());
            }
            if head_ct
                .as_deref()
                .is_some_and(|ct| ct.contains("mpegurl"))
            {
                return extract_hls(&request.client, &request.url, &request.url, raw_cookie).await;
            }
            let is_html_landing = head_ct.as_deref().is_some_and(|ct| {
                ct.contains("text/html") || ct.contains("application/xhtml+xml")
            });
            if !is_html_landing {
                let media_url = head_final_url.as_deref().unwrap_or(&request.url);
                let fmt_headers = headers_for_target(&request.url, media_url, raw_cookie);
                return Ok(build_progressive_info(media_url, ext, filesize, fmt_headers));
            }
        }

        // 3. Probe unknown (or HTML-wrapped) URL via GET and inspect Content-Type before buffering body
        let resp = apply_headers(request.client.get(&request.url), &initial_headers)
            .send()
            .await?;
        let status = resp.status();
        let final_url = resp.url().to_string();
        validate_vod_url(&final_url)?;
        if !status.is_success() {
            return Err(VodError::custom(format!("请求失败: HTTP {status}")));
        }

        let content_type = header_content_type(resp.headers()).unwrap_or_default();
        let content_length = parse_content_length(resp.headers());

        if content_type.contains("mpegurl") {
            let manifest = read_text_bounded(resp, MAX_VOD_M3U8_BYTES).await?;
            return build_hls_info(&final_url, &manifest, &request.url, raw_cookie);
        }

        if content_type.starts_with("video/") || content_type.starts_with("audio/") {
            let ext = ext_from_content_type(&content_type)
                .map(str::to_string)
                .or_else(|| ext_from_url(&final_url))
                .unwrap_or_else(|| {
                    if content_type.starts_with("audio/") {
                        "m4a".to_string()
                    } else {
                        "mp4".to_string()
                    }
                });
            let fmt_headers = headers_for_target(&request.url, &final_url, raw_cookie);
            return Ok(build_progressive_info(
                &final_url,
                &ext,
                content_length,
                fmt_headers,
            ));
        }

        let is_html_like = content_type.is_empty()
            || content_type.contains("text/html")
            || content_type.contains("application/xhtml+xml");
        if !is_html_like {
            return Err(VodError::UnsupportedUrl(request.url));
        }

        let body = read_body_capped(resp, MAX_HTML_BYTES).await?;
        if body.trim_start().starts_with("#EXTM3U") {
            return build_hls_info(&final_url, &body, &request.url, raw_cookie);
        }

        extract_from_html(&body, &final_url, &request.url, raw_cookie)
    }
}

fn same_origin_for_cookie(request_url: &str, target_url: &str) -> bool {
    let (Ok(req), Ok(target)) = (url::Url::parse(request_url), url::Url::parse(target_url)) else {
        return false;
    };
    let (Some(req_host), Some(target_host)) = (req.host_str(), target.host_str()) else {
        return false;
    };
    if !req_host
        .trim_end_matches('.')
        .eq_ignore_ascii_case(target_host.trim_end_matches('.'))
    {
        return false;
    }
    // Never downgrade HTTPS cookies over plaintext HTTP or across different ports.
    if req.scheme() == target.scheme() {
        return req.port_or_known_default() == target.port_or_known_default();
    }
    req.scheme() == "http" && req.port().is_none() && target.scheme() == "https" && target.port().is_none()
}

fn headers_for_target(
    request_url: &str,
    target_url: &str,
    raw_cookie: Option<&str>,
) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), DEFAULT_USER_AGENT.to_string());
    if let Some(cookie) = raw_cookie
        && same_origin_for_cookie(request_url, target_url)
    {
        headers.insert("Cookie".to_string(), cookie.to_string());
    }
    headers
}

fn apply_headers(
    mut builder: reqwest::RequestBuilder,
    headers: &HashMap<String, String>,
) -> reqwest::RequestBuilder {
    if let Some(ua) = headers.get("User-Agent") {
        builder = builder.header(USER_AGENT, ua);
    }
    if let Some(cookie) = headers.get("Cookie") {
        builder = builder.header(COOKIE, cookie);
    }
    builder
}

fn header_content_type(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
}

fn parse_content_length(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|len| *len > 0)
}

async fn read_body_capped(mut resp: reqwest::Response, max_bytes: usize) -> VodResult<String> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        if chunk.len() <= remaining {
            buf.extend_from_slice(&chunk);
        } else {
            buf.extend_from_slice(&chunk[..remaining]);
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn extract_hls(
    client: &reqwest::Client,
    manifest_url: &str,
    request_url: &str,
    raw_cookie: Option<&str>,
) -> VodResult<VodInfo> {
    validate_vod_url(manifest_url)?;
    let req_headers = headers_for_target(request_url, manifest_url, raw_cookie);
    let resp = apply_headers(client.get(manifest_url), &req_headers)
        .send()
        .await?;
    let status = resp.status();
    let final_url = resp.url().to_string();
    validate_vod_url(&final_url)?;
    if !status.is_success() {
        return Err(VodError::custom(format!("HLS 播放列表请求失败: HTTP {status}")));
    }
    let manifest = read_text_bounded(resp, MAX_VOD_M3U8_BYTES).await?;
    build_hls_info(&final_url, &manifest, request_url, raw_cookie)
}

fn build_hls_info(
    manifest_url: &str,
    manifest: &str,
    request_url: &str,
    raw_cookie: Option<&str>,
) -> VodResult<VodInfo> {
    validate_vod_url(manifest_url)?;
    let title = filename_title_from_url(manifest_url);
    let mut base_headers = HashMap::new();
    base_headers.insert("User-Agent".to_string(), DEFAULT_USER_AGENT.to_string());

    let mut formats = if manifest.contains("#EXT-X-STREAM-INF") {
        parse_hls_master_qualities(manifest_url, manifest, &base_headers)
    } else {
        Vec::new()
    };

    if formats.is_empty() {
        if !manifest.contains("#EXTM3U") && !manifest.contains("#EXT-X-") {
            return Err(VodError::custom("无效的 HLS M3U8 播放列表"));
        }
        formats.push(VodFormat {
            format_id: "hls-default".to_string(),
            label: "默认画质 · HLS".to_string(),
            quality_rank: 100,
            width: None,
            height: None,
            fps: None,
            vcodec: None,
            acodec: None,
            bitrate_kbps: None,
            filesize: None,
            ext: "mp4".to_string(),
            kind: VodStreamKind::Hls {
                manifest_url: manifest_url.to_string(),
                audio_manifest_url: None,
            },
            headers: base_headers,
            requires_login: false,
            audio_only: false,
        });
    }

    if let Some(cookie) = raw_cookie {
        for fmt in &mut formats {
            if let VodStreamKind::Hls {
                manifest_url: ref v_url,
                audio_manifest_url: ref a_url,
            } = fmt.kind
                && same_origin_for_cookie(request_url, v_url)
                && a_url
                    .as_deref()
                    .is_none_or(|au| same_origin_for_cookie(request_url, au))
            {
                fmt.headers.insert("Cookie".to_string(), cookie.to_string());
            }
        }
    }

    Ok(VodInfo {
        platform: "direct".to_string(),
        id: short_id_from_url(manifest_url),
        title,
        uploader: host_from_url(manifest_url),
        duration_secs: None,
        cover_url: None,
        webpage_url: manifest_url.to_string(),
        description: None,
        current_page: None,
        pages: Vec::new(),
        formats,
    })
}

fn build_progressive_info(
    media_url: &str,
    ext: &str,
    filesize: Option<u64>,
    headers: HashMap<String, String>,
) -> VodInfo {
    let audio_only = is_audio_ext(ext);
    let ext_upper = ext.to_ascii_uppercase();
    let label = if audio_only {
        format!("仅音频 · {ext_upper}")
    } else {
        format!("原始直链 · {ext_upper}")
    };

    VodInfo {
        platform: "direct".to_string(),
        id: short_id_from_url(media_url),
        title: filename_title_from_url(media_url),
        uploader: host_from_url(media_url),
        duration_secs: None,
        cover_url: None,
        webpage_url: media_url.to_string(),
        description: None,
        current_page: None,
        pages: Vec::new(),
        formats: vec![VodFormat {
            format_id: format!("direct-{ext}"),
            label,
            quality_rank: if audio_only { 10 } else { 100 },
            width: None,
            height: None,
            fps: None,
            vcodec: None,
            acodec: None,
            bitrate_kbps: None,
            filesize,
            ext: ext.to_string(),
            kind: VodStreamKind::Progressive {
                url: media_url.to_string(),
                backup_urls: Vec::new(),
            },
            headers,
            requires_login: false,
            audio_only,
        }],
    }
}

fn extract_from_html(
    html: &str,
    final_url: &str,
    original_url: &str,
    raw_cookie: Option<&str>,
) -> VodResult<VodInfo> {
    validate_vod_url(final_url)?;
    let base = url::Url::parse(final_url).ok();
    let mut og_title: Option<String> = None;
    let mut og_image: Option<String> = None;
    let mut og_video_secure: Vec<String> = Vec::new();
    let mut og_video: Vec<String> = Vec::new();
    let mut video_tag_urls: Vec<String> = Vec::new();
    let mut source_tag_urls: Vec<String> = Vec::new();

    for (tag_name, attrs) in iter_html_tags(html) {
        match tag_name.as_str() {
            "meta" => {
                let key = attrs
                    .get("property")
                    .or_else(|| attrs.get("name"))
                    .map(|s| s.to_ascii_lowercase());
                let Some(content) = attrs
                    .get("content")
                    .map(|s| unescape_html(s).trim().to_string())
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                match key.as_deref() {
                    Some("og:title") if og_title.is_none() => og_title = Some(content),
                    Some("og:image") if og_image.is_none() => {
                        og_image = resolve_candidate_url(base.as_ref(), &content);
                    }
                    Some("og:video:secure_url") => {
                        if let Some(u) = resolve_candidate_url(base.as_ref(), &content) {
                            og_video_secure.push(u);
                        }
                    }
                    Some("og:video" | "og:video:url") => {
                        if let Some(u) = resolve_candidate_url(base.as_ref(), &content) {
                            og_video.push(u);
                        }
                    }
                    _ => {}
                }
            }
            "video" => {
                if let Some(src) = attrs.get("src").map(|s| unescape_html(s))
                    && let Some(u) = resolve_candidate_url(base.as_ref(), &src)
                {
                    video_tag_urls.push(u);
                }
            }
            "source" => {
                let mime = attrs
                    .get("type")
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                if mime.starts_with("image/") || mime.starts_with("text/") {
                    continue;
                }
                if let Some(src) = attrs.get("src").map(|s| unescape_html(s))
                    && let Some(u) = resolve_candidate_url(base.as_ref(), &src)
                {
                    source_tag_urls.push(u);
                }
            }
            _ => {}
        }
    }

    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for url in og_video_secure
        .into_iter()
        .chain(og_video)
        .chain(video_tag_urls)
        .chain(source_tag_urls)
    {
        if seen.insert(url.clone()) {
            candidates.push(url);
        }
    }

    if candidates.is_empty() {
        return Err(VodError::UnsupportedUrl(original_url.to_string()));
    }

    let page_title = extract_html_title(html);
    let title = og_title
        .or(page_title)
        .unwrap_or_else(|| filename_title_from_url(final_url));

    let mut formats = Vec::new();
    for (idx, media_url) in candidates.into_iter().enumerate() {
        let ext = ext_from_url(&media_url).unwrap_or_else(|| "mp4".to_string());
        let is_hls = ext == "m3u8";
        let audio_only = !is_hls && is_audio_ext(&ext);
        let label = if is_hls {
            format!("网页媒体 {} · HLS", idx + 1)
        } else if audio_only {
            format!("仅音频 · {}", ext.to_ascii_uppercase())
        } else {
            format!("网页媒体 {} · {}", idx + 1, ext.to_ascii_uppercase())
        };
        let fmt_headers = headers_for_target(original_url, &media_url, raw_cookie);
        let kind = if is_hls {
            VodStreamKind::Hls {
                manifest_url: media_url,
                audio_manifest_url: None,
            }
        } else {
            VodStreamKind::Progressive {
                url: media_url,
                backup_urls: Vec::new(),
            }
        };
        let rank = if audio_only {
            10u32
        } else {
            100u32.saturating_sub(idx as u32)
        };
        formats.push(VodFormat {
            format_id: format!("html-{}", idx + 1),
            label,
            quality_rank: rank,
            width: None,
            height: None,
            fps: None,
            vcodec: None,
            acodec: None,
            bitrate_kbps: None,
            filesize: None,
            ext: if is_hls { "mp4".to_string() } else { ext },
            kind,
            headers: fmt_headers,
            requires_login: false,
            audio_only,
        });
    }

    sort_formats(&mut formats);

    Ok(VodInfo {
        platform: "direct".to_string(),
        id: short_id_from_url(final_url),
        title,
        uploader: host_from_url(final_url),
        duration_secs: None,
        cover_url: og_image,
        webpage_url: final_url.to_string(),
        description: None,
        current_page: None,
        pages: Vec::new(),
        formats,
    })
}

fn resolve_candidate_url(base: Option<&url::Url>, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("javascript:")
        || trimmed.starts_with("data:")
        || trimmed.starts_with("blob:")
    {
        return None;
    }
    let resolved = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        base?.join(trimmed).ok()?.to_string()
    };
    validate_vod_url(&resolved).ok()?;
    Some(resolved)
}

fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let after_open = start + html[start..].find('>')? + 1;
    let end = lower[after_open..].find("</title>")?;
    let raw = html[after_open..after_open + end].trim();
    let decoded = unescape_html(raw).trim().to_string();
    (!decoded.is_empty()).then_some(decoded)
}

/// Lightweight streaming HTML start-tag scanner returning `(lowercase_tag, attrs)`.
fn iter_html_tags(html: &str) -> Vec<(String, HashMap<String, String>)> {
    let mut tags = Vec::new();
    let bytes = html.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let Some(rel_lt) = html[i..].find('<') else {
            break;
        };
        let lt = i + rel_lt;
        if html[lt..].starts_with("<!--") {
            if let Some(end) = html[lt + 4..].find("-->") {
                i = lt + 4 + end + 3;
                continue;
            }
            break;
        }
        let Some(mut cur) = lt.checked_add(1) else {
            break;
        };
        if cur >= bytes.len() || bytes[cur] == b'/' || bytes[cur] == b'!' || bytes[cur] == b'?' {
            i = cur;
            continue;
        }
        let name_start = cur;
        while cur < bytes.len() && (bytes[cur].is_ascii_alphanumeric() || bytes[cur] == b'-') {
            cur += 1;
        }
        let tag_name = html[name_start..cur].to_ascii_lowercase();
        let interested = matches!(tag_name.as_str(), "meta" | "video" | "source");

        let mut attrs = HashMap::new();
        while cur < bytes.len() {
            while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
                cur += 1;
            }
            if cur >= bytes.len() {
                break;
            }
            if bytes[cur] == b'>' {
                cur += 1;
                break;
            }
            if bytes[cur] == b'/' {
                cur += 1;
                continue;
            }
            let key_start = cur;
            while cur < bytes.len()
                && !bytes[cur].is_ascii_whitespace()
                && bytes[cur] != b'='
                && bytes[cur] != b'>'
                && bytes[cur] != b'/'
            {
                cur += 1;
            }
            let key = html[key_start..cur].to_ascii_lowercase();
            while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
                cur += 1;
            }
            let val = if cur < bytes.len() && bytes[cur] == b'=' {
                cur += 1;
                while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
                    cur += 1;
                }
                if cur < bytes.len() && (bytes[cur] == b'"' || bytes[cur] == b'\'') {
                    let quote = bytes[cur];
                    cur += 1;
                    let val_start = cur;
                    while cur < bytes.len() && bytes[cur] != quote {
                        cur += 1;
                    }
                    let s = html[val_start..cur].to_string();
                    if cur < bytes.len() {
                        cur += 1;
                    }
                    s
                } else {
                    let val_start = cur;
                    while cur < bytes.len()
                        && !bytes[cur].is_ascii_whitespace()
                        && bytes[cur] != b'>'
                    {
                        cur += 1;
                    }
                    html[val_start..cur].to_string()
                }
            } else {
                String::new()
            };
            if interested && !key.is_empty() {
                attrs.insert(key, val);
            }
        }

        if interested {
            tags.push((tag_name, attrs));
        }
        i = cur;
    }

    tags
}

fn unescape_html(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let max_end = (i + 14).min(bytes.len());
            if let Some(rel_semi) = raw[i + 1..max_end].find(';') {
                let entity = &raw[i + 1..i + 1 + rel_semi];
                let decoded = if let Some(hex) =
                    entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                } else if let Some(dec) = entity.strip_prefix('#') {
                    dec.parse::<u32>().ok().and_then(char::from_u32)
                } else {
                    match entity.to_ascii_lowercase().as_str() {
                        "amp" => Some('&'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        _ => None,
                    }
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += 1 + rel_semi + 1;
                    continue;
                }
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn ext_from_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    let seg = parsed.path_segments()?.next_back()?;
    let (_, ext) = seg.rsplit_once('.')?;
    let clean = ext.trim().to_ascii_lowercase();
    if clean == "m3u8" || MEDIA_EXTENSIONS.contains(&clean.as_str()) {
        Some(clean)
    } else {
        None
    }
}

fn ext_from_content_type(ct: &str) -> Option<&'static str> {
    match ct {
        "video/mp4" => Some("mp4"),
        "video/x-m4v" => Some("m4v"),
        "video/webm" => Some("webm"),
        "video/x-matroska" => Some("mkv"),
        "video/quicktime" => Some("mov"),
        "video/x-flv" => Some("flv"),
        "video/mp2t" => Some("ts"),
        "audio/mp4" | "audio/x-m4a" => Some("m4a"),
        "audio/mpeg" => Some("mp3"),
        "audio/aac" => Some("aac"),
        "audio/webm" => Some("webm"),
        _ => None,
    }
}

fn is_audio_ext(ext: &str) -> bool {
    matches!(ext, "m4a" | "mp3" | "aac")
}

fn filename_title_from_url(raw: &str) -> String {
    if let Ok(parsed) = url::Url::parse(raw)
        && let Some(seg) = parsed.path_segments().and_then(|mut s| s.next_back())
        && !seg.is_empty()
    {
        let decoded = urlencoding::decode(seg)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| seg.to_string());
        if let Some((stem, _)) = decoded.rsplit_once('.')
            && !stem.is_empty()
        {
            return stem.to_string();
        }
        return decoded;
    }
    host_from_url(raw).unwrap_or_else(|| "video".to_string())
}

fn host_from_url(raw: &str) -> Option<String> {
    url::Url::parse(raw).ok()?.host_str().map(str::to_string)
}

fn short_id_from_url(raw: &str) -> String {
    filename_title_from_url(raw)
        .chars()
        .take(48)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_server(
        handler: impl Fn(String) -> (String, String, String, Vec<(&'static str, String)>)
            + Send
            + Sync
            + 'static,
    ) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = match sock.read(&mut buf).await {
                    Ok(n) if n > 0 => n,
                    _ => continue,
                };
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let (status, ct, body, extra_headers) = handler(req);
                let has_content_length = extra_headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("Content-Length"));
                let mut resp = format!("HTTP/1.1 {status}\r\nContent-Type: {ct}\r\n");
                if !has_content_length {
                    resp.push_str(&format!("Content-Length: {}\r\n", body.len()));
                }
                resp.push_str("Connection: close\r\n");
                for (k, v) in extra_headers {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str("\r\n");
                resp.push_str(&body);
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        addr
    }

    #[test]
    fn matches_any_valid_http_url() {
        let plugin = DirectVod::new();
        assert!(plugin.matches("https://example.com/video.mp4"));
        assert!(plugin.matches("http://127.0.0.1:8080/live.m3u8"));
        assert!(!plugin.matches("ftp://example.com/video.mp4"));
        assert!(!plugin.matches("javascript:alert(1)"));
    }

    #[tokio::test]
    async fn extracts_direct_mp4_with_head_content_length() {
        let addr = spawn_server(|req| {
            if req.starts_with("HEAD ") {
                (
                    "200 OK".into(),
                    "video/mp4".into(),
                    String::new(),
                    vec![("Content-Length", "12345678".into())],
                )
            } else {
                ("405 Method Not Allowed".into(), "text/plain".into(), String::new(), vec![])
            }
        })
        .await;

        let url = format!("http://{addr}/media/my%20clip.mp4");
        let info = DirectVod::new()
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url,
                page: None,
                credentials: VodCredentials::default(),
            })
            .await
            .expect("direct mp4 extraction should succeed");

        assert_eq!(info.platform, "direct");
        assert_eq!(info.title, "my clip");
        assert_eq!(info.formats.len(), 1);
        assert_eq!(info.formats[0].ext, "mp4");
        assert_eq!(info.formats[0].filesize, Some(12_345_678));
        assert!(matches!(info.formats[0].kind, VodStreamKind::Progressive { .. }));
    }

    #[tokio::test]
    async fn extracts_master_m3u8_with_multiple_qualities() {
        let addr = spawn_server(|_| {
            let m3u8 = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"
360p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=4500000,RESOLUTION=1920x1080,FRAME-RATE=60,CODECS=\"avc1.64002a,mp4a.40.2\"
1080p60/index.m3u8
";
            (
                "200 OK".into(),
                "application/vnd.apple.mpegurl".into(),
                m3u8.into(),
                vec![],
            )
        })
        .await;

        let url = format!("http://{addr}/stream/master.m3u8");
        let info = DirectVod::new()
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url,
                page: None,
                credentials: VodCredentials::default(),
            })
            .await
            .expect("master m3u8 extraction should succeed");

        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.formats[0].height, Some(1080));
        assert_eq!(info.formats[1].height, Some(360));
        if let VodStreamKind::Hls { manifest_url, .. } = &info.formats[0].kind {
            assert!(manifest_url.ends_with("/stream/1080p60/index.m3u8"));
        } else {
            panic!("expected HLS format");
        }
    }

    #[tokio::test]
    async fn extracts_html_og_video_and_resolves_relative_urls() {
        let addr = spawn_server(|_| {
            let html = r#"<!DOCTYPE html><html><head>
              <title>Fallback Page Title</title>
              <meta content="OG Video Title" property="og:title">
              <meta property="og:image" content="/images/poster.jpg">
              <meta property="og:video" content="/videos/main.mp4?token=a&amp;b=2">
            </head><body>
              <video src="/videos/alt.webm"></video>
            </body></html>"#;
            ("200 OK".into(), "text/html; charset=utf-8".into(), html.into(), vec![])
        })
        .await;

        let url = format!("http://{addr}/watch/123");
        let info = DirectVod::new()
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url,
                page: None,
                credentials: VodCredentials::default(),
            })
            .await
            .expect("html og:video extraction should succeed");

        assert_eq!(info.title, "OG Video Title");
        assert_eq!(
            info.cover_url.as_deref(),
            Some(format!("http://{addr}/images/poster.jpg").as_str())
        );
        assert_eq!(info.formats.len(), 2);
        if let VodStreamKind::Progressive { url: video_url, .. } = &info.formats[0].kind {
            assert_eq!(
                video_url,
                &format!("http://{addr}/videos/main.mp4?token=a&b=2")
            );
        } else {
            panic!("expected Progressive format");
        }
        assert_eq!(info.formats[1].ext, "webm");
    }

    #[tokio::test]
    async fn rejects_html_page_without_media() {
        let addr = spawn_server(|_| {
            let html = "<!DOCTYPE html><html><head><title>Plain Article</title></head><body><p>No video here</p></body></html>";
            ("200 OK".into(), "text/html".into(), html.into(), vec![])
        })
        .await;

        let url = format!("http://{addr}/article");
        let err = DirectVod::new()
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url,
                page: None,
                credentials: VodCredentials::default(),
            })
            .await
            .expect_err("non-media HTML must be rejected");

        assert!(matches!(err, VodError::UnsupportedUrl(_)));
    }

    #[tokio::test]
    async fn scopes_raw_cookie_to_same_origin_and_handles_mp4_html_trap_and_numeric_entities() {
        assert_eq!(
            unescape_html("https://a.example/v.mp4?x&#x3d;1&#38;y=2&AMP;z=&#x26;"),
            "https://a.example/v.mp4?x=1&y=2&z=&"
        );

        let addr = spawn_server(|_| {
            let html = r#"<!DOCTYPE html><html><head>
              <meta property="og:title" content="Landing Page &#38; Video">
              <meta property="og:video" content="/local/clip.mp4?tok&#x3d;1&AMP;b&#38;2">
              <video src="https://cdn.other-origin.example/remote.mp4"></video>
            </head></html>"#;
            (
                "200 OK".into(),
                "text/html; charset=utf-8".into(),
                html.into(),
                vec![],
            )
        })
        .await;

        // URL ends in `.mp4`, but server returns `text/html` on HEAD -> must fall through to HTML scraping!
        let url = format!("http://{addr}/viewer/landing.mp4");
        let info = DirectVod::new()
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url,
                page: None,
                credentials: VodCredentials {
                    raw_cookie: Some("site_session=secret123".into()),
                    ..Default::default()
                },
            })
            .await
            .expect("should fall through from text/html HEAD to HTML scraping");

        assert_eq!(info.title, "Landing Page & Video");
        assert_eq!(info.formats.len(), 2);
        // Same-origin format keeps Cookie and decoded numeric entities
        assert_eq!(
            info.formats[0].headers.get("Cookie").map(String::as_str),
            Some("site_session=secret123")
        );
        if let VodStreamKind::Progressive { url: local_url, .. } = &info.formats[0].kind {
            assert_eq!(
                local_url,
                &format!("http://{addr}/local/clip.mp4?tok=1&b&2")
            );
        } else {
            panic!("expected progressive local format");
        }

        // Cross-origin format MUST NOT receive raw_cookie!
        assert!(
            !info.formats[1].headers.contains_key("Cookie"),
            "Cross-origin media must NEVER receive raw_cookie"
        );
    }
}
