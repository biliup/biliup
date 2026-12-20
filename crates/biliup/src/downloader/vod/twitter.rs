use super::types::*;
use async_trait::async_trait;
use regex::Regex;
use reqwest::header::{ACCEPT, USER_AGENT};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

const DEFAULT_SYNDICATION_BASE: &str = "https://cdn.syndication.twimg.com";
const DEFAULT_VXTWITTER_BASE: &str = "https://api.vxtwitter.com";
const DEFAULT_FXTWITTER_BASE: &str = "https://api.fxtwitter.com";
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub struct TwitterVod {
    syndication_base: String,
    vxtwitter_base: String,
    fxtwitter_base: String,
}

impl Default for TwitterVod {
    fn default() -> Self {
        Self::new()
    }
}

impl TwitterVod {
    pub fn new() -> Self {
        Self {
            syndication_base: DEFAULT_SYNDICATION_BASE.to_string(),
            vxtwitter_base: DEFAULT_VXTWITTER_BASE.to_string(),
            fxtwitter_base: DEFAULT_FXTWITTER_BASE.to_string(),
        }
    }

    #[cfg(test)]
    fn with_bases(
        syndication_base: impl Into<String>,
        vxtwitter_base: impl Into<String>,
        fxtwitter_base: impl Into<String>,
    ) -> Self {
        Self {
            syndication_base: syndication_base.into(),
            vxtwitter_base: vxtwitter_base.into(),
            fxtwitter_base: fxtwitter_base.into(),
        }
    }

    async fn fetch_json(&self, client: &reqwest::Client, url: &str) -> VodResult<Value> {
        let resp = client
            .get(url)
            .header(USER_AGENT, DEFAULT_USER_AGENT)
            .header(ACCEPT, "application/json")
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(VodError::custom(format!("HTTP {status} from {url}")));
        }
        read_json_bounded(resp, MAX_VOD_RESPONSE_BYTES).await
    }
}

#[async_trait]
impl VodPlugin for TwitterVod {
    fn meta(&self) -> VodPlatformMeta {
        VodPlatformMeta {
            id: "twitter",
            name: "Twitter/X",
            display_name: "X (Twitter)",
            example_urls: &["https://x.com/user/status/1800000000000000000"],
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
        let is_twitter_host = matches!(
            host.as_str(),
            "x.com"
                | "www.x.com"
                | "mobile.x.com"
                | "twitter.com"
                | "www.twitter.com"
                | "mobile.twitter.com"
                | "fxtwitter.com"
                | "www.fxtwitter.com"
                | "vxtwitter.com"
                | "www.vxtwitter.com"
                | "fixupx.com"
                | "fixvx.com"
        );
        is_twitter_host && extract_tweet_id(url).is_some()
    }

    async fn extract(&self, request: VodRequest) -> VodResult<VodInfo> {
        validate_vod_url(&request.url)?;
        if !self.matches(&request.url) {
            return Err(VodError::UnsupportedUrl(request.url));
        }
        let tweet_id = extract_tweet_id(&request.url)
            .ok_or_else(|| VodError::UnsupportedUrl(request.url.clone()))?;
        let token = compute_syndication_token(&tweet_id);
        let mut errors = Vec::new();

        // 1. Primary: cookieless Twitter syndication endpoint (NEVER send .x.com auth_token here!)
        let syndication_url = format!(
            "{}/tweet-result?id={tweet_id}&token={token}",
            self.syndication_base.trim_end_matches('/')
        );
        match self.fetch_json(&request.client, &syndication_url).await {
            Ok(json) => match parse_syndication_json(&json, &tweet_id, &request.url) {
                Ok(info) => return Ok(info),
                Err(e) => errors.push(format!("syndication: {e}")),
            },
            Err(e) => errors.push(format!("syndication: {e}")),
        }

        // 2. Fallback: vxtwitter API
        let vx_url = format!(
            "{}/Twitter/status/{tweet_id}",
            self.vxtwitter_base.trim_end_matches('/')
        );
        match self.fetch_json(&request.client, &vx_url).await {
            Ok(json) => match parse_vxtwitter_json(&json, &tweet_id, &request.url) {
                Ok(info) => return Ok(info),
                Err(e) => errors.push(format!("vxtwitter: {e}")),
            },
            Err(e) => errors.push(format!("vxtwitter: {e}")),
        }

        // 3. Fallback: fxtwitter API
        let fx_url = format!(
            "{}/status/{tweet_id}",
            self.fxtwitter_base.trim_end_matches('/')
        );
        match self.fetch_json(&request.client, &fx_url).await {
            Ok(json) => match parse_fxtwitter_json(&json, &tweet_id, &request.url) {
                Ok(info) => return Ok(info),
                Err(e) => errors.push(format!("fxtwitter: {e}")),
            },
            Err(e) => errors.push(format!("fxtwitter: {e}")),
        }

        Err(VodError::FormatNotFound(format!(
            "未能从 X/Twitter 推文 {tweet_id} 提取视频 ({})",
            errors.join("; ")
        )))
    }
}

fn extract_tweet_id(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    let segs: Vec<&str> = parsed.path().trim_matches('/').split('/').collect();
    for pair in segs.windows(2) {
        if pair[0].eq_ignore_ascii_case("status")
            && !pair[1].is_empty()
            && pair[1].bytes().all(|b| b.is_ascii_digit())
        {
            return Some(pair[1].to_string());
        }
    }
    None
}

/// Computes the standard Twitter syndication token:
/// `((Number(id) / 1e15) * Math.PI).toString(36).replace(/(0+|\.)/g, '')`.
pub(crate) fn compute_syndication_token(tweet_id: &str) -> String {
    let Ok(id_num) = tweet_id.parse::<f64>() else {
        return String::new();
    };
    let val = (id_num / 1e15_f64) * std::f64::consts::PI;
    if !val.is_finite() || val <= 0.0 {
        return String::new();
    }
    let encoded = float_to_base36(val, 16);
    encoded
        .chars()
        .filter(|c| *c != '0' && *c != '.')
        .collect()
}

fn float_to_base36(val: f64, frac_digits: usize) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut int_part = val.floor() as u128;
    let mut frac = val - val.floor();

