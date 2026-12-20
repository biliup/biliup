//! 动态与消息管理（二.7 Dynamic & Message）。

use super::library::{
    DEFAULT_API_HOST, DEFAULT_TIMEOUT, MAX_API_RESPONSE_BYTES, WriteGate, WriteOutcome, call_bili,
    current_uid, http_status_error, now_unix_secs, read_response_bytes_bounded, require_csrf,
    resolve_aid,
};
use super::wbi::{
    build_wbi_query_string, create_mixin_key, extract_wbi_key_from_url, sign_wbi_params,
};
use crate::error::{Kind, Result};
use crate::uploader::bilibili::{BiliBili, Vid};
use reqwest::header::CONTENT_TYPE;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::str::FromStr;

pub const DEFAULT_VC_HOST: &str = "https://api.vc.bilibili.com";

/// 动态流类型筛选。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DynamicTypeFilter {
    All,
    Video,
    Article,
    Draw,
}

impl DynamicTypeFilter {
    pub fn api_type(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Video => "video",
            Self::Article => "article",
            Self::Draw => "all",
        }
    }

    pub fn matches_item_type(self, raw_type: &str) -> bool {
        match self {
            Self::All => true,
            Self::Video => raw_type == "DYNAMIC_TYPE_AV",
            Self::Article => raw_type == "DYNAMIC_TYPE_ARTICLE",
            Self::Draw => raw_type == "DYNAMIC_TYPE_DRAW",
        }
    }
}

/// 标准化动态条目。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DynamicItem {
    pub id: String,
    pub item_type: String,
    pub author_name: String,
    pub author_mid: u64,
    pub pub_ts: u64,
    pub text: String,
    pub archive_bvid: Option<String>,
    pub archive_title: Option<String>,
    pub like_count: u64,
    pub comment_count: u64,
    pub forward_count: u64,
}

/// 动态分页响应。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DynamicPage {
    pub has_more: bool,
    pub offset: String,
    pub items: Vec<DynamicItem>,
}

/// 已上传动态图片元数据。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadedDynamicPic {
    pub img_src: String,
    pub img_width: u64,
    pub img_height: u64,
    pub img_size: f64,
}

