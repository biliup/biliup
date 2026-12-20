use super::types::*;
use async_trait::async_trait;
use regex::Regex;
use reqwest::header::{ACCEPT, CONTENT_TYPE, COOKIE, ORIGIN, REFERER, USER_AGENT};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use url::Url;

const WEIBO_DESKTOP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
const WEIBO_MOBILE_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_4 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Mobile/15E148 Safari/604.1";
const WEIBO_REFERER: &str = "https://weibo.com/";

static HTML_TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
static RESOLUTION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d{3,4})\s*[pP]").unwrap());

pub struct WeiboVod;
impl Default for WeiboVod {
    fn default() -> Self {
        Self::new()
    }
}
impl WeiboVod {
    pub fn new() -> Self {
        Self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WeiboTarget {
    TvShow { oid: String },
    Status { id: String },
}

#[async_trait]
impl VodPlugin for WeiboVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "weibo",
            name: "Weibo",
            display_name: "微博",
            example_urls: &[
                "https://weibo.com/tv/show/1034:4900000000000000",
                "https://video.weibo.com/show?fid=1034:4900000000000000",
                "https://m.weibo.cn/status/4900000000000000",
            ],
            supports_quality_selection: true,
            supports_multi_page: false,
        }
    }

    fn matches(&self, url: &str) -> bool {
        validate_vod_url(url).is_ok() && parse_weibo_target(url).is_some()
    }

    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        validate_vod_url(&request.url)?;
        let target = parse_weibo_target(&request.url)
            .ok_or_else(|| VodError::UnsupportedUrl(request.url.clone()))?;
        let cookie = request.credentials.cookie_for("weibo");

        match target {
            WeiboTarget::TvShow { oid } => {
                let json = fetch_tv_playinfo(
                    &request.client,
                    "https://weibo.com",
                    &oid,
                    cookie,
                )
                .await?;
                parse_tv_playinfo_json(&json, &oid, &request.url)
            }
            WeiboTarget::Status { id } => {
                let json = fetch_mobile_status(
                    &request.client,
                    "https://m.weibo.cn",
                    &id,
                    cookie,
                )
                .await?;
                match parse_mobile_status_json(&json, &id, &request.url) {
                    Ok(info) => Ok(info),
                    Err(err @ VodError::UnsupportedUrl(_)) => Err(err),
                    Err(err) => {
                        if let Some(oid) = extract_object_id_from_status(&json) {
                            let tv_json = fetch_tv_playinfo(
                                &request.client,
                                "https://weibo.com",
                                &oid,
                                cookie,
                            )
                            .await?;
                            parse_tv_playinfo_json(&tv_json, &oid, &request.url)
                        } else {
                            Err(err)
                        }
                    }
                }
            }
        }
    }
}

fn is_valid_weibo_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn is_valid_weibo_oid(oid: &str) -> bool {
    !oid.is_empty()
        && oid.len() <= 96
        && oid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'))
}

