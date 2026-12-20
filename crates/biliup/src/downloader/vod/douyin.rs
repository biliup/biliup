use super::types::*;
use async_trait::async_trait;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, COOKIE, REFERER, USER_AGENT};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use url::Url;

const DOUYIN_MOBILE_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_4 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Mobile/15E148 Safari/604.1";
const DOUYIN_REFERER: &str = "https://www.douyin.com/";

pub struct DouyinVod;
impl Default for DouyinVod {
    fn default() -> Self {
        Self::new()
    }
}
impl DouyinVod {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl VodPlugin for DouyinVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "douyin",
            name: "Douyin",
            display_name: "抖音",
            example_urls: &[
                "https://www.douyin.com/video/7000000000000000000",
                "https://v.douyin.com/abcDEF/",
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
        if is_live_douyin_host(&host) {
            return false;
        }
        let path = parsed.path();
        if is_short_douyin_host(&host) {
            return path.trim_matches('/').split('/').any(|s| !s.is_empty());
        }
        if is_iesdouyin_host(&host) {
            return extract_segment_after(path, "/share/video/").is_some_and(is_valid_aweme_id)
                || extract_segment_after(path, "/share/note/").is_some_and(is_valid_aweme_id);
        }
        if is_main_douyin_host(&host) {
            if extract_segment_after(path, "/video/").is_some_and(is_valid_aweme_id)
                || extract_segment_after(path, "/note/").is_some_and(is_valid_aweme_id)
            {
                return true;
            }
            let allows_modal = path == "/"
                || path.starts_with("/jingxuan")
                || path.starts_with("/user/")
                || path.starts_with("/discover")
                || path.starts_with("/search")
                || path.starts_with("/note");
            if allows_modal
                && query_param(&parsed, "modal_id").is_some_and(|id| is_valid_aweme_id(&id))
            {
                return true;
            }
        }
        false
    }

    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        validate_vod_url(&request.url)?;
        let parsed = Url::parse(&request.url)?;
        if let Some(host) = parsed
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
            && is_live_douyin_host(&host)
        {
            return Err(VodError::UnsupportedUrl(request.url));
        }

        let cookie = request.credentials.cookie_for("douyin");
        let (aweme_id, is_note) = if is_short_url(&parsed) {
            let final_url = resolve_short_url(&request.client, &request.url, cookie).await?;
            parse_douyin_target_url(&final_url)?
        } else {
            parse_douyin_target_url(&request.url)?
        };

        if !is_valid_aweme_id(&aweme_id) {
            return Err(VodError::UnsupportedUrl(request.url));
        }

        let share_url = format!("https://www.iesdouyin.com/share/video/{aweme_id}/");
        let html = fetch_share_page(&request.client, &share_url, cookie).await?;
        let webpage_url = if is_note {
            format!("https://www.douyin.com/note/{aweme_id}")
        } else {
            format!("https://www.douyin.com/video/{aweme_id}")
        };
        parse_douyin_html(&html, &aweme_id, &webpage_url)
    }
}

fn is_live_douyin_host(host: &str) -> bool {
    host == "live.douyin.com" || host.ends_with(".live.douyin.com")
}

fn is_short_douyin_host(host: &str) -> bool {
    host == "v.douyin.com"
}

fn is_iesdouyin_host(host: &str) -> bool {
    matches!(host, "iesdouyin.com" | "www.iesdouyin.com" | "m.iesdouyin.com")
}

fn is_main_douyin_host(host: &str) -> bool {
    matches!(host, "douyin.com" | "www.douyin.com" | "m.douyin.com")
}

fn is_short_url(parsed: &Url) -> bool {
    parsed
        .host_str()
        .is_some_and(|h| is_short_douyin_host(&h.trim_end_matches('.').to_ascii_lowercase()))
}

fn is_valid_aweme_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric())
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

fn query_param(url: &Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, v)| k == key && !v.trim().is_empty())
        .map(|(_, v)| v.trim().to_string())
}

