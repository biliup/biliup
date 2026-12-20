use super::types::*;
use async_trait::async_trait;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, COOKIE, LOCATION, REFERER, USER_AGENT};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use url::Url;

const KUAISHOU_DESKTOP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
const KUAISHOU_REFERER: &str = "https://www.kuaishou.com/";

pub struct KuaishouVod;
impl Default for KuaishouVod {
    fn default() -> Self {
        Self::new()
    }
}
impl KuaishouVod {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl VodPlugin for KuaishouVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "kuaishou",
            name: "Kuaishou",
            display_name: "快手",
            example_urls: &[
                "https://www.kuaishou.com/short-video/3xabcdef",
                "https://v.kuaishou.com/abcDEF",
            ],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }

    fn matches(&self, url: &str) -> bool {
        if validate_vod_url(url).is_err() {
            return false;
        }
        let Ok(parsed) = Url::parse(url) else {
            return false;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return false;
        }
        let Some(host) = parsed
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        else {
            return false;
        };
        if is_live_kuaishou_host(&host) {
            return false;
        }
        if host == "v.kuaishou.com" {
            return parsed
                .path()
                .trim_matches('/')
                .split('/')
                .any(|s| !s.is_empty());
        }
        is_allowed_kuaishou_vod_url(&parsed)
    }

    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        validate_vod_url(&request.url)?;
        let parsed = Url::parse(&request.url)?;
        if let Some(host) = parsed
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
            && is_live_kuaishou_host(&host)
        {
            return Err(VodError::UnsupportedUrl(request.url));
        }

        let cookie = request.credentials.cookie_for("kuaishou");
        let (target_url, pre_fetched_html) = if parsed
            .host_str()
            .is_some_and(|h| h.trim_end_matches('.').eq_ignore_ascii_case("v.kuaishou.com"))
        {
            resolve_short_url(&request.client, &request.url, cookie).await?
        } else {
            if !is_allowed_kuaishou_vod_url(&parsed) {
                return Err(VodError::UnsupportedUrl(request.url));
            }
            (request.url.clone(), None)
        };

        let photo_id = extract_photo_id(&target_url).unwrap_or_default();
        if cookie.is_none()
            && let Some(body) = pre_fetched_html
            && (body.contains("__APOLLO_STATE__") || body.contains("INIT_STATE"))
            && let Ok(info) = parse_kuaishou_html(&body, &photo_id, &target_url)
        {
            return Ok(info);
        }

        let html = fetch_kuaishou_page(&request.client, &target_url, cookie).await?;
        parse_kuaishou_html(&html, &photo_id, &target_url)
    }
}

fn is_live_kuaishou_host(host: &str) -> bool {
    host == "live.kuaishou.com" || host.ends_with(".live.kuaishou.com")
}

fn is_allowed_kuaishou_vod_url(parsed: &Url) -> bool {
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
    else {
        return false;
    };
    if is_live_kuaishou_host(&host) {
        return false;
    }
    let path = parsed.path();
    if matches!(
        host.as_str(),
        "kuaishou.com" | "www.kuaishou.com" | "m.kuaishou.com"
    ) {
        return extract_segment_after(path, "/short-video/").is_some()
            || extract_segment_after(path, "/fw/photo/").is_some();
    }
    if host == "chenzhongtech.com" || host.ends_with(".chenzhongtech.com") {
        return extract_segment_after(path, "/fw/photo/").is_some();
    }
    false
}

fn can_send_kuaishou_cookie(parsed: &Url) -> bool {
    if is_allowed_kuaishou_vod_url(parsed) {
        return true;
    }
    #[cfg(test)]
    {
        parsed.host_str() == Some("127.0.0.1")
    }
    #[cfg(not(test))]
    {
        false
    }
}

fn extract_segment_after<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(prefix)?;
    let seg = rest.split('/').next()?.trim();
    if seg.is_empty() {
        None
    } else {
        Some(seg)
    }
}