fn parse_weibo_target(raw_url: &str) -> Option<WeiboTarget> {
    if validate_vod_url(raw_url).is_err() {
        return None;
    }
    let parsed = Url::parse(raw_url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let path = parsed.path();

    if matches!(host.as_str(), "video.weibo.com" | "h5.video.weibo.com") {
        if let Some(rest) = path.strip_prefix("/show/") {
            let oid = rest.split('/').next()?.trim();
            if is_valid_weibo_oid(oid) {
                return Some(WeiboTarget::TvShow {
                    oid: oid.to_string(),
                });
            }
            return None;
        }
        if path == "/show" {
            let oid = parsed
                .query_pairs()
                .find(|(k, v)| k == "fid" && !v.trim().is_empty())
                .map(|(_, v)| v.trim().to_string())?;
            if is_valid_weibo_oid(&oid) {
                return Some(WeiboTarget::TvShow { oid });
            }
            return None;
        }
    }

    if matches!(host.as_str(), "weibo.com" | "www.weibo.com") {
        if let Some(rest) = path.strip_prefix("/tv/show/") {
            let oid = rest.split('/').next()?.trim();
            if is_valid_weibo_oid(oid) {
                return Some(WeiboTarget::TvShow {
                    oid: oid.to_string(),
                });
            }
            return None;
        }
        let segments: Vec<&str> = path
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if segments.len() == 2 {
            let first = segments[0];
            let second = segments[1];
            let reserved = matches!(
                first.to_ascii_lowercase().as_str(),
                "tv" | "u" | "p" | "n" | "ttarticle" | "login" | "newlogin" | "mygroups" | "home" | "hot" | "search" | "ajax"
            );
            let valid_uid = first.chars().all(|c| c.is_ascii_digit()) || first == "detail";
            let valid_bid = is_valid_weibo_id(second);
            if !reserved && valid_uid && valid_bid {
                return Some(WeiboTarget::Status {
                    id: second.to_string(),
                });
            }
        }
    }

    if host == "m.weibo.cn"
        && let Some(rest) = path
            .strip_prefix("/status/")
            .or_else(|| path.strip_prefix("/detail/"))
    {
        let id = rest.split('/').next()?.trim();
        if is_valid_weibo_id(id) {
            return Some(WeiboTarget::Status { id: id.to_string() });
        }
    }

    None
}

async fn fetch_tv_playinfo(
    client: &reqwest::Client,
    base_url: &str,
    oid: &str,
    cookie: Option<&str>,
) -> VodResult<Value> {
    if !is_valid_weibo_oid(oid) {
        return Err(VodError::UnsupportedUrl(oid.to_string()));
    }
    let base_trimmed = base_url.trim_end_matches('/');
    let mut endpoint = Url::parse(&format!("{base_trimmed}/tv/api/component"))?;
    endpoint
        .query_pairs_mut()
        .append_pair("page", &format!("/tv/show/{oid}"));

    let payload = serde_json::json!({
        "Component_Play_Playinfo": { "oid": oid }
    });
    let form_body = serde_urlencoded::to_string([("data", payload.to_string())])
        .map_err(|e| VodError::custom(format!("构造微博请求参数失败: {e}")))?;

    let mut req = client
        .post(endpoint)
        .header(USER_AGENT, WEIBO_DESKTOP_UA)
        .header(REFERER, format!("{base_trimmed}/tv/show/{oid}"))
        .header(ORIGIN, base_trimmed)
        .header(ACCEPT, "application/json, text/plain, */*")
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("X-Requested-With", "XMLHttpRequest")
        .body(form_body);
    if let Some(c) = cookie {
        req = req.header(COOKIE, c);
    }
    let resp = req.send().await?;
    if !resp.status().is_success() {
        return Err(VodError::custom(format!(
            "获取微博视频接口失败: HTTP {}",
            resp.status()
        )));
    }
    read_json_bounded(resp, MAX_VOD_RESPONSE_BYTES).await
}

async fn fetch_mobile_status(
    client: &reqwest::Client,
    base_url: &str,
    id: &str,
    cookie: Option<&str>,
) -> VodResult<Value> {
    if !is_valid_weibo_id(id) {
        return Err(VodError::UnsupportedUrl(id.to_string()));
    }
    let base_trimmed = base_url.trim_end_matches('/');
    let mut endpoint = Url::parse(&format!("{base_trimmed}/statuses/show"))?;
    endpoint.query_pairs_mut().append_pair("id", id);

    let mut req = client
        .get(endpoint)
        .header(USER_AGENT, WEIBO_MOBILE_UA)
        .header(REFERER, format!("{base_trimmed}/detail/{id}"))
        .header(ACCEPT, "application/json, text/plain, */*")
        .header("MWeibo-Pwa", "1")
        .header("X-Requested-With", "XMLHttpRequest");
    if let Some(c) = cookie {
        req = req.header(COOKIE, c);
    }
    let resp = req.send().await?;
    if !resp.status().is_success() {
        return Err(VodError::custom(format!(
            "获取微博详情接口失败: HTTP {}",
            resp.status()
        )));
    }
    read_json_bounded(resp, MAX_VOD_RESPONSE_BYTES).await
}

fn default_weibo_headers() -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("Referer".to_string(), WEIBO_REFERER.to_string());
    headers.insert("User-Agent".to_string(), WEIBO_DESKTOP_UA.to_string());
    headers
}

fn normalize_weibo_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_string()
    }
}

