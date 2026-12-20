//! 一.6 统一业务服务层桥接（Local SQLite 直连 + Remote HTTP `/v1/*` 服务）。
//!
//! 简单操作不要求启动常驻 `biliup server`：
//! - **本地模式**：直接按 `work_dir/data/data.sqlite3` 打开连接池（只读查询在库不存在时优雅返回空列表
//!   而不污染空目录；写操作通过 `ConnectionManager::new_pool` 自动建库并执行迁移），复用 `repositories`、
//!   `vod::store`、`workbench::renders::store` 与 `auto_clip::jobs`。
//! - **远程模式**：当传入 `remote_url`（及可选 Cookie/Token）时，经 HTTP 调用运行中 `biliup server`
//!   的 `/v1/*` 接口，使录制启停、运行时任务取消与重试等实时动作同样生效。

use super::CreatorContext;
use crate::server::auto_clip::jobs as auto_clip_jobs;
use crate::server::config::Config;
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::connection_pool::{ConnectionManager, ConnectionPool};
use crate::server::infrastructure::models::live_streamer::{InsertLiveStreamer, LiveStreamer};
use crate::server::infrastructure::models::upload_streamer::{
    InsertUploadStreamer, UploadStreamer,
};
use crate::server::infrastructure::repositories;
use crate::server::vod::store as vod_store;
use crate::server::workbench::renders::store as render_store;
use error_stack::{Report, ResultExt, bail};
use ormlite::Model;
use reqwest::header::{AUTHORIZATION, COOKIE, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::OnceCell;
use url::Url;

const DEFAULT_LOCAL_SERVER_URL: &str = "http://127.0.0.1:19159";
const REMOTE_TIMEOUT: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// 任务子系统分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    Vod,
    Render,
    Autoclip,
    Upload,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskKind::Vod => "vod",
            TaskKind::Render => "render",
            TaskKind::Autoclip => "autoclip",
            TaskKind::Upload => "upload",
        }
    }

    pub fn parse_prefix(raw: &str) -> Option<(Self, &str)> {
        let (prefix, rest) = raw.split_once(':')?;
        let kind = match prefix.to_ascii_lowercase().as_str() {
            "vod" => TaskKind::Vod,
            "render" => TaskKind::Render,
            "autoclip" | "auto_clip" | "auto-clip" => TaskKind::Autoclip,
            "upload" => TaskKind::Upload,
            _ => return None,
        };
        Some((kind, rest))
    }
}

/// 统一任务视图（聚合 `vod_downloads`、`render_jobs`、`auto_clip_jobs`、`upload_observation_tasks`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedTask {
    /// 全局唯一带前缀标识，如 `vod:12`、`render:5`、`autoclip:3`、`upload:abc`
    pub id: String,
    pub kind: TaskKind,
    pub raw_id: String,
    pub title: String,
    pub status: String,
    pub progress: Option<f64>,
    pub error: Option<String>,
    pub output_path: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub details: Value,
}

/// 统一录制房间视图（融合 `LiveStreamer` 与运行时状态 / 暂停位）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamerRecord {
    #[serde(flatten)]
    pub streamer: LiveStreamer,
    pub status: String,
    pub upload_status: String,
    pub recording_paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_bytes_per_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_streamer_name: Option<String>,
}

/// 历史录制场次的分段条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSegmentEntry {
    pub id: i64,
    pub path: String,
    pub container: String,
    pub state: String,
    pub start_ms: i64,
    pub end_ms: Option<i64>,
    pub bytes: Option<i64>,
    pub danmaku_path: Option<String>,
}

/// 历史录制场次条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHistoryEntry {
    pub id: i64,
    pub streamer_id: Option<i64>,
    pub name: String,
    pub url: String,
    pub title: String,
    pub date: String,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub segments: Vec<SessionSegmentEntry>,
}

enum BridgeBackend {
    Local {
        work_dir: PathBuf,
        db_path: PathBuf,
        ro_pool: OnceCell<ConnectionPool>,
        rw_pool: OnceCell<ConnectionPool>,
    },
    Remote {
        base_url: Url,
        client: reqwest::Client,
    },
}

/// 本地 SQLite 与远端 HTTP `biliup server` 统一的业务服务桥接层。
pub struct ServiceBridge {
    backend: BridgeBackend,
    proxy: Option<String>,
}

impl ServiceBridge {
    /// 构建本地直连 SQLite 的服务桥接。
    pub fn local(work_dir: impl Into<PathBuf>) -> Self {
        let work_dir = work_dir.into();
        let db_path = work_dir.join("data").join("data.sqlite3");
        Self {
            backend: BridgeBackend::Local {
                work_dir,
                db_path,
                ro_pool: OnceCell::new(),
                rw_pool: OnceCell::new(),
            },
            proxy: None,
        }
    }

    /// 构建远程 HTTP `/v1/*` 服务桥接。
    pub fn remote(
        remote_url: &Url,
        auth_cookie_or_token: Option<&str>,
        proxy: Option<&str>,
    ) -> AppResult<Self> {
        let client = build_remote_client(auth_cookie_or_token, proxy, REMOTE_TIMEOUT)?;
        Ok(Self {
            backend: BridgeBackend::Remote {
                base_url: remote_url.clone(),
                client,
            },
            proxy: proxy.map(str::to_owned),
        })
    }

    pub fn from_context(ctx: &CreatorContext) -> AppResult<Self> {
        if let Some(url) = ctx.remote_url.as_ref() {
            Self::remote(url, ctx.remote_auth.as_deref(), ctx.proxy.as_deref())
        } else {
            let mut bridge = Self::local(ctx.work_dir.clone());
            bridge.proxy = ctx.proxy.clone();
            Ok(bridge)
        }
    }

    pub fn is_remote(&self) -> bool {
        matches!(self.backend, BridgeBackend::Remote { .. })
    }

    pub fn mode_label(&self) -> String {
        match &self.backend {
            BridgeBackend::Local { db_path, .. } => format!("local({})", db_path.display()),
            BridgeBackend::Remote { base_url, .. } => format!("remote({base_url})"),
        }
    }

    pub fn local_db_path(&self) -> Option<&Path> {
        match &self.backend {
            BridgeBackend::Local { db_path, .. } => Some(db_path.as_path()),
            BridgeBackend::Remote { .. } => None,
        }
    }

    pub fn local_work_dir(&self) -> Option<&Path> {
        match &self.backend {
            BridgeBackend::Local { work_dir, .. } => Some(work_dir.as_path()),
            BridgeBackend::Remote { .. } => None,
        }
    }

    /// 只读打开本地数据库：若文件尚不存在，直接返回 `Ok(None)`，**不创建目录或空库文件**；
    /// 已存在时严格以 SQLite `read_only(true)` 打开，不修改文件权限、不执行迁移、不争抢写锁。
    async fn pool_readonly(&self) -> AppResult<Option<&ConnectionPool>> {
        let BridgeBackend::Local {
            db_path, ro_pool, ..
        } = &self.backend
        else {
            return Ok(None);
        };
        if let Some(existing) = ro_pool.get() {
            return Ok(Some(existing));
        }
        if !db_path.exists() {
            return Ok(None);
        }
        let opened = ro_pool
            .get_or_try_init(|| async {
                let connect_options = sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(db_path)
                    .read_only(true)
                    .busy_timeout(Duration::from_secs(5));
                sqlx::sqlite::SqlitePoolOptions::new()
                    .max_connections(4)
                    .connect_with(connect_options)
                    .await
                    .change_context(AppError::Custom(format!(
                        "以只读方式打开本地 SQLite 数据库失败: {}",
                        db_path.display()
                    )))
            })
            .await?;
        Ok(Some(opened))
    }

    /// 读写打开本地数据库：不存在时自动建库并执行迁移。
    async fn pool_readwrite(&self) -> AppResult<&ConnectionPool> {
        let BridgeBackend::Local {
            db_path, rw_pool, ..
        } = &self.backend
        else {
            bail!(AppError::Custom("远程模式下不可直接获取本地 SQLite 连接池".into()));
        };
        let db_str = db_path
            .to_str()
            .ok_or_else(|| AppError::Custom(format!("数据库路径包含非 UTF-8 字符: {}", db_path.display())))?;
        rw_pool
            .get_or_try_init(|| async { ConnectionManager::new_pool(db_str).await })
            .await
    }

    fn remote_endpoint(&self, path: &str) -> AppResult<(&reqwest::Client, Url)> {
        let BridgeBackend::Remote { base_url, client } = &self.backend else {
            bail!(AppError::Custom("当前不是远程服务模式".into()));
        };
        let joined = join_api_url(base_url, path)?;
        Ok((client, joined))
    }

    async fn remote_get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> AppResult<T> {
        let (client, url) = self.remote_endpoint(path)?;
        let resp = client
            .get(url.clone())
            .send()
            .await
            .map_err(|e| Report::new(AppError::Custom(format!("请求远端 {url} 失败: {e}"))))?;
        decode_remote_json(resp, &url).await
    }

