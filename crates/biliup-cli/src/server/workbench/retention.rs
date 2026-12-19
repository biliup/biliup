//! 分段文件的生命周期：被引用就推迟删除、定时清理、磁盘水位兜底。
//!
//! - 删除点（后处理 `rm`、过滤删除小文件）都经过 [`remove`]：分段被引用
//!   （`pin_count > 0`）、所属场次在 `retain_until` 之前，或调用方要求再保留一段时间（「投稿后保留
//!   录像」）时，不立即删，把分段标成 `pending_delete`，文件原样留在盘上；
//! - [`spawn_sweeper`] 每分钟删掉到期且没人引用的 `pending_delete` 分段，并在录像所在磁盘的可用空间
//!   低于 `min_free_space` 时，按「没被引用的最旧 → 被引用的最旧」删已录完的分段；
//! - [`pin`] / [`unpin`]：给标记、切片等按场次时间区间登记引用，换算成分段的 `pin_count`；
//! - [`moved`]：后处理 `mv` 之后，关键帧索引跟着搬，分段的路径跟着改。
//!
//! 不在 `segments` 里的文件（工作台不支持的容器、升级前录的旧文件）一律按原来的方式立即删，
//! 清理任务和水位兜底也只处理有 `segments` 记录的文件。

use super::recorder::now_ms;
use super::{index, segment_path};
use crate::server::config::Config;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use sqlx::{Executor, Sqlite, SqliteConnection};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tracing::{debug, info, warn};

/// 清理任务的间隔。
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

const HOUR_MS: i64 = 3_600_000;

/// Serialize cleanup's file operations with creation of media references and
/// retention changes. Pins cannot protect files selected by an earlier query.
pub(crate) static MEDIA_LIFECYCLE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Persist native processing inputs in the same transaction as the segment's
/// new path. Flatten earlier processing results so retries and multi-step
/// chains keep their original inputs without changing user hook arguments.
pub(crate) async fn record_processed_sources(
    conn: &mut SqliteConnection,
    output: &Path,
    sources: &[PathBuf],
) -> sqlx::Result<()> {
    let output = path_string(output);
    for source in sources {
        // Masking has its own immediate disposal of quarantined raw footage.
        if crate::server::common::processing::masking::is_unmasked(source) {
            continue;
        }
        let source = path_string(source);
        if source == output {
            continue;
        }
        sqlx::query(
            "INSERT OR IGNORE INTO processed_video_sources(output_path, source_path)
             SELECT ?1, source_path FROM processed_video_sources
             WHERE output_path = ?2 AND source_path != ?1",
        )
        .bind(&output)
        .bind(&source)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT OR IGNORE INTO processed_video_sources(output_path, source_path) VALUES (?, ?)",
        )
        .bind(&output)
        .bind(&source)
        .execute(&mut *conn)
        .await?;
        sqlx::query("DELETE FROM processed_video_sources WHERE output_path = ?")
            .bind(&source)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Called only after the output passes retention/reference checks. Missing
/// inputs are harmless (e.g. an interrupted previous cleanup); other failures
/// preserve the ownership records so cleanup can be retried.
async fn remove_processed_sources(pool: &ConnectionPool, output: &Path) -> io::Result<()> {
    let output = path_string(output);
    let sources: Vec<String> = sqlx::query_scalar(
        "SELECT source_path FROM processed_video_sources WHERE output_path = ? ORDER BY source_path",
    )
    .bind(&output)
    .fetch_all(pool)
    .await
    .map_err(io::Error::other)?;
    for source in sources {
        let shared: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM processed_video_sources WHERE source_path = ?1 AND output_path != ?2)
                OR EXISTS(SELECT 1 FROM editor_sources r JOIN segments g ON g.id=r.segment_id WHERE g.path=?1)",
        )
        .bind(&source).bind(&output).fetch_one(pool).await.map_err(io::Error::other)?;
        if shared {
            continue;
        }
        info!(path = %source, "清理分段处理的原片或中间文件");
        match tokio::fs::remove_file(&source).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        remove_index(Path::new(&source));
    }
    sqlx::query("DELETE FROM processed_video_sources WHERE output_path = ?")
        .bind(&output)
        .execute(pool)
        .await
        .map_err(io::Error::other)?;
    Ok(())
}

/// 删除点要用到的上下文：数据库，以及删之前还要保留多久。
#[derive(Debug, Clone)]
pub struct Retention {
    pub pool: ConnectionPool,
    /// 大于 0 时分段一律先标 `pending_delete`，到期后由清理任务删除（「投稿后保留录像」）。
    pub keep_for_ms: i64,
}

impl Retention {
    /// 过滤删除之类不算「投稿后」的删除点：只看引用与场次保留期。
    pub fn without_delay(pool: ConnectionPool) -> Self {
        Self {
            pool,
            keep_for_ms: 0,
        }
    }

    /// 按配置里的 `retention_hours` 保留。
    pub fn after_upload(pool: ConnectionPool, config: &Config) -> Self {
        Self {
            pool,
            keep_for_ms: hours_to_ms(config.retention_hours),
        }
    }
}

fn hours_to_ms(hours: u64) -> i64 {
    i64::try_from(hours)
        .unwrap_or(i64::MAX)
        .saturating_mul(HOUR_MS)
}

/// [`remove`] 对每个路径的处理结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposal {
    /// 分段文件已删，行标 `deleted`。
    Deleted,
    /// 留在盘上等清理任务：分段行标 `pending_delete`，或是这样一个分段的弹幕文件。
    Deferred,
    /// 不是工作台记录的分段，按原来的方式删了。
    Untracked,
}

#[derive(Debug, sqlx::FromRow)]
struct Tracked {
    id: i64,
    danmaku_path: Option<String>,
    pin_count: i64,
    rendering: bool,
    editing: bool,
    active_job: bool,
    retain_until: Option<i64>,
}

