use super::types::*;
use async_trait::async_trait;
use regex::Regex;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, COOKIE, LOCATION, REFERER, USER_AGENT};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use url::Url;

const TIKTOK_REFERER: &str = "https://www.tiktok.com/";
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub struct TikTokVod;

impl Default for TikTokVod {
    fn default() -> Self {
        Self::new()
    }
}

impl TikTokVod {
    pub fn new() -> Self {
        Self
    }

    async fn fetch_and_extract(
        &self,
        client: &reqwest::Client,
        fetch_url: &str,
        original_url: &str,
        credentials: &VodCredentials,
    ) -> VodResult<VodInfo> {
        validate_vod_url(fetch_url)?;
        validate_vod_url(original_url)?;

        let cookie = credentials.cookie_for("tiktok");

        // NEVER put user session cookies into `VodFormat.headers` (prevents leaking secrets into
        // `/v1/vod/probe` JSON, Debug logs, and third-party CDN requests).
        let mut format_headers = HashMap::new();
        format_headers.insert("User-Agent".to_string(), DEFAULT_USER_AGENT.to_string());
        format_headers.insert("Referer".to_string(), TIKTOK_REFERER.to_string());

        let parsed_fetch = Url::parse(fetch_url)?;
        let (target_url, pre_fetched_html) = if is_short_tiktok_parsed(&parsed_fetch) {
            resolve_tiktok_short_link(client, fetch_url, cookie).await?
        } else {
            if is_tiktok_live_url(&parsed_fetch) || !can_send_tiktok_cookie(&parsed_fetch) {
                return Err(VodError::UnsupportedUrl(fetch_url.to_string()));
            }
            (fetch_url.to_string(), None)
        };

        let (final_url, html) = match pre_fetched_html {
            Some(body) if cookie.is_none() => (target_url, body),
            _ => fetch_tiktok_page(client, &target_url, cookie).await?,
        };

        let fallback_id = extract_tiktok_video_id(&final_url)
            .or_else(|| extract_tiktok_video_id(original_url));
        let webpage_url = if is_short_tiktok_url(original_url) && !final_url.is_empty() {
            final_url
        } else {
            original_url.to_string()
        };
        validate_vod_url(&webpage_url)?;

        extract_from_html(&html, &webpage_url, fallback_id.as_deref(), format_headers)
    }
}

#[async_trait]
impl VodPlugin for TikTokVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "tiktok",
            name: "TikTok",
            display_name: "TikTok",
            example_urls: &["https://www.tiktok.com/@user/video/7000000000000000000"],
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
        let Some(host) = parsed
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        else {
            return false;
        };
        if is_tiktok_live_url(&parsed) {
            return false;
        }
        let path = parsed.path();

        if matches!(host.as_str(), "vm.tiktok.com" | "vt.tiktok.com") {
            return has_short_code(path);
        }

        if matches!(host.as_str(), "m.tiktok.com" | "tiktok.com" | "www.tiktok.com") {
            return extract_tiktok_video_id_from_path(path).is_some()
                || is_tiktok_t_share_path(path);
        }

        false
    }

    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        validate_vod_url(&request.url)?;
        if !self.matches(&request.url) {
            return Err(VodError::UnsupportedUrl(request.url));
        }
        self.fetch_and_extract(&request.client, &request.url, &request.url, &request.credentials)
            .await
    }
}