fn extract_photo_id(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    let path = parsed.path();
    if let Some(id) = extract_segment_after(path, "/short-video/")
        .or_else(|| extract_segment_after(path, "/fw/photo/"))
    {
        return Some(id.to_string());
    }
    parsed
        .query_pairs()
        .find(|(k, v)| (k == "photoId" || k == "photo_id") && !v.trim().is_empty())
        .map(|(_, v)| v.trim().to_string())
}

async fn resolve_short_url(
    client: &reqwest::Client,
    start_url: &str,
    cookie: Option<&str>,
) -> VodResult<(String, Option<String>)> {
    resolve_short_link(
        client,
        start_url,
        KUAISHOU_DESKTOP_UA,
        Some("zh-CN,zh;q=0.9"),
        |u| {
            u.host_str()
                .is_some_and(|h| h.trim_end_matches('.').eq_ignore_ascii_case("v.kuaishou.com"))
        },
        is_allowed_kuaishou_vod_url,
        cookie.is_none(),
    )
    .await
}

async fn fetch_kuaishou_page(
    client: &reqwest::Client,
    url: &str,
    cookie: Option<&str>,
) -> VodResult<String> {
    validate_vod_url(url)?;
    let mut current = url.to_string();
    for _ in 0..MAX_SHORT_LINK_HOPS {
        let parsed = Url::parse(&current)?;
        if !can_send_kuaishou_cookie(&parsed) {
            return Err(VodError::UnsupportedUrl(current));
        }
        let initial_host = parsed
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase());
        let mut req = client
            .get(&current)
            .header(USER_AGENT, KUAISHOU_DESKTOP_UA)
            .header(REFERER, KUAISHOU_REFERER)
            .header(
                ACCEPT,
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header(ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9");
        if let Some(c) = cookie {
            req = req.header(COOKIE, c);
        }
        let resp = req.send().await?;
        if resp.status().is_redirection()
            && let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
        {
            let loc = loc.trim();
            if loc.is_empty() || loc.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(VodError::UnsupportedUrl(loc.to_string()));
            }
            let next = parsed.join(loc)?;
            let next_str = next.to_string();
            validate_vod_url(&next_str)?;
            if !can_send_kuaishou_cookie(&next) {
                return Err(VodError::UnsupportedUrl(next_str));
            }
            current = next_str;
            continue;
        }
        let final_parsed = resp.url().clone();
        let final_url = final_parsed.to_string();
        validate_vod_url(&final_url)?;
        if !can_send_kuaishou_cookie(&final_parsed) {
            return Err(VodError::UnsupportedUrl(final_url));
        }
        let final_host = final_parsed
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase());
        // If auto-redirect crossed domains (e.g. m.chenzhongtech.com -> www.kuaishou.com),
        // reqwest stripped COOKIE; re-fetch once directly against the verified target host.
        if cookie.is_some() && initial_host != final_host && current != final_url {
            current = final_url;
            continue;
        }
        if !resp.status().is_success() {
            return Err(VodError::custom(format!(
                "获取快手页面失败: HTTP {}",
                resp.status()
            )));
        }
        return read_text_bounded(resp, MAX_VOD_RESPONSE_BYTES).await;
    }
    Err(VodError::custom("快手页面重定向次数过多"))
}

fn default_kuaishou_headers() -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("Referer".to_string(), KUAISHOU_REFERER.to_string());
    headers.insert("User-Agent".to_string(), KUAISHOU_DESKTOP_UA.to_string());
    headers
}

fn parse_kuaishou_html(html: &str, fallback_id: &str, webpage_url: &str) -> VodResult<VodInfo> {
    validate_vod_url(webpage_url)?;
    if let Some(raw) = extract_js_assigned_json(html, "window.__APOLLO_STATE__")
        .or_else(|| extract_js_assigned_json(html, "__APOLLO_STATE__"))
    {
        let sanitized = sanitize_js_undefined(raw);
        if let Ok(state) = serde_json::from_str::<Value>(&sanitized)
            && let Some(info) = parse_apollo_state(&state, fallback_id, webpage_url)
        {
            return Ok(info);
        }
    }

    if let Some(raw) = extract_js_assigned_json(html, "window.INIT_STATE")
        .or_else(|| extract_js_assigned_json(html, "INIT_STATE"))
    {
        let sanitized = sanitize_js_undefined(raw);
        if let Ok(state) = serde_json::from_str::<Value>(&sanitized)
            && let Some(info) = parse_init_state(&state, fallback_id, webpage_url)
        {
            return Ok(info);
        }
    }

    Err(VodError::custom(
        "未能从快手页面中解析出视频信息，可能需要更新 Cookie 或该视频不可用",
    ))
}

