//! `stream_sessions`（场次）的工作台列与 `segments` 的读写。
//!
//! 场次行由监控循环开播时经 [`open_session`] 插入或复用；其余由录制侧（[`super::recorder`]）
//! 和启动收尾（[`super::recover`]）写，不经过上传的 UActor。

use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::models::StreamerInfo;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use std::path::Path;

/// 分段状态，与迁移里 `segments.state` 的 CHECK 一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentState {
    Recording,
    Finished,
    Missing,
    Deleted,
    PendingDelete,
}

impl SegmentState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Finished => "finished",
            Self::Missing => "missing",
            Self::Deleted => "deleted",
            Self::PendingDelete => "pending_delete",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "recording" => Self::Recording,
            "finished" => Self::Finished,
            "deleted" => Self::Deleted,
            "pending_delete" => Self::PendingDelete,
            _ => Self::Missing,
        }
    }
}

/// `segments.container` 的取值；按扩展名判断，忽略录制中的 `.part` 后缀。
/// 不在 CHECK 列表里的容器（如 yt-dlp 的 webm）不进表。
pub fn container_of(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    let name = name.strip_suffix(".part").unwrap_or(&name);
    let name = name.strip_suffix(".unmasked").unwrap_or(name);
    match name.rsplit_once('.')?.1 {
        "flv" => Some("flv"),
        "ts" => Some("ts"),
        "mp4" | "m4s" => Some("mp4"),
        "mkv" => Some("mkv"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub id: i64,
    pub kind: String,
    pub streamer_id: Option<i64>,
    pub title: String,
    /// 时间轴 0 点的 Unix 毫秒；还没有分段时为 `None`。
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentRow {
    pub id: i64,
    pub session_id: i64,
    pub path: String,
    pub container: String,
    pub state: SegmentState,
    pub start_ms: i64,
    pub end_ms: Option<i64>,
    pub bytes: Option<i64>,
    pub index_path: Option<String>,
    pub danmaku_path: Option<String>,
    pub gap_before_ms: i64,
}

impl SegmentRow {
    pub(crate) fn from_row(row: &SqliteRow) -> sqlx::Result<Self> {
        Ok(Self {
            id: row.try_get("id")?,
            session_id: row.try_get("session_id")?,
            path: row.try_get("path")?,
            container: row.try_get("container")?,
            state: SegmentState::parse(row.try_get::<&str, _>("state")?),
            start_ms: row.try_get("start_ms")?,
            end_ms: row.try_get("end_ms")?,
            bytes: row.try_get("bytes")?,
            index_path: row.try_get("index_path")?,
            danmaku_path: row.try_get("danmaku_path")?,
            gap_before_ms: row.try_get("gap_before_ms")?,
        })
    }
}

const SEGMENT_COLUMNS: &str = "id, session_id, path, container, state, start_ms, end_ms, bytes, \
     index_path, danmaku_path, gap_before_ms";

/// `stream_sessions.date`（开播检测时刻，DATETIME 文本）换算成 Unix 毫秒；解析不了为 NULL。
const DATE_MS: &str = "CAST(ROUND((julianday(date) - 2440587.5) * 86400000) AS INTEGER)";

/// [`open_session`] 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenedSession {
    pub id: i64,
    /// 复用了同一主播上一场（断流合并）。
    pub resumed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteSessionOutcome {
    Deleted,
    NotFound,
    NotEnded,
    Busy,
    GroupMember,
    EditorReferenced,
}

/// 开播检测到时取这一场的行：同一主播最近一场已经结束、且 `now_ms - ended_at <= merge_window_ms`
/// 就复用那一行（`merge_window_ms <= 0` 表示从不合并），否则插一行新的。
///
/// 复用时不改标题和开播时间（直播历史里仍显示第一次开播），`ended_at` 由这次录制的
/// [`begin_recording`] 清空。最近一场还没结束（另一个任务在录，或上次崩溃还没收尾）时不去抢它。
/// 取下一个场次 id：在持久序列和现有最大 id 之间取大者再加一。
///
/// 直接写进 `stream_sessions` 的行（导入、测试夹具、旧代码）也算数，所以删掉最大的场次之后它的 id
/// 不会被复用 —— id 同时是录像与合成产物的文件命名空间。原先靠 `reserve_stream_session_id` 触发器把
/// 序列顶上去，现在由分配本身保证。
pub async fn allocate_session_id<'e, E>(executor: E) -> sqlx::Result<i64>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query_scalar(
        "INSERT INTO stream_session_ids(id)
         SELECT MAX(COALESCE((SELECT MAX(id) FROM stream_session_ids), 0),
                    COALESCE((SELECT MAX(id) FROM stream_sessions), 0)) + 1
         RETURNING id",
    )
    .fetch_one(executor)
    .await
}

pub async fn open_session(
    pool: &ConnectionPool,
    streamer_id: i64,
    info: &StreamerInfo,
    now_ms: i64,
    merge_window_ms: i64,
) -> sqlx::Result<OpenedSession> {
    let mut tx = pool.begin().await?;
    let previous: Option<(i64, Option<i64>)> = sqlx::query_as(
        "SELECT id,ended_at FROM stream_sessions s WHERE streamer_id=? AND kind='source'
         AND NOT EXISTS(SELECT 1 FROM session_group_members m WHERE m.source_session_id=s.id)
         ORDER BY id DESC LIMIT 1",
    )
    .bind(streamer_id)
    .fetch_optional(&mut *tx)
    .await?;
    let reusable = previous.and_then(|(id, ended_at)| {
        let ended_at = ended_at?;
        (merge_window_ms > 0 && now_ms - ended_at <= merge_window_ms).then_some(id)
    });
    let opened = match reusable {
        Some(id) => OpenedSession { id, resumed: true },
        None => {
            // Session rows may be deleted while their media remains on disk. Allocate IDs from a
            // durable AUTOINCREMENT sequence so a later scene cannot reuse an old file namespace.
            let id = allocate_session_id(&mut *tx).await?;
            sqlx::query(
                "INSERT INTO stream_sessions (id, name, url, title, date, live_cover_path, streamer_id)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(&info.name)
            .bind(&info.url)
            .bind(&info.title)
            .bind(info.date)
            .bind(&info.live_cover_path)
            .bind(streamer_id)
            .execute(&mut *tx)
            .await?;
            OpenedSession { id, resumed: false }
        }
    };
    tx.commit().await?;
    Ok(opened)
}

/// 删除已结束场次的数据库记录及其工作台关联数据；原始录像、切片和合成文件保留。
/// 活跃后台任务返回 `Busy`，避免任务完成时写回已删除的场次。
pub async fn delete_session(pool: &ConnectionPool, id: i64) -> sqlx::Result<DeleteSessionOutcome> {
    let _lifecycle = super::retention::MEDIA_LIFECYCLE.read().await;
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM session_group_members WHERE source_session_id=?)",
    )
    .bind(id)
    .fetch_one(pool)
    .await?
    {
        return Ok(DeleteSessionOutcome::GroupMember);
    }
    if session(pool, id)
        .await?
        .is_some_and(|s| s.ended_at.is_none())
    {
        return Ok(DeleteSessionOutcome::NotEnded);
    }
    let mut tx = pool.begin().await?;
    let ended_at: Option<Option<i64>> =
        sqlx::query_scalar::<_, Option<i64>>("SELECT ended_at FROM stream_sessions WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    match ended_at {
        None => {
            tx.rollback().await?;
            return Ok(DeleteSessionOutcome::NotFound);
        }
        Some(None) => {}
        Some(Some(_)) => {}
    }

    let editing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM editor_projects WHERE session_id=?1)
            OR EXISTS(SELECT 1 FROM editor_sources r JOIN segments g ON g.id=r.segment_id WHERE g.session_id=?1)",
    ).bind(id).fetch_one(&mut *tx).await?;
    if editing {
        return Ok(DeleteSessionOutcome::EditorReferenced);
    }

    let busy: bool = sqlx::query_scalar(
        "SELECT
            EXISTS (SELECT 1 FROM clips WHERE session_id = ? AND
                    (state = 'exporting' OR submit_state IS NOT NULL))
            OR EXISTS (SELECT 1 FROM auto_clip_jobs WHERE session_id = ? AND state IN ('queued','running'))
            OR EXISTS (SELECT 1 FROM render_jobs WHERE session_id = ? AND state IN ('queued','running'))",
    )
    .bind(id)
    .bind(id)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if busy {
        tx.rollback().await?;
        return Ok(DeleteSessionOutcome::Busy);
    }

    // These join tables use ON DELETE RESTRICT so explicitly remove them before the cascaded
    // render jobs, source segments, and assets are deleted.
    sqlx::query(
        "DELETE FROM render_sources WHERE job_id IN
         (SELECT id FROM render_jobs WHERE session_id = ?)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM render_job_assets WHERE job_id IN
         (SELECT id FROM render_jobs WHERE session_id = ?)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM render_recipe_assets WHERE session_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;

    let sources: Vec<i64> = sqlx::query_scalar(
        "SELECT source_session_id FROM session_group_members WHERE group_session_id=?",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    // 删掉的 id 不再复用：它的文件命名空间可能还被录像或合成产物引用着。直接写进
    // stream_sessions 的 id 没经过序列，这里按需补一次预留。
    sqlx::query(
        "INSERT INTO stream_session_ids(id)
         SELECT ? + 1 WHERE ? >= COALESCE((SELECT MAX(id) FROM stream_session_ids), 0)",
    )
    .bind(id)
    .bind(id)
    .execute(&mut *tx)
    .await?;

    let deleted = sqlx::query("DELETE FROM stream_sessions WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        > 0;
    if !deleted {
        tx.rollback().await?;
        return Ok(DeleteSessionOutcome::NotEnded);
    }
    for source in sources {
        super::retention::refresh_pin_counts(&mut *tx, source).await?;
    }
    tx.commit().await?;
    Ok(DeleteSessionOutcome::Deleted)
}

/// [`begin_recording`] 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecordingStart {
    /// 已有的时间轴 0 点；`None` 表示这一场还没有分段，第一个分段开写时再定。
    pub started_at: Option<i64>,
    /// 已有分段在时间轴上的最远位置，新分段从这之后接上。
    pub last_end_ms: i64,
    /// 断流合并接上的一场：上一次录制停下的墙钟（清空前的 `ended_at`）。
    pub resumed_after: Option<i64>,
}

/// 下载任务开始录这一场：读出已有的时间轴，并清空 `ended_at`（标记为正在录）。
pub async fn begin_recording(pool: &ConnectionPool, id: i64) -> sqlx::Result<RecordingStart> {
    let mut tx = pool.begin().await?;
    let row: Option<(Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT started_at, ended_at FROM stream_sessions WHERE id = ? AND kind='source'",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((started_at, ended_at)) = row else {
        return Ok(RecordingStart::default());
    };
    let last_end_ms: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(COALESCE(end_ms, start_ms)), 0) FROM segments WHERE session_id = ?",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("UPDATE stream_sessions SET ended_at = NULL WHERE id = ? AND kind='source'")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(RecordingStart {
        started_at,
        last_end_ms,
        resumed_after: started_at.and(ended_at),
    })
}

