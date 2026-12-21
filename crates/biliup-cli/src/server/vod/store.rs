use crate::server::infrastructure::connection_pool::ConnectionPool;
use chrono::{SecondsFormat, Utc};
use sqlx::FromRow;

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct VodTaskRecord {
    pub id: i64,
    pub url: String,
    pub platform: String,
    pub title: String,
    pub uploader: Option<String>,
    pub cover_url: Option<String>,
    pub duration_secs: Option<f64>,
    pub page_index: Option<i64>,
    pub format_id: String,
    pub format_label: String,
    pub ext: String,
    pub status: String,
    pub downloaded_bytes: i64,
    pub total_bytes: Option<i64>,
    pub output_path: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewVodTaskRecord {
    pub url: String,
    pub platform: String,
    pub title: String,
    pub uploader: Option<String>,
    pub cover_url: Option<String>,
    pub duration_secs: Option<f64>,
    pub page_index: Option<usize>,
    pub format_id: String,
    pub format_label: String,
    pub ext: String,
    pub status: String,
    pub total_bytes: Option<u64>,
}

pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub async fn insert_task(
    pool: &ConnectionPool,
    new: &NewVodTaskRecord,
) -> Result<VodTaskRecord, sqlx::Error> {
    let now = now_rfc3339();
    let page_index = new.page_index.map(|p| p as i64);
    let total_bytes = new.total_bytes.map(|b| i64::try_from(b).unwrap_or(i64::MAX));
    let id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO vod_downloads (
            url, platform, title, uploader, cover_url, duration_secs, page_index,
            format_id, format_label, ext, status, downloaded_bytes, total_bytes,
            output_path, error, created_at, updated_at, completed_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, NULL, NULL, ?, ?, NULL)
        RETURNING id",
    )
    .bind(&new.url)
    .bind(&new.platform)
    .bind(&new.title)
    .bind(&new.uploader)
    .bind(&new.cover_url)
    .bind(new.duration_secs)
    .bind(page_index)
    .bind(&new.format_id)
    .bind(&new.format_label)
    .bind(&new.ext)
    .bind(&new.status)
    .bind(total_bytes)
    .bind(&now)
    .bind(&now)
    .fetch_one(pool)
    .await?;

    get_task(pool, id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)
}

pub async fn list_tasks(pool: &ConnectionPool) -> Result<Vec<VodTaskRecord>, sqlx::Error> {
    sqlx::query_as::<_, VodTaskRecord>(
        "SELECT id, url, platform, title, uploader, cover_url, duration_secs, page_index,
                format_id, format_label, ext, status, downloaded_bytes, total_bytes,
                output_path, error, created_at, updated_at, completed_at
         FROM vod_downloads
         ORDER BY created_at DESC, id DESC",
    )
    .fetch_all(pool)
    .await
}

