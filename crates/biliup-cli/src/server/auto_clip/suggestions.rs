//! `clip_suggestions` 的读写：自动切片给出的候选。
//!
//! - 任务跑完用 [`replace_pending`] 换掉这一场上一轮没处理的候选（已接受、已丢弃的留着，
//!   与它们重复的新候选不再给出）；
//! - `pending` 的候选以 `suggestion:<id>` 引用自己的区间，防止素材在用户看到之前被删；
//!   接受（改由切片自己引用）、丢弃、72 小时没处理（[`expire`]，由保留清理任务每分钟调用）时撤销；
//! - 接受时在同一个事务里建切片草稿（[`clips::insert_in`]），候选本身不是切片，进不了集中发布。

use super::candidates::{Candidate, Evidence, overlaps_too_much};
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::workbench::clips::{self, Clip, MAX_CLIPS_PER_SESSION, NewClip};
use crate::server::workbench::retention;
use serde::Serialize;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};

/// 没处理的候选多久后过期、撤销引用。
pub const EXPIRE_AFTER_MS: i64 = 72 * 3_600_000;

/// 与迁移里 `clip_suggestions.state` 的 CHECK 一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SuggestionState {
    Pending,
    Accepted,
    Dismissed,
    Expired,
}

impl SuggestionState {
    fn parse(value: &str) -> Self {
        match value {
            "accepted" => SuggestionState::Accepted,
            "dismissed" => SuggestionState::Dismissed,
            "expired" => SuggestionState::Expired,
            _ => SuggestionState::Pending,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Suggestion {
    pub id: i64,
    pub session_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view_session_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<i64>,
    pub job_id: Option<i64>,
    /// 场次时间，已吸附到关键帧
    pub in_ms: i64,
    pub out_ms: i64,
    pub title: String,
    pub reason: String,
    /// 模型自评（0–1），没给时为空
    pub confidence: Option<f64>,
    pub tags: Vec<String>,
    pub evidence: Evidence,
    pub state: SuggestionState,
    /// 接受时建的切片草稿（切片被删后为空）
    pub clip_id: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// 没处理的候选到这个时刻过期
    pub expires_at: Option<i64>,
}

impl Suggestion {
    fn from_row(row: &SqliteRow) -> sqlx::Result<Self> {
        let state = SuggestionState::parse(row.try_get("state")?);
        let created_at: i64 = row.try_get("created_at")?;
        let tags: &str = row.try_get("tags")?;
        let evidence: &str = row.try_get("evidence")?;
        Ok(Suggestion {
            id: row.try_get("id")?,
            session_id: row.try_get("session_id")?,
            view_session_id: None,
            source_session_id: None,
            job_id: row.try_get("job_id")?,
            in_ms: row.try_get("in_ms")?,
            out_ms: row.try_get("out_ms")?,
            title: row.try_get("title")?,
            reason: row.try_get("reason")?,
            confidence: row.try_get("confidence")?,
            tags: serde_json::from_str(tags).unwrap_or_default(),
            evidence: serde_json::from_str(evidence).unwrap_or_default(),
            state,
            clip_id: row.try_get("clip_id")?,
            created_at,
            updated_at: row.try_get("updated_at")?,
            expires_at: (state == SuggestionState::Pending)
                .then(|| created_at.saturating_add(EXPIRE_AFTER_MS)),
        })
    }

    pub fn in_view(mut self, view_session_id: i64, offset_ms: i64) -> Self {
        if view_session_id != self.session_id {
            self.view_session_id = Some(view_session_id);
            self.source_session_id = Some(self.session_id);
            self.in_ms = self.in_ms.saturating_add(offset_ms);
            self.out_ms = self.out_ms.saturating_add(offset_ms);
            for image in &mut self.evidence.images {
                *image = image.saturating_add(offset_ms);
            }
        }
        self
    }
}

const COLUMNS: &str = "id, session_id, job_id, in_ms, out_ms, title, reason, confidence, tags, \
     evidence, state, clip_id, created_at, updated_at";

/// 引用分段时用的名义。
pub fn pin_owner(id: i64) -> String {
    format!("suggestion:{id}")
}

/// 解析场次所在的合并组全集（含组本身与全部成员及其组时间轴偏移），以及 `session_id` 自身在组内的偏移。
/// 若该场次独立未合并，则仅返回 `[(session_id, 0)]` 与偏移 `0`。
async fn group_family(
    conn: &mut SqliteConnection,
    session_id: i64,
) -> sqlx::Result<(Vec<(i64, i64)>, i64)> {
    let group_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM stream_sessions WHERE id = ?1 AND kind = 'group'
         UNION
         SELECT group_session_id FROM session_group_members WHERE source_session_id = ?1
         LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(group_id) = group_id else {
        return Ok((vec![(session_id, 0)], 0));
    };
    let members: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT source_session_id, offset_ms
         FROM session_group_members
         WHERE group_session_id = ?
         ORDER BY ordinal",
    )
    .bind(group_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut peers = Vec::with_capacity(1 + members.len());
    peers.push((group_id, 0));
    peers.extend(members);
    let target_offset = peers
        .iter()
        .find_map(|&(id, offset)| (id == session_id).then_some(offset))
        .unwrap_or(0);
    Ok((peers, target_offset))
}

/// 换掉这一场（若为合并场次或属于合并场次，则涵盖组内全部关联场次）没处理的候选：
/// 删掉旧的 `pending`（撤销引用），与组及成员已接受、已丢弃（统一换算到 `session_id` 时间轴）
/// 重叠率超过 0.5 的新候选不要，其余插入并引用各自的区间。同一个事务。返回插入的候选（按入点排序）。
pub async fn replace_pending(
    pool: &ConnectionPool,
    session_id: i64,
    job_id: Option<i64>,
    candidates: &[Candidate],
    now: i64,
) -> sqlx::Result<Vec<Suggestion>> {
    let _lifecycle = retention::MEDIA_LIFECYCLE.read().await;
    let mut tx = pool.begin().await?;
    let (peers, target_offset) = group_family(&mut tx, session_id).await?;
    for &(peer_id, _) in &peers {
        let stale: Vec<i64> = sqlx::query_scalar(
            "DELETE FROM clip_suggestions WHERE session_id = ? AND state = 'pending' RETURNING id",
        )
        .bind(peer_id)
        .fetch_all(&mut *tx)
        .await?;
        for id in stale {
            retention::unpin(&mut tx, &pin_owner(id)).await?;
        }
    }
    let mut handled = Vec::new();
    for &(peer_id, peer_offset) in &peers {
        let shift = peer_offset.saturating_sub(target_offset);
        let rows: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT in_ms, out_ms FROM clip_suggestions
             WHERE session_id = ? AND state IN ('accepted', 'dismissed')",
        )
        .bind(peer_id)
        .fetch_all(&mut *tx)
        .await?;
        handled
            .extend(rows.into_iter().map(|(in_ms, out_ms)| {
                (in_ms.saturating_add(shift), out_ms.saturating_add(shift))
            }));
    }
    let sql = format!(
        "INSERT INTO clip_suggestions
             (session_id, job_id, in_ms, out_ms, title, reason, confidence, tags, evidence, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING {COLUMNS}"
    );
    let mut inserted = Vec::new();
    for candidate in candidates {
        let range = (candidate.in_ms, candidate.out_ms);
        if handled.iter().any(|h| overlaps_too_much(*h, range)) {
            continue;
        }
        let row = sqlx::query(&sql)
            .bind(session_id)
            .bind(job_id)
            .bind(candidate.in_ms)
            .bind(candidate.out_ms)
            .bind(&candidate.title)
            .bind(&candidate.reason)
            .bind(candidate.confidence)
            .bind(serde_json::json!(candidate.tags).to_string())
            .bind(serde_json::json!(candidate.evidence).to_string())
            .bind(now)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
        let suggestion = Suggestion::from_row(&row)?;
        retention::pin(
            &mut tx,
            &pin_owner(suggestion.id),
            session_id,
            suggestion.in_ms,
            suggestion.out_ms,
        )
        .await?;
        inserted.push(suggestion);
    }
    tx.commit().await?;
    inserted.sort_by_key(|s| (s.in_ms, s.out_ms));
    Ok(inserted)
}

/// 这一场的全部候选（各种状态；合并场次一并聚合各成员场次的候选并换算到组时间轴），按入点排序。
pub async fn list(pool: &ConnectionPool, session_id: i64) -> sqlx::Result<Vec<Suggestion>> {
    let sql = format!(
        "SELECT {COLUMNS}, COALESCE((
             SELECT offset_ms FROM session_group_members gm
             WHERE gm.group_session_id = ?1 AND gm.source_session_id = clip_suggestions.session_id), 0) AS view_offset
         FROM clip_suggestions
         WHERE session_id = ?1 OR session_id IN (
             SELECT source_session_id FROM session_group_members WHERE group_session_id = ?1)
         ORDER BY in_ms + view_offset, out_ms + view_offset, id"
    );
    sqlx::query(&sql)
        .bind(session_id)
        .fetch_all(pool)
        .await?
        .iter()
        .map(|row| Ok(Suggestion::from_row(row)?.in_view(session_id, row.try_get("view_offset")?)))
        .collect()
}

pub async fn get(pool: &ConnectionPool, id: i64) -> sqlx::Result<Option<Suggestion>> {
    let sql = format!("SELECT {COLUMNS} FROM clip_suggestions WHERE id = ?");
    sqlx::query(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .as_ref()
        .map(Suggestion::from_row)
        .transpose()
}

/// 接受时可以改的地方；没给的用候选自己的。
#[derive(bon::Builder, Debug, Clone, Default, PartialEq, Eq)]
pub struct Acceptance {
    pub in_ms: Option<i64>,
    pub out_ms: Option<i64>,
    #[builder(into)]
    pub title: Option<String>,
    pub created_by: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AcceptOutcome {
    Accepted {
        suggestion: Box<Suggestion>,
        clip: Box<Clip>,
    },
    NotFound,
    /// 已经接受、丢弃或过期了
    NotPending(Box<Suggestion>),
    /// 这一场的切片已达上限
    TooManyClips,
}

/// 接受：建切片草稿、候选记为 `accepted` 并撤销它的引用（切片自己引用区间），同一个事务。
pub async fn accept(
    pool: &ConnectionPool,
    session_id: i64,
    id: i64,
    acceptance: &Acceptance,
    now: i64,
) -> sqlx::Result<AcceptOutcome> {
    let _lifecycle = retention::MEDIA_LIFECYCLE.read().await;
    let mut tx = pool.begin().await?;
    let sql = format!("SELECT {COLUMNS}, COALESCE((SELECT offset_ms FROM session_group_members
         WHERE group_session_id=?2 AND source_session_id=clip_suggestions.session_id),0) AS view_offset
         FROM clip_suggestions WHERE id=?1 AND (session_id=?2 OR session_id IN
         (SELECT source_session_id FROM session_group_members WHERE group_session_id=?2))");
    let Some(row) = sqlx::query(&sql)
        .bind(id)
        .bind(session_id)
        .fetch_optional(&mut *tx)
        .await?
    else {
        return Ok(AcceptOutcome::NotFound);
    };
    let offset: i64 = row.try_get("view_offset")?;
    let suggestion = Suggestion::from_row(&row)?.in_view(session_id, offset);
    if suggestion.state != SuggestionState::Pending {
        return Ok(AcceptOutcome::NotPending(Box::new(suggestion)));
    }
    let clips: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clips WHERE session_id = ?")
        .bind(session_id)
        .fetch_one(&mut *tx)
        .await?;
    if clips >= MAX_CLIPS_PER_SESSION {
        return Ok(AcceptOutcome::TooManyClips);
    }
    let new = NewClip::builder()
        .in_ms(acceptance.in_ms.unwrap_or(suggestion.in_ms))
        .out_ms(acceptance.out_ms.unwrap_or(suggestion.out_ms))
        .title(
            acceptance
                .title
                .clone()
                .unwrap_or_else(|| suggestion.title.clone()),
        )
        .maybe_created_by(acceptance.created_by)
        .created_at(now)
        .build();
    let clip = clips::insert_in(&mut tx, session_id, &new).await?;
    let sql = format!(
        "UPDATE clip_suggestions SET state = 'accepted', clip_id = ?, updated_at = ?
         WHERE id = ? RETURNING {COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(clip.id)
        .bind(now)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    retention::unpin(&mut tx, &pin_owner(id)).await?;
    tx.commit().await?;
    Ok(AcceptOutcome::Accepted {
        suggestion: Box::new(Suggestion::from_row(&row)?.in_view(session_id, offset)),
        clip: Box::new(clip),
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum DismissOutcome {
    Dismissed(Box<Suggestion>),
    NotFound,
    NotPending(Box<Suggestion>),
}

/// 丢弃：记为 `dismissed` 并撤销引用（支持从合并场次视图丢弃成员场次候选）。之后重跑时与它重复的候选不再给出。
pub async fn dismiss(
    pool: &ConnectionPool,
    session_id: i64,
    id: i64,
    now: i64,
) -> sqlx::Result<DismissOutcome> {
    let _lifecycle = retention::MEDIA_LIFECYCLE.read().await;
    let mut tx = pool.begin().await?;
    let select_sql = format!(
        "SELECT {COLUMNS}, COALESCE((SELECT offset_ms FROM session_group_members
             WHERE group_session_id = ?2 AND source_session_id = clip_suggestions.session_id), 0) AS view_offset
         FROM clip_suggestions
         WHERE id = ?1 AND (session_id = ?2 OR session_id IN
             (SELECT source_session_id FROM session_group_members WHERE group_session_id = ?2))"
    );
    let Some(row) = sqlx::query(&select_sql)
        .bind(id)
        .bind(session_id)
        .fetch_optional(&mut *tx)
        .await?
    else {
        return Ok(DismissOutcome::NotFound);
    };
    let offset: i64 = row.try_get("view_offset")?;
    let current = Suggestion::from_row(&row)?.in_view(session_id, offset);
    if current.state != SuggestionState::Pending {
        return Ok(DismissOutcome::NotPending(Box::new(current)));
    }
    let update_sql = format!(
        "UPDATE clip_suggestions SET state = 'dismissed', updated_at = ?
         WHERE id = ? AND state = 'pending' RETURNING {COLUMNS}"
    );
    let updated = sqlx::query(&update_sql)
        .bind(now)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    retention::unpin(&mut tx, &pin_owner(id)).await?;
    tx.commit().await?;
    Ok(DismissOutcome::Dismissed(Box::new(
        Suggestion::from_row(&updated)?.in_view(session_id, offset),
    )))
}

/// 建了 72 小时还没处理的候选记为 `expired` 并撤销引用。返回几条。
pub async fn expire(pool: &ConnectionPool, now: i64) -> sqlx::Result<u64> {
    let mut tx = pool.begin().await?;
    let expired: Vec<i64> = sqlx::query_scalar(
        "UPDATE clip_suggestions SET state = 'expired', updated_at = ?
         WHERE state = 'pending' AND created_at <= ? RETURNING id",
    )
    .bind(now)
    .bind(now.saturating_sub(EXPIRE_AFTER_MS))
    .fetch_all(&mut *tx)
    .await?;
    for id in &expired {
        retention::unpin(&mut tx, &pin_owner(*id)).await?;
    }
    tx.commit().await?;
    Ok(expired.len() as u64)
}

#[cfg(test)]
mod tests;
