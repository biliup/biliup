//! 评论管理与本地回复草稿箱（二.6 Comment）。

use super::library::{
    DEFAULT_API_HOST, DEFAULT_TIMEOUT, WriteGate, WriteOutcome, call_bili, now_unix_secs,
    require_csrf, resolve_aid, to_csv, write_private_file,
};
use crate::error::{Kind, Result};
use crate::uploader::bilibili::{BiliBili, Vid};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;

/// 评论排序方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommentSort {
    Hot,
    Time,
}

impl CommentSort {
    pub fn api_sort(self) -> &'static str {
        match self {
            Self::Hot => "2",
            Self::Time => "0",
        }
    }
}

/// 标准化评论条目。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommentItem {
    pub rpid: u64,
    pub root: u64,
    pub parent: u64,
    pub mid: u64,
    pub uname: String,
    pub message: String,
    pub like: u64,
    pub rcount: u64,
    pub ctime: u64,
}

/// 评论分页响应。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommentPage {
    pub oid: u64,
    pub page: u32,
    pub page_size: u32,
    pub total: u64,
    pub replies: Vec<CommentItem>,
}

/// 收到的回复通知条目（`/x/msgfeed/reply`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InboxReply {
    pub id: u64,
    pub from_mid: u64,
    pub from_user: String,
    pub subject_id: u64,
    pub root_id: u64,
    pub source_id: u64,
    pub title: String,
    pub message: String,
    pub uri: String,
    pub reply_time: u64,
    pub replied: bool,
    pub counts: u64,
}