pub async fn get_task(
    pool: &ConnectionPool,
    id: i64,
) -> Result<Option<VodTaskRecord>, sqlx::Error> {
    sqlx::query_as::<_, VodTaskRecord>(
        "SELECT id, url, platform, title, uploader, cover_url, duration_secs, page_index,
                format_id, format_label, ext, status, downloaded_bytes, total_bytes,
                output_path, error, created_at, updated_at, completed_at
         FROM vod_downloads
         WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

pub async fn delete_task(pool: &ConnectionPool, id: i64) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM vod_downloads WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn recover_stale_tasks(
    pool: &ConnectionPool,
    message: &str,
) -> Result<u64, sqlx::Error> {
    let now = now_rfc3339();
    let result = sqlx::query(
        "UPDATE vod_downloads
         SET status = 'failed', error = ?, updated_at = ?
         WHERE status IN ('queued', 'probing', 'downloading', 'muxing')",
    )
    .bind(message)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
pub async fn update_status(
    pool: &ConnectionPool,
    id: i64,
    status: &str,
    error: Option<&str>,
) -> Result<(), sqlx::Error> {
    let now = now_rfc3339();
    let completed_at = (status == "completed").then_some(now.as_str());
    sqlx::query(
        "UPDATE vod_downloads
         SET status = ?, error = ?, updated_at = ?,
             completed_at = COALESCE(?, completed_at)
         WHERE id = ?",
    )
    .bind(status)
    .bind(error)
    .bind(&now)
    .bind(completed_at)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn update_status_if_not_canceled(
    pool: &ConnectionPool,
    id: i64,
    status: &str,
    error: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let now = now_rfc3339();
    let completed_at = (status == "completed").then_some(now.as_str());
    let result = sqlx::query(
        "UPDATE vod_downloads
         SET status = ?, error = ?, updated_at = ?,
             completed_at = COALESCE(?, completed_at)
         WHERE id = ? AND status NOT IN ('canceled', 'cancelled', 'completed')",
    )
    .bind(status)
    .bind(error)
    .bind(&now)
    .bind(completed_at)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn mark_canceled(pool: &ConnectionPool, id: i64) -> Result<bool, sqlx::Error> {
    let now = now_rfc3339();
    let result = sqlx::query(
        "UPDATE vod_downloads
         SET status = 'canceled', error = NULL, updated_at = ?
         WHERE id = ? AND status != 'completed'",
    )
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn update_progress(
    pool: &ConnectionPool,
    id: i64,
    status: &str,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
) -> Result<bool, sqlx::Error> {
    if !matches!(status, "queued" | "probing" | "downloading" | "muxing") {
        return Ok(false);
    }
    let now = now_rfc3339();
    let dl = i64::try_from(downloaded_bytes).unwrap_or(i64::MAX);
    let total = total_bytes.map(|b| i64::try_from(b).unwrap_or(i64::MAX));
    let result = sqlx::query(
        "UPDATE vod_downloads
         SET status = ?, downloaded_bytes = ?, total_bytes = COALESCE(?, total_bytes), updated_at = ?
         WHERE id = ? AND status IN ('queued', 'probing', 'downloading', 'muxing')",
    )
    .bind(status)
    .bind(dl)
    .bind(total)
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

#[allow(clippy::too_many_arguments)]
pub async fn update_metadata_after_probe(
    pool: &ConnectionPool,
    id: i64,
    platform: &str,
    title: &str,
    uploader: Option<&str>,
    cover_url: Option<&str>,
    duration_secs: Option<f64>,
    page_index: Option<usize>,
    format_id: &str,
    format_label: &str,
    ext: &str,
    total_bytes: Option<u64>,
) -> Result<(), sqlx::Error> {
    let now = now_rfc3339();
    let page = page_index.map(|p| p as i64);
    let total = total_bytes.map(|b| i64::try_from(b).unwrap_or(i64::MAX));
    sqlx::query(
        "UPDATE vod_downloads
         SET platform = ?, title = ?, uploader = ?, cover_url = ?, duration_secs = ?,
             page_index = ?, format_id = ?, format_label = ?, ext = ?, total_bytes = ?,
             updated_at = ?
         WHERE id = ?",
    )
    .bind(platform)
    .bind(title)
    .bind(uploader)
    .bind(cover_url)
    .bind(duration_secs)
    .bind(page)
    .bind(format_id)
    .bind(format_label)
    .bind(ext)
    .bind(total)
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_output_path(
    pool: &ConnectionPool,
    id: i64,
    output_path: &str,
) -> Result<(), sqlx::Error> {
    let now = now_rfc3339();
    sqlx::query(
        "UPDATE vod_downloads
         SET output_path = ?, updated_at = ?
         WHERE id = ?",
    )
    .bind(output_path)
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_completed(
    pool: &ConnectionPool,
    id: i64,
    output_path: &str,
    bytes_written: u64,
) -> Result<bool, sqlx::Error> {
    let now = now_rfc3339();
    let bytes = i64::try_from(bytes_written).unwrap_or(i64::MAX);
    let ext = std::path::Path::new(output_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let result = sqlx::query(
        "UPDATE vod_downloads
         SET status = 'completed', output_path = ?, ext = COALESCE(?, ext),
             downloaded_bytes = ?, total_bytes = ?,
             error = NULL, updated_at = ?, completed_at = ?
         WHERE id = ? AND status NOT IN ('canceled', 'cancelled', 'failed')",
    )
    .bind(output_path)
    .bind(ext)
    .bind(bytes)
    .bind(bytes)
    .bind(&now)
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn reset_for_retry(pool: &ConnectionPool, id: i64) -> Result<bool, sqlx::Error> {
    let now = now_rfc3339();
    let result = sqlx::query(
        "UPDATE vod_downloads
         SET status = 'queued', downloaded_bytes = 0, error = NULL,
             completed_at = NULL, updated_at = ?
         WHERE id = ? AND status IN ('failed', 'canceled', 'cancelled')",
    )
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}
