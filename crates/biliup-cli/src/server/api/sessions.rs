//! 切片工作台的场次接口：场次列表 / 详情、可落刀位置、DVR 回看流。
//!
//! 全部只按场次 id 与场次时间（毫秒）寻址，不接受文件路径。
//! 回看流是 chunked 响应，没有 `Content-Length`，`--auth` 下会话失效时由访问控制层截断。

use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::workbench::clips::publish::queue::{ClipPublisher, JobState};
use crate::server::workbench::dvr::{self, OpenError};
use crate::server::workbench::store::{
    self, DeleteSessionOutcome, SegmentRow, SegmentState, SessionListRow,
};
use crate::server::workbench::{live, segment_index_for, session_groups, session_keyframes};
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};
use tokio::sync::Semaphore;
use tracing::{error, info};

/// 进程内同时允许的 DVR 回看连接数（所有场次合计），超出返回 429。
pub const MAX_DVR_CONNECTIONS: usize = 8;
pub const DEFAULT_PAGE_SIZE: u32 = 20;
pub const MAX_PAGE_SIZE: u32 = 100;
/// 一次最多返回这么多个可落刀位置（1080p 一小时大约 1000–2500 个）。
pub const MAX_KEYFRAMES: usize = 20_000;

fn dvr_limit() -> &'static Arc<Semaphore> {
    static LIMIT: OnceLock<Arc<Semaphore>> = OnceLock::new();
    LIMIT.get_or_init(|| Arc::new(Semaphore::new(MAX_DVR_CONNECTIONS)))
}