    async fn remote_get_json_optional<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> AppResult<Option<T>> {
        let (client, url) = self.remote_endpoint(path)?;
        let resp = client
            .get(url.clone())
            .send()
            .await
            .map_err(|e| Report::new(AppError::Custom(format!("请求远端 {url} 失败: {e}"))))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        decode_remote_json(resp, &url).await.map(Some)
    }

    async fn remote_send_json<B: Serialize, T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
    ) -> AppResult<T> {
        let (client, url) = self.remote_endpoint(path)?;
        let mut req = client.request(method, url.clone());
        if let Some(payload) = body {
            req = req.json(payload);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| Report::new(AppError::Custom(format!("请求远端 {url} 失败: {e}"))))?;
        decode_remote_json(resp, &url).await
    }

    async fn remote_send_empty(&self, method: reqwest::Method, path: &str) -> AppResult<()> {
        let (client, url) = self.remote_endpoint(path)?;
        let resp = client
            .request(method, url.clone())
            .send()
            .await
            .map_err(|e| Report::new(AppError::Custom(format!("请求远端 {url} 失败: {e}"))))?;
        ensure_remote_success(resp, &url).await?;
        Ok(())
    }

    // =========================================================================
    // 1. 投稿模板（uploadstreamers / /v1/upload/streamers）
    // =========================================================================

    pub async fn list_templates(&self) -> AppResult<Vec<UploadStreamer>> {
        if self.is_remote() {
            return self.remote_get_json("/v1/upload/streamers").await;
        }
        let Some(pool) = self.pool_readonly().await? else {
            return Ok(Vec::new());
        };
        repositories::get_all_uploader(pool).await
    }

    pub async fn get_template(&self, id_or_name: &str) -> AppResult<Option<UploadStreamer>> {
        let needle = id_or_name.trim();
        if needle.is_empty() {
            return Ok(None);
        }
        let all = self.list_templates().await?;
        if let Ok(id) = needle.parse::<i64>()
            && let Some(found) = all.iter().find(|t| t.id == id)
        {
            return Ok(Some(found.clone()));
        }
        Ok(all
            .into_iter()
            .find(|t| t.template_name == needle || t.template_name.eq_ignore_ascii_case(needle)))
    }

    pub async fn create_template(
        &self,
        mut payload: InsertUploadStreamer,
    ) -> AppResult<UploadStreamer> {
        payload.id = None;
        if self.is_remote() {
            return self
                .remote_send_json(reqwest::Method::POST, "/v1/upload/streamers", Some(&payload))
                .await;
        }
        let pool = self.pool_readwrite().await?;
        ormlite::Insert::insert(payload, pool)
            .await
            .change_context(AppError::Unknown)
    }

    pub async fn update_template(
        &self,
        id: i64,
        mut payload: InsertUploadStreamer,
    ) -> AppResult<UploadStreamer> {
        payload.id = Some(id);
        if self.is_remote() {
            return self
                .remote_send_json(reqwest::Method::POST, "/v1/upload/streamers", Some(&payload))
                .await;
        }
        let pool = self.pool_readwrite().await?;
        let exists = UploadStreamer::select()
            .where_("id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .change_context(AppError::Unknown)?;
        if exists.is_none() {
            bail!(AppError::Custom(format!("[NOT_FOUND] 上传模板不存在: id={id}")));
        }
        payload
            .update_all_fields(pool)
            .await
            .change_context(AppError::Unknown)?;
        UploadStreamer::select()
            .where_("id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .change_context(AppError::Unknown)
    }

    pub async fn delete_template(&self, id: i64) -> AppResult<()> {
        if self.is_remote() {
            return self
                .remote_send_empty(reqwest::Method::DELETE, &format!("/v1/upload/streamers/{id}"))
                .await;
        }
        let pool = self.pool_readwrite().await?;
        // 与服务端 delete_template_endpoint 保持完全一致的安全语义：有主播引用时拒绝删除，避免外键级联误删房间。
        let deleted = sqlx::query(
            "DELETE FROM uploadstreamers WHERE id = ?1
               AND NOT EXISTS (SELECT 1 FROM livestreamers WHERE upload_streamers_id = ?1)",
        )
        .bind(id)
        .execute(pool)
        .await
        .change_context(AppError::Unknown)?
        .rows_affected();
        if deleted > 0 {
            return Ok(());
        }
        let in_use: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM livestreamers WHERE upload_streamers_id = ?")
                .bind(id)
                .fetch_one(pool)
                .await
                .change_context(AppError::Unknown)?;
        if in_use > 0 {
            bail!(AppError::Custom(format!(
                "[CONFLICT] 还有 {in_use} 个录制主播正在使用模板 id={id}，请先解除绑定后再删除"
            )));
        }
        bail!(AppError::Custom(format!("[NOT_FOUND] 上传模板不存在: id={id}")));
    }

    // =========================================================================
    // 2. 录制房间（livestreamers / /v1/streamers）
    // =========================================================================

    pub async fn list_streamers(&self) -> AppResult<Vec<StreamerRecord>> {
        if self.is_remote() {
            let raw: Vec<Value> = self.remote_get_json("/v1/streamers").await?;
            return raw.into_iter().map(parse_remote_streamer_record).collect();
        }
        let Some(pool) = self.pool_readonly().await? else {
            return Ok(Vec::new());
        };
        let streamers = repositories::get_all_streamer(pool).await?;
        let pause_rows: Vec<(i64, i64)> =
            sqlx::query_as("SELECT id, recording_paused FROM livestreamers")
                .fetch_all(pool)
                .await
                .unwrap_or_default();
        let pause_map: std::collections::HashMap<i64, bool> = pause_rows
            .into_iter()
            .map(|(id, p)| (id, p != 0))
            .collect();

        Ok(streamers
            .into_iter()
            .map(|streamer| {
                let paused = pause_map.get(&streamer.id).copied().unwrap_or(false);
                StreamerRecord {
                    status: if paused {
                        "Paused".to_string()
                    } else {
                        "Idle".to_string()
                    },
                    upload_status: "Idle".to_string(),
                    recording_paused: paused,
                    session_id: None,
                    live_bytes_per_sec: None,
                    live_streamer_name: None,
                    streamer,
                }
            })
            .collect())
    }

    pub async fn get_streamer(&self, id_or_url_or_remark: &str) -> AppResult<Option<StreamerRecord>> {
        let needle = id_or_url_or_remark.trim();
        if needle.is_empty() {
            return Ok(None);
        }
        let all = self.list_streamers().await?;
        if let Ok(id) = needle.parse::<i64>()
            && let Some(found) = all.iter().find(|s| s.streamer.id == id)
        {
            return Ok(Some(found.clone()));
        }
        if let Some(found) = all.iter().find(|s| s.streamer.url == needle) {
            return Ok(Some(found.clone()));
        }
        Ok(all
            .into_iter()
            .find(|s| s.streamer.remark == needle || s.streamer.remark.eq_ignore_ascii_case(needle)))
    }

    pub async fn add_streamer(&self, payload: InsertLiveStreamer) -> AppResult<LiveStreamer> {
        if self.is_remote() {
            return self
                .remote_send_json(reqwest::Method::POST, "/v1/streamers", Some(&payload))
                .await;
        }
        let pool = self.pool_readwrite().await?;
        ormlite::Insert::insert(payload, pool)
            .await
            .change_context(AppError::Unknown)
    }

    pub async fn update_streamer(&self, payload: LiveStreamer) -> AppResult<LiveStreamer> {
        if self.is_remote() {
            return self
                .remote_send_json(reqwest::Method::PUT, "/v1/streamers", Some(&payload))
                .await;
        }
        let pool = self.pool_readwrite().await?;
        let exists = LiveStreamer::select()
            .where_("id = ?")
            .bind(payload.id)
            .fetch_optional(pool)
            .await
            .change_context(AppError::Unknown)?;
        if exists.is_none() {
            bail!(AppError::Custom(format!(
                "[NOT_FOUND] 录制房间不存在: id={}",
                payload.id
            )));
        }
        payload
            .update_all_fields(pool)
            .await
            .change_context(AppError::Unknown)
    }

    pub async fn remove_streamer(&self, id: i64) -> AppResult<LiveStreamer> {
        if self.is_remote() {
            return self
                .remote_send_json::<(), LiveStreamer>(
                    reqwest::Method::DELETE,
                    &format!("/v1/streamers/{id}"),
                    None,
                )
                .await;
        }
        let pool = self.pool_readwrite().await?;
        let exists = LiveStreamer::select()
            .where_("id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .change_context(AppError::Unknown)?;
        if exists.is_none() {
            bail!(AppError::Custom(format!("[NOT_FOUND] 录制房间不存在: id={id}")));
        }
        repositories::del_streamer(pool, id).await
    }

    /// 幂等地暂停或恢复房间监控（本地写 `recording_paused`，远程按当前状态决定是否触发 `/pause`）。
    pub async fn set_streamer_paused(&self, id: i64, paused: bool) -> AppResult<StreamerRecord> {
        if self.is_remote() {
            let current = self
                .get_streamer(&id.to_string())
                .await?
                .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 录制房间不存在: id={id}")))?;
            if current.recording_paused != paused {
                self.remote_send_empty(reqwest::Method::PUT, &format!("/v1/streamers/{id}/pause"))
                    .await?;
            }
            return self
                .get_streamer(&id.to_string())
                .await?
                .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 录制房间不存在: id={id}")).into());
        }
        let pool = self.pool_readwrite().await?;
        let rows = sqlx::query("UPDATE livestreamers SET recording_paused = ?1 WHERE id = ?2")
            .bind(if paused { 1_i64 } else { 0_i64 })
            .bind(id)
            .execute(pool)
            .await
            .change_context(AppError::Unknown)?
            .rows_affected();
        if rows == 0 {
            bail!(AppError::Custom(format!("[NOT_FOUND] 录制房间不存在: id={id}")));
        }
        self.get_streamer(&id.to_string())
            .await?
            .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 录制房间不存在: id={id}")).into())
    }

    // =========================================================================
    // 3. 录制历史场次（stream_sessions + segments / /v1/sessions）
    // =========================================================================

    pub async fn list_sessions(
        &self,
        streamer_filter: Option<&str>,
        limit: usize,
    ) -> AppResult<Vec<SessionHistoryEntry>> {
        let limit = limit.clamp(1, 500);
        if self.is_remote() {
            let page_size = if streamer_filter.is_some() {
                100
            } else {
                limit.min(100)
            };
            let raw: Value = self
                .remote_get_json(&format!("/v1/sessions?page_size={page_size}"))
                .await?;
            let arr = extract_session_items(&raw);
            let mut out = Vec::new();
            let mut detail_fetches = 0usize;
            for item in arr {
                let id = item.get("id").and_then(Value::as_i64).unwrap_or(0);
                let streamer_id = item.get("streamer_id").and_then(Value::as_i64);
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| item.get("streamer_name").and_then(Value::as_str))
                    .unwrap_or_default()
                    .to_string();
                let url = item
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let title = item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let started_at = item.get("started_at").and_then(Value::as_i64);
                let ended_at = item.get("ended_at").and_then(Value::as_i64);
                let date = item
                    .get("date")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| started_at.map(ms_to_iso))
                    .unwrap_or_default();
                if let Some(filter) = streamer_filter
                    && !matches_session_filter(filter, streamer_id, &name, &url)
                {
                    continue;
                }
                let mut segments = parse_remote_session_segments(&item);
                let has_more_segments = item
                    .get("segment_count")
                    .and_then(Value::as_i64)
                    .is_some_and(|c| c > 0);
                if segments.is_empty() && has_more_segments && id > 0 && detail_fetches < 10 {
                    detail_fetches += 1;
                    if let Ok(Some(detail)) = self
                        .remote_get_json_optional::<Value>(&format!("/v1/sessions/{id}"))
                        .await
                    {
                        segments = parse_remote_session_segments(&detail);
                    }
                }
                out.push(SessionHistoryEntry {
                    id,
                    streamer_id,
                    name,
                    url,
                    title,
                    date,
                    started_at,
                    ended_at,
                    segments,
                });
                if out.len() >= limit {
                    break;
                }
            }
            return Ok(out);
        }

        let Some(pool) = self.pool_readonly().await? else {
            return Ok(Vec::new());
        };
        let rows = sqlx::query(
            "SELECT id, streamer_id, name, url, title, CAST(date AS TEXT) AS date_text, started_at, ended_at
             FROM stream_sessions
             WHERE kind = 'source'
             ORDER BY id DESC
             LIMIT ?1",
        )
        .bind((limit.saturating_mul(4)).min(2000) as i64)
        .fetch_all(pool)
        .await
        .change_context(AppError::Unknown)?;

        let mut sessions = Vec::new();
        for row in rows {
            let id: i64 = row.try_get("id").unwrap_or(0);
            let streamer_id: Option<i64> = row.try_get("streamer_id").ok().flatten();
            let name: String = row.try_get("name").unwrap_or_default();
            let url: String = row.try_get("url").unwrap_or_default();
            let title: String = row.try_get("title").unwrap_or_default();
            let date: String = row.try_get("date_text").unwrap_or_default();
            let started_at: Option<i64> = row.try_get("started_at").ok().flatten();
            let ended_at: Option<i64> = row.try_get("ended_at").ok().flatten();

            if let Some(filter) = streamer_filter
                && !matches_session_filter(filter, streamer_id, &name, &url)
            {
                continue;
            }

            let seg_rows = sqlx::query(
                "SELECT id, path, container, state, start_ms, end_ms, bytes, danmaku_path
                 FROM segments
                 WHERE session_id = ?1
                 ORDER BY start_ms ASC, id ASC",
            )
            .bind(id)
            .fetch_all(pool)
            .await
            .unwrap_or_default();

            let segments = seg_rows
                .into_iter()
                .map(|r| SessionSegmentEntry {
                    id: r.try_get("id").unwrap_or(0),
                    path: r.try_get("path").unwrap_or_default(),
                    container: r.try_get("container").unwrap_or_default(),
                    state: r.try_get("state").unwrap_or_default(),
                    start_ms: r.try_get("start_ms").unwrap_or(0),
                    end_ms: r.try_get("end_ms").ok().flatten(),
                    bytes: r.try_get("bytes").ok().flatten(),
                    danmaku_path: r.try_get("danmaku_path").ok().flatten(),
                })
                .collect();

            sessions.push(SessionHistoryEntry {
                id,
                streamer_id,
                name,
                url,
                title,
                date,
                started_at,
                ended_at,
                segments,
            });
            if sessions.len() >= limit {
                break;
            }
        }
        Ok(sessions)
    }

    /// 读取本地被工作台 pin 住、保留期内或正在录制、不可清理的分段路径集合（空库时返回空集合）。
    pub async fn pinned_segment_paths(&self) -> AppResult<std::collections::HashSet<PathBuf>> {
        let mut pinned = std::collections::HashSet::new();
        let Some(pool) = self.pool_readonly().await? else {
            return Ok(pinned);
        };
        let now_ms = chrono::Utc::now().timestamp_millis();
        let paths: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT s.path
             FROM segments s
             LEFT JOIN stream_sessions ss ON ss.id = s.session_id
             WHERE s.pin_count > 0
                OR s.state = 'recording'
                OR (ss.retain_until IS NOT NULL AND ss.retain_until > ?1)
                OR EXISTS (
                    SELECT 1 FROM segment_pins p
                    WHERE p.session_id = s.session_id
                      AND (s.end_ms IS NULL OR s.end_ms > p.from_ms)
                      AND s.start_ms < p.to_ms
                )
                OR EXISTS (
                    SELECT 1 FROM session_group_members m
                    JOIN segment_pins p ON p.session_id = m.group_session_id
                    WHERE m.source_session_id = s.session_id
                )",
        )
        .bind(now_ms)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        let work_dir = self.local_work_dir().unwrap_or_else(|| Path::new("."));
        for raw in paths {
            let p = PathBuf::from(&raw);
            let resolved = if p.is_absolute() {
                p
            } else {
                work_dir.join(p)
            };
            if let Ok(canon) = resolved.canonicalize() {
                pinned.insert(canon);
            }
            pinned.insert(resolved);
        }
        Ok(pinned)
    }

    /// 远端列出录像文件（`/v1/videos`）。
    pub async fn remote_list_videos(&self) -> AppResult<Vec<Value>> {
        self.remote_get_json("/v1/videos").await
    }

    // =========================================================================
    // 4. 统一任务管理（vod / render / autoclip / upload）
    // =========================================================================

    pub async fn list_tasks(
        &self,
        kind_filter: Option<TaskKind>,
        status_filter: Option<&str>,
        limit: usize,
    ) -> AppResult<Vec<UnifiedTask>> {
        let limit = limit.clamp(1, 500);
        let mut tasks = Vec::new();
        let want = |k: TaskKind| kind_filter.is_none() || kind_filter == Some(k);

        if self.is_remote() {
            if want(TaskKind::Vod) {
                let v: Value = self.remote_get_json("/v1/vod/tasks").await?;
                let arr = v
                    .as_array()
                    .or_else(|| v.get("tasks").and_then(Value::as_array))
                    .cloned()
                    .unwrap_or_default();
                for item in arr {
                    tasks.push(vod_json_to_unified(item));
                }
            }
            if want(TaskKind::Render) {
                let v: Value = self.remote_get_json("/v1/renders?limit=100").await?;
                let arr = v
                    .get("jobs")
                    .and_then(Value::as_array)
                    .or_else(|| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                for item in arr {
                    tasks.push(render_json_to_unified(item));
                }
            }
            if want(TaskKind::Autoclip) {
                let sessions_raw: Value = self.remote_get_json("/v1/sessions?page_size=100").await?;
                let mut session_ids: Vec<i64> = extract_session_items(&sessions_raw)
                    .iter()
                    .filter_map(|item| item.get("id").and_then(Value::as_i64))
                    .filter(|&id| id > 0)
                    .collect();
                session_ids.sort_unstable();
                session_ids.dedup();
                session_ids.truncate(100);
                if !session_ids.is_empty() {
                    let ids_param = session_ids
                        .iter()
                        .map(i64::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    let v: Value = self
                        .remote_get_json(&format!("/v1/auto-clip/jobs?session_ids={ids_param}"))
                        .await?;
                    let arr = v
                        .get("jobs")
                        .and_then(Value::as_array)
                        .or_else(|| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    for item in arr {
                        tasks.push(autoclip_json_to_unified(item));
                    }
                }
            }
            if want(TaskKind::Upload) {
                let v: Value = self
                    .remote_get_json("/v1/upload-queue?limit=100&include_files=false")
                    .await?;
                let arr = v
                    .get("tasks")
                    .and_then(Value::as_array)
                    .or_else(|| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                for item in arr {
                    tasks.push(upload_json_to_unified(item));
                }
            }
        } else {
            let Some(pool) = self.pool_readonly().await? else {
                return Ok(Vec::new());
            };
            if want(TaskKind::Vod)
                && let Ok(vods) = vod_store::list_tasks(pool).await
            {
                for rec in vods {
                    tasks.push(vod_record_to_unified(rec));
                }
            }
            if want(TaskKind::Render)
                && let Ok(page) = render_store::list_all(pool, None, None, limit as i64, 0).await
            {
                for job in page.jobs {
                    tasks.push(render_view_to_unified(job));
                }
            }
            if want(TaskKind::Autoclip)
                && let Ok(rows) = sqlx::query(
                    "SELECT id, session_id, trigger, state, stage, progress_done, progress_total, error, created_at, started_at, finished_at
                     FROM auto_clip_jobs
                     ORDER BY id DESC
                     LIMIT ?1",
                )
                .bind(limit as i64)
                .fetch_all(pool)
                .await
            {
                for row in rows {
                    let id: i64 = row.try_get("id").unwrap_or(0);
                    let session_id: i64 = row.try_get("session_id").unwrap_or(0);
                    let trigger: String = row.try_get("trigger").unwrap_or_default();
                    let state: String = row.try_get("state").unwrap_or_default();
                    let stage: Option<String> = row.try_get("stage").ok().flatten();
                    let done: i64 = row.try_get("progress_done").unwrap_or(0);
                    let total: i64 = row.try_get("progress_total").unwrap_or(0);
                    let error: Option<String> = row.try_get("error").ok().flatten();
                    let created_at: i64 = row.try_get("created_at").unwrap_or(0);
                    let finished_at: Option<i64> = row.try_get("finished_at").ok().flatten();
                    let progress = (total > 0).then(|| (done as f64 / total as f64).clamp(0.0, 1.0));
                    tasks.push(UnifiedTask {
                        id: format!("autoclip:{id}"),
                        kind: TaskKind::Autoclip,
                        raw_id: id.to_string(),
                        title: format!("自动切片 场次 #{session_id}"),
                        status: state,
                        progress,
                        error,
                        output_path: None,
                        created_at: ms_to_iso(created_at),
                        updated_at: ms_to_iso(finished_at.unwrap_or(created_at)),
                        details: json!({
                            "session_id": session_id,
                            "trigger": trigger,
                            "stage": stage,
                            "progress_done": done,
                            "progress_total": total,
                        }),
                    });
                }
            }
            if want(TaskKind::Upload)
                && let Ok(rows) = sqlx::query(
                    "SELECT id, source, state, created_at, updated_at, snapshot
                     FROM upload_observation_tasks
                     ORDER BY updated_at DESC
                     LIMIT ?1",
                )
                .bind(limit as i64)
                .fetch_all(pool)
                .await
            {
                for row in rows {
                    let raw_id: String = row.try_get("id").unwrap_or_default();
                    let source: String = row.try_get("source").unwrap_or_default();
                    let state: String = row.try_get("state").unwrap_or_default();
                    let created_at: i64 = row.try_get("created_at").unwrap_or(0);
                    let updated_at: i64 = row.try_get("updated_at").unwrap_or(0);
                    let snap_str: String = row.try_get("snapshot").unwrap_or_default();
                    let snapshot: Value =
                        serde_json::from_str(&snap_str).unwrap_or_else(|_| json!({}));
                    let title = snapshot
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("投稿任务 ({source})"));
                    let error = snapshot
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let progress = compute_upload_progress(&snapshot);
                    tasks.push(UnifiedTask {
                        id: format!("upload:{raw_id}"),
                        kind: TaskKind::Upload,
                        raw_id,
                        title,
                        status: state,
                        progress,
                        error,
                        output_path: None,
                        created_at: ms_to_iso(created_at),
                        updated_at: ms_to_iso(updated_at),
                        details: snapshot,
                    });
                }
            }
        }

        if let Some(status) = status_filter.map(str::trim).filter(|s| !s.is_empty()) {
            let needle = status.to_ascii_lowercase();
            tasks.retain(|t| t.status.to_ascii_lowercase() == needle);
        }
        tasks.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| b.id.cmp(&a.id)));
        tasks.truncate(limit);
        Ok(tasks)
    }

    pub async fn get_task(
        &self,
        task_id: &str,
        kind_hint: Option<TaskKind>,
    ) -> AppResult<Option<UnifiedTask>> {
        let trimmed = task_id.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let (parsed_kind, raw_id) = match TaskKind::parse_prefix(trimmed) {
            Some((k, rest)) => (Some(k), rest),
            None => (kind_hint, trimmed),
        };
        if self.is_remote() {
            match parsed_kind {
                Some(TaskKind::Vod) => {
                    let Ok(id) = raw_id.parse::<i64>() else {
                        return Ok(None);
                    };
                    let found: Option<Value> = self
                        .remote_get_json_optional(&format!("/v1/vod/tasks/{id}"))
                        .await?;
                    return Ok(found.map(vod_json_to_unified));
                }
                Some(TaskKind::Render) => {
                    let Ok(id) = raw_id.parse::<i64>() else {
                        return Ok(None);
                    };
                    let found: Option<Value> = self
                        .remote_get_json_optional(&format!("/v1/renders/{id}"))
                        .await?;
                    return Ok(found.map(render_json_to_unified));
                }
                Some(TaskKind::Upload) => {
                    if raw_id.is_empty() {
                        return Ok(None);
                    }
                    let encoded = urlencoding::encode(raw_id);
                    let found: Option<Value> = self
                        .remote_get_json_optional(&format!("/v1/upload-queue/{encoded}"))
                        .await?;
                    return Ok(found.map(upload_json_to_unified));
                }
                Some(TaskKind::Autoclip) | None => {}
            }
        }
        let all = self.list_tasks(parsed_kind, None, 500).await?;
        let matches: Vec<UnifiedTask> = all
            .into_iter()
            .filter(|t| t.id == trimmed || t.raw_id == raw_id)
            .collect();
        if matches.len() > 1 && parsed_kind.is_none() {
            let ids: Vec<&str> = matches.iter().map(|t| t.id.as_str()).collect();
            bail!(AppError::Custom(format!(
                "[CONFLICT] 任务 ID `{task_id}` 匹配到多个子系统任务 ({})，请使用带前缀的完整 ID 或传入 --kind",
                ids.join(", ")
            )));
        }
        Ok(matches.into_iter().next())
    }

    pub async fn cancel_task(
        &self,
        task_id: &str,
        kind_hint: Option<TaskKind>,
    ) -> AppResult<UnifiedTask> {
        let existing = self
            .get_task(task_id, kind_hint)
            .await?
            .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 任务不存在: {task_id}")))?;
        let raw_id = existing.raw_id.clone();

        if self.is_remote() {
            match existing.kind {
                TaskKind::Vod => {
                    self.remote_send_empty(
                        reqwest::Method::POST,
                        &format!("/v1/vod/tasks/{raw_id}/cancel"),
                    )
                    .await?;
                }
                TaskKind::Render => {
                    self.remote_send_empty(
                        reqwest::Method::POST,
                        &format!("/v1/renders/{raw_id}/cancel"),
                    )
                    .await?;
                }
                TaskKind::Autoclip => {
                    let session_id = existing
                        .details
                        .get("session_id")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| AppError::Custom("缺少自动切片任务的 session_id".into()))?;
                    self.remote_send_empty(
                        reqwest::Method::DELETE,
                        &format!("/v1/sessions/{session_id}/auto-clip"),
                    )
                    .await?;
                }
                TaskKind::Upload => {
                    bail!(AppError::Custom(
                        "上传观察队列任务为只读遥测记录，暂不支持通过 /v1/upload-queue 远程取消"
                            .into()
                    ));
                }
            }
            return Ok(self
                .get_task(&existing.id, Some(existing.kind))
                .await?
                .unwrap_or(existing));
        }

        let pool = self.pool_readwrite().await?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        match existing.kind {
            TaskKind::Vod => {
                let id = raw_id
                    .parse::<i64>()
                    .map_err(|_| AppError::Custom(format!("无效的 VOD 任务 ID: {raw_id}")))?;
                let changed = vod_store::mark_canceled(pool, id)
                    .await
                    .change_context(AppError::Unknown)?;
                if !changed {
                    bail!(AppError::Custom(format!(
                        "[CONFLICT] VOD 任务 {id} 已完成或无法取消"
                    )));
                }
            }
            TaskKind::Render => {
                let id = raw_id
                    .parse::<i64>()
                    .map_err(|_| AppError::Custom(format!("无效的渲染任务 ID: {raw_id}")))?;
                let changed = render_store::terminal(pool, id, "cancelled", None, now_ms)
                    .await
                    .change_context(AppError::Unknown)?;
                if !changed {
                    bail!(AppError::Custom(format!(
                        "[CONFLICT] 渲染任务 {id} 不处于 queued/running 状态，无法取消"
                    )));
                }
            }
            TaskKind::Autoclip => {
                let session_id = existing
                    .details
                    .get("session_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| AppError::Custom("缺少自动切片任务的 session_id".into()))?;
                let canceled = auto_clip_jobs::cancel(pool, session_id, now_ms)
                    .await
                    .change_context(AppError::Unknown)?;
                if canceled.is_none() {
                    bail!(AppError::Custom(format!(
                        "[CONFLICT] 自动切片任务 {raw_id} 不处于 queued/running 状态，无法取消"
                    )));
                }
            }
            TaskKind::Upload => {
                bail!(AppError::Custom(
                    "本地离线模式无法直接中断正在运行的上传任务，请连接到运行中的 biliup server 或检查投稿进程"
                        .into()
                ));
            }
        }
        Ok(self
            .get_task(&existing.id, Some(existing.kind))
            .await?
            .unwrap_or(existing))
    }

    pub async fn retry_task(
        &self,
        task_id: &str,
        kind_hint: Option<TaskKind>,
    ) -> AppResult<UnifiedTask> {
        let existing = self
            .get_task(task_id, kind_hint)
            .await?
            .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 任务不存在: {task_id}")))?;
        let raw_id = existing.raw_id.clone();

        if self.is_remote() {
            match existing.kind {
                TaskKind::Vod => {
                    self.remote_send_empty(
                        reqwest::Method::POST,
                        &format!("/v1/vod/tasks/{raw_id}/retry"),
                    )
                    .await?;
                }
                TaskKind::Render => {
                    let retried: Value = self
                        .remote_send_json::<(), Value>(
                            reqwest::Method::POST,
                            &format!("/v1/renders/{raw_id}/retry"),
                            None,
                        )
                        .await?;
                    return Ok(render_json_to_unified(retried));
                }
                TaskKind::Autoclip => {
                    let session_id = existing
                        .details
                        .get("session_id")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| AppError::Custom("缺少自动切片任务的 session_id".into()))?;
                    let body = json!({ "confirm": true });
                    let _: Value = self
                        .remote_send_json(
                            reqwest::Method::POST,
                            &format!("/v1/sessions/{session_id}/auto-clip"),
                            Some(&body),
                        )
                        .await?;
                }
                TaskKind::Upload => {
                    bail!(AppError::Custom(
                        "上传观察任务请通过 `biliup video upload` 或 Web 切片发布队列重新提交"
                            .into()
                    ));
                }
            }
            return Ok(self
                .get_task(&existing.id, Some(existing.kind))
                .await?
                .unwrap_or(existing));
        }

        let pool = self.pool_readwrite().await?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        match existing.kind {
            TaskKind::Vod => {
                let id = raw_id
                    .parse::<i64>()
                    .map_err(|_| AppError::Custom(format!("无效的 VOD 任务 ID: {raw_id}")))?;
                let changed = vod_store::reset_for_retry(pool, id)
                    .await
                    .change_context(AppError::Unknown)?;
                if !changed {
                    bail!(AppError::Custom(format!(
                        "[CONFLICT] 只有失败或已取消的 VOD 任务可以重试 (id={id})"
                    )));
                }
            }
            TaskKind::Render => {
                let id = raw_id
                    .parse::<i64>()
                    .map_err(|_| AppError::Custom(format!("无效的渲染任务 ID: {raw_id}")))?;
                let rows = sqlx::query(
                    "UPDATE render_jobs
                     SET state = 'queued', phase = 'queued', error = NULL, ratio = 0,
                         finished_at = NULL, updated_at = ?1
                     WHERE id = ?2 AND state IN ('failed', 'cancelled')",
                )
                .bind(now_ms)
                .bind(id)
                .execute(pool)
                .await
                .change_context(AppError::Unknown)?
                .rows_affected();
                if rows == 0 {
                    bail!(AppError::Custom(format!(
                        "[CONFLICT] 只有失败或已取消的渲染任务可以重试 (id={id})"
                    )));
                }
            }
            TaskKind::Autoclip => {
                let session_id = existing
                    .details
                    .get("session_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| AppError::Custom("缺少自动切片任务的 session_id".into()))?;
                let new_job = auto_clip_jobs::NewJob::builder()
                    .session_id(session_id)
                    .trigger(auto_clip_jobs::Trigger::Manual)
                    .not_before(now_ms)
                    .created_at(now_ms)
                    .build();
                let inserted = auto_clip_jobs::insert(pool, &new_job)
                    .await
                    .change_context(AppError::Unknown)?
                    .ok_or_else(|| {
                        AppError::Custom(format!(
                            "[CONFLICT] 场次 #{session_id} 已有排队或运行中的自动切片任务"
                        ))
                    })?;
                return Ok(UnifiedTask {
                    id: format!("autoclip:{}", inserted.id),
                    kind: TaskKind::Autoclip,
                    raw_id: inserted.id.to_string(),
                    title: format!("自动切片 场次 #{session_id}"),
                    status: "queued".to_string(),
                    progress: Some(0.0),
                    error: None,
                    output_path: None,
                    created_at: ms_to_iso(inserted.created_at),
                    updated_at: ms_to_iso(inserted.created_at),
                    details: serde_json::to_value(&inserted).unwrap_or_default(),
                });
            }
            TaskKind::Upload => {
                bail!(AppError::Custom(
                    "上传观察任务为只读历史记录；请使用 `biliup video upload` 重新投稿".into()
                ));
            }
        }
        Ok(self
            .get_task(&existing.id, Some(existing.kind))
            .await?
            .unwrap_or(existing))
    }

    // =========================================================================
    // 5. 全局配置（configuration / /v1/configuration）
    // =========================================================================

    pub async fn get_config(&self) -> AppResult<Config> {
        if self.is_remote() {
            let mut value: Value = self.remote_get_json("/v1/configuration").await?;
            if let Some(obj) = value.as_object_mut()
                && obj.get("streamers").is_some_and(Value::is_null)
            {
                obj.insert("streamers".to_string(), json!({}));
            }
            return serde_json::from_value::<Config>(value).map_err(|e| {
                Report::new(AppError::Custom(format!(
                    "解析远端 /v1/configuration 配置响应失败: {e}"
                )))
            });
        }
        let Some(pool) = self.pool_readonly().await? else {
            return Ok(Config::default());
        };
        repositories::get_config(pool).await
    }

    pub async fn save_config(&self, config: &Config) -> AppResult<Config> {
        let mut normalized = config.clone();
        normalized.normalize_segment_limits();
        normalized.validate_segment_limits()?;
        normalized
            .validate_pool_sizes()
            .map_err(|m| Report::new(AppError::Custom(m)))?;
        normalized
            .validate_mosaic()
            .map_err(|m| Report::new(AppError::Custom(m)))?;

        if self.is_remote() {
            return self
                .remote_send_json(
                    reqwest::Method::PUT,
                    "/v1/configuration",
                    Some(&normalized),
                )
                .await;
        }
        let pool = self.pool_readwrite().await?;
        repositories::upsert_config(pool, &normalized).await?;
        Ok(normalized)
    }

    // =========================================================================
    // 6. 服务与运行状态探测（/v1/status, /v1/system-stats, /v1/tools + 本机资源）
    // =========================================================================

    pub async fn probe_server_status(&self, explicit_url: Option<&Url>) -> AppResult<Value> {
        let (target_url, client) = match (&self.backend, explicit_url) {
            (BridgeBackend::Remote { base_url, client }, None) => {
                (base_url.clone(), client.clone())
            }
            (_, Some(url)) => {
                let c = build_remote_client(None, self.proxy.as_deref(), PROBE_TIMEOUT)?;
                (url.clone(), c)
            }
            (BridgeBackend::Local { .. }, None) => {
                let url = Url::parse(DEFAULT_LOCAL_SERVER_URL)
                    .expect("default local server URL must parse");
                let c = build_remote_client(None, None, PROBE_TIMEOUT)?;
                (url, c)
            }
        };

        let status_url = join_api_url(&target_url, "/v1/status")?;
        let mut running = false;
        let mut server_status = Value::Null;
        let mut system_stats = Value::Null;
        let mut server_tools = Value::Null;
        let mut probe_error: Option<String> = None;

        match client.get(status_url.clone()).send().await {
            Ok(resp) if resp.status().is_success() => {
                running = true;
                server_status = resp.json::<Value>().await.unwrap_or(Value::Null);
                if let Ok(u) = join_api_url(&target_url, "/v1/system-stats")
                    && let Ok(r) = client.get(u).send().await
                    && r.status().is_success()
                {
                    system_stats = r.json::<Value>().await.unwrap_or(Value::Null);
                }
                if let Ok(u) = join_api_url(&target_url, "/v1/tools")
                    && let Ok(r) = client.get(u).send().await
                    && r.status().is_success()
                {
                    server_tools = r.json::<Value>().await.unwrap_or(Value::Null);
                }
            }
            Ok(resp) => {
                let code = resp.status().as_u16();
                if code == 401 || code == 403 {
                    running = true;
                    probe_error = Some(format!(
                        "服务正在运行，但 /v1/status 返回 HTTP {code}（需要认证凭据）"
                    ));
                } else {
                    probe_error = Some(format!("服务返回 HTTP {code}"));
                }
            }
            Err(err) => {
                probe_error = Some(format!("无法连接到 {target_url}: {err}"));
            }
        }

        // 本机数据库与系统资源（兼容 --no-default-features，无 fleet-net 硬依赖）
        let (db_path, db_exists, db_bytes, node_file_exists) = match &self.backend {
            BridgeBackend::Local {
                work_dir, db_path, ..
            } => {
                let exists = db_path.exists();
                let bytes = std::fs::metadata(db_path).ok().map(|m| m.len());
                let node_exists = work_dir.join(crate::server::fleet::NODE_FILE).exists();
                (
                    Some(db_path.display().to_string()),
                    exists,
                    bytes,
                    node_exists,
                )
            }
            BridgeBackend::Remote { .. } => (None, false, None, false),
        };

        let local_resources = collect_local_resources(
            self.local_work_dir().unwrap_or_else(|| Path::new(".")),
        );
        let ffmpeg = crate::tools::ffmpeg_status().await;

        Ok(json!({
            "mode": if self.is_remote() { "remote" } else { "local" },
            "endpoint": target_url.as_str(),
            "running": running,
            "cli_version": env!("CARGO_PKG_VERSION"),
            "fleet_net_compiled": cfg!(feature = "fleet-net"),
            "fleet_node_configured": node_file_exists,
            "probe_error": probe_error,
            "database": {
                "path": db_path,
                "exists": db_exists,
                "bytes": db_bytes,
            },
            "ffmpeg": ffmpeg,
            "local_resources": local_resources,
            "server_status": server_status,
            "system_stats": system_stats,
            "server_tools": server_tools,
        }))
    }
}

