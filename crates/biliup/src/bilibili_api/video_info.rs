//! Video identifier resolution, video detail/stats, subtitles (BCC -> SRT/VTT/TXT),
//! AI-ready text extraction, chapters (`view_points`), AI conclusion summary, and related videos.

use crate::bilibili_api::wbi::{
    BiliApiClient, BiliApiError, BiliApiResult, deserialize_null_default, normalize_https_url,
};
use reqwest::header::LOCATION;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use url::Url;

const MAX_SHORT_LINK_HOPS: usize = 8;

/// Result of parsing a user-supplied video identifier before any network redirects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedTarget {
    Video {
        bvid: Option<String>,
        aid: Option<u64>,
        page: Option<usize>,
        resolved_url: Option<String>,
    },
    ShortLink {
        url: String,
    },
}

/// Canonical resolved video identifier (`bvid` and/or `aid`, plus optional 1-based page).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedVideoId {
    pub bvid: Option<String>,
    pub aid: Option<u64>,
    pub page: Option<usize>,
    pub source_input: String,
    pub resolved_url: Option<String>,
}

impl ResolvedVideoId {
    pub fn canonical_id(&self) -> String {
        if let Some(ref bv) = self.bvid {
            bv.clone()
        } else if let Some(aid) = self.aid {
            format!("av{aid}")
        } else {
            self.source_input.clone()
        }
    }

    pub fn insert_query_params(&self, params: &mut BTreeMap<String, String>) {
        if let Some(ref bv) = self.bvid {
            params.insert("bvid".to_string(), bv.clone());
        } else if let Some(aid) = self.aid {
            params.insert("aid".to_string(), aid.to_string());
        }
    }

    pub fn webpage_url(&self) -> String {
        let base = format!("https://www.bilibili.com/video/{}", self.canonical_id());
        match self.page {
            Some(p) if p > 1 => format!("{base}?p={p}"),
            _ => base,
        }
    }
}

/// Synchronously parses `BV...`, `av123`, numeric `aid`, `bilibili.com/video/...`, or `b23.tv/...`.
pub fn parse_video_target_sync(input: &str) -> BiliApiResult<ParsedTarget> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err(BiliApiError::InvalidInput("视频标识不能为空".into()));
    }

    // Bare BV id (case-insensitive prefix normalized to `BV`).
    if let Some(prefix) = raw.get(..2)
        && prefix.eq_ignore_ascii_case("bv")
        && let Some(rest) = raw.get(2..)
        && !rest.is_empty()
        && rest.len() >= 6
        && rest.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return Ok(ParsedTarget::Video {
            bvid: Some(format!("BV{rest}")),
            aid: None,
            page: None,
            resolved_url: None,
        });
    }

    // Bare av id.
    if let Some(prefix) = raw.get(..2)
        && prefix.eq_ignore_ascii_case("av")
        && let Some(digits) = raw.get(2..)
        && let Ok(aid) = digits.parse::<u64>()
        && aid > 0
    {
        return Ok(ParsedTarget::Video {
            bvid: None,
            aid: Some(aid),
            page: None,
            resolved_url: None,
        });
    }

    // Pure numeric aid.
    if raw.chars().all(|c| c.is_ascii_digit())
        && let Ok(aid) = raw.parse::<u64>()
        && aid > 0
    {
        return Ok(ParsedTarget::Video {
            bvid: None,
            aid: Some(aid),
            page: None,
            resolved_url: None,
        });
    }

    // URL (with or without explicit scheme for bilibili.com / b23.tv).
    let candidate = if raw.starts_with("http://") || raw.starts_with("https://") {
        raw.to_string()
    } else if raw.starts_with("bilibili.com/")
        || raw.starts_with("www.bilibili.com/")
        || raw.starts_with("m.bilibili.com/")
        || raw.starts_with("b23.tv/")
        || raw.starts_with("www.b23.tv/")
    {
        format!("https://{raw}")
    } else {
        return Err(BiliApiError::InvalidInput(format!(
            "无法识别的视频标识: {raw}（支持 BV 号、av 号、bilibili.com/video/ 链接或 b23.tv 短链）"
        )));
    };

    parse_video_url(&candidate)
}

fn parse_video_url(raw_url: &str) -> BiliApiResult<ParsedTarget> {
    let parsed = Url::parse(raw_url)
        .map_err(|e| BiliApiError::InvalidInput(format!("非法 URL `{raw_url}`: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(BiliApiError::InvalidInput(format!(
            "仅支持 http/https 链接: {raw_url}"
        )));
    }
    let host = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .unwrap_or_default();

    if host == "b23.tv" || host == "www.b23.tv" {
        let first_seg = parsed
            .path_segments()
            .and_then(|mut s| s.next())
            .unwrap_or("");
        if first_seg.is_empty() {
            return Err(BiliApiError::InvalidInput(format!(
                "b23.tv 短链缺少路径: {raw_url}"
            )));
        }
        // Fast path when b23.tv directly embeds a BV/av id (e.g. b23.tv/BV1xx411c7mD).
        if let Ok(ParsedTarget::Video {
            bvid,
            aid,
            page: _,
            resolved_url: _,
        }) = parse_video_target_sync(first_seg)
        {
            let url_page = extract_page_param(&parsed);
            return Ok(ParsedTarget::Video {
                bvid,
                aid,
                page: url_page,
                resolved_url: Some(raw_url.to_string()),
            });
        }
        return Ok(ParsedTarget::ShortLink {
            url: parsed.to_string(),
        });
    }

    if !matches!(
        host.as_str(),
        "bilibili.com" | "www.bilibili.com" | "m.bilibili.com"
    ) {
        return Err(BiliApiError::InvalidInput(format!(
            "不支持的域名 `{host}`: {raw_url}"
        )));
    }

    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|segs| segs.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();

    if segments.len() >= 2 && segments[0].eq_ignore_ascii_case("video") {
        let id = segments[1];
        let url_page = extract_page_param(&parsed);
        if let Some(prefix) = id.get(..2)
            && prefix.eq_ignore_ascii_case("bv")
            && let Some(rest) = id.get(2..)
            && !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return Ok(ParsedTarget::Video {
                bvid: Some(format!("BV{rest}")),
                aid: None,
                page: url_page,
                resolved_url: Some(parsed.to_string()),
            });
        }
        if let Some(prefix) = id.get(..2)
            && prefix.eq_ignore_ascii_case("av")
            && let Some(digits) = id.get(2..)
            && let Ok(aid) = digits.parse::<u64>()
            && aid > 0
        {
            return Ok(ParsedTarget::Video {
                bvid: None,
                aid: Some(aid),
                page: url_page,
                resolved_url: Some(parsed.to_string()),
            });
        }
    }

    Err(BiliApiError::InvalidInput(format!(
        "URL 中未找到有效 BV/av 号: {raw_url}"
    )))
}

