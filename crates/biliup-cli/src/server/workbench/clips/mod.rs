//! 切片（`clips`）：在场次时间轴上选出的一段，导出成文件。
//!
//! - 这里是表的读写与引用：建切片时以 `clip:<id>` 的名义按 `[in_ms, out_ms]` 引用分段
//!   （[`retention::pin`]），改范围时跟着改，删掉切片（或 P9 发布之后，[`release`]）时撤销；
//! - [`plan`]：把场次时间上的入点、出点换算成「从哪些分段的哪个字节读到哪个字节」；
//! - [`remux`]：快速剪，进程内按关键帧切、不转码，重写时间戳后接成一个文件；
//! - [`export`]：后台导出任务（快速剪 / 精确剪）、进度、失败原因，以及下载用的 MP4 转封装；
//! - [`publish`]：按上传模板投稿（单并发队列，遇 601 暂停；投稿前后用 `submit_state` 防重复投稿）；
//!   [`thumb`]：取帧做封面。

pub mod export;
pub mod plan;
pub mod publish;
pub mod remux;
pub mod thumb;

use super::retention;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use std::path::Path;
use tracing::warn;

/// 一个切片最长多久（毫秒）。
pub const MAX_CLIP_MS: i64 = 6 * 3_600_000;
pub const MAX_TITLE_CHARS: usize = 80;
/// 一场最多这么多个切片。
pub const MAX_CLIPS_PER_SESSION: i64 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// 按关键帧切，不转码。
    Quick,
    /// 按入点、出点转码。
    Precise,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Quick => "quick",
            Mode::Precise => "precise",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "quick" => Some(Mode::Quick),
            "precise" => Some(Mode::Precise),
            _ => None,
        }
    }
}

/// 与迁移里 `clips.state` 的 CHECK 一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Draft,
    Exporting,
    Ready,
    Failed,
    Published,
    Discarded,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Draft => "draft",
            State::Exporting => "exporting",
            State::Ready => "ready",
            State::Failed => "failed",
            State::Published => "published",
            State::Discarded => "discarded",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "exporting" => State::Exporting,
            "ready" => State::Ready,
            "failed" => State::Failed,
            "published" => State::Published,
            "discarded" => State::Discarded,
            _ => State::Draft,
        }
    }
}

/// 投稿到一半的标记（`clips.submit_state`），防止同一个切片投出两个稿件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SubmitState {
    /// 投稿请求已经（或正要）发给 B 站，还没记下结果。
    Submitting,
    /// 投稿中服务退出了：B 站那边可能已经有这个稿件。
    Unknown,
}