fn is_short_code_segment(seg: &str) -> bool {
    !seg.is_empty() && seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn has_short_code(path: &str) -> bool {
    path.trim_matches('/')
        .split('/')
        .next()
        .is_some_and(is_short_code_segment)
}

fn is_tiktok_t_share_path(path: &str) -> bool {
    let segs: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    segs.len() >= 2 && segs[0].eq_ignore_ascii_case("t") && is_short_code_segment(segs[1])
}

fn is_tiktok_live_url(parsed: &Url) -> bool {
    if let Some(host) = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        && (host == "live.tiktok.com" || host.ends_with(".live.tiktok.com"))
    {
        return true;
    }
    let segs: Vec<&str> = parsed
        .path()
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if segs.first().is_some_and(|s| s.eq_ignore_ascii_case("live")) {
        return true;
    }
    segs.len() >= 2 && segs[0].starts_with('@') && segs[1].eq_ignore_ascii_case("live")
}

fn is_short_tiktok_parsed(parsed: &Url) -> bool {
    let Some(host) = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
    else {
        return false;
    };
    if matches!(host.as_str(), "vm.tiktok.com" | "vt.tiktok.com") {
        return true;
    }
    if matches!(host.as_str(), "tiktok.com" | "www.tiktok.com" | "m.tiktok.com")
        && is_tiktok_t_share_path(parsed.path())
    {
        return true;
    }
    #[cfg(test)]
    if host == "127.0.0.1"
        && extract_tiktok_video_id_from_path(parsed.path()).is_none()
        && !is_tiktok_live_url(parsed)
    {
        return true;
    }
    false
}

fn is_short_tiktok_url(raw: &str) -> bool {
    Url::parse(raw)
        .ok()
        .is_some_and(|u| is_short_tiktok_parsed(&u))
}

fn is_allowed_tiktok_vod_url(parsed: &Url) -> bool {
    if !matches!(parsed.scheme(), "http" | "https") || is_tiktok_live_url(parsed) {
        return false;
    }
    let Some(host) = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
    else {
        return false;
    };
    if matches!(host.as_str(), "tiktok.com" | "www.tiktok.com" | "m.tiktok.com") {
        return extract_tiktok_video_id_from_path(parsed.path()).is_some();
    }
    false
}

fn can_send_tiktok_cookie(parsed: &Url) -> bool {
    if is_allowed_tiktok_vod_url(parsed) {
        return true;
    }
    #[cfg(test)]
    {
        parsed.host_str() == Some("127.0.0.1")
            && !is_tiktok_live_url(parsed)
            && extract_tiktok_video_id_from_path(parsed.path()).is_some()
    }
    #[cfg(not(test))]
    {
        false
    }
}

async fn resolve_tiktok_short_link(
    client: &reqwest::Client,
    start_url: &str,
    cookie: Option<&str>,
) -> VodResult<(String, Option<String>)> {
    resolve_short_link(
        client,
        start_url,
        DEFAULT_USER_AGENT,
        Some("en-US,en;q=0.9"),
        is_short_tiktok_parsed,
        can_send_tiktok_cookie,
        cookie.is_none(),
    )
    .await
}

async fn fetch_tiktok_page(
    client: &reqwest::Client,
    url: &str,
    cookie: Option<&str>,
) -> VodResult<(String, String)> {
    validate_vod_url(url)?;
    let mut current = url.to_string();
    for _ in 0..MAX_SHORT_LINK_HOPS {
        let parsed = Url::parse(&current)?;
        if !can_send_tiktok_cookie(&parsed) {
            return Err(VodError::UnsupportedUrl(current));
        }
        let initial_host = parsed
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase());
        let mut req = client
            .get(&current)
            .header(USER_AGENT, DEFAULT_USER_AGENT)
            .header(REFERER, TIKTOK_REFERER)
            .header(
                ACCEPT,
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9");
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
            if !can_send_tiktok_cookie(&next) {
                return Err(VodError::UnsupportedUrl(next_str));
            }
            current = next_str;
            continue;
        }
        let final_parsed = resp.url().clone();
        let final_url = final_parsed.to_string();
        validate_vod_url(&final_url)?;
        if !can_send_tiktok_cookie(&final_parsed) {
            return Err(VodError::UnsupportedUrl(final_url));
        }
        let final_host = final_parsed
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase());
        if cookie.is_some() && initial_host != final_host && current != final_url {
            current = final_url;
            continue;
        }
        let status = resp.status();
        if !status.is_success() {
            return Err(VodError::custom(format!("TikTok 页面请求失败: HTTP {status}")));
        }
        let html = read_text_bounded(resp, MAX_VOD_RESPONSE_BYTES).await?;
        return Ok((final_url, html));
    }
    Err(VodError::custom("TikTok 页面重定向次数过多"))
}

