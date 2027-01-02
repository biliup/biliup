//! Unified upload observations; access is registered as `file.view`.
use crate::server::infrastructure::service_register::ServiceRegister;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

#[derive(Default, Deserialize)]
pub struct ListQuery {
    pub source: Option<String>,
    pub state: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    #[serde(default)]
    pub include_files: bool,
}
pub async fn list(
    State(services): State<ServiceRegister>,
    Query(query): Query<ListQuery>,
) -> Response {
    Json(
        services
            .upload_observations
            .list(
                query.source.as_deref(),
                query.state.as_deref(),
                query.limit.unwrap_or(50).clamp(1, 200),
                query.offset.unwrap_or(0),
                query.include_files,
            )
            .await,
    )
    .into_response()
}
pub async fn detail(State(services): State<ServiceRegister>, Path(id): Path<String>) -> Response {
    match services.upload_observations.detail(&id).await {
        Ok(Some(task)) => Json(task).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "上传任务不存在").into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "读取上传任务历史失败").into_response(),
    }
}

/// 删除一条已结束任务的记录（含文件明细）。运行中、被引用或带投稿回执的任务不允许删除。
pub async fn delete_record(
    State(services): State<ServiceRegister>,
    Path(id): Path<String>,
) -> Response {
    match services.upload_observations.delete_record(&id).await {
        Ok(true) => Json(json!({ "deleted": id })).into_response(),
        Ok(false) => (
            StatusCode::CONFLICT,
            "任务尚未结束、仍被引用或已有投稿回执，不能删除记录",
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "删除上传任务记录失败",
        )
            .into_response(),
    }
}