fn parse_comment(v: &Value) -> CommentItem {
    CommentItem {
        rpid: v.get("rpid").and_then(Value::as_u64).unwrap_or(0),
        root: v.get("root").and_then(Value::as_u64).unwrap_or(0),
        parent: v.get("parent").and_then(Value::as_u64).unwrap_or(0),
        mid: v
            .get("mid")
            .or_else(|| v.pointer("/member/mid"))
            .and_then(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
            .unwrap_or(0),
        uname: v
            .pointer("/member/uname")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        message: v
            .pointer("/content/message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        like: v.get("like").and_then(Value::as_u64).unwrap_or(0),
        rcount: v.get("rcount").and_then(Value::as_u64).unwrap_or(0),
        ctime: v.get("ctime").and_then(Value::as_u64).unwrap_or(0),
    }
}

/// 评论 API 客户端。
pub struct CommentApi<'a> {
    bili: &'a BiliBili,
    api: &'a str,
}

impl<'a> CommentApi<'a> {
    pub fn new(bili: &'a BiliBili) -> Self {
        Self::with_host(bili, DEFAULT_API_HOST)
    }

    pub fn with_host(bili: &'a BiliBili, api: &'a str) -> Self {
        Self {
            bili,
            api: api.trim_end_matches('/'),
        }
    }

    pub async fn list(
        &self,
        vid: &Vid,
        sort: CommentSort,
        pn: u32,
        ps: u32,
    ) -> Result<CommentPage> {
        let oid = resolve_aid(self.bili, self.api, vid).await?;
        let data = call_bili(
            self.bili
                .client
                .get(format!("{}/x/v2/reply", self.api))
                .query(&[
                    ("type", "1".to_string()),
                    ("oid", oid.to_string()),
                    ("sort", sort.api_sort().to_string()),
                    ("pn", pn.max(1).to_string()),
                    ("ps", ps.clamp(1, 49).to_string()),
                ]),
            DEFAULT_TIMEOUT,
            "list comments",
        )
        .await?;
        let page = data.get("page").unwrap_or(&Value::Null);
        let replies = data
            .get("replies")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(parse_comment).collect())
            .unwrap_or_default();
        Ok(CommentPage {
            oid,
            page: page.get("num").and_then(Value::as_u64).unwrap_or(u64::from(pn)) as u32,
            page_size: page.get("size").and_then(Value::as_u64).unwrap_or(u64::from(ps)) as u32,
            total: page.get("count").and_then(Value::as_u64).unwrap_or(0),
            replies,
        })
    }

    pub async fn replies(&self, vid: &Vid, root_rpid: u64, pn: u32, ps: u32) -> Result<CommentPage> {
        let oid = resolve_aid(self.bili, self.api, vid).await?;
        let data = call_bili(
            self.bili
                .client
                .get(format!("{}/x/v2/reply/reply", self.api))
                .query(&[
                    ("type", "1".to_string()),
                    ("oid", oid.to_string()),
                    ("root", root_rpid.to_string()),
                    ("pn", pn.max(1).to_string()),
                    ("ps", ps.clamp(1, 49).to_string()),
                ]),
            DEFAULT_TIMEOUT,
            "list comment replies",
        )
        .await?;
        let page = data.get("page").unwrap_or(&Value::Null);
        let replies = data
            .get("replies")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(parse_comment).collect())
            .unwrap_or_default();
        Ok(CommentPage {
            oid,
            page: page.get("num").and_then(Value::as_u64).unwrap_or(u64::from(pn)) as u32,
            page_size: page.get("size").and_then(Value::as_u64).unwrap_or(u64::from(ps)) as u32,
            total: page.get("count").and_then(Value::as_u64).unwrap_or(0),
            replies,
        })
    }

    pub async fn add(
        &self,
        vid: &Vid,
        message: &str,
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        if message.trim().is_empty() {
            return Err(Kind::Custom("comment message must not be empty".into()));
        }
        if let Some(preview) = gate.check(
            "comment.add",
            vid.to_string(),
            json!({ "vid": vid.to_string(), "message": message }),
            vec!["Publishes a top-level public comment on the video".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let oid = resolve_aid(self.bili, self.api, vid).await?;
        let csrf = require_csrf(self.bili)?;
        let data = call_bili(
            self.bili
                .client
                .post(format!("{}/x/v2/reply/add", self.api))
                .form(&[
                    ("type", "1".to_string()),
                    ("oid", oid.to_string()),
                    ("message", message.to_string()),
                    ("csrf", csrf),
                ]),
            DEFAULT_TIMEOUT,
            "add comment",
        )
        .await?;
        Ok(WriteOutcome::Executed(data))
    }

    pub async fn reply(
        &self,
        vid: &Vid,
        root_rpid: u64,
        parent_rpid: u64,
        message: &str,
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        if message.trim().is_empty() {
            return Err(Kind::Custom("reply message must not be empty".into()));
        }
        if let Some(preview) = gate.check(
            "comment.reply",
            format!("{vid}#rpid={parent_rpid}"),
            json!({
                "vid": vid.to_string(),
                "root": root_rpid,
                "parent": parent_rpid,
                "message": message,
            }),
            vec!["Publishes a public reply to an existing comment".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let oid = resolve_aid(self.bili, self.api, vid).await?;
        let csrf = require_csrf(self.bili)?;
        let data = call_bili(
            self.bili
                .client
                .post(format!("{}/x/v2/reply/add", self.api))
                .form(&[
                    ("type", "1".to_string()),
                    ("oid", oid.to_string()),
                    ("root", root_rpid.to_string()),
                    ("parent", parent_rpid.to_string()),
                    ("message", message.to_string()),
                    ("csrf", csrf),
                ]),
            DEFAULT_TIMEOUT,
            "reply comment",
        )
        .await?;
        Ok(WriteOutcome::Executed(data))
    }

    pub async fn delete(
        &self,
        vid: &Vid,
        rpid: u64,
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        if let Some(preview) = gate.check(
            "comment.delete",
            format!("{vid}#rpid={rpid}"),
            json!({ "vid": vid.to_string(), "rpid": rpid }),
            vec!["Permanently deletes comment".to_string()],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let oid = resolve_aid(self.bili, self.api, vid).await?;
        let csrf = require_csrf(self.bili)?;
        call_bili(
            self.bili
                .client
                .post(format!("{}/x/v2/reply/del", self.api))
                .form(&[
                    ("type", "1".to_string()),
                    ("oid", oid.to_string()),
                    ("rpid", rpid.to_string()),
                    ("csrf", csrf),
                ]),
            DEFAULT_TIMEOUT,
            "delete comment",
        )
        .await?;
        Ok(WriteOutcome::Executed(
            json!({ "deleted": true, "oid": oid, "rpid": rpid }),
        ))
    }

    pub async fn top(
        &self,
        vid: &Vid,
        rpid: u64,
        unpin: bool,
        gate: WriteGate,
    ) -> Result<WriteOutcome<Value>> {
        let action_code = if unpin { "0" } else { "1" };
        let label = if unpin { "unpin" } else { "pin" };
        if let Some(preview) = gate.check(
            if unpin { "comment.unpin" } else { "comment.pin" },
            format!("{vid}#rpid={rpid}"),
            json!({ "vid": vid.to_string(), "rpid": rpid, "action": action_code }),
            vec![format!("Will {label} comment {rpid} on {vid}")],
        )? {
            return Ok(WriteOutcome::Preview(preview));
        }
        let oid = resolve_aid(self.bili, self.api, vid).await?;
        let csrf = require_csrf(self.bili)?;
        call_bili(
            self.bili
                .client
                .post(format!("{}/x/v2/reply/top", self.api))
                .form(&[
                    ("type", "1".to_string()),
                    ("oid", oid.to_string()),
                    ("rpid", rpid.to_string()),
                    ("action", action_code.to_string()),
                    ("csrf", csrf),
                ]),
            DEFAULT_TIMEOUT,
            "top comment",
        )
        .await?;
        Ok(WriteOutcome::Executed(
            json!({ "pinned": !unpin, "oid": oid, "rpid": rpid }),
        ))
    }

    pub async fn inbox(&self, unanswered: bool, limit: usize) -> Result<Vec<InboxReply>> {
        let data = call_bili(
            self.bili
                .client
                .get(format!("{}/x/msgfeed/reply", self.api)),
            DEFAULT_TIMEOUT,
            "fetch comment inbox",
        )
        .await?;
        let items = data
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let parsed: Vec<InboxReply> = items
            .iter()
            .map(|v| {
                let user = v.get("user").unwrap_or(&Value::Null);
                let item = v.get("item").unwrap_or(&Value::Null);
                let counts = v.get("counts").and_then(Value::as_u64).unwrap_or(0);
                let is_replied = v
                    .get("is_replied")
                    .and_then(Value::as_bool)
                    .or_else(|| item.get("is_replied").and_then(Value::as_bool))
                    .unwrap_or(counts > 1);
                InboxReply {
                    id: v.get("id").and_then(Value::as_u64).unwrap_or(0),
                    from_mid: user.get("mid").and_then(Value::as_u64).unwrap_or(0),
                    from_user: user
                        .get("nickname")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    subject_id: item.get("subject_id").and_then(Value::as_u64).unwrap_or(0),
                    root_id: item.get("root_id").and_then(Value::as_u64).unwrap_or(0),
                    source_id: item.get("source_id").and_then(Value::as_u64).unwrap_or(0),
                    title: item
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    message: item
                        .get("source_content")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    uri: item
                        .get("uri")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    reply_time: v.get("reply_time").and_then(Value::as_u64).unwrap_or(0),
                    replied: is_replied,
                    counts,
                }
            })
            .filter(|r| !unanswered || (!r.replied && !r.message.trim().is_empty()))
            .take(limit)
            .collect();
        Ok(parsed)
    }

    pub async fn export(
        &self,
        vid: &Vid,
        max_pages: u32,
        sort: CommentSort,
    ) -> Result<Vec<CommentItem>> {
        let mut all = Vec::new();
        for pn in 1..=max_pages.max(1) {
            let page = self.list(vid, sort, pn, 20).await?;
            if page.replies.is_empty() {
                break;
            }
            let fetched = page.replies.len();
            all.extend(page.replies);
            if page.total > 0 && all.len() as u64 >= page.total {
                break;
            }
            if fetched < 20 && page.total == 0 {
                break;
            }
        }
        Ok(all)
    }
}

/// 格式化导出评论为 JSON / JSONL / CSV。
pub fn format_comments_export(items: &[CommentItem], format: &str) -> Result<String> {
    match format.to_ascii_lowercase().as_str() {
        "json" => Ok(serde_json::to_string_pretty(items)?),
        "jsonl" => {
            let mut out = String::new();
            for item in items {
                out.push_str(&serde_json::to_string(item)?);
                out.push('\n');
            }
            Ok(out)
        }
        "csv" => {
            let headers = ["rpid", "root", "parent", "mid", "uname", "message", "like", "rcount", "ctime"];
            let rows: Vec<Vec<String>> = items
                .iter()
                .map(|c| {
                    vec![
                        c.rpid.to_string(),
                        c.root.to_string(),
                        c.parent.to_string(),
                        c.mid.to_string(),
                        c.uname.clone(),
                        c.message.clone(),
                        c.like.to_string(),
                        c.rcount.to_string(),
                        c.ctime.to_string(),
                    ]
                })
                .collect();
            Ok(to_csv(&headers, &rows))
        }
        other => Err(Kind::Custom(format!(
            "unsupported comment export format '{other}' (expected json, jsonl, or csv)"
        ))),
    }
}

// ============================================================================
// 本地回复草稿管理（Drafts）
// ============================================================================

/// 待人工审核发出的评论回复草稿。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommentDraft {
    pub id: String,
    pub vid: String,
    pub rpid: Option<u64>,
    pub target_user: Option<String>,
    pub message: String,
    pub created_at: u64,
    pub status: String,
}

/// 本地草稿文件 CRUD（`config_dir/comment_drafts.json`）。
pub struct CommentDraftStore;

impl CommentDraftStore {
    pub fn load(path: &Path) -> Result<Vec<CommentDraft>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let text = std::fs::read_to_string(path)?;
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        Ok(serde_json::from_str(&text)?)
    }

    pub fn save(path: &Path, drafts: &[CommentDraft]) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(drafts)?;
        write_private_file(path, &bytes)?;
        Ok(())
    }

    pub fn create(
        path: &Path,
        vid: &str,
        rpid: Option<u64>,
        target_user: Option<String>,
        message: &str,
    ) -> Result<CommentDraft> {
        if message.trim().is_empty() {
            return Err(Kind::Custom("draft message must not be empty".into()));
        }
        let mut drafts = Self::load(path)?;
        let id = format!("draft-{}-{:04x}", now_unix_secs(), rand::random::<u16>());
        let draft = CommentDraft {
            id,
            vid: vid.to_string(),
            rpid,
            target_user,
            message: message.to_string(),
            created_at: now_unix_secs(),
            status: "pending".to_string(),
        };
        drafts.push(draft.clone());
        Self::save(path, &drafts)?;
        Ok(draft)
    }

    pub fn get(path: &Path, id: &str) -> Result<Option<CommentDraft>> {
        Ok(Self::load(path)?.into_iter().find(|d| d.id == id))
    }

    pub fn mark_sent(path: &Path, id: &str) -> Result<CommentDraft> {
        let mut drafts = Self::load(path)?;
        let Some(draft) = drafts.iter_mut().find(|d| d.id == id) else {
            return Err(Kind::Custom(format!("draft '{id}' not found")));
        };
        draft.status = "sent".to_string();
        let updated = draft.clone();
        Self::save(path, &drafts)?;
        Ok(updated)
    }

    pub fn delete(path: &Path, id: &str) -> Result<bool> {
        let mut drafts = Self::load(path)?;
        let before = drafts.len();
        drafts.retain(|d| d.id != id);
        if drafts.len() == before {
            return Ok(false);
        }
        Self::save(path, &drafts)?;
        Ok(true)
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
                    {"name": "SESSDATA", "value": "s"},
                    {"name": "bili_jct", "value": "jct-99"}
                ]},
                "sso": [],
                "token_info": { "access_token": "", "expires_in": 0, "mid": 1, "refresh_token": "" },
                "platform": null
            }))
            .unwrap(),
        }
    }

    #[derive(Clone)]
    struct StateMap {
        routes: Arc<HashMap<String, Value>>,
        reqs: Arc<Mutex<Vec<(Method, String, String, String)>>>,
    }

    async fn mock(routes: Vec<(&str, Value)>) -> (String, Arc<Mutex<Vec<(Method, String, String, String)>>>) {
        async fn h(State(s): State<StateMap>, m: Method, u: Uri, b: Bytes) -> axum::Json<Value> {
            let path = u.path().to_string();
            s.reqs.lock().unwrap().push((
                m,
                path.clone(),
                u.query().unwrap_or("").to_string(),
                String::from_utf8_lossy(&b).to_string(),
            ));
            axum::Json(
                s.routes
                    .get(&path)
                    .cloned()
                    .unwrap_or_else(|| json!({"code": -404, "message": "not found"})),
            )
        }
        let reqs = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new().fallback(h).with_state(StateMap {
            routes: Arc::new(routes.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
            reqs: reqs.clone(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (addr, reqs)
    }

    #[test]
    fn draft_store_crud_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("comment_drafts.json");
        let created = CommentDraftStore::create(
            &path,
            "BV1abc",
            Some(999),
            Some("viewer".into()),
            "感谢支持！",
        )
        .unwrap();
        assert_eq!(created.status, "pending");
        assert_eq!(CommentDraftStore::load(&path).unwrap().len(), 1);
        assert_eq!(
            CommentDraftStore::get(&path, &created.id).unwrap().unwrap().target_user.as_deref(),
            Some("viewer")
        );
        let sent = CommentDraftStore::mark_sent(&path, &created.id).unwrap();
        assert_eq!(sent.status, "sent");
        assert!(CommentDraftStore::delete(&path, &created.id).unwrap());
        assert!(!CommentDraftStore::delete(&path, &created.id).unwrap());
        assert!(CommentDraftStore::load(&path).unwrap().is_empty());
    }

    #[tokio::test]
    async fn comment_list_inbox_top_and_dry_run() {
        let (base, reqs) = mock(vec![
            ("/x/web-interface/view", json!({"code": 0, "data": {"aid": 777}})),
            ("/x/v2/reply", json!({
                "code": 0,
                "data": {
                    "page": {"num": 1, "size": 20, "count": 1},
                    "replies": [{
                        "rpid": 123, "root": 0, "parent": 0, "mid": 8,
                        "member": {"uname": "Tom"},
                        "content": {"message": "好棒, \"厉害\"!"},
                        "like": 5, "rcount": 1, "ctime": 1000
                    }]
                }
            })),
            ("/x/v2/reply/top", json!({"code": 0, "data": null})),
            ("/x/msgfeed/reply", json!({
                "code": 0,
                "data": {
                    "items": [
                        {"id": 1, "counts": 1, "is_replied": false, "reply_time": 10, "user": {"mid": 2, "nickname": "A"}, "item": {"subject_id": 777, "root_id": 0, "source_id": 50, "title": "V1", "source_content": "请问怎么安装？", "uri": "https://bilibili.com"}},
                        {"id": 2, "counts": 2, "is_replied": true, "reply_time": 9, "user": {"mid": 3, "nickname": "B"}, "item": {"subject_id": 777, "root_id": 0, "source_id": 51, "title": "V1", "source_content": "已回复", "uri": "https://bilibili.com"}}
                    ]
                }
            })),
        ]).await;
        let bili = test_bili();
        let api = CommentApi::with_host(&bili, &base);
        let page = api.list(&Vid::Bvid("BV1x".into()), CommentSort::Hot, 1, 20).await.unwrap();
        assert_eq!(page.replies.len(), 1);
        let csv = format_comments_export(&page.replies, "csv").unwrap();
        assert!(csv.contains("\"好棒, \"\"厉害\"\"!\""));

        let unanswered = api.inbox(true, 20).await.unwrap();
        assert_eq!(unanswered.len(), 1);
        assert_eq!(unanswered[0].from_user, "A");

        let count_before = reqs.lock().unwrap().len();
        let preview = api.delete(&Vid::Aid(777), 123, WriteGate::preview_only()).await.unwrap();
        assert!(preview.is_preview());
        assert_eq!(reqs.lock().unwrap().len(), count_before);

        api.top(&Vid::Aid(777), 123, false, WriteGate::confirmed()).await.unwrap();
        let top_req = reqs.lock().unwrap().last().unwrap().clone();
        assert_eq!(top_req.1, "/x/v2/reply/top");
        assert!(top_req.3.contains("action=1"));
        assert!(top_req.3.contains("csrf=jct-99"));
    }

    #[tokio::test]
    async fn comment_reply_and_unconfirmed_guard() {
        let (base, reqs) = mock(vec![("/x/v2/reply/add", json!({"code": 0, "data": {"rpid": 888}}))]).await;
        let bili = test_bili();
        let api = CommentApi::with_host(&bili, &base);
        assert!(api.reply(&Vid::Aid(10), 5, 5, "hi", WriteGate::unconfirmed()).await.is_err());
        assert!(reqs.lock().unwrap().is_empty());

        let out = api.reply(&Vid::Aid(10), 5, 5, "hi", WriteGate::confirmed()).await.unwrap();
        assert!(!out.is_preview());
        let r = &reqs.lock().unwrap()[0];
        assert!(r.3.contains("root=5"));
        assert!(r.3.contains("parent=5"));
        assert!(r.3.contains("csrf=jct-99"));
    }

    #[tokio::test]
    async fn comment_add_export_pagination_and_empty_message_rejection() {
        let (base, reqs) = mock(vec![
            ("/x/v2/reply", json!({
                "code": 0,
                "data": {
                    "page": {"num": 1, "size": 50, "count": 1},
                    "replies": [{"rpid": 1, "mid": 2, "member": {"uname": "U"}, "content": {"message": "m"}, "like": 0, "rcount": 0, "ctime": 1}]
                }
            })),
            ("/x/v2/reply/add", json!({"code": 0, "data": {"rpid": 100}})),
        ]).await;
        let bili = test_bili();
        let api = CommentApi::with_host(&bili, &base);
        assert!(api.add(&Vid::Aid(1), "   ", WriteGate::confirmed()).await.is_err());
        assert!(reqs.lock().unwrap().is_empty());

        let exported = api.export(&Vid::Aid(1), 3, CommentSort::Time).await.unwrap();
        assert_eq!(exported.len(), 1);
        let export_req = reqs.lock().unwrap().last().unwrap().clone();
        assert!(export_req.2.contains("ps=20"), "expected ps=20 in {}", export_req.2);
        let _ = api.list(&Vid::Aid(1), CommentSort::Time, 1, 100).await.unwrap();
        let clamped_req = reqs.lock().unwrap().last().unwrap().clone();
        assert!(clamped_req.2.contains("ps=49"), "expected ps=49 in {}", clamped_req.2);
        let jsonl = format_comments_export(&exported, "jsonl").unwrap();
        assert_eq!(jsonl.lines().count(), 1);
        assert!(format_comments_export(&exported, "xml").is_err());
    }
}