fn extract_tiktok_video_id(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw).ok()?;
    extract_tiktok_video_id_from_path(parsed.path())
}

fn extract_tiktok_video_id_from_path(path: &str) -> Option<String> {
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    // /@user/video/<id>
    if segs.len() >= 3
        && segs[0].starts_with('@')
        && segs[1].eq_ignore_ascii_case("video")
        && is_digits(segs[2])
    {
        return Some(segs[2].to_string());
    }
    // /v/<id> or /v/<id>.html (m.tiktok.com)
    if segs.len() >= 2 && segs[0].eq_ignore_ascii_case("v") {
        let candidate = segs[1].strip_suffix(".html").unwrap_or(segs[1]);
        if is_digits(candidate) {
            return Some(candidate.to_string());
        }
    }
    None
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn extract_script_json_by_id<'a>(html: &'a str, script_id: &str) -> Option<&'a str> {
    static UNIVERSAL_RE: OnceLock<Regex> = OnceLock::new();
    static SIGI_RE: OnceLock<Regex> = OnceLock::new();

    let re = match script_id {
        "__UNIVERSAL_DATA_FOR_REHYDRATION__" => UNIVERSAL_RE.get_or_init(|| {
            Regex::new(r#"(?is)<script[^>]*\bid\s*=\s*["']__UNIVERSAL_DATA_FOR_REHYDRATION__["'][^>]*>(.*?)</script>"#)
                .expect("valid regex")
        }),
        "SIGI_STATE" => SIGI_RE.get_or_init(|| {
            Regex::new(r#"(?is)<script[^>]*\bid\s*=\s*["']SIGI_STATE["'][^>]*>(.*?)</script>"#)
                .expect("valid regex")
        }),
        _ => return None,
    };

    re.captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim())
        .filter(|s| !s.is_empty())
}

fn extract_from_html(
    html: &str,
    webpage_url: &str,
    fallback_id: Option<&str>,
    headers: HashMap<String, String>,
) -> VodResult<VodInfo> {
    // 1. Primary: __UNIVERSAL_DATA_FOR_REHYDRATION__
    if let Some(raw_json) = extract_script_json_by_id(html, "__UNIVERSAL_DATA_FOR_REHYDRATION__")
        && let Ok(root) = serde_json::from_str::<Value>(raw_json)
        && let Some(item) = root
            .pointer("/__DEFAULT_SCOPE__/webapp.video-detail/itemInfo/itemStruct")
    {
        return parse_item_struct(item, None, webpage_url, fallback_id, headers);
    }

    // 2. Fallback: SIGI_STATE
    if let Some(raw_json) = extract_script_json_by_id(html, "SIGI_STATE")
        && let Ok(root) = serde_json::from_str::<Value>(raw_json)
        && let Some(item_module) = root.get("ItemModule").and_then(Value::as_object)
    {
        let item = fallback_id
            .and_then(|id| item_module.get(id))
            .or_else(|| item_module.values().next());
        if let Some(item) = item {
            let author_module = root.get("UserModule").and_then(|u| u.get("users"));
            return parse_item_struct(item, author_module, webpage_url, fallback_id, headers);
        }
    }

    Err(VodError::custom(
        "未能从 TikTok 页面解析到视频数据（可能触发风控或需要 Cookie）",
    ))
}