    let mut out = String::new();
    if int_part == 0 {
        out.push('0');
    } else {
        let mut rev = Vec::new();
        while int_part > 0 {
            rev.push(DIGITS[(int_part % 36) as usize] as char);
            int_part /= 36;
        }
        for ch in rev.into_iter().rev() {
            out.push(ch);
        }
    }

    if frac > 0.0 {
        out.push('.');
        for _ in 0..frac_digits {
            frac *= 36.0;
            let digit = frac.floor() as usize;
            out.push(DIGITS[digit.min(35)] as char);
            frac -= digit as f64;
            if frac <= 1e-12 {
                break;
            }
        }
    }

    out
}

pub(crate) fn parse_resolution_from_url(url: &str) -> (Option<u32>, Option<u32>) {
    static RES_RE: OnceLock<Regex> = OnceLock::new();
    let re = RES_RE.get_or_init(|| {
        Regex::new(r"/(\d{2,5})x(\d{2,5})(?:/|\?|$)").expect("valid regex")
    });
    if let Some(caps) = re.captures(url)
        && let (Ok(w), Ok(h)) = (caps[1].parse::<u32>(), caps[2].parse::<u32>())
        && (16..=16384).contains(&w)
        && (16..=16384).contains(&h)
    {
        return (Some(w), Some(h));
    }
    (None, None)
}

fn infer_vcodec_from_url(url: &str) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    if lower.contains("/hevc/") || lower.contains("/hvc1/") || lower.contains("/hev1/") {
        Some("HEVC".to_string())
    } else if lower.contains("/av01/") {
        Some("AV1".to_string())
    } else if lower.contains("/avc1/") {
        Some("AVC".to_string())
    } else {
        Some("AVC".to_string())
    }
}