fn internal(error: impl std::fmt::Display) -> Response {
    error!(error = %error, "场次接口出错");
    (StatusCode::INTERNAL_SERVER_ERROR, "场次接口出错").into_response()
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "场次不存在").into_response()
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PlaybackOptions {
    pub local: bool,
    pub archive: Option<String>,
    pub part: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct SessionSummary {
    pub id: i64,
    pub kind: String,
    pub source_session_ids: Vec<i64>,
    pub group_session_id: Option<i64>,
    pub streamer_id: Option<i64>,
    /// 开播时记下的主播名（主播删掉之后仍在）。
    pub streamer_name: String,
    pub title: String,
    /// Unix 毫秒。
    pub started_at: i64,
    /// Unix 毫秒；进行中为 `null`。
    pub ended_at: Option<i64>,
    pub retain_until: Option<i64>,
    /// 本进程正在录这一场。
    pub recording: bool,
    /// 时间轴长度（毫秒）：可读分段的最远位置。列表里正在写的分段还没有末尾，只算到上一个
    /// 写完的分段；详情接口按已写入的内容算到最新。
    pub duration_ms: i64,
    pub segment_count: i64,
    pub published: bool,
    pub playback: PlaybackOptions,
    pub poster_ms: Option<i64>,
    /// 可读分段的字节数，只算写完的分段。
    pub bytes: i64,
}

impl From<SessionListRow> for SessionSummary {
    fn from(row: SessionListRow) -> Self {
        Self {
            recording: live::is_recording(row.id),
            id: row.id,
            kind: row.kind,
            source_session_ids: vec![row.id],
            group_session_id: None,
            streamer_id: row.streamer_id,
            streamer_name: row.streamer_name,
            title: row.title,
            started_at: row.started_at,
            ended_at: row.ended_at,
            retain_until: row.retain_until,
            duration_ms: row.end_ms,
            segment_count: row.segment_count,
            published: false,
            playback: PlaybackOptions::default(),
            poster_ms: row.poster_ms,
            bytes: row.bytes,
        }
    }
}

async fn summary(pool: &ConnectionPool, row: SessionListRow) -> sqlx::Result<SessionSummary> {
    let mut view = SessionSummary::from(row);
    let members = session_groups::timeline(pool, view.id).await?;
    view.source_session_ids = members.iter().map(|m| m.source_session_id).collect();
    view.recording = members
        .last()
        .is_some_and(|m| live::is_recording(m.source_session_id));
    view.group_session_id = sqlx::query_scalar(
        "SELECT group_session_id FROM session_group_members WHERE source_session_id=?",
    )
    .bind(view.id)
    .fetch_optional(pool)
    .await?;
    Ok(view)
}

/// Resolve playback destinations for the visible page in one indexed query. Retention may
/// leave a publication receipt but no file; files can also disappear outside biliup.
async fn list_playback(pool: &ConnectionPool, items: &mut [SessionSummary]) -> sqlx::Result<()> {
    use std::collections::{BTreeSet, HashMap};
    let sources: BTreeSet<_> = items
        .iter()
        .flat_map(|s| s.source_session_ids.iter().copied())
        .collect();
    if sources.is_empty() {
        return Ok(());
    }
    let sources = Vec::from_iter(sources);
    let receipts = store::playback_receipts(pool, &sources).await?;
    let mut sql = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT s.session_id,s.id,s.path,s.state,s.end_ms>s.start_ms FROM segments s WHERE s.session_id IN (",
    );
    let mut args = sql.separated(",");
    for id in sources {
        args.push_bind(id);
    }
    sql.push(") ORDER BY s.session_id,s.start_ms,s.id");
    let rows = sql
        .build_query_as::<(i64, i64, String, String, Option<bool>)>()
        .fetch_all(pool)
        .await?;
    let mut by_source = HashMap::<i64, PlaybackOptions>::new();
    for (source, id, path, state, has_duration) in rows {
        let options = by_source.entry(source).or_default();
        if options.archive.is_none()
            && let Some((archive, part)) = receipts.get(&id)
        {
            options.archive = Some(archive.clone());
            options.part = *part;
        }
        if options.local {
            continue;
        } // No need to stat the rest of a playable source.
        options.local = match state.as_str() {
            "finished" | "pending_delete" if has_duration == Some(true) => {
                local_media_len(std::path::Path::new(&path))
                    .await
                    .is_some_and(|n| n > 0)
            }
            "recording" => {
                if let Some(row) = store::segment(pool, id).await? {
                    segment_view(row, true).await.playable()
                } else {
                    false
                }
            }
            _ => false,
        };
    }
    for item in items {
        for source in item
            .source_session_ids
            .iter()
            .filter_map(|id| by_source.get(id))
        {
            item.playback.local |= source.local;
            if item.playback.archive.is_none() && source.archive.is_some() {
                item.published |= source.archive.is_some();
                item.playback.archive.clone_from(&source.archive);
                item.playback.part = source.part;
            }
        }
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct SessionPage {
    pub items: Vec<SessionSummary>,
    pub total: i64,
    pub page: u32,
    pub page_size: u32,
}

#[derive(Debug, Default, Deserialize)]
pub struct SessionListQuery {
    pub streamer_id: Option<i64>,
    /// 从 1 开始。
    pub page: Option<u32>,
    pub page_size: Option<u32>,
    pub include_sources: Option<bool>,
    pub q: Option<String>,
}

/// `GET /v1/sessions?streamer_id=&page=&page_size=`
pub async fn list_sessions(
    State(pool): State<ConnectionPool>,
    Query(query): Query<SessionListQuery>,
) -> Response {
    let page = query.page.unwrap_or(1).max(1);
    let page_size = query
        .page_size
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .clamp(1, MAX_PAGE_SIZE);
    let offset = (page as i64 - 1) * page_size as i64;
    let search = query.q.as_deref().unwrap_or("").trim();
    if search.chars().count() > 256 {
        return (StatusCode::BAD_REQUEST, "搜索内容过长").into_response();
    }
    match store::search_sessions(
        &pool,
        query.streamer_id,
        page_size as i64,
        offset,
        query.include_sources.unwrap_or(false),
        search,
    )
    .await
    {
        Ok((rows, total)) => {
            let mut items = Vec::with_capacity(rows.len());
            for row in rows {
                match summary(&pool, row).await {
                    Ok(row) => items.push(row),
                    Err(e) => return internal(e),
                }
            }
            if let Err(e) = list_playback(&pool, &mut items).await {
                return internal(e);
            }
            Json(SessionPage {
                items,
                total,
                page,
                page_size,
            })
            .into_response()
        }
        Err(e) => internal(e),
    }
}

#[derive(Debug, Serialize)]
pub struct SegmentView {
    pub id: i64,
    pub source_session_id: i64,
    /// `flv` / `ts` / `mp4` / `mkv`
    pub container: String,
    /// `recording` / `finished` / `missing` / `deleted` / `pending_delete`；
    /// `recording`、`finished`、`pending_delete`（文件还在，等着到期清理）能回看和剪。
    pub state: &'static str,
    pub start_ms: i64,
    /// 正在写的分段只算到盘上已经能读到的内容：还没有落盘的关键帧时等于 `start_ms`（还不能回看）。
    pub end_ms: Option<i64>,
    pub bytes: Option<i64>,
    /// 与上一段之间断流的时长（毫秒）。
    pub gap_before_ms: i64,
    /// 文件名（不含目录）。
    pub file_name: String,
    pub has_danmaku: bool,
    pub archive: Option<String>,
    pub part: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct Gap {
    pub from_ms: i64,
    pub to_ms: i64,
}

#[derive(Debug, Serialize)]
pub struct SessionDetail {
    #[serde(flatten)]
    pub summary: SessionSummary,
    pub segments: Vec<SegmentView>,
    /// 断流缺口：没有录到内容的时间段。
    pub gaps: Vec<Gap>,
    pub members: Vec<session_groups::MemberView>,
}

/// 录制中的分段在盘上已经能回看到哪里（段内毫秒）。
///
/// 边写边建的索引缓存可能跑在盘上前面（写入端缓冲里的内容还没落盘）。详情按这里给出的范围说「能播」，
/// 回看流只从盘上的关键帧起播（`from` 超过它就退到盘上最后一个关键帧），两边必须一致：
/// 盘上没有关键帧就是 0（还不能播）；有就一定大于 0。缓存覆盖的字节还没全部落盘时，盘上最后一个关键帧
/// 之后那一截按字节在它和缓存末尾之间线性估计，只用来画可播范围，起播位置仍然落在盘上的关键帧。
/// `index` 是 [`segment_index_for`] 的结果，里面的关键帧已经只剩落了盘的。
use crate::server::workbench::{preview_danmaku_path, readable_ms};

async fn local_media_len(path: &std::path::Path) -> Option<u64> {
    tokio::fs::metadata(path)
        .await
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

impl SegmentView {
    fn playable(&self) -> bool {
        matches!(self.state, "recording" | "finished" | "pending_delete")
            && self.end_ms.is_some_and(|end| end > self.start_ms)
    }
}

async fn segment_view(row: SegmentRow, cached_only: bool) -> SegmentView {
    let path = std::path::PathBuf::from(&row.path);
    let has_danmaku = preview_danmaku_path(&row).await.is_some();
    let (mut end_ms, mut bytes) = (row.end_ms, row.bytes);
    let mut state = row.state.as_str();
    if row.state == SegmentState::Recording {
        let index = segment_index_for(&row, cached_only).await;
        let on_disk = local_media_len(&path).await;
        end_ms = Some(row.start_ms);
        if let (Ok(index), Some(len)) = (index, on_disk) {
            end_ms = Some(row.start_ms + readable_ms(&index, len));
        }
        bytes = on_disk.map(|len| len as i64);
    } else if matches!(
        row.state,
        SegmentState::Finished | SegmentState::PendingDelete
    ) {
        match local_media_len(&path).await {
            None => state = "missing",
            Some(0) => end_ms = Some(row.start_ms),
            Some(_) => (),
        }
    }
    SegmentView {
        id: row.id,
        source_session_id: row.session_id,
        container: row.container,
        state,
        start_ms: row.start_ms,
        end_ms,
        bytes,
        gap_before_ms: row.gap_before_ms,
        file_name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        has_danmaku,
        archive: None,
        part: None,
    }
}

/// `GET /v1/sessions/{id}`
pub async fn get_session(
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
    Query(query): Query<MediaQuery>,
) -> Response {
    let summary = match store::session_summary(&pool, id).await {
        Ok(Some(row)) => match summary(&pool, row).await {
            Ok(row) => row,
            Err(e) => return internal(e),
        },
        Ok(None) => return not_found(),
        Err(e) => return internal(e),
    };
    let rows = match store::session_segments(&pool, id).await {
        Ok(rows) => rows,
        Err(e) => return internal(e),
    };
    let mut segments = Vec::with_capacity(rows.len());
    for row in rows {
        segments.push(segment_view(row, query.cached_only).await);
    }
    let pubs = match store::playback_receipts(&pool, &summary.source_session_ids).await {
        Ok(rows) => rows,
        Err(e) => return internal(e),
    };
    for segment in &mut segments {
        if let Some((a, p)) = pubs.get(&segment.id) {
            segment.archive = Some(a.clone());
            segment.part = *p;
        }
    }
    let gaps = segments
        .iter()
        .filter(|s| s.gap_before_ms > 0)
        .map(|s| Gap {
            from_ms: s.start_ms - s.gap_before_ms,
            to_ms: s.start_ms,
        })
        .collect();
    let mut summary = summary;
    let receipt = segments.iter().find(|s| s.archive.is_some());
    summary.published = receipt.is_some();
    summary.playback = PlaybackOptions {
        local: segments.iter().any(SegmentView::playable),
        archive: receipt.and_then(|s| s.archive.clone()),
        part: receipt.and_then(|s| s.part),
    };
    if let Some(end) = segments
        .iter()
        .filter(|s| matches!(s.state, "recording" | "finished" | "pending_delete"))
        .filter_map(|s| s.end_ms)
        .max()
    {
        summary.duration_ms = summary.duration_ms.max(end);
    }
    Json(SessionDetail {
        summary,
        segments,
        gaps,
        members: match session_groups::members(&pool, id).await {
            Ok(rows) => rows,
            Err(e) => return internal(e),
        },
    })
    .into_response()
}

/// `DELETE /v1/sessions/{id}`：删除已结束场次的历史记录和工作台元数据，保留本地媒体文件。
pub async fn delete_session(
    State(pool): State<ConnectionPool>,
    State(publisher): State<Arc<ClipPublisher>>,
    Path(id): Path<i64>,
) -> Response {
    let _admission = publisher.lock_session_admission().await;
    if match session_groups::is_recording(&pool, id).await {
        Ok(recording) => recording,
        Err(e) => return internal(e),
    } {
        return (StatusCode::CONFLICT, "正在录制的场次不能删除").into_response();
    }
    if publisher
        .view(Some(id))
        .jobs
        .iter()
        .any(|job| !matches!(job.state, JobState::Done | JobState::Cancelled))
    {
        return (
            StatusCode::CONFLICT,
            "场次有待处理的投稿任务，请先完成或取消任务",
        )
            .into_response();
    }

    match store::delete_session(&pool, id).await {
        Ok(DeleteSessionOutcome::Deleted) => StatusCode::NO_CONTENT.into_response(),
        Ok(DeleteSessionOutcome::NotFound) => not_found(),
        Ok(DeleteSessionOutcome::NotEnded) => {
            (StatusCode::CONFLICT, "场次尚未结束，不能删除").into_response()
        }
        Ok(DeleteSessionOutcome::Busy) => (
            StatusCode::CONFLICT,
            "场次有投稿或后台任务尚未完成，请先完成、取消或处理后重试",
        )
            .into_response(),
        Ok(DeleteSessionOutcome::GroupMember) => (
            StatusCode::CONFLICT,
            "场次属于合并场次，请先删除合并场次以保留来源录像",
        )
            .into_response(),
        Ok(DeleteSessionOutcome::EditorReferenced) => (
            StatusCode::CONFLICT,
            "场次被剪辑工程或其历史版本引用，请先删除相关工程",
        )
            .into_response(),
        Err(error) => internal(error),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct RangeQuery {
    /// 场次时间（毫秒），缺省 0。
    pub from: Option<i64>,
    /// 场次时间（毫秒），缺省到最后。
    pub to: Option<i64>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct KeyframeView {
    pub t_ms: i64,
    pub segment_id: i64,
}

#[derive(Debug, Serialize)]
pub struct KeyframeList {
    pub keyframes: Vec<KeyframeView>,
    /// 超过 [`MAX_KEYFRAMES`] 被截断了，请缩小范围。
    pub truncated: bool,
}

/// `GET /v1/sessions/{id}/keyframes?from=&to=`：场次时间 `[from, to]` 内可以落刀的位置。
pub async fn get_session_keyframes(
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
    Query(query): Query<RangeQuery>,
) -> Response {
    match store::session(&pool, id).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found(),
        Err(e) => return internal(e),
    }
    let from = query.from.unwrap_or(0).max(0);
    let to = query.to.unwrap_or(i64::MAX);
    if to < from {
        return (StatusCode::BAD_REQUEST, "to 不能早于 from").into_response();
    }
    match session_keyframes(&pool, id, from, to).await {
        Ok(mut keyframes) => {
            let truncated = keyframes.len() > MAX_KEYFRAMES;
            keyframes.truncate(MAX_KEYFRAMES);
            Json(KeyframeList {
                keyframes: keyframes
                    .into_iter()
                    .map(|k| KeyframeView {
                        t_ms: k.t_ms,
                        segment_id: k.segment_id,
                    })
                    .collect(),
                truncated,
            })
            .into_response()
        }
        Err(e) => internal(e),
    }
}

/// 同一客户端会话最多同时持有的 DVR 回看连接数，超出时自动淘汰该客户端最老的一路。
pub const PER_CLIENT_DVR_LIMIT: usize = 4;
/// 单个媒体分块向客户端/反代写出的最大等待时间；超时视为僵尸连接并立即释放全局槽位。
pub const DVR_CHUNK_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// 单条 DVR 回看流的最长存活时间（兜底回收长时间挂起的连接）。
pub const MAX_DVR_STREAM_LIFETIME: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

#[derive(Debug, Default, Deserialize)]
pub struct MediaQuery {
    /// Lightweight playback uses an existing index and ends the response at the segment boundary.
    #[serde(default)]
    pub cached_only: bool,
    /// 场次时间（毫秒）；从不晚于它的最近关键帧起播。缺省 0。
    pub from: Option<i64>,
    /// 客户端会话标识（配合重连或同会话多开上限淘汰旧连接）。
    #[serde(default)]
    pub session: Option<String>,
    /// 单条回看连接标识；同一客户端复用同一 `conn` 时立即替换旧流。
    #[serde(default)]
    pub conn: Option<String>,
    /// 重连/拖动切换标记（`1` 或 `true`）：优先淘汰本客户端已有的最老回看连接。
    #[serde(default)]
    pub reconnect: Option<String>,
}

impl MediaQuery {
    pub fn is_reconnect(&self) -> bool {
        matches!(
            self.reconnect.as_deref().map(str::trim),
            Some("1") | Some("true")
        )
    }
}

fn valid_dvr_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn dvr_client_key(
    headers: &axum::http::HeaderMap,
    peer: Option<std::net::SocketAddr>,
    query_session: Option<&str>,
) -> Option<String> {
    use sha2::{Digest, Sha256};

    let session_tok = query_session.filter(|s| valid_dvr_id(s));
    for header_val in headers.get_all(header::COOKIE) {
        let Ok(raw) = header_val.to_str() else {
            continue;
        };
        for part in raw.split(';') {
            if let Some(sid) = part.trim().strip_prefix("biliup.sid=")
                && !sid.is_empty()
            {
                let mut hasher = Sha256::new();
                hasher.update(b"dvr-sid:");
                hasher.update(sid.as_bytes());
                if let Some(tok) = session_tok {
                    hasher.update(b":");
                    hasher.update(tok.as_bytes());
                }
                let digest = hasher.finalize();
                let mut hex = String::with_capacity(36);
                hex.push_str("sid:");
                for b in &digest[..16] {
                    use std::fmt::Write as _;
                    let _ = write!(&mut hex, "{b:02x}");
                }
                return Some(hex);
            }
        }
    }
    match (peer, session_tok) {
        (Some(addr), Some(tok)) => Some(format!("ip:{}:s:{tok}", addr.ip().to_canonical())),
        (Some(addr), None) => Some(format!("ip:{}", addr.ip().to_canonical())),
        (None, Some(tok)) => Some(format!("s:{tok}")),
        (None, None) => None,
    }
}

#[derive(Clone)]
struct SharedDvrPermit(Arc<std::sync::Mutex<Option<tokio::sync::OwnedSemaphorePermit>>>);

impl SharedDvrPermit {
    fn new(permit: tokio::sync::OwnedSemaphorePermit) -> Self {
        Self(Arc::new(std::sync::Mutex::new(Some(permit))))
    }

    fn release(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .is_some()
    }

    fn is_held(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }
}

struct DvrLeaseEntry {
    id: u64,
    client: String,
    session_id: i64,
    conn: Option<String>,
    cancel: tokio_util::sync::CancellationToken,
    permit: SharedDvrPermit,
}

impl DvrLeaseEntry {
    fn evict(&self) {
        self.permit.release();
        self.cancel.cancel();
    }
}

#[derive(Clone, Default)]
struct DvrLeases {
    inner: Arc<std::sync::Mutex<(u64, Vec<DvrLeaseEntry>)>>,
}

fn dvr_leases() -> &'static DvrLeases {
    static LEASES: OnceLock<DvrLeases> = OnceLock::new();
    LEASES.get_or_init(DvrLeases::default)
}

impl DvrLeases {
    fn prepare_for_client(
        &self,
        client: &str,
        session_id: i64,
        conn: Option<&str>,
        is_reconnect: bool,
        enforce_per_client_cap: bool,
    ) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.1.retain(|e| e.permit.is_held());

        if let Some(conn_id) = conn {
            let mut matched = Vec::new();
            guard.1.retain(|e| {
                if e.client == client && e.conn.as_deref() == Some(conn_id) {
                    matched.push((e.permit.clone(), e.cancel.clone()));
                    false
                } else {
                    true
                }
            });
            for (permit, cancel) in &matched {
                permit.release();
                cancel.cancel();
            }
            if !matched.is_empty() {
                return;
            }
        }

        let client_count = guard.1.iter().filter(|e| e.client == client).count();
        let should_evict_oldest =
            is_reconnect || (enforce_per_client_cap && client_count >= PER_CLIENT_DVR_LIMIT);
        if should_evict_oldest
            && let Some(pos) = guard
                .1
                .iter()
                .position(|e| e.client == client && e.session_id == session_id)
                .or_else(|| guard.1.iter().position(|e| e.client == client))
        {
            let evicted = guard.1.remove(pos);
            evicted.evict();
        }
    }

    fn register(
        &self,
        client: Option<String>,
        session_id: i64,
        conn: Option<String>,
        cancel: tokio_util::sync::CancellationToken,
        permit: SharedDvrPermit,
    ) -> DvrLeaseGuard {
        let lease_id = client.map(|client| {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.0 += 1;
            let id = guard.0;
            guard.1.push(DvrLeaseEntry {
                id,
                client,
                session_id,
                conn,
                cancel: cancel.clone(),
                permit: permit.clone(),
            });
            id
        });
        DvrLeaseGuard {
            leases: self.clone(),
            lease_id,
            cancel,
            permit,
        }
    }

    fn remove(&self, id: u64) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.1.retain(|e| e.id != id && e.permit.is_held());
    }
}

struct DvrLeaseGuard {
    leases: DvrLeases,
    lease_id: Option<u64>,
    cancel: tokio_util::sync::CancellationToken,
    permit: SharedDvrPermit,
}

impl Drop for DvrLeaseGuard {
    fn drop(&mut self) {
        self.permit.release();
        self.cancel.cancel();
        if let Some(id) = self.lease_id {
            self.leases.remove(id);
        }
    }
}

struct DvrBodyStream {
    rx: tokio::sync::mpsc::Receiver<std::io::Result<bytes::Bytes>>,
    _guard: DvrLeaseGuard,
}

impl futures::Stream for DvrBodyStream {
    type Item = std::io::Result<bytes::Bytes>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

#[derive(Clone)]
struct DvrStreamOptions {
    pub client_key: Option<String>,
    pub leases: DvrLeases,
    pub write_timeout: std::time::Duration,
    pub max_lifetime: std::time::Duration,
}

impl Default for DvrStreamOptions {
    fn default() -> Self {
        Self {
            client_key: None,
            leases: dvr_leases().clone(),
            write_timeout: DVR_CHUNK_WRITE_TIMEOUT,
            max_lifetime: MAX_DVR_STREAM_LIFETIME,
        }
    }
}

/// `GET /v1/sessions/{id}/media?from=<t_ms>`：DVR 回看流。
///
/// FLV 分段返回 `video/x-flv`，TS 分段返回 `video/mp2t`（都给 mpegts.js）；分片 MP4 暂不支持（415）。
/// 响应头 `X-Dvr-Start-Ms` 是起播关键帧的场次时间；媒体时间戳 = 场次时间 + 1000 ms。
/// 遇到断流缺口、编码参数变化、场次结束时响应结束，播放器按 `GET /v1/sessions/{id}` 从下一段重开。
/// 场次不存在、这个位置没有能回看的画面时先返回 404 / 415，只有真要开流时才占连接数（超出 429）。
pub async fn get_session_media(
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
    headers: axum::http::HeaderMap,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Query(query): Query<MediaQuery>,
) -> Response {
    let peer_addr = peer.map(|axum::Extension(axum::extract::ConnectInfo(addr))| addr);
    let client_key = dvr_client_key(&headers, peer_addr, query.session.as_deref());
    media_response_with_options(
        &pool,
        id,
        query,
        dvr_limit(),
        DvrStreamOptions {
            client_key,
            ..DvrStreamOptions::default()
        },
    )
    .await
}

#[cfg(test)]
async fn media_response(
    pool: &ConnectionPool,
    id: i64,
    query: MediaQuery,
    limit: &Arc<Semaphore>,
) -> Response {
    media_response_with_options(pool, id, query, limit, DvrStreamOptions::default()).await
}

async fn media_response_with_options(
    pool: &ConnectionPool,
    id: i64,
    query: MediaQuery,
    limit: &Arc<Semaphore>,
    options: DvrStreamOptions,
) -> Response {
    let from = query.from.unwrap_or(0).max(0);
    let is_reconnect = query.is_reconnect();
    let has_explicit_session = query.session.as_deref().is_some_and(valid_dvr_id);
    let conn_id = query
        .conn
        .as_deref()
        .filter(|c| valid_dvr_id(c))
        .map(str::to_owned);

    let dvr = match dvr::open(pool, id, from, query.cached_only).await {
        Ok(dvr) => dvr,
        Err(OpenError::NotFound) => return not_found(),
        Err(OpenError::Io(error))
            if query.cached_only && error.kind() == std::io::ErrorKind::NotFound =>
        {
            return (StatusCode::NOT_FOUND, "找不到该分段的录像文件").into_response();
        }
        Err(OpenError::Io(error))
            if query.cached_only && error.kind() == std::io::ErrorKind::InvalidData =>
        {
            return (StatusCode::CONFLICT, error.to_string()).into_response();
        }
        Err(e @ OpenError::NoMedia) => {
            return (StatusCode::NOT_FOUND, e.to_string()).into_response();
        }
        Err(OpenError::Unsupported(reason)) => {
            return (StatusCode::UNSUPPORTED_MEDIA_TYPE, reason).into_response();
        }
        Err(e) => return internal(e),
    };

    if let Some(client) = options.client_key.as_deref() {
        options.leases.prepare_for_client(
            client,
            id,
            conn_id.as_deref(),
            is_reconnect,
            has_explicit_session,
        );
    }

    let Ok(permit) = limit.clone().try_acquire_owned() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "回看连接数已达上限（进程内最多 {MAX_DVR_CONNECTIONS} 路），请关掉其它回看窗口"
            ),
        )
            .into_response();
    };
    info!(
        session = id,
        from,
        start_ms = dvr.start_ms,
        segment = dvr.segment_id,
        "开始 DVR 回看"
    );
    let content_type = dvr.content_type();
    let start_ms = dvr.start_ms;
    let segment_id = dvr.segment_id;

    let shared_permit = SharedDvrPermit::new(permit);
    let cancel = tokio_util::sync::CancellationToken::new();
    let guard = options.leases.register(
        options.client_key,
        id,
        conn_id,
        cancel.clone(),
        shared_permit.clone(),
    );

    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let write_timeout = options.write_timeout;
    let max_lifetime = options.max_lifetime;
    tokio::spawn(async move {
        let mut upstream = std::pin::pin!(dvr.into_stream());
        let deadline = tokio::time::Instant::now() + max_lifetime;
        loop {
            let next_chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = tx.closed() => break,
                _ = tokio::time::sleep_until(deadline) => break,
                item = upstream.next() => item,
            };
            let Some(chunk) = next_chunk else {
                break;
            };
            let send_result = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(()),
                _ = tokio::time::sleep_until(deadline) => Err(()),
                _ = tokio::time::sleep(write_timeout) => Err(()),
                res = tx.send(chunk) => res.map_err(|_| ()),
            };
            if send_result.is_err() {
                break;
            }
        }
        shared_permit.release();
    });

    let stream = DvrBodyStream { rx, _guard: guard };
    let mut response = Body::from_stream(stream).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    headers.insert("X-Dvr-Start-Ms", HeaderValue::from(start_ms));
    headers.insert("X-Dvr-Segment-Id", HeaderValue::from(segment_id));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::api::access::require_permission;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::infrastructure::models::StreamerInfo;
    use crate::server::infrastructure::permissions::Role;
    use crate::server::infrastructure::users::{Backend, Credentials};
    use crate::server::workbench::clips::export::ClipExports;
    use crate::server::workbench::clips::publish::queue::{ClipPublisher, Offline};
    use crate::server::workbench::index::tests::build_flv;
    use axum::Router;
    use axum::extract::FromRef;
    use axum::http::{Method, Request};
    use axum::middleware::from_fn;
    use axum::routing::get;
    use axum_login::AuthManagerLayerBuilder;
    use biliup::downloader::util::ByteCounter;
    use chrono::{DateTime, Utc};
    use std::time::Duration;
    use tower::ServiceExt;
    use tower_sessions::SessionManagerLayer;
    use tower_sessions_sqlx_store::SqliteStore;

    #[derive(Clone, FromRef)]
    struct TestState {
        pool: ConnectionPool,
        publisher: Arc<ClipPublisher>,
    }

    struct Fixture {
        dir: tempfile::TempDir,
        pool: ConnectionPool,
        backend: Backend,
        app: Router,
        session: i64,
        legacy: i64,
        /// 每个夹具自己的回看连接上限：测试并行跑时不共用进程级的那一份。
        dvr_limit: Arc<Semaphore>,
        _live: live::LiveGuard,
    }

    /// 一场录制中的场次：一个已写完两秒多的 FLV 分段，写入端还在（计数器不再增长）。
    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        sqlx::query("INSERT INTO livestreamers (id, url, remark) VALUES (1, 'https://a', '主播a')")
            .execute(&pool)
            .await
            .unwrap();
        let at = 1_700_000_000_000;
        let info = StreamerInfo::new(
            "主播a",
            "https://a",
            "标题",
            DateTime::<Utc>::from_timestamp_millis(at).unwrap(),
            "",
        );
        // 老版本留下的一场：没有分段，也没有时间轴
        let legacy = store::open_session(&pool, 1, &info, at, 0)
            .await
            .unwrap()
            .id;
        let session = store::open_session(&pool, 1, &info, at, 0)
            .await
            .unwrap()
            .id;
        let session = live::unique_session_id(&pool, session).await;
        store::set_started_at(&pool, session, at).await.unwrap();
        let flv = build_flv(0, 100, 25, None);
        let cut = flv.keyframes[3].1 as usize;
        let path = dir.path().join("live.flv");
        std::fs::write(&path, &flv.bytes[..cut]).unwrap();
        store::insert_segment(&pool, session, &path.to_string_lossy(), "flv", 0, 0)
            .await
            .unwrap();
        let live = live::register(session, 1, Some(ByteCounter::new()));

        let session_store = SqliteStore::new(pool.clone());
        session_store.migrate().await.unwrap();
        let backend = Backend::new(pool.clone());
        backend
            .bootstrap_admin(Credentials {
                username: "biliup".into(),
                password: "admin-password".into(),
                next: None,
            })
            .await
            .unwrap();
        backend
            .create_user("ro", "viewer-password".into(), Role::Viewer)
            .await
            .unwrap();
        let auth_layer = AuthManagerLayerBuilder::new(
            backend.clone(),
            SessionManagerLayer::new(session_store).with_secure(false),
        )
        .build();
        let dvr_limit = Arc::new(Semaphore::new(MAX_DVR_CONNECTIONS));
        let media = {
            let limit = dvr_limit.clone();
            move |State(pool): State<ConnectionPool>,
                  Path(id): Path<i64>,
                  Query(query): Query<MediaQuery>| async move {
                media_response(&pool, id, query, &limit).await
            }
        };
        let exports = Arc::new(ClipExports::new(pool.clone(), dir.path().join("clips")));
        let publisher = Arc::new(ClipPublisher::new(pool.clone(), exports, Arc::new(Offline)));
        let app = Router::new()
            .route("/v1/sessions", get(list_sessions))
            .route("/v1/sessions/{id}", get(get_session).delete(delete_session))
            .route("/v1/sessions/{id}/keyframes", get(get_session_keyframes))
            .route("/v1/sessions/{id}/media", get(media))
            .with_state(TestState {
                pool: pool.clone(),
                publisher,
            })
            .route_layer(from_fn(require_permission))
            .merge(crate::server::api::auth::router())
            .layer(auth_layer);
        Fixture {
            dir,
            pool,
            backend,
            app,
            session,
            legacy,
            dvr_limit,
            _live: live,
        }
    }

    async fn login(app: &Router, username: &str, password: &str) -> String {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/users/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "username": username, "password": password })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers().get(header::SET_COOKIE).unwrap();
        cookie
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }

    async fn get_as(app: &Router, cookie: Option<&str>, uri: &str) -> Response {
        let mut request = Request::builder().uri(uri);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        app.clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn delete_as(app: &Router, cookie: Option<&str>, uri: &str) -> Response {
        let mut request = Request::builder().method(Method::DELETE).uri(uri);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        app.clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn json(response: Response) -> serde_json::Value {
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn viewer_lists_sessions_segments_and_keyframes() {
        let f = fixture().await;
        let s = f.session;
        for uri in [
            "/v1/sessions".to_string(),
            format!("/v1/sessions/{s}"),
            format!("/v1/sessions/{s}/keyframes"),
            format!("/v1/sessions/{s}/media"),
        ] {
            let response = get_as(&f.app, None, &uri).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }
        let viewer = login(&f.app, "ro", "viewer-password").await;

        let page = json(get_as(&f.app, Some(&viewer), "/v1/sessions").await).await;
        assert_eq!(page["total"], 1);
        assert_eq!(page["page"], 1);
        assert_eq!(page["items"][0]["id"], s);
        assert_eq!(page["items"][0]["streamer_name"], "主播a");
        assert_eq!(page["items"][0]["recording"], true);
        assert_eq!(page["items"][0]["segment_count"], 1);
        assert_eq!(page["items"][0]["started_at"], 1_700_000_000_000i64);
        let other = json(get_as(&f.app, Some(&viewer), "/v1/sessions?streamer_id=2").await).await;
        assert_eq!(other["total"], 0);

        let detail = json(get_as(&f.app, Some(&viewer), &format!("/v1/sessions/{s}")).await).await;
        assert_eq!(detail["segments"][0]["state"], "recording");
        assert_eq!(detail["segments"][0]["file_name"], "live.flv");
        assert_eq!(
            detail["segments"][0]["end_ms"], 2965,
            "录制中按已写入的内容算"
        );
        assert_eq!(detail["duration_ms"], 2965);
        assert_eq!(detail["gaps"], serde_json::json!([]));
        assert!(detail.get("markers").is_none() && detail.get("clips").is_none());

        let uri = format!("/v1/sessions/{s}/keyframes?from=500&to=2500");
        let keyframes = json(get_as(&f.app, Some(&viewer), &uri).await).await;
        let times: Vec<i64> = keyframes["keyframes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["t_ms"].as_i64().unwrap())
            .collect();
        assert_eq!(times, [1000, 2000]);
        assert_eq!(keyframes["truncated"], false);

        let uri = format!("/v1/sessions/{s}/keyframes?from=2000&to=1000");
        let response = get_as(&f.app, Some(&viewer), &uri).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        for uri in [
            "/v1/sessions/999".to_string(),
            "/v1/sessions/999/keyframes".to_string(),
            "/v1/sessions/999/media".to_string(),
            format!("/v1/sessions/{}", f.legacy),
        ] {
            let response = get_as(&f.app, Some(&viewer), &uri).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }

    #[tokio::test]
    async fn deleting_sessions_rejects_live_or_unended_rows() {
        let f = fixture().await;
        let admin = login(&f.app, "biliup", "admin-password").await;

        let live_uri = format!("/v1/sessions/{}", f.session);
        let response = delete_as(&f.app, Some(&admin), &live_uri).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(store::session(&f.pool, f.session).await.unwrap().is_some());

        let unended_uri = format!("/v1/sessions/{}", f.legacy);
        let response = delete_as(&f.app, Some(&admin), &unended_uri).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(store::session(&f.pool, f.legacy).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn deleting_a_session_conflicts_with_active_background_work() {
        let f = fixture().await;
        let admin = login(&f.app, "biliup", "admin-password").await;
        store::close_session(&f.pool, f.legacy, 1_700_000_001_000)
            .await
            .unwrap();
        let job: i64 = sqlx::query_scalar(
            "INSERT INTO auto_clip_jobs (session_id, trigger, state, not_before, created_at)
             VALUES (?, 'manual', 'running', 1, 1) RETURNING id",
        )
        .bind(f.legacy)
        .fetch_one(&f.pool)
        .await
        .unwrap();

        let uri = format!("/v1/sessions/{}", f.legacy);
        let response = delete_as(&f.app, Some(&admin), &uri).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(store::session(&f.pool, f.legacy).await.unwrap().is_some());

        sqlx::query("UPDATE auto_clip_jobs SET state='done' WHERE id=?")
            .bind(job)
            .execute(&f.pool)
            .await
            .unwrap();
        let response = delete_as(&f.app, Some(&admin), &uri).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn deleting_a_session_cascades_metadata_but_keeps_media_files() {
        let f = fixture().await;
        let admin = login(&f.app, "biliup", "admin-password").await;
        store::close_session(&f.pool, f.legacy, 1_700_000_001_000)
            .await
            .unwrap();

        let media = f.dir.path().join("legacy.flv");
        std::fs::write(&media, b"keep the recording").unwrap();
        let segment =
            store::insert_segment(&f.pool, f.legacy, &media.to_string_lossy(), "flv", 0, 0)
                .await
                .unwrap();
        sqlx::query("UPDATE segments SET state='finished', end_ms=1000 WHERE id=?")
            .bind(segment)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO filelist (file, session_id) VALUES ('legacy.flv', ?)")
            .bind(f.legacy)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO markers (session_id, at_ms, label, created_at) VALUES (?, 0, 'marker', 1)",
        )
        .bind(f.legacy)
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO clips (session_id, in_ms, out_ms, created_at, updated_at)
             VALUES (?, 0, 1000, 1, 1)",
        )
        .bind(f.legacy)
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO segment_pins (owner, session_id, from_ms, to_ms) VALUES ('test', ?, 0, 1000)")
            .bind(f.legacy)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO auto_clip_jobs (session_id, trigger, state, not_before, created_at) VALUES (?, 'manual', 'done', 1, 1)")
            .bind(f.legacy)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO clip_suggestions (session_id, in_ms, out_ms, created_at, updated_at) VALUES (?, 0, 1000, 1, 1)")
            .bind(f.legacy)
            .execute(&f.pool)
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO render_recipes (session_id, recipe_json, updated_at) VALUES (?, '{}', 1)",
        )
        .bind(f.legacy)
        .execute(&f.pool)
        .await
        .unwrap();
        let asset: i64 = sqlx::query_scalar(
            "INSERT INTO render_assets (session_id, path, mime, width, height, sha256, bytes, created_at)
             VALUES (?, 'renders/legacy.jpg', 'image/jpeg', 1, 1, 'hash', 1, 1) RETURNING id",
        )
        .bind(f.legacy)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO render_recipe_assets (session_id, asset_id) VALUES (?, ?)")
            .bind(f.legacy)
            .bind(asset)
            .execute(&f.pool)
            .await
            .unwrap();
        let render: i64 = sqlx::query_scalar(
            "INSERT INTO render_jobs (session_id, state, phase, spec_json, created_at, updated_at)
             VALUES (?, 'ready', 'ready', '{}', 1, 1) RETURNING id",
        )
        .bind(f.legacy)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO render_sources (job_id, segment_id) VALUES (?, ?)")
            .bind(render)
            .bind(segment)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO render_job_assets (job_id, asset_id) VALUES (?, ?)")
            .bind(render)
            .bind(asset)
            .execute(&f.pool)
            .await
            .unwrap();

        let uri = format!("/v1/sessions/{}", f.legacy);
        let response = delete_as(&f.app, Some(&admin), &uri).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(store::session(&f.pool, f.legacy).await.unwrap().is_none());
        assert!(
            media.exists(),
            "deleting history keeps the original recording"
        );

        for table in [
            "filelist",
            "segments",
            "markers",
            "clips",
            "segment_pins",
            "auto_clip_jobs",
            "clip_suggestions",
            "render_recipes",
            "render_assets",
            "render_jobs",
        ] {
            let count: i64 = sqlx::query_scalar(&format!(
                "SELECT COUNT(*) FROM {table} WHERE session_id = ?"
            ))
            .bind(f.legacy)
            .fetch_one(&f.pool)
            .await
            .unwrap();
            assert_eq!(count, 0, "{table} should cascade with the session");
        }
        for table in [
            "render_sources",
            "render_recipe_assets",
            "render_job_assets",
        ] {
            let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&f.pool)
                .await
                .unwrap();
            assert_eq!(count, 0, "{table} reference rows should be removed");
        }
        let response = get_as(&f.app, Some(&admin), &uri).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = delete_as(&f.app, Some(&admin), &uri).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn deleting_the_latest_session_does_not_reuse_its_id() {
        let f = fixture().await;
        let admin = login(&f.app, "biliup", "admin-password").await;
        let at = 1_700_000_010_000;
        let info = StreamerInfo::new(
            "主播a",
            "https://a",
            "最后一场",
            DateTime::<Utc>::from_timestamp_millis(at).unwrap(),
            "",
        );
        let deleted = store::open_session(&f.pool, 1, &info, at, 0).await.unwrap();
        // 并行跑的测试共用一个进程级的「正在录制」表（按场次 id 记），而每个测试的库都从小编号发
        // id：照其它夹具的做法把场次挪到进程内唯一的编号，免得删除时被别的测试登记着的同号场次挡住。
        let id = live::unique_session_id(&f.pool, deleted.id).await;
        store::close_session(&f.pool, id, at + 1000).await.unwrap();
        let uri = format!("/v1/sessions/{id}");
        let response = delete_as(&f.app, Some(&admin), &uri).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let next = store::open_session(&f.pool, 1, &info, at + 2000, 0)
            .await
            .unwrap();
        assert!(next.id > id, "session media namespaces must not be reused");
    }

    #[test]
    fn readable_range_stops_at_what_is_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.flv");
        let flv = build_flv(0, 100, 25, None);
        std::fs::write(&path, &flv.bytes).unwrap();
        let full = crate::server::workbench::index::refresh(&path, true).unwrap();
        let len = flv.bytes.len() as u64;
        assert_eq!(full.source_len, len);
        assert_eq!(readable_ms(&full, len), 3965, "缓存覆盖的都已落盘");

        // 缓存跑在盘上前面：盘上最后一个关键帧之后按字节估计，不越过缓存末尾
        let mut ahead = full.clone();
        ahead.keyframes.truncate(2);
        let on_disk = flv.keyframes[2].1;
        let t = readable_ms(&ahead, on_disk);
        assert!((1001..=2000).contains(&t), "{t}");
        assert!((2001..=3965).contains(&readable_ms(&ahead, len - 1)));

        // 盘上只有 0 处一个关键帧也已经能播，范围不能是空的
        ahead.keyframes.truncate(1);
        assert!(readable_ms(&ahead, flv.keyframes[0].1 + 1) > 0);

        ahead.keyframes.clear();
        assert_eq!(readable_ms(&ahead, len - 1), 0, "盘上还没有关键帧");
    }

    /// 边写边建的索引缓存跑在盘上前面时，详情说能播的范围与回看流能起播的位置一致。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn detail_and_media_agree_while_the_index_is_ahead_of_the_disk() {
        use crate::server::workbench::index;
        use std::io::Write;
        let f = fixture().await;
        let viewer = login(&f.app, "ro", "viewer-password").await;
        let at = 1_700_000_100_000;
        let info = StreamerInfo::new(
            "主播a",
            "https://a",
            "刚开录",
            DateTime::<Utc>::from_timestamp_millis(at).unwrap(),
            "",
        );
        let session = store::open_session(&f.pool, 1, &info, at, 0)
            .await
            .unwrap()
            .id;
        let session = live::unique_session_id(&f.pool, session).await;
        store::set_started_at(&f.pool, session, at).await.unwrap();
        let flv = build_flv(0, 100, 25, None);
        let head = flv.keyframes[0].1 as usize;
        let path = f.dir.path().join("early.flv");
        std::fs::write(&path, &flv.bytes[..head]).unwrap();
        store::insert_segment(&f.pool, session, &path.to_string_lossy(), "flv", 0, 0)
            .await
            .unwrap();

        // 写入端已把整段报给索引任务，盘上只有文件头
        let tap = index::live::spawn();
        let file_tap = tap.open(&path);
        index::live::tests::feed_flv_tags(&file_tap, &flv.bytes);
        tokio::time::timeout(Duration::from_secs(3), async {
            while index::load(&path).is_none_or(|i| i.keyframes.len() < 4) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("索引缓存应已落盘");
        assert!(index::live::is_live(&path));

        let detail_uri = format!("/v1/sessions/{session}");
        let media_uri = |from: i64| format!("/v1/sessions/{session}/media?from={from}");
        let end_ms = |detail: &serde_json::Value| detail["segments"][0]["end_ms"].as_i64().unwrap();
        let detail = json(get_as(&f.app, Some(&viewer), &detail_uri).await).await;
        assert_eq!(end_ms(&detail), 0, "盘上没有关键帧：还不能播");
        assert_eq!(detail["duration_ms"], 0);
        let response = get_as(&f.app, Some(&viewer), &media_uri(0)).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // 依次让第一个、前两个关键帧落盘：详情说能播到的地方，回看流都从盘上的关键帧起播
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let mut written = head;
        for (n, on_disk_keyframe) in [(1, 0), (2, 1000)] {
            let cut = flv.keyframes[n].1 as usize;
            file.write_all(&flv.bytes[written..cut]).unwrap();
            written = cut;
            let detail = json(get_as(&f.app, Some(&viewer), &detail_uri).await).await;
            let end = end_ms(&detail);
            let next_keyframe = i64::from(flv.keyframes[n].0);
            assert!(end > on_disk_keyframe && end <= next_keyframe, "{end}");
            for from in [end, 5000] {
                let response = get_as(&f.app, Some(&viewer), &media_uri(from)).await;
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    response.headers()["X-Dvr-Start-Ms"],
                    on_disk_keyframe.to_string().as_str()
                );
            }
        }

        file.write_all(&flv.bytes[written..]).unwrap();
        let playback_detail = format!("{detail_uri}?cached_only=true");
        let detail = json(get_as(&f.app, Some(&viewer), &playback_detail).await).await;
        assert_eq!(end_ms(&detail), 3965);
        let playback_media = format!("{}&cached_only=true", media_uri(1500));
        let response = get_as(&f.app, Some(&viewer), &playback_media).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["X-Dvr-Start-Ms"], "1000");
        let detail = json(get_as(&f.app, Some(&viewer), &detail_uri).await).await;
        assert_eq!(end_ms(&detail), 3965, "缓存覆盖的都落盘了：按内容时长");
        drop((file_tap, tap));
    }

    /// 场次只读接口按 `file.view` / `preview.view` 授权，删除归 `clip.edit`。
    #[test]
    fn session_routes_are_declared_in_the_policy() {
        use crate::server::infrastructure::permissions::Permission;
        use crate::server::infrastructure::policy::{RouteRequirement, Subject};
        for (route, raw, permission) in [
            ("/v1/sessions", "/v1/sessions", Permission::FileView),
            ("/v1/sessions/{id}", "/v1/sessions/1", Permission::FileView),
            (
                "/v1/sessions/{id}/keyframes",
                "/v1/sessions/1/keyframes",
                Permission::FileView,
            ),
            (
                "/v1/sessions/{id}/media",
                "/v1/sessions/1/media",
                Permission::PreviewView,
            ),
        ] {
            let requirement = RouteRequirement::of(&Method::GET, route, raw);
            assert_eq!(
                requirement,
                RouteRequirement::Permission(permission),
                "{route}"
            );
            for role in Role::ALL {
                assert!(
                    Subject::user(1, role).satisfies(requirement),
                    "{route} {role:?}"
                );
            }
            assert!(Subject::unrestricted().satisfies(requirement), "{route}");
        }

        let delete = RouteRequirement::of(&Method::DELETE, "/v1/sessions/{id}", "/v1/sessions/1");
        assert_eq!(delete, RouteRequirement::Permission(Permission::ClipEdit));
        assert!(Subject::user(1, Role::Operator).satisfies(delete));
        assert!(Subject::user(1, Role::Admin).satisfies(delete));
        assert!(!Subject::user(1, Role::Viewer).satisfies(delete));
    }

    #[tokio::test]
    async fn media_streams_are_limited_and_end_when_the_session_is_revoked() {
        let f = fixture().await;
        let viewer = login(&f.app, "ro", "viewer-password").await;
        let admin = login(&f.app, "biliup", "admin-password").await;
        let uri = format!("/v1/sessions/{}/media?from=1500", f.session);

        let response = get_as(&f.app, Some(&viewer), &uri).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "video/x-flv");
        assert_eq!(response.headers()["X-Dvr-Start-Ms"], "1000");
        assert!(response.headers().get(header::CONTENT_LENGTH).is_none());
        let mut viewer_stream = response.into_body().into_data_stream();
        let header = viewer_stream.next().await.unwrap().unwrap();
        assert_eq!(&header[..3], b"FLV");

        let mut others = Vec::new();
        for _ in 1..MAX_DVR_CONNECTIONS {
            let response = get_as(&f.app, Some(&admin), &uri).await;
            assert_eq!(response.status(), StatusCode::OK);
            others.push(response);
        }
        let response = get_as(&f.app, Some(&admin), &uri).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        // 占满时，不存在的场次、没有画面的场次仍按 404 回，不报 429
        for missing in [
            "/v1/sessions/999999/media".to_string(),
            format!("/v1/sessions/{}/media", f.legacy),
        ] {
            let response = get_as(&f.app, Some(&admin), &missing).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{missing}");
        }
        assert_eq!(f.dvr_limit.available_permits(), 0);
        others.pop();
        let response = get_as(&f.app, Some(&admin), &uri).await;
        assert_eq!(response.status(), StatusCode::OK, "断开一路就能再开");
        others.push(response);

        // 录制中的流读完已落盘内容后停在等待写入；会话失效后由访问控制层截断
        let user = f.backend.find_by_username("ro").await.unwrap().unwrap();
        f.backend.logout_everywhere(user.id).await.unwrap();
        let drained = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(chunk) = viewer_stream.next().await {
                chunk.unwrap();
            }
        })
        .await;
        assert!(drained.is_ok(), "会话失效后回看流应在一两个复查周期内结束");
        drop(viewer_stream);
        drop(others);
        assert_eq!(f.dvr_limit.available_permits(), MAX_DVR_CONNECTIONS);
    }

    #[tokio::test]
    async fn dvr_reconnect_lease_eviction_write_timeout_and_max_lifetime_release_slots() {
        let f = fixture().await;
        let limit = Arc::new(Semaphore::new(2));
        let leases = DvrLeases::default();

        // 1. 两个客户端占满 2 路槽位；客户端 A 以 reconnect=1 重连时自动淘汰自身旧流，不会挤掉客户端 B，也不报 429
        let resp_a1 = media_response_with_options(
            &f.pool,
            f.session,
            MediaQuery {
                from: Some(0),
                session: Some("tab-a".into()),
                conn: Some("tab-a.1".into()),
                ..MediaQuery::default()
            },
            &limit,
            DvrStreamOptions {
                client_key: Some("sid:client-a".into()),
                leases: leases.clone(),
                write_timeout: Duration::from_secs(5),
                max_lifetime: Duration::from_secs(60),
            },
        )
        .await;
        assert_eq!(resp_a1.status(), StatusCode::OK);

        let resp_b1 = media_response_with_options(
            &f.pool,
            f.session,
            MediaQuery {
                from: Some(0),
                session: Some("tab-b".into()),
                conn: Some("tab-b.1".into()),
                ..MediaQuery::default()
            },
            &limit,
            DvrStreamOptions {
                client_key: Some("sid:client-b".into()),
                leases: leases.clone(),
                write_timeout: Duration::from_secs(5),
                max_lifetime: Duration::from_secs(60),
            },
        )
        .await;
        assert_eq!(resp_b1.status(), StatusCode::OK);
        assert_eq!(limit.available_permits(), 0);

        // 客户端 C（无已有租约）在满池时请求返回 429，不能抢占 A 或 B
        let resp_c = media_response_with_options(
            &f.pool,
            f.session,
            MediaQuery {
                from: Some(0),
                reconnect: Some("1".into()),
                ..MediaQuery::default()
            },
            &limit,
            DvrStreamOptions {
                client_key: Some("sid:client-c".into()),
                leases: leases.clone(),
                write_timeout: Duration::from_secs(5),
                max_lifetime: Duration::from_secs(60),
            },
        )
        .await;
        assert_eq!(resp_c.status(), StatusCode::TOO_MANY_REQUESTS);

        // 客户端 A 重连：淘汰 resp_a1（即使调用方仍持有 resp_a1 未 drop），立即拿到槽位返回 200
        let resp_a2 = media_response_with_options(
            &f.pool,
            f.session,
            MediaQuery {
                from: Some(1000),
                session: Some("tab-a".into()),
                conn: Some("tab-a.2".into()),
                reconnect: Some("1".into()),
                ..MediaQuery::default()
            },
            &limit,
            DvrStreamOptions {
                client_key: Some("sid:client-a".into()),
                leases: leases.clone(),
                write_timeout: Duration::from_secs(5),
                max_lifetime: Duration::from_secs(60),
            },
        )
        .await;
        assert_eq!(resp_a2.status(), StatusCode::OK);
        drop((resp_a1, resp_a2, resp_b1));
        assert_eq!(limit.available_permits(), 2);

        // 2. 反代僵死不读取响应块：触发单块写出超时自动归还信号量许可
        let stalled = media_response_with_options(
            &f.pool,
            f.session,
            MediaQuery {
                from: Some(0),
                ..MediaQuery::default()
            },
            &limit,
            DvrStreamOptions {
                client_key: Some("sid:stalled".into()),
                leases: leases.clone(),
                write_timeout: Duration::from_millis(60),
                max_lifetime: Duration::from_secs(60),
            },
        )
        .await;
        assert_eq!(stalled.status(), StatusCode::OK);
        assert_eq!(limit.available_permits(), 1);
        tokio::time::timeout(Duration::from_secs(2), async {
            while limit.available_permits() < 2 {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("写出超时后即使响应句柄未 drop 也必须释放 DVR 槽位");
        drop(stalled);

        // 3. 到达最大流寿命后自动结束录制尾随流并释放槽位
        let short_lived = media_response_with_options(
            &f.pool,
            f.session,
            MediaQuery {
                from: Some(1500),
                ..MediaQuery::default()
            },
            &limit,
            DvrStreamOptions {
                client_key: Some("sid:lifetime".into()),
                leases,
                write_timeout: Duration::from_secs(5),
                max_lifetime: Duration::from_millis(80),
            },
        )
        .await;
        assert_eq!(short_lived.status(), StatusCode::OK);
        let mut stream = short_lived.into_body().into_data_stream();
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(chunk) = stream.next().await {
                chunk.unwrap();
            }
        })
        .await
        .expect("达到最大寿命后 DVR 尾随流必须自动收尾");
        drop(stream);
        assert_eq!(limit.available_permits(), 2);
    }
}
