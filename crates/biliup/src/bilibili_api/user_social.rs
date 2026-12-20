//! User profile, creator works/seasons/masterpieces, social graph (following,
//! followers, mutuals), recent likes/coins, and live room status APIs.

use crate::bilibili_api::wbi::{BiliApiClient, BiliApiError, BiliApiResult, normalize_https_url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OfficialInfo {
    #[serde(default)]
    pub role: i64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub desc: String,
    #[serde(default, rename = "type")]
    pub kind: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MyProfile {
    pub mid: u64,
    pub uname: String,
    pub face: String,
    pub level: u8,
    pub coins: f64,
    pub vip_type: i64,
    pub vip_status: i64,
    pub vip_label: String,
    pub official: OfficialInfo,
    pub following: u64,
    pub follower: u64,
    pub dynamic_count: u64,
    pub black: u64,
    pub whisper: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LiveRoomBrief {
    pub roomid: u64,
    pub room_status: i64,
    pub live_status: i64,
    pub title: String,
    pub url: String,
    pub cover: String,
    pub watched_text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UserProfile {
    pub mid: u64,
    pub name: String,
    pub sex: String,
    pub face: String,
    pub sign: String,
    pub level: u8,
    pub silence: i64,
    pub official: OfficialInfo,
    pub vip_type: i64,
    pub vip_status: i64,
    pub vip_label: String,
    pub live_room: Option<LiveRoomBrief>,
    pub following: Option<u64>,
    pub follower: Option<u64>,
    pub archive_view: Option<u64>,
    pub article_view: Option<u64>,
    pub likes: Option<u64>,
    pub space_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserVideoItem {
    pub bvid: String,
    pub aid: u64,
    pub title: String,
    pub description: String,
    pub cover: String,
    pub length: String,
    pub created: i64,
    pub play: u64,
    pub comment: u64,
    pub video_review: u64,
    pub typeid: u64,
    pub webpage_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserVideosPage {
    pub uid: u64,
    pub page: u32,
    pub page_size: u32,
    pub total: u64,
    pub order: String,
    pub items: Vec<UserVideoItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasterpieceVideo {
    pub bvid: String,
    pub aid: u64,
    pub title: String,
    pub desc: String,
    pub cover: String,
    pub duration: u64,
    pub view: u64,
    pub like: u64,
    pub webpage_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceCollection {
    pub kind: String,
    pub id: u64,
    pub name: String,
    pub description: String,
    pub cover: String,
    pub total: u64,
    pub mtime: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserSeasonsResult {
    pub uid: u64,
    pub page: u32,
    pub page_size: u32,
    pub total: u64,
    pub seasons: Vec<SpaceCollection>,
    pub series: Vec<SpaceCollection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelationUser {
    pub mid: u64,
    pub uname: String,
    pub face: String,
    pub sign: String,
    pub attribute: i64,
    pub mtime: i64,
    pub official: OfficialInfo,
    pub space_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelationPage {
    pub kind: String,
    pub uid: u64,
    pub page: u32,
    pub page_size: u32,
    pub total: u64,
    pub items: Vec<RelationUser>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimpleSpaceVideo {
    pub bvid: String,
    pub aid: u64,
    pub title: String,
    pub desc: String,
    pub cover: String,
    pub duration: u64,
    pub owner_name: String,
    pub owner_mid: u64,
    pub view: u64,
    pub like: u64,
    pub webpage_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserLiveStatus {
    pub uid: u64,
    pub uname: String,
    pub has_room: bool,
    pub is_live: bool,
    pub room_id: Option<u64>,
    pub title: String,
    pub url: Option<String>,
    pub cover: String,
    pub area_name: Option<String>,
    pub parent_area_name: Option<String>,
    pub online: Option<u64>,
    pub watched_text: Option<String>,
    pub live_time: Option<String>,
}

#[derive(Deserialize)]
struct RawNavStat {
    #[serde(default)]
    following: u64,
    #[serde(default)]
    follower: u64,
    #[serde(default)]
    dynamic_count: u64,
}

#[derive(Deserialize, Default)]
struct RawRelationStat {
    #[serde(default)]
    following: u64,
    #[serde(default)]
    whisper: u64,
    #[serde(default)]
    black: u64,
    #[serde(default)]
    follower: u64,
}

#[derive(Deserialize, Default)]
struct RawUpstat {
    #[serde(default)]
    archive: Option<RawViewCount>,
    #[serde(default)]
    article: Option<RawViewCount>,
    #[serde(default)]
    likes: Option<u64>,
}

#[derive(Deserialize, Default)]
struct RawViewCount {
    #[serde(default)]
    view: u64,
}

fn parse_official(v: Option<&Value>) -> OfficialInfo {
    v.and_then(|o| serde_json::from_value(o.clone()).ok())
        .unwrap_or_default()
}

fn parse_vip(v: Option<&Value>) -> (i64, i64, String) {
    let Some(vip) = v else {
        return (0, 0, String::new());
    };
    let vip_type = vip.get("type").and_then(Value::as_i64).unwrap_or(0);
    let vip_status = vip.get("status").and_then(Value::as_i64).unwrap_or(0);
    let vip_label = vip
        .get("label")
        .and_then(|l| l.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (vip_type, vip_status, vip_label)
}

fn parse_live_room_brief(v: Option<&Value>) -> Option<LiveRoomBrief> {
    let lr = v?.as_object()?;
    let roomid = lr.get("roomid").and_then(Value::as_u64).unwrap_or(0);
    let room_status = lr.get("roomStatus").and_then(Value::as_i64).unwrap_or(0);
    let live_status = lr.get("liveStatus").and_then(Value::as_i64).unwrap_or(0);
    let title = lr
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let url = lr
        .get("url")
        .and_then(Value::as_str)
        .map(normalize_https_url)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if roomid > 0 {
                format!("https://live.bilibili.com/{roomid}")
            } else {
                String::new()
            }
        });
    let cover = lr
        .get("cover")
        .and_then(Value::as_str)
        .map(normalize_https_url)
        .unwrap_or_default();
    let watched_text = lr
        .get("watched_show")
        .and_then(|w| w.get("text_large").or_else(|| w.get("text_small")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from);
    Some(LiveRoomBrief {
        roomid,
        room_status,
        live_status,
        title,
        url,
        cover,
        watched_text,
    })
}

pub async fn get_my_profile(client: &BiliApiClient) -> BiliApiResult<MyProfile> {
    if !client.is_authenticated() {
        return Err(BiliApiError::NotLoggedIn {
            code: -101,
            message: "查询当前账号信息需要登录".into(),
        });
    }
    let nav: Value = client
        .get_envelope("/x/web-interface/nav", &BTreeMap::new())
        .await?;
    let is_login = nav.get("isLogin").and_then(Value::as_bool).unwrap_or(false);
    if !is_login {
        return Err(BiliApiError::NotLoggedIn {
            code: -101,
            message: "当前 Cookie 未登录或已失效".into(),
        });
    }
    let mid = nav
        .get("mid")
        .and_then(Value::as_u64)
        .or_else(|| client.current_uid())
        .unwrap_or(0);
    let nav_stat = client
        .get_envelope::<RawNavStat>("/x/web-interface/nav/stat", &BTreeMap::new())
        .await
        .ok();
    let rel_stat = if mid > 0 {
        let mut p = BTreeMap::new();
        p.insert("vmid".to_string(), mid.to_string());
        client
            .get_envelope::<RawRelationStat>("/x/relation/stat", &p)
            .await
            .ok()
    } else {
        None
    };
    let (vip_type, vip_status, vip_label) = parse_vip(nav.get("vip"));
    let following = rel_stat
        .as_ref()
        .map(|s| s.following)
        .or_else(|| nav_stat.as_ref().map(|s| s.following))
        .unwrap_or(0);
    let follower = rel_stat
        .as_ref()
        .map(|s| s.follower)
        .or_else(|| nav_stat.as_ref().map(|s| s.follower))
        .unwrap_or(0);
    Ok(MyProfile {
        mid,
        uname: nav.get("uname").and_then(Value::as_str).unwrap_or("").into(),
        face: nav
            .get("face")
            .and_then(Value::as_str)
            .map(normalize_https_url)
            .unwrap_or_default(),
        level: nav
            .get("level_info")
            .and_then(|l| l.get("current_level"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u8,
        coins: nav.get("money").and_then(Value::as_f64).unwrap_or(0.0),
        vip_type,
        vip_status,
        vip_label,
        official: parse_official(nav.get("official")),
        following,
        follower,
        dynamic_count: nav_stat.as_ref().map(|s| s.dynamic_count).unwrap_or(0),
        black: rel_stat.as_ref().map(|s| s.black).unwrap_or(0),
        whisper: rel_stat.as_ref().map(|s| s.whisper).unwrap_or(0),
    })
}

pub async fn get_user_profile(client: &BiliApiClient, uid: u64) -> BiliApiResult<UserProfile> {
    if uid == 0 {
        return Err(BiliApiError::InvalidInput("UID 必须大于 0".into()));
    }
    let mut info_params = BTreeMap::new();
    info_params.insert("mid".to_string(), uid.to_string());
    let info: Value = client
        .get_wbi_envelope("/x/space/wbi/acc/info", info_params)
        .await?;

    let mut rel_params = BTreeMap::new();
    rel_params.insert("vmid".to_string(), uid.to_string());
    let rel_stat = client
        .get_envelope::<RawRelationStat>("/x/relation/stat", &rel_params)
        .await
        .ok();

    let mut up_params = BTreeMap::new();
    up_params.insert("mid".to_string(), uid.to_string());
    let upstat = client
        .get_envelope::<RawUpstat>("/x/space/upstat", &up_params)
        .await
        .ok();

    let (vip_type, vip_status, vip_label) = parse_vip(info.get("vip"));
    Ok(UserProfile {
        mid: info.get("mid").and_then(Value::as_u64).unwrap_or(uid),
        name: info.get("name").and_then(Value::as_str).unwrap_or("").into(),
        sex: info.get("sex").and_then(Value::as_str).unwrap_or("").into(),
        face: info
            .get("face")
            .and_then(Value::as_str)
            .map(normalize_https_url)
            .unwrap_or_default(),
        sign: info.get("sign").and_then(Value::as_str).unwrap_or("").into(),
        level: info.get("level").and_then(Value::as_u64).unwrap_or(0) as u8,
        silence: info.get("silence").and_then(Value::as_i64).unwrap_or(0),
        official: parse_official(info.get("official")),
        vip_type,
        vip_status,
        vip_label,
        live_room: parse_live_room_brief(info.get("live_room")),
        following: rel_stat.as_ref().map(|r| r.following),
        follower: rel_stat.as_ref().map(|r| r.follower),
        archive_view: upstat
            .as_ref()
            .and_then(|u| u.archive.as_ref().map(|a| a.view)),
        article_view: upstat
            .as_ref()
            .and_then(|u| u.article.as_ref().map(|a| a.view)),
        likes: upstat.as_ref().and_then(|u| u.likes),
        space_url: format!("https://space.bilibili.com/{uid}"),
    })
}

pub async fn get_user_videos(
    client: &BiliApiClient,
    uid: u64,
    order: &str,
    keyword: Option<&str>,
    page: u32,
    page_size: u32,
) -> BiliApiResult<UserVideosPage> {
    if uid == 0 {
        return Err(BiliApiError::InvalidInput("UID 必须大于 0".into()));
    }
    let norm_order = match order.trim().to_ascii_lowercase().as_str() {
        "" | "pubdate" | "time" | "new" => "pubdate",
        "click" | "play" | "plays" | "view" => "click",
        "stow" | "fav" | "favorite" => "stow",
        other => {
            return Err(BiliApiError::InvalidInput(format!(
                "不支持的用户稿件排序 `{other}`（可选: pubdate/click/stow）"
            )));
        }
    };
    let pn = page.max(1);
    let ps = page_size.clamp(1, 50);
    let mut params = BTreeMap::new();
    params.insert("mid".to_string(), uid.to_string());
    params.insert("order".to_string(), norm_order.to_string());
    params.insert("pn".to_string(), pn.to_string());
    params.insert("ps".to_string(), ps.to_string());
    if let Some(kw) = keyword.map(str::trim).filter(|s| !s.is_empty()) {
        params.insert("keyword".to_string(), kw.to_string());
    }
    let data: Value = client
        .get_wbi_envelope("/x/space/wbi/arc/search", params)
        .await?;
    let total = data
        .get("page")
        .and_then(|p| p.get("count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let items = data
        .get("list")
        .and_then(|l| l.get("vlist"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|it| {
                    let bvid = it
                        .get("bvid")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let aid = it.get("aid").and_then(Value::as_u64).unwrap_or(0);
                    let id = if !bvid.is_empty() {
                        bvid.clone()
                    } else {
                        format!("av{aid}")
                    };
                    UserVideoItem {
                        bvid,
                        aid,
                        title: it.get("title").and_then(Value::as_str).unwrap_or("").into(),
                        description: it
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                        cover: it
                            .get("pic")
                            .and_then(Value::as_str)
                            .map(normalize_https_url)
                            .unwrap_or_default(),
                        length: it
                            .get("length")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                        created: it.get("created").and_then(Value::as_i64).unwrap_or(0),
                        play: it.get("play").and_then(Value::as_u64).unwrap_or(0),
                        comment: it.get("comment").and_then(Value::as_u64).unwrap_or(0),
                        video_review: it.get("video_review").and_then(Value::as_u64).unwrap_or(0),
                        typeid: it.get("typeid").and_then(Value::as_u64).unwrap_or(0),
                        webpage_url: format!("https://www.bilibili.com/video/{id}"),
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(UserVideosPage {
        uid,
        page: pn,
        page_size: ps,
        total,
        order: norm_order.to_string(),
        items,
    })
}

pub async fn get_user_masterpieces(
    client: &BiliApiClient,
    uid: u64,
) -> BiliApiResult<Vec<MasterpieceVideo>> {
    if uid == 0 {
        return Err(BiliApiError::InvalidInput("UID 必须大于 0".into()));
    }
    let mut params = BTreeMap::new();
    params.insert("vmid".to_string(), uid.to_string());
    let raw: Value = client
        .get_envelope("/x/space/masterpiece", &params)
        .await?;
    let arr = raw.as_array().cloned().unwrap_or_default();
    Ok(arr
        .into_iter()
        .map(|it| {
            let bvid = it
                .get("bvid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let aid = it.get("aid").and_then(Value::as_u64).unwrap_or(0);
            let id = if !bvid.is_empty() {
                bvid.clone()
            } else {
                format!("av{aid}")
            };
            MasterpieceVideo {
                bvid,
                aid,
                title: it.get("title").and_then(Value::as_str).unwrap_or("").into(),
                desc: it.get("desc").and_then(Value::as_str).unwrap_or("").into(),
                cover: it
                    .get("pic")
                    .and_then(Value::as_str)
                    .map(normalize_https_url)
                    .unwrap_or_default(),
                duration: it.get("duration").and_then(Value::as_u64).unwrap_or(0),
                view: it
                    .get("stat")
                    .and_then(|s| s.get("view"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                like: it
                    .get("stat")
                    .and_then(|s| s.get("like"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                webpage_url: format!("https://www.bilibili.com/video/{id}"),
            }
        })
        .collect())
}

pub async fn get_user_seasons(
    client: &BiliApiClient,
    uid: u64,
    page: u32,
    page_size: u32,
) -> BiliApiResult<UserSeasonsResult> {
    if uid == 0 {
        return Err(BiliApiError::InvalidInput("UID 必须大于 0".into()));
    }
    let pn = page.max(1);
    let ps = page_size.clamp(1, 50);
    let mut params = BTreeMap::new();
    params.insert("mid".to_string(), uid.to_string());
    params.insert("page_num".to_string(), pn.to_string());
    params.insert("page_size".to_string(), ps.to_string());
    let data: Value = client
        .get_envelope("/x/polymer/web-space/seasons_series_list", &params)
        .await?;
    let root = data.get("items_lists").unwrap_or(&data);
    let total = root
        .get("page")
        .and_then(|p| p.get("total"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let seasons = root
        .get("seasons_list")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|it| {
                    let meta = it.get("meta").unwrap_or(it);
                    SpaceCollection {
                        kind: "season".into(),
                        id: meta.get("season_id").and_then(Value::as_u64).unwrap_or(0),
                        name: meta.get("name").and_then(Value::as_str).unwrap_or("").into(),
                        description: meta
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                        cover: meta
                            .get("cover")
                            .and_then(Value::as_str)
                            .map(normalize_https_url)
                            .unwrap_or_default(),
                        total: meta.get("total").and_then(Value::as_u64).unwrap_or(0),
                        mtime: meta.get("mtime").and_then(Value::as_i64).unwrap_or(0),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let series = root
        .get("series_list")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|it| {
                    let meta = it.get("meta").unwrap_or(it);
                    SpaceCollection {
                        kind: "series".into(),
                        id: meta.get("series_id").and_then(Value::as_u64).unwrap_or(0),
                        name: meta.get("name").and_then(Value::as_str).unwrap_or("").into(),
                        description: meta
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                        cover: meta
                            .get("cover")
                            .and_then(Value::as_str)
                            .map(normalize_https_url)
                            .unwrap_or_default(),
                        total: meta.get("total").and_then(Value::as_u64).unwrap_or(0),
                        mtime: meta.get("mtime").and_then(Value::as_i64).unwrap_or(0),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(UserSeasonsResult {
        uid,
        page: pn,
        page_size: ps,
        total,
        seasons,
        series,
    })
}

fn parse_relation_users(data: &Value) -> (u64, Vec<RelationUser>) {
    let total = data.get("total").and_then(Value::as_u64).unwrap_or(0);
    let list = data
        .get("list")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|it| {
                    let mid = it.get("mid").and_then(Value::as_u64).unwrap_or(0);
                    RelationUser {
                        mid,
                        uname: it.get("uname").and_then(Value::as_str).unwrap_or("").into(),
                        face: it
                            .get("face")
                            .and_then(Value::as_str)
                            .map(normalize_https_url)
                            .unwrap_or_default(),
                        sign: it.get("sign").and_then(Value::as_str).unwrap_or("").into(),
                        attribute: it.get("attribute").and_then(Value::as_i64).unwrap_or(0),
                        mtime: it.get("mtime").and_then(Value::as_i64).unwrap_or(0),
                        official: parse_official(it.get("official_verify")),
                        space_url: format!("https://space.bilibili.com/{mid}"),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    (total, list)
}

pub async fn get_followings(
    client: &BiliApiClient,
    uid: Option<u64>,
    page: u32,
    page_size: u32,
    order: Option<&str>,
) -> BiliApiResult<RelationPage> {
    let target_uid = match uid {
        Some(id) if id > 0 => id,
        _ => client.require_auth_uid()?,
    };
    let pn = page.max(1);
    let ps = page_size.clamp(1, 50);
    let mut params = BTreeMap::new();
    params.insert("vmid".to_string(), target_uid.to_string());
    params.insert("pn".to_string(), pn.to_string());
    params.insert("ps".to_string(), ps.to_string());
    if let Some(ord) = order.map(str::trim).filter(|s| !s.is_empty()) {
        params.insert("order_type".to_string(), ord.to_string());
    }
    let data: Value = client.get_envelope("/x/relation/followings", &params).await?;
    let (total, items) = parse_relation_users(&data);
    Ok(RelationPage {
        kind: "following".into(),
        uid: target_uid,
        page: pn,
        page_size: ps,
        total,
        items,
    })
}

pub async fn get_followers(
    client: &BiliApiClient,
    uid: Option<u64>,
    page: u32,
    page_size: u32,
) -> BiliApiResult<RelationPage> {
    let target_uid = match uid {
        Some(id) if id > 0 => id,
        _ => client.require_auth_uid()?,
    };
    let pn = page.max(1);
    let ps = page_size.clamp(1, 50);
    let mut params = BTreeMap::new();
    params.insert("vmid".to_string(), target_uid.to_string());
    params.insert("pn".to_string(), pn.to_string());
    params.insert("ps".to_string(), ps.to_string());
    let data: Value = client.get_envelope("/x/relation/followers", &params).await?;
    let (total, items) = parse_relation_users(&data);
    Ok(RelationPage {
        kind: "followers".into(),
        uid: target_uid,
        page: pn,
        page_size: ps,
        total,
        items,
    })
}

pub async fn get_mutuals(
    client: &BiliApiClient,
    page: u32,
    page_size: u32,
) -> BiliApiResult<RelationPage> {
    let uid = client.require_auth_uid()?;
    let pn = page.max(1);
    let ps = page_size.clamp(1, 50);
    let mut params = BTreeMap::new();
    params.insert("pn".to_string(), pn.to_string());
    params.insert("ps".to_string(), ps.to_string());
    let data: Value = client.get_envelope("/x/relation/friends", &params).await?;
    let (total, items) = parse_relation_users(&data);
    Ok(RelationPage {
        kind: "mutuals".into(),
        uid,
        page: pn,
        page_size: ps,
        total,
        items,
    })
}

fn parse_simple_space_videos(value: Value) -> Vec<SimpleSpaceVideo> {
    let list = value
        .as_array()
        .or_else(|| value.get("list").and_then(Value::as_array));
    let Some(arr) = list else {
        return Vec::new();
    };
    arr.iter()
        .map(|it| {
            let bvid = it
                .get("bvid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let aid = it.get("aid").and_then(Value::as_u64).unwrap_or(0);
            let id = if !bvid.is_empty() {
                bvid.clone()
            } else {
                format!("av{aid}")
            };
            SimpleSpaceVideo {
                bvid,
                aid,
                title: it.get("title").and_then(Value::as_str).unwrap_or("").into(),
                desc: it.get("desc").and_then(Value::as_str).unwrap_or("").into(),
                cover: it
                    .get("pic")
                    .and_then(Value::as_str)
                    .map(normalize_https_url)
                    .unwrap_or_default(),
                duration: it.get("duration").and_then(Value::as_u64).unwrap_or(0),
                owner_name: it
                    .get("owner")
                    .and_then(|o| o.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .into(),
                owner_mid: it
                    .get("owner")
                    .and_then(|o| o.get("mid"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                view: it
                    .get("stat")
                    .and_then(|s| s.get("view"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                like: it
                    .get("stat")
                    .and_then(|s| s.get("like"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                webpage_url: format!("https://www.bilibili.com/video/{id}"),
            }
        })
        .collect()
}

pub async fn get_user_likes(
    client: &BiliApiClient,
    uid: Option<u64>,
) -> BiliApiResult<Vec<SimpleSpaceVideo>> {
    let target_uid = match uid {
        Some(id) if id > 0 => id,
        _ => client.require_auth_uid()?,
    };
    let mut params = BTreeMap::new();
    params.insert("vmid".to_string(), target_uid.to_string());
    let data: Value = client.get_envelope("/x/space/like/video", &params).await?;
    Ok(parse_simple_space_videos(data))
}

pub async fn get_user_coins(
    client: &BiliApiClient,
    uid: Option<u64>,
) -> BiliApiResult<Vec<SimpleSpaceVideo>> {
    let target_uid = match uid {
        Some(id) if id > 0 => id,
        _ => client.require_auth_uid()?,
    };
    let mut params = BTreeMap::new();
    params.insert("vmid".to_string(), target_uid.to_string());
    let data: Value = client.get_envelope("/x/space/coin/video", &params).await?;
    Ok(parse_simple_space_videos(data))
}

pub async fn get_user_live(client: &BiliApiClient, uid: u64) -> BiliApiResult<UserLiveStatus> {
    if uid == 0 {
        return Err(BiliApiError::InvalidInput("UID 必须大于 0".into()));
    }
    let mut params = BTreeMap::new();
    params.insert("mid".to_string(), uid.to_string());
    let info: Value = client
        .get_wbi_envelope("/x/space/wbi/acc/info", params)
        .await?;
    let uname = info
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let brief = parse_live_room_brief(info.get("live_room"));
    let Some(room) = brief else {
        return Ok(UserLiveStatus {
            uid,
            uname,
            has_room: false,
            is_live: false,
            room_id: None,
            title: String::new(),
            url: None,
            cover: String::new(),
            area_name: None,
            parent_area_name: None,
            online: None,
            watched_text: None,
            live_time: None,
        });
    };

    let mut status = UserLiveStatus {
        uid,
        uname,
        has_room: room.room_status > 0 || room.roomid > 0,
        is_live: room.live_status == 1,
        room_id: (room.roomid > 0).then_some(room.roomid),
        title: room.title,
        url: (!room.url.is_empty()).then_some(room.url),
        cover: room.cover,
        area_name: None,
        parent_area_name: None,
        online: None,
        watched_text: room.watched_text,
        live_time: None,
    };

    if let Some(room_id) = status.room_id {
        let mut live_params = BTreeMap::new();
        live_params.insert("room_id".to_string(), room_id.to_string());
        let live_url = format!(
            "{}/room/v1/Room/get_info",
            client.live_api_base().trim_end_matches('/')
        );
        if let Ok(live_val) = client.get_raw_json(&live_url, &live_params).await
            && live_val.get("code").and_then(Value::as_i64) == Some(0)
            && let Some(data) = live_val.get("data")
        {
            if let Some(ls) = data.get("live_status").and_then(Value::as_i64) {
                status.is_live = ls == 1;
            }
            if let Some(on) = data.get("online").and_then(Value::as_u64) {
                status.online = Some(on);
            }
            if let Some(t) = data.get("title").and_then(Value::as_str)
                && !t.is_empty()
            {
                status.title = t.to_string();
            }
            status.area_name = data
                .get("area_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from);
            status.parent_area_name = data
                .get("parent_area_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from);
            status.live_time = data
                .get("live_time")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && *s != "0000-00-00 00:00:00")
                .map(String::from);
        }
    }

    Ok(status)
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

    #[tokio::test]
    async fn fetches_my_profile_user_profile_videos_seasons_relations_and_live() {
        let (base, handle) = spawn_router_server(|path| {
            if path.starts_with("/x/web-interface/nav/stat") {
                (200, r#"{"code":0,"data":{"following":10,"follower":200,"dynamic_count":5}}"#.into())
            } else if path.starts_with("/x/web-interface/nav") {
                (200, r#"{"code":0,"data":{"isLogin":true,"mid":1001,"uname":"我","face":"//i0.hdslb.com/me.jpg","money":88.5,"level_info":{"current_level":6},"vip":{"type":2,"status":1,"label":{"text":"年度大会员"}}}}"#.into())
            } else if path.starts_with("/x/space/wbi/acc/info") {
                (200, r#"{"code":0,"data":{"mid":2002,"name":"测试UP","sex":"保密","face":"//i0.hdslb.com/u.jpg","sign":"写Rust","level":6,"official":{"role":1,"title":"知名UP主"},"live_room":{"roomStatus":1,"liveStatus":1,"roomid":6666,"title":"直播写代码","url":"https://live.bilibili.com/6666","watched_show":{"text_large":"1.2万人看过"}}}}"#.into())
            } else if path.starts_with("/x/relation/stat") {
                (200, r#"{"code":0,"data":{"following":15,"follower":50000,"whisper":1,"black":0}}"#.into())
            } else if path.starts_with("/x/space/upstat") {
                (200, r#"{"code":0,"data":{"archive":{"view":999999},"article":{"view":123},"likes":88888}}"#.into())
            } else if path.starts_with("/x/space/wbi/arc/search") {
                (200, r#"{"code":0,"data":{"page":{"count":1},"list":{"vlist":[{"bvid":"BV1up123456","aid":55,"title":"作品1","play":10000,"comment":20,"length":"05:30","created":1700000000}]}}}"#.into())
            } else if path.starts_with("/x/space/masterpiece") {
                (200, r#"{"code":0,"data":[{"bvid":"BV1mp123456","aid":66,"title":"代表作","duration":300,"stat":{"view":500000,"like":30000}}]}"#.into())
            } else if path.starts_with("/x/polymer/web-space/seasons_series_list") {
                (200, r#"{"code":0,"data":{"items_lists":{"page":{"total":2},"seasons_list":[{"meta":{"season_id":11,"name":"合集A","total":5}}],"series_list":[{"meta":{"series_id":22,"name":"系列B","total":3}}]}}}"#.into())
            } else if path.starts_with("/x/relation/followings") {
                (200, r#"{"code":0,"data":{"total":1,"list":[{"mid":3003,"uname":"关注者A","sign":"hi","attribute":2}]}}"#.into())
            } else if path.starts_with("/x/relation/followers") {
                (200, r#"{"code":0,"data":{"total":1,"list":[{"mid":4004,"uname":"粉丝B","sign":"hello","attribute":0}]}}"#.into())
            } else if path.starts_with("/x/relation/friends") {
                (200, r#"{"code":0,"data":{"total":1,"list":[{"mid":5005,"uname":"互关C","sign":"yo","attribute":6}]}}"#.into())
            } else if path.starts_with("/x/space/like/video") {
                (200, r#"{"code":0,"data":{"list":[{"bvid":"BV1lk123456","aid":7,"title":"赞过的","stat":{"view":123,"like":45}}]}}"#.into())
            } else if path.starts_with("/x/space/coin/video") {
                (200, r#"{"code":0,"data":[{"bvid":"BV1cn123456","aid":8,"title":"投币过的","stat":{"view":456,"like":78}}]}"#.into())
            } else if path.starts_with("/room/v1/Room/get_info") {
                (200, r#"{"code":0,"data":{"live_status":1,"online":4321,"title":"直播写代码","area_name":"虚拟日常","parent_area_name":"娱乐","live_time":"2026-12-20 10:00:00"}}"#.into())
            } else {
                (404, r#"{"code":-404,"message":"not found"}"#.into())
            }
        })
        .await;

        let client = BiliApiClient::from_cookie_header(
            Some("SESSDATA=abc; DedeUserID=1001; bili_jct=xyz".into()),
            Some(1001),
            None,
        )
        .unwrap()
        .with_bases(&base, &base, &base)
        .with_wbi_signer(WbiSigner::with_fixed_key("ea1db124af3c7062474693fa704f4ff8"))
        .with_fetch_guest_buvid(false);

        let me = get_my_profile(&client).await.unwrap();
        assert_eq!(me.uname, "我");
        assert_eq!(me.level, 6);
        assert_eq!(me.dynamic_count, 5);
        assert_eq!(me.follower, 50000);

        let up = get_user_profile(&client, 2002).await.unwrap();
        assert_eq!(up.name, "测试UP");
        assert_eq!(up.archive_view, Some(999999));
        assert_eq!(up.likes, Some(88888));

        let vids = get_user_videos(&client, 2002, "click", Some("作品"), 1, 20).await.unwrap();
        assert_eq!(vids.total, 1);
        assert_eq!(vids.items[0].bvid, "BV1up123456");

        let mp = get_user_masterpieces(&client, 2002).await.unwrap();
        assert_eq!(mp[0].title, "代表作");

        let ss = get_user_seasons(&client, 2002, 1, 20).await.unwrap();
        assert_eq!(ss.seasons[0].name, "合集A");
        assert_eq!(ss.series[0].name, "系列B");

        assert_eq!(get_followings(&client, None, 1, 20, None).await.unwrap().items[0].uname, "关注者A");
        assert_eq!(get_followers(&client, None, 1, 20).await.unwrap().items[0].uname, "粉丝B");
        assert_eq!(get_mutuals(&client, 1, 20).await.unwrap().items[0].uname, "互关C");
        assert_eq!(get_user_likes(&client, None).await.unwrap()[0].bvid, "BV1lk123456");
        assert_eq!(get_user_coins(&client, None).await.unwrap()[0].bvid, "BV1cn123456");

        let live = get_user_live(&client, 2002).await.unwrap();
        assert!(live.is_live);
        assert_eq!(live.online, Some(4321));
        assert_eq!(live.area_name.as_deref(), Some("虚拟日常"));

        handle.abort();
    }

    #[tokio::test]
    async fn guest_mode_rejects_auth_only_endpoints() {
        let client = BiliApiClient::new_guest(None).unwrap();
        assert!(matches!(
            get_my_profile(&client).await,
            Err(BiliApiError::NotLoggedIn { .. })
        ));
        assert!(matches!(
            get_mutuals(&client, 1, 20).await,
            Err(BiliApiError::NotLoggedIn { .. })
        ));
        assert!(matches!(
            get_followings(&client, None, 1, 20, None).await,
            Err(BiliApiError::NotLoggedIn { .. })
        ));
    }

    #[tokio::test]
    async fn validates_zero_uid_and_handles_missing_live_room_and_expired_cookie() {
        let (base, handle) = spawn_router_server(|path| {
            if path.starts_with("/x/web-interface/nav") {
                (200, r#"{"code":0,"data":{"isLogin":false}}"#.into())
            } else if path.starts_with("/x/space/wbi/acc/info") {
                (200, r#"{"code":0,"data":{"mid":9,"name":"无直播间UP","level":4}}"#.into())
            } else {
                (404, r#"{"code":-404,"message":"missing"}"#.into())
            }
        })
        .await;

        let client = BiliApiClient::from_cookie_header(Some("SESSDATA=expired".into()), None, None)
            .unwrap()
            .with_api_base(base)
            .with_wbi_signer(WbiSigner::with_fixed_key("ea1db124af3c7062474693fa704f4ff8"))
            .with_fetch_guest_buvid(false);

        assert!(matches!(
            get_user_profile(&client, 0).await,
            Err(BiliApiError::InvalidInput(_))
        ));
        assert!(matches!(
            get_my_profile(&client).await,
            Err(BiliApiError::NotLoggedIn { .. })
        ));
        let live = get_user_live(&client, 9).await.unwrap();
        assert!(!live.has_room);
        assert!(!live.is_live);
        assert!(live.room_id.is_none());
        handle.abort();
    }

    #[tokio::test]
    async fn masterpieces_handles_explicit_null_data() {
        let (base, handle) = spawn_router_server(|path| {
            if path.starts_with("/x/space/masterpiece") {
                (200, r#"{"code":0,"data":null}"#.into())
            } else {
                (404, r#"{"code":-404,"message":"missing"}"#.into())
            }
        })
        .await;
        let client = BiliApiClient::new_guest(None)
            .unwrap()
            .with_api_base(base)
            .with_fetch_guest_buvid(false);
        let items = get_user_masterpieces(&client, 42).await.unwrap();
        assert!(items.is_empty());
        handle.abort();
    }
}