fn parse_dynamic_item(v: &Value) -> DynamicItem {
    let id = v
        .get("id_str")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let item_type = v
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let author = v.pointer("/modules/module_author").unwrap_or(&Value::Null);
    let dyn_mod = v.pointer("/modules/module_dynamic").unwrap_or(&Value::Null);
    let stat = v.pointer("/modules/module_stat").unwrap_or(&Value::Null);

    let text = dyn_mod
        .pointer("/desc/text")
        .and_then(Value::as_str)
        .or_else(|| {
            dyn_mod
                .pointer("/major/opus/summary/text")
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_string();
    let archive_bvid = dyn_mod
        .pointer("/major/archive/bvid")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let archive_title = dyn_mod
        .pointer("/major/archive/title")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    DynamicItem {
        id,
        item_type,
        author_name: author
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        author_mid: author.get("mid").and_then(Value::as_u64).unwrap_or(0),
        pub_ts: author.get("pub_ts").and_then(Value::as_u64).unwrap_or(0),
        text,
        archive_bvid,
        archive_title,
        like_count: stat.pointer("/like/count").and_then(Value::as_u64).unwrap_or(0),
        comment_count: stat
            .pointer("/comment/count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        forward_count: stat
            .pointer("/forward/count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    }
}

/// 构造纯 Rust RFC 7578 `multipart/form-data` 请求体（避免给 `biliup` 引入额外 Cargo feature）。
fn build_multipart_image(
    boundary: &str,
    filename: &str,
    mime: &str,
    bytes: &[u8],
    csrf: &str,
) -> Vec<u8> {
    let safe_name = filename.replace(['"', '\r', '\n', '\\'], "_");
    let mut body = Vec::with_capacity(bytes.len() + 512);
    let header_file = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file_up\"; filename=\"{safe_name}\"\r\nContent-Type: {mime}\r\n\r\n"
    );
    body.extend_from_slice(header_file.as_bytes());
    body.extend_from_slice(bytes);
    let tail = format!(
        "\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"biz\"\r\n\r\nnew_dyn\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"csrf\"\r\n\r\n{csrf}\r\n--{boundary}--\r\n"
    );
    body.extend_from_slice(tail.as_bytes());
    body
}

fn guess_image_mime(filename: &str) -> &'static str {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else {
        "image/jpeg"
    }
}

async fn fetch_wbi_mixin_key_raw(client: &reqwest::Client, api_base: &str) -> Result<String> {
    let resp = client
        .get(format!("{}/x/web-interface/nav", api_base.trim_end_matches('/')))
        .timeout(DEFAULT_TIMEOUT)
        .send()
        .await
        .map_err(|e| Kind::Reqwest(e.without_url()))?;
    let status = resp.status();
    let bytes = read_response_bytes_bounded(resp, MAX_API_RESPONSE_BYTES).await?;
    let mut value: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(err) => {
            if !status.is_success() {
                return Err(http_status_error(status, "fetch wbi nav keys"));
            }
            return Err(Kind::SerdeJson(err));
        }
    };
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code == 0 || code == -101 {
        if let Some(wbi_img) = value.pointer("/data/wbi_img")
            && let Some(img_url) = wbi_img.get("img_url").and_then(Value::as_str)
            && let Some(sub_url) = wbi_img.get("sub_url").and_then(Value::as_str)
            && let (Some(img), Some(sub)) = (
                extract_wbi_key_from_url(img_url),
                extract_wbi_key_from_url(sub_url),
            )
        {
            return Ok(create_mixin_key(&img, &sub));
        }
    }
    if code != 0 {
        return super::library::check_bili_envelope(&mut value, "fetch wbi nav keys")
            .map(|_| String::new());
    }
    Err(Kind::Custom("nav response missing wbi_img keys".into()))
}

fn parse_vid_case_insensitive(raw: &str) -> Option<Vid> {
    let trimmed = raw.trim();
    if let Some(prefix) = trimmed.get(..2) {
        if prefix.eq_ignore_ascii_case("bv") {
            let rest = trimmed.get(2..)?;
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric()) {
                return Some(Vid::Bvid(format!("BV{rest}")));
            }
        } else if prefix.eq_ignore_ascii_case("av") {
            let rest = trimmed.get(2..)?;
            if let Ok(aid) = rest.parse::<u64>()
                && aid > 0
            {
                return Some(Vid::Aid(aid));
            }
        }
    }
    None
}

/// 动态 API 客户端。
pub struct DynamicApi<'a> {
    bili: &'a BiliBili,
    api: &'a str,
}

impl<'a> DynamicApi<'a> {
    pub fn new(bili: &'a BiliBili) -> Self {
        Self::with_host(bili, DEFAULT_API_HOST)
    }

    pub fn with_host(bili: &'a BiliBili, api: &'a str) -> Self {
        Self {
            bili,
            api: api.trim_end_matches('/'),
        }
    }

