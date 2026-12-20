use super::types::*;
use async_trait::async_trait;
use regex::Regex;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, COOKIE, REFERER, USER_AGENT};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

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
        let mut req = client
            .get(fetch_url)
            .header(USER_AGENT, DEFAULT_USER_AGENT)
            .header(REFERER, TIKTOK_REFERER)
            .header(
                ACCEPT,
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9");

        let mut format_headers = HashMap::new();
        format_headers.insert("User-Agent".to_string(), DEFAULT_USER_AGENT.to_string());
        format_headers.insert("Referer".to_string(), TIKTOK_REFERER.to_string());

        if let Some(cookie) = credentials.cookie_for("tiktok") {
            req = req.header(COOKIE, cookie);
            format_headers.insert("Cookie".to_string(), cookie.to_string());
        }

        let resp = req.send().await?;
        let status = resp.status();
        let final_url = resp.url().to_string();
        if !status.is_success() {
            return Err(VodError::custom(format!("TikTok 页面请求失败: HTTP {status}")));
        }

        let html = resp.text().await?;
        let fallback_id = extract_tiktok_video_id(&final_url)
            .or_else(|| extract_tiktok_video_id(original_url));
        let webpage_url = if is_short_tiktok_url(original_url) && !final_url.is_empty() {
            final_url
        } else {
            original_url.to_string()
        };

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
        let Ok(parsed) = url::Url::parse(url) else {
            return false;
        };
        let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
            return false;
        };
        let path = parsed.path();

        if matches!(host.as_str(), "vm.tiktok.com" | "vt.tiktok.com") {
            return has_short_code(path);
        }

        if matches!(host.as_str(), "m.tiktok.com" | "tiktok.com" | "www.tiktok.com") {
            return extract_tiktok_video_id_from_path(path).is_some();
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

fn has_short_code(path: &str) -> bool {
    path.trim_matches('/')
        .split('/')
        .next()
        .is_some_and(|seg| !seg.is_empty() && seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}

fn is_short_tiktok_url(raw: &str) -> bool {
    url::Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| matches!(h.as_str(), "vm.tiktok.com" | "vt.tiktok.com"))
}

fn extract_tiktok_video_id(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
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
        .or_else(|| value_as_nonempty_string(video.get("dynamicCover")));

    let default_width = parse_u32(video.get("width"));
    let default_height = parse_u32(video.get("height"));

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

            let width = parse_u32(play_addr.get("Width")).or(default_width);
            let height = parse_u32(play_addr.get("Height")).or(default_height);
            let filesize = parse_u64(play_addr.get("DataSize")).filter(|s| *s > 0);

            let format_id = gear_name
                .clone()
                .unwrap_or_else(|| match (height, vcodec.as_deref()) {
                    (Some(h), Some(c)) => format!("tt-{h}p-{}-{}", c.to_ascii_lowercase(), idx + 1),
                    (Some(h), None) => format!("tt-{h}p-{}", idx + 1),
                    _ => format!("tt-{}", idx + 1),
                });

            let label = format_quality_label(height, None, vcodec.as_deref(), false, bitrate_kbps);
            let quality_rank = height.unwrap_or(0) * 100_000
                + bitrate_kbps.unwrap_or(0).min(99_999);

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
                kind: VodStreamKind::Progressive {
                    url: primary_url,
                    backup_urls,
                },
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
        let base_label = format_quality_label(default_height, None, None, false, None);
        let label = format!("{base_label} ({label_suffix})");
        let quality_rank = if formats.is_empty() {
            default_height.unwrap_or(0) * 100_000 + rank_bonus
        } else {
            rank_bonus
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
            kind: VodStreamKind::Progressive {
                url: primary_url,
                backup_urls,
            },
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

        assert!(!plugin.matches("https://www.tiktok.com/@user"));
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
    async fn follows_short_link_redirect_and_sends_cookie() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut saw_cookie = false;
            for step in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.to_ascii_lowercase().contains("cookie: sessionid=abc") {
                    saw_cookie = true;
                }
                if step == 0 {
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/@rustcreator/video/7350000000000000001\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        SAMPLE_UNIVERSAL_HTML.len(),
                        SAMPLE_UNIVERSAL_HTML
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
            }
            saw_cookie
        });

        let client = reqwest::Client::new();
        let creds = VodCredentials {
            tiktok_cookie: Some("sessionid=abc".to_string()),
            ..Default::default()
        };
        let short_url = format!("http://{addr}/ZGeShort/");
        let info = TikTokVod::new()
            .fetch_and_extract(&client, &short_url, &short_url, &creds)
            .await
            .expect("redirect fetch should succeed");

        let saw_cookie = server.await.unwrap();
        assert!(saw_cookie);
        assert_eq!(info.id, "7350000000000000001");
        assert_eq!(
            info.formats[0].headers.get("Cookie").map(String::as_str),
            Some("sessionid=abc")
        );
    }
}