fn parse_item_struct(
    item: &Value,
    user_module: Option<&Value>,
    webpage_url: &str,
    fallback_id: Option<&str>,
    headers: HashMap<String, String>,
) -> VodResult<VodInfo> {
    validate_vod_url(webpage_url)?;
    let id = value_as_nonempty_string(item.get("id"))
        .or_else(|| fallback_id.map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string());

    let desc = value_as_nonempty_string(item.get("desc"));
    let title = desc.clone().unwrap_or_else(|| format!("TikTok {id}"));

    let uploader = match item.get("author") {
        Some(Value::Object(obj)) => value_as_nonempty_string(obj.get("nickname"))
            .or_else(|| value_as_nonempty_string(obj.get("uniqueId"))),
        Some(Value::String(author_key)) => user_module
            .and_then(|users| users.get(author_key.as_str()))
            .and_then(|u| {
                value_as_nonempty_string(u.get("nickname"))
                    .or_else(|| value_as_nonempty_string(u.get("uniqueId")))
            })
            .or_else(|| {
                let trimmed = author_key.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }),
        _ => None,
    };

    let video = item.get("video").unwrap_or(&Value::Null);
    let duration_secs = parse_f64(video.get("duration")).filter(|d| *d > 0.0);
    let cover_url = value_as_nonempty_string(video.get("cover"))
        .or_else(|| value_as_nonempty_string(video.get("originCover")))
        .or_else(|| value_as_nonempty_string(video.get("dynamicCover")))
        .filter(|u| validate_vod_url(u).is_ok());

    let default_width = parse_u32(video.get("width")).filter(|&v| v > 0);
    let default_height = parse_u32(video.get("height")).filter(|&v| v > 0);

    let mut formats = Vec::new();
    let mut seen_urls = HashSet::new();

    if let Some(bitrate_info) = video.get("bitrateInfo").and_then(Value::as_array) {
        for (idx, entry) in bitrate_info.iter().enumerate() {
            let play_addr = entry.get("PlayAddr").unwrap_or(&Value::Null);
            let urls = extract_url_list(play_addr);
            if urls.is_empty() {
                continue;
            }
            let primary_url = urls[0].clone();
            if !seen_urls.insert(primary_url.clone()) {
                continue;
            }
            let backup_urls: Vec<String> = urls.into_iter().skip(1).collect();

            let gear_name = value_as_nonempty_string(entry.get("GearName"));
            let bitrate_kbps = parse_u64(entry.get("Bitrate"))
                .filter(|b| *b > 0)
                .map(|b| (b / 1000).max(1) as u32);
            let raw_codec = value_as_nonempty_string(entry.get("CodecType"));
            let vcodec = raw_codec.as_deref().map(normalize_tiktok_codec);

            let width = parse_u32(play_addr.get("Width"))
                .filter(|&v| v > 0)
                .or(default_width);
            let height = parse_u32(play_addr.get("Height"))
                .filter(|&v| v > 0)
                .or(default_height);
            let eff_h = effective_height(width, height);
            let filesize = parse_u64(play_addr.get("DataSize")).filter(|s| *s > 0);

            let format_id = gear_name
                .clone()
                .unwrap_or_else(|| match (eff_h, vcodec.as_deref()) {
                    (Some(h), Some(c)) => format!("tt-{h}p-{}-{}", c.to_ascii_lowercase(), idx + 1),
                    (Some(h), None) => format!("tt-{h}p-{}", idx + 1),
                    _ => format!("tt-{}", idx + 1),
                });

            let label = format_quality_label(eff_h, None, vcodec.as_deref(), false, bitrate_kbps);
            let quality_rank = eff_h
                .unwrap_or(0)
                .saturating_mul(100_000)
                .saturating_add(bitrate_kbps.unwrap_or(0).min(99_990))
                .saturating_add(video_codec_rank_bonus(vcodec.as_deref()));

            let kind = if is_hls_m3u8_url(&primary_url) {
                VodStreamKind::Hls {
                    manifest_url: primary_url,
                    audio_manifest_url: None,
                }
            } else {
                VodStreamKind::Progressive {
                    url: primary_url,
                    backup_urls,
                }
            };

            formats.push(VodFormat {
                format_id,
                label,
                quality_rank,
                width,
                height,
                fps: None,
                vcodec,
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

    // Fallback playAddr / downloadAddr
    for (fallback_key, fmt_id, label_suffix, rank_bonus) in [
        ("playAddr", "play", "默认", 20u32),
        ("downloadAddr", "download", "下载源", 10u32),
    ] {
        let urls = extract_addr_urls(video.get(fallback_key));
        if urls.is_empty() {
            continue;
        }
        let primary_url = urls[0].clone();
        if !seen_urls.insert(primary_url.clone()) {
            continue;
        }
        let backup_urls: Vec<String> = urls.into_iter().skip(1).collect();
        let default_eff_h = effective_height(default_width, default_height);
        let base_label = format_quality_label(default_eff_h, None, None, false, None);
        let label = format!("{base_label} ({label_suffix})");
        let quality_rank = if formats.is_empty() {
            default_eff_h
                .unwrap_or(0)
                .saturating_mul(100_000)
                .saturating_add(rank_bonus)
        } else {
            rank_bonus
        };
        let kind = if is_hls_m3u8_url(&primary_url) {
            VodStreamKind::Hls {
                manifest_url: primary_url,
                audio_manifest_url: None,
            }
        } else {
            VodStreamKind::Progressive {
                url: primary_url,
                backup_urls,
            }
        };
        formats.push(VodFormat {
            format_id: format!("tt-{fmt_id}"),
            label,
            quality_rank,
            width: default_width,
            height: default_height,
            fps: None,
            vcodec: None,
            acodec: None,
            bitrate_kbps: None,
            filesize: None,
            ext: "mp4".to_string(),
            kind,
            headers: headers.clone(),
            requires_login: false,
            audio_only: false,
        });
    }

    if formats.is_empty() {
        return Err(VodError::FormatNotFound("TikTok 视频未包含可下载的流地址".into()));
    }

    sort_formats(&mut formats);

    Ok(VodInfo {
        platform: "tiktok".to_string(),
        id,
        title,
        uploader,
        duration_secs,
        cover_url,
        webpage_url: webpage_url.to_string(),
        description: desc,
        current_page: None,
        pages: Vec::new(),
        formats,
    })
}

fn normalize_tiktok_codec(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("bytevc1") || lower.contains("bytevc2") {
        "HEVC".to_string()
    } else {
        normalize_codec(raw)
    }
}

fn extract_url_list(play_addr: &Value) -> Vec<String> {
    play_addr
        .get("UrlList")
        .or_else(|| play_addr.get("urlList"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|u| validate_vod_url(u).is_ok())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn extract_addr_urls(val: Option<&Value>) -> Vec<String> {
    let Some(val) = val else {
        return Vec::new();
    };
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if validate_vod_url(trimmed).is_ok() {
                vec![trimmed.to_string()]
            } else {
                Vec::new()
            }
        }
        Value::Object(_) => extract_url_list(val),
        _ => Vec::new(),
    }
}

fn value_as_nonempty_string(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_u64(val: Option<&Value>) -> Option<u64> {
    match val? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|f| f as u64)),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn parse_u32(val: Option<&Value>) -> Option<u32> {
    parse_u64(val).and_then(|v| u32::try_from(v).ok())
}

fn parse_f64(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const SAMPLE_UNIVERSAL_HTML: &str = r#"<!DOCTYPE html><html><head><title>TikTok</title></head><body>
    <script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{
      "__DEFAULT_SCOPE__": {
        "webapp.video-detail": {
          "itemInfo": {
            "itemStruct": {
              "id": "7350000000000000001",
              "desc": "Sample TikTok clip #rust",
              "author": {
                "nickname": "Rust Creator",
                "uniqueId": "rustcreator"
              },
              "video": {
                "duration": 24,
                "width": 576,
                "height": 1024,
                "cover": "https://p16-sign.tiktokcdn.com/cover.jpg",
                "playAddr": "https://v16-webapp.tiktok.com/fallback-play.mp4",
                "downloadAddr": "https://v16-webapp.tiktok.com/fallback-download.mp4",
                "bitrateInfo": [
                  {
                    "GearName": "lower_540_0",
                    "Bitrate": 520000,
                    "CodecType": "h264",
                    "PlayAddr": {
                      "Width": 576,
                      "Height": 1024,
                      "DataSize": 1500000,
                      "UrlList": [
                        "https://v16-webapp.tiktok.com/540.mp4",
                        "https://v19-webapp.tiktok.com/540-bak.mp4"
                      ]
                    }
                  },
                  {
                    "GearName": "adapt_lower_720_1",
                    "Bitrate": 1800000,
                    "CodecType": "bytevc1",
                    "PlayAddr": {
                      "Width": 720,
                      "Height": 1280,
                      "DataSize": 5200000,
                      "UrlList": [
                        "https://v16-webapp.tiktok.com/720-hevc.mp4"
                      ]
                    }
                  }
                ]
              }
            }
          }
        }
      }
    }</script></body></html>"#;

    const SAMPLE_SIGI_HTML: &str = r#"<!DOCTYPE html><html><body>
    <script id="SIGI_STATE" type="application/json">{
      "ItemModule": {
        "7350000000000000002": {
          "id": "7350000000000000002",
          "desc": "Legacy SIGI video",
          "author": "legacyuser",
          "video": {
            "duration": 15,
            "width": 720,
            "height": 1280,
            "cover": "https://p16-sign.tiktokcdn.com/sigi-cover.jpg",
            "playAddr": "https://v16-webapp.tiktok.com/sigi-play.mp4"
          }
        }
      },
      "UserModule": {
        "users": {
          "legacyuser": {
            "nickname": "Legacy Nick",
            "uniqueId": "legacyuser"
          }
        }
      }
    }</script></body></html>"#;

    #[test]
    fn matches_supported_tiktok_urls() {
        let plugin = TikTokVod::new();
        assert!(plugin.matches("https://www.tiktok.com/@user/video/7350000000000000001"));
        assert!(plugin.matches("https://tiktok.com/@user/video/7350000000000000001?is_from_webapp=1"));
        assert!(plugin.matches("https://m.tiktok.com/v/7350000000000000001.html"));
        assert!(plugin.matches("https://m.tiktok.com/v/7350000000000000001"));
        assert!(plugin.matches("https://vm.tiktok.com/ZGeAbCdEf/"));
        assert!(plugin.matches("https://vt.tiktok.com/ZSN123abc/"));
        assert!(plugin.matches("https://www.tiktok.com/t/ZPR123abc/"));
        assert!(plugin.matches("https://tiktok.com/t/ZPR123abc"));

        assert!(!plugin.matches("https://www.tiktok.com/@user"));
        assert!(!plugin.matches("https://www.tiktok.com/@user/live"));
        assert!(!plugin.matches("https://live.tiktok.com/@user"));
        assert!(!plugin.matches("https://vm.tiktok.com/"));
        assert!(!plugin.matches("https://example.com/@user/video/123"));
        assert!(!plugin.matches("javascript:alert(1)"));
    }

    #[test]
    fn parses_universal_rehydration_data() {
        let mut headers = HashMap::new();
        headers.insert("Referer".to_string(), TIKTOK_REFERER.to_string());
        headers.insert("User-Agent".to_string(), DEFAULT_USER_AGENT.to_string());

        let info = extract_from_html(
            SAMPLE_UNIVERSAL_HTML,
            "https://www.tiktok.com/@rustcreator/video/7350000000000000001",
            None,
            headers,
        )
        .expect("should parse universal rehydration");

        assert_eq!(info.platform, "tiktok");
        assert_eq!(info.id, "7350000000000000001");
        assert_eq!(info.title, "Sample TikTok clip #rust");
        assert_eq!(info.uploader.as_deref(), Some("Rust Creator"));
        assert_eq!(info.duration_secs, Some(24.0));
        assert_eq!(
            info.cover_url.as_deref(),
            Some("https://p16-sign.tiktokcdn.com/cover.jpg")
        );
        // 2 bitrateInfo + 2 fallbacks (playAddr & downloadAddr)
        assert_eq!(info.formats.len(), 4);

        let best = &info.formats[0];
        assert_eq!(best.format_id, "adapt_lower_720_1");
        assert_eq!(best.width, Some(720));
        assert_eq!(best.height, Some(1280));
        assert_eq!(best.bitrate_kbps, Some(1800));
        assert_eq!(best.vcodec.as_deref(), Some("HEVC"));
        assert_eq!(best.filesize, Some(5_200_000));
        assert_eq!(
            best.headers.get("Referer").map(String::as_str),
            Some("https://www.tiktok.com/")
        );

        let second = &info.formats[1];
        assert_eq!(second.format_id, "lower_540_0");
        assert_eq!(second.vcodec.as_deref(), Some("AVC"));
        if let VodStreamKind::Progressive { url, backup_urls } = &second.kind {
            assert_eq!(url, "https://v16-webapp.tiktok.com/540.mp4");
            assert_eq!(backup_urls, &vec!["https://v19-webapp.tiktok.com/540-bak.mp4".to_string()]);
        } else {
            panic!("expected Progressive stream");
        }
    }

    #[test]
    fn parses_sigi_state_fallback() {
        let info = extract_from_html(
            SAMPLE_SIGI_HTML,
            "https://www.tiktok.com/@legacyuser/video/7350000000000000002",
            Some("7350000000000000002"),
            HashMap::new(),
        )
        .expect("should parse SIGI_STATE");

        assert_eq!(info.id, "7350000000000000002");
        assert_eq!(info.title, "Legacy SIGI video");
        assert_eq!(info.uploader.as_deref(), Some("Legacy Nick"));
        assert_eq!(info.duration_secs, Some(15.0));
        assert_eq!(info.formats.len(), 1);
        assert_eq!(info.formats[0].format_id, "tt-play");
    }

    #[tokio::test]
    async fn follows_short_link_redirect_without_leaking_cookie_to_shortlink_or_format_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut saw_cookie_on_shortlink = false;
            let mut saw_cookie_on_target = false;
            for step in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                if step == 0 {
                    if req.contains("cookie:") {
                        saw_cookie_on_shortlink = true;
                    }
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/@rustcreator/video/7350000000000000001\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else {
                    if req.contains("cookie: sessionid=abc") {
                        saw_cookie_on_target = true;
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        SAMPLE_UNIVERSAL_HTML.len(),
                        SAMPLE_UNIVERSAL_HTML
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
            }
            (saw_cookie_on_shortlink, saw_cookie_on_target)
        });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let creds = VodCredentials {
            tiktok_cookie: Some("sessionid=abc".to_string()),
            ..Default::default()
        };
        let short_url = format!("http://{addr}/ZGeShort/");
        let info = TikTokVod::new()
            .fetch_and_extract(&client, &short_url, &short_url, &creds)
            .await
            .expect("redirect fetch should succeed");

        let (saw_cookie_on_shortlink, saw_cookie_on_target) = server.await.unwrap();
        assert!(
            !saw_cookie_on_shortlink,
            "Cookie must NEVER be sent to short-link redirector"
        );
        assert!(
            saw_cookie_on_target,
            "Cookie MUST be sent to verified TikTok video page"
        );
        assert_eq!(info.id, "7350000000000000001");
        assert!(
            !info.formats[0].headers.contains_key("Cookie"),
            "User Cookie must NEVER leak into VodFormat.headers"
        );
        assert!(info.formats[0].label.starts_with("720P 清晰"));

        // Verify redirect to `/@user/live` or external host is rejected with UnsupportedUrl
        let live_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = live_listener.local_addr().unwrap();
        tokio::spawn(async move {
            for loc in [
                "https://www.tiktok.com/@rustcreator/live",
                "https://evil.example/@rustcreator/video/7350000000000000001",
            ] {
                if let Ok((mut sock, _)) = live_listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });
        let live_err = TikTokVod::new()
            .fetch_and_extract(
                &client,
                &format!("http://{live_addr}/short1/"),
                &format!("http://{live_addr}/short1/"),
                &creds,
            )
            .await
            .unwrap_err();
        assert!(matches!(live_err, VodError::UnsupportedUrl(_)));

        let evil_err = TikTokVod::new()
            .fetch_and_extract(
                &client,
                &format!("http://{live_addr}/short2/"),
                &format!("http://{live_addr}/short2/"),
                &creds,
            )
            .await
            .unwrap_err();
        assert!(matches!(evil_err, VodError::UnsupportedUrl(_)));
    }
}