fn parse_apollo_state(state: &Value, fallback_id: &str, webpage_url: &str) -> Option<VodInfo> {
    let client = state.get("defaultClient")?.as_object()?;
    let target_key = if !fallback_id.is_empty() {
        Some(format!("VisionVideoDetailPhoto:{fallback_id}"))
    } else {
        None
    };

    let photo = target_key
        .as_deref()
        .and_then(|k| client.get(k))
        .or_else(|| {
            client
                .iter()
                .find(|(k, v)| {
                    k.starts_with("VisionVideoDetailPhoto:")
                        && (v.get("videoResource").is_some()
                            || v.get("manifest").is_some()
                            || v.get("photoUrl").is_some())
                })
                .map(|(_, v)| v)
        })?;

    let id = photo
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (!fallback_id.is_empty()).then_some(fallback_id))
        .unwrap_or("unknown")
        .to_string();

    let title = photo
        .get("caption")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("kuaishou_{id}"));

    let uploader = photo
        .get("author")
        .and_then(|a| resolve_apollo_ref(client, a))
        .and_then(|a| a.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let duration_secs = photo
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|&d| d > 0.0)
        .map(|d| d / 1000.0);

    let cover_url = photo
        .get("coverUrl")
        .and_then(Value::as_str)
        .map(normalize_url)
        .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok());

    let mut formats = Vec::new();
    let headers = default_kuaishou_headers();

    if let Some(vr) = photo
        .get("videoResource")
        .and_then(|v| resolve_apollo_ref(client, v))
    {
        extract_video_resource(vr, &headers, &mut formats);
    }

    if let Some(manifest) = photo
        .get("manifest")
        .and_then(|v| resolve_apollo_ref(client, v))
    {
        extract_manifest(manifest, "AVC", &headers, &mut formats);
    }

    if formats.is_empty() {
        extract_fallback_urls(photo, &headers, &mut formats);
    }

    if formats.is_empty() {
        return None;
    }

    dedup_and_sort_formats(&mut formats);

    Some(VodInfo {
        platform: "kuaishou".to_string(),
        id,
        title: title.clone(),
        uploader,
        duration_secs,
        cover_url,
        webpage_url: webpage_url.to_string(),
        description: Some(title),
        current_page: None,
        pages: Vec::new(),
        formats,
    })
}

fn resolve_apollo_ref<'a>(
    client: &'a serde_json::Map<String, Value>,
    value: &'a Value,
) -> Option<&'a Value> {
    if let Some(ref_key) = value
        .get("__ref")
        .or_else(|| value.get("id"))
        .and_then(Value::as_str)
        && value.as_object().is_some_and(|m| m.contains_key("__ref"))
    {
        return client.get(ref_key);
    }
    Some(value)
}

fn parse_init_state(state: &Value, fallback_id: &str, webpage_url: &str) -> Option<VodInfo> {
    let photo = find_photo_object(state)?;
    let id = photo
        .get("photoId")
        .or_else(|| photo.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (!fallback_id.is_empty()).then_some(fallback_id))
        .unwrap_or("unknown")
        .to_string();

    let title = photo
        .get("caption")
        .or_else(|| photo.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("kuaishou_{id}"));

    let uploader = photo
        .get("userName")
        .or_else(|| photo.pointer("/author/name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let duration_secs = photo
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|&d| d > 0.0)
        .map(|d| d / 1000.0);

    let cover_url = photo
        .get("coverUrl")
        .and_then(Value::as_str)
        .or_else(|| {
            photo
                .get("coverUrls")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|v| v.get("url").and_then(Value::as_str).or_else(|| v.as_str()))
        })
        .map(normalize_url)
        .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok());

    let mut formats = Vec::new();
    let headers = default_kuaishou_headers();

    if let Some(vr) = photo.get("videoResource") {
        extract_video_resource(vr, &headers, &mut formats);
    }
    if let Some(manifest) = photo.get("manifest") {
        extract_manifest(manifest, "AVC", &headers, &mut formats);
    }
    if formats.is_empty() {
        extract_fallback_urls(photo, &headers, &mut formats);
    }
    if formats.is_empty() {
        return None;
    }

    dedup_and_sort_formats(&mut formats);

    Some(VodInfo {
        platform: "kuaishou".to_string(),
        id,
        title: title.clone(),
        uploader,
        duration_secs,
        cover_url,
        webpage_url: webpage_url.to_string(),
        description: Some(title),
        current_page: None,
        pages: Vec::new(),
        formats,
    })
}