impl SubmitState {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "submitting" => Some(SubmitState::Submitting),
            "unknown" => Some(SubmitState::Unknown),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clip {
    pub id: i64,
    pub session_id: i64,
    pub marker_id: Option<i64>,
    pub in_ms: i64,
    pub out_ms: i64,
    pub cut_in_ms: Option<i64>,
    pub cut_out_ms: Option<i64>,
    pub mode: Option<Mode>,
    pub active_render_id: Option<i64>,
    pub title: String,
    pub state: State,
    /// 相对服务工作目录：`clips/<场次>/<切片>.<扩展名>`。
    pub output_path: Option<String>,
    pub output_bytes: Option<i64>,
    pub duration_ms: Option<i64>,
    pub error: Option<String>,
    /// 发布用的上传模板；`None` = 用主播绑定的模板。
    pub template_id: Option<i64>,
    /// 发布设置里覆盖模板的部分（JSON，见 [`publish::StudioOverride`]）。
    pub studio_override: Option<String>,
    pub archive_bvid: Option<String>,
    pub published_at: Option<i64>,
    pub submit_state: Option<SubmitState>,
    /// 投稿的发布任务编号（进程内的，重启后从 1 重新数）。
    pub submit_job: Option<i64>,
    pub submit_started_at: Option<i64>,
    pub created_by: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Clip {
    fn from_row(row: &SqliteRow) -> sqlx::Result<Self> {
        Ok(Self {
            id: row.try_get("id")?,
            session_id: row.try_get("session_id")?,
            marker_id: row.try_get("marker_id")?,
            in_ms: row.try_get("in_ms")?,
            out_ms: row.try_get("out_ms")?,
            cut_in_ms: row.try_get("cut_in_ms")?,
            cut_out_ms: row.try_get("cut_out_ms")?,
            mode: row
                .try_get::<Option<&str>, _>("mode")?
                .and_then(Mode::parse),
            active_render_id: row.try_get("active_render_id")?,
            title: row.try_get("title")?,
            state: State::parse(row.try_get::<&str, _>("state")?),
            output_path: row.try_get("output_path")?,
            output_bytes: row.try_get("output_bytes")?,
            duration_ms: row.try_get("duration_ms")?,
            error: row.try_get("error")?,
            template_id: row.try_get("template_id")?,
            studio_override: row.try_get("studio_override")?,
            archive_bvid: row.try_get("archive_bvid")?,
            published_at: row.try_get("published_at")?,
            submit_state: row
                .try_get::<Option<&str>, _>("submit_state")?
                .and_then(SubmitState::parse),
            submit_job: row.try_get("submit_job")?,
            submit_started_at: row.try_get("submit_started_at")?,
            created_by: row.try_get("created_by")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }

    /// 产物的文件名（不含目录）。
    pub fn file_name(&self) -> Option<&str> {
        self.output_path
            .as_deref()
            .and_then(|p| p.rsplit(['/', '\\']).next())
    }
}

const COLUMNS: &str = "id, session_id, marker_id, in_ms, out_ms, cut_in_ms, cut_out_ms, mode, \
     active_render_id, title, state, output_path, output_bytes, duration_ms, error, template_id, \
     studio_override, archive_bvid, published_at, submit_state, submit_job, submit_started_at, \
     created_by, created_at, updated_at";

/// 引用分段时用的名义。
pub fn pin_owner(id: i64) -> String {
    format!("clip:{id}")
}

#[derive(bon::Builder, Debug, Clone, PartialEq, Eq)]
pub struct NewClip {
    pub marker_id: Option<i64>,
    pub in_ms: i64,
    pub out_ms: i64,
    #[builder(into)]
    pub title: String,
    pub created_by: Option<i64>,
    pub created_at: i64,
}

/// 插入切片并引用它覆盖的分段（同一个事务）。
pub async fn insert(pool: &ConnectionPool, session_id: i64, clip: &NewClip) -> sqlx::Result<Clip> {
    let _lifecycle = retention::MEDIA_LIFECYCLE.read().await;
    let mut tx = pool.begin().await?;
    let clip = insert_in(&mut tx, session_id, clip).await?;
    tx.commit().await?;
    Ok(clip)
}

/// 同 [`insert`]，在调用方的事务里做。
pub async fn insert_in(
    conn: &mut SqliteConnection,
    session_id: i64,
    clip: &NewClip,
) -> sqlx::Result<Clip> {
    let sql = format!(
        "INSERT INTO clips (session_id, marker_id, in_ms, out_ms, title, created_by, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING {COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(session_id)
        .bind(clip.marker_id)
        .bind(clip.in_ms)
        .bind(clip.out_ms)
        .bind(&clip.title)
        .bind(clip.created_by)
        .bind(clip.created_at)
        .bind(clip.created_at)
        .fetch_one(&mut *conn)
        .await?;
    let clip = Clip::from_row(&row)?;
    retention::pin(
        conn,
        &pin_owner(clip.id),
        session_id,
        clip.in_ms,
        clip.out_ms,
    )
    .await?;
    Ok(clip)
}

pub async fn get(pool: &ConnectionPool, id: i64) -> sqlx::Result<Option<Clip>> {
    let sql = format!("SELECT {COLUMNS} FROM clips WHERE id = ?");
    sqlx::query(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .as_ref()
        .map(Clip::from_row)
        .transpose()
}

/// 场次的切片，按入点排序。
pub async fn list(pool: &ConnectionPool, session_id: i64) -> sqlx::Result<Vec<Clip>> {
    let sql = format!("SELECT {COLUMNS} FROM clips WHERE session_id = ? ORDER BY in_ms, id");
    sqlx::query(&sql)
        .bind(session_id)
        .fetch_all(pool)
        .await?
        .iter()
        .map(Clip::from_row)
        .collect()
}

pub async fn count(pool: &ConnectionPool, session_id: i64) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM clips WHERE session_id = ?")
        .bind(session_id)
        .fetch_one(pool)
        .await
}

/// 只改给出的字段。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipChanges {
    pub in_ms: Option<i64>,
    pub out_ms: Option<i64>,
    pub title: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateOutcome {
    Updated(Box<Clip>),
    NotFound,
    /// 正在导出时不能改范围。
    Busy,
    /// 改完之后出点不在入点之后。
    BadRange,
}

/// 改切片。范围变了的话，之前导出的结果作废（行回到 `draft`，产物由调用方删），引用跟着改。
pub async fn update(
    pool: &ConnectionPool,
    session_id: i64,
    id: i64,
    changes: &ClipChanges,
    now: i64,
) -> sqlx::Result<UpdateOutcome> {
    let _lifecycle = retention::MEDIA_LIFECYCLE.read().await;
    let mut tx = pool.begin().await?;
    let sql = format!("SELECT {COLUMNS} FROM clips WHERE id = ? AND session_id = ?");
    let Some(current) = sqlx::query(&sql)
        .bind(id)
        .bind(session_id)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(Clip::from_row)
        .transpose()?
    else {
        return Ok(UpdateOutcome::NotFound);
    };
    let in_ms = changes.in_ms.unwrap_or(current.in_ms);
    let out_ms = changes.out_ms.unwrap_or(current.out_ms);
    if out_ms <= in_ms || out_ms - in_ms > MAX_CLIP_MS {
        return Ok(UpdateOutcome::BadRange);
    }
    let range_changed = (in_ms, out_ms) != (current.in_ms, current.out_ms);
    if range_changed && current.state == State::Exporting {
        return Ok(UpdateOutcome::Busy);
    }
    let reset = range_changed && current.state != State::Published;
    let sql = format!(
        "UPDATE clips SET in_ms = ?, out_ms = ?, title = COALESCE(?, title), updated_at = ?,
             state = CASE WHEN ?5 THEN 'draft' ELSE state END,
             cut_in_ms = CASE WHEN ?5 THEN NULL ELSE cut_in_ms END,
             cut_out_ms = CASE WHEN ?5 THEN NULL ELSE cut_out_ms END,
             mode = CASE WHEN ?5 THEN NULL ELSE mode END,
             output_path = CASE WHEN ?5 THEN NULL ELSE output_path END,
             output_bytes = CASE WHEN ?5 THEN NULL ELSE output_bytes END,
             duration_ms = CASE WHEN ?5 THEN NULL ELSE duration_ms END,
             error = CASE WHEN ?5 THEN NULL ELSE error END
         WHERE id = ?6 RETURNING {COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(in_ms)
        .bind(out_ms)
        .bind(&changes.title)
        .bind(now)
        .bind(reset)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let clip = Clip::from_row(&row)?;
    if range_changed && clip.state != State::Published && clip.state != State::Discarded {
        retention::pin(&mut tx, &pin_owner(id), session_id, in_ms, out_ms).await?;
    }
    tx.commit().await?;
    Ok(UpdateOutcome::Updated(Box::new(clip)))
}

/// 删切片并撤销引用，返回被删的行。
pub async fn delete(pool: &ConnectionPool, session_id: i64, id: i64) -> sqlx::Result<Option<Clip>> {
    let mut tx = pool.begin().await?;
    let sql = format!("DELETE FROM clips WHERE id = ? AND session_id = ? RETURNING {COLUMNS}");
    let Some(clip) = sqlx::query(&sql)
        .bind(id)
        .bind(session_id)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(Clip::from_row)
        .transpose()?
    else {
        return Ok(None);
    };
    retention::unpin(&mut tx, &pin_owner(id)).await?;
    tx.commit().await?;
    Ok(Some(clip))
}

/// 切片不再需要源录像（发布完成、放弃）时撤销引用，行保留。返回之前是否有引用。
pub async fn release(pool: &ConnectionPool, id: i64) -> sqlx::Result<bool> {
    let mut conn = pool.acquire().await?;
    retention::unpin(&mut conn, &pin_owner(id)).await
}

/// 存发布设置：`template_id` 为 `None` 时用主播绑定的模板，`studio_override` 是
/// [`publish::StudioOverride`] 的 JSON。切片不存在时返回 `None`。
pub async fn set_publish_settings(
    pool: &ConnectionPool,
    id: i64,
    template_id: Option<i64>,
    studio_override: Option<&str>,
    now: i64,
) -> sqlx::Result<Option<Clip>> {
    let sql = format!(
        "UPDATE clips SET template_id = ?, studio_override = ?, updated_at = ?
         WHERE id = ? RETURNING {COLUMNS}"
    );
    sqlx::query(&sql)
        .bind(template_id)
        .bind(studio_override)
        .bind(now)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .as_ref()
        .map(Clip::from_row)
        .transpose()
}

/// 调投稿接口之前：把这些切片记为投稿中（同一个事务）。
pub async fn begin_submit(
    pool: &ConnectionPool,
    ids: &[i64],
    job: i64,
    now: i64,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    for &id in ids {
        sqlx::query(
            "UPDATE clips SET submit_state = 'submitting', submit_job = ?, submit_started_at = ?,
                 updated_at = ?
             WHERE id = ?",
        )
        .bind(job)
        .bind(now)
        .bind(now)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// 投稿被 B 站明确拒绝：撤掉 [`begin_submit`] 的标记。只撤这个任务记的。
pub async fn end_submit(pool: &ConnectionPool, ids: &[i64], job: i64) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    for &id in ids {
        sqlx::query(
            "UPDATE clips SET submit_state = NULL, submit_job = NULL, submit_started_at = NULL
             WHERE id = ? AND submit_state = 'submitting' AND submit_job = ?",
        )
        .bind(id)
        .bind(job)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// 启动时把还停在投稿中的切片记为投稿结果未知（上次投稿请求发出后服务退出了）。
pub async fn recover_submits(pool: &ConnectionPool, now: i64) -> sqlx::Result<u64> {
    let done = sqlx::query(
        "UPDATE clips SET submit_state = 'unknown', updated_at = ?
         WHERE submit_state = 'submitting'",
    )
    .bind(now)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

/// 投稿成功：记下稿件号和时间，清掉投稿中的标记，撤销这些切片对源录像的引用（同一个事务）。
pub async fn mark_published(
    pool: &ConnectionPool,
    ids: &[i64],
    bvid: &str,
    now: i64,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    for &id in ids {
        sqlx::query(
            "UPDATE clips SET state = 'published', archive_bvid = ?, published_at = ?, error = NULL,
                 submit_state = NULL, submit_job = NULL, submit_started_at = NULL, updated_at = ?
             WHERE id = ?",
        )
        .bind(bvid)
        .bind(now)
        .bind(now)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        retention::unpin(&mut tx, &pin_owner(id)).await?;
    }
    tx.commit().await
}

/// 把切片标成导出中；已经在导出、不存在或已发布 / 放弃时返回 `None`。之前的结果清掉。
pub async fn begin_export(
    pool: &ConnectionPool,
    id: i64,
    mode: Mode,
    now: i64,
) -> sqlx::Result<Option<Clip>> {
    let sql = format!(
        "UPDATE clips SET state = 'exporting', mode = ?, active_render_id = NULL, error = NULL, cut_in_ms = NULL,
             cut_out_ms = NULL, output_path = NULL, output_bytes = NULL, duration_ms = NULL,
             updated_at = ?
         WHERE id = ? AND state IN ('draft', 'ready', 'failed') RETURNING {COLUMNS}"
    );
    sqlx::query(&sql)
        .bind(mode.as_str())
        .bind(now)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .as_ref()
        .map(Clip::from_row)
        .transpose()
}

/// 导出成功。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exported {
    pub cut_in_ms: i64,
    pub cut_out_ms: i64,
    pub output_path: String,
    pub output_bytes: i64,
    pub duration_ms: i64,
}

/// Associate a composition with a clip without discarding its previous product.
pub async fn begin_render_export(
    pool: &ConnectionPool,
    id: i64,
    job_id: i64,
    now: i64,
) -> sqlx::Result<Option<Clip>> {
    let sql = format!("UPDATE clips SET state = 'exporting', mode = 'precise', active_render_id = ?,
        error = NULL, updated_at = ? WHERE id = ? AND state IN ('draft','ready','failed') RETURNING {COLUMNS}");
    sqlx::query(&sql)
        .bind(job_id)
        .bind(now)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .as_ref()
        .map(Clip::from_row)
        .transpose()
}

pub async fn finish_render_export(
    pool: &ConnectionPool,
    id: i64,
    job_id: i64,
    done: &Exported,
    now: i64,
) -> sqlx::Result<bool> {
    let changed = sqlx::query(
        "UPDATE clips SET state = 'ready', cut_in_ms = ?, cut_out_ms = ?,
        output_path = ?, output_bytes = ?, duration_ms = ?, error = NULL, active_render_id = NULL,
        updated_at = ? WHERE id = ? AND state = 'exporting' AND active_render_id = ?",
    )
    .bind(done.cut_in_ms)
    .bind(done.cut_out_ms)
    .bind(&done.output_path)
    .bind(done.output_bytes)
    .bind(done.duration_ms)
    .bind(now)
    .bind(id)
    .bind(job_id)
    .execute(pool)
    .await?;
    Ok(changed.rows_affected() > 0)
}

pub async fn fail_render_export(
    pool: &ConnectionPool,
    id: i64,
    job_id: i64,
    error: &str,
    now: i64,
) -> sqlx::Result<bool> {
    let changed = sqlx::query(
        "UPDATE clips SET state = 'failed', error = ?, active_render_id = NULL,
        updated_at = ? WHERE id = ? AND state = 'exporting' AND active_render_id = ?",
    )
    .bind(error)
    .bind(now)
    .bind(id)
    .bind(job_id)
    .execute(pool)
    .await?;
    Ok(changed.rows_affected() > 0)
}

pub async fn finish_export(
    pool: &ConnectionPool,
    id: i64,
    done: &Exported,
    now: i64,
) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    let session: Option<(i64, i64, i64)> = sqlx::query_as(
        "UPDATE clips SET state = 'ready', cut_in_ms = ?, cut_out_ms = ?, output_path = ?,
             output_bytes = ?, duration_ms = ?, error = NULL, updated_at = ?
         WHERE id = ? AND state = 'exporting' AND active_render_id IS NULL
         RETURNING session_id, in_ms, out_ms",
    )
    .bind(done.cut_in_ms)
    .bind(done.cut_out_ms)
    .bind(&done.output_path)
    .bind(done.output_bytes)
    .bind(done.duration_ms)
    .bind(now)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((session_id, in_ms, out_ms)) = session else {
        return Ok(false);
    };
    // 快速剪的入点在关键帧上，可能早于用户选的入点、落在更早的分段里
    retention::pin(
        &mut tx,
        &pin_owner(id),
        session_id,
        in_ms.min(done.cut_in_ms),
        out_ms.max(done.cut_out_ms),
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

pub async fn fail_export(
    pool: &ConnectionPool,
    id: i64,
    error: &str,
    now: i64,
) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE clips SET state = 'failed', error = ?, updated_at = ?
         WHERE id = ? AND state = 'exporting' AND active_render_id IS NULL",
    )
    .bind(error)
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

pub async fn restore_ready_export(pool: &ConnectionPool, id: i64, now: i64) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE clips SET state = 'ready', error = NULL, updated_at = ?
         WHERE id = ? AND state = 'exporting' AND active_render_id IS NULL AND output_path IS NOT NULL",
    )
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// 读取场次是否要求隐私遮挡合成配方（`render_recipes.regions` 非空）。
/// 若配方解析/校验失败或合并关联场次存在未同步的遮挡配置，返回 `Err` 拒绝裸片导出。
pub async fn session_mask_recipe(
    pool: &ConnectionPool,
    session_id: i64,
    range: Option<(i64, i64)>,
) -> Result<Option<super::renders::RenderRecipe>, String> {
    let recipe = super::renders::store::recipe(pool, session_id)
        .await
        .map_err(|e| format!("读取场次遮挡设置出错：{e}"))?;
    if !recipe.regions.is_empty() {
        recipe
            .validate()
            .map_err(|e| format!("场次遮挡设置无效：{e}"))?;
        return Ok(Some(recipe));
    }

    let segments = super::store::session_segments(pool, session_id)
        .await
        .map_err(|e| format!("读取场次分段出错：{e}"))?;
    let mut checked = std::collections::BTreeSet::new();
    for seg in &segments {
        if let Some((in_ms, out_ms)) = range
            && !(seg.start_ms < out_ms && seg.end_ms.is_none_or(|end| end > in_ms))
        {
            continue;
        }
        if seg.session_id != session_id && checked.insert(seg.session_id) {
            let member_recipe = super::renders::store::recipe(pool, seg.session_id)
                .await
                .map_err(|e| format!("读取来源场次遮挡设置出错：{e}"))?;
            if !member_recipe.regions.is_empty() {
                return Err(
                    "所选范围的来源场次配置了画面遮挡，请先在合并场次确认遮挡区域并合成导出".into(),
                );
            }
        }
    }

    let groups: Vec<i64> = sqlx::query_scalar(
        "SELECT group_session_id FROM session_group_members WHERE source_session_id = ?",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("查询所属合并场次出错：{e}"))?;
    for group_id in groups {
        let group_recipe = super::renders::store::recipe(pool, group_id)
            .await
            .map_err(|e| format!("读取合并场次遮挡设置出错：{e}"))?;
        if !group_recipe.regions.is_empty() {
            return Err("所属合并场次配置了画面遮挡，请先在合并场次执行合成导出".into());
        }
    }

    Ok(None)
}

/// 检查切片现有产物是否由包含 `regions` 的合成任务生成（且选段一致），防止误用遮挡前的裸导出文件。
pub async fn has_matching_masked_output(
    pool: &ConnectionPool,
    clip: &Clip,
    regions: &[super::renders::MaskRegion],
) -> Result<bool, String> {
    let Some(output_path) = clip.output_path.as_deref() else {
        return Ok(false);
    };
    let spec_json: Option<String> = sqlx::query_scalar(
        "SELECT spec_json FROM render_jobs
         WHERE clip_id = ? AND state = 'ready' AND output_path = ?
         ORDER BY id DESC LIMIT 1",
    )
    .bind(clip.id)
    .bind(output_path)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("查询遮挡合成记录出错：{e}"))?;
    let Some(spec_json) = spec_json else {
        return Ok(false);
    };
    let spec: super::renders::RenderSpec =
        serde_json::from_str(&spec_json).map_err(|e| format!("解析遮挡合成记录出错：{e}"))?;
    Ok(!spec.recipe.regions.is_empty()
        && regions
            .iter()
            .all(|required| spec.recipe.regions.contains(required))
        && (spec.in_ms, spec.out_ms) == (clip.in_ms, clip.out_ms))
}

pub const CANCELLED: &str = "导出已取消";
pub const ORPHANED_EXPORT: &str = "导出任务已中断，请重试";
pub const INTERRUPTED: &str = "导出被服务重启打断，请重试";

/// 启动时删掉 `root` 下各场次目录里上次写了一半的 `.part`。
pub fn remove_leftovers(root: &Path) {
    let leftovers = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|session| std::fs::read_dir(session.path()).ok())
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "part"));
    for path in leftovers {
        if let Err(e) = std::fs::remove_file(&path) {
            warn!(path = %path.display(), error = %e, "删除没写完的切片文件失败");
        }
    }
}

/// 启动时把上次没导出完的切片记为失败（后台任务随进程没了）。
pub async fn recover(pool: &ConnectionPool, now: i64) -> sqlx::Result<u64> {
    let done = sqlx::query(
        "UPDATE clips SET state = 'failed', error = ?, updated_at = ? WHERE state = 'exporting' AND active_render_id IS NULL",
    )
    .bind(INTERRUPTED)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

#[cfg(test)]
mod tests;