fn parse_syndication_json(json: &Value, tweet_id: &str, webpage_url: &str) -> VodResult<VodInfo> {
    validate_vod_url(webpage_url)?;
    let text = json
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let title = text.clone().unwrap_or_else(|| format!("X {tweet_id}"));
    let uploader = json
        .pointer("/user/name")
        .and_then(Value::as_str)
        .or_else(|| json.pointer("/user/screen_name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let media_entry = json
        .get("mediaDetails")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().find(|m| {
                m.pointer("/video_info/variants")
                    .and_then(Value::as_array)
                    .is_some_and(|v| !v.is_empty())
            })
        });

    let (variants, duration_secs, cover_url) = if let Some(media) = media_entry {
        let variants = media
            .pointer("/video_info/variants")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let duration_secs = media
            .pointer("/video_info/duration_millis")
            .and_then(Value::as_f64)
            .filter(|ms| *ms > 0.0)
            .map(|ms| ms / 1000.0);
        let cover_url = media
            .get("media_url_https")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok())
            .map(str::to_string);
        (variants, duration_secs, cover_url)
    } else if let Some(video) = json.get("video") {
        let variants = video
            .get("variants")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let duration_secs = video
            .get("durationMs")
            .and_then(Value::as_f64)
            .filter(|ms| *ms > 0.0)
            .map(|ms| ms / 1000.0);
        let cover_url = video
            .get("poster")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok())
            .map(str::to_string);
        (variants, duration_secs, cover_url)
    } else {
        return Err(VodError::FormatNotFound("syndication 未包含视频媒体".into()));
    };

    let mut formats = Vec::new();
    let mut seen_urls = HashSet::new();

    // First collect all MP4 variants
    let mut mp4_variants: Vec<&Value> = variants
        .iter()
        .filter(|v| {
            v.get("content_type")
                .or_else(|| v.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|ct| ct.eq_ignore_ascii_case("video/mp4"))
        })
        .collect();

    mp4_variants.sort_by_key(|v| {
        std::cmp::Reverse(v.get("bitrate").and_then(Value::as_u64).unwrap_or(0))
    });

    for (idx, var) in mp4_variants.into_iter().enumerate() {
        let Some(url) = var
            .get("url")
            .or_else(|| var.get("src"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| validate_vod_url(u).is_ok())
        else {
            continue;
        };
        if !seen_urls.insert(url.to_string()) {
            continue;
        }
        let bitrate_kbps = var
            .get("bitrate")
            .and_then(Value::as_u64)
            .filter(|b| *b > 0)
            .map(|b| u32::try_from((b / 1000).max(1)).unwrap_or(u32::MAX));
        let (width, height) = parse_resolution_from_url(url);
        let eff_h = effective_height(width, height);
        let is_hls = is_hls_m3u8_url(url);
        let vcodec = if is_hls {
            None
        } else {
            infer_vcodec_from_url(url)
        };
        let format_id = match (eff_h, bitrate_kbps) {
            (Some(h), Some(kb)) => format!("mp4-{h}p-{kb}"),
            (Some(h), None) => format!("mp4-{h}p-{}", idx + 1),
            (None, Some(kb)) => format!("mp4-{kb}k"),
            (None, None) => format!("mp4-{}", idx + 1),
        };
        let label = format_quality_label(eff_h, None, vcodec.as_deref(), false, bitrate_kbps);
        let quality_rank = eff_h
            .unwrap_or(0)
            .saturating_mul(100_000)
            .saturating_add(bitrate_kbps.unwrap_or(0).min(99_990))
            .saturating_add(video_codec_rank_bonus(vcodec.as_deref()));
        let kind = if is_hls {
            VodStreamKind::Hls {
                manifest_url: url.to_string(),
                audio_manifest_url: None,
            }
        } else {
            VodStreamKind::Progressive {
                url: url.to_string(),
                backup_urls: Vec::new(),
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
            acodec: if is_hls { None } else { Some("AAC".to_string()) },
            bitrate_kbps,
            filesize: None,
            ext: "mp4".to_string(),
            kind,
            headers: HashMap::new(),
            requires_login: false,
            audio_only: false,
        });
    }

    // Fallback to HLS variant if MP4 variants are absent
    if formats.is_empty() {
        for var in &variants {
            let is_hls = var
                .get("content_type")
                .or_else(|| var.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|ct| ct.to_ascii_lowercase().contains("mpegurl"));
            if !is_hls {
                continue;
            }
            let Some(url) = var
                .get("url")
                .or_else(|| var.get("src"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|u| validate_vod_url(u).is_ok())
            else {
                continue;
            };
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
                    manifest_url: url.to_string(),
                    audio_manifest_url: None,
                },
                headers: HashMap::new(),
                requires_login: false,
                audio_only: false,
            });
            break;
        }
    }

    if formats.is_empty() {
        return Err(VodError::FormatNotFound("syndication 未包含 MP4/HLS 视频流".into()));
    }

    sort_formats(&mut formats);

    Ok(VodInfo {
        platform: "twitter".to_string(),
        id: tweet_id.to_string(),
        title,
        uploader,
        duration_secs,
        cover_url,
        webpage_url: webpage_url.to_string(),
        description: text,
        current_page: None,
        pages: Vec::new(),
        formats,
    })
}