async fn tracked(pool: &ConnectionPool, path: &Path) -> sqlx::Result<Option<Tracked>> {
    sqlx::query_as(
        "SELECT g.id, g.danmaku_path, g.pin_count,
                MAX(COALESCE(s.retain_until, 0), COALESCE((
                    SELECT MAX(gs.retain_until)
                    FROM session_group_members gm JOIN stream_sessions gs ON gs.id = gm.group_session_id
                    WHERE gm.source_session_id = s.id), 0)) AS retain_until,
                EXISTS (SELECT 1 FROM render_sources r JOIN render_jobs j ON j.id = r.job_id
                        WHERE r.segment_id = g.id AND j.state IN ('queued','running')) AS rendering,
                EXISTS (SELECT 1 FROM editor_sources r JOIN segments e ON e.id=r.segment_id
                        WHERE e.path=g.path) AS editing,
                (EXISTS (
                    SELECT 1 FROM clips c
                    WHERE c.state = 'exporting'
                      AND (c.session_id = g.session_id
                           OR EXISTS (
                               SELECT 1 FROM session_group_members gm
                               WHERE gm.group_session_id = c.session_id
                                 AND gm.source_session_id = g.session_id)))
                 OR EXISTS (
                    SELECT 1 FROM auto_clip_jobs a
                    WHERE a.state IN ('queued', 'running')
                      AND (a.session_id = g.session_id
                           OR EXISTS (
                               SELECT 1 FROM session_group_members gm
                               WHERE gm.group_session_id = a.session_id
                                 AND gm.source_session_id = g.session_id)))) AS active_job
         FROM segments g JOIN stream_sessions s ON s.id = g.session_id
         WHERE g.path = ? AND g.state IN ('recording', 'finished', 'missing', 'pending_delete')
         ORDER BY g.id DESC LIMIT 1",
    )
    .bind(path_string(path))
    .fetch_optional(pool)
    .await
}

/// 删除点：删掉 `paths`（视频与弹幕文件混在一起，与后处理拿到的列表相同）。
///
/// 工作台记录的分段在被引用、场次保留期内或 `keep_for_ms > 0` 时推迟删除，同一批里它的弹幕文件
/// 跟着留下；其余的立即删，分段行标 `deleted`，关键帧索引一起删。数据库出错时停止删除，避免
/// 无法确认引用或保留期时丢失源录像。
/// Windows 共享锁只推迟对应分段；处理完其他分段仍向调用方报告错误。
pub async fn remove(retention: &Retention, paths: &[&Path]) -> io::Result<Vec<Disposal>> {
    let _lifecycle = MEDIA_LIFECYCLE.write().await;
    let now = now_ms();
    let mut outcome: Vec<Option<Disposal>> = vec![None; paths.len()];
    let mut kept_danmaku: Vec<PathBuf> = Vec::new();
    let mut locked_error = None;
    for (i, path) in paths.iter().enumerate() {
        let segment = tracked(&retention.pool, path).await.map_err(|e| {
            warn!(path = %path.display(), error = %e, "查询分段记录失败，保留文件并停止删除");
            io::Error::other(e)
        })?;
        let Some(segment) = segment else {
            continue;
        };
        let referenced = segment.rendering
            || segment.editing
            || segment.active_job
            || segment.pin_count > 0
            || segment.retain_until.is_some_and(|t| t > now);
        if referenced || retention.keep_for_ms > 0 {
            let danmaku = danmaku_in_batch(path, segment.danmaku_path.as_deref(), paths);
            defer(
                &retention.pool,
                segment.id,
                retention.keep_for_ms,
                now,
                danmaku.as_deref(),
            )
            .await
            .map_err(|e| {
                warn!(path = %path.display(), error = %e, "标记推迟删除失败，保留文件并停止删除");
                io::Error::other(e)
            })?;
            info!(
                path = %path.display(),
                referenced,
                keep_hours = retention.keep_for_ms / HOUR_MS,
                "分段被引用或在保留期内，暂不删除，到期后由清理任务删除"
            );
            outcome[i] = Some(Disposal::Deferred);
            kept_danmaku.extend(danmaku);
            continue;
        }
        if let Err(error) = async {
            remove_processed_sources(&retention.pool, path).await?;
            delete_video(path).await
        }
        .await
        {
            // A locked source must not leave a successful upload permanently
            // uncollected. Retry the whole group through the normal sweeper.
            let danmaku = danmaku_in_batch(path, segment.danmaku_path.as_deref(), paths);
            defer(&retention.pool, segment.id, 0, now, danmaku.as_deref())
                .await
                .map_err(io::Error::other)?;
            // ERROR_SHARING_VIOLATION / ERROR_LOCK_VIOLATION. Only this file is busy;
            // don't strand the remainder of a successfully submitted batch.
            if cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)) {
                warn!(?path, %error, "分段被占用，已排队重试删除，继续处理其他分段");
                locked_error.get_or_insert(error);
                outcome[i] = Some(Disposal::Deferred);
                kept_danmaku.extend(danmaku);
                continue;
            }
            return Err(error);
        }
        if let Err(e) = set_deleted(&retention.pool, segment.id).await {
            warn!(path = %path.display(), error = %e, "分段已删除，但更新分段状态失败");
        }
        outcome[i] = Some(Disposal::Deleted);
    }
    for (i, path) in paths.iter().enumerate() {
        if outcome[i].is_some() {
            continue;
        }
        if kept_danmaku.iter().any(|kept| kept == path) {
            outcome[i] = Some(Disposal::Deferred);
            continue;
        }
        remove_processed_sources(&retention.pool, path).await?;
        delete_video(path).await?;
        outcome[i] = Some(Disposal::Untracked);
    }
    if let Some(error) = locked_error {
        return Err(error);
    }
    Ok(outcome.into_iter().flatten().collect())
}

/// 同一批里属于这个分段的弹幕文件：分段记下的弹幕路径，或同名 `.xml`。
fn danmaku_in_batch(video: &Path, recorded: Option<&str>, paths: &[&Path]) -> Option<PathBuf> {
    let sibling = video.with_extension("xml");
    paths
        .iter()
        .find(|p| {
            **p != video
                && (recorded.is_some_and(|r| segment_path(Path::new(r)) == segment_path(p))
                    || **p == sibling)
        })
        .map(|p| p.to_path_buf())
}