fn build_remote_client(
    auth: Option<&str>,
    proxy: Option<&str>,
    timeout: Duration,
) -> AppResult<reqwest::Client> {
    let mut headers = HeaderMap::new();
    if let Some(raw_auth) = auth.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(cookie_val) = raw_auth
            .strip_prefix("cookie:")
            .or_else(|| raw_auth.strip_prefix("Cookie:"))
        {
            let val = HeaderValue::from_str(cookie_val.trim())
                .map_err(|e| AppError::Custom(format!("无效的 Cookie 头: {e}")))?;
            headers.insert(COOKIE, val);
        } else if raw_auth.starts_with("Bearer ") || raw_auth.starts_with("Basic ") {
            let val = HeaderValue::from_str(raw_auth)
                .map_err(|e| AppError::Custom(format!("无效的 Authorization 头: {e}")))?;
            headers.insert(AUTHORIZATION, val);
        } else if raw_auth.contains('=') {
            let val = HeaderValue::from_str(raw_auth)
                .map_err(|e| AppError::Custom(format!("无效的 Cookie 头: {e}")))?;
            headers.insert(COOKIE, val);
        } else {
            let val = HeaderValue::from_str(&format!("Bearer {raw_auth}"))
                .map_err(|e| AppError::Custom(format!("无效的 Token 头: {e}")))?;
            headers.insert(AUTHORIZATION, val);
        }
    }
    let mut builder = reqwest::Client::builder()
        .default_headers(headers)
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(5));
    if let Some(p) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
        builder = builder.proxy(
            reqwest::Proxy::all(p)
                .map_err(|e| AppError::Custom(format!("无效的代理地址 `{p}`: {e}")))?,
        );
    }
    builder
        .build()
        .map_err(|e| Report::new(AppError::Custom(format!("初始化 HTTP 客户端失败: {e}"))))
}

