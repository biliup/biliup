//! Search & trending discovery APIs (`wbi/search/type`, `wbi/search/all/v2`,
//! hot search, suggestions, popular, ranking/v2, weekly series, precious, similar).

use crate::bilibili_api::video_info::{get_related_videos, get_video_detail};
use crate::bilibili_api::wbi::{
    BiliApiClient, BiliApiError, BiliApiResult, deserialize_null_default, normalize_https_url,
};
use chrono::{Duration as ChronoDuration, FixedOffset, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchType {
    Video,
    User,
    Live,
    Article,
    Dynamic,
    Bangumi,
    Media,
    All,
}

impl SearchType {
    pub fn api_value(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::User => "bili_user",
            Self::Live => "live",
            Self::Article => "article",
            Self::Dynamic => "article",
            Self::Bangumi => "media_bangumi",
            Self::Media => "media_ft",
            Self::All => "all",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::User => "user",
            Self::Live => "live",
            Self::Article => "article",
            Self::Dynamic => "dynamic",
            Self::Bangumi => "bangumi",
            Self::Media => "media",
            Self::All => "all",
        }
    }
}

/// Strips HTML tags (such as `<em class="keyword">...</em>`) and decodes common HTML entities.
pub fn strip_html_tags(input: &str) -> String {
    let mut no_tags = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => no_tags.push(ch),
            _ => {}
        }
    }
    decode_html_entities(&no_tags)
}

fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(semi) = after.find(';')
            && semi <= 12
        {
            let entity = &after[1..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

/// Resolves a category name (English/Chinese alias) or numeric TID into a Bilibili `tid`/`rid`.
pub fn resolve_category_tid(input: &str) -> BiliApiResult<u32> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    if let Ok(tid) = trimmed.parse::<u32>() {
        return Ok(tid);
    }
    let lower = trimmed.to_ascii_lowercase();
    let tid = match lower.as_str() {
        "all" | "全部" | "全站" => 0,
        "douga" | "animation" | "anime" | "动画" => 1,
        "music" | "音乐" => 3,
        "dance" | "舞蹈" => 129,
        "game" | "games" | "游戏" => 4,
        "knowledge" | "知识" => 36,
        "technology" | "tech" | "科技" => 188,
        "sports" | "sport" | "运动" => 234,
        "car" | "cars" | "汽车" => 223,
        "life" | "生活" => 160,
        "food" | "美食" => 211,
        "animal" | "animals" | "动物圈" => 217,
        "kichiku" | "鬼畜" => 119,
        "fashion" | "时尚" => 155,
        "ent" | "entertainment" | "娱乐" => 5,
        "cinephile" | "film" | "movie" | "影视" => 181,
        "bangumi" | "番剧" => 13,
        "guochuang" | "国创" => 167,
        "documentary" | "纪录片" => 177,
        _ => {
            return Err(BiliApiError::InvalidInput(format!(
                "未知分区名 `{trimmed}`，可使用数字 TID 或别名（如 technology/科技, knowledge/知识, game/游戏, life/生活, music/音乐, cinephile/影视, all/全部）"
            )));
        }
    };
    Ok(tid)
}

/// Normalizes user-supplied `--order` values to Bilibili search API order identifiers.
pub fn normalize_search_order(order: &str) -> BiliApiResult<&'static str> {
    let lower = order.trim().to_ascii_lowercase();
    match lower.as_str() {
        "totalrank" | "default" | "comprehensive" => Ok("totalrank"),
        "click" | "plays" | "play" | "view" | "views" => Ok("click"),
        "pubdate" | "new" | "latest" | "time" => Ok("pubdate"),
        "dm" | "danmaku" => Ok("dm"),
        "stow" | "fav" | "favorite" | "favorites" => Ok("stow"),
        "fans" | "follower" | "followers" => Ok("fans"),
        "lv" | "level" => Ok("level"),
        "scores" => Ok("scores"),
        "attention" => Ok("attention"),
        "online" => Ok("online"),
        "live_time" => Ok("live_time"),
        "0" => Ok("0"),
        _ => Err(BiliApiError::InvalidInput(format!(
            "不支持的排序方式 `{order}`"
        ))),
    }
}

/// Maps `--duration` filter strings to Bilibili search API duration bucket (`0..=4`).
pub fn normalize_duration_filter(input: &str) -> BiliApiResult<u8> {
    let lower = input.trim().to_ascii_lowercase();
    match lower.as_str() {
        "0" | "all" | "全部" => Ok(0),
        "1" | "short" | "<10" | "0-10" | "10m" => Ok(1),
        "2" | "medium" | "10-30" | "10-30m" => Ok(2),
        "3" | "long" | "30-60" | "30-60m" => Ok(3),
        "4" | "xl" | ">60" | "60+" | "60m+" => Ok(4),
        _ => Err(BiliApiError::InvalidInput(format!(
            "不支持的时长筛选 `{input}`（可选: all/0, <10/1, 10-30/2, 30-60/3, >60/4）"
        ))),
    }
}

/// Parses a Unix timestamp (seconds), RFC3339 timestamp, or `YYYY-MM-DD` date (Asia/Shanghai UTC+8).
pub fn parse_date_to_timestamp(input: &str, end_of_day: bool) -> BiliApiResult<i64> {
    let trimmed = input.trim();
    if let Ok(ts) = trimmed.parse::<i64>() {
        return Ok(ts);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.timestamp());
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let tz = FixedOffset::east_opt(8 * 3600).expect("valid UTC+8 offset");
        let naive_dt = if end_of_day {
            date.and_hms_opt(23, 59, 59)
        } else {
            date.and_hms_opt(0, 0, 0)
        }
        .ok_or_else(|| BiliApiError::InvalidInput(format!("无效日期 `{trimmed}`")))?;
        let dt = tz
            .from_local_datetime(&naive_dt)
            .single()
            .ok_or_else(|| BiliApiError::InvalidInput(format!("无效本地日期 `{trimmed}`")))?;
        return Ok(dt.timestamp());
    }
    Err(BiliApiError::InvalidInput(format!(
        "无法解析时间 `{trimmed}`（支持 Unix 秒时间戳、RFC3339 或 YYYY-MM-DD）"
    )))
}

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub keyword: String,
    pub search_type: SearchType,
    pub order: Option<String>,
    pub duration: Option<u8>,
    pub tid: Option<u32>,
    pub days: Option<u32>,
    pub pubtime_begin_s: Option<i64>,
    pub pubtime_end_s: Option<i64>,
    pub page: u32,
    pub page_size: u32,
}