fn find_photo_object(val: &Value) -> Option<&Value> {
    match val {
        Value::Object(map) => {
            if let Some(photo) = map.get("photo")
                && photo.is_object()
                && (photo.get("manifest").is_some()
                    || photo.get("mainMvUrls").is_some()
                    || photo.get("videoResource").is_some()
                    || photo.get("photoUrl").is_some())
            {
                return Some(photo);
            }
            for child in map.values() {
                if let Some(found) = find_photo_object(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for child in arr {
                if let Some(found) = find_photo_object(child) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_video_resource(
    vr: &Value,
    headers: &HashMap<String, String>,
    formats: &mut Vec<VodFormat>,
) {
    for (codec_key, default_codec) in [("h264", "AVC"), ("hevc", "HEVC"), ("av1", "AV1")] {
        if let Some(section) = vr.get(codec_key) {
            extract_manifest(section, default_codec, headers, formats);
        }
    }
}

fn extract_manifest(
    container: &Value,
    default_codec: &str,
    headers: &HashMap<String, String>,
    formats: &mut Vec<VodFormat>,
) {
    let Some(sets) = container.get("adaptationSet").and_then(Value::as_array) else {
        return;
    };
    for set in sets {
        let Some(reps) = set.get("representation").and_then(Value::as_array) else {
            continue;
        };
        for (idx, rep) in reps.iter().enumerate() {
            let Some(raw_url) = rep
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let url = normalize_url(raw_url);
            if validate_vod_url(&url).is_err() {
                continue;
            }
            let mut backup_urls = Vec::new();
            let mut seen = HashSet::new();
            seen.insert(url.clone());
            if let Some(backups) = rep.get("backupUrl").and_then(Value::as_array) {
                for b in backups {
                    if let Some(s) = b.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        let norm = normalize_url(s);
                        if validate_vod_url(&norm).is_ok() && seen.insert(norm.clone()) {
                            backup_urls.push(norm);
                        }
                    }
                }
            }

            let width = rep
                .get("width")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0);
            let height = rep
                .get("height")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0);
            let eff_h = effective_height(width, height);
            let fps = sanitize_fps(
                rep.get("frameRate")
                    .or_else(|| rep.get("fps"))
                    .and_then(Value::as_f64)
                    .map(|v| v as f32),
            );
            let bitrate_kbps = rep
                .get("avgBitrate")
                .or_else(|| rep.get("maxBitrate"))
                .or_else(|| rep.get("bitrate"))
                .and_then(Value::as_u64)
                .map(|b| {
                    let kb = if b >= 50_000 { b / 1000 } else { b };
                    u32::try_from(kb).unwrap_or(u32::MAX)
                })
                .filter(|&v| v > 0);
            let filesize = rep
                .get("fileSize")
                .or_else(|| rep.get("size"))
                .and_then(Value::as_u64)
                .filter(|&v| v > 0);
            let codec_raw = rep
                .get("codec")
                .or_else(|| rep.get("codecs"))
                .and_then(Value::as_str)
                .unwrap_or(default_codec);
            let vcodec = normalize_codec(codec_raw);

            let format_id = rep
                .get("qualityType")
                .or_else(|| rep.get("id"))
                .and_then(|v| match v {
                    Value::String(s) => Some(s.trim().to_string()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .filter(|s| !s.is_empty())
                .map(|s| format!("{}-{s}", vcodec.to_ascii_lowercase()))
                .unwrap_or_else(|| format!("{}-{idx}", vcodec.to_ascii_lowercase()));

            let label = format_quality_label(eff_h, fps, Some(&vcodec), false, bitrate_kbps);
            let quality_rank = eff_h
                .unwrap_or(0)
                .saturating_mul(1000)
                .saturating_add(fps_rank_u32(fps, 120))
                .saturating_add(bitrate_kbps.unwrap_or(0).min(800))
                .saturating_add(video_codec_rank_bonus(Some(&vcodec)));

            let kind = if is_hls_m3u8_url(&url) {
                VodStreamKind::Hls {
                    manifest_url: url,
                    audio_manifest_url: None,
                }
            } else {
                VodStreamKind::Progressive { url, backup_urls }
            };

            formats.push(VodFormat {
                format_id,
                label,
                quality_rank,
                width,
                height,
                fps,
                vcodec: Some(vcodec),
                acodec: Some("AAC".to_string()),
                bitrate_kbps,
                filesize,
                ext: "mp4".to_string(),
                kind,
                headers: headers.clone(),
                requires_login: false,
                audio_only: false,
            });
        }
    }
}

fn extract_fallback_urls(
    photo: &Value,
    headers: &HashMap<String, String>,
    formats: &mut Vec<VodFormat>,
) {
    let mut urls = Vec::new();
    let mut seen = HashSet::new();

    if let Some(arr) = photo.get("mainMvUrls").and_then(Value::as_array) {
        for item in arr {
            let candidate = item
                .get("url")
                .and_then(Value::as_str)
                .or_else(|| item.as_str());
            if let Some(raw) = candidate.map(str::trim).filter(|s| !s.is_empty()) {
                let norm = normalize_url(raw);
                if validate_vod_url(&norm).is_ok() && seen.insert(norm.clone()) {
                    urls.push(norm);
                }
            }
        }
    }

    if let Some(raw) = photo
        .get("photoUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let norm = normalize_url(raw);
        if validate_vod_url(&norm).is_ok() && seen.insert(norm.clone()) {
            urls.push(norm);
        }
    }

    if urls.is_empty() {
        return;
    }

    let primary = urls.remove(0);
    let width = photo
        .get("width")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0);
    let height = photo
        .get("height")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0);
    let eff_h = effective_height(width, height);
    let kind = if is_hls_m3u8_url(&primary) {
        VodStreamKind::Hls {
            manifest_url: primary,
            audio_manifest_url: None,
        }
    } else {
        VodStreamKind::Progressive {
            url: primary,
            backup_urls: urls,
        }
    };

    formats.push(VodFormat {
        format_id: "default".to_string(),
        label: format_quality_label(eff_h, None, Some("AVC"), false, None),
        quality_rank: eff_h.unwrap_or(0).saturating_mul(1000),
        width,
        height,
        fps: None,
        vcodec: Some("AVC".to_string()),
        acodec: Some("AAC".to_string()),
        bitrate_kbps: None,
        filesize: None,
        ext: "mp4".to_string(),
        kind,
        headers: headers.clone(),
        requires_login: false,
        audio_only: false,
    });
}

fn dedup_and_sort_formats(formats: &mut Vec<VodFormat>) {
    sort_formats(formats);
    let mut seen_urls = HashSet::new();
    let mut seen_ids = HashSet::new();
    formats.retain(|f| match &f.kind {
        VodStreamKind::Progressive { url, .. } => seen_urls.insert(url.clone()),
        VodStreamKind::Hls { manifest_url, .. } => seen_urls.insert(manifest_url.clone()),
        _ => true,
    });
    for (idx, f) in formats.iter_mut().enumerate() {
        if !seen_ids.insert(f.format_id.clone()) {
            f.format_id = format!("{}-{idx}", f.format_id);
            seen_ids.insert(f.format_id.clone());
        }
    }
}

fn normalize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_string()
    }
}

fn extract_js_assigned_json<'a>(html: &'a str, var_name: &str) -> Option<&'a str> {
    let mut from = 0usize;
    while let Some(rel) = html[from..].find(var_name) {
        let after_var = from + rel + var_name.len();
        let rest = html[after_var..].trim_start();
        if let Some(after_eq) = rest.strip_prefix('=') {
            let trimmed = after_eq.trim_start();
            if trimmed.starts_with('{') {
                return extract_balanced_json(trimmed, '{', '}');
            }
        }
        from = after_var;
    }
    None
}