/// Parses a Douyin video/note/share/modal_id URL into `(aweme_id, is_note)`.
/// Rejects `live.douyin.com`, external hosts, and non-alphanumeric IDs with `VodError::UnsupportedUrl`.
fn parse_douyin_target_url(raw_url: &str) -> VodResult<(String, bool)> {
    validate_vod_url(raw_url)?;
    let parsed = Url::parse(raw_url)?;
    let host = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .unwrap_or_default();
    if is_live_douyin_host(&host) || (!is_main_douyin_host(&host) && !is_iesdouyin_host(&host)) {
        return Err(VodError::UnsupportedUrl(raw_url.to_string()));
    }
    let path = parsed.path();
    if let Some(id) = extract_segment_after(path, "/video/")
        .or_else(|| extract_segment_after(path, "/share/video/"))
        .filter(|id| is_valid_aweme_id(id))
    {
        return Ok((id.to_string(), false));
    }
    if let Some(id) = extract_segment_after(path, "/note/")
        .or_else(|| extract_segment_after(path, "/share/note/"))
        .filter(|id| is_valid_aweme_id(id))
    {
        return Ok((id.to_string(), true));
    }
    if let Some(modal_id) = query_param(&parsed, "modal_id").filter(|id| is_valid_aweme_id(id)) {
        let is_note = path.contains("/note");
        return Ok((modal_id, is_note));
    }
    Err(VodError::UnsupportedUrl(raw_url.to_string()))
}

async fn resolve_short_url(
    client: &reqwest::Client,
    start_url: &str,
    _cookie: Option<&str>,
) -> VodResult<String> {
    let (final_url, _) = resolve_short_link(
        client,
        start_url,
        DOUYIN_MOBILE_UA,
        Some("zh-CN,zh;q=0.9"),
        is_short_url,
        |u| parse_douyin_target_url(u.as_str()).is_ok(),
        false,
    )
    .await?;
    Ok(final_url)
}

async fn fetch_share_page(
    client: &reqwest::Client,
    share_url: &str,
    cookie: Option<&str>,
) -> VodResult<String> {
    validate_vod_url(share_url)?;
    let mut req = client
        .get(share_url)
        .header(USER_AGENT, DOUYIN_MOBILE_UA)
        .header(REFERER, DOUYIN_REFERER)
        .header(
            ACCEPT,
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header(ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9");
    if let Some(c) = cookie {
        req = req.header(COOKIE, c);
    }
    let resp = req.send().await?;
    let final_url = resp.url().to_string();
    validate_vod_url(&final_url)?;
    if let Some(host) = resp
        .url()
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        && is_live_douyin_host(&host)
    {
        return Err(VodError::UnsupportedUrl(final_url));
    }
    if !resp.status().is_success() {
        return Err(VodError::custom(format!(
            "获取抖音页面失败: HTTP {}",
            resp.status()
        )));
    }
    read_text_bounded(resp, MAX_VOD_RESPONSE_BYTES).await
}

fn strip_douyin_watermark(raw: &str) -> String {
    let trimmed = raw.trim();
    let normalized = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_string()
    };
    normalized.replace("/playwm/", "/play/")
}

fn default_douyin_headers() -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("Referer".to_string(), DOUYIN_REFERER.to_string());
    headers.insert("User-Agent".to_string(), DOUYIN_MOBILE_UA.to_string());
    headers
}

fn parse_douyin_html(html: &str, aweme_id: &str, webpage_url: &str) -> VodResult<VodInfo> {
    let item = extract_item_from_router_data(html)
        .or_else(|| extract_item_from_render_data(html))
        .or_else(|| extract_item_from_item_list_scan(html))
        .ok_or_else(|| {
            VodError::custom("未能从抖音页面中解析出视频信息，可能需要更新 Cookie 或该视频不可用")
        })?;
    parse_douyin_item(&item, aweme_id, webpage_url)
}

fn extract_item_from_router_data(html: &str) -> Option<Value> {
    let json_str = extract_js_assigned_json(html, "window._ROUTER_DATA")
        .or_else(|| extract_js_assigned_json(html, "_ROUTER_DATA"))?;
    let val: Value = serde_json::from_str(json_str)
        .or_else(|_| serde_json::from_str(&sanitize_js_undefined(json_str)))
        .ok()?;
    let loader = val.get("loaderData")?.as_object()?;
    for key in ["video_(id)/page", "video_page", "note_(id)/page"] {
        if let Some(page) = loader.get(key)
            && let Some(item) = find_first_item_in_value(page)
        {
            return Some(item);
        }
    }
    for (key, page) in loader {
        if (key.contains("video") || key.contains("note"))
            && let Some(item) = find_first_item_in_value(page)
        {
            return Some(item);
        }
    }
    find_first_item_in_value(&val)
}