fn parse_vxtwitter_json(json: &Value, tweet_id: &str, webpage_url: &str) -> VodResult<VodInfo> {
    validate_vod_url(webpage_url)?;
    let media_arr = json
        .get("media_extended")
        .and_then(Value::as_array)
        .ok_or_else(|| VodError::FormatNotFound("vxtwitter 响应缺少 media_extended".into()))?;

    let video_media = media_arr
        .iter()
        .find(|m| {
            matches!(
                m.get("type").and_then(Value::as_str),
                Some("video" | "gif")
            )
        })
        .ok_or_else(|| VodError::FormatNotFound("vxtwitter 推文无视频媒体".into()))?;

    let url = video_media
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| validate_vod_url(u).is_ok())
        .ok_or_else(|| VodError::FormatNotFound("vxtwitter 缺少有效视频地址".into()))?;

    let text = json
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let title = text.clone().unwrap_or_else(|| format!("X {tweet_id}"));
    let uploader = json
        .get("user_name")
        .or_else(|| json.get("user_screen_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let duration_secs = video_media
        .get("duration_millis")
        .and_then(Value::as_f64)
        .filter(|ms| *ms > 0.0)
        .map(|ms| ms / 1000.0);
    let cover_url = video_media
        .get("thumbnail_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok())
        .map(str::to_string);

    let (url_w, url_h) = parse_resolution_from_url(url);
    let width = video_media
        .pointer("/size/width")
        .and_then(Value::as_u64)
        .and_then(|w| u32::try_from(w).ok())
        .filter(|&w| w > 0)
        .or(url_w);
    let height = video_media
        .pointer("/size/height")
        .and_then(Value::as_u64)
        .and_then(|h| u32::try_from(h).ok())
        .filter(|&h| h > 0)
        .or(url_h);
    let eff_h = effective_height(width, height);

    let is_hls = is_hls_m3u8_url(url);
    let kind = if is_hls {
        VodStreamKind::Hls {
            manifest_url: url.to_string(),
            audio_manifest_url: None,
        }
    } else {
        VodStreamKind::Progressive {
            url: url.to_string(),
            backup_urls: Vec::new(),
        }
    };
    let vcodec = if is_hls {
        None
    } else {
        infer_vcodec_from_url(url)
    };
    let label = format_quality_label(eff_h, None, vcodec.as_deref(), false, None);

    Ok(VodInfo {
        platform: "twitter".to_string(),
        id: tweet_id.to_string(),
        title,
        uploader,
        duration_secs,
        cover_url,
        webpage_url: webpage_url.to_string(),
        description: text,
        current_page: None,
        pages: Vec::new(),
        formats: vec![VodFormat {
            format_id: if is_hls { "vx-hls" } else { "vx-mp4" }.to_string(),
            label,
            quality_rank: eff_h
                .unwrap_or(0)
                .saturating_mul(100_000)
                .saturating_add(1),
            width,
            height,
            fps: None,
            vcodec,
            acodec: if is_hls { None } else { Some("AAC".to_string()) },
            bitrate_kbps: None,
            filesize: None,
            ext: "mp4".to_string(),
            kind,
            headers: HashMap::new(),
            requires_login: false,
            audio_only: false,
        }],
    })
}

fn parse_fxtwitter_json(json: &Value, tweet_id: &str, webpage_url: &str) -> VodResult<VodInfo> {
    validate_vod_url(webpage_url)?;
    let tweet = json
        .get("tweet")
        .ok_or_else(|| VodError::FormatNotFound("fxtwitter 响应缺少 tweet 字段".into()))?;
    let video = tweet
        .pointer("/media/videos")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .ok_or_else(|| VodError::FormatNotFound("fxtwitter 推文无视频媒体".into()))?;

    let text = tweet
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let title = text.clone().unwrap_or_else(|| format!("X {tweet_id}"));
    let uploader = tweet
        .pointer("/author/name")
        .or_else(|| tweet.pointer("/author/screen_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let duration_secs = video
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|d| *d > 0.0);
    let cover_url = video
        .get("thumbnail_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && validate_vod_url(s).is_ok())
        .map(str::to_string);

    let default_w = video
        .get("width")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0);
    let default_h = video
        .get("height")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0);

    let mut formats = Vec::new();
    let mut seen_urls = HashSet::new();

    if let Some(var_arr) = video
        .get("variants")
        .or_else(|| video.get("formats"))
        .and_then(Value::as_array)
    {
        for (idx, var) in var_arr.iter().enumerate() {
            let Some(url) = var
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|u| validate_vod_url(u).is_ok())
            else {
                continue;
            };
            let container_str = var
                .get("container")
                .or_else(|| var.get("content_type"))
                .and_then(Value::as_str)
                .map(|s| s.to_ascii_lowercase());
            let is_hls = is_hls_m3u8_url(url)
                || container_str
                    .as_deref()
                    .is_some_and(|c| c.contains("m3u8") || c.contains("mpegurl"));
            let is_mp4 = !is_hls
                && container_str
                    .as_deref()
                    .is_none_or(|c| c == "mp4" || c == "video/mp4");
            if (!is_mp4 && !is_hls) || !seen_urls.insert(url.to_string()) {
                continue;
            }
            let bitrate_kbps = var
                .get("bitrate")
                .and_then(Value::as_u64)
                .filter(|b| *b > 0)
                .map(|b| u32::try_from((b / 1000).max(1)).unwrap_or(u32::MAX));
            let (url_w, url_h) = parse_resolution_from_url(url);
            let width = var
                .get("width")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0)
                .or(url_w)
                .or(default_w);
            let height = var
                .get("height")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0)
                .or(url_h)
                .or(default_h);
            let eff_h = effective_height(width, height);
            let vcodec = if is_hls {
                None
            } else {
                infer_vcodec_from_url(url)
            };
            let label = format_quality_label(eff_h, None, vcodec.as_deref(), false, bitrate_kbps);
            let kind = if is_hls {
                VodStreamKind::Hls {
                    manifest_url: url.to_string(),
                    audio_manifest_url: None,
                }
            } else {
                VodStreamKind::Progressive {
                    url: url.to_string(),
                    backup_urls: Vec::new(),
                }
            };
            formats.push(VodFormat {
                format_id: match (is_hls, eff_h, bitrate_kbps) {
                    (true, _, _) => format!("fx-hls-{}", idx + 1),
                    (false, Some(h), Some(kb)) => format!("fx-{h}p-{kb}"),
                    _ => format!("fx-{}", idx + 1),
                },
                label,
                quality_rank: if is_hls {
                    eff_h.unwrap_or(0).saturating_mul(100_000).saturating_add(100)
                } else {
                    eff_h
                        .unwrap_or(0)
                        .saturating_mul(100_000)
                        .saturating_add(bitrate_kbps.unwrap_or(0).min(99_990))
                        .saturating_add(video_codec_rank_bonus(vcodec.as_deref()))
                },
                width,
                height,
                fps: None,
                vcodec,
                acodec: if is_hls { None } else { Some("AAC".to_string()) },
                bitrate_kbps,
                filesize: None,
                ext: "mp4".to_string(),
                kind,
                headers: HashMap::new(),
                requires_login: false,
                audio_only: false,
            });
        }
    }

    if formats.is_empty()
        && let Some(url) = video
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| validate_vod_url(u).is_ok())
    {
        let (url_w, url_h) = parse_resolution_from_url(url);
        let width = default_w.or(url_w);
        let height = default_h.or(url_h);
        let eff_h = effective_height(width, height);
        let is_hls = is_hls_m3u8_url(url);
        let vcodec = if is_hls {
            None
        } else {
            infer_vcodec_from_url(url)
        };
        let label = format_quality_label(eff_h, None, vcodec.as_deref(), false, None);
        formats.push(VodFormat {
            format_id: "fx-default".to_string(),
            label,
            quality_rank: eff_h
                .unwrap_or(0)
                .saturating_mul(100_000)
                .saturating_add(1),
            width,
            height,
            fps: None,
            vcodec,
            acodec: if is_hls { None } else { Some("AAC".to_string()) },
            bitrate_kbps: None,
            filesize: None,
            ext: "mp4".to_string(),
            kind: if is_hls {
                VodStreamKind::Hls {
                    manifest_url: url.to_string(),
                    audio_manifest_url: None,
                }
            } else {
                VodStreamKind::Progressive {
                    url: url.to_string(),
                    backup_urls: Vec::new(),
                }
            },
            headers: HashMap::new(),
            requires_login: false,
            audio_only: false,
        });
    }

    if formats.is_empty() {
        return Err(VodError::FormatNotFound("fxtwitter 未包含有效视频地址".into()));
    }

    sort_formats(&mut formats);

    Ok(VodInfo {
        platform: "twitter".to_string(),
        id: tweet_id.to_string(),
        title,
        uploader,
        duration_secs,
        cover_url,
        webpage_url: webpage_url.to_string(),
        description: text,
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

    const SAMPLE_SYNDICATION_JSON: &str = r#"{
      "text": "Hello from X video post!",
      "user": {
        "name": "Alice Dev",
        "screen_name": "alicedev"
      },
      "mediaDetails": [
        {
          "type": "video",
          "media_url_https": "https://pbs.twimg.com/ext_tw_video_thumb/123/pu/img/cover.jpg",
          "video_info": {
            "duration_millis": 18500,
            "variants": [
              {
                "content_type": "application/x-mpegURL",
                "url": "https://video.twimg.com/ext_tw_video/1800000000000000000/pu/pl/master.m3u8"
              },
              {
                "bitrate": 256000,
                "content_type": "video/mp4",
                "url": "https://video.twimg.com/ext_tw_video/1800000000000000000/pu/vid/avc1/480x270/low.mp4"
              },
              {
                "bitrate": 2176000,
                "content_type": "video/mp4",
                "url": "https://video.twimg.com/ext_tw_video/1800000000000000000/pu/vid/avc1/1280x720/hd.mp4"
              },
              {
                "bitrate": 832000,
                "content_type": "video/mp4",
                "url": "https://video.twimg.com/ext_tw_video/1800000000000000000/pu/vid/640x360/mid.mp4"
              }
            ]
          }
        }
      ]
    }"#;

    const SAMPLE_VX_JSON: &str = r#"{
      "text": "Fallback vxtwitter video",
      "user_name": "Bob",
      "media_extended": [
        {
          "type": "video",
          "url": "https://video.twimg.com/ext_tw_video/1800000000000000001/pu/vid/avc1/720x1280/vertical.mp4",
          "thumbnail_url": "https://pbs.twimg.com/thumb.jpg",
          "duration_millis": 9200,
          "size": { "width": 720, "height": 1280 }
        }
      ]
    }"#;

    #[test]
    fn matches_supported_twitter_hosts() {
        let plugin = TwitterVod::new();
        assert!(plugin.matches("https://x.com/user/status/1800000000000000000"));
        assert!(plugin.matches("https://twitter.com/user/status/1800000000000000000"));
        assert!(plugin.matches("https://mobile.twitter.com/user/status/1800000000000000000"));
        assert!(plugin.matches("https://fxtwitter.com/user/status/1800000000000000000"));
        assert!(plugin.matches("https://vxtwitter.com/user/status/1800000000000000000"));

        assert!(!plugin.matches("https://x.com/user"));
        assert!(!plugin.matches("https://x.com/user/status/notanumber"));
        assert!(!plugin.matches("https://example.com/user/status/1800000000000000000"));
    }

    #[test]
    fn computes_syndication_token_and_parses_resolutions() {
        let token = compute_syndication_token("1800000000000000000");
        assert!(!token.is_empty());
        assert!(!token.contains('0'));
        assert!(!token.contains('.'));
        assert!(token.chars().all(|c| c.is_ascii_alphanumeric()));
        // Deterministic value check
        assert_eq!(token, compute_syndication_token("1800000000000000000"));

        assert_eq!(
            parse_resolution_from_url(
                "https://video.twimg.com/ext_tw_video/1/pu/vid/avc1/1280x720/abc.mp4"
            ),
            (Some(1280), Some(720))
        );
        assert_eq!(
            parse_resolution_from_url(
                "https://video.twimg.com/ext_tw_video/1/pu/vid/720x1280/abc.mp4?tag=12"
            ),
            (Some(720), Some(1280))
        );
    }

    #[test]
    fn parses_syndication_hls_fallback_when_no_mp4() {
        let json: Value = serde_json::from_str(
            r#"{
              "text": "HLS only",
              "user": { "name": "Alice" },
              "mediaDetails": [{
                "type": "video",
                "media_url_https": "https://pbs.twimg.com/c.jpg",
                "video_info": {
                  "duration_millis": 5000,
                  "variants": [{
                    "content_type": "application/x-mpegURL",
                    "url": "https://video.twimg.com/pl/only.m3u8"
                  }]
                }
              }]
            }"#,
        )
        .unwrap();

        let info = parse_syndication_json(&json, "123", "https://x.com/a/status/123").unwrap();
        assert_eq!(info.formats.len(), 1);
        assert!(matches!(info.formats[0].kind, VodStreamKind::Hls { .. }));
    }

    #[tokio::test]
    async fn extracts_via_syndication_mock_with_multi_bitrate_mp4() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                SAMPLE_SYNDICATION_JSON.len(),
                SAMPLE_SYNDICATION_JSON
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            req
        });

        let base = format!("http://{addr}");
        let plugin = TwitterVod::with_bases(&base, &base, &base);
        let info = plugin
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url: "https://x.com/alicedev/status/1800000000000000000".to_string(),
                page: None,
                credentials: VodCredentials {
                    twitter_cookie: Some("auth_token=super-secret-x-token".to_string()),
                    ..Default::default()
                },
            })
            .await
            .expect("syndication extraction should succeed");

        let req = server.await.unwrap();
        let expected_token = compute_syndication_token("1800000000000000000");
        assert!(req.contains(&format!("token={expected_token}")));
        assert!(
            !req.to_ascii_lowercase().contains("cookie:"),
            "twitter_cookie must NEVER be sent to cdn.syndication.twimg.com"
        );

        assert_eq!(info.platform, "twitter");
        assert_eq!(info.id, "1800000000000000000");
        assert_eq!(info.title, "Hello from X video post!");
        assert_eq!(info.uploader.as_deref(), Some("Alice Dev"));
        assert_eq!(info.duration_secs, Some(18.5));
        assert_eq!(info.formats.len(), 3);
        assert_eq!((info.formats[0].width, info.formats[0].height), (Some(1280), Some(720)));
        assert_eq!(info.formats[0].bitrate_kbps, Some(2176));
        assert_eq!((info.formats[1].width, info.formats[1].height), (Some(640), Some(360)));
        assert_eq!((info.formats[2].width, info.formats[2].height), (Some(480), Some(270)));
    }

    #[tokio::test]
    async fn falls_back_to_vxtwitter_when_syndication_omits_media() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for step in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await.unwrap();
                let body = if step == 0 { r#"{"text":"no media"}"# } else { SAMPLE_VX_JSON };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let base = format!("http://{addr}");
        let plugin = TwitterVod::with_bases(&base, &base, &base);
        let info = plugin
            .extract(VodRequest {
                client: reqwest::Client::new(),
                url: "https://x.com/bob/status/1800000000000000001".to_string(),
                page: None,
                credentials: VodCredentials::default(),
            })
            .await
            .expect("vxtwitter fallback should succeed");

        server.await.unwrap();
        assert_eq!(info.title, "Fallback vxtwitter video");
        assert_eq!(info.uploader.as_deref(), Some("Bob"));
        assert_eq!(info.duration_secs, Some(9.2));
        assert_eq!(info.formats.len(), 1);
        assert_eq!((info.formats[0].width, info.formats[0].height), (Some(720), Some(1280)));
        assert!(info.formats[0].label.starts_with("720P 清晰"));
    }

    #[test]
    fn fxtwitter_m3u8_without_container_emits_hls_and_huge_height_never_overflows() {
        let fx_json: Value = serde_json::from_str(
            r#"{
              "tweet": {
                "text": "FX HLS & large dims",
                "media": {
                  "videos": [{
                    "width": 50000,
                    "height": 80000,
                    "variants": [{
                      "url": "https://video.twimg.com/ext_tw_video/1/pu/pl/master.m3u8?tag=12"
                    }]
                  }]
                }
              }
            }"#,
        )
        .unwrap();
        let info = parse_fxtwitter_json(&fx_json, "1", "https://x.com/u/status/1").unwrap();
        assert_eq!(info.formats.len(), 1);
        assert!(matches!(info.formats[0].kind, VodStreamKind::Hls { .. }));
    }
}