fn parse_tv_playinfo_json(json: &Value, fallback_oid: &str, webpage_url: &str) -> VodResult<VodInfo> {
    validate_vod_url(webpage_url)?;
    let playinfo = json
        .pointer("/data/Component_Play_Playinfo")
        .filter(|v| v.is_object())
        .ok_or_else(|| {
            let msg = json
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("未返回 Component_Play_Playinfo");
            if msg.contains("登录") || json.get("ok").and_then(Value::as_i64) == Some(-100) {
                VodError::LoginRequired(format!("微博视频 {fallback_oid}: {msg}"))
            } else {
                VodError::custom(format!("解析微博视频失败: {msg}"))
            }
        })?;

    let id = playinfo
        .get("oid")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback_oid)
        .to_string();

    let title = playinfo
        .get("title")
        .or_else(|| playinfo.get("text"))
        .and_then(Value::as_str)
        .map(strip_html_tags)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("weibo_{id}"));

    let uploader = playinfo
        .get("author")
        .and_then(Value::as_str)
        .or_else(|| playinfo.pointer("/user/screen_name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let duration_secs = parse_duration_secs(playinfo.get("duration"));

    let cover_url = playinfo
        .get("cover_image")
        .and_then(Value::as_str)
        .map(normalize_weibo_url)
        .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok());

    let headers = default_weibo_headers();
    let mut formats = Vec::new();

    if let Some(urls_map) = playinfo.get("urls").and_then(Value::as_object) {
        extract_urls_map(urls_map, &headers, &mut formats);
    }
    if let Some(playback_list) = playinfo
        .get("playback_list")
        .or_else(|| playinfo.pointer("/media_info/playback_list"))
        .and_then(Value::as_array)
    {
        extract_playback_list(playback_list, &headers, &mut formats);
    }

    if formats.is_empty() {
        return Err(VodError::FormatNotFound("未解析到微博视频播放地址".into()));
    }

    dedup_and_sort_formats(&mut formats);

    Ok(VodInfo {
        platform: "weibo".to_string(),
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

fn is_live_page_info(page_info: &Value) -> bool {
    page_info
        .get("object_type")
        .or_else(|| page_info.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("live"))
}

fn parse_mobile_status_json(json: &Value, fallback_id: &str, webpage_url: &str) -> VodResult<VodInfo> {
    validate_vod_url(webpage_url)?;
    let data = json
        .get("data")
        .filter(|v| v.is_object())
        .ok_or_else(|| {
            if json.get("ok").and_then(Value::as_i64) == Some(-100) {
                VodError::LoginRequired(format!("微博状态 {fallback_id} 需要登录"))
            } else {
                VodError::custom("微博详情接口未返回 data 字段")
            }
        })?;

    if data.get("page_info").is_some_and(is_live_page_info)
        || data
            .pointer("/retweeted_status/page_info")
            .is_some_and(is_live_page_info)
    {
        return Err(VodError::UnsupportedUrl(
            "该微博为直播内容，请使用直播录制功能".into(),
        ));
    }

    let (owner_data, page_info) = if let Some(pi) = data.get("page_info").filter(|v| has_video_info(v)) {
        (data, pi)
    } else if let Some(retweet) = data.get("retweeted_status")
        && let Some(pi) = retweet.get("page_info").filter(|v| has_video_info(v))
    {
        (retweet, pi)
    } else {
        return Err(VodError::custom("该微博不包含视频信息"));
    };

    let id = data
        .get("idstr")
        .or_else(|| data.get("id"))
        .and_then(|v| match v {
            Value::String(s) => Some(s.trim().to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_id.to_string());

    let raw_text = owner_data
        .get("text")
        .and_then(Value::as_str)
        .map(strip_html_tags)
        .filter(|s| !s.is_empty());

    let title = page_info
        .get("page_title")
        .or_else(|| page_info.pointer("/media_info/next_title"))
        .or_else(|| page_info.get("content2"))
        .and_then(Value::as_str)
        .map(strip_html_tags)
        .filter(|s| !s.is_empty())
        .or_else(|| raw_text.clone())
        .unwrap_or_else(|| format!("weibo_{id}"));

    let uploader = owner_data
        .pointer("/user/screen_name")
        .or_else(|| data.pointer("/user/screen_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let duration_secs = parse_duration_secs(page_info.pointer("/media_info/duration"))
        .or_else(|| parse_duration_secs(page_info.get("duration")));

    let cover_url = page_info
        .pointer("/page_pic/url")
        .or_else(|| page_info.get("page_pic"))
        .and_then(Value::as_str)
        .map(normalize_weibo_url)
        .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok());

    let headers = default_weibo_headers();
    let mut formats = Vec::new();

    if let Some(urls_map) = page_info.get("urls").and_then(Value::as_object) {
        extract_urls_map(urls_map, &headers, &mut formats);
    }
    if let Some(media_info) = page_info.get("media_info") {
        if let Some(playback_list) = media_info.get("playback_list").and_then(Value::as_array) {
            extract_playback_list(playback_list, &headers, &mut formats);
        }
        for (key, label, height) in [
            ("mp4_1080p_mp4", "超清 1080P", Some(1080)),
            ("mp4_720p_mp4", "高清 720P", Some(720)),
            ("mp4_hd_mp4", "高清", Some(720)),
            ("stream_url_hd", "高清", Some(720)),
            ("mp4_sd_mp4", "标清 480P", Some(480)),
            ("mp4_ld_mp4", "流畅 360P", Some(360)),
            ("stream_url", "默认画质", None),
        ] {
            if let Some(raw) = media_info
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let url = normalize_weibo_url(raw);
                if validate_vod_url(&url).is_ok() {
                    formats.push(build_format(
                        key.to_string(),
                        label.to_string(),
                        url,
                        None,
                        height,
                        None,
                        None,
                        None,
                        None,
                        &headers,
                    ));
                }
            }
        }
    }

    if formats.is_empty() {
        return Err(VodError::FormatNotFound("未解析到微博视频播放地址".into()));
    }

    dedup_and_sort_formats(&mut formats);

    Ok(VodInfo {
        platform: "weibo".to_string(),
        id,
        title,
        uploader,
        duration_secs,
        cover_url,
        webpage_url: webpage_url.to_string(),
        description: raw_text,
        current_page: None,
        pages: Vec::new(),
        formats,
    })
}

fn has_video_info(page_info: &Value) -> bool {
    page_info.get("urls").and_then(Value::as_object).is_some_and(|m| !m.is_empty())
        || page_info
            .pointer("/media_info/playback_list")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || page_info.pointer("/media_info/stream_url_hd").and_then(Value::as_str).is_some()
        || page_info.pointer("/media_info/stream_url").and_then(Value::as_str).is_some()
        || page_info.pointer("/media_info/mp4_720p_mp4").and_then(Value::as_str).is_some()
}

fn extract_object_id_from_status(json: &Value) -> Option<String> {
    json.pointer("/data/page_info/object_id")
        .or_else(|| json.pointer("/data/retweeted_status/page_info/object_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_valid_weibo_oid(s))
        .map(ToString::to_string)
}

fn extract_urls_map(
    urls_map: &serde_json::Map<String, Value>,
    headers: &HashMap<String, String>,
    formats: &mut Vec<VodFormat>,
) {
    for (key, val) in urls_map {
        let Some(raw) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let url = normalize_weibo_url(raw);
        if validate_vod_url(&url).is_err() {
            continue;
        }
        let height = infer_height_from_label(key);
        let format_id = match height {
            Some(h) => format!("weibo-{h}p"),
            None => sanitize_format_id(key),
        };
        let label = format_weibo_key_label(key);
        formats.push(build_format(
            format_id,
            label,
            url,
            None,
            height,
            None,
            None,
            None,
            None,
            headers,
        ));
    }
}

fn extract_playback_list(
    list: &[Value],
    headers: &HashMap<String, String>,
    formats: &mut Vec<VodFormat>,
) {
    for (idx, item) in list.iter().enumerate() {
        let play_info = item.get("play_info").unwrap_or(item);
        let Some(raw) = play_info
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let url = normalize_weibo_url(raw);
        if validate_vod_url(&url).is_err() {
            continue;
        }
        let width = play_info
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0);
        let height = play_info
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .or_else(|| {
                play_info
                    .get("quality_desc")
                    .or_else(|| play_info.get("quality_label"))
                    .and_then(Value::as_str)
                    .and_then(infer_height_from_label)
            });
        let eff_h = effective_height(width, height);
        let bitrate_kbps = play_info
            .get("bitrate")
            .and_then(Value::as_u64)
            .map(|b| {
                let kb = if b >= 50_000 { b / 1000 } else { b };
                u32::try_from(kb).unwrap_or(u32::MAX)
            })
            .filter(|&v| v > 0);
        let filesize = play_info
            .get("size")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0);
        let vcodec = play_info
            .get("video_codec")
            .or_else(|| play_info.get("codecs"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_codec);
        let label = play_info
            .get("quality_desc")
            .or_else(|| play_info.get("quality_label"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format_quality_label(eff_h, None, vcodec.as_deref(), false, bitrate_kbps));
        let format_id = match eff_h {
            Some(h) => format!("pb-{h}p-{idx}"),
            None => format!("pb-{idx}"),
        };

        formats.push(build_format(
            format_id,
            label,
            url,
            width,
            height,
            None,
            vcodec,
            bitrate_kbps,
            filesize,
            headers,
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn build_format(
    format_id: String,
    label: String,
    url: String,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<f32>,
    vcodec: Option<String>,
    bitrate_kbps: Option<u32>,
    filesize: Option<u64>,
    headers: &HashMap<String, String>,
) -> VodFormat {
    let is_hls = is_hls_m3u8_url(&url);
    let kind = if is_hls {
        VodStreamKind::Hls {
            manifest_url: url,
            audio_manifest_url: None,
        }
    } else {
        VodStreamKind::Progressive {
            url,
            backup_urls: Vec::new(),
        }
    };
    let eff_h = effective_height(width, height);
    let resolved_vcodec = vcodec.or_else(|| Some("AVC".to_string()));
    let quality_rank = eff_h
        .unwrap_or(0)
        .saturating_mul(1000)
        .saturating_add(bitrate_kbps.unwrap_or(0).min(800))
        .saturating_add(video_codec_rank_bonus(resolved_vcodec.as_deref()));

    VodFormat {
        format_id,
        label,
        quality_rank,
        width,
        height,
        fps,
        vcodec: resolved_vcodec,
        acodec: Some("AAC".to_string()),
        bitrate_kbps,
        filesize,
        ext: "mp4".to_string(),
        kind,
        headers: headers.clone(),
        requires_login: false,
        audio_only: false,
    }
}

fn infer_height_from_label(label: &str) -> Option<u32> {
    let lower = label.to_ascii_lowercase();
    if lower.contains("4k") || lower.contains("2160") {
        return Some(2160);
    }
    if lower.contains("2k") || lower.contains("1440") {
        return Some(1440);
    }
    if let Some(caps) = RESOLUTION_RE.captures(label)
        && let Ok(h) = caps[1].parse::<u32>()
    {
        return Some(h);
    }
    if label.contains("超清") {
        Some(1080)
    } else if label.contains("高清") || lower.contains("hd") {
        Some(720)
    } else if label.contains("标清") || lower.contains("sd") {
        Some(480)
    } else if label.contains("流畅") || lower.contains("ld") {
        Some(360)
    } else {
        None
    }
}

fn format_weibo_key_label(key: &str) -> String {
    match key.to_ascii_lowercase().as_str() {
        "mp4_1080p_mp4" => "超清 1080P".to_string(),
        "mp4_720p_mp4" => "高清 720P".to_string(),
        "mp4_hd_mp4" => "高清".to_string(),
        "mp4_sd_mp4" => "标清 480P".to_string(),
        "mp4_ld_mp4" => "流畅 360P".to_string(),
        _ => key.trim().to_string(),
    }
}

fn sanitize_format_id(key: &str) -> String {
    let id: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = id.trim_matches('-');
    if trimmed.is_empty() {
        "weibo-default".to_string()
    } else {
        trimmed.to_string()
    }
}

fn parse_duration_secs(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Number(n) => n.as_f64().filter(|&d| d > 0.0),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|&d| d > 0.0),
        _ => None,
    }
}

fn strip_html_tags(raw: &str) -> String {
    HTML_TAG_RE
        .replace_all(raw, "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::Json;
    use axum::routing::{get, post};

    #[test]
    fn matches_supported_weibo_urls() {
        let plugin = WeiboVod::new();
        assert!(plugin.matches("https://weibo.com/tv/show/1034:4900000000000000"));
        assert!(plugin.matches("https://video.weibo.com/show?fid=1034:4900000000000000"));
        assert!(plugin.matches("https://weibo.com/1234567890/NabcDEF12"));
        assert!(plugin.matches("https://m.weibo.cn/status/4900000000000000"));
        assert!(plugin.matches("https://m.weibo.cn/detail/4900000000000000"));

        assert!(!plugin.matches("https://weibo.com/"));
        assert!(!plugin.matches("https://weibo.com/u/1234567890"));
        assert!(!plugin.matches("https://video.weibo.com/show"));
        assert!(!plugin.matches("https://example.com/tv/show/1034:1"));
    }

    #[test]
    fn normalizes_protocol_relative_urls() {
        assert_eq!(
            normalize_weibo_url("//f.video.weibocdn.com/abc.mp4?Expires=1"),
            "https://f.video.weibocdn.com/abc.mp4?Expires=1"
        );
        assert_eq!(
            normalize_weibo_url("https://f.video.weibocdn.com/abc.mp4"),
            "https://f.video.weibocdn.com/abc.mp4"
        );
    }

    #[test]
    fn extracts_tv_playinfo_multi_quality() {
        let json = serde_json::json!({
            "ok": 1,
            "data": {
                "Component_Play_Playinfo": {
                    "oid": "1034:4900000000000000",
                    "title": "微博测试视频",
                    "author": "微博大V",
                    "duration": 125.5,
                    "cover_image": "//wx1.sinaimg.cn/large/cover.jpg",
                    "urls": {
                        "流畅 360P": "//f.video.weibocdn.com/360p.mp4",
                        "标清 480P": "//f.video.weibocdn.com/480p.mp4",
                        "高清 720P": "//f.video.weibocdn.com/720p.mp4",
                        "超清 1080P": "//f.video.weibocdn.com/1080p.mp4"
                    }
                }
            }
        });

        let info = parse_tv_playinfo_json(
            &json,
            "1034:4900000000000000",
            "https://weibo.com/tv/show/1034:4900000000000000",
        )
        .unwrap();

        assert_eq!(info.platform, "weibo");
        assert_eq!(info.id, "1034:4900000000000000");
        assert_eq!(info.title, "微博测试视频");
        assert_eq!(info.uploader.as_deref(), Some("微博大V"));
        assert_eq!(info.duration_secs, Some(125.5));
        assert_eq!(
            info.cover_url.as_deref(),
            Some("https://wx1.sinaimg.cn/large/cover.jpg")
        );
        assert_eq!(info.formats.len(), 4);
        assert_eq!(info.formats[0].height, Some(1080));
        assert_eq!(info.formats[0].label, "超清 1080P");
        assert_eq!(
            info.formats[0].headers.get("Referer").map(String::as_str),
            Some("https://weibo.com/")
        );
        match &info.formats[0].kind {
            VodStreamKind::Progressive { url, .. } => {
                assert_eq!(url, "https://f.video.weibocdn.com/1080p.mp4");
            }
            _ => panic!("expected progressive format"),
        }
        assert_eq!(info.formats[3].height, Some(360));
    }

    #[test]
    fn extracts_mobile_status_with_playback_list_and_stream_urls() {
        let json = serde_json::json!({
            "ok": 1,
            "data": {
                "idstr": "4900000000000001",
                "text": "微博正文 <a href='#'>#话题#</a>",
                "user": { "screen_name": "博主昵称" },
                "page_info": {
                    "page_title": "状态视频标题",
                    "page_pic": { "url": "//wx2.sinaimg.cn/pic.jpg" },
                    "media_info": {
                        "duration": 60,
                        "stream_url_hd": "//f.video.weibocdn.com/hd.mp4",
                        "stream_url": "//f.video.weibocdn.com/sd.mp4",
                        "playback_list": [
                            {
                                "play_info": {
                                    "url": "//f.video.weibocdn.com/1080_pb.mp4",
                                    "width": 1920,
                                    "height": 1080,
                                    "bitrate": 3500000,
                                    "size": 12000000,
                                    "quality_desc": "超清 1080P"
                                }
                            }
                        ]
                    }
                }
            }
        });

        let info = parse_mobile_status_json(
            &json,
            "4900000000000001",
            "https://m.weibo.cn/status/4900000000000001",
        )
        .unwrap();

        assert_eq!(info.title, "状态视频标题");
        assert_eq!(info.uploader.as_deref(), Some("博主昵称"));
        assert_eq!(info.description.as_deref(), Some("微博正文 #话题#"));
        assert_eq!(info.formats[0].height, Some(1080));
        assert_eq!(info.formats[0].filesize, Some(12000000));
        match &info.formats[0].kind {
            VodStreamKind::Progressive { url, .. } => {
                assert_eq!(url, "https://f.video.weibocdn.com/1080_pb.mp4");
            }
            _ => panic!("expected progressive format"),
        }
    }

    #[tokio::test]
    async fn api_helpers_hit_expected_endpoints() {
        let app = Router::new()
            .route(
                "/tv/api/component",
                post(|| async {
                    Json(serde_json::json!({
                        "ok": 1,
                        "data": {
                            "Component_Play_Playinfo": {
                                "oid": "1034:1",
                                "title": "Mock TV",
                                "urls": { "超清 1080P": "//f.video.weibocdn.com/m1080.mp4" }
                            }
                        }
                    }))
                }),
            )
            .route(
                "/statuses/show",
                get(|| async {
                    Json(serde_json::json!({
                        "ok": 1,
                        "data": {
                            "idstr": "42",
                            "text": "Mock Status",
                            "user": { "screen_name": "Tester" },
                            "page_info": {
                                "media_info": {
                                    "stream_url_hd": "//f.video.weibocdn.com/m720.mp4"
                                }
                            }
                        }
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        let tv_json = fetch_tv_playinfo(&client, &base, "1034:1", None)
            .await
            .unwrap();
        let tv_info = parse_tv_playinfo_json(&tv_json, "1034:1", "https://weibo.com/tv/show/1034:1").unwrap();
        assert_eq!(tv_info.title, "Mock TV");

        let st_json = fetch_mobile_status(&client, &base, "42", None)
            .await
            .unwrap();
        let st_info = parse_mobile_status_json(&st_json, "42", "https://m.weibo.cn/status/42").unwrap();
        assert_eq!(st_info.title, "Mock Status");
    }

    #[test]
    fn rejects_weibo_injection_and_live_posts_and_supports_h5_and_codecs() {
        let plugin = WeiboVod::new();
        assert!(plugin.matches("https://h5.video.weibo.com/show/1034:4900000000000000"));
        assert!(plugin.matches("https://h5.video.weibo.com/show?fid=1034:4900000000000000"));

        // Path traversal / query injection in fid, oid, or status id must be rejected
        for injected in [
            "https://video.weibo.com/show?fid=1034:4900%26evil%3d1",
            "https://video.weibo.com/show?fid=../../api/admin",
            "https://weibo.com/tv/show/1034:4900%3fa%3d1",
            "https://m.weibo.cn/status/4900%26other%3d1",
            " https://weibo.com/tv/show/1034:4900000000000000",
        ] {
            assert!(!plugin.matches(injected), "must reject {injected:?}");
            assert!(parse_weibo_target(injected).is_none());
        }

        // Live posts must be rejected with UnsupportedUrl
        let live_json = serde_json::json!({
            "ok": 1,
            "data": {
                "idstr": "99",
                "page_info": {
                    "object_type": "live",
                    "media_info": { "stream_url": "https://f.video.weibocdn.com/live.m3u8" }
                }
            }
        });
        let err = parse_mobile_status_json(&live_json, "99", "https://m.weibo.cn/status/99").unwrap_err();
        assert!(matches!(err, VodError::UnsupportedUrl(_)));

        // `codecs` (not `mime`) determines `vcodec`
        let pb_json = serde_json::json!({
            "ok": 1,
            "data": {
                "Component_Play_Playinfo": {
                    "oid": "1034:1",
                    "title": "Codec Test",
                    "playback_list": [{
                        "play_info": {
                            "url": "https://f.video.weibocdn.com/hevc.mp4",
                            "width": 1080,
                            "height": 1920,
                            "mime": "video/mp4",
                            "codecs": "hev1.1.6.L120"
                        }
                    }]
                }
            }
        });
        let info = parse_tv_playinfo_json(&pb_json, "1034:1", "https://weibo.com/tv/show/1034:1").unwrap();
        assert_eq!(info.formats[0].vcodec.as_deref(), Some("HEVC"));
        assert!(info.formats[0].label.starts_with("1080P 高清"));
    }
}