impl SearchQuery {
    pub fn new(search_type: SearchType, keyword: impl Into<String>) -> Self {
        Self {
            keyword: keyword.into(),
            search_type,
            order: None,
            duration: None,
            tid: None,
            days: None,
            pubtime_begin_s: None,
            pubtime_end_s: None,
            page: 1,
            page_size: 20,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchItem {
    pub kind: String,
    pub id: String,
    pub title: String,
    pub description: String,
    pub author: String,
    pub uid: Option<u64>,
    pub url: String,
    pub cover: String,
    pub duration: Option<String>,
    pub play_count: Option<u64>,
    pub danmaku_count: Option<u64>,
    pub like_count: Option<u64>,
    pub favorite_count: Option<u64>,
    pub fans: Option<u64>,
    pub pubdate: Option<i64>,
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub search_type: String,
    pub keyword: String,
    pub page: u32,
    pub page_size: u32,
    pub num_results: u64,
    pub num_pages: u64,
    pub items: Vec<SearchItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grouped: Option<BTreeMap<String, Vec<SearchItem>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotSearchItem {
    pub position: usize,
    pub keyword: String,
    pub show_name: String,
    pub icon: String,
    pub heat_score: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuggestItem {
    pub value: String,
    pub name: String,
    pub term: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrendingVideo {
    pub bvid: String,
    pub aid: u64,
    pub title: String,
    pub desc: String,
    pub cover: String,
    pub duration: u64,
    pub pubdate: i64,
    pub tname: String,
    pub owner_name: String,
    pub owner_mid: u64,
    pub view: u64,
    pub danmaku: u64,
    pub reply: u64,
    pub favorite: u64,
    pub coin: u64,
    pub share: u64,
    pub like: u64,
    pub rcmd_reason: Option<String>,
    pub score: Option<u64>,
    pub webpage_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrendingPage {
    pub page: u32,
    pub page_size: u32,
    pub no_more: bool,
    pub items: Vec<TrendingVideo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeeklySeriesMeta {
    pub number: u32,
    pub subject: String,
    pub name: String,
    pub status: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeeklyIssue {
    pub number: u32,
    pub name: String,
    pub subject: String,
    pub label: String,
    pub reminder: String,
    pub items: Vec<TrendingVideo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimilarVideoItem {
    pub bvid: String,
    pub aid: u64,
    pub title: String,
    pub owner_name: String,
    pub tname: String,
    pub duration: u64,
    pub view: u64,
    pub like: u64,
    pub similarity_score: f64,
    pub webpage_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimilarResult {
    pub source_id: String,
    pub source_title: String,
    pub source_tags: Vec<String>,
    pub items: Vec<SimilarVideoItem>,
}

fn as_u64_flex(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    if let Some(u) = v.as_u64() {
        return Some(u);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<u64>().ok();
    }
    None
}

fn as_str_clean(v: Option<&Value>) -> String {
    v.and_then(Value::as_str)
        .map(strip_html_tags)
        .unwrap_or_default()
}

fn parse_search_item(kind: &str, raw: &Value) -> SearchItem {
    match kind {
        "video" => {
            let bvid = raw
                .get("bvid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let aid = as_u64_flex(raw.get("aid")).unwrap_or(0);
            let id = if !bvid.is_empty() {
                bvid.clone()
            } else {
                format!("av{aid}")
            };
            let tags = raw
                .get("tag")
                .and_then(Value::as_str)
                .map(|t| {
                    t.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            SearchItem {
                kind: "video".into(),
                id: id.clone(),
                title: as_str_clean(raw.get("title")),
                description: as_str_clean(raw.get("description")),
                author: as_str_clean(raw.get("author")),
                uid: as_u64_flex(raw.get("mid")),
                url: raw
                    .get("arcurl")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(normalize_https_url)
                    .unwrap_or_else(|| format!("https://www.bilibili.com/video/{id}")),
                cover: raw
                    .get("pic")
                    .and_then(Value::as_str)
                    .map(normalize_https_url)
                    .unwrap_or_default(),
                duration: raw
                    .get("duration")
                    .and_then(Value::as_str)
                    .map(String::from),
                play_count: as_u64_flex(raw.get("play")),
                danmaku_count: as_u64_flex(raw.get("video_review").or_else(|| raw.get("danmaku"))),
                like_count: as_u64_flex(raw.get("like")),
                favorite_count: as_u64_flex(raw.get("favorites")),
                fans: None,
                pubdate: raw.get("pubdate").and_then(Value::as_i64),
                tags,
                score: None,
            }
        }
        "bili_user" | "user" => {
            let mid = as_u64_flex(raw.get("mid")).unwrap_or(0);
            SearchItem {
                kind: "user".into(),
                id: mid.to_string(),
                title: as_str_clean(raw.get("uname")),
                description: as_str_clean(raw.get("usign")),
                author: as_str_clean(raw.get("uname")),
                uid: (mid > 0).then_some(mid),
                url: format!("https://space.bilibili.com/{mid}"),
                cover: raw
                    .get("upic")
                    .and_then(Value::as_str)
                    .map(normalize_https_url)
                    .unwrap_or_default(),
                duration: None,
                play_count: as_u64_flex(raw.get("videos")),
                danmaku_count: None,
                like_count: None,
                favorite_count: None,
                fans: as_u64_flex(raw.get("fans")),
                pubdate: None,
                tags: Vec::new(),
                score: None,
            }
        }
        "live_room" | "live" => {
            let roomid = as_u64_flex(raw.get("roomid")).unwrap_or(0);
            let uid = as_u64_flex(raw.get("uid"));
            let tags = raw
                .get("tags")
                .and_then(Value::as_str)
                .map(|t| {
                    t.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            SearchItem {
                kind: "live".into(),
                id: roomid.to_string(),
                title: as_str_clean(raw.get("title")),
                description: as_str_clean(raw.get("cate_name")),
                author: as_str_clean(raw.get("uname")),
                uid,
                url: format!("https://live.bilibili.com/{roomid}"),
                cover: raw
                    .get("user_cover")
                    .or_else(|| raw.get("cover"))
                    .and_then(Value::as_str)
                    .map(normalize_https_url)
                    .unwrap_or_default(),
                duration: None,
                play_count: as_u64_flex(raw.get("online")),
                danmaku_count: None,
                like_count: None,
                favorite_count: None,
                fans: as_u64_flex(raw.get("attentions")),
                pubdate: None,
                tags,
                score: None,
            }
        }
        "live_user" => {
            let roomid = as_u64_flex(raw.get("roomid")).unwrap_or(0);
            let uid = as_u64_flex(raw.get("uid"));
            SearchItem {
                kind: "live_user".into(),
                id: roomid.to_string(),
                title: as_str_clean(raw.get("uname")),
                description: as_str_clean(raw.get("cate_name")),
                author: as_str_clean(raw.get("uname")),
                uid,
                url: format!("https://live.bilibili.com/{roomid}"),
                cover: raw
                    .get("uface")
                    .and_then(Value::as_str)
                    .map(normalize_https_url)
                    .unwrap_or_default(),
                duration: None,
                play_count: None,
                danmaku_count: None,
                like_count: None,
                favorite_count: None,
                fans: as_u64_flex(raw.get("attentions")),
                pubdate: None,
                tags: Vec::new(),
                score: None,
            }
        }
        "article" => {
            let id = as_u64_flex(raw.get("id")).unwrap_or(0);
            SearchItem {
                kind: "article".into(),
                id: format!("cv{id}"),
                title: as_str_clean(raw.get("title")),
                description: as_str_clean(raw.get("desc")),
                author: as_str_clean(raw.get("author").or_else(|| raw.get("uname"))),
                uid: as_u64_flex(raw.get("mid")),
                url: format!("https://www.bilibili.com/read/cv{id}"),
                cover: raw
                    .get("image_urls")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                    .map(normalize_https_url)
                    .unwrap_or_default(),
                duration: None,
                play_count: as_u64_flex(raw.get("view")),
                danmaku_count: as_u64_flex(raw.get("reply")),
                like_count: as_u64_flex(raw.get("like")),
                favorite_count: None,
                fans: None,
                pubdate: raw.get("pub_time").and_then(Value::as_i64),
                tags: Vec::new(),
                score: None,
            }
        }
        "media_bangumi" | "media_ft" => {
            let season_id = as_u64_flex(raw.get("season_id")).unwrap_or(0);
            let media_id = as_u64_flex(raw.get("media_id")).unwrap_or(season_id);
            SearchItem {
                kind: if kind == "media_bangumi" {
                    "bangumi".into()
                } else {
                    "media".into()
                },
                id: format!("ss{season_id}"),
                title: as_str_clean(raw.get("title")),
                description: as_str_clean(raw.get("desc")),
                author: as_str_clean(raw.get("staff")),
                uid: None,
                url: raw
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(normalize_https_url)
                    .unwrap_or_else(|| format!("https://www.bilibili.com/bangumi/media/md{media_id}")),
                cover: raw
                    .get("cover")
                    .and_then(Value::as_str)
                    .map(normalize_https_url)
                    .unwrap_or_default(),
                duration: None,
                play_count: None,
                danmaku_count: None,
                like_count: None,
                favorite_count: None,
                fans: None,
                pubdate: raw.get("pubtime").and_then(Value::as_i64),
                tags: raw
                    .get("styles")
                    .and_then(Value::as_str)
                    .map(|s| vec![s.to_string()])
                    .unwrap_or_default(),
                score: raw
                    .get("media_score")
                    .and_then(|s| s.get("score"))
                    .and_then(Value::as_f64),
            }
        }
        other => {
            let id = raw
                .get("id")
                .or_else(|| raw.get("dyn_id_str"))
                .or_else(|| raw.get("bvid"))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            SearchItem {
                kind: other.to_string(),
                id,
                title: as_str_clean(raw.get("title").or_else(|| raw.get("name"))),
                description: as_str_clean(raw.get("desc").or_else(|| raw.get("description"))),
                author: as_str_clean(raw.get("author").or_else(|| raw.get("uname"))),
                uid: as_u64_flex(raw.get("mid").or_else(|| raw.get("uid"))),
                url: raw
                    .get("url")
                    .and_then(Value::as_str)
                    .map(normalize_https_url)
                    .unwrap_or_default(),
                cover: raw
                    .get("cover")
                    .or_else(|| raw.get("pic"))
                    .and_then(Value::as_str)
                    .map(normalize_https_url)
                    .unwrap_or_default(),
                duration: None,
                play_count: as_u64_flex(raw.get("view").or_else(|| raw.get("play"))),
                danmaku_count: None,
                like_count: as_u64_flex(raw.get("like")),
                favorite_count: None,
                fans: None,
                pubdate: raw.get("pubdate").and_then(Value::as_i64),
                tags: Vec::new(),
                score: None,
            }
        }
    }
}

pub async fn search(client: &BiliApiClient, query: &SearchQuery) -> BiliApiResult<SearchResult> {
    let keyword = query.keyword.trim();
    if keyword.is_empty() {
        return Err(BiliApiError::InvalidInput("搜索关键词不能为空".into()));
    }

    let mut params = BTreeMap::new();
    params.insert("keyword".to_string(), keyword.to_string());
    params.insert("page".to_string(), query.page.max(1).to_string());
    params.insert("page_size".to_string(), query.page_size.clamp(1, 50).to_string());

    if let Some(ref order) = query.order {
        let norm = normalize_search_order(order)?;
        params.insert("order".to_string(), norm.to_string());
    }
    if let Some(duration) = query.duration {
        params.insert("duration".to_string(), duration.to_string());
    }
    if let Some(tid) = query.tid
        && tid > 0
    {
        params.insert("tids".to_string(), tid.to_string());
    }

    let (begin_s, end_s) = match (query.pubtime_begin_s, query.pubtime_end_s, query.days) {
        (Some(b), Some(e), _) => (Some(b), Some(e)),
        (Some(b), None, _) => (Some(b), None),
        (None, Some(e), _) => (None, Some(e)),
        (None, None, Some(days)) if days > 0 => {
            let now = Utc::now();
            let begin = now - ChronoDuration::days(i64::from(days));
            (Some(begin.timestamp()), Some(now.timestamp()))
        }
        _ => (None, None),
    };
    if let Some(b) = begin_s {
        params.insert("pubtime_begin_s".to_string(), b.to_string());
    }
    if let Some(e) = end_s {
        params.insert("pubtime_end_s".to_string(), e.to_string());
    }

    if query.search_type == SearchType::All {
        let data: Value = client
            .get_wbi_envelope("/x/web-interface/wbi/search/all/v2", params)
            .await?;
        let num_results = as_u64_flex(data.get("numResults")).unwrap_or(0);
        let num_pages = as_u64_flex(data.get("numPages")).unwrap_or(0);
        let mut items = Vec::new();
        let mut grouped: BTreeMap<String, Vec<SearchItem>> = BTreeMap::new();
        if let Some(groups) = data.get("result").and_then(Value::as_array) {
            for group in groups {
                let rtype = group
                    .get("result_type")
                    .and_then(Value::as_str)
                    .unwrap_or("other");
                if let Some(arr) = group.get("data").and_then(Value::as_array) {
                    let parsed: Vec<SearchItem> = arr
                        .iter()
                        .map(|raw| parse_search_item(rtype, raw))
                        .collect();
                    if !parsed.is_empty() {
                        items.extend(parsed.clone());
                        grouped.entry(rtype.to_string()).or_default().extend(parsed);
                    }
                }
            }
        }
        return Ok(SearchResult {
            search_type: query.search_type.label().into(),
            keyword: keyword.to_string(),
            page: query.page.max(1),
            page_size: query.page_size.clamp(1, 50),
            num_results,
            num_pages,
            items,
            grouped: Some(grouped),
        });
    }

    params.insert(
        "search_type".to_string(),
        query.search_type.api_value().to_string(),
    );
    let data: Value = client
        .get_wbi_envelope("/x/web-interface/wbi/search/type", params)
        .await?;
    let num_results = as_u64_flex(data.get("numResults")).unwrap_or(0);
    let num_pages = as_u64_flex(data.get("numPages")).unwrap_or(0);
    let api_type = query.search_type.api_value();
    let mut items = Vec::new();

    match data.get("result") {
        Some(Value::Array(arr)) => {
            for raw in arr {
                let item_type = raw
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or(api_type);
                items.push(parse_search_item(item_type, raw));
            }
        }
        Some(Value::Object(obj)) => {
            // `search_type=live` returns `{ live_room: [...], live_user: [...] }`.
            if let Some(Value::Array(rooms)) = obj.get("live_room") {
                for raw in rooms {
                    items.push(parse_search_item("live_room", raw));
                }
            }
            if let Some(Value::Array(users)) = obj.get("live_user") {
                for raw in users {
                    items.push(parse_search_item("live_user", raw));
                }
            }
        }
        _ => {}
    }

    Ok(SearchResult {
        search_type: query.search_type.label().into(),
        keyword: keyword.to_string(),
        page: query.page.max(1),
        page_size: query.page_size.clamp(1, 50),
        num_results,
        num_pages,
        items,
        grouped: None,
    })
}

pub async fn search_hot(client: &BiliApiClient, limit: usize) -> BiliApiResult<Vec<HotSearchItem>> {
    let mut params = BTreeMap::new();
    params.insert("limit".to_string(), limit.clamp(1, 50).to_string());
    let data: Value = client
        .get_wbi_envelope("/x/web-interface/wbi/search/square", params)
        .await?;
    let list = data
        .get("trending")
        .and_then(|t| t.get("list"))
        .and_then(Value::as_array)
        .or_else(|| data.get("list").and_then(Value::as_array));

    let Some(arr) = list else {
        return Ok(Vec::new());
    };
    Ok(arr
        .iter()
        .take(limit)
        .enumerate()
        .map(|(idx, item)| HotSearchItem {
            position: as_u64_flex(item.get("position"))
                .and_then(|p| usize::try_from(p).ok())
                .unwrap_or(idx + 1),
            keyword: item
                .get("keyword")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            show_name: item
                .get("show_name")
                .or_else(|| item.get("keyword"))
                .and_then(Value::as_str)
                .map(strip_html_tags)
                .unwrap_or_default(),
            icon: item
                .get("icon")
                .and_then(Value::as_str)
                .map(normalize_https_url)
                .unwrap_or_default(),
            heat_score: as_u64_flex(item.get("heat_score")),
        })
        .collect())
}

pub async fn search_suggest(client: &BiliApiClient, term: &str) -> BiliApiResult<Vec<SuggestItem>> {
    let term = term.trim();
    if term.is_empty() {
        return Err(BiliApiError::InvalidInput("联想词不能为空".into()));
    }
    let mut params = BTreeMap::new();
    params.insert("term".to_string(), term.to_string());
    params.insert("main_ver".to_string(), "v1".to_string());
    let url = format!("{}/main/suggest", client.suggest_base().trim_end_matches('/'));
    let raw = client.get_raw_json(&url, &params).await?;
    let code = raw.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        return Err(BiliApiError::from_code(
            code,
            raw.get("message").and_then(Value::as_str).unwrap_or("suggest error"),
            "/main/suggest",
        ));
    }
    let tags = raw
        .get("result")
        .and_then(|r| r.get("tag"))
        .and_then(Value::as_array)
        .or_else(|| raw.get("data").and_then(|d| d.get("tag")).and_then(Value::as_array));
    let Some(arr) = tags else {
        return Ok(Vec::new());
    };
    Ok(arr
        .iter()
        .map(|it| SuggestItem {
            value: as_str_clean(it.get("value")),
            name: as_str_clean(it.get("name").or_else(|| it.get("value"))),
            term: as_str_clean(it.get("term").or_else(|| it.get("value"))),
        })
        .collect())
}

#[derive(Deserialize)]
struct RawTrendingVideo {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    bvid: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    aid: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    title: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    desc: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pic: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    duration: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pubdate: i64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    tname: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    owner: RawOwner,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    stat: RawStat,
    #[serde(default)]
    rcmd_reason: Option<RawRcmdReason>,
    #[serde(default)]
    score: Option<u64>,
}

#[derive(Deserialize, Default)]
struct RawOwner {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    mid: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
}

#[derive(Deserialize, Default)]
struct RawStat {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    view: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    danmaku: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    reply: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    favorite: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    coin: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    share: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    like: u64,
}

#[derive(Deserialize)]
struct RawRcmdReason {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    content: String,
}

impl From<RawTrendingVideo> for TrendingVideo {
    fn from(v: RawTrendingVideo) -> Self {
        let id = if !v.bvid.is_empty() {
            v.bvid.clone()
        } else {
            format!("av{}", v.aid)
        };
        Self {
            bvid: v.bvid,
            aid: v.aid,
            title: strip_html_tags(&v.title),
            desc: v.desc,
            cover: normalize_https_url(&v.pic),
            duration: v.duration,
            pubdate: v.pubdate,
            tname: v.tname,
            owner_name: v.owner.name,
            owner_mid: v.owner.mid,
            view: v.stat.view,
            danmaku: v.stat.danmaku,
            reply: v.stat.reply,
            favorite: v.stat.favorite,
            coin: v.stat.coin,
            share: v.stat.share,
            like: v.stat.like,
            rcmd_reason: v
                .rcmd_reason
                .map(|r| r.content)
                .filter(|s| !s.trim().is_empty()),
            score: v.score,
            webpage_url: format!("https://www.bilibili.com/video/{id}"),
        }
    }
}

#[derive(Deserialize)]
struct RawPopularPage {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    list: Vec<RawTrendingVideo>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    no_more: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct RawPreciousPage {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    list: Vec<RawTrendingVideo>,
    #[serde(default = "default_true")]
    no_more: bool,
}

#[derive(Deserialize)]
struct RawRankData {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    list: Vec<RawTrendingVideo>,
}

#[derive(Deserialize)]
struct RawSeriesListData {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    list: Vec<WeeklySeriesMeta>,
}

#[derive(Deserialize)]
struct RawSeriesOneData {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    config: RawSeriesConfig,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    reminder: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    list: Vec<RawTrendingVideo>,
}

#[derive(Deserialize, Default)]
struct RawSeriesConfig {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    number: u32,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    subject: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    label: String,
}

pub async fn trending_hot(
    client: &BiliApiClient,
    page: u32,
    page_size: u32,
) -> BiliApiResult<TrendingPage> {
    let mut params = BTreeMap::new();
    let pn = page.max(1);
    let ps = page_size.clamp(1, 50);
    params.insert("pn".to_string(), pn.to_string());
    params.insert("ps".to_string(), ps.to_string());
    let raw: RawPopularPage = client
        .get_envelope("/x/web-interface/popular", &params)
        .await?;
    Ok(TrendingPage {
        page: pn,
        page_size: ps,
        no_more: raw.no_more,
        items: raw.list.into_iter().map(TrendingVideo::from).collect(),
    })
}

pub async fn trending_rank(
    client: &BiliApiClient,
    category: Option<&str>,
    rank_type: &str,
) -> BiliApiResult<Vec<TrendingVideo>> {
    let rid = match category {
        Some(cat) if !cat.trim().is_empty() => resolve_category_tid(cat)?,
        _ => 0,
    };
    let mut params = BTreeMap::new();
    params.insert("rid".to_string(), rid.to_string());
    let rt = match rank_type.trim().to_ascii_lowercase().as_str() {
        "" | "all" => "all",
        "origin" => "origin",
        "rookie" => "rookie",
        other => {
            return Err(BiliApiError::InvalidInput(format!(
                "不支持的排行榜类型 `{other}`（可选: all/origin/rookie）"
            )));
        }
    };
    params.insert("type".to_string(), rt.to_string());
    let raw: RawRankData = client
        .get_wbi_envelope("/x/web-interface/ranking/v2", params)
        .await?;
    Ok(raw.list.into_iter().map(TrendingVideo::from).collect())
}

pub async fn trending_weekly_list(client: &BiliApiClient) -> BiliApiResult<Vec<WeeklySeriesMeta>> {
    let raw: RawSeriesListData = client
        .get_envelope("/x/web-interface/popular/series/list", &BTreeMap::new())
        .await?;
    Ok(raw.list)
}

pub async fn trending_weekly(
    client: &BiliApiClient,
    number: Option<u32>,
) -> BiliApiResult<WeeklyIssue> {
    let issue_num = match number {
        Some(n) if n > 0 => n,
        _ => {
            let list = trending_weekly_list(client).await?;
            list.first().map(|m| m.number).ok_or_else(|| BiliApiError::NotFound {
                code: -404,
                message: "未获取到每周必看期数列表".into(),
            })?
        }
    };
    let mut params = BTreeMap::new();
    params.insert("number".to_string(), issue_num.to_string());
    let raw: RawSeriesOneData = client
        .get_envelope("/x/web-interface/popular/series/one", &params)
        .await?;
    Ok(WeeklyIssue {
        number: if raw.config.number > 0 {
            raw.config.number
        } else {
            issue_num
        },
        name: raw.config.name,
        subject: raw.config.subject,
        label: raw.config.label,
        reminder: raw.reminder,
        items: raw.list.into_iter().map(TrendingVideo::from).collect(),
    })
}

pub async fn trending_precious(
    client: &BiliApiClient,
    page: u32,
    page_size: u32,
) -> BiliApiResult<TrendingPage> {
    let mut params = BTreeMap::new();
    let pn = page.max(1);
    let ps = page_size.clamp(1, 100);
    params.insert("page".to_string(), pn.to_string());
    params.insert("page_size".to_string(), ps.to_string());
    let raw: RawPreciousPage = client
        .get_envelope("/x/web-interface/popular/precious", &params)
        .await?;
    Ok(TrendingPage {
        page: pn,
        page_size: ps,
        no_more: raw.no_more,
        items: raw.list.into_iter().map(TrendingVideo::from).collect(),
    })
}

fn char_bigrams(text: &str) -> HashSet<String> {
    let chars: Vec<char> = text
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_ascii_punctuation())
        .collect();
    if chars.len() < 2 {
        return chars.into_iter().map(|c| c.to_string()).collect();
    }
    chars
        .windows(2)
        .map(|w| w.iter().collect::<String>())
        .collect()
}

/// Computes a simple normalized similarity score in `[0.0, 1.0]` combining title bigram
/// Jaccard overlap and tag overlap against the candidate video's title and description.
pub fn similarity_score(
    source_title: &str,
    source_tags: &[String],
    candidate_title: &str,
    candidate_desc: &str,
) -> f64 {
    let src_bi = char_bigrams(source_title);
    let cand_bi = char_bigrams(candidate_title);
    let title_jaccard = if src_bi.is_empty() || cand_bi.is_empty() {
        0.0
    } else {
        let inter = src_bi.intersection(&cand_bi).count() as f64;
        let union = src_bi.union(&cand_bi).count() as f64;
        inter / union
    };

    let tag_score = if source_tags.is_empty() {
        0.0
    } else {
        let haystack = format!("{candidate_title} {candidate_desc}").to_lowercase();
        let hits = source_tags
            .iter()
            .filter(|t| {
                let needle = t.trim().to_lowercase();
                !needle.is_empty() && haystack.contains(&needle)
            })
            .count() as f64;
        hits / source_tags.len() as f64
    };

    let combined = if source_tags.is_empty() {
        title_jaccard
    } else {
        0.6 * title_jaccard + 0.4 * tag_score
    };
    (combined * 1000.0).round() / 1000.0
}

pub async fn search_similar(
    client: &BiliApiClient,
    target: &str,
    limit: usize,
) -> BiliApiResult<SimilarResult> {
    let detail = get_video_detail(client, target).await?;
    let source_tags: Vec<String> = detail.tags.iter().map(|t| t.tag_name.clone()).collect();
    let related = get_related_videos(client, target, limit.max(20)).await?;
    let mut items: Vec<SimilarVideoItem> = related
        .into_iter()
        .map(|rv| {
            let score = similarity_score(&detail.title, &source_tags, &rv.title, &rv.desc);
            SimilarVideoItem {
                bvid: rv.bvid,
                aid: rv.aid,
                title: rv.title,
                owner_name: rv.owner_name,
                tname: rv.tname,
                duration: rv.duration,
                view: rv.stat.view,
                like: rv.stat.like,
                similarity_score: score,
                webpage_url: rv.webpage_url,
            }
        })
        .collect();
    items.sort_by(|a, b| {
        b.similarity_score
            .partial_cmp(&a.similarity_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.view.cmp(&a.view))
    });
    items.truncate(limit);
    Ok(SimilarResult {
        source_id: if !detail.bvid.is_empty() {
            detail.bvid
        } else {
            format!("av{}", detail.aid)
        },
        source_title: detail.title,
        source_tags,
        items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bilibili_api::wbi::WbiSigner;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_router_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str) -> (u16, String) + Send + Sync + 'static,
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
                let (status, body) = handler(path);
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn strips_em_keyword_html_tags_and_entities() {
        let raw = r#"深入浅出 <em class="keyword">Rust</em> &amp; &#34;Async&#34; 教程"#;
        assert_eq!(strip_html_tags(raw), "深入浅出 Rust & \"Async\" 教程");
        assert_eq!(strip_html_tags("plain &lt;text&gt;"), "plain <text>");
    }

    #[test]
    fn resolves_bilingual_category_tids_and_order_aliases() {
        assert_eq!(resolve_category_tid("technology").unwrap(), 188);
        assert_eq!(resolve_category_tid("科技").unwrap(), 188);
        assert_eq!(resolve_category_tid("知识").unwrap(), 36);
        assert_eq!(resolve_category_tid("game").unwrap(), 4);
        assert_eq!(resolve_category_tid("生活").unwrap(), 160);
        assert_eq!(resolve_category_tid("music").unwrap(), 3);
        assert_eq!(resolve_category_tid("影视").unwrap(), 181);
        assert_eq!(resolve_category_tid("all").unwrap(), 0);
        assert_eq!(resolve_category_tid("188").unwrap(), 188);
        assert!(resolve_category_tid("nonexistent_zone").is_err());

        assert_eq!(normalize_search_order("plays").unwrap(), "click");
        assert_eq!(normalize_search_order("lv").unwrap(), "level");
        assert_eq!(normalize_duration_filter("10-30").unwrap(), 2);
        assert_eq!(normalize_duration_filter(">60").unwrap(), 4);
    }

    #[test]
    fn parses_dates_and_scores_similarity() {
        assert_eq!(parse_date_to_timestamp("1700000000", false).unwrap(), 1700000000);
        let begin = parse_date_to_timestamp("2025-01-01", false).unwrap();
        let end = parse_date_to_timestamp("2025-01-01", true).unwrap();
        assert_eq!(end - begin, 86399);

        let tags = vec!["Rust".into(), "异步".into()];
        let high = similarity_score("Rust 异步编程入门", &tags, "Rust 异步运行时实战", "深入 Tokio");
        let low = similarity_score("Rust 异步编程入门", &tags, "今天做什么菜", "番茄炒蛋");
        assert!(high > low);
    }

    #[tokio::test]
    async fn search_video_live_all_hot_suggest_and_trending_endpoints() {
        let (base, handle) = spawn_router_server(|path| {
            if path.starts_with("/x/web-interface/wbi/search/type") && path.contains("search_type=video") {
                (
                    200,
                    r#"{"code":0,"data":{"numResults":1,"numPages":1,"result":[{"type":"video","bvid":"BV1srch12345","aid":101,"title":"<em class=\"keyword\">Rust</em> 实战","description":"好视频","author":"UP主A","mid":55,"duration":"10:20","play":"1234","video_review":12,"favorites":34,"tag":"Rust,编程"}]}}"#.into(),
                )
            } else if path.starts_with("/x/web-interface/wbi/search/type") && path.contains("search_type=live") {
                (
                    200,
                    r#"{"code":0,"data":{"numResults":1,"numPages":1,"result":{"live_room":[{"roomid":9988,"uid":12,"uname":"主播","title":"<em class=\"keyword\">写代码</em>","cate_name":"科技","online":500}],"live_user":[]}}}"#.into(),
                )
            } else if path.starts_with("/x/web-interface/wbi/search/all/v2") {
                (
                    200,
                    r#"{"code":0,"data":{"numResults":2,"numPages":1,"result":[{"result_type":"video","data":[{"bvid":"BV1all11111","title":"全站<em class=\"keyword\">测试</em>","author":"UP"}]},{"result_type":"bili_user","data":[{"mid":77,"uname":"测试用户","fans":888}]}]}}"#.into(),
                )
            } else if path.starts_with("/x/web-interface/wbi/search/square") {
                (
                    200,
                    r#"{"code":0,"data":{"trending":{"list":[{"position":1,"keyword":"热搜1","show_name":"热搜一","heat_score":999}]}}}"#.into(),
                )
            } else if path.starts_with("/main/suggest") {
                (
                    200,
                    r#"{"code":0,"result":{"tag":[{"value":"rust教程","name":"<em class=\"suggest_high_light\">rust</em>教程","term":"rust教程"}]}}"#.into(),
                )
            } else if path.starts_with("/x/web-interface/ranking/v2") {
                assert!(path.contains("rid=188"));
                assert!(path.contains("w_rid="), "ranking/v2 must be WBI-signed: {path}");
                (
                    200,
                    r#"{"code":0,"data":{"list":[{"bvid":"BV1rank12345","aid":9,"title":"科技榜第一","owner":{"mid":1,"name":"大佬"},"stat":{"view":50000,"like":4000}}]}}"#.into(),
                )
            } else if path.starts_with("/x/web-interface/popular/series/list") {
                (
                    200,
                    r#"{"code":0,"data":{"list":[{"number":300,"subject":"第300期","name":"第300期","status":2}]}}"#.into(),
                )
            } else if path.starts_with("/x/web-interface/popular/series/one") {
                assert!(path.contains("number=300"));
                (
                    200,
                    r#"{"code":0,"data":{"config":{"number":300,"name":"第300期","subject":"每周精选","label":"2026"},"reminder":"周五更新","list":[{"bvid":"BV1wk123456","aid":3,"title":"必看视频","owner":{"mid":2,"name":"UP"},"stat":{"view":999}}]}}"#.into(),
                )
            } else if path.starts_with("/x/web-interface/popular/precious") {
                (
                    200,
                    r#"{"code":0,"data":{"no_more":true,"list":[{"bvid":"BV1prc12345","aid":8,"title":"入站必刷","owner":{"mid":3,"name":"经典"},"stat":{"view":1000000}}]}}"#.into(),
                )
            } else if path.starts_with("/x/web-interface/popular") {
                (
                    200,
                    r#"{"code":0,"data":{"no_more":false,"list":[{"bvid":"BV1pop12345","aid":4,"title":"热门视频","owner":{"mid":4,"name":"热"},"stat":{"view":12345},"rcmd_reason":{"content":"百万播放"}}]}}"#.into(),
                )
            } else {
                (404, r#"{"code":-404,"message":"missing"}"#.into())
            }
        })
        .await;

        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_bases(&base, &base, &base)
            .with_wbi_signer(WbiSigner::with_fixed_key("ea1db124af3c7062474693fa704f4ff8"))
            .with_fetch_guest_buvid(false);

        let v = search(&client, &SearchQuery::new(SearchType::Video, "Rust")).await.unwrap();
        assert_eq!(v.items.len(), 1);
        assert_eq!(v.items[0].title, "Rust 实战");
        assert_eq!(v.items[0].play_count, Some(1234));

        let live = search(&client, &SearchQuery::new(SearchType::Live, "代码")).await.unwrap();
        assert_eq!(live.items.len(), 1);
        assert_eq!(live.items[0].title, "写代码");

        let all = search(&client, &SearchQuery::new(SearchType::All, "测试")).await.unwrap();
        assert_eq!(all.items.len(), 2);
        assert!(all.grouped.unwrap().contains_key("bili_user"));

        let hot = search_hot(&client, 10).await.unwrap();
        assert_eq!(hot[0].keyword, "热搜1");

        let sug = search_suggest(&client, "rust").await.unwrap();
        assert_eq!(sug[0].name, "rust教程");

        let pop = trending_hot(&client, 1, 20).await.unwrap();
        assert_eq!(pop.items[0].rcmd_reason.as_deref(), Some("百万播放"));

        let rank = trending_rank(&client, Some("科技"), "all").await.unwrap();
        assert_eq!(rank[0].bvid, "BV1rank12345");

        let weekly = trending_weekly(&client, None).await.unwrap();
        assert_eq!(weekly.number, 300);
        assert_eq!(weekly.items[0].bvid, "BV1wk123456");

        let precious = trending_precious(&client, 1, 20).await.unwrap();
        assert!(precious.no_more);
        assert_eq!(precious.items[0].bvid, "BV1prc12345");

        handle.abort();
    }

    #[tokio::test]
    async fn search_similar_sorts_by_tag_and_title_similarity() {
        let (base, handle) = spawn_router_server(|path| {
            if path.starts_with("/x/web-interface/view/detail/tag") {
                (200, r#"{"code":0,"data":[{"tag_id":1,"tag_name":"Rust"},{"tag_id":2,"tag_name":"异步"}]}"#.into())
            } else if path.starts_with("/x/web-interface/view") {
                (200, r#"{"code":0,"data":{"bvid":"BV1src12345","aid":1,"cid":1,"title":"Rust 异步教程","desc":"","pic":"","tid":188,"tname":"科技","duration":60,"pubdate":0,"ctime":0,"owner":{"mid":1,"name":"A"},"stat":{},"pages":[{"cid":1,"page":1,"part":"P1","duration":60}]}}"#.into())
            } else if path.starts_with("/x/web-interface/archive/related") {
                (200, r#"{"code":0,"data":[{"bvid":"BV1low","aid":2,"title":"家常番茄炒蛋","desc":"美食","duration":100,"owner":{"mid":2,"name":"B"},"stat":{"view":99999}},{"bvid":"BV1high","aid":3,"title":"Rust 异步编程实战","desc":"深入 Tokio","duration":200,"owner":{"mid":3,"name":"C"},"stat":{"view":100}}]}"#.into())
            } else {
                (404, r#"{"code":-404,"message":"missing"}"#.into())
            }
        })
        .await;

        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(base)
            .with_fetch_guest_buvid(false);
        let sim = search_similar(&client, "BV1src12345", 5).await.unwrap();
        assert_eq!(sim.items.len(), 2);
        assert_eq!(sim.items[0].bvid, "BV1high");
        assert!(sim.items[0].similarity_score > sim.items[1].similarity_score);
        handle.abort();
    }

    #[tokio::test]
    async fn search_passes_duration_category_and_time_range_params() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen_srv = seen.clone();
        let (base, handle) = spawn_router_server(move |path| {
            *seen_srv.lock().unwrap() = path.to_string();
            (200, r#"{"code":0,"data":{"numResults":0,"numPages":0,"result":[]}}"#.into())
        })
        .await;

        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(base)
            .with_wbi_signer(WbiSigner::with_fixed_key("ea1db124af3c7062474693fa704f4ff8").with_fixed_timestamp(1700000000))
            .with_fetch_guest_buvid(false);
        let mut q = SearchQuery::new(SearchType::Video, "cli");
        q.order = Some("plays".into());
        q.duration = Some(2);
        q.tid = Some(188);
        q.pubtime_begin_s = Some(1700000000);
        q.pubtime_end_s = Some(1700086400);
        let _ = search(&client, &q).await.unwrap();

        let captured = seen.lock().unwrap().clone();
        assert!(captured.contains("order=click"), "{captured}");
        assert!(captured.contains("duration=2"), "{captured}");
        assert!(captured.contains("tids=188"), "{captured}");
        assert!(captured.contains("pubtime_begin_s=1700000000"), "{captured}");
        assert!(captured.contains("pubtime_end_s=1700086400"), "{captured}");
        assert!(captured.contains("w_rid="), "{captured}");
        handle.abort();
    }

    #[test]
    fn search_dynamic_maps_to_article_and_null_fields_deserialize() {
        assert_eq!(SearchType::Dynamic.api_value(), "article");
        let parsed: RawRankData = serde_json::from_str(
            r#"{"list":[{"bvid":"BV1null","aid":1,"title":null,"desc":null,"owner":null,"stat":null,"rcmd_reason":null}]}"#,
        )
        .unwrap();
        assert_eq!(parsed.list.len(), 1);
        assert_eq!(parsed.list[0].title, "");
        let null_list: RawRankData = serde_json::from_str(r#"{"list":null}"#).unwrap();
        assert!(null_list.list.is_empty());

        let article_item = parse_search_item(
            "article",
            &serde_json::json!({"id": 123, "title": "Rust", "category_name": "科技", "mid": 42}),
        );
        assert_eq!(article_item.author, "");
        let article_with_author = parse_search_item(
            "article",
            &serde_json::json!({"id": 124, "title": "Rust", "author": "Alice", "category_name": "科技", "mid": 42}),
        );
        assert_eq!(article_with_author.author, "Alice");
    }
}
