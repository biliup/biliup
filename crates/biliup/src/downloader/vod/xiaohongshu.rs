use super::types::*;
use async_trait::async_trait;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, COOKIE, LOCATION, REFERER, USER_AGENT};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use url::Url;

const XHS_DESKTOP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
const XHS_REFERER: &str = "https://www.xiaohongshu.com/";
const XHS_CDN_ORIGIN_PREFIX: &str = "https://sns-video-bd.xhscdn.com/";
const MAX_REDIRECT_HOPS: usize = 8;

pub struct XiaohongshuVod;
impl Default for XiaohongshuVod {
    fn default() -> Self {
        Self::new()
    }
}
impl XiaohongshuVod {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl VodPlugin for XiaohongshuVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "xiaohongshu",
            name: "Xiaohongshu",
            display_name: "小红书",
            example_urls: &[
                "https://www.xiaohongshu.com/explore/650000000000000000000000",
                "https://xhslink.com/a/abcdef",
            ],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }

    fn matches(&self, url: &str) -> bool {
        let Ok(parsed) = Url::parse(url.trim()) else {
            return false;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return false;
        }
        let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
            return false;
        };
        let path = parsed.path();
        if host == "xhslink.com" || host == "www.xhslink.com" {
            return path.trim_matches('/').split('/').any(|s| !s.is_empty());
        }
        if matches!(host.as_str(), "xiaohongshu.com" | "www.xiaohongshu.com" | "m.xiaohongshu.com") {
            return extract_note_id_from_path(path).is_some();
        }
        false
    }

    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        let parsed = Url::parse(request.url.trim())?;
        let cookie = request.credentials.cookie_for("xiaohongshu");

        let (target_url, pre_fetched_html) = if is_short_xhs_host(parsed.host_str()) {
            resolve_short_url(&request.client, &request.url, cookie).await?
        } else {
            (request.url.trim().to_string(), None)
        };

        let target_parsed = Url::parse(&target_url)?;
        let note_id = extract_note_id_from_path(target_parsed.path())
            .ok_or_else(|| VodError::UnsupportedUrl(target_url.clone()))?
            .to_string();

        let html = match pre_fetched_html {
            Some(body) if body.contains("__INITIAL_STATE__") => body,
            _ => fetch_xhs_page(&request.client, &target_url, cookie).await?,
        };
        parse_xhs_html(&html, &note_id, &target_url)
    }
}

fn is_short_xhs_host(host: Option<&str>) -> bool {
    host.is_some_and(|h| {
        let lower = h.to_ascii_lowercase();
        lower == "xhslink.com" || lower == "www.xhslink.com"
    })
}