fn extract_item_from_render_data(html: &str) -> Option<Value> {
    let marker = "id=\"RENDER_DATA\"";
    let start = html.find(marker).or_else(|| html.find("id='RENDER_DATA'"))?;
    let after_marker = &html[start..];
    let gt = after_marker.find('>')?;
    let content_start = &after_marker[gt + 1..];
    let end = content_start.find("</script>")?;
    let raw = content_start[..end].trim();
    let decoded = urlencoding::decode(raw).ok()?;
    let val: Value = serde_json::from_str(&decoded).ok()?;
    find_first_item_in_value(&val)
}

fn extract_item_from_item_list_scan(html: &str) -> Option<Value> {
    let mut search_from = 0usize;
    while let Some(rel) = html[search_from..].find("\"item_list\"") {
        let abs = search_from + rel + "\"item_list\"".len();
        let tail = &html[abs..];
        if let Some(colon) = tail.find(':') {
            let after_colon = tail[colon + 1..].trim_start();
            if after_colon.starts_with('[')
                && let Some(array_str) = extract_balanced_json(after_colon, '[', ']')
                && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(array_str)
                    .or_else(|_| serde_json::from_str::<Value>(&sanitize_js_undefined(array_str)))
                && let Some(first) = items.into_iter().next()
                && first.get("video").is_some()
            {
                return Some(first);
            }
        }
        search_from = abs;
    }
    None
}