/// 定下时间轴 0 点（已经有了就不动），返回实际的 0 点。
pub async fn set_started_at(pool: &ConnectionPool, id: i64, at: i64) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "UPDATE stream_sessions SET started_at = COALESCE(started_at, ?) WHERE id = ? AND kind='source'
         RETURNING started_at",
    )
    .bind(at)
    .bind(id)
    .fetch_optional(pool)
    .await
    .map(|v| v.unwrap_or(at))
}

pub async fn close_session(pool: &ConnectionPool, id: i64, ended_at: i64) -> sqlx::Result<()> {
    sqlx::query("UPDATE stream_sessions SET ended_at = ? WHERE id = ? AND kind='source'")
        .bind(ended_at)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn session(pool: &ConnectionPool, id: i64) -> sqlx::Result<Option<SessionRow>> {
    sqlx::query_as::<_, (i64, String, Option<i64>, String, Option<i64>, Option<i64>)>(
        "SELECT id,kind,streamer_id,title,started_at,
         CASE WHEN kind='group' THEN (SELECT s.ended_at FROM session_group_members m
           JOIN stream_sessions s ON s.id=m.source_session_id WHERE m.group_session_id=stream_sessions.id
           ORDER BY m.ordinal DESC LIMIT 1) ELSE ended_at END
         FROM stream_sessions WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map(|row| {
        row.map(
            |(id, kind, streamer_id, title, started_at, ended_at)| SessionRow {
                id,
                kind,
                streamer_id,
                title,
                started_at,
                ended_at,
            },
        )
    })
}

/// 还没有 `ended_at` 的场次（正在录，或进程异常退出没来得及收尾），带上时间轴上最后一个
/// 分段的路径（没有分段为 `None`）。
pub async fn unended_sessions(pool: &ConnectionPool) -> sqlx::Result<Vec<(i64, Option<String>)>> {
    sqlx::query_as(
        "SELECT s.id, (SELECT g.path FROM segments g
                       WHERE g.session_id = s.id AND g.state IN ('recording', 'finished')
                       ORDER BY g.start_ms DESC, g.id DESC LIMIT 1)
         FROM stream_sessions s WHERE s.ended_at IS NULL AND s.kind='source'",
    )
    .fetch_all(pool)
    .await
}

/// 给还没有 `ended_at` 的场次补上：有分段的记为时间轴上最后一个分段的结束位置，没有的记为
/// 开播时间。返回补了几行。
pub async fn close_unended_sessions(pool: &ConnectionPool) -> sqlx::Result<u64> {
    let sql = format!(
        "UPDATE stream_sessions SET ended_at = COALESCE(
             started_at + (SELECT MAX(COALESCE(end_ms, start_ms)) FROM segments
                           WHERE session_id = stream_sessions.id),
             {DATE_MS}, 0)
         WHERE ended_at IS NULL AND kind='source'"
    );
    Ok(sqlx::query(&sql).execute(pool).await?.rows_affected())
}