fn extract_page_param(url: &Url) -> Option<usize> {
    url.query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case("p"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .filter(|&p| p > 0)
}

fn is_loopback_http_url(raw: &str) -> bool {
    Url::parse(raw).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && matches!(
                u.host_str().map(|h| h.to_ascii_lowercase()).as_deref(),
                Some("127.0.0.1" | "localhost" | "[::1]")
            )
    })
}

/// Resolves any supported video identifier, following `b23.tv` redirects without sending cookies.
pub async fn resolve_video_target(
    client: &BiliApiClient,
    input: &str,
) -> BiliApiResult<ResolvedVideoId> {
    let trimmed = input.trim();
    let parsed = match parse_video_target_sync(trimmed) {
        Ok(p) => p,
        Err(err) => {
            if client.allow_loopback_targets() && is_loopback_http_url(trimmed) {
                ParsedTarget::ShortLink {
                    url: trimmed.to_string(),
                }
            } else {
                return Err(err);
            }
        }
    };

    match parsed {
        ParsedTarget::Video {
            bvid,
            aid,
            page,
            resolved_url,
        } => Ok(ResolvedVideoId {
            bvid,
            aid,
            page,
            source_input: trimmed.to_string(),
            resolved_url,
        }),
        ParsedTarget::ShortLink { url } => {
            let mut current = url;
            for _ in 0..MAX_SHORT_LINK_HOPS {
                if !client.allow_loopback_targets() {
                    crate::downloader::live::validate_external_http_url(&current)
                        .map_err(|e| BiliApiError::InvalidInput(format!("非法短链目标: {e}")))?;
                }
                let resp = client.short_link_client().get(&current).send().await?;
                if resp.status().is_redirection() {
                    let loc = resp
                        .headers()
                        .get(LOCATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            BiliApiError::Custom("短链重定向响应缺少 Location 头".into())
                        })?;
                    let next = Url::parse(&current)?.join(loc)?;
                    let next_str = next.to_string();
                    match parse_video_url(&next_str) {
                        Ok(ParsedTarget::Video {
                            bvid,
                            aid,
                            page,
                            resolved_url,
                        }) => {
                            return Ok(ResolvedVideoId {
                                bvid,
                                aid,
                                page,
                                source_input: trimmed.to_string(),
                                resolved_url: resolved_url.or(Some(next_str)),
                            });
                        }
                        Ok(ParsedTarget::ShortLink { url: next_short }) => {
                            current = next_short;
                            continue;
                        }
                        Err(e) => {
                            if client.allow_loopback_targets() && is_loopback_http_url(&next_str) {
                                current = next_str;
                                continue;
                            }
                            return Err(e);
                        }
                    }
                }
                let final_url = resp.url().to_string();
                match parse_video_url(&final_url)? {
                    ParsedTarget::Video {
                        bvid,
                        aid,
                        page,
                        resolved_url,
                    } => {
                        return Ok(ResolvedVideoId {
                            bvid,
                            aid,
                            page,
                            source_input: trimmed.to_string(),
                            resolved_url: resolved_url.or(Some(final_url)),
                        });
                    }
                    ParsedTarget::ShortLink { .. } => {
                        return Err(BiliApiError::Custom(format!(
                            "短链未跳转到有效 B 站视频页: {final_url}"
                        )));
                    }
                }
            }
            Err(BiliApiError::Custom("b23.tv 短链重定向次数过多".into()))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VideoOwner {
    #[serde(default)]
    pub mid: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub face: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StaffMember {
    #[serde(default)]
    pub mid: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub face: String,
    #[serde(default)]
    pub follower: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VideoStat {
    #[serde(default)]
    pub view: u64,
    #[serde(default)]
    pub danmaku: u64,
    #[serde(default)]
    pub reply: u64,
    #[serde(default)]
    pub favorite: u64,
    #[serde(default)]
    pub coin: u64,
    #[serde(default)]
    pub share: u64,
    #[serde(default)]
    pub like: u64,
    #[serde(default)]
    pub now_rank: u64,
    #[serde(default)]
    pub his_rank: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VideoPage {
    #[serde(default)]
    pub cid: u64,
    #[serde(default)]
    pub page: usize,
    #[serde(default)]
    pub part: String,
    #[serde(default)]
    pub duration: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VideoTag {
    #[serde(default)]
    pub tag_id: u64,
    #[serde(default)]
    pub tag_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UgcSeasonInfo {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub cover: String,
    #[serde(default)]
    pub mid: u64,
    #[serde(default)]
    pub intro: String,
    #[serde(default)]
    pub ep_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoDetail {
    pub bvid: String,
    pub aid: u64,
    pub cid: u64,
    pub title: String,
    pub desc: String,
    pub cover: String,
    pub tid: u64,
    pub tname: String,
    pub copyright: u8,
    pub duration: u64,
    pub pubdate: i64,
    pub ctime: i64,
    pub owner: VideoOwner,
    pub staff: Vec<StaffMember>,
    pub stat: VideoStat,
    pub pages: Vec<VideoPage>,
    pub tags: Vec<VideoTag>,
    pub ugc_season: Option<UgcSeasonInfo>,
    pub rights: Value,
    pub webpage_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OnlineTotal {
    #[serde(default)]
    pub total: String,
    #[serde(default)]
    pub count: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoStatsReport {
    pub bvid: String,
    pub aid: u64,
    pub cid: u64,
    pub title: String,
    pub stat: VideoStat,
    pub online_total: Option<String>,
    pub online_web_count: Option<String>,
    pub engagement_rate: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleTrack {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub lan: String,
    #[serde(default)]
    pub lan_doc: String,
    #[serde(default)]
    pub is_lock: bool,
    #[serde(default)]
    pub subtitle_url: String,
    #[serde(default)]
    pub ai_type: Option<u32>,
    #[serde(default)]
    pub ai_status: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BccSubtitle {
    #[serde(default)]
    pub font_size: Option<f64>,
    #[serde(default)]
    pub font_color: Option<String>,
    #[serde(default)]
    pub body: Vec<BccLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BccLine {
    pub from: f64,
    pub to: f64,
    #[serde(default)]
    pub location: Option<u32>,
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubtitleFormat {
    Srt,
    Vtt,
    Json,
    Txt,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewPoint {
    #[serde(default, rename = "type")]
    pub kind: i64,
    #[serde(default)]
    pub from: u64,
    #[serde(default)]
    pub to: u64,
    #[serde(default)]
    pub content: String,
    #[serde(default, rename = "imgUrl")]
    pub img_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerV2Data {
    pub bvid: String,
    pub aid: u64,
    pub cid: u64,
    pub subtitles: Vec<SubtitleTrack>,
    pub view_points: Vec<ViewPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleOutput {
    pub bvid: String,
    pub aid: u64,
    pub cid: u64,
    pub page: usize,
    pub format: SubtitleFormat,
    pub tracks: Vec<SubtitleTrack>,
    pub selected_track: Option<SubtitleTrack>,
    pub line_count: usize,
    pub content: Option<String>,
    pub body: Option<BccSubtitle>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextSegment {
    pub from: f64,
    pub to: f64,
    pub timestamp: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoTextReport {
    pub bvid: String,
    pub aid: u64,
    pub cid: u64,
    pub page: usize,
    pub title: String,
    pub transcript_available: bool,
    pub source: String,
    pub language: Option<String>,
    pub text: String,
    pub segments: Vec<TextSegment>,
    pub tags: Vec<String>,
    pub chapters: Vec<ViewPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChaptersReport {
    pub bvid: String,
    pub aid: u64,
    pub cid: u64,
    pub page: usize,
    pub title: String,
    pub chapters: Vec<ViewPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SummaryPartItem {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub timestamp: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SummarySection {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub title: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub timestamp: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub part_outline: Vec<SummaryPartItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoSummaryReport {
    pub bvid: String,
    pub aid: u64,
    pub cid: u64,
    pub page: usize,
    pub title: String,
    pub available: bool,
    pub result_type: i64,
    pub summary: String,
    pub outline: Vec<SummarySection>,
    pub stid: Option<String>,
    pub status_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelatedVideo {
    pub bvid: String,
    pub aid: u64,
    pub title: String,
    pub desc: String,
    pub cover: String,
    pub duration: u64,
    pub pubdate: i64,
    pub owner_name: String,
    pub owner_mid: u64,
    pub tname: String,
    pub stat: VideoStat,
    pub webpage_url: String,
}

#[derive(Deserialize)]
struct RawViewData {
    #[serde(default)]
    bvid: String,
    #[serde(default)]
    aid: u64,
    #[serde(default)]
    cid: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    desc: String,
    #[serde(default)]
    pic: String,
    #[serde(default)]
    tid: u64,
    #[serde(default)]
    tname: String,
    #[serde(default)]
    copyright: u8,
    #[serde(default)]
    duration: u64,
    #[serde(default)]
    pubdate: i64,
    #[serde(default)]
    ctime: i64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    owner: VideoOwner,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    staff: Vec<StaffMember>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    stat: VideoStat,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pages: Vec<VideoPage>,
    #[serde(default)]
    ugc_season: Option<UgcSeasonInfo>,
    #[serde(default)]
    rights: Value,
}

#[derive(Deserialize)]
struct RawPlayerV2 {
    #[serde(default)]
    subtitle: Option<RawSubtitleWrapper>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    view_points: Vec<ViewPoint>,
}

#[derive(Deserialize)]
struct RawSubtitleWrapper {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    subtitles: Vec<SubtitleTrack>,
}

#[derive(Deserialize)]
struct RawConclusionData {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    code: i64,
    #[serde(default)]
    stid: Option<String>,
    #[serde(default)]
    model_result: Option<RawConclusionModel>,
}

#[derive(Deserialize, Default)]
struct RawConclusionModel {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    result_type: i64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    summary: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    outline: Vec<SummarySection>,
}

#[derive(Deserialize)]
struct RawRelatedItem {
    #[serde(default)]
    bvid: String,
    #[serde(default)]
    aid: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    desc: String,
    #[serde(default)]
    pic: String,
    #[serde(default)]
    duration: u64,
    #[serde(default)]
    pubdate: i64,
    #[serde(default)]
    tname: String,
    #[serde(default)]
    owner: VideoOwner,
    #[serde(default)]
    stat: VideoStat,
}

fn select_page<'a>(view: &'a RawViewData, requested_page: Option<usize>) -> BiliApiResult<(usize, u64)> {
    let page_num = requested_page.unwrap_or(1);
    if page_num == 0 {
        return Err(BiliApiError::InvalidInput("分 P 序号必须从 1 开始".into()));
    }
    if view.pages.is_empty() {
        if page_num == 1 && view.cid > 0 {
            return Ok((1, view.cid));
        }
        return Err(BiliApiError::NotFound {
            code: -404,
            message: format!("未找到分 P {page_num}"),
        });
    }
    if let Some(p) = view.pages.iter().find(|p| p.page == page_num) {
        return Ok((page_num, p.cid));
    }
    if let Some(p) = view.pages.get(page_num - 1) {
        return Ok((page_num, p.cid));
    }
    Err(BiliApiError::NotFound {
        code: -404,
        message: format!("分 P {page_num} 超出范围（共 {} P）", view.pages.len()),
    })
}

async fn fetch_raw_view(
    client: &BiliApiClient,
    target: &str,
) -> BiliApiResult<(ResolvedVideoId, RawViewData)> {
    let resolved = resolve_video_target(client, target).await?;
    let mut params = BTreeMap::new();
    resolved.insert_query_params(&mut params);
    let view: RawViewData = client.get_envelope("/x/web-interface/view", &params).await?;
    Ok((resolved, view))
}

async fn fetch_tags(client: &BiliApiClient, resolved: &ResolvedVideoId, bvid: &str, aid: u64) -> Vec<VideoTag> {
    let mut params = BTreeMap::new();
    if !bvid.is_empty() {
        params.insert("bvid".to_string(), bvid.to_string());
    } else if aid > 0 {
        params.insert("aid".to_string(), aid.to_string());
    } else {
        resolved.insert_query_params(&mut params);
    }
    client
        .get_envelope::<Vec<VideoTag>>("/x/web-interface/view/detail/tag", &params)
        .await
        .unwrap_or_default()
}

pub async fn get_video_detail(client: &BiliApiClient, target: &str) -> BiliApiResult<VideoDetail> {
    let (resolved, view) = fetch_raw_view(client, target).await?;
    let tags = fetch_tags(client, &resolved, &view.bvid, view.aid).await;
    let canonical = if !view.bvid.is_empty() {
        view.bvid.clone()
    } else if view.aid > 0 {
        format!("av{}", view.aid)
    } else {
        resolved.canonical_id()
    };
    Ok(VideoDetail {
        bvid: view.bvid,
        aid: view.aid,
        cid: view.cid,
        title: view.title,
        desc: view.desc,
        cover: normalize_https_url(&view.pic),
        tid: view.tid,
        tname: view.tname,
        copyright: view.copyright,
        duration: view.duration,
        pubdate: view.pubdate,
        ctime: view.ctime,
        owner: view.owner,
        staff: view.staff,
        stat: view.stat,
        pages: view.pages,
        tags,
        ugc_season: view.ugc_season,
        rights: view.rights,
        webpage_url: format!("https://www.bilibili.com/video/{canonical}"),
    })
}

pub async fn get_video_stats(
    client: &BiliApiClient,
    target: &str,
) -> BiliApiResult<VideoStatsReport> {
    let (_resolved, view) = fetch_raw_view(client, target).await?;
    let mut online_params = BTreeMap::new();
    if !view.bvid.is_empty() {
        online_params.insert("bvid".to_string(), view.bvid.clone());
    } else if view.aid > 0 {
        online_params.insert("aid".to_string(), view.aid.to_string());
    }
    if view.cid > 0 {
        online_params.insert("cid".to_string(), view.cid.to_string());
    }
    let online = client
        .get_envelope::<OnlineTotal>("/x/player/online/total", &online_params)
        .await
        .ok();
    let engagement_rate = if view.stat.view > 0 {
        let total_eng = view.stat.like
            + view.stat.coin
            + view.stat.favorite
            + view.stat.share
            + view.stat.reply
            + view.stat.danmaku;
        (total_eng as f64 / view.stat.view as f64) * 100.0
    } else {
        0.0
    };
    Ok(VideoStatsReport {
        bvid: view.bvid,
        aid: view.aid,
        cid: view.cid,
        title: view.title,
        stat: view.stat,
        online_total: online.as_ref().map(|o| o.total.clone()).filter(|s| !s.is_empty()),
        online_web_count: online.as_ref().map(|o| o.count.clone()).filter(|s| !s.is_empty()),
        engagement_rate,
    })
}

async fn fetch_player_v2_raw(
    client: &BiliApiClient,
    bvid: &str,
    aid: u64,
    cid: u64,
) -> BiliApiResult<PlayerV2Data> {
    let mut params = BTreeMap::new();
    if !bvid.is_empty() {
        params.insert("bvid".to_string(), bvid.to_string());
    } else if aid > 0 {
        params.insert("aid".to_string(), aid.to_string());
    }
    params.insert("cid".to_string(), cid.to_string());
    let raw: RawPlayerV2 = client
        .get_wbi_envelope("/x/player/wbi/v2", params)
        .await?;
    let mut subtitles = raw.subtitle.map(|s| s.subtitles).unwrap_or_default();
    for track in &mut subtitles {
        if !track.subtitle_url.is_empty() {
            track.subtitle_url = normalize_https_url(&track.subtitle_url);
        }
    }
    Ok(PlayerV2Data {
        bvid: bvid.to_string(),
        aid,
        cid,
        subtitles,
        view_points: raw.view_points,
    })
}

pub fn select_subtitle_track<'a>(
    tracks: &'a [SubtitleTrack],
    lang: Option<&str>,
) -> Option<&'a SubtitleTrack> {
    if tracks.is_empty() {
        return None;
    }
    if let Some(wanted) = lang.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = wanted.to_ascii_lowercase();
        if let Some(exact) = tracks.iter().find(|t| t.lan.eq_ignore_ascii_case(&lower)) {
            return Some(exact);
        }
        if let Some(prefix) = tracks
            .iter()
            .find(|t| t.lan.to_ascii_lowercase().starts_with(&lower))
        {
            return Some(prefix);
        }
        if let Some(doc_match) = tracks
            .iter()
            .find(|t| t.lan_doc.to_ascii_lowercase().contains(&lower))
        {
            return Some(doc_match);
        }
        return tracks
            .iter()
            .find(|t| t.lan.to_ascii_lowercase().contains(&lower));
    }

    // Default preference order: human Chinese -> any human track -> ai-zh -> first available.
    for preferred in ["zh-cn", "zh-hans", "zh", "zh-hk", "zh-tw"] {
        if let Some(t) = tracks
            .iter()
            .find(|t| t.lan.eq_ignore_ascii_case(preferred) && !t.subtitle_url.is_empty())
        {
            return Some(t);
        }
    }
    tracks
        .iter()
        .find(|t| !t.lan.starts_with("ai-") && !t.subtitle_url.is_empty())
        .or_else(|| {
            tracks
                .iter()
                .find(|t| t.lan.eq_ignore_ascii_case("ai-zh") && !t.subtitle_url.is_empty())
        })
        .or_else(|| tracks.iter().find(|t| !t.subtitle_url.is_empty()))
        .or_else(|| tracks.first())
}

fn split_hms_ms(secs: f64) -> (u64, u64, u64, u64) {
    let clamped = if secs.is_finite() && secs > 0.0 {
        secs
    } else {
        0.0
    };
    let total_ms = (clamped * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let s = total_s % 60;
    let total_m = total_s / 60;
    let m = total_m % 60;
    let h = total_m / 60;
    (h, m, s, ms)
}

pub fn format_srt_timestamp(secs: f64) -> String {
    let (h, m, s, ms) = split_hms_ms(secs);
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

pub fn format_vtt_timestamp(secs: f64) -> String {
    let (h, m, s, ms) = split_hms_ms(secs);
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

pub fn format_compact_timestamp(secs: f64) -> String {
    let (h, m, s, _ms) = split_hms_ms(secs);
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

pub fn bcc_to_srt(bcc: &BccSubtitle) -> String {
    bcc.body
        .iter()
        .enumerate()
        .map(|(idx, line)| {
            format!(
                "{}\n{} --> {}\n{}\n",
                idx + 1,
                format_srt_timestamp(line.from),
                format_srt_timestamp(line.to),
                line.content.trim()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn bcc_to_vtt(bcc: &BccSubtitle) -> String {
    let mut out = String::from("WEBVTT\n\n");
    let cues = bcc
        .body
        .iter()
        .map(|line| {
            format!(
                "{} --> {}\n{}\n",
                format_vtt_timestamp(line.from),
                format_vtt_timestamp(line.to),
                line.content.trim()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    out.push_str(&cues);
    out
}

pub fn bcc_to_txt(bcc: &BccSubtitle, with_timestamps: bool) -> String {
    bcc.body
        .iter()
        .filter_map(|line| {
            let text = line.content.trim();
            if text.is_empty() {
                return None;
            }
            if with_timestamps {
                Some(format!("[{}] {text}", format_compact_timestamp(line.from)))
            } else {
                Some(text.to_string())
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn convert_bcc(bcc: &BccSubtitle, format: SubtitleFormat, with_timestamps: bool) -> String {
    match format {
        SubtitleFormat::Srt => bcc_to_srt(bcc),
        SubtitleFormat::Vtt => bcc_to_vtt(bcc),
        SubtitleFormat::Txt => bcc_to_txt(bcc, with_timestamps),
        SubtitleFormat::Json => serde_json::to_string_pretty(bcc).unwrap_or_else(|_| "{}".into()),
    }
}

pub async fn get_video_subtitles(
    client: &BiliApiClient,
    target: &str,
    page: Option<usize>,
    lang: Option<&str>,
    format: SubtitleFormat,
    list_only: bool,
) -> BiliApiResult<SubtitleOutput> {
    let (resolved, view) = fetch_raw_view(client, target).await?;
    let (page_num, cid) = select_page(&view, page.or(resolved.page))?;
    let player = fetch_player_v2_raw(client, &view.bvid, view.aid, cid).await?;

    if list_only || player.subtitles.is_empty() {
        return Ok(SubtitleOutput {
            bvid: view.bvid,
            aid: view.aid,
            cid,
            page: page_num,
            format,
            tracks: player.subtitles,
            selected_track: None,
            line_count: 0,
            content: None,
            body: None,
        });
    }

    let selected = select_subtitle_track(&player.subtitles, lang)
        .cloned()
        .ok_or_else(|| {
            BiliApiError::NotFound {
                code: -404,
                message: format!(
                    "未找到语言 `{}` 对应的字幕轨",
                    lang.unwrap_or("default")
                ),
            }
        })?;
    if selected.subtitle_url.is_empty() {
        return Err(BiliApiError::NotFound {
            code: -404,
            message: format!("字幕轨 `{}` 没有可下载的 URL（可能需要登录 Cookie）", selected.lan),
        });
    }
    let raw_bcc = client.get_text_unauth(&selected.subtitle_url).await?;
    let bcc: BccSubtitle = serde_json::from_str(&raw_bcc)?;
    let rendered = convert_bcc(&bcc, format, false);
    let line_count = bcc.body.len();
    Ok(SubtitleOutput {
        bvid: view.bvid,
        aid: view.aid,
        cid,
        page: page_num,
        format,
        tracks: player.subtitles,
        selected_track: Some(selected),
        line_count,
        content: Some(rendered),
        body: Some(bcc),
    })
}

/// AI-ready text extraction: uses subtitle transcript when available, otherwise falls back
/// cleanly to structured title + description + tags + chapters metadata.
pub async fn extract_video_text(
    client: &BiliApiClient,
    target: &str,
    page: Option<usize>,
    timestamps: bool,
) -> BiliApiResult<VideoTextReport> {
    let (resolved, view) = fetch_raw_view(client, target).await?;
    let (page_num, cid) = select_page(&view, page.or(resolved.page))?;
    let player = fetch_player_v2_raw(client, &view.bvid, view.aid, cid).await.ok();
    let tags = fetch_tags(client, &resolved, &view.bvid, view.aid)
        .await
        .into_iter()
        .map(|t| t.tag_name)
        .collect::<Vec<_>>();
    let chapters = player
        .as_ref()
        .map(|p| p.view_points.clone())
        .unwrap_or_default();

    if let Some(ref player_data) = player
        && let Some(track) = select_subtitle_track(&player_data.subtitles, None)
        && !track.subtitle_url.is_empty()
        && let Ok(raw_bcc) = client.get_text_unauth(&track.subtitle_url).await
        && let Ok(bcc) = serde_json::from_str::<BccSubtitle>(&raw_bcc)
        && !bcc.body.is_empty()
    {
        let segments = bcc
            .body
            .iter()
            .filter(|l| !l.content.trim().is_empty())
            .map(|l| TextSegment {
                from: l.from,
                to: l.to,
                timestamp: format_compact_timestamp(l.from),
                text: l.content.trim().to_string(),
            })
            .collect::<Vec<_>>();
        let text = bcc_to_txt(&bcc, timestamps);
        return Ok(VideoTextReport {
            bvid: view.bvid,
            aid: view.aid,
            cid,
            page: page_num,
            title: view.title,
            transcript_available: true,
            source: "subtitle".to_string(),
            language: Some(track.lan.clone()),
            text,
            segments,
            tags,
            chapters,
        });
    }

    // Structured fallback when no subtitle track is accessible.
    let mut sections = vec![format!("标题: {}", view.title.trim())];
    if !view.desc.trim().is_empty() {
        sections.push(format!("简介:\n{}", view.desc.trim()));
    }
    if !tags.is_empty() {
        sections.push(format!("标签: {}", tags.join(", ")));
    }
    if !chapters.is_empty() {
        let ch_lines = chapters
            .iter()
            .map(|c| format!("- [{}] {}", format_compact_timestamp(c.from as f64), c.content.trim()))
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!("章节:\n{ch_lines}"));
    }

    Ok(VideoTextReport {
        bvid: view.bvid,
        aid: view.aid,
        cid,
        page: page_num,
        title: view.title,
        transcript_available: false,
        source: "metadata_fallback".to_string(),
        language: None,
        text: sections.join("\n\n"),
        segments: Vec::new(),
        tags,
        chapters,
    })
}

pub async fn get_video_chapters(
    client: &BiliApiClient,
    target: &str,
    page: Option<usize>,
) -> BiliApiResult<ChaptersReport> {
    let (resolved, view) = fetch_raw_view(client, target).await?;
    let (page_num, cid) = select_page(&view, page.or(resolved.page))?;
    let player = fetch_player_v2_raw(client, &view.bvid, view.aid, cid).await?;
    Ok(ChaptersReport {
        bvid: view.bvid,
        aid: view.aid,
        cid,
        page: page_num,
        title: view.title,
        chapters: player.view_points,
    })
}

pub async fn get_video_summary(
    client: &BiliApiClient,
    target: &str,
    page: Option<usize>,
) -> BiliApiResult<VideoSummaryReport> {
    let (resolved, view) = fetch_raw_view(client, target).await?;
    let (page_num, cid) = select_page(&view, page.or(resolved.page))?;
    let mut params = BTreeMap::new();
    if !view.bvid.is_empty() {
        params.insert("bvid".to_string(), view.bvid.clone());
    } else if view.aid > 0 {
        params.insert("aid".to_string(), view.aid.to_string());
    }
    params.insert("cid".to_string(), cid.to_string());
    if view.owner.mid > 0 {
        params.insert("up_mid".to_string(), view.owner.mid.to_string());
    }

    let raw: RawConclusionData = client
        .get_wbi_envelope("/x/web-interface/view/conclusion/get", params)
        .await?;
    let model = raw.model_result.unwrap_or_default();
    let available = raw.code == 0 && model.result_type > 0 && (!model.summary.trim().is_empty() || !model.outline.is_empty());
    let status_message = if available {
        None
    } else if raw.code == 1 {
        Some("该视频暂不支持或尚未生成 AI 总结".into())
    } else if raw.code == -1 {
        Some("AI 总结服务暂不可用或需要登录 Cookie".into())
    } else {
        Some("当前视频无 AI 总结内容".into())
    };
    Ok(VideoSummaryReport {
        bvid: view.bvid,
        aid: view.aid,
        cid,
        page: page_num,
        title: view.title,
        available,
        result_type: model.result_type,
        summary: model.summary,
        outline: model.outline,
        stid: raw.stid,
        status_message,
    })
}

pub async fn get_related_videos(
    client: &BiliApiClient,
    target: &str,
    limit: usize,
) -> BiliApiResult<Vec<RelatedVideo>> {
    let resolved = resolve_video_target(client, target).await?;
    let mut params = BTreeMap::new();
    resolved.insert_query_params(&mut params);
    let items: Vec<RawRelatedItem> = client
        .get_envelope("/x/web-interface/archive/related", &params)
        .await?;
    Ok(items
        .into_iter()
        .take(limit)
        .map(|it| {
            let id = if !it.bvid.is_empty() {
                it.bvid.clone()
            } else {
                format!("av{}", it.aid)
            };
            RelatedVideo {
                bvid: it.bvid,
                aid: it.aid,
                title: it.title,
                desc: it.desc,
                cover: normalize_https_url(&it.pic),
                duration: it.duration,
                pubdate: it.pubdate,
                owner_name: it.owner.name,
                owner_mid: it.owner.mid,
                tname: it.tname,
                stat: it.stat,
                webpage_url: format!("https://www.bilibili.com/video/{id}"),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bilibili_api::wbi::WbiSigner;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_router_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str) -> (u16, Vec<(&'static str, String)>, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = std::sync::Arc::new(handler);
        let handle = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, headers, body) = handler(path);
                let reason = match status {
                    302 => "Found",
                    404 => "Not Found",
                    _ => "OK",
                };
                let mut head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(body.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn parses_bv_av_digits_urls_and_short_links() {
        assert_eq!(
            parse_video_target_sync("bv1xx411c7mD").unwrap(),
            ParsedTarget::Video {
                bvid: Some("BV1xx411c7mD".into()),
                aid: None,
                page: None,
                resolved_url: None,
            }
        );
        assert_eq!(
            parse_video_target_sync("av170001").unwrap(),
            ParsedTarget::Video {
                bvid: None,
                aid: Some(170001),
                page: None,
                resolved_url: None,
            }
        );
        assert_eq!(
            parse_video_target_sync("170001").unwrap(),
            ParsedTarget::Video {
                bvid: None,
                aid: Some(170001),
                page: None,
                resolved_url: None,
            }
        );
        assert_eq!(
            parse_video_target_sync("https://www.bilibili.com/video/BV1GJ411x7h7?p=3&vd_source=abc")
                .unwrap(),
            ParsedTarget::Video {
                bvid: Some("BV1GJ411x7h7".into()),
                aid: None,
                page: Some(3),
                resolved_url: Some(
                    "https://www.bilibili.com/video/BV1GJ411x7h7?p=3&vd_source=abc".into()
                ),
            }
        );
        assert_eq!(
            parse_video_target_sync("b23.tv/abcXYZ").unwrap(),
            ParsedTarget::ShortLink {
                url: "https://b23.tv/abcXYZ".into()
            }
        );
        assert!(parse_video_target_sync("https://example.com/video/BV1xx411c7mD").is_err());
        assert!(parse_video_target_sync("").is_err());
    }

    #[tokio::test]
    async fn resolves_short_link_redirect_chain_without_cookies() {
        let (base, handle) = spawn_router_server(|path| {
            if path == "/short" {
                (
                    302,
                    vec![(
                        "Location",
                        "https://www.bilibili.com/video/BV1ab411c7mD?p=2".into(),
                    )],
                    String::new(),
                )
            } else {
                (404, vec![], "missing".into())
            }
        })
        .await;

        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_allow_loopback_targets(true);
        let resolved = resolve_video_target(&client, &format!("{base}/short"))
            .await
            .unwrap();
        assert_eq!(resolved.bvid.as_deref(), Some("BV1ab411c7mD"));
        assert_eq!(resolved.page, Some(2));
        handle.abort();
    }

    #[test]
    fn converts_bcc_to_srt_vtt_and_txt() {
        let bcc = BccSubtitle {
            body: vec![
                BccLine {
                    from: 0.5,
                    to: 2.25,
                    location: Some(2),
                    content: "你好世界".into(),
                },
                BccLine {
                    from: 3661.004,
                    to: 3665.9,
                    location: Some(2),
                    content: "第二行".into(),
                },
            ],
            ..Default::default()
        };
        let srt = bcc_to_srt(&bcc);
        assert!(srt.contains("1\n00:00:00,500 --> 00:00:02,250\n你好世界"));
        assert!(srt.contains("2\n01:01:01,004 --> 01:01:05,900\n第二行"));

        let vtt = bcc_to_vtt(&bcc);
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:00:00.500 --> 00:00:02.250\n你好世界"));

        let txt_ts = bcc_to_txt(&bcc, true);
        assert_eq!(txt_ts, "[00:00] 你好世界\n[01:01:01] 第二行");
        assert_eq!(bcc_to_txt(&bcc, false), "你好世界\n第二行");
    }

    #[tokio::test]
    async fn fetches_detail_summary_and_text_fallback() {
        let base_holder = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let base_for_srv = base_holder.clone();
        let (base, handle) = spawn_router_server(move |path| {
            let srv_base = base_for_srv.lock().unwrap().clone();
            let json_hdr = vec![("Content-Type", "application/json".to_string())];
            if path.starts_with("/x/web-interface/view/detail/tag") {
                (
                    200,
                    json_hdr,
                    r#"{"code":0,"data":[{"tag_id":1,"tag_name":"Rust"},{"tag_id":2,"tag_name":"CLI"}]}"#.into(),
                )
            } else if path.starts_with("/x/web-interface/view/conclusion/get") {
                (
                    200,
                    json_hdr,
                    r#"{"code":0,"data":{"code":0,"stid":"s1","model_result":{"result_type":2,"summary":"这是一段AI总结","outline":[{"title":"开场","timestamp":0,"part_outline":[{"timestamp":10,"content":"介绍背景"}]}]}}}"#.into(),
                )
            } else if path.starts_with("/x/web-interface/view") {
                (
                    200,
                    json_hdr,
                    r#"{"code":0,"data":{"bvid":"BV1test12345","aid":42,"cid":999,"title":"测试视频","desc":"详细简介","pic":"//i0.hdslb.com/cover.jpg","tid":188,"tname":"科技","duration":120,"pubdate":1700000000,"ctime":1700000000,"owner":{"mid":777,"name":"测试UP"},"stat":{"view":1000,"like":100,"coin":50,"favorite":25,"share":10,"reply":5,"danmaku":10},"pages":[{"cid":999,"page":1,"part":"P1","duration":120}]}}"#.into(),
                )
            } else if path.starts_with("/x/player/wbi/v2") {
                (
                    200,
                    json_hdr,
                    format!(
                        r#"{{"code":0,"data":{{"subtitle":{{"subtitles":[{{"id":1,"lan":"ai-zh","lan_doc":"中文（自动生成）","subtitle_url":"{srv_base}/sub.json"}}]}},"view_points":[{{"type":2,"from":0,"to":60,"content":"第一章"}}]}}}} "#
                    ),
                )
            } else if path == "/sub.json" {
                (
                    200,
                    json_hdr,
                    r#"{"body":[{"from":1.0,"to":3.0,"content":"大家好"}]}"#.into(),
                )
            } else if path.starts_with("/x/player/online/total") {
                (
                    200,
                    json_hdr,
                    r#"{"code":0,"data":{"total":"123","count":"45"}}"#.into(),
                )
            } else {
                (404, json_hdr, r#"{"code":-404,"message":"not found"}"#.into())
            }
        })
        .await;
        *base_holder.lock().unwrap() = base.clone();

        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(base)
            .with_wbi_signer(WbiSigner::with_fixed_key("ea1db124af3c7062474693fa704f4ff8").with_fixed_timestamp(1702204169))
            .with_fetch_guest_buvid(false)
            .with_allow_loopback_targets(true);

        let detail = get_video_detail(&client, "BV1test12345").await.unwrap();
        assert_eq!(detail.title, "测试视频");
        assert_eq!(detail.cover, "https://i0.hdslb.com/cover.jpg");
        assert_eq!(detail.tags.len(), 2);

        let stats = get_video_stats(&client, "BV1test12345").await.unwrap();
        assert_eq!(stats.online_total.as_deref(), Some("123"));
        assert!((stats.engagement_rate - 20.0).abs() < 0.01);

        let sub = get_video_subtitles(&client, "BV1test12345", None, None, SubtitleFormat::Srt, false)
            .await
            .unwrap();
        assert_eq!(sub.line_count, 1);
        assert!(sub.content.unwrap().contains("大家好"));

        let text = extract_video_text(&client, "BV1test12345", None, true)
            .await
            .unwrap();
        assert!(text.transcript_available);
        assert_eq!(text.text, "[00:01] 大家好");

        let summary = get_video_summary(&client, "BV1test12345", None)
            .await
            .unwrap();
        assert!(summary.available);
        assert_eq!(summary.summary, "这是一段AI总结");
        assert_eq!(summary.outline.len(), 1);

        handle.abort();
    }

    #[tokio::test]
    async fn text_extraction_falls_back_to_metadata_without_subtitles() {
        let (base, handle) = spawn_router_server(|path| {
            let json_hdr = vec![("Content-Type", "application/json".to_string())];
            if path.starts_with("/x/web-interface/view/detail/tag") {
                (200, json_hdr, r#"{"code":0,"data":[{"tag_id":1,"tag_name":"教程"}]}"#.into())
            } else if path.starts_with("/x/web-interface/view") {
                (
                    200,
                    json_hdr,
                    r#"{"code":0,"data":{"bvid":"BV1nosub1234","aid":7,"cid":88,"title":"无字幕视频","desc":"简介内容","pic":"","tid":36,"tname":"知识","duration":60,"pubdate":0,"ctime":0,"owner":{"mid":1,"name":"UP"},"stat":{},"pages":[{"cid":88,"page":1,"part":"P1","duration":60}]}}"#.into(),
                )
            } else if path.starts_with("/x/player/wbi/v2") {
                (
                    200,
                    json_hdr,
                    r#"{"code":0,"data":{"subtitle":{"subtitles":[]},"view_points":[{"type":2,"from":15,"to":45,"content":"重点讲解"}]}}"#.into(),
                )
            } else {
                (404, json_hdr, r#"{"code":-404,"message":"not found"}"#.into())
            }
        })
        .await;

        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(base)
            .with_wbi_signer(WbiSigner::with_fixed_key("ea1db124af3c7062474693fa704f4ff8"))
            .with_fetch_guest_buvid(false);

        let report = extract_video_text(&client, "BV1nosub1234", None, true)
            .await
            .unwrap();
        assert!(!report.transcript_available);
        assert_eq!(report.source, "metadata_fallback");
        assert!(report.text.contains("简介内容"));
        assert!(report.text.contains("教程"));
        assert!(report.text.contains("[00:15] 重点讲解"));

        handle.abort();
    }

    #[test]
    fn subtitle_track_selection_prefers_human_chinese_then_ai_zh() {
        let tracks = vec![
            SubtitleTrack {
                id: 1,
                lan: "ai-zh".into(),
                lan_doc: "中文（自动生成）".into(),
                is_lock: false,
                subtitle_url: "https://example.com/ai.json".into(),
                ai_type: Some(1),
                ai_status: Some(2),
            },
            SubtitleTrack {
                id: 2,
                lan: "en-US".into(),
                lan_doc: "English".into(),
                is_lock: false,
                subtitle_url: "https://example.com/en.json".into(),
                ai_type: None,
                ai_status: None,
            },
            SubtitleTrack {
                id: 3,
                lan: "zh-CN".into(),
                lan_doc: "中文（简体）".into(),
                is_lock: false,
                subtitle_url: "https://example.com/zh.json".into(),
                ai_type: None,
                ai_status: None,
            },
        ];
        assert_eq!(select_subtitle_track(&tracks, None).unwrap().lan, "zh-CN");
        assert_eq!(select_subtitle_track(&tracks, Some("en")).unwrap().lan, "en-US");
        assert_eq!(select_subtitle_track(&tracks, Some("ai-zh")).unwrap().lan, "ai-zh");
    }

    #[tokio::test]
    async fn summary_unavailable_and_invalid_page_handled_gracefully() {
        let (base, handle) = spawn_router_server(|path| {
            let json_hdr = vec![("Content-Type", "application/json".to_string())];
            if path.starts_with("/x/web-interface/view/conclusion/get") {
                (200, json_hdr, r#"{"code":0,"data":{"code":1,"model_result":{"result_type":0,"summary":"","outline":[]}}}"#.into())
            } else if path.starts_with("/x/web-interface/view") {
                (200, json_hdr, r#"{"code":0,"data":{"bvid":"BV1onepage","aid":10,"cid":55,"title":"单P视频","desc":"","pic":"","tid":1,"tname":"动画","duration":10,"pubdate":0,"ctime":0,"owner":{"mid":5,"name":"U"},"stat":{},"pages":[{"cid":55,"page":1,"part":"P1","duration":10}]}}"#.into())
            } else {
                (404, json_hdr, r#"{"code":-404,"message":"not found"}"#.into())
            }
        })
        .await;

        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(base)
            .with_wbi_signer(WbiSigner::with_fixed_key("ea1db124af3c7062474693fa704f4ff8"))
            .with_fetch_guest_buvid(false);

        let sum = get_video_summary(&client, "BV1onepage", None).await.unwrap();
        assert!(!sum.available);
        assert!(sum.status_message.is_some());

        let err = get_video_chapters(&client, "BV1onepage", Some(9))
            .await
            .unwrap_err();
        assert!(matches!(err, BiliApiError::NotFound { .. }));
        handle.abort();
    }

    #[test]
    fn deserializes_explicit_null_outline_view_points_subtitles_and_staff() {
        let player: RawPlayerV2 =
            serde_json::from_str(r#"{"subtitle":{"subtitles":null},"view_points":null}"#).unwrap();
        assert!(player.view_points.is_empty());
        assert!(player.subtitle.unwrap().subtitles.is_empty());

        let concl: RawConclusionData = serde_json::from_str(
            r#"{"code":0,"model_result":{"result_type":1,"summary":null,"outline":null}}"#,
        )
        .unwrap();
        let model = concl.model_result.unwrap();
        assert_eq!(model.summary, "");
        assert!(model.outline.is_empty());

        let section: SummarySection =
            serde_json::from_str(r#"{"title":null,"timestamp":null,"part_outline":null}"#).unwrap();
        assert_eq!(section.title, "");
        assert!(section.part_outline.is_empty());

        let view: RawViewData =
            serde_json::from_str(r#"{"bvid":"BV1x","staff":null,"pages":null,"owner":null,"stat":null}"#)
                .unwrap();
        assert!(view.staff.is_empty());
        assert!(view.pages.is_empty());
    }
}