fn find_first_item_in_value(val: &Value) -> Option<Value> {
    match val {
        Value::Object(map) => {
            if let Some(item_list) = map.get("item_list").and_then(Value::as_array)
                && let Some(first) = item_list.iter().find(|v| v.get("video").is_some())
            {
                return Some(first.clone());
            }
            if let Some(detail) = map.get("aweme_detail").or_else(|| map.get("detail"))
                && detail.is_object()
                && detail.get("video").is_some()
            {
                return Some(detail.clone());
            }
            for child in map.values() {
                if let Some(found) = find_first_item_in_value(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for child in arr {
                if let Some(found) = find_first_item_in_value(child) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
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

fn parse_douyin_item(item: &Value, fallback_id: &str, webpage_url: &str) -> VodResult<VodInfo> {
    validate_vod_url(webpage_url)?;
    let id = item
        .get("aweme_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback_id)
        .to_string();

    let desc = item
        .get("desc")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let title = desc
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("douyin_{id}"));
    let description = desc.map(ToString::to_string);

    let uploader = item
        .pointer("/author/nickname")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let video = item
        .get("video")
        .ok_or_else(|| VodError::custom("抖音数据中缺少 video 字段"))?;

    let duration_ms = video
        .get("duration")
        .and_then(Value::as_f64)
        .or_else(|| item.get("duration").and_then(Value::as_f64));
    let duration_secs = duration_ms
        .filter(|&d| d > 0.0)
        .map(|d| d / 1000.0);

    let cover_url = extract_first_url(video.get("cover"))
        .or_else(|| extract_first_url(video.get("origin_cover")))
        .or_else(|| extract_first_url(video.get("dynamic_cover")));

    let headers = default_douyin_headers();
    let mut formats = Vec::new();
    let mut seen_ids = HashSet::new();

    if let Some(bit_rates) = video.get("bit_rate").and_then(Value::as_array) {
        for (idx, br) in bit_rates.iter().enumerate() {
            let play_addr = br.get("play_addr").unwrap_or(br);
            let urls = collect_watermark_free_urls(play_addr.get("url_list"));
            if urls.is_empty() {
                continue;
            }
            let width = play_addr
                .get("width")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0);
            let height = play_addr
                .get("height")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0);
            let eff_h = effective_height(width, height);
            let filesize = play_addr
                .get("data_size")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0);
            let bitrate_kbps = br
                .get("bit_rate")
                .and_then(Value::as_u64)
                .map(|b| u32::try_from(b / 1000).unwrap_or(u32::MAX))
                .filter(|&v| v > 0);
            let fps = sanitize_fps(
                br.get("fps")
                    .and_then(Value::as_f64)
                    .or_else(|| video.get("fps").and_then(Value::as_f64))
                    .map(|v| v as f32),
            );

            let is_h265 = br
                .get("is_h265")
                .map(|v| match v {
                    Value::Bool(b) => *b,
                    Value::Number(n) => n.as_u64().unwrap_or(0) != 0,
                    Value::String(s) => s == "1" || s.eq_ignore_ascii_case("true"),
                    _ => false,
                })
                .unwrap_or(false);
            let vcodec = if is_h265 {
                "HEVC".to_string()
            } else {
                "AVC".to_string()
            };

            let gear_name = br
                .get("gear_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let quality_type = br
                .get("quality_type")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());

            let base_id = gear_name
                .map(ToString::to_string)
                .or_else(|| quality_type.map(|q| format!("q{q}")))
                .unwrap_or_else(|| format!("br-{idx}"));
            let mut format_id = if is_h265
                && !base_id.to_ascii_lowercase().contains("hevc")
                && !base_id.to_ascii_lowercase().contains("265")
            {
                format!("{base_id}-hevc")
            } else {
                base_id.clone()
            };
            if !seen_ids.insert(format_id.clone()) {
                format_id = format!("{base_id}-{idx}");
                seen_ids.insert(format_id.clone());
            }

            let label = format_quality_label(
                eff_h,
                fps,
                Some(&vcodec),
                false,
                bitrate_kbps,
            );
            let quality_rank = eff_h
                .unwrap_or(0)
                .saturating_mul(1000)
                .saturating_add(fps_rank_u32(fps, 120))
                .saturating_add(bitrate_kbps.unwrap_or(0).min(800))
                .saturating_add(video_codec_rank_bonus(Some(&vcodec)));

            let (primary, backup_urls) = split_primary_backup(urls);
            let kind = if is_hls_m3u8_url(&primary) {
                VodStreamKind::Hls {
                    manifest_url: primary,
                    audio_manifest_url: None,
                }
            } else {
                VodStreamKind::Progressive {
                    url: primary,
                    backup_urls,
                }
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

    if formats.is_empty()
        && let Some(play_addr) = video.get("play_addr")
    {
        let urls = collect_watermark_free_urls(play_addr.get("url_list"));
        if !urls.is_empty() {
            let width = play_addr
                .get("width")
                .or_else(|| video.get("width"))
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0);
            let height = play_addr
                .get("height")
                .or_else(|| video.get("height"))
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0);
            let eff_h = effective_height(width, height);
            let filesize = play_addr
                .get("data_size")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0);
            let label = format_quality_label(eff_h, None, Some("AVC"), false, None);
            let (primary, backup_urls) = split_primary_backup(urls);
            let kind = if is_hls_m3u8_url(&primary) {
                VodStreamKind::Hls {
                    manifest_url: primary,
                    audio_manifest_url: None,
                }
            } else {
                VodStreamKind::Progressive {
                    url: primary,
                    backup_urls,
                }
            };
            formats.push(VodFormat {
                format_id: "default".to_string(),
                label,
                quality_rank: eff_h.unwrap_or(0).saturating_mul(1000),
                width,
                height,
                fps: None,
                vcodec: Some("AVC".to_string()),
                acodec: Some("AAC".to_string()),
                bitrate_kbps: None,
                filesize,
                ext: "mp4".to_string(),
                kind,
                headers,
                requires_login: false,
                audio_only: false,
            });
        }
    }

    if formats.is_empty() {
        return Err(VodError::FormatNotFound("未解析到抖音视频播放地址".into()));
    }

    sort_formats(&mut formats);

    Ok(VodInfo {
        platform: "douyin".to_string(),
        id,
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

fn extract_first_url(addr: Option<&Value>) -> Option<String> {
    let url = addr?
        .get("url_list")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|s| !s.is_empty())?;
    let candidate = if url.starts_with("//") {
        format!("https:{url}")
    } else {
        url.to_string()
    };
    validate_vod_url(&candidate).ok()?;
    Some(candidate)
}

fn collect_watermark_free_urls(url_list: Option<&Value>) -> Vec<String> {
    let Some(arr) = url_list.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for val in arr {
        if let Some(raw) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            let clean = strip_douyin_watermark(raw);
            if validate_vod_url(&clean).is_ok() && seen.insert(clean.clone()) {
                out.push(clean);
            }
        }
    }
    out
}

fn split_primary_backup(mut urls: Vec<String>) -> (String, Vec<String>) {
    let primary = urls.remove(0);
    (primary, urls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::response::Redirect;
    use axum::routing::get;

    #[test]
    fn matches_supported_and_rejects_live_urls() {
        let plugin = DouyinVod::new();
        assert!(plugin.matches("https://www.douyin.com/video/7345678901234567890"));
        assert!(plugin.matches("https://www.douyin.com/note/7345678901234567890"));
        assert!(plugin.matches("https://www.douyin.com/jingxuan?modal_id=7345678901234567890"));
        assert!(plugin.matches("https://www.douyin.com/user/MS4wLjABAAAA?modal_id=7345678901234567890"));
        assert!(plugin.matches("https://v.douyin.com/iYabcdef/"));
        assert!(plugin.matches("https://www.iesdouyin.com/share/video/7345678901234567890/"));

        assert!(!plugin.matches("https://live.douyin.com/123456789"));
        assert!(!plugin.matches("https://www.douyin.com/"));
        assert!(!plugin.matches("https://www.douyin.com/jingxuan"));
        assert!(!plugin.matches("https://example.com/video/123"));
    }

    #[test]
    fn watermark_removal_and_target_parsing() {
        assert_eq!(
            strip_douyin_watermark("https://aweme.snssdk.com/aweme/v1/playwm/?video_id=v02"),
            "https://aweme.snssdk.com/aweme/v1/play/?video_id=v02"
        );
        assert_eq!(
            parse_douyin_target_url("https://www.douyin.com/jingxuan?modal_id=12345").unwrap(),
            ("12345".to_string(), false)
        );
        assert!(parse_douyin_target_url("https://live.douyin.com/999").is_err());
    }

    #[test]
    fn extracts_multi_quality_from_router_data() {
        let html = r#"
        <html><head></head><body>
        <script>
        window._ROUTER_DATA = {
            "loaderData": {
                "video_(id)/page": {
                    "videoInfoRes": {
                        "item_list": [{
                            "aweme_id": "7345678901234567890",
                            "desc": "测试抖音视频",
                            "author": { "nickname": "抖音作者" },
                            "video": {
                                "duration": 15300,
                                "cover": { "url_list": ["https://p3-sign.douyinpic.com/cover.jpg"] },
                                "bit_rate": [
                                    {
                                        "gear_name": "normal_720_0",
                                        "quality_type": 20,
                                        "bit_rate": 1500000,
                                        "is_h265": 0,
                                        "play_addr": {
                                            "width": 720,
                                            "height": 1280,
                                            "data_size": 3000000,
                                            "url_list": [
                                                "https://aweme.snssdk.com/aweme/v1/playwm/?line=0&ratio=720p",
                                                "https://aweme.snssdk.com/aweme/v1/playwm/?line=1&ratio=720p"
                                            ]
                                        }
                                    },
                                    {
                                        "gear_name": "normal_1080_0",
                                        "quality_type": 10,
                                        "bit_rate": 3200000,
                                        "is_h265": 1,
                                        "play_addr": {
                                            "width": 1080,
                                            "height": 1920,
                                            "data_size": 6400000,
                                            "url_list": [
                                                "https://aweme.snssdk.com/aweme/v1/playwm/?line=0&ratio=1080p",
                                                "https://aweme.snssdk.com/aweme/v1/playwm/?line=1&ratio=1080p"
                                            ]
                                        }
                                    }
                                ]
                            }
                        }]
                    }
                }
            }
        };
        </script>
        </body></html>
        "#;

        let info = parse_douyin_html(
            html,
            "7345678901234567890",
            "https://www.douyin.com/video/7345678901234567890",
        )
        .unwrap();

        assert_eq!(info.platform, "douyin");
        assert_eq!(info.id, "7345678901234567890");
        assert_eq!(info.title, "测试抖音视频");
        assert_eq!(info.uploader.as_deref(), Some("抖音作者"));
        assert!((info.duration_secs.unwrap() - 15.3).abs() < 0.01);
        assert_eq!(
            info.cover_url.as_deref(),
            Some("https://p3-sign.douyinpic.com/cover.jpg")
        );
        assert_eq!(info.formats.len(), 2);
        // Sorted highest first
        assert_eq!(info.formats[0].height, Some(1920));
        assert_eq!(info.formats[0].vcodec.as_deref(), Some("HEVC"));
        assert_eq!(info.formats[0].bitrate_kbps, Some(3200));
        assert_eq!(info.formats[0].filesize, Some(6400000));
        assert_eq!(
            info.formats[0].headers.get("Referer").map(String::as_str),
            Some("https://www.douyin.com/")
        );
        match &info.formats[0].kind {
            VodStreamKind::Progressive { url, backup_urls } => {
                assert!(url.contains("/play/"));
                assert!(!url.contains("/playwm/"));
                assert_eq!(backup_urls.len(), 1);
                assert!(backup_urls[0].contains("/play/"));
            }
            _ => panic!("expected progressive format"),
        }
    }

    #[test]
    fn falls_back_to_render_data_and_play_addr() {
        let payload = serde_json::json!({
            "item_list": [{
                "aweme_id": "999",
                "desc": "RenderData Fallback",
                "video": {
                    "duration": 5000,
                    "play_addr": {
                        "width": 1080,
                        "height": 1920,
                        "data_size": 12345,
                        "url_list": ["https://aweme.snssdk.com/aweme/v1/playwm/?id=999"]
                    }
                }
            }]
        });
        let payload_str = payload.to_string();
        let encoded = urlencoding::encode(&payload_str);
        let html = format!(r#"<script id="RENDER_DATA" type="application/json">{encoded}</script>"#);

        let info = parse_douyin_html(&html, "999", "https://www.douyin.com/video/999").unwrap();
        assert_eq!(info.formats.len(), 1);
        match &info.formats[0].kind {
            VodStreamKind::Progressive { url, .. } => {
                assert_eq!(url, "https://aweme.snssdk.com/aweme/v1/play/?id=999");
            }
            _ => panic!("expected progressive format"),
        }
    }

    #[tokio::test]
    async fn short_link_redirect_rejects_live_and_resolves_video() {
        let app = Router::new()
            .route(
                "/live",
                get(|| async { Redirect::temporary("https://live.douyin.com/123456") }),
            )
            .route(
                "/video",
                get(|| async {
                    Redirect::temporary("https://www.iesdouyin.com/share/video/7345678901234567890/")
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

        let resolved = resolve_short_url(&client, &format!("http://{addr}/video"), None)
            .await
            .unwrap();
        assert_eq!(
            parse_douyin_target_url(&resolved).unwrap(),
            ("7345678901234567890".to_string(), false)
        );
    }

    #[test]
    fn matches_discover_search_root_modal_id_and_rejects_injection_and_router_undefined() {
        let plugin = DouyinVod::new();
        assert!(plugin.matches("https://www.douyin.com/discover?modal_id=7345678901234567890"));
        assert!(plugin.matches("https://www.douyin.com/search/rust?modal_id=7345678901234567890"));
        assert!(plugin.matches("https://www.douyin.com/?modal_id=7345678901234567890"));

        // Path traversal / query injection in aweme_id or modal_id must be rejected
        for injected in [
            "https://www.douyin.com/?modal_id=7345%2f..%2f..%2fevil",
            "https://www.douyin.com/video/7345%3fa%3d1",
            "https://www.douyin.com/?modal_id=7345&extra=1\n--bad",
            " https://www.douyin.com/video/7345678901234567890",
        ] {
            assert!(!plugin.matches(injected), "must reject {injected:?}");
            assert!(parse_douyin_target_url(injected).is_err());
        }
        assert!(parse_douyin_target_url("https://evil.example/video/7345678901234567890").is_err());

        // Verify _ROUTER_DATA with JS `undefined` parses cleanly and 1080x1920 labels as 1080P
        let html = r#"
        <script>
        window._ROUTER_DATA = {
            "extra": undefined,
            "loaderData": {
                "video_(id)/page": {
                    "item_list": [{
                        "aweme_id": "7345678901234567890",
                        "desc": "测试 undefined",
                        "video": {
                            "play_addr": {
                                "width": 1080,
                                "height": 1920,
                                "url_list": ["https://aweme.snssdk.com/aweme/v1/playwm/?id=1"]
                            }
                        }
                    }]
                }
            }
        };
        </script>
        "#;
        let info = parse_douyin_html(
            html,
            "7345678901234567890",
            "https://www.douyin.com/video/7345678901234567890",
        )
        .unwrap();
        assert!(info.formats[0].label.starts_with("1080P 高清"));
    }
}