pub async fn insert_segment(
    pool: &ConnectionPool,
    session_id: i64,
    path: &str,
    container: &str,
    start_ms: i64,
    gap_before_ms: i64,
) -> sqlx::Result<i64> {
    let id = sqlx::query_scalar(
        "INSERT INTO segments(session_id,path,container,state,start_ms,gap_before_ms)
         SELECT ?1,?2,?3,'recording',?4,?5 FROM stream_sessions WHERE id=?1 AND kind='source' RETURNING id",
    )
    .bind(session_id)
    .bind(path)
    .bind(container)
    .bind(start_ms)
    .bind(gap_before_ms)
    .fetch_one(pool)
    .await?;
    super::retention::refresh_pin_counts(pool, session_id).await?;
    Ok(id)
}

/// 分段收尾时写入的字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedSegment {
    pub path: String,
    pub state: SegmentState,
    pub end_ms: i64,
    pub bytes: Option<i64>,
    pub index_path: Option<String>,
    pub danmaku_path: Option<String>,
}

/// 关段写入。删除点可能赶在关段事件落库之前处理了这个分段（过滤删除与关段几乎同时发生），
/// 这时它已定下的 `pending_delete` / `deleted` 不被覆盖。
pub async fn finish_segment(
    pool: &ConnectionPool,
    id: i64,
    segment: &FinishedSegment,
) -> sqlx::Result<()> {
    let session_id: Option<i64> = sqlx::query_scalar(
        "UPDATE segments SET path = ?, end_ms = ?, bytes = ?, index_path = ?,
             state = CASE WHEN state IN ('pending_delete', 'deleted') THEN state ELSE ? END,
             danmaku_path = COALESCE(?, danmaku_path)
         WHERE id = ? RETURNING session_id",
    )
    .bind(&segment.path)
    .bind(segment.end_ms)
    .bind(segment.bytes)
    .bind(&segment.index_path)
    .bind(segment.state.as_str())
    .bind(&segment.danmaku_path)
    .bind(id)
    .fetch_optional(pool)
    .await?;
    if let Some(session_id) = session_id {
        super::retention::refresh_pin_counts(pool, session_id).await?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) async fn set_segment_state(
    pool: &ConnectionPool,
    id: i64,
    state: SegmentState,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE segments SET state = ? WHERE id = ?")
        .bind(state.as_str())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// 分段文件改了名（一主一备的主机补投时给中断留下的 `.part` 去掉后缀）。
pub async fn move_segment(
    pool: &ConnectionPool,
    id: i64,
    path: &str,
    index_path: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE segments SET path = ?, index_path = ? WHERE id = ?")
        .bind(path)
        .bind(index_path)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// 从没写出过数据的分段（文件没生成或是空的）直接删行。
pub async fn delete_segment(pool: &ConnectionPool, id: i64) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM segments WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// 场次一个分段都不剩时撤掉时间轴 0 点，返回是否撤掉了。
pub async fn clear_started_at_if_empty(pool: &ConnectionPool, id: i64) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE stream_sessions SET started_at = NULL
         WHERE id = ? AND NOT EXISTS (SELECT 1 FROM segments WHERE session_id = ?)",
    )
    .bind(id)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// 能回看、能剪的分段状态（SQL 片段）。等着被删的分段文件还在，也算。
pub(crate) const READABLE_STATES: &str = "('recording', 'finished', 'pending_delete')";

/// 场次列表里的一行（分段按可读的状态汇总，见 [`READABLE_STATES`]）。
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct SessionListRow {
    pub id: i64,
    pub kind: String,
    pub streamer_id: Option<i64>,
    pub streamer_name: String,
    pub title: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub retain_until: Option<i64>,
    pub segment_count: i64,
    pub poster_ms: Option<i64>,
    pub bytes: i64,
    /// 可读分段在时间轴上的最远位置（正在写的分段按开段位置算）。
    pub end_ms: i64,
}

fn session_list_select() -> String {
    format!(
        "SELECT s.id,s.kind,s.streamer_id,s.name AS streamer_name,s.title,
            s.started_at,CASE WHEN s.kind='group' THEN
             (SELECT tail.ended_at FROM session_group_members t JOIN stream_sessions tail ON tail.id=t.source_session_id
              WHERE t.group_session_id=s.id ORDER BY t.ordinal DESC LIMIT 1) ELSE s.ended_at END AS ended_at,s.retain_until,
            COUNT(g.id) AS segment_count,
            MIN(CASE WHEN g.end_ms > g.start_ms THEN COALESCE(m.offset_ms,0) + g.start_ms +
                CASE WHEN g.end_ms-g.start_ms > 1000 THEN 1000 ELSE 0 END END) AS poster_ms,
            COALESCE(SUM(g.bytes), 0) AS bytes,
            COALESCE(MAX(COALESCE(g.end_ms,g.start_ms)+COALESCE(m.offset_ms,0)),0) AS end_ms
         FROM stream_sessions s
         LEFT JOIN session_group_members m ON m.group_session_id=s.id
         LEFT JOIN segments g ON g.session_id=COALESCE(m.source_session_id,s.id) AND g.state IN {READABLE_STATES}"
    )
}

/// 只列有时间轴的场次：老版本留下的行、开播后还没写出分段的行都没有分段，不是切片工作台的场次。
const HAS_TIMELINE: &str = "s.started_at IS NOT NULL
     AND (s.kind='group' OR EXISTS (SELECT 1 FROM segments x WHERE x.session_id = s.id))";

/// 场次列表，新的在前；`streamer_id` 为 `None` 时不过滤。返回 `(这一页, 总数)`。
pub async fn list_sessions(
    pool: &ConnectionPool,
    streamer_id: Option<i64>,
    limit: i64,
    offset: i64,
) -> sqlx::Result<(Vec<SessionListRow>, i64)> {
    list_sessions_including_sources(pool, streamer_id, limit, offset, false).await
}

pub async fn list_sessions_including_sources(
    pool: &ConnectionPool,
    streamer_id: Option<i64>,
    limit: i64,
    offset: i64,
    include_sources: bool,
) -> sqlx::Result<(Vec<SessionListRow>, i64)> {
    search_sessions(pool, streamer_id, limit, offset, include_sources, "").await
}

pub async fn search_sessions(
    pool: &ConnectionPool,
    streamer_id: Option<i64>,
    limit: i64,
    offset: i64,
    include_sources: bool,
    search: &str,
) -> sqlx::Result<(Vec<SessionListRow>, i64)> {
    let visible = if include_sources {
        "1=1"
    } else {
        "NOT EXISTS(SELECT 1 FROM session_group_members members WHERE members.source_session_id=s.id)"
    };
    // Match before pagination. Group views also search the names and files of their sources.
    let matches = "(?2 = '' OR instr(lower(s.name || ' ' || s.title), lower(?2)) > 0
        OR EXISTS(SELECT 1 FROM stream_sessions source
          WHERE (source.id=s.id OR source.id IN
            (SELECT source_session_id FROM session_group_members WHERE group_session_id=s.id))
          AND (instr(lower(source.name || ' ' || source.title), lower(?2)) > 0
            OR EXISTS(SELECT 1 FROM segments file WHERE file.session_id=source.id
              AND instr(lower(file.path), lower(?2)) > 0))))";
    let total: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM stream_sessions s
         WHERE (?1 IS NULL OR s.streamer_id = ?1) AND {HAS_TIMELINE} AND {visible} AND {matches}"
    ))
    .bind(streamer_id)
    .bind(search)
    .fetch_one(pool)
    .await?;
    let sql = format!(
        "{} WHERE (?1 IS NULL OR s.streamer_id = ?1) AND {HAS_TIMELINE} AND {visible} AND {matches}
         GROUP BY s.id ORDER BY s.id DESC LIMIT ?3 OFFSET ?4",
        session_list_select()
    );
    let rows = sqlx::query_as(&sql)
        .bind(streamer_id)
        .bind(search)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok((rows, total))
}