async fn defer(
    pool: &ConnectionPool,
    id: i64,
    keep_for_ms: i64,
    now: i64,
    danmaku: Option<&Path>,
) -> sqlx::Result<()> {
    let delete_after = (keep_for_ms > 0).then(|| now.saturating_add(keep_for_ms));
    sqlx::query(
        "UPDATE segments SET state = 'pending_delete',
             delete_after = CASE WHEN ?1 IS NULL THEN delete_after
                                 ELSE MAX(COALESCE(delete_after, 0), ?1) END,
             danmaku_path = COALESCE(danmaku_path, ?2)
         WHERE id = ?3",
    )
    .bind(delete_after)
    .bind(danmaku.map(path_string))
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn set_deleted(pool: &ConnectionPool, id: i64) -> sqlx::Result<()> {
    set_state(pool, id, "deleted").await
}

async fn set_state(pool: &ConnectionPool, id: i64, state: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE segments SET state = ? WHERE id = ?")
        .bind(state)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// 删视频（或弹幕）文件并删掉它的关键帧索引缓存。
async fn delete_video(path: &Path) -> io::Result<()> {
    info!("删除 - Removing: {}", path.display());
    tokio::fs::remove_file(path).await?;
    remove_index(path);
    Ok(())
}

/// 删 `video` 的关键帧索引缓存。索引任务还在边写边建时不删：它关段时还会再存一次，删了会留下
/// 孤儿缓存；这种分段由录制器在索引任务处理完之后删（过滤删除的分段关段时带 `discard`）。
fn remove_index(video: &Path) {
    if !index::live::is_live(video) {
        index::remove(video);
    }
}

/// 后处理 `mv` 把 `from` 搬到了 `to`：关键帧索引换成新路径对应的缓存（搬不过去就删掉，用到时重建）；
/// 给了数据库时，分段的 `path` / `index_path`，或记着这个弹幕文件的分段的 `danmaku_path` 跟着改。
pub async fn moved(pool: Option<&ConnectionPool>, from: &Path, to: &Path) {
    // 后处理只在录制任务结束后执行，这时不该还有索引任务在写；万一有，不去抢它的缓存
    let index_moved = !index::live::is_live(from)
        && match index::rename(from, to) {
            Ok(moved) => moved,
            Err(e) => {
                debug!(error = %e, "关键帧索引没能跟着搬，删掉，用到时重建");
                index::remove(from);
                false
            }
        };
    let Some(pool) = pool else {
        return;
    };
    let to_index = index::index_path(to);
    if let Err(e) = update_moved(pool, from, to, index_moved.then_some(&to_index)).await {
        warn!(from = %from.display(), to = %to.display(), error = %e, "文件已移动，但更新分段路径失败");
    }
}

async fn update_moved(
    pool: &ConnectionPool,
    from: &Path,
    to: &Path,
    index: Option<&PathBuf>,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE segments SET path = ?, index_path = ? WHERE path = ? AND state != 'deleted'",
    )
    .bind(path_string(to))
    .bind(index.map(|p| path_string(p)))
    .bind(path_string(from))
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE segments SET danmaku_path = ? WHERE danmaku_path = ?")
        .bind(path_string(to))
        .bind(path_string(from))
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE processed_video_sources SET output_path = ? WHERE output_path = ?")
        .bind(path_string(to))
        .bind(path_string(from))
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE processed_video_sources SET source_path = ? WHERE source_path = ?")
        .bind(path_string(to))
        .bind(path_string(from))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

// ===== 引用 =====

/// 以 `owner`（如 `marker:12`、`clip:5`）的名义引用场次时间 `[from_ms, to_ms]`。
///
/// 同一个 `owner` 再次调用是改区间，不会重复计数；区间可以伸进仍在录的尾部，之后写出来的分段同样
/// 算被引用。与区间重叠的分段 `pin_count` 加一，被引用的分段在删除点推迟删除，水位兜底时也排在最后。
/// 可以传事务（`&mut *tx`），与调用方自己的写入一起提交。
pub async fn pin(
    conn: &mut SqliteConnection,
    owner: &str,
    session_id: i64,
    from_ms: i64,
    to_ms: i64,
) -> sqlx::Result<()> {
    let (from_ms, to_ms) = (from_ms.min(to_ms), from_ms.max(to_ms));
    let previous: Option<i64> =
        sqlx::query_scalar("SELECT session_id FROM segment_pins WHERE owner = ?")
            .bind(owner)
            .fetch_optional(&mut *conn)
            .await?;
    sqlx::query(
        "INSERT INTO segment_pins (owner, session_id, from_ms, to_ms) VALUES (?, ?, ?, ?)
         ON CONFLICT (owner) DO UPDATE SET
             session_id = excluded.session_id, from_ms = excluded.from_ms, to_ms = excluded.to_ms",
    )
    .bind(owner)
    .bind(session_id)
    .bind(from_ms)
    .bind(to_ms)
    .execute(&mut *conn)
    .await?;
    if let Some(previous) = previous.filter(|p| *p != session_id) {
        refresh_pin_counts(&mut *conn, previous).await?;
    }
    refresh_pin_counts(&mut *conn, session_id).await
}

/// 撤销 `owner` 的引用，返回之前是否有。引用全部释放的 `pending_delete` 分段由下一轮清理任务删除。
pub async fn unpin(conn: &mut SqliteConnection, owner: &str) -> sqlx::Result<bool> {
    let session: Option<i64> =
        sqlx::query_scalar("DELETE FROM segment_pins WHERE owner = ? RETURNING session_id")
            .bind(owner)
            .fetch_optional(&mut *conn)
            .await?;
    match session {
        Some(session_id) => {
            refresh_pin_counts(&mut *conn, session_id).await?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// 重算来源场次的引用，或合并场次所有成员的引用。合并场次区间保留在合并坐标中，
/// 与来源分段比较时才应用成员偏移。仍在录的分段（`end_ms` 为空）算到无穷远。
pub(crate) async fn refresh_pin_counts<'e, E>(executor: E, session_id: i64) -> sqlx::Result<()>
where
    E: Executor<'e, Database = Sqlite>,
{
    sqlx::query(
        "UPDATE segments SET pin_count = (
             SELECT COUNT(*) FROM segment_pins p
             WHERE (p.session_id = segments.session_id
               AND p.to_ms >= segments.start_ms
               AND (segments.end_ms IS NULL OR p.from_ms < segments.end_ms))
                OR EXISTS (
                    SELECT 1 FROM session_group_members gm
                    WHERE gm.group_session_id = p.session_id
                      AND gm.source_session_id = segments.session_id
                      AND p.to_ms >= segments.start_ms + gm.offset_ms
                      AND (segments.end_ms IS NULL OR p.from_ms < segments.end_ms + gm.offset_ms)))
         WHERE session_id = ?1 OR session_id IN (
             SELECT source_session_id FROM session_group_members WHERE group_session_id = ?1)",
    )
    .bind(session_id)
    .execute(executor)
    .await?;
    Ok(())
}

/// 「保留这场」：`retain_until`（Unix 毫秒）之前，这一场的分段在删除点一律推迟删除；`None` 取消。
/// 场次不存在返回 `false`。
pub async fn set_session_retention(
    pool: &ConnectionPool,
    session_id: i64,
    retain_until: Option<i64>,
) -> sqlx::Result<bool> {
    let _lifecycle = MEDIA_LIFECYCLE.read().await;
    let done = sqlx::query("UPDATE stream_sessions SET retain_until = ? WHERE id = ?")
        .bind(retain_until)
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}

// ===== 清理任务 =====

#[derive(Debug, sqlx::FromRow)]
struct Doomed {
    id: i64,
    path: String,
    index_path: Option<String>,
    danmaku_path: Option<String>,
}

/// 删一个分段的文件：视频、关键帧索引、弹幕。视频本来就不在了也算删掉；其它错误（Windows 上
/// 文件正被读取等）返回错误，留到下一轮。
async fn delete_segment_files(pool: &ConnectionPool, segment: &Doomed) -> io::Result<()> {
    let video = Path::new(&segment.path);
    remove_processed_sources(pool, video).await?;
    match std::fs::remove_file(video) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    remove_index(video);
    if let Some(index_path) = &segment.index_path
        && Path::new(index_path) != index::index_path(video)
    {
        let _ = std::fs::remove_file(index_path);
    }
    if let Some(danmaku) = &segment.danmaku_path {
        let _ = std::fs::remove_file(danmaku);
    }
    Ok(())
}

/// 删掉到期（`delete_after` 已过）、没有引用、场次也不在保留期内的 `pending_delete` 分段，
/// 返回删了几个。
pub async fn sweep_pending(pool: &ConnectionPool, now: i64) -> sqlx::Result<usize> {
    let _lifecycle = MEDIA_LIFECYCLE.write().await;
    let due: Vec<Doomed> = sqlx::query_as(
        "SELECT g.id, g.path, g.index_path, g.danmaku_path
         FROM segments g JOIN stream_sessions s ON s.id = g.session_id
         WHERE g.state = 'pending_delete' AND g.pin_count = 0
           AND NOT EXISTS (SELECT 1 FROM editor_sources r JOIN segments e ON e.id=r.segment_id WHERE e.path=g.path)
           AND NOT EXISTS (SELECT 1 FROM render_sources r JOIN render_jobs j ON j.id = r.job_id
                           WHERE r.segment_id = g.id AND j.state IN ('queued','running'))
           AND NOT EXISTS (
               SELECT 1 FROM clips c
               WHERE c.state = 'exporting'
                 AND (c.session_id = g.session_id
                      OR EXISTS (
                          SELECT 1 FROM session_group_members gm
                          WHERE gm.group_session_id = c.session_id
                            AND gm.source_session_id = g.session_id)))
           AND NOT EXISTS (
               SELECT 1 FROM auto_clip_jobs a
               WHERE a.state IN ('queued', 'running')
                 AND (a.session_id = g.session_id
                      OR EXISTS (
                          SELECT 1 FROM session_group_members gm
                          WHERE gm.group_session_id = a.session_id
                            AND gm.source_session_id = g.session_id)))
           AND (g.delete_after IS NULL OR g.delete_after <= ?1)
           AND (s.retain_until IS NULL OR s.retain_until <= ?1)
           AND NOT EXISTS (
               SELECT 1 FROM session_group_members gm JOIN stream_sessions gs ON gs.id = gm.group_session_id
               WHERE gm.source_session_id = s.id AND gs.retain_until > ?1)
         ORDER BY g.id",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    let mut deleted = 0;
    for segment in &due {
        if index::live::is_live(Path::new(&segment.path)) {
            continue;
        }
        match delete_segment_files(pool, segment).await {
            Ok(()) => {
                set_deleted(pool, segment.id).await?;
                info!(path = segment.path, "保留期已过且没有引用，已删除分段");
                deleted += 1;
            }
            Err(e) => warn!(path = segment.path, error = %e, "删除到期分段失败，下一轮再试"),
        }
    }
    Ok(deleted)
}

#[derive(Debug, sqlx::FromRow)]
struct Candidate {
    id: i64,
    path: String,
    index_path: Option<String>,
    danmaku_path: Option<String>,
    referenced: bool,
}

/// 磁盘水位兜底：分段所在磁盘的可用空间低于 `min_free` 字节时，按「没被引用的最旧 → 被引用的
/// 最旧」删已录完（`finished` / `pending_delete`）的分段，直到可用空间回到阈值以上。正在录的分段、
/// 索引任务还没处理完的分段不删；不同磁盘各自判断。`available` 返回某个目录所在磁盘的可用字节数。返回删了几个。
pub async fn enforce_free_space<F>(
    pool: &ConnectionPool,
    min_free: u64,
    now: i64,
    mut available: F,
) -> sqlx::Result<usize>
where
    F: FnMut(&Path) -> io::Result<u64>,
{
    let _lifecycle = MEDIA_LIFECYCLE.write().await;
    let candidates: Vec<Candidate> = sqlx::query_as(
        "SELECT g.id, g.path, g.index_path, g.danmaku_path,
                (g.pin_count > 0 OR COALESCE(s.retain_until, 0) > ?1
                 OR EXISTS (
                     SELECT 1 FROM session_group_members gm JOIN stream_sessions gs ON gs.id = gm.group_session_id
                     WHERE gm.source_session_id = s.id AND gs.retain_until > ?1)) AS referenced
         FROM segments g JOIN stream_sessions s ON s.id = g.session_id
         WHERE g.state IN ('finished', 'pending_delete')
           AND NOT EXISTS (SELECT 1 FROM editor_sources r JOIN segments e ON e.id=r.segment_id WHERE e.path=g.path)
           AND NOT EXISTS (SELECT 1 FROM render_sources r JOIN render_jobs j ON j.id = r.job_id
                           WHERE r.segment_id = g.id AND j.state IN ('queued','running'))
           AND NOT EXISTS (
               SELECT 1 FROM clips c
               WHERE c.state = 'exporting'
                 AND (c.session_id = g.session_id
                      OR EXISTS (
                          SELECT 1 FROM session_group_members gm
                          WHERE gm.group_session_id = c.session_id
                            AND gm.source_session_id = g.session_id)))
           AND NOT EXISTS (
               SELECT 1 FROM auto_clip_jobs a
               WHERE a.state IN ('queued', 'running')
                 AND (a.session_id = g.session_id
                      OR EXISTS (
                          SELECT 1 FROM session_group_members gm
                          WHERE gm.group_session_id = a.session_id
                            AND gm.source_session_id = g.session_id)))
         ORDER BY referenced, COALESCE(s.started_at, 0) + g.start_ms, g.id",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    // 同一轮里只有删了文件才会多出空间，其间按目录缓存查询结果
    let mut free: HashMap<PathBuf, u64> = HashMap::new();
    evict_editor_storage_for_low_disk(pool, &candidates, min_free, now, &mut free, &mut available)
        .await?;
    let mut deleted = 0;
    for candidate in &candidates {
        let video = Path::new(&candidate.path);
        if index::live::is_live(video) {
            continue;
        }
        let dir = match video.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let space = match free.get(&dir) {
            Some(space) => *space,
            None => match available(&dir) {
                Ok(space) => *free.entry(dir.clone()).or_insert(space),
                Err(e) => {
                    debug!(dir = %dir.display(), error = %e, "查询磁盘可用空间失败，跳过");
                    continue;
                }
            },
        };
        if space >= min_free {
            continue;
        }
        if std::fs::metadata(video).is_err() {
            set_state(pool, candidate.id, "missing").await?;
            continue;
        }
        let doomed = Doomed {
            id: candidate.id,
            path: candidate.path.clone(),
            index_path: candidate.index_path.clone(),
            danmaku_path: candidate.danmaku_path.clone(),
        };
        match delete_segment_files(pool, &doomed).await {
            Ok(()) => {
                set_deleted(pool, candidate.id).await?;
                warn!(
                    path = candidate.path,
                    referenced = candidate.referenced,
                    available_mib = space / 1024 / 1024,
                    min_free_mib = min_free / 1024 / 1024,
                    "磁盘可用空间低于阈值，已删除最旧的分段"
                );
                deleted += 1;
                free.clear();
            }
            Err(e) => warn!(path = candidate.path, error = %e, "磁盘水位兜底删除分段失败"),
        }
    }
    Ok(deleted)
}

/// 目录所在磁盘对当前用户可用的字节数。
#[cfg(unix)]
pub fn available_space(dir: &Path) -> io::Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(dir.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c_path 是以 NUL 结尾的路径，stat 是足够大的输出缓冲
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)]
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

/// 目录所在磁盘对当前用户可用的字节数。
#[cfg(windows)]
pub fn available_space(dir: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            free_to_caller: *mut u64,
            total: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free_to_caller = 0u64;
    // SAFETY: wide 以 NUL 结尾；不需要的输出参数传空指针是 API 允许的
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_to_caller,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(free_to_caller)
}

#[cfg(not(any(unix, windows)))]
pub fn available_space(_dir: &Path) -> io::Result<u64> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// 跑一轮：先清理编辑器孤儿缓存/无主导入资产与到期的 `pending_delete`，再按 `min_free_space` 做水位兜底。
pub async fn sweep_once(pool: &ConnectionPool, min_free_space: Option<u64>) -> sqlx::Result<()> {
    let now = now_ms();
    sweep_editor_storage(pool, now).await?;
    sweep_pending(pool, now).await?;
    if let Some(min_free) = min_free_space.filter(|v| *v > 0) {
        enforce_free_space(pool, min_free, now, available_space).await?;
    }
    Ok(())
}

/// 启动每分钟一次的清理任务。返回的句柄 drop 时任务停止。
pub fn spawn_sweeper(pool: ConnectionPool, config: Arc<RwLock<Config>>) -> SweeperGuard {
    let task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            crate::server::auto_clip::cleanup::sweep(&pool, now_ms()).await;
            let min_free_space = config.read().unwrap().min_free_space;
            if let Err(e) = sweep_once(&pool, min_free_space).await {
                warn!(error = %e, "分段清理任务出错，下一分钟再试");
            }
        }
    });
    SweeperGuard(task)
}

/// [`spawn_sweeper`] 的句柄，drop 时停掉清理任务。
pub struct SweeperGuard(tokio::task::JoinHandle<()>);

impl Drop for SweeperGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn path_string(path: &Path) -> String {
    segment_path(path).to_string_lossy().into_owned()
}

pub const EDITOR_CACHE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const EDITOR_CACHE_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const ORPHAN_CACHE_GRACE_MS: i64 = 10 * 60 * 1000;
pub const ORPHAN_ASSET_GRACE_MS: i64 = 30 * 60 * 1000;
const INFLIGHT_CACHE_GRACE_MS: i64 = 60 * 1000;

fn file_mtime_ms(meta: &std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
}

async fn discover_render_roots(
    pool: &ConnectionPool,
    extra_dirs: &[PathBuf],
) -> sqlx::Result<Vec<PathBuf>> {
    let mut roots: Vec<PathBuf> =
        vec![PathBuf::from(crate::server::common::processing::OUTPUT_DIR)];
    for dir in extra_dirs {
        roots.push(dir.join(crate::server::common::processing::OUTPUT_DIR));
    }
    let asset_paths: Vec<String> = sqlx::query_scalar("SELECT path FROM editor_assets")
        .fetch_all(pool)
        .await?;
    for raw in asset_paths {
        if let Some(assets_dir) = Path::new(&raw).parent()
            && assets_dir.file_name().is_some_and(|n| n == "editor-assets")
            && let Some(render_root) = assets_dir.parent()
        {
            roots.push(render_root.to_path_buf());
        }
    }
    let mut deduped = Vec::new();
    for root in roots {
        let key = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if !deduped.iter().any(|(_, existing_key)| *existing_key == key) {
            deduped.push((root, key));
        }
    }
    Ok(deduped.into_iter().map(|(root, _)| root).collect())
}

async fn asset_is_referenced(
    conn: &mut sqlx::SqliteConnection,
    asset_id: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT (
            EXISTS (SELECT 1 FROM editor_sound_files sf WHERE sf.asset_id = ?1)
            OR EXISTS (
                SELECT 1 FROM editor_recent_media rm
                WHERE rm.id = 'file-' || ?1
                   OR (json_valid(rm.source_json) AND json_extract(rm.source_json, '$.assetId') = ?1)
            )
            OR EXISTS (
                SELECT 1 FROM editor_projects p, json_each(p.document_json, '$.sources') s
                WHERE json_valid(p.document_json) AND json_extract(s.value, '$.assetId') = ?1
            )
            OR EXISTS (
                SELECT 1 FROM editor_revisions r, json_each(r.document_json, '$.sources') s
                WHERE json_valid(r.document_json) AND json_extract(s.value, '$.assetId') = ?1
            )
            OR EXISTS (
                SELECT 1 FROM editor_exports e, json_each(e.document_json, '$.sources') s
                WHERE e.phase <> 'cancelled'
                  AND json_valid(e.document_json)
                  AND json_extract(s.value, '$.assetId') = ?1
            )
            OR EXISTS (
                SELECT 1 FROM editor_generation_jobs gj
                WHERE gj.phase IN ('running', 'importing', 'done')
                  AND gj.result_json IS NOT NULL
                  AND json_valid(gj.result_json)
                  AND json_extract(gj.result_json, '$.source.assetId') = ?1
            )
            OR EXISTS (
                SELECT 1 FROM editor_downloads d
                WHERE d.phase IN ('queued', 'running', 'ready', 'done')
                  AND d.result_json IS NOT NULL
                  AND json_valid(d.result_json)
                  AND json_extract(d.result_json, '$.source.assetId') = ?1
            )
            OR EXISTS (
                SELECT 1 FROM editor_analysis_restores ar
                WHERE json_valid(ar.previous_source_json)
                  AND json_extract(ar.previous_source_json, '$.assetId') = ?1
            )
        )",
    )
    .bind(asset_id)
    .fetch_one(conn)
    .await
}

/// Caller must already hold `MEDIA_LIFECYCLE.write()`.
async fn evict_unreferenced_editor_assets_locked(
    pool: &ConnectionPool,
    render_roots: &[PathBuf],
    now: i64,
    grace_ms: i64,
) -> sqlx::Result<usize> {
    let cutoff = now.saturating_sub(grace_ms.max(0));
    let candidates: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, path FROM editor_assets WHERE created_at <= ?1 ORDER BY created_at, id",
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await?;

    let mut removed = 0usize;
    for (asset_id, asset_path) in candidates {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        if asset_is_referenced(&mut tx, &asset_id).await? {
            continue;
        }
        match tokio::fs::remove_file(&asset_path).await {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                debug!(asset = %asset_id, path = %asset_path, error = %e, "删除无主导入资产失败，下一轮再试");
                continue;
            }
        }
        sqlx::query("DELETE FROM editor_assets WHERE id = ?1")
            .bind(&asset_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        removed += 1;
    }

    // Also clean untracked orphan files in `<render_root>/editor-assets/` older than `cutoff`.
    let tracked: Vec<(String, String)> = sqlx::query_as("SELECT id, path FROM editor_assets")
        .fetch_all(pool)
        .await?;
    let tracked_ids: std::collections::HashSet<&str> =
        tracked.iter().map(|(id, _)| id.as_str()).collect();
    let tracked_paths: std::collections::HashSet<PathBuf> = tracked
        .iter()
        .map(|(_, p)| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p)))
        .collect();

    for root in render_roots {
        let assets_dir = root.join("editor-assets");
        let Ok(mut entries) = tokio::fs::read_dir(&assets_dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Some(mtime) = file_mtime_ms(&meta) else {
                continue;
            };
            if mtime > cutoff {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if tracked_ids.contains(stem) || tracked_paths.contains(&canon) {
                continue;
            }
            if tokio::fs::remove_file(&path).await.is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// Caller must already hold `MEDIA_LIFECYCLE.write()`.
async fn evict_editor_cache_locked<F>(
    pool: &ConnectionPool,
    render_root: &Path,
    now: i64,
    max_cache_bytes: u64,
    orphan_grace_ms: i64,
    min_free: Option<(u64, &mut F)>,
) -> sqlx::Result<usize>
where
    F: FnMut(&Path) -> io::Result<u64>,
{
    let cache_dir = render_root.join("editor-cache");
    let Ok(mut entries) = tokio::fs::read_dir(&cache_dir).await else {
        return Ok(0);
    };

    let active_keys: std::collections::HashSet<String> =
        sqlx::query_scalar("SELECT DISTINCT cache_key FROM editor_analysis_profiles")
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();

    let inflight_cutoff = now.saturating_sub(INFLIGHT_CACHE_GRACE_MS);
    let ttl_cutoff = now.saturating_sub(EDITOR_CACHE_TTL_MS);
    let orphan_cutoff = now.saturating_sub(orphan_grace_ms.max(0));

    let mut survivors: Vec<(i64, u64, PathBuf)> = Vec::new();
    let mut removed = 0usize;

    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = file_mtime_ms(&meta).unwrap_or(0);
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let is_committed_cache = name_str.ends_with(".json") || name_str.ends_with(".jpg");
        // Never touch in-flight tempfile writes that have not aged past INFLIGHT_CACHE_GRACE_MS.
        if !is_committed_cache && mtime > inflight_cutoff {
            continue;
        }
        let orphan_analysis = name_str
            .strip_prefix("analysis-")
            .and_then(|rest| rest.strip_suffix(".json"))
            .is_some_and(|key| !active_keys.contains(key));

        if mtime <= ttl_cutoff
            || (!is_committed_cache && mtime <= orphan_cutoff)
            || (orphan_analysis && mtime <= orphan_cutoff)
        {
            if tokio::fs::remove_file(&path).await.is_ok() {
                removed += 1;
                continue;
            }
        }
        survivors.push((mtime, meta.len(), path));
    }

    survivors.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
    let mut total_bytes: u64 = survivors.iter().map(|(_, len, _)| *len).sum();
    let mut min_free = min_free;

    for (_, len, path) in survivors {
        let over_cap = total_bytes > max_cache_bytes;
        let under_watermark = match min_free.as_mut() {
            Some((target, probe)) => probe(&cache_dir).is_ok_and(|space| space < *target),
            None => false,
        };
        if !over_cap && !under_watermark {
            break;
        }
        if tokio::fs::remove_file(&path).await.is_ok() {
            total_bytes = total_bytes.saturating_sub(len);
            removed += 1;
        }
    }
    Ok(removed)
}

pub async fn sweep_editor_storage(pool: &ConnectionPool, now: i64) -> sqlx::Result<(usize, usize)> {
    let _lifecycle = MEDIA_LIFECYCLE.write().await;
    let roots = discover_render_roots(pool, &[]).await?;
    let mut cache_removed = 0usize;
    for root in &roots {
        let mut noop = |_: &Path| Ok(u64::MAX);
        cache_removed += evict_editor_cache_locked(
            pool,
            root,
            now,
            EDITOR_CACHE_MAX_BYTES,
            ORPHAN_CACHE_GRACE_MS,
            Option::<(u64, &mut _)>::None.or(if false { Some((0, &mut noop)) } else { None }),
        )
        .await?;
    }
    let assets_removed =
        evict_unreferenced_editor_assets_locked(pool, &roots, now, ORPHAN_ASSET_GRACE_MS).await?;
    Ok((cache_removed, assets_removed))
}

pub async fn sweep_editor_storage_in(
    pool: &ConnectionPool,
    render_root: &Path,
    now: i64,
    max_cache_bytes: u64,
    grace_ms: i64,
) -> sqlx::Result<(usize, usize)> {
    let _lifecycle = MEDIA_LIFECYCLE.write().await;
    let mut noop = |_: &Path| Ok(u64::MAX);
    let cache_removed = evict_editor_cache_locked(
        pool,
        render_root,
        now,
        max_cache_bytes,
        grace_ms,
        if false { Some((0, &mut noop)) } else { None },
    )
    .await?;
    let roots = vec![render_root.to_path_buf()];
    let assets_removed =
        evict_unreferenced_editor_assets_locked(pool, &roots, now, grace_ms).await?;
    Ok((cache_removed, assets_removed))
}

async fn evict_editor_storage_for_low_disk<F>(
    pool: &ConnectionPool,
    candidates: &[Candidate],
    min_free: u64,
    now: i64,
    free: &mut HashMap<PathBuf, u64>,
    available: &mut F,
) -> sqlx::Result<()>
where
    F: FnMut(&Path) -> io::Result<u64>,
{
    let mut seg_dirs: Vec<PathBuf> = Vec::new();
    for c in candidates {
        let dir = match Path::new(&c.path).parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        if !seg_dirs.contains(&dir) {
            seg_dirs.push(dir);
        }
    }
    let roots = discover_render_roots(pool, &seg_dirs).await?;
    let has_assets_in_db: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM editor_assets WHERE created_at <= ?1)")
            .bind(now.saturating_sub(ORPHAN_ASSET_GRACE_MS))
            .fetch_one(pool)
            .await?;
    let has_editor_dirs = roots
        .iter()
        .any(|r| r.join("editor-cache").is_dir() || r.join("editor-assets").is_dir());
    if !has_assets_in_db && !has_editor_dirs {
        return Ok(());
    }

    let cached_space =
        |dir: &Path, free: &mut HashMap<PathBuf, u64>, available: &mut F| -> io::Result<u64> {
            if let Some(&space) = free.get(dir) {
                return Ok(space);
            }
            let space = available(dir)?;
            free.insert(dir.to_path_buf(), space);
            Ok(space)
        };

    let any_low = seg_dirs
        .iter()
        .chain(roots.iter())
        .filter(|dir| dir.exists())
        .any(|dir| cached_space(dir, free, available).is_ok_and(|space| space < min_free));
    if !any_low {
        return Ok(());
    }

    let assets_removed =
        evict_unreferenced_editor_assets_locked(pool, &roots, now, ORPHAN_ASSET_GRACE_MS).await?;
    if assets_removed > 0 {
        free.clear();
    }
    for root in &roots {
        if !root.join("editor-cache").is_dir() {
            continue;
        }
        // Inside `evict_editor_cache_locked`, each iteration that continues past `under_watermark`
        // deletes a file, so clearing `free` before re-probing keeps the cache invariant exact.
        let mut probe_and_invalidate = |dir: &Path| -> io::Result<u64> {
            let space = available(dir)?;
            free.clear();
            free.insert(dir.to_path_buf(), space);
            Ok(space)
        };
        let removed = evict_editor_cache_locked(
            pool,
            root,
            now,
            EDITOR_CACHE_MAX_BYTES,
            ORPHAN_CACHE_GRACE_MS,
            Some((min_free, &mut probe_and_invalidate)),
        )
        .await?;
        if removed > 0 {
            free.clear();
        }
    }
    Ok(())
}

#[cfg(test)]
mod editor_gc_tests {
    use super::*;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use serde_json::json;

    fn set_mtime_ms(path: &Path, ms: u64) {
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms);
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(time))
            .unwrap();
    }

    #[tokio::test]
    async fn sweeper_evicts_orphan_editor_cache_and_unreferenced_assets_while_preserving_active_ones()
     {
        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("db.sqlite").to_str().unwrap())
            .await
            .unwrap();
        let render_root = dir.path().join("renders");
        let cache_dir = render_root.join("editor-cache");
        let assets_dir = render_root.join("editor-assets");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&assets_dir).unwrap();

        // Create an active project referencing `kept_asset` and registering `active_key` in analysis profiles.
        let kept_file = assets_dir.join("kept_asset.mp4");
        let orphan_file = assets_dir.join("orphan_asset.mp4");
        let fresh_file = assets_dir.join("fresh_asset.mp4");
        let untracked_file = assets_dir.join("upload-stale.tmp");
        std::fs::write(&kept_file, vec![b'k'; 2048]).unwrap();
        std::fs::write(&orphan_file, vec![b'o'; 4096]).unwrap();
        std::fs::write(&fresh_file, vec![b'f'; 1024]).unwrap();
        std::fs::write(&untracked_file, vec![b'u'; 512]).unwrap();
        set_mtime_ms(&untracked_file, 1_000);

        let now = 100_000_000i64;
        for (id, path, created_at) in [
            ("kept_asset", &kept_file, 1_000i64),
            ("orphan_asset", &orphan_file, 1_000i64),
            ("fresh_asset", &fresh_file, now - 5_000),
        ] {
            sqlx::query(
                "INSERT INTO editor_assets(id,path,file_name,kind,duration_ms,probe_json,created_at)
                 VALUES(?,?,?,'video',1000,'{}',?)",
            )
            .bind(id)
            .bind(path.to_string_lossy().as_ref())
            .bind(format!("{id}.mp4"))
            .bind(created_at)
            .execute(&pool)
            .await
            .unwrap();
        }

        let doc_json = json!({
            "format": "biliup.editor/1",
            "origin": {"sessionId": null, "inMs": 0, "outMs": 0},
            "sourceMarkers": [],
            "warnings": [],
            "project": {"name": "active"},
            "sources": {
                "file-kept_asset": {
                    "kind": "file",
                    "assetId": "kept_asset",
                    "durationMs": 1000,
                    "fileName": "kept.mp4"
                }
            }
        })
        .to_string();
        let proj_id: i64 = sqlx::query_scalar(
            "INSERT INTO editor_projects(session_id,name,revision,document_json,created_at,updated_at)
             VALUES(NULL,'active',1,?,1000,1000) RETURNING id",
        )
        .bind(&doc_json)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO editor_analysis_profiles(project_id,media_id,version,analyzer,model,language,cache_key,updated_at)
             VALUES(?,'m1','v1','loudness','','auto','active_key',1000)",
        )
        .bind(proj_id)
        .execute(&pool)
        .await
        .unwrap();

        // Populate `editor-cache/`:
        // - `analysis-orphan_key.json`: orphaned analysis cache past grace -> evicted!
        // - `analysis-active_key.json`: active analysis profile with newest mtime -> kept!
        // - `old_wave.json` & `new_strip.jpg`: cap set to 1500 bytes -> `old_wave.json` evicted by LRU cap, `new_strip.jpg` + `analysis-active_key.json` kept!
        let orphan_analysis = cache_dir.join("analysis-orphan_key.json");
        let active_analysis = cache_dir.join("analysis-active_key.json");
        let old_wave = cache_dir.join("old_wave.json");
        let new_strip = cache_dir.join("new_strip.jpg");
        std::fs::write(&orphan_analysis, vec![b'a'; 800]).unwrap();
        std::fs::write(&old_wave, vec![b'w'; 1000]).unwrap();
        std::fs::write(&new_strip, vec![b's'; 700]).unwrap();
        std::fs::write(&active_analysis, vec![b'p'; 600]).unwrap();
        set_mtime_ms(
            &orphan_analysis,
            (now - ORPHAN_CACHE_GRACE_MS - 5_000) as u64,
        );
        set_mtime_ms(&old_wave, (now - 120_000) as u64);
        set_mtime_ms(&new_strip, (now - 30_000) as u64);
        set_mtime_ms(&active_analysis, (now - 10_000) as u64);

        let (cache_evicted, assets_evicted) =
            sweep_editor_storage_in(&pool, &render_root, now, 1_500, ORPHAN_ASSET_GRACE_MS)
                .await
                .unwrap();

        assert_eq!(
            cache_evicted, 2,
            "orphan analysis + LRU-oldest waveform evicted"
        );
        assert!(!orphan_analysis.exists());
        assert!(!old_wave.exists());
        assert!(new_strip.exists());
        assert!(active_analysis.exists());

        assert_eq!(
            assets_evicted, 2,
            "orphan_asset + untracked tmp file evicted"
        );
        assert!(kept_file.exists());
        assert!(!orphan_file.exists());
        assert!(fresh_file.exists(), "within grace period must be preserved");
        assert!(!untracked_file.exists());
        let remaining_ids: Vec<String> =
            sqlx::query_scalar("SELECT id FROM editor_assets ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(remaining_ids, vec!["fresh_asset", "kept_asset"]);
    }

    #[tokio::test]
    async fn enforce_free_space_reclaims_editor_cache_and_orphan_assets_before_recordings() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("db.sqlite").to_str().unwrap())
            .await
            .unwrap();

        // Recording segment in `dir`:
        let session_id: i64 = sqlx::query_scalar(
            "INSERT INTO stream_sessions(name,url,title,date,live_cover_path,started_at,ended_at)
             VALUES('s','https://x','t','2026-10-24','',1000,5000) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let seg_file = dir.path().join("seg1.flv");
        std::fs::write(&seg_file, vec![b'v'; 4_000]).unwrap();
        sqlx::query(
            "INSERT INTO segments(session_id,path,container,state,start_ms,end_ms)
             VALUES(?,?,'flv','finished',0,4000)",
        )
        .bind(session_id)
        .bind(seg_file.to_string_lossy().as_ref())
        .execute(&pool)
        .await
        .unwrap();

        // Regenerable `editor-cache/` + orphan `editor-assets/` under `dir/renders`:
        let render_root = dir.path().join("renders");
        let cache_dir = render_root.join("editor-cache");
        let assets_dir = render_root.join("editor-assets");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&assets_dir).unwrap();

        let cache_blob = cache_dir.join("wave1.json");
        std::fs::write(&cache_blob, vec![b'c'; 5_000]).unwrap();
        set_mtime_ms(&cache_blob, 10_000);

        let orphan_asset = assets_dir.join("orphan1.mp4");
        std::fs::write(&orphan_asset, vec![b'a'; 5_000]).unwrap();
        sqlx::query(
            "INSERT INTO editor_assets(id,path,file_name,kind,duration_ms,probe_json,created_at)
             VALUES('orphan1',?,'orphan1.mp4','video',1000,'{}',1000)",
        )
        .bind(orphan_asset.to_string_lossy().as_ref())
        .execute(&pool)
        .await
        .unwrap();

        // Dynamic disk capacity = 16_000 bytes; currently used = 4_000 (seg) + 5_000 (cache) + 5_000 (asset) = 14_000 -> 2_000 free.
        // Requiring `min_free = 10_000` can be satisfied by evicting orphan1 (5_000) + cache_blob (5_000) => 12_000 free,
        // without deleting `seg1.flv`!
        let root_for_space = dir.path().to_path_buf();
        let disk_capacity = 16_000u64;
        let used_bytes = |base: &Path| -> u64 {
            let mut sum = 0u64;
            let mut stack = vec![base.to_path_buf()];
            while let Some(d) = stack.pop() {
                if let Ok(rd) = std::fs::read_dir(d) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        if p.file_name().is_some_and(|n| {
                            let s = n.to_string_lossy();
                            s.starts_with("db.sqlite")
                        }) {
                            continue;
                        }
                        if let Ok(m) = std::fs::symlink_metadata(&p) {
                            if m.is_dir() {
                                stack.push(p);
                            } else if m.is_file() {
                                sum += m.len();
                            }
                        }
                    }
                }
            }
            sum
        };

        let deleted_segments = enforce_free_space(&pool, 10_000, 100_000_000, |_| {
            Ok(disk_capacity.saturating_sub(used_bytes(&root_for_space)))
        })
        .await
        .unwrap();

        assert_eq!(
            deleted_segments, 0,
            "recording segment must survive when cache/orphan eviction frees enough disk space"
        );
        assert!(seg_file.exists());
        assert!(!orphan_asset.exists());
        assert!(!cache_blob.exists());
    }
}

#[cfg(test)]
mod tests;
