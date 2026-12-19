//! `GET /v1/sessions/{id}/danmaku-density`（`file.view`）：这一场的弹幕密度（10 秒一桶）、基线与高峰，
//! 给回看页画曲线。生成过候选的用当时存下的结果，没有就现读弹幕 XML 算；一个弹幕文件都读不到时为空。

use crate::server::auto_clip::danmaku::{self, Density};
use crate::server::auto_clip::files::SessionFiles;
use crate::server::auto_clip::runner;
use crate::server::errors::ApiError;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::workbench::store;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

const MAX_CACHED_DENSITIES: usize = 64;

type SegmentStamp = (i64, i64, String, Option<String>, i64, Option<i64>);
type DensityCacheKey = (i64, String, Option<i64>, i64, Vec<SegmentStamp>);

fn density_cache() -> &'static Mutex<VecDeque<(DensityCacheKey, Density)>> {
    static CACHE: OnceLock<Mutex<VecDeque<(DensityCacheKey, Density)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn get_cached_density(key: &DensityCacheKey) -> Option<Density> {
    let mut cache = density_cache().lock().unwrap_or_else(|e| e.into_inner());
    let pos = cache.iter().position(|(k, _)| k == key)?;
    let entry = cache.remove(pos)?;
    let density = entry.1.clone();
    cache.push_back(entry);
    Some(density)
}

fn put_cached_density(key: DensityCacheKey, density: Density) {
    let mut cache = density_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = cache.iter().position(|(k, _)| k == &key) {
        cache.remove(pos);
    }
    if cache.len() >= MAX_CACHED_DENSITIES {
        cache.pop_front();
    }
    cache.push_back((key, density));
}

pub(crate) fn internal_error(error: impl std::fmt::Display) -> (StatusCode, Json<ApiError>) {
    tracing::error!(%error, "读取弹幕密度失败");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ApiError::new("读取弹幕密度失败".to_string())),
    )
}

#[derive(Debug, Serialize)]
pub struct DanmakuDensity {
    pub density: Option<Density>,
}

pub async fn get_danmaku_density(
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
) -> Result<Json<DanmakuDensity>, (StatusCode, Json<ApiError>)> {
    let Some(session) = store::session(&pool, id).await.map_err(internal_error)? else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ApiError::new("场次不存在".to_string())),
        ));
    };
    let cache_key = if let Some(ended_at) = session.ended_at {
        let segments = store::session_segments(&pool, id)
            .await
            .map_err(internal_error)?;
        let stamps: Vec<SegmentStamp> = segments
            .into_iter()
            .map(|s| (s.id, s.session_id, s.path, s.danmaku_path, s.start_ms, s.end_ms))
            .collect();
        let key = (session.id, session.kind, session.started_at, ended_at, stamps);
        if let Some(cached) = get_cached_density(&key) {
            return Ok(Json(DanmakuDensity {
                density: Some(cached),
            }));
        }
        Some(key)
    } else {
        None
    };
    let density = match SessionFiles::new(&runner::root(), id).load_danmaku().await {
        Some(density) => Some(density),
        None => danmaku::session_density(&pool, id)
            .await
            .map_err(internal_error)?,
    };
    if let (Some(key), Some(resolved)) = (cache_key, density.as_ref()) {
        put_cached_density(key, resolved.clone());
    }
    Ok(Json(DanmakuDensity { density }))
}