fn extract_note_id_from_path(path: &str) -> Option<&str> {
    if let Some(id) = extract_segment_after(path, "/explore/")
        .or_else(|| extract_segment_after(path, "/discovery/item/"))
    {
        return Some(id);
    }
    if let Some(rest) = path.strip_prefix("/user/profile/") {
        let mut parts = rest.split('/').filter(|s| !s.is_empty());
        let _uid = parts.next()?;
        let note_id = parts.next()?;
        return Some(note_id);
    }
    None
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

async fn resolve_short_url(
    client: &reqwest::Client,
    start_url: &str,
    cookie: Option<&str>,
) -> VodResult<(String, Option<String>)> {
    let mut current = start_url.trim().to_string();
    for _ in 0..MAX_REDIRECT_HOPS {
        let mut req = client
            .get(&current)
            .header(USER_AGENT, XHS_DESKTOP_UA)
            .header(ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9");
        if let Some(c) = cookie {
            req = req.header(COOKIE, c);
        }
        let resp = req.send().await?;
        if resp.status().is_redirection()
            && let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
        {
            let next = Url::parse(&current)?.join(loc.trim())?;
            current = next.to_string();
            if !is_short_xhs_host(next.host_str()) {
                return Ok((current, None));
            }
            continue;
        }
        let final_url = resp.url().to_string();
        let body = if resp.status().is_success() {
            resp.text().await.ok()
        } else {
            None
        };
        return Ok((final_url, body));
    }
    Err(VodError::custom("小红书短链接重定向次数过多"))
}

async fn fetch_xhs_page(
    client: &reqwest::Client,
    url: &str,
    cookie: Option<&str>,
) -> VodResult<String> {
    let mut req = client
        .get(url)
        .header(USER_AGENT, XHS_DESKTOP_UA)
        .header(REFERER, XHS_REFERER)
        .header(
            ACCEPT,
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header(ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9");
    if let Some(c) = cookie {
        req = req.header(COOKIE, c);
    }
    let resp = req.send().await?;
    if !resp.status().is_success() {
        return Err(VodError::custom(format!(
            "获取小红书页面失败: HTTP {}",
            resp.status()
        )));
    }
    Ok(resp.text().await?)
}

fn default_xhs_headers() -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("Referer".to_string(), XHS_REFERER.to_string());
    headers.insert("User-Agent".to_string(), XHS_DESKTOP_UA.to_string());
    headers
}

fn parse_xhs_html(html: &str, note_id: &str, webpage_url: &str) -> VodResult<VodInfo> {
    let raw_json = extract_js_assigned_json(html, "window.__INITIAL_STATE__")
        .or_else(|| extract_js_assigned_json(html, "__INITIAL_STATE__"))
        .ok_or_else(|| {
            VodError::custom("未能从小红书页面中解析出 __INITIAL_STATE__，可能需要登录 Cookie")
        })?;
    let sanitized = sanitize_js_undefined(raw_json);
    let state: Value = serde_json::from_str(&sanitized)
        .map_err(|e| VodError::custom(format!("解析小红书状态 JSON 失败: {e}")))?;

    let detail_map = state
        .pointer("/note/noteDetailMap")
        .and_then(Value::as_object)
        .ok_or_else(|| VodError::custom("小红书页面缺少 noteDetailMap"))?;

    let note = detail_map
        .get(note_id)
        .and_then(|entry| entry.get("note"))
        .filter(|n| n.is_object() && n.as_object().is_some_and(|m| !m.is_empty()))
        .or_else(|| {
            detail_map
                .values()
                .filter_map(|entry| entry.get("note"))
                .find(|n| n.is_object() && n.get("video").is_some())
        })
        .ok_or_else(|| {
            VodError::LoginRequired(format!("未能获取小红书笔记 {note_id} 详情"))
        })?;

    let id = note
        .get("noteId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(note_id)
        .to_string();

    let raw_title = note
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_desc = note
        .get("desc")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let title = raw_title
        .or(raw_desc)
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("xiaohongshu_{id}"));
    let description = raw_desc.map(ToString::to_string);

    let uploader = note
        .pointer("/user/nickname")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let cover_url = note
        .get("imageList")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|img| {
            img.get("urlDefault")
                .or_else(|| img.get("url"))
                .or_else(|| img.get("urlPre"))
                .and_then(Value::as_str)
        })
        .map(normalize_url)
        .filter(|s| !s.is_empty());

    let video = note
        .get("video")
        .ok_or_else(|| VodError::custom("该小红书笔记不包含视频内容"))?;

    let duration_secs = video
        .pointer("/capa/duration")
        .and_then(Value::as_f64)
        .or_else(|| video.pointer("/media/video/duration").and_then(Value::as_f64))
        .filter(|&d| d > 0.0);

    let headers = default_xhs_headers();
    let mut formats = Vec::new();
    let mut seen_ids = HashSet::new();

    if let Some(stream_obj) = video.pointer("/media/stream").and_then(Value::as_object) {
        for (codec_key, default_codec) in [("h264", "AVC"), ("h265", "HEVC"), ("av1", "AV1")] {
            let Some(streams) = stream_obj.get(codec_key).and_then(Value::as_array) else {
                continue;
            };
            for (idx, s) in streams.iter().enumerate() {
                let Some(master_raw) = s
                    .get("masterUrl")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                else {
                    continue;
                };
                let master_url = normalize_url(master_raw);
                let mut seen_urls = HashSet::new();
                seen_urls.insert(master_url.clone());
                let mut backup_urls = Vec::new();
                if let Some(backups) = s.get("backupUrls").and_then(Value::as_array) {
                    for b in backups {
                        if let Some(raw) = b.as_str().map(str::trim).filter(|u| !u.is_empty()) {
                            let norm = normalize_url(raw);
                            if seen_urls.insert(norm.clone()) {
                                backup_urls.push(norm);
                            }
                        }
                    }
                }

                let width = s
                    .get("width")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32)
                    .filter(|&v| v > 0);
                let height = s
                    .get("height")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32)
                    .filter(|&v| v > 0);
                let fps = s
                    .get("fps")
                    .and_then(Value::as_f64)
                    .map(|v| v as f32)
                    .filter(|&v| v > 0.0);
                let bitrate_kbps = s
                    .get("videoBitrate")
                    .and_then(Value::as_u64)
                    .map(|b| if b >= 10_000 { (b / 1000) as u32 } else { b as u32 })
                    .filter(|&v| v > 0);
                let filesize = s
                    .get("size")
                    .and_then(Value::as_u64)
                    .filter(|&v| v > 0);
                let vcodec = s
                    .get("videoCodec")
                    .and_then(Value::as_str)
                    .filter(|v| !v.trim().is_empty())
                    .map(normalize_codec)
                    .unwrap_or_else(|| default_codec.to_string());
                let quality_type = s
                    .get("qualityType")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|q| !q.is_empty());

                let base_id = match (quality_type, height) {
                    (Some(qt), _) => format!("{codec_key}-{}", qt.to_ascii_lowercase()),
                    (None, Some(h)) => format!("{codec_key}-{h}p"),
                    (None, None) => format!("{codec_key}-{idx}"),
                };
                let mut format_id = base_id.clone();
                if !seen_ids.insert(format_id.clone()) {
                    format_id = format!("{base_id}-{idx}");
                    seen_ids.insert(format_id.clone());
                }

                let label = format_quality_label(height, fps, Some(&vcodec), false, bitrate_kbps);
                let quality_rank = height.unwrap_or(0) * 1000
                    + fps.map(|f| (f.round() as u32).min(120)).unwrap_or(0)
                    + bitrate_kbps.unwrap_or(0).min(800);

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
                    kind: VodStreamKind::Progressive {
                        url: master_url,
                        backup_urls,
                    },
                    headers: headers.clone(),
                    requires_login: false,
                    audio_only: false,
                });
            }
        }
    }

    if formats.is_empty()
        && let Some(origin_key) = video
            .pointer("/consumer/originVideoKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let origin_url = format!("{XHS_CDN_ORIGIN_PREFIX}{}", origin_key.trim_start_matches('/'));
        formats.push(VodFormat {
            format_id: "origin".to_string(),
            label: "原画".to_string(),
            quality_rank: 1000,
            width: None,
            height: None,
            fps: None,
            vcodec: Some("AVC".to_string()),
            acodec: Some("AAC".to_string()),
            bitrate_kbps: None,
            filesize: None,
            ext: "mp4".to_string(),
            kind: VodStreamKind::Progressive {
                url: origin_url,
                backup_urls: Vec::new(),
            },
            headers,
            requires_login: false,
            audio_only: false,
        });
    }

    if formats.is_empty() {
        return Err(VodError::FormatNotFound("未解析到小红书视频播放地址".into()));
    }

    sort_formats(&mut formats);

    Ok(VodInfo {
        platform: "xiaohongshu".to_string(),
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

/// Replaces JS `undefined` tokens outside JSON strings with `null`.
fn sanitize_js_undefined(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let token: Vec<char> = "undefined".chars().collect();

    while i < chars.len() {
        let ch = chars[i];
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if i + token.len() <= chars.len() && chars[i..i + token.len()] == token[..] {
            let prev_ok = i == 0 || !is_ident_char(chars[i - 1]);
            let next_ok = i + token.len() == chars.len() || !is_ident_char(chars[i + token.len()]);
            if prev_ok && next_ok {
                out.push_str("null");
                i += token.len();
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::response::Redirect;
    use axum::routing::get;

    #[test]
    fn matches_supported_xhs_urls() {
        let plugin = XiaohongshuVod::new();
        assert!(plugin.matches("https://www.xiaohongshu.com/explore/650000000000000000000000"));
        assert!(plugin.matches("https://www.xiaohongshu.com/discovery/item/650000000000000000000001"));
        assert!(plugin.matches(
            "https://www.xiaohongshu.com/user/profile/5f0000000000000000000000/650000000000000000000002"
        ));
        assert!(plugin.matches("https://xhslink.com/a/abc123"));
        assert!(plugin.matches("http://xhslink.com/xyz"));

        assert!(!plugin.matches("https://www.xiaohongshu.com/"));
        assert!(!plugin.matches("https://www.xiaohongshu.com/user/profile/onlyuid"));
        assert!(!plugin.matches("https://example.com/explore/123"));
    }

    #[test]
    fn sanitize_undefined_preserves_strings() {
        let raw = r#"{"a":undefined,"b":"value undefined here","c":[undefined,1],"d":myundefined}"#;
        let out = sanitize_js_undefined(raw);
        assert_eq!(
            out,
            r#"{"a":null,"b":"value undefined here","c":[null,1],"d":myundefined}"#
        );
    }

    #[test]
    fn extracts_multi_codec_streams_from_initial_state() {
        let html = r#"
        <script>
        window.__INITIAL_STATE__ = {
            "user": { "current": undefined },
            "note": {
                "noteDetailMap": {
                    "65abc": {
                        "note": {
                            "noteId": "65abc",
                            "title": "小红书测试笔记 undefined 字面保留",
                            "desc": "这是简介",
                            "user": { "nickname": "小红书博主" },
                            "imageList": [{ "urlDefault": "//sns-img-bd.xhscdn.com/cover.jpg" }],
                            "video": {
                                "capa": { "duration": 34.5 },
                                "media": {
                                    "stream": {
                                        "h264": [{
                                            "masterUrl": "https://sns-video-bd.xhscdn.com/h264-720.mp4",
                                            "backupUrls": ["https://sns-video-hw.xhscdn.com/h264-720.mp4"],
                                            "width": 720,
                                            "height": 1280,
                                            "fps": 30,
                                            "videoBitrate": 1600000,
                                            "size": 5200000,
                                            "qualityType": "HD"
                                        }],
                                        "h265": [{
                                            "masterUrl": "https://sns-video-bd.xhscdn.com/h265-1080.mp4",
                                            "backupUrls": ["https://sns-video-hw.xhscdn.com/h265-1080.mp4"],
                                            "width": 1080,
                                            "height": 1920,
                                            "fps": 60,
                                            "videoBitrate": 3200000,
                                            "size": 7800000,
                                            "qualityType": "FHD"
                                        }],
                                        "av1": [{
                                            "masterUrl": "https://sns-video-bd.xhscdn.com/av1-1080.mp4",
                                            "backupUrls": [],
                                            "width": 1080,
                                            "height": 1920,
                                            "fps": 30,
                                            "videoBitrate": 2100000,
                                            "size": 4500000,
                                            "qualityType": "FHD"
                                        }]
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };
        </script>
        "#;

        let info = parse_xhs_html(
            html,
            "65abc",
            "https://www.xiaohongshu.com/explore/65abc",
        )
        .unwrap();

        assert_eq!(info.platform, "xiaohongshu");
        assert_eq!(info.id, "65abc");
        assert_eq!(info.title, "小红书测试笔记 undefined 字面保留");
        assert_eq!(info.description.as_deref(), Some("这是简介"));
        assert_eq!(info.uploader.as_deref(), Some("小红书博主"));
        assert_eq!(info.duration_secs, Some(34.5));
        assert_eq!(
            info.cover_url.as_deref(),
            Some("https://sns-img-bd.xhscdn.com/cover.jpg")
        );
        assert_eq!(info.formats.len(), 3);
        assert_eq!(info.formats[0].height, Some(1920));
        assert_eq!(info.formats[0].vcodec.as_deref(), Some("HEVC"));
        assert_eq!(info.formats[0].bitrate_kbps, Some(3200));
        assert_eq!(info.formats[0].filesize, Some(7800000));
        assert_eq!(
            info.formats[0].headers.get("Referer").map(String::as_str),
            Some("https://www.xiaohongshu.com/")
        );
    }

    #[test]
    fn falls_back_to_origin_video_key_and_desc_title() {
        let html = r#"
        <script>
        window.__INITIAL_STATE__ = {
            "note": {
                "noteDetailMap": {
                    "65orig": {
                        "note": {
                            "noteId": "65orig",
                            "title": "",
                            "desc": "无标题笔记简介",
                            "video": {
                                "capa": { "duration": 12 },
                                "media": { "stream": {} },
                                "consumer": { "originVideoKey": "spectrum/1040g0k0.mp4" }
                            }
                        }
                    }
                }
            }
        };
        </script>
        "#;

        let info = parse_xhs_html(
            html,
            "65orig",
            "https://www.xiaohongshu.com/explore/65orig",
        )
        .unwrap();
        assert_eq!(info.title, "无标题笔记简介");
        assert_eq!(info.formats.len(), 1);
        match &info.formats[0].kind {
            VodStreamKind::Progressive { url, .. } => {
                assert_eq!(url, "https://sns-video-bd.xhscdn.com/spectrum/1040g0k0.mp4");
            }
            _ => panic!("expected progressive format"),
        }
    }

    #[tokio::test]
    async fn short_link_redirect_resolves_note() {
        let app = Router::new().route(
            "/a/short",
            get(|| async {
                Redirect::temporary(
                    "https://www.xiaohongshu.com/explore/650000000000000000000099?xsec_token=tok",
                )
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

        let (resolved, _) = resolve_short_url(&client, &format!("http://{addr}/a/short"), None)
            .await
            .unwrap();
        let parsed = Url::parse(&resolved).unwrap();
        assert_eq!(
            extract_note_id_from_path(parsed.path()),
            Some("650000000000000000000099")
        );
    }
}