fn extract_balanced_json(input: &str, open: char, close: char) -> Option<&str> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut started = false;

    for (idx, ch) in input.char_indices() {
        if !started {
            if ch == open {
                started = true;
                depth = 1;
            } else {
                return None;
            }
            continue;
        }
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
        } else if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                return Some(&input[..idx + ch.len_utf8()]);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::response::Redirect;
    use axum::routing::get;

    #[test]
    fn matches_supported_and_rejects_live_urls() {
        let plugin = KuaishouVod::new();
        assert!(plugin.matches("https://www.kuaishou.com/short-video/3xabcdef123456"));
        assert!(plugin.matches("https://www.kuaishou.com/fw/photo/3xabcdef123456"));
        assert!(plugin.matches("https://v.kuaishou.com/abc123"));
        assert!(plugin.matches("https://m.chenzhongtech.com/fw/photo/3xabcdef123456"));

        assert!(!plugin.matches("https://live.kuaishou.com/u/someone"));
        assert!(!plugin.matches("https://www.kuaishou.com/"));
        assert!(!plugin.matches("https://example.com/short-video/123"));
    }

    #[test]
    fn extracts_multi_quality_from_apollo_state() {
        let html = r#"
        <script>
        window.__APOLLO_STATE__ = {
            "defaultClient": {
                "VisionVideoDetailAuthor:u1": { "name": "快手创作者" },
                "VisionVideoDetailPhoto:3xabc": {
                    "id": "3xabc",
                    "caption": "快手测试视频",
                    "duration": 22500,
                    "coverUrl": "//p1.a.yximgs.com/cover.jpg",
                    "author": { "__ref": "VisionVideoDetailAuthor:u1" },
                    "videoResource": {
                        "h264": {
                            "adaptationSet": [{
                                "representation": [
                                    {
                                        "id": "1",
                                        "qualityType": "hd",
                                        "url": "https://cdn.kuaishou.com/720p.mp4",
                                        "backupUrl": ["https://cdn2.kuaishou.com/720p.mp4"],
                                        "width": 720,
                                        "height": 1280,
                                        "frameRate": 30,
                                        "avgBitrate": 1800,
                                        "fileSize": 4000000
                                    }
                                ]
                            }]
                        },
                        "hevc": {
                            "adaptationSet": [{
                                "representation": [
                                    {
                                        "id": "2",
                                        "qualityType": "fhd",
                                        "url": "https://cdn.kuaishou.com/1080p.mp4",
                                        "backupUrl": ["https://cdn2.kuaishou.com/1080p.mp4"],
                                        "width": 1080,
                                        "height": 1920,
                                        "frameRate": 60,
                                        "avgBitrate": 4200,
                                        "fileSize": 8500000
                                    }
                                ]
                            }]
                        }
                    }
                }
            }
        };
        </script>
        "#;

        let info = parse_kuaishou_html(
            html,
            "3xabc",
            "https://www.kuaishou.com/short-video/3xabc",
        )
        .unwrap();

        assert_eq!(info.platform, "kuaishou");
        assert_eq!(info.id, "3xabc");
        assert_eq!(info.title, "快手测试视频");
        assert_eq!(info.uploader.as_deref(), Some("快手创作者"));
        assert!((info.duration_secs.unwrap() - 22.5).abs() < 0.01);
        assert_eq!(
            info.cover_url.as_deref(),
            Some("https://p1.a.yximgs.com/cover.jpg")
        );
        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.formats[0].height, Some(1920));
        assert_eq!(info.formats[0].fps, Some(60.0));
        assert_eq!(info.formats[0].vcodec.as_deref(), Some("HEVC"));
        assert_eq!(info.formats[0].filesize, Some(8500000));
        assert_eq!(info.formats[1].vcodec.as_deref(), Some("AVC"));
    }

    #[test]
    fn extracts_from_init_state_with_main_mv_urls() {
        let html = r#"
        <script>
        window.INIT_STATE = {
            "tusjoh": {
                "photo": {
                    "photoId": "3xinit",
                    "caption": "INIT_STATE 测试",
                    "userName": "作者B",
                    "duration": 10000,
                    "extra": undefined,
                    "coverUrls": [{"url": "https://cdn.kuaishou.com/c.jpg"}],
                    "mainMvUrls": [
                        {"url": "https://cdn1.kuaishou.com/main.mp4"},
                        {"url": "https://cdn2.kuaishou.com/main.mp4"}
                    ]
                }
            }
        };
        </script>
        "#;

        let info = parse_kuaishou_html(
            html,
            "3xinit",
            "https://m.chenzhongtech.com/fw/photo/3xinit",
        )
        .unwrap();
        assert_eq!(info.title, "INIT_STATE 测试");
        assert_eq!(info.uploader.as_deref(), Some("作者B"));
        assert_eq!(info.formats.len(), 1);
        match &info.formats[0].kind {
            VodStreamKind::Progressive { url, backup_urls } => {
                assert_eq!(url, "https://cdn1.kuaishou.com/main.mp4");
                assert_eq!(backup_urls, &vec!["https://cdn2.kuaishou.com/main.mp4".to_string()]);
            }
            _ => panic!("expected progressive format"),
        }
    }

    #[tokio::test]
    async fn short_link_redirect_rejects_live_and_resolves_photo() {
        let app = Router::new()
            .route(
                "/live",
                get(|| async { Redirect::temporary("https://live.kuaishou.com/u/abc") }),
            )
            .route(
                "/photo",
                get(|| async {
                    Redirect::temporary("https://www.kuaishou.com/short-video/3xresolved")
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        let live_err = resolve_short_url(&client, &format!("http://{addr}/live"), None).await;
        assert!(matches!(live_err, Err(VodError::UnsupportedUrl(_))));

        let (resolved, _) = resolve_short_url(&client, &format!("http://{addr}/photo"), None)
            .await
            .unwrap();
        assert_eq!(extract_photo_id(&resolved).as_deref(), Some("3xresolved"));
    }

    #[tokio::test]
    async fn short_link_never_exfiltrates_cookie_and_hls_m3u8_emits_hls_kind() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let saw_cookie_on_short = Arc::new(AtomicBool::new(false));
        let saw_clone = saw_cookie_on_short.clone();
        let app = Router::new().route(
            "/evil",
            get(move |headers: axum::http::HeaderMap| {
                let saw = saw_clone.clone();
                async move {
                    if headers.contains_key(COOKIE) {
                        saw.store(true, Ordering::SeqCst);
                    }
                    Redirect::temporary("https://evil.example/short-video/3xhijack")
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let err = resolve_short_url(
            &client,
            &format!("http://{addr}/evil"),
            Some("kuaishou.server.web_st=secret"),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, VodError::UnsupportedUrl(_)));
        assert!(!saw_cookie_on_short.load(Ordering::SeqCst));

        // Verify .m3u8 stream is classified as VodStreamKind::Hls and 1080x1920 labels as 1080P
        let html = r#"
        <script>
        window.__APOLLO_STATE__ = {
            "defaultClient": {
                "VisionVideoDetailPhoto:3xhls": {
                    "id": "3xhls",
                    "caption": "HLS 竖屏测试",
                    "videoResource": {
                        "h264": {
                            "adaptationSet": [{
                                "representation": [{
                                    "id": "1",
                                    "url": "https://cdn.kuaishou.com/stream/1080p.m3u8?sig=1",
                                    "width": 1080,
                                    "height": 1920
                                }]
                            }]
                        }
                    }
                }
            }
        };
        </script>
        "#;
        let info = parse_kuaishou_html(
            html,
            "3xhls",
            "https://www.kuaishou.com/short-video/3xhls",
        )
        .unwrap();
        assert!(info.formats[0].label.starts_with("1080P 高清"));
        assert!(matches!(info.formats[0].kind, VodStreamKind::Hls { .. }));
    }
}