/// Read confirmed segment destinations from existing upload history, never guess a historical P.
/// Both exact receipts and legacy filename/size matches are resolved for the whole page at once.
pub async fn playback_receipts(
    pool: &ConnectionPool,
    sources: &[i64],
) -> sqlx::Result<std::collections::HashMap<i64, (String, Option<i64>)>> {
    let rows = sqlx::query_as::<_, (i64, String, Option<i64>)>(
        "WITH tasks AS MATERIALIZED (
            SELECT t.id,t.source,t.state,t.snapshot,t.updated_at,t.snapshot->>'$.session_id' sid
            FROM upload_observation_tasks t WHERE t.snapshot->>'$.session_id' IN (SELECT value FROM json_each(?))
              AND (json_type(t.snapshot,'$.publications')='object' OR (t.source='automatic' AND t.state='succeeded' AND t.snapshot->>'$.bvid' IS NOT NULL))
         ), exact AS (
            SELECT s.id, p.value->>0 archive, p.value->>1 part,
                   row_number() OVER (PARTITION BY s.id ORDER BY t.updated_at DESC,t.id DESC) n
            FROM tasks t, json_each(t.snapshot,'$.publications') p JOIN segments s ON s.id=CAST(p.key AS INTEGER) AND s.session_id=t.sid
         ), legacy AS (
            SELECT min(s.id) id,t.snapshot->>'$.bvid' archive
            FROM tasks t, json_each(t.snapshot,'$.files') f JOIN segments s ON s.session_id=t.sid
              AND s.bytes=f.value->>'$.total_bytes'
              AND substr('/'||replace(s.path,char(92),'/'),-length(f.value->>'$.name')-1)='/'||(f.value->>'$.name')
            WHERE t.source='automatic' AND t.state='succeeded' AND f.value->>'$.state'='succeeded'
              AND json_type(t.snapshot,'$.publications') IS NULL AND t.snapshot->>'$.bvid' IS NOT NULL
            GROUP BY t.id,f.value->>'$.name',f.value->>'$.total_bytes' HAVING count(*)=1
         ) SELECT id,archive,part FROM exact WHERE n=1
           UNION ALL SELECT id,min(archive),NULL FROM legacy WHERE id NOT IN (SELECT id FROM exact)
           GROUP BY id HAVING count(DISTINCT archive)=1",
    ).bind(sqlx::types::Json(sources)).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|(id, archive, part)| (id, (archive, part)))
        .collect())
}