fn join_api_url(base: &Url, path: &str) -> AppResult<Url> {
    let base_str = base.as_str().trim_end_matches('/');
    let rel = path.trim_start_matches('/');
    Url::parse(&format!("{base_str}/{rel}"))
        .map_err(|e| Report::new(AppError::Custom(format!("拼接远端 URL 失败: {e}"))))
}

async fn ensure_remote_success(resp: reqwest::Response, url: &Url) -> AppResult<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    let snippet: String = body.trim().chars().take(240).collect();
    let tag = match status.as_u16() {
        401 => "[AUTH_REQUIRED]",
        403 => "[PERMISSION_DENIED]",
        404 => "[NOT_FOUND]",
        409 => "[CONFLICT]",
        429 => "[RATE_LIMITED]",
        _ => "[UPSTREAM_ERROR]",
    };
    bail!(AppError::Custom(format!(
        "{tag} 远端服务 {url} 返回 HTTP {}: {}",
        status.as_u16(),
        if snippet.is_empty() {
            status.canonical_reason().unwrap_or("Error").to_string()
        } else {
            snippet
        }
    )));
}

async fn decode_remote_json<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
    url: &Url,
) -> AppResult<T> {
    let resp = ensure_remote_success(resp, url).await?;
    resp.json::<T>()
        .await
        .map_err(|e| Report::new(AppError::Custom(format!("解析远端 {url} JSON 响应失败: {e}"))))
}