    pub async fn feed(
        &self,
        dtype: DynamicTypeFilter,
        offset: Option<&str>,
        page: u32,
    ) -> Result<DynamicPage> {
        let mut query = vec![
            ("type", dtype.api_type().to_string()),
            ("page", page.max(1).to_string()),
        ];
        if let Some(off) = offset.filter(|s| !s.is_empty()) {
            query.push(("offset", off.to_string()));
        }
        let data = call_bili(
            self.bili
                .client
                .get(format!("{}/x/polymer/web-dynamic/v1/feed/all", self.api))
                .query(&query),
            DEFAULT_TIMEOUT,
            "fetch dynamic feed",
        )
        .await?;
        let items = data
            .get("items")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(parse_dynamic_item)
                    .filter(|item| dtype.matches_item_type(&item.item_type))
                    .collect()
            })
            .unwrap_or_default();
        Ok(DynamicPage {
            has_more: data
                .get("has_more")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            offset: data
                .get("offset")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            items,
        })
    }

    pub async fn space(&self, host_mid: u64, offset: Option<&str>) -> Result<DynamicPage> {
        let mut params = BTreeMap::new();
        params.insert("host_mid".to_string(), host_mid.to_string());
        if let Some(off) = offset.filter(|s| !s.is_empty()) {
            params.insert("offset".to_string(), off.to_string());
        }
        let mixin_key = fetch_wbi_mixin_key_raw(&self.bili.client, self.api).await?;
        let signed = sign_wbi_params(&params, &mixin_key, now_unix_secs());
        let signed_query = build_wbi_query_string(&signed);
        let url = format!(
            "{}/x/polymer/web-dynamic/v1/feed/space?{signed_query}",
            self.api
        );
        let data = call_bili(
            self.bili.client.get(url),
            DEFAULT_TIMEOUT,
            "fetch space dynamics",
        )
        .await?;
        let items = data
            .get("items")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(parse_dynamic_item).collect())
            .unwrap_or_default();
        Ok(DynamicPage {
            has_more: data
                .get("has_more")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            offset: data
                .get("offset")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            items,
        })
    }

    pub async fn get(&self, dynamic_id: &str) -> Result<DynamicItem> {
        let data = call_bili(
            self.bili
                .client
                .get(format!("{}/x/polymer/web-dynamic/v1/feed/detail", self.api))
                .query(&[("id", dynamic_id)]),
            DEFAULT_TIMEOUT,
            "get dynamic detail",
        )
        .await?;
        let item = data
            .get("item")
            .ok_or_else(|| Kind::Custom(format!("dynamic '{dynamic_id}' missing item")))?;
        Ok(parse_dynamic_item(item))
    }

    pub async fn upload_image(&self, filename: &str, bytes: &[u8]) -> Result<UploadedDynamicPic> {
        let csrf = require_csrf(self.bili)?;
        let boundary = format!("----biliup-{:016x}", rand::random::<u64>());
        let mime = guess_image_mime(filename);
        let body = build_multipart_image(&boundary, filename, mime, bytes, &csrf);
        let data = call_bili(
            self.bili
                .client
                .post(format!("{}/x/dynamic/feed/draw/upload_bfs", self.api))
                .header(
                    CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(body),
            DEFAULT_TIMEOUT,
            "upload dynamic image",
        )
        .await?;
        Ok(UploadedDynamicPic {
            img_src: data
                .get("image_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            img_width: data.get("image_width").and_then(Value::as_u64).unwrap_or(0),
            img_height: data
                .get("image_height")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            img_size: data.get("img_size").and_then(Value::as_f64).unwrap_or(0.0),
        })
    }

    pub async fn post(
        &self,
        text: &str,
        pics: &[UploadedDynamicPic],
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        if text.trim().is_empty() && pics.is_empty() {
            return Err(Kind::Custom(
                "dynamic post requires non-empty text or at least one image".into(),
            ));
        }
        let scene = if pics.is_empty() { 1 } else { 2 };
        if let Some(preview) = gate.check(
            "dynamic.post",
            "self",
            json!({ "text": text, "scene": scene, "pic_count": pics.len() }),
            vec!["Publishes a new public Bilibili dynamic post".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let csrf = require_csrf(self.bili)?;
        let uid = current_uid(self.bili).unwrap_or(0);
        let upload_id = format!("{uid}_{}_{}", now_unix_secs(), rand::random::<u32>());
        let mut dyn_req = json!({
            "content": {
                "contents": [{ "raw_text": text, "type": 1, "biz_id": "" }]
            },
            "scene": scene,
            "meta": {
                "app_meta": { "from": "create.dynamic.web", "mobi_app": "web" }
            },
            "upload_id": upload_id,
        });
        if !pics.is_empty() {
            dyn_req["pics"] = serde_json::to_value(pics)?;
        }
        let data = call_bili(
            self.bili
                .client
                .post(format!("{}/x/dynamic/feed/create/dyn", self.api))
                .query(&[("csrf", csrf)])
                .json(&json!({ "dyn_req": dyn_req })),
            DEFAULT_TIMEOUT,
            "post dynamic",
        )
        .await?;
        Ok(WriteOutcome::Executed(data))
    }

    pub async fn repost(
        &self,
        target: &str,
        text: &str,
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Err(Kind::Custom("repost target must not be empty".into()));
        }
        let vid_target = parse_vid_case_insensitive(trimmed)
            .or_else(|| {
                if trimmed.starts_with("BV") || trimmed.starts_with("av") {
                    Vid::from_str(trimmed).ok()
                } else {
                    None
                }
            });
        if let Some(preview) = gate.check(
            "dynamic.repost",
            trimmed,
            json!({
                "target": trimmed,
                "is_video": vid_target.is_some(),
                "text": text,
            }),
            vec!["Publishes a public repost dynamic".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let csrf = require_csrf(self.bili)?;
        let comment = if text.trim().is_empty() {
            "转发动态"
        } else {
            text
        };
        let mut web_repost_src = if let Some(ref vid) = vid_target {
            let aid = resolve_aid(self.bili, self.api, vid).await?;
            json!({ "re_type": 8, "oid_str": aid.to_string() })
        } else {
            json!({ "dyn_id_str": trimmed })
        };
        let scene = if vid_target.is_some() { 5 } else { 4 };
        if let Some(obj) = web_repost_src.as_object_mut() {
            obj.entry("dyn_id_str").or_insert_with(|| json!(""));
        }
        let data = call_bili(
            self.bili
                .client
                .post(format!("{}/x/dynamic/feed/create/dyn", self.api))
                .query(&[("csrf", csrf)])
                .json(&json!({
                    "dyn_req": {
                        "content": {
                            "contents": [{ "raw_text": comment, "type": 1, "biz_id": "" }]
                        },
                        "scene": scene,
                        "web_repost_src": web_repost_src,
                        "meta": {
                            "app_meta": { "from": "create.dynamic.web", "mobi_app": "web" }
                        }
                    }
                })),
            DEFAULT_TIMEOUT,
            "repost dynamic",
        )
        .await?;
        Ok(WriteOutcome::Executed(data))
    }

    pub async fn delete(&self, dynamic_id: &str, gate: WriteGate) -> Result<WriteOutcome<Value>> {
        if let Some(preview) = gate.check(
            "dynamic.delete",
            dynamic_id,
            json!({ "dyn_id_str": dynamic_id }),
            vec!["Permanently deletes the specified dynamic post".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let csrf = require_csrf(self.bili)?;
        call_bili(
            self.bili
                .client
                .post(format!("{}/x/dynamic/feed/operate/remove", self.api))
                .query(&[("csrf", csrf)])
                .json(&json!({ "dyn_id_str": dynamic_id })),
            DEFAULT_TIMEOUT,
            "delete dynamic",
        )
        .await?;
        Ok(WriteOutcome::Executed(
            json!({ "deleted": true, "dyn_id_str": dynamic_id }),
        ))
    }
}

// ============================================================================
// 消息与私信（Message）
// ============================================================================

/// 未读消息汇总。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnreadSummary {
    pub reply: u64,
    pub at: u64,
    pub like: u64,
    pub sys_msg: u64,
    pub up: u64,
    pub dm_follow: u64,
    pub dm_unfollow: u64,
}

/// 消息与私信 API 客户端。
pub struct MessageApi<'a> {
    bili: &'a BiliBili,
    api: &'a str,
    vc: &'a str,
}

impl<'a> MessageApi<'a> {
    pub fn new(bili: &'a BiliBili) -> Self {
        Self::with_hosts(bili, DEFAULT_API_HOST, DEFAULT_VC_HOST)
    }

    pub fn with_hosts(bili: &'a BiliBili, api: &'a str, vc: &'a str) -> Self {
        Self {
            bili,
            api: api.trim_end_matches('/'),
            vc: vc.trim_end_matches('/'),
        }
    }

    pub async fn unread(&self) -> Result<UnreadSummary> {
        let feed = call_bili(
            self.bili
                .client
                .get(format!("{}/x/msgfeed/unread", self.api)),
            DEFAULT_TIMEOUT,
            "fetch unread notifications",
        )
        .await?;
        let dm = call_bili(
            self.bili
                .client
                .get(format!(
                    "{}/session_svr/v1/session_svr/single_unread",
                    self.vc
                ))
                .query(&[("build", "0"), ("mobi_app", "web")]),
            DEFAULT_TIMEOUT,
            "fetch unread private messages",
        )
        .await
        .unwrap_or_else(|_| json!({}));
        Ok(UnreadSummary {
            reply: feed.get("reply").and_then(Value::as_u64).unwrap_or(0),
            at: feed.get("at").and_then(Value::as_u64).unwrap_or(0),
            like: feed.get("like").and_then(Value::as_u64).unwrap_or(0),
            sys_msg: feed.get("sys_msg").and_then(Value::as_u64).unwrap_or(0),
            up: feed.get("up").and_then(Value::as_u64).unwrap_or(0),
            dm_follow: dm.get("follow_unread").and_then(Value::as_u64).unwrap_or(0),
            dm_unfollow: dm
                .get("unfollow_unread")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        })
    }

    pub async fn replies(&self, id: Option<u64>, time: Option<u64>) -> Result<Value> {
        self.msgfeed_endpoint(
            "/x/msgfeed/reply",
            id,
            time,
            "reply_time",
            "fetch message replies",
        )
        .await
    }

    pub async fn likes(&self, id: Option<u64>, time: Option<u64>) -> Result<Value> {
        self.msgfeed_endpoint(
            "/x/msgfeed/like",
            id,
            time,
            "like_time",
            "fetch message likes",
        )
        .await
    }

    pub async fn mentions(&self, id: Option<u64>, time: Option<u64>) -> Result<Value> {
        self.msgfeed_endpoint(
            "/x/msgfeed/at",
            id,
            time,
            "at_time",
            "fetch message mentions",
        )
        .await
    }

    async fn msgfeed_endpoint(
        &self,
        path: &str,
        id: Option<u64>,
        time: Option<u64>,
        time_param: &str,
        action: &str,
    ) -> Result<Value> {
        let mut query = Vec::new();
        if let Some(i) = id {
            query.push(("id", i.to_string()));
        }
        if let Some(t) = time {
            query.push((time_param, t.to_string()));
        }
        call_bili(
            self.bili
                .client
                .get(format!("{}{path}", self.api))
                .query(&query),
            DEFAULT_TIMEOUT,
            action,
        )
        .await
    }

    pub async fn sessions(&self, size: u32) -> Result<Value> {
        call_bili(
            self.bili
                .client
                .get(format!(
                    "{}/session_svr/v1/session_svr/get_sessions",
                    self.vc
                ))
                .query(&[
                    ("session_type", "1".to_string()),
                    ("group_fold", "1".to_string()),
                    ("unfollow_fold", "0".to_string()),
                    ("sort_rule", "2".to_string()),
                    ("size", size.clamp(1, 50).to_string()),
                ]),
            DEFAULT_TIMEOUT,
            "fetch private message sessions",
        )
        .await
    }

    pub async fn session_history(&self, talker_id: u64, size: u32) -> Result<Value> {
        call_bili(
            self.bili
                .client
                .get(format!(
                    "{}/svr_sync/v1/svr_sync/fetch_session_msgs",
                    self.vc
                ))
                .query(&[
                    ("talker_id", talker_id.to_string()),
                    ("session_type", "1".to_string()),
                    ("size", size.clamp(1, 50).to_string()),
                ]),
            DEFAULT_TIMEOUT,
            "fetch private message history",
        )
        .await
    }

    pub async fn send_message(
        &self,
        talker_id: u64,
        text: &str,
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        if text.trim().is_empty() {
            return Err(Kind::Custom("private message text must not be empty".into()));
        }
        if let Some(preview) = gate.check(
            "message.send",
            format!("uid={talker_id}"),
            json!({ "talker_id": talker_id, "text": text }),
            vec!["Sends a direct private message to the specified Bilibili user".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let sender_uid = current_uid(self.bili)
            .ok_or_else(|| Kind::Custom("could not determine sender uid from credentials".into()))?;
        let csrf = require_csrf(self.bili)?;
        let content = serde_json::to_string(&json!({ "content": text }))?;
        let dev_id = format!(
            "{:08X}-{:04X}-4{:03X}-8{:03X}-{:012X}",
            rand::random::<u32>(),
            rand::random::<u16>(),
            rand::random::<u16>() & 0x0FFF,
            rand::random::<u16>() & 0x0FFF,
            rand::random::<u64>() & 0x0000_FFFF_FFFF_FFFF
        );
        let data = call_bili(
            self.bili
                .client
                .post(format!("{}/web_im/v1/web_im/send_msg", self.vc))
                .form(&[
                    ("msg[sender_uid]", sender_uid.to_string()),
                    ("msg[receiver_id]", talker_id.to_string()),
                    ("msg[receiver_type]", "1".to_string()),
                    ("msg[msg_type]", "1".to_string()),
                    ("msg[msg_status]", "0".to_string()),
                    ("msg[content]", content),
                    ("msg[timestamp]", now_unix_secs().to_string()),
                    ("msg[new_face_version]", "0".to_string()),
                    ("msg[dev_id]", dev_id),
                    ("csrf", csrf.clone()),
                    ("csrf_token", csrf),
                ]),
            DEFAULT_TIMEOUT,
            "send private message",
        )
        .await?;
        Ok(WriteOutcome::Executed(data))
    }

    /// 标记私信会话已读至指定序列号（`update_ack`，受 `WriteGate` 保护）。
    pub async fn update_ack(
        &self,
        talker_id: u64,
        ack_seqno: u64,
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        if talker_id == 0 {
            return Err(Kind::Custom("talker_id must be greater than 0".into()));
        }
        if let Some(preview) = gate.check(
            "message.ack",
            format!("uid={talker_id}"),
            json!({ "talker_id": talker_id, "ack_seqno": ack_seqno }),
            vec!["Marks private message session as read up to the given sequence number".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let csrf = require_csrf(self.bili)?;
        let data = call_bili(
            self.bili
                .client
                .post(format!("{}/session_svr/v1/session_svr/update_ack", self.vc))
                .form(&[
                    ("talker_id", talker_id.to_string()),
                    ("session_type", "1".to_string()),
                    ("ack_seqno", ack_seqno.to_string()),
                    ("build", "0".to_string()),
                    ("mobi_app", "web".to_string()),
                    ("csrf", csrf.clone()),
                    ("csrf_token", csrf),
                ]),
            DEFAULT_TIMEOUT,
            "acknowledge private messages",
        )
        .await?;
        Ok(WriteOutcome::Executed(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{Method, Uri};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    fn test_bili() -> BiliBili {
        BiliBili {
            client: reqwest::Client::new(),
            login_info: serde_json::from_value(json!({
                "cookie_info": {"cookies": [
                    {"name": "bili_jct", "value": "dyn-csrf"},
                    {"name": "DedeUserID", "value": "42"}
                ]},
                "sso": [],
                "token_info": { "access_token": "", "expires_in": 0, "mid": 42, "refresh_token": "" },
                "platform": null
            }))
            .unwrap(),
        }
    }

    #[derive(Clone)]
    struct St {
        routes: Arc<HashMap<String, Value>>,
        reqs: Arc<Mutex<Vec<(Method, String, String, String)>>>,
    }

    async fn mock(routes: Vec<(&str, Value)>) -> (String, Arc<Mutex<Vec<(Method, String, String, String)>>>) {
        async fn h(State(s): State<St>, m: Method, u: Uri, b: Bytes) -> axum::Json<Value> {
            let p = u.path().to_string();
            s.reqs.lock().unwrap().push((
                m,
                p.clone(),
                u.query().unwrap_or("").to_string(),
                String::from_utf8_lossy(&b).to_string(),
            ));
            axum::Json(
                s.routes
                    .get(&p)
                    .cloned()
                    .unwrap_or_else(|| json!({"code": -404})),
            )
        }
        let reqs = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new().fallback(h).with_state(St {
            routes: Arc::new(routes.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
            reqs: reqs.clone(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, reqs)
    }

    #[tokio::test]
    async fn dynamic_feed_filter_post_upload_and_delete() {
        let (base, reqs) = mock(vec![
            ("/x/polymer/web-dynamic/v1/feed/all", json!({
                "code": 0,
                "data": {
                    "has_more": true,
                    "offset": "100",
                    "items": [
                        {
                            "id_str": "1", "type": "DYNAMIC_TYPE_AV",
                            "modules": {
                                "module_author": {"name": "UP1", "mid": 1, "pub_ts": 500},
                                "module_dynamic": {"desc": {"text": "新视频"}, "major": {"archive": {"bvid": "BV1z", "title": "演示"}}},
                                "module_stat": {"like": {"count": 10}, "comment": {"count": 2}, "forward": {"count": 1}}
                            }
                        },
                        {
                            "id_str": "2", "type": "DYNAMIC_TYPE_DRAW",
                            "modules": {
                                "module_author": {"name": "UP2", "mid": 2, "pub_ts": 400},
                                "module_dynamic": {"desc": {"text": "图文"}},
                                "module_stat": {"like": {"count": 3}, "comment": {"count": 0}, "forward": {"count": 0}}
                            }
                        }
                    ]
                }
            })),
            ("/x/dynamic/feed/draw/upload_bfs", json!({"code": 0, "data": {"image_url": "https://i0.hdslb.com/x.png", "image_width": 800, "image_height": 600, "img_size": 12.5}})),
            ("/x/dynamic/feed/create/dyn", json!({"code": 0, "data": {"dyn_id_str": "999"}})),
            ("/x/dynamic/feed/operate/remove", json!({"code": 0, "data": null})),
        ]).await;
        let bili = test_bili();
        let api = DynamicApi::with_host(&bili, &base);
        let draw_page = api.feed(DynamicTypeFilter::Draw, None, 1).await.unwrap();
        assert_eq!(draw_page.items.len(), 1);
        assert_eq!(draw_page.items[0].id, "2");

        let pic = api.upload_image("pic.png", b"png-bytes").await.unwrap();
        assert_eq!(pic.img_width, 800);

        let before = reqs.lock().unwrap().len();
        assert!(api.post("hello", &[pic.clone()], WriteGate::preview_only()).await.unwrap().is_preview());
        assert_eq!(reqs.lock().unwrap().len(), before);

        api.post("hello", &[pic], WriteGate::confirmed()).await.unwrap();
        let post_req = reqs.lock().unwrap().last().unwrap().clone();
        assert!(post_req.2.contains("csrf=dyn-csrf"));
        assert!(post_req.3.contains("\"scene\":2"));

        api.delete("999", WriteGate::confirmed()).await.unwrap();
        assert_eq!(reqs.lock().unwrap().last().unwrap().1, "/x/dynamic/feed/operate/remove");
    }

    #[tokio::test]
    async fn message_unread_and_send_gate() {
        let (base, reqs) = mock(vec![
            ("/x/msgfeed/unread", json!({"code": 0, "data": {"reply": 3, "at": 1, "like": 5, "sys_msg": 0, "up": 2}})),
            ("/session_svr/v1/session_svr/single_unread", json!({"code": 0, "data": {"follow_unread": 4, "unfollow_unread": 1}})),
            ("/web_im/v1/web_im/send_msg", json!({"code": 0, "data": {"msg_key": 123}})),
        ]).await;
        let bili = test_bili();
        let api = MessageApi::with_hosts(&bili, &base, &base);
        let unread = api.unread().await.unwrap();
        assert_eq!(unread.reply, 3);
        assert_eq!(unread.dm_follow, 4);

        let before = reqs.lock().unwrap().len();
        assert!(api.send_message(99, "你好", WriteGate::unconfirmed()).await.is_err());
        assert!(api.send_message(99, "你好", WriteGate::preview_only()).await.unwrap().is_preview());
        assert_eq!(reqs.lock().unwrap().len(), before);

        api.send_message(99, "你好", WriteGate::confirmed()).await.unwrap();
        let sent = reqs.lock().unwrap().last().unwrap().clone();
        assert_eq!(sent.1, "/web_im/v1/web_im/send_msg");
        assert!(sent.3.contains("msg%5Bsender_uid%5D=42"));
        assert!(sent.3.contains("csrf=dyn-csrf"));
    }

    #[test]
    fn multipart_builder_sanitizes_filename_and_includes_csrf() {
        let body = build_multipart_image("bnd", "a\"b\r\n.png", "image/png", b"IMG", "tok");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("filename=\"a_b__.png\""));
        assert!(text.contains("Content-Type: image/png"));
        assert!(text.contains("tok"));
    }

    #[tokio::test]
    async fn dynamic_repost_video_vs_dyn_id_and_message_sessions() {
        let (base, reqs) = mock(vec![
            ("/x/web-interface/view", json!({"code": 0, "data": {"aid": 321, "bvid": "BV321"}})),
            ("/x/dynamic/feed/create/dyn", json!({"code": 0, "data": {"dyn_id_str": "777"}})),
            ("/session_svr/v1/session_svr/get_sessions", json!({"code": 0, "data": {"session_list": [{"talker_id": 88}]}})),
            ("/svr_sync/v1/svr_sync/fetch_session_msgs", json!({"code": 0, "data": {"messages": [{"msg_key": 1}]}})),
            ("/x/msgfeed/at", json!({"code": 0, "data": {"items": []}})),
        ]).await;
        let bili = test_bili();
        let dyn_api = DynamicApi::with_host(&bili, &base);
        dyn_api.repost("BV321", "好视频", WriteGate::confirmed()).await.unwrap();
        let r1 = reqs.lock().unwrap().last().unwrap().clone();
        assert!(r1.3.contains("\"scene\":5"));
        assert!(r1.3.contains("\"oid_str\":\"321\""));

        dyn_api.repost("1234567890", "", WriteGate::confirmed()).await.unwrap();
        let r2 = reqs.lock().unwrap().last().unwrap().clone();
        assert!(r2.3.contains("\"scene\":4"));
        assert!(r2.3.contains("\"dyn_id_str\":\"1234567890\""));

        let msg_api = MessageApi::with_hosts(&bili, &base, &base);
        let sess = msg_api.sessions(10).await.unwrap();
        assert_eq!(sess["session_list"][0]["talker_id"], 88);
        let hist = msg_api.session_history(88, 10).await.unwrap();
        assert_eq!(hist["messages"].as_array().unwrap().len(), 1);
        assert!(msg_api.mentions(None, None).await.is_ok());
    }

    #[tokio::test]
    async fn dynamic_space_wbi_repost_case_insensitive_msg_cursors_and_ack() {
        let (base, reqs) = mock(vec![
            (
                "/x/web-interface/nav",
                json!({
                    "code": -101,
                    "data": {
                        "isLogin": false,
                        "wbi_img": {
                            "img_url": "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png",
                            "sub_url": "https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"
                        }
                    }
                }),
            ),
            (
                "/x/polymer/web-dynamic/v1/feed/space",
                json!({"code": 0, "data": {"has_more": false, "offset": "", "items": []}}),
            ),
            (
                "/x/web-interface/view",
                json!({"code": 0, "data": {"aid": 321, "bvid": "BV321"}}),
            ),
            (
                "/x/dynamic/feed/create/dyn",
                json!({"code": 0, "data": {"dyn_id_str": "888"}}),
            ),
            ("/x/msgfeed/like", json!({"code": 0, "data": {"total": {"items": []}}})),
            ("/x/msgfeed/at", json!({"code": 0, "data": {"items": []}})),
            ("/session_svr/v1/session_svr/update_ack", json!({"code": 0, "data": {}})),
        ])
        .await;
        let bili = test_bili();
        let dyn_api = DynamicApi::with_host(&bili, &base);

        let page = dyn_api.space(42, Some("off1")).await.unwrap();
        assert!(!page.has_more);
        let space_req = reqs
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.1 == "/x/polymer/web-dynamic/v1/feed/space")
            .unwrap()
            .clone();
        assert!(space_req.2.contains("w_rid="), "space must be WBI-signed: {}", space_req.2);
        assert!(space_req.2.contains("wts="), "space must include wts: {}", space_req.2);

        dyn_api
            .repost("bv321", "小写BV", WriteGate::confirmed())
            .await
            .unwrap();
        let r_bv = reqs.lock().unwrap().last().unwrap().clone();
        assert!(r_bv.3.contains("\"scene\":5"), "{}", r_bv.3);

        dyn_api
            .repost("AV321", "大写AV", WriteGate::confirmed())
            .await
            .unwrap();
        let r_av = reqs.lock().unwrap().last().unwrap().clone();
        assert!(r_av.3.contains("\"scene\":5"), "{}", r_av.3);
        assert!(r_av.3.contains("\"oid_str\":\"321\""), "{}", r_av.3);

        let msg_api = MessageApi::with_hosts(&bili, &base, &base);
        msg_api.likes(Some(1), Some(12345)).await.unwrap();
        let like_req = reqs.lock().unwrap().last().unwrap().clone();
        assert!(like_req.2.contains("like_time=12345"), "{}", like_req.2);

        msg_api.mentions(Some(2), Some(67890)).await.unwrap();
        let at_req = reqs.lock().unwrap().last().unwrap().clone();
        assert!(at_req.2.contains("at_time=67890"), "{}", at_req.2);

        let before = reqs.lock().unwrap().len();
        assert!(msg_api.update_ack(88, 55, WriteGate::unconfirmed()).await.is_err());
        assert!(
            msg_api
                .update_ack(88, 55, WriteGate::preview_only())
                .await
                .unwrap()
                .is_preview()
        );
        assert_eq!(reqs.lock().unwrap().len(), before);

        msg_api
            .update_ack(88, 55, WriteGate::confirmed())
            .await
            .unwrap();
        let ack_req = reqs.lock().unwrap().last().unwrap().clone();
        assert_eq!(ack_req.1, "/session_svr/v1/session_svr/update_ack");
        assert!(ack_req.3.contains("talker_id=88"), "{}", ack_req.3);
        assert!(ack_req.3.contains("ack_seqno=55"), "{}", ack_req.3);
        assert!(ack_req.3.contains("csrf=dyn-csrf"), "{}", ack_req.3);
    }
}