pub async fn session_summary(
    pool: &ConnectionPool,
    id: i64,
) -> sqlx::Result<Option<SessionListRow>> {
    let sql = format!(
        "{} WHERE s.id = ?1 AND {HAS_TIMELINE} GROUP BY s.id",
        session_list_select()
    );
    sqlx::query_as(&sql).bind(id).fetch_optional(pool).await
}

pub async fn segment(pool: &ConnectionPool, id: i64) -> sqlx::Result<Option<SegmentRow>> {
    let sql = format!("SELECT {SEGMENT_COLUMNS} FROM segments WHERE id = ?");
    sqlx::query(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .as_ref()
        .map(SegmentRow::from_row)
        .transpose()
}

/// 场次的全部分段，按时间轴排序。
pub async fn session_segments(
    pool: &ConnectionPool,
    session_id: i64,
) -> sqlx::Result<Vec<SegmentRow>> {
    let mut result = Vec::new();
    let mut previous_end: Option<i64> = None;
    for member in super::session_groups::timeline(pool, session_id).await? {
        let mut segments = source_segments(pool, member.source_session_id).await?;
        for (i, segment) in segments.iter_mut().enumerate() {
            segment.start_ms += member.offset_ms;
            segment.end_ms = segment.end_ms.map(|t| t + member.offset_ms);
            if i == 0
                && member.source_session_id != session_id
                && let Some(end) = previous_end
            {
                segment.gap_before_ms = (segment.start_ms - end).max(0);
            }
        }
        previous_end = segments.last().map(|s| s.end_ms.unwrap_or(s.start_ms));
        result.extend(segments);
    }
    result.sort_by_key(|s| (s.start_ms, s.id));
    Ok(result)
}

pub async fn timeline_segment(
    pool: &ConnectionPool,
    session_id: i64,
    id: i64,
) -> sqlx::Result<Option<SegmentRow>> {
    let Some(mut row) = segment(pool, id).await? else {
        return Ok(None);
    };
    let Some(offset) = super::session_groups::view_offset(pool, session_id, row.session_id).await?
    else {
        return Ok(None);
    };
    row.start_ms += offset;
    row.end_ms = row.end_ms.map(|t| t + offset);
    Ok(Some(row))
}

pub async fn source_segments(
    pool: &ConnectionPool,
    session_id: i64,
) -> sqlx::Result<Vec<SegmentRow>> {
    let sql = format!(
        "SELECT {SEGMENT_COLUMNS} FROM segments WHERE session_id = ? ORDER BY start_ms, id"
    );
    sqlx::query(&sql)
        .bind(session_id)
        .fetch_all(pool)
        .await?
        .iter()
        .map(SegmentRow::from_row)
        .collect()
}

pub async fn segments_in_state(
    pool: &ConnectionPool,
    state: SegmentState,
) -> sqlx::Result<Vec<SegmentRow>> {
    let sql = format!("SELECT {SEGMENT_COLUMNS} FROM segments WHERE state = ? ORDER BY id");
    sqlx::query(&sql)
        .bind(state.as_str())
        .fetch_all(pool)
        .await?
        .iter()
        .map(SegmentRow::from_row)
        .collect()
}

/// 能按场次回看的一个分段文件（`/v1/videos` 用它把工作目录里的文件对回场次）。
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct SegmentFile {
    pub session_id: i64,
    pub path: String,
    pub start_ms: i64,
}

/// 能回看的分段文件：状态可读、封装是回看流支持的 FLV / TS，场次有时间轴。
pub async fn replayable_segment_files(pool: &ConnectionPool) -> sqlx::Result<Vec<SegmentFile>> {
    sqlx::query_as(&format!(
        "SELECT g.session_id, g.path, g.start_ms FROM segments g
         JOIN stream_sessions s ON s.id = g.session_id
         WHERE g.state IN {READABLE_STATES}
           AND g.container IN ('flv', 'ts') AND s.started_at IS NOT NULL
         ORDER BY g.id"
    ))
    .fetch_all(pool)
    .await
}

/// 按文件名索引录像目录的直接子项；历史相对路径以进程工作目录为基准。
pub fn segment_files_in_dir(
    files: Vec<SegmentFile>,
    dir: Option<&Path>,
) -> std::collections::HashMap<String, SegmentFile> {
    let mut by_name = std::collections::HashMap::new();
    for file in files {
        let path = Path::new(&file.path);
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let parent = path.parent().unwrap_or(Path::new(""));
        let base = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let here =
            dir.is_some_and(|dir| std::path::absolute(base).is_ok_and(|parent| parent == dir));
        if here {
            by_name.insert(name.to_string(), file);
        }
    }
    by_name
}

/// 有时间轴（能在回看页打开）的场次 id。
pub async fn sessions_with_timeline(
    pool: &ConnectionPool,
) -> sqlx::Result<std::collections::HashSet<i64>> {
    let ids: Vec<i64> = sqlx::query_scalar(&format!(
        "SELECT s.id FROM stream_sessions s WHERE {HAS_TIMELINE}"
    ))
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().collect())
}