fn parse_remote_streamer_record(value: Value) -> AppResult<StreamerRecord> {
    let status = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let upload_status = value
        .get("upload_status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let session_id = value.get("session_id").and_then(Value::as_i64);
    let live_bytes_per_sec = value.get("live_bytes_per_sec").and_then(Value::as_u64);
    let live_streamer_name = value
        .get("live_streamer_name")
        .and_then(Value::as_str)
        .map(str::to_string);
    let recording_paused = value
        .get("recording_paused")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| status.eq_ignore_ascii_case("Pause") || status.eq_ignore_ascii_case("Paused"));
    let streamer: LiveStreamer = serde_json::from_value(value)
        .map_err(|e| Report::new(AppError::Custom(format!("解析远端主播数据失败: {e}"))))?;
    Ok(StreamerRecord {
        streamer,
        status,
        upload_status,
        recording_paused,
        session_id,
        live_bytes_per_sec,
        live_streamer_name,
    })
}

fn extract_session_items(raw: &Value) -> Vec<Value> {
    raw.get("items")
        .and_then(Value::as_array)
        .or_else(|| raw.get("sessions").and_then(Value::as_array))
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default()
}

fn parse_remote_session_segments(item: &Value) -> Vec<SessionSegmentEntry> {
    item.get("segments")
        .and_then(Value::as_array)
        .map(|segs| {
            segs.iter()
                .map(|s| SessionSegmentEntry {
                    id: s.get("id").and_then(Value::as_i64).unwrap_or(0),
                    path: s
                        .get("path")
                        .or_else(|| s.get("file_name"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    container: s
                        .get("container")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    state: s
                        .get("state")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    start_ms: s.get("start_ms").and_then(Value::as_i64).unwrap_or(0),
                    end_ms: s.get("end_ms").and_then(Value::as_i64),
                    bytes: s.get("bytes").and_then(Value::as_i64),
                    danmaku_path: s
                        .get("danmaku_path")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn matches_session_filter(
    filter: &str,
    streamer_id: Option<i64>,
    name: &str,
    url: &str,
) -> bool {
    let needle = filter.trim();
    if let Ok(id) = needle.parse::<i64>()
        && streamer_id == Some(id)
    {
        return true;
    }
    let lower = needle.to_ascii_lowercase();
    name.to_ascii_lowercase().contains(&lower) || url.to_ascii_lowercase().contains(&lower)
}

fn ms_to_iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| ms.to_string())
}

fn vod_record_to_unified(rec: vod_store::VodTaskRecord) -> UnifiedTask {
    let progress = rec
        .total_bytes
        .filter(|&t| t > 0)
        .map(|t| (rec.downloaded_bytes as f64 / t as f64).clamp(0.0, 1.0));
    UnifiedTask {
        id: format!("vod:{}", rec.id),
        kind: TaskKind::Vod,
        raw_id: rec.id.to_string(),
        title: rec.title.clone(),
        status: rec.status.clone(),
        progress,
        error: rec.error.clone(),
        output_path: rec.output_path.clone(),
        created_at: rec.created_at.clone(),
        updated_at: rec.updated_at.clone(),
        details: json!({
            "url": rec.url,
            "platform": rec.platform,
            "format_id": rec.format_id,
            "format_label": rec.format_label,
            "downloaded_bytes": rec.downloaded_bytes,
            "total_bytes": rec.total_bytes,
            "completed_at": rec.completed_at,
        }),
    }
}

fn vod_json_to_unified(v: Value) -> UnifiedTask {
    let id = v.get("id").and_then(Value::as_i64).unwrap_or(0);
    let dl = v
        .get("downloaded_bytes")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let total = v.get("total_bytes").and_then(Value::as_f64);
    let progress = total.filter(|&t| t > 0.0).map(|t| (dl / t).clamp(0.0, 1.0));
    UnifiedTask {
        id: format!("vod:{id}"),
        kind: TaskKind::Vod,
        raw_id: id.to_string(),
        title: v
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        status: v
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        progress,
        error: v.get("error").and_then(Value::as_str).map(str::to_string),
        output_path: v
            .get("output_path")
            .and_then(Value::as_str)
            .map(str::to_string),
        created_at: v
            .get("created_at")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        updated_at: v
            .get("updated_at")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        details: v,
    }
}

fn render_view_to_unified(job: crate::server::workbench::renders::model::JobView) -> UnifiedTask {
    let title = if job.session_title.is_empty() {
        format!("合成渲染 场次 #{}", job.session_id)
    } else {
        format!("合成渲染: {}", job.session_title)
    };
    UnifiedTask {
        id: format!("render:{}", job.id),
        kind: TaskKind::Render,
        raw_id: job.id.to_string(),
        title,
        status: job.state.clone(),
        progress: job.ratio.map(|r| r.clamp(0.0, 1.0)),
        error: job.error.clone(),
        output_path: job.file_name.clone(),
        created_at: ms_to_iso(job.created_at),
        updated_at: ms_to_iso(job.updated_at),
        details: serde_json::to_value(&job).unwrap_or_default(),
    }
}

fn render_json_to_unified(v: Value) -> UnifiedTask {
    let id = v.get("id").and_then(Value::as_i64).unwrap_or(0);
    let session_id = v.get("session_id").and_then(Value::as_i64).unwrap_or(0);
    let title = v
        .get("session_title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| format!("合成渲染: {s}"))
        .unwrap_or_else(|| format!("合成渲染 场次 #{session_id}"));
    let created = v.get("created_at").and_then(Value::as_i64).unwrap_or(0);
    let updated = v
        .get("updated_at")
        .and_then(Value::as_i64)
        .unwrap_or(created);
    UnifiedTask {
        id: format!("render:{id}"),
        kind: TaskKind::Render,
        raw_id: id.to_string(),
        title,
        status: v
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        progress: v
            .get("ratio")
            .and_then(Value::as_f64)
            .map(|r| r.clamp(0.0, 1.0)),
        error: v.get("error").and_then(Value::as_str).map(str::to_string),
        output_path: v
            .get("file_name")
            .and_then(Value::as_str)
            .map(str::to_string),
        created_at: ms_to_iso(created),
        updated_at: ms_to_iso(updated),
        details: v,
    }
}

fn autoclip_json_to_unified(v: Value) -> UnifiedTask {
    let id = v.get("id").and_then(Value::as_i64).unwrap_or(0);
    let session_id = v.get("session_id").and_then(Value::as_i64).unwrap_or(0);
    let done = v.get("progress_done").and_then(Value::as_f64).unwrap_or(0.0);
    let total = v
        .get("progress_total")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let created = v.get("created_at").and_then(Value::as_i64).unwrap_or(0);
    let finished = v
        .get("finished_at")
        .and_then(Value::as_i64)
        .unwrap_or(created);
    UnifiedTask {
        id: format!("autoclip:{id}"),
        kind: TaskKind::Autoclip,
        raw_id: id.to_string(),
        title: format!("自动切片 场次 #{session_id}"),
        status: v
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        progress: (total > 0.0).then(|| (done / total).clamp(0.0, 1.0)),
        error: v.get("error").and_then(Value::as_str).map(str::to_string),
        output_path: None,
        created_at: ms_to_iso(created),
        updated_at: ms_to_iso(finished),
        details: v,
    }
}

fn upload_json_to_unified(v: Value) -> UnifiedTask {
    let raw_id = v
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let title = v
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("投稿任务 {raw_id}"));
    let created = v.get("created_at").and_then(Value::as_i64).unwrap_or(0);
    let updated = v
        .get("updated_at")
        .and_then(Value::as_i64)
        .unwrap_or(created);
    let progress = compute_upload_progress(&v);
    UnifiedTask {
        id: format!("upload:{raw_id}"),
        kind: TaskKind::Upload,
        raw_id,
        title,
        status: v
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        progress,
        error: v.get("error").and_then(Value::as_str).map(str::to_string),
        output_path: None,
        created_at: ms_to_iso(created),
        updated_at: ms_to_iso(updated),
        details: v,
    }
}

fn compute_upload_progress(snapshot: &Value) -> Option<f64> {
    let done = snapshot.get("bytes_confirmed").and_then(Value::as_f64)?;
    let total = snapshot.get("total_bytes").and_then(Value::as_f64)?;
    (total > 0.0).then(|| (done / total).clamp(0.0, 1.0))
}

fn collect_local_resources(work_dir: &Path) -> Value {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    sys.refresh_cpu_list(sysinfo::CpuRefreshKind::everything());
    let total_mem = sys.total_memory();
    let avail_mem = sys.available_memory();
    let used_mem = total_mem.saturating_sub(avail_mem);
    let logical_cpus = sys.cpus().len();
    json!({
        "work_dir": work_dir.display().to_string(),
        "cpu_logical_cores": logical_cpus,
        "memory_total_bytes": total_mem,
        "memory_used_bytes": used_mem,
        "memory_available_bytes": avail_mem,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn local_readonly_queries_do_not_pollute_empty_workdir() {
        let dir = tempfile::tempdir().unwrap();
        let bridge = ServiceBridge::local(dir.path());

        assert!(bridge.list_templates().await.unwrap().is_empty());
        assert!(bridge.list_streamers().await.unwrap().is_empty());
        assert!(bridge.list_sessions(None, 20).await.unwrap().is_empty());
        assert!(bridge.list_tasks(None, None, 20).await.unwrap().is_empty());
        let cfg = bridge.get_config().await.unwrap();
        assert_eq!(cfg.pool1_size, Config::default().pool1_size);

        // 确认 data/data.sqlite3 与 data/ 目录均未被创建
        assert!(!dir.path().join("data").exists());
    }

    #[tokio::test]
    async fn local_write_auto_migrates_and_runs_full_crud_across_domains() {
        let dir = tempfile::tempdir().unwrap();
        let bridge = ServiceBridge::local(dir.path());

        // 1. Template CRUD
        let created_tpl = bridge
            .create_template(InsertUploadStreamer {
                id: None,
                template_name: "game-rec".into(),
                title: Some("{streamer} 直播录像".into()),
                tid: Some(171),
                tid_v2: None,
                copyright: Some(1),
                copyright_source: None,
                cover_path: None,
                description: Some("自动录制".into()),
                dynamic: None,
                dtime: None,
                dolby: None,
                hires: None,
                charging_pay: None,
                no_reprint: Some(1),
                uploader: Some("biliup-rs".into()),
                user_cookie: None,
                tags: vec!["游戏".into(), "录播".into()],
                credits: None,
                up_selection_reply: None,
                up_close_reply: None,
                up_close_danmu: None,
                extra_fields: None,
                is_only_self: None,
            })
            .await
            .unwrap();
        assert!(dir.path().join("data/data.sqlite3").exists());
        assert_eq!(created_tpl.template_name, "game-rec");
        assert!(bridge.get_template("game-rec").await.unwrap().is_some());

        // 2. Streamer CRUD + pause/resume
        let room = bridge
            .add_streamer(InsertLiveStreamer {
                url: "https://live.bilibili.com/21452505".into(),
                remark: "测试房".into(),
                filename_prefix: None,
                time_range: None,
                upload_streamers_id: Some(created_tpl.id),
                format: Some("flv".into()),
                override_cfg: None,
                preprocessor: None,
                segment_processor: None,
                downloaded_processor: None,
                postprocessor: None,
                opt_args: None,
                excluded_keywords: None,
            })
            .await
            .unwrap();

        // 模板正被主播使用时删除应返回冲突，不级联删除主播
        let del_err = bridge.delete_template(created_tpl.id).await.unwrap_err();
        assert!(del_err.to_string().contains("CONFLICT"));

        let paused = bridge.set_streamer_paused(room.id, true).await.unwrap();
        assert!(paused.recording_paused);
        assert_eq!(paused.status, "Paused");

        let resumed = bridge.set_streamer_paused(room.id, false).await.unwrap();
        assert!(!resumed.recording_paused);

        // 3. VOD task list / cancel / retry
        let pool = bridge.pool_readwrite().await.unwrap();
        let vod_rec = vod_store::insert_task(
            pool,
            &vod_store::NewVodTaskRecord {
                url: "https://www.bilibili.com/video/BV1xx411c7mD".into(),
                platform: "bilibili".into(),
                title: "样例视频".into(),
                uploader: None,
                cover_url: None,
                duration_secs: Some(60.0),
                page_index: Some(1),
                format_id: "80".into(),
                format_label: "1080P".into(),
                ext: "mp4".into(),
                status: "downloading".into(),
                total_bytes: Some(1000),
            },
        )
        .await
        .unwrap();
        let tasks = bridge
            .list_tasks(Some(TaskKind::Vod), None, 20)
            .await
            .unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, format!("vod:{}", vod_rec.id));

        let canceled = bridge
            .cancel_task(&format!("vod:{}", vod_rec.id), None)
            .await
            .unwrap();
        assert_eq!(canceled.status, "canceled");

        let retried = bridge
            .retry_task(&format!("vod:{}", vod_rec.id), None)
            .await
            .unwrap();
        assert_eq!(retried.status, "queued");

        // 4. Config persistence
        let mut cfg = bridge.get_config().await.unwrap();
        cfg.pool1_size = 7;
        bridge.save_config(&cfg).await.unwrap();
        assert_eq!(bridge.get_config().await.unwrap().pool1_size, 7);

        // 5. Remove streamer then template succeeds
        bridge.remove_streamer(room.id).await.unwrap();
        bridge.delete_template(created_tpl.id).await.unwrap();
        assert!(bridge.list_templates().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn remote_mode_routes_to_v1_http_endpoints_with_auth_header() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let has_auth = req
                        .to_ascii_lowercase()
                        .contains("authorization: bearer test-token-123");
                    let (status, body) = if !has_auth {
                        ("401 Unauthorized", r#"{"message":"unauthorized"}"#.to_string())
                    } else if first_line.starts_with("GET /v1/upload/streamers ") {
                        (
                            "200 OK",
                            r#"[{"id":9,"template_name":"remote-tpl","tags":["t1"]}]"#.to_string(),
                        )
                    } else if first_line.starts_with("GET /v1/status ") {
                        (
                            "200 OK",
                            r#"{"version":"1.4.0","rooms":[]}"#.to_string(),
                        )
                    } else {
                        ("404 Not Found", r#"{"message":"not found"}"#.to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let url = Url::parse(&format!("http://{addr}")).unwrap();
        let bridge = ServiceBridge::remote(&url, Some("test-token-123"), None).unwrap();
        let templates = bridge.list_templates().await.unwrap();
        assert_eq!(templates.len(), 1);
        assert_eq!(templates[0].id, 9);
        assert_eq!(templates[0].template_name, "remote-tpl");

        let status = bridge.probe_server_status(None).await.unwrap();
        assert_eq!(status["running"], true);
        assert_eq!(status["server_status"]["version"], "1.4.0");
    }

    #[tokio::test]
    async fn pool_readonly_opens_sqlite_truly_readonly_without_running_migrations() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let db_path = data_dir.join("data.sqlite3");

        // Create a bare SQLite file with a single custom table (no _sqlx_migrations).
        let setup_opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true);
        let setup_pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(setup_opts)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE dummy_ro_check (v INTEGER)")
            .execute(&setup_pool)
            .await
            .unwrap();
        setup_pool.close().await;

        let bridge = ServiceBridge::local(dir.path());
        let ro_pool = bridge.pool_readonly().await.unwrap().expect("db exists");

        // Must NOT have run sqlx migrations.
        let mig_table: Option<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
        )
        .fetch_optional(ro_pool)
        .await
        .unwrap();
        assert!(mig_table.is_none(), "pool_readonly must not run migrations");

        // Must reject writes because SQLite connection is opened read-only.
        let write_err = sqlx::query("INSERT INTO dummy_ro_check (v) VALUES (1)")
            .execute(ro_pool)
            .await;
        assert!(write_err.is_err(), "pool_readonly must reject writes");
    }

    #[tokio::test]
    async fn remote_sessions_autoclip_single_task_errors_and_redacted_config() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let authorized = req
                        .to_ascii_lowercase()
                        .contains("authorization: bearer valid-token");
                    let (status, body) = if !authorized {
                        ("401 Unauthorized", r#"{"message":"expired"}"#.to_string())
                    } else if first_line.starts_with("GET /v1/sessions?page_size=") {
                        (
                            "200 OK",
                            json!({
                                "items": [
                                    {
                                        "id": 42,
                                        "kind": "source",
                                        "streamer_id": 7,
                                        "streamer_name": "测试主播A",
                                        "title": "晚间直播",
                                        "started_at": 1700000000000_i64,
                                        "ended_at": 1700003600000_i64,
                                        "segment_count": 1
                                    }
                                ],
                                "total": 1,
                                "page": 1,
                                "page_size": 20
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("GET /v1/sessions/42 ") {
                        (
                            "200 OK",
                            json!({
                                "id": 42,
                                "streamer_name": "测试主播A",
                                "title": "晚间直播",
                                "started_at": 1700000000000_i64,
                                "segments": [
                                    {
                                        "id": 101,
                                        "file_name": "seg_001.flv",
                                        "container": "flv",
                                        "state": "finished",
                                        "start_ms": 0,
                                        "end_ms": 60000,
                                        "bytes": 12345
                                    }
                                ]
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("GET /v1/auto-clip/jobs?session_ids=42 ") {
                        (
                            "200 OK",
                            json!({
                                "jobs": [
                                    {
                                        "id": 88,
                                        "session_id": 42,
                                        "state": "running",
                                        "progress_done": 1,
                                        "progress_total": 4,
                                        "created_at": 1700000000000_i64
                                    }
                                ]
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("GET /v1/renders?limit=100 ") {
                        (
                            "200 OK",
                            json!({
                                "jobs": [
                                    {
                                        "id": 31,
                                        "session_id": 42,
                                        "session_title": "晚间直播",
                                        "state": "ready",
                                        "ratio": 1.0,
                                        "created_at": 1700000000000_i64,
                                        "updated_at": 1700000050000_i64
                                    }
                                ]
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("GET /v1/renders/99 ") {
                        (
                            "200 OK",
                            json!({
                                "id": 99,
                                "session_id": 42,
                                "session_title": "历史第99号渲染",
                                "state": "failed",
                                "error": "oom",
                                "created_at": 1700000000000_i64,
                                "updated_at": 1700000090000_i64
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("GET /v1/renders/404 ") {
                        ("404 Not Found", r#"{"message":"not found"}"#.to_string())
                    } else if first_line.starts_with("GET /v1/configuration ") {
                        (
                            "200 OK",
                            crate::server::api::redact::config(&Config::default()).to_string(),
                        )
                    } else {
                        ("400 Bad Request", r#"{"message":"unexpected request"}"#.to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let url = Url::parse(&format!("http://{addr}")).unwrap();
        let bridge = ServiceBridge::remote(&url, Some("valid-token"), None).unwrap();

        // P0-1: SessionPage.items + streamer_name -> name + started_at -> date + detail segments
        let sessions = bridge.list_sessions(None, 20).await.unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, 42);
        assert_eq!(sessions[0].name, "测试主播A");
        assert!(sessions[0].date.starts_with("2023-11-14T"));
        assert_eq!(sessions[0].segments.len(), 1);
        assert_eq!(sessions[0].segments[0].path, "seg_001.flv");

        // P0-2: Autoclip queries /v1/sessions?page_size=100 then /v1/auto-clip/jobs?session_ids=42
        let ac_tasks = bridge
            .list_tasks(Some(TaskKind::Autoclip), None, 20)
            .await
            .unwrap();
        assert_eq!(ac_tasks.len(), 1);
        assert_eq!(ac_tasks[0].id, "autoclip:88");

        // P1-5: /v1/renders?limit=100 and single-item get_task + 404 -> None
        let r_tasks = bridge
            .list_tasks(Some(TaskKind::Render), None, 20)
            .await
            .unwrap();
        assert_eq!(r_tasks.len(), 1);
        assert_eq!(r_tasks[0].id, "render:31");

        let single = bridge.get_task("render:99", None).await.unwrap().unwrap();
        assert_eq!(single.id, "render:99");
        assert_eq!(single.error.as_deref(), Some("oom"));
        assert!(bridge.get_task("render:404", None).await.unwrap().is_none());

        // P1-3: Non-superadmin redacted /v1/configuration with "streamers": null deserializes cleanly
        let cfg = bridge.get_config().await.unwrap();
        assert!(cfg.streamers.is_empty());
        assert_eq!(cfg.pool1_size, Config::default().pool1_size);

        // P1-5: 401 error is propagated, never swallowed as empty list
        let unauth_bridge = ServiceBridge::remote(&url, Some("wrong-token"), None).unwrap();
        let err = unauth_bridge
            .list_tasks(Some(TaskKind::Render), None, 20)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("AUTH_REQUIRED"));
    }
}
