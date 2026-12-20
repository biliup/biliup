use crate::UploadLine;
use crate::server::api::renders::sandbox_media_response;
use crate::server::common::upload::{build_studio, submit_to_bilibili, upload};
use crate::server::common::upload_observation::{NewTask, UploadObservations};
use crate::server::common::util::Recorder;
use crate::server::config::Config;
use crate::server::errors::{ApiError, AppError, report_to_response};
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::models::StreamerInfo;
use crate::server::infrastructure::models::upload_streamer::UploadStreamer;
use crate::server::vod::{CreateVodTaskRequest, VodDownloadManager, VodManagerError, VodTaskView};
use axum::Json;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use biliup::downloader::vod::{VodError, VodInfo, VodPlatformMeta, supported_vod_platforms};
use chrono::Utc;
use clap::ValueEnum;
use error_stack::{Report, ResultExt};
use ormlite::Model;
use serde::Deserialize;
use serde_json::json;
use std::sync::{Arc, RwLock};
use tower::ServiceExt;
use tower_http::services::ServeFile;
use tracing::info;

#[derive(Debug, Default, Deserialize)]
pub struct ProbeRequest {
    pub url: String,
    #[serde(default)]
    pub page: Option<usize>,
    #[serde(default)]
    pub cookie: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DeleteTaskQuery {
    #[serde(default)]
    pub delete_file: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct FileQuery {
    #[serde(default)]
    pub download: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UploadTaskRequest {
    pub template_id: i64,
    #[serde(default)]
    pub title: Option<String>,
}

fn parse_truthy(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn manager_error_response(err: VodManagerError) -> Response {
    let status = match &err {
        VodManagerError::BadRequest(_) => StatusCode::BAD_REQUEST,
        VodManagerError::NotFound(_) => StatusCode::NOT_FOUND,
        VodManagerError::Conflict(_) => StatusCode::CONFLICT,
        VodManagerError::Vod(VodError::UnsupportedUrl(_))
        | VodManagerError::Vod(VodError::FormatNotFound(_)) => StatusCode::BAD_REQUEST,
        VodManagerError::Vod(VodError::LoginRequired(_)) => StatusCode::UNPROCESSABLE_ENTITY,
        VodManagerError::Vod(_) => StatusCode::BAD_GATEWAY,
        VodManagerError::Db(_) | VodManagerError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(ApiError::new(err.to_string()))).into_response()
}

pub async fn get_platforms() -> Json<Vec<VodPlatformMeta>> {
    Json(supported_vod_platforms())
}

pub async fn probe(
    State(vod): State<Arc<VodDownloadManager>>,
    Json(req): Json<ProbeRequest>,
) -> Result<Json<VodInfo>, Response> {
    vod.probe(&req.url, req.page, req.cookie.as_deref())
        .await
        .map(Json)
        .map_err(manager_error_response)
}

pub async fn list_tasks(
    State(vod): State<Arc<VodDownloadManager>>,
) -> Result<Json<Vec<VodTaskView>>, Response> {
    vod.list_tasks()
        .await
        .map(Json)
        .map_err(manager_error_response)
}

pub async fn create_task(
    State(vod): State<Arc<VodDownloadManager>>,
    Json(req): Json<CreateVodTaskRequest>,
) -> Result<(StatusCode, Json<VodTaskView>), Response> {
    let task = vod.create_task(req).await.map_err(manager_error_response)?;
    Ok((StatusCode::CREATED, Json(task)))
}

pub async fn get_task(
    State(vod): State<Arc<VodDownloadManager>>,
    Path(id): Path<i64>,
) -> Result<Json<VodTaskView>, Response> {
    vod.get_task(id)
        .await
        .map(Json)
        .map_err(manager_error_response)
}

pub async fn cancel_task(
    State(vod): State<Arc<VodDownloadManager>>,
    Path(id): Path<i64>,
) -> Result<Json<VodTaskView>, Response> {
    vod.cancel_task(id)
        .await
        .map(Json)
        .map_err(manager_error_response)
}

pub async fn retry_task(
    State(vod): State<Arc<VodDownloadManager>>,
    Path(id): Path<i64>,
) -> Result<Json<VodTaskView>, Response> {
    vod.retry_task(id)
        .await
        .map(Json)
        .map_err(manager_error_response)
}

pub async fn delete_task(
    State(vod): State<Arc<VodDownloadManager>>,
    Path(id): Path<i64>,
    Query(query): Query<DeleteTaskQuery>,
) -> Result<StatusCode, Response> {
    let delete_file = parse_truthy(query.delete_file.as_deref());
    vod.delete_task(id, delete_file)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(manager_error_response)
}

pub async fn serve_task_file(
    State(vod): State<Arc<VodDownloadManager>>,
    Path(id): Path<i64>,
    Query(query): Query<FileQuery>,
    request: Request,
) -> Response {
    let record = match vod.get_task_record(id).await {
        Ok(record) => record,
        Err(err) => return manager_error_response(err),
    };
    let Some(output_path) = record.output_path.as_deref().filter(|s| !s.trim().is_empty()) else {
        return manager_error_response(VodManagerError::NotFound("下载文件尚不可用".into()));
    };
    let canonical = match vod.resolve_task_file(output_path) {
        Ok(path) => path,
        Err(err) => return manager_error_response(err),
    };
    let file_name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("vod-{id}.{}", record.ext));
    let mut response = ServeFile::new(&canonical)
        .oneshot(request)
        .await
        .into_response();
    if parse_truthy(query.download.as_deref()) {
        let disposition = format!(
            "attachment; filename*=UTF-8''{}",
            urlencoding::encode(&file_name)
        );
        if let Ok(value) = HeaderValue::from_str(&disposition) {
            response
                .headers_mut()
                .insert(header::CONTENT_DISPOSITION, value);
        }
    }
    sandbox_media_response(response)
}

pub async fn upload_task(
    State(vod): State<Arc<VodDownloadManager>>,
    State(pool): State<ConnectionPool>,
    State(config): State<Arc<RwLock<Config>>>,
    State(observations): State<Arc<UploadObservations>>,
    Path(id): Path<i64>,
    Json(req): Json<UploadTaskRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), Response> {
    let record = vod
        .get_task_record(id)
        .await
        .map_err(manager_error_response)?;
    if record.status != "completed" {
        return Err(manager_error_response(VodManagerError::Conflict(
            "只有已完成的下载任务才能投稿".into(),
        )));
    }
    let output_path = record
        .output_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            manager_error_response(VodManagerError::NotFound("下载文件不存在".into()))
        })?;
    let file_path = vod
        .resolve_task_file(output_path)
        .map_err(manager_error_response)?;

    let upload_config = UploadStreamer::select()
        .where_("id = ?")
        .bind(req.template_id)
        .fetch_optional(&pool)
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(ApiError::new("上传模板不存在".into())),
            )
                .into_response()
        })?;
    if upload_config.is_noop_uploader() {
        return Err(manager_error_response(VodManagerError::BadRequest(
            "该投稿模板的上传器为 Noop，无法提交投稿".into(),
        )));
    }

    let (line, limit, submit_api, proxy) = {
        let cfg = config.read().unwrap();
        let line = UploadLine::from_str(&cfg.lines, true).ok();
        let limit = cfg.threads;
        let submit_api = cfg.submit_api.clone();
        let proxy = cfg.effective_proxy().map(ToOwned::to_owned);
        (line, limit, submit_api, proxy)
    };

    let override_title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let task_title = override_title
        .as_deref()
        .unwrap_or(&record.title)
        .to_string();

    let guard = observations.register(NewTask {
        source: "manual",
        scheduler_group: "manual",
        title: &task_title,
        streamer_name: record.uploader.as_deref(),
        session_id: None,
        template_name: Some(&upload_config.template_name),
        fifo: false,
    });
    let file_size = tokio::fs::metadata(&file_path)
        .await
        .ok()
        .map(|m| m.len());
    let file_name = file_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    guard.observation().prepare_files(vec![(file_name, file_size)]);

    let files = vec![file_path];
    let uploader_name = record
        .uploader
        .clone()
        .unwrap_or_else(|| upload_config.template_name.clone());
    let vod_title = record.title.clone();
    let vod_url = record.url.clone();

    tokio::spawn(async move {
        let result = guard
            .scope(async {
                guard.observation().phase("initializing");
                let (bilibili, videos) = upload(
                    upload_config
                        .user_cookie
                        .as_deref()
                        .unwrap_or("cookies.json"),
                    proxy.as_deref(),
                    line,
                    &files,
                    limit as usize,
                )
                .await?;
                if !videos.is_empty() {
                    let recorder = Recorder::new(
                        upload_config.title.clone(),
                        StreamerInfo::new(
                            &uploader_name,
                            &vod_title,
                            &vod_url,
                            Utc::now(),
                            "",
                        ),
                    );
                    let mut studio =
                        build_studio(&upload_config, &bilibili, videos, &recorder).await?;
                    if let Some(custom_title) = override_title.as_deref() {
                        studio.title = custom_title.to_string();
                    }
                    guard.observation().title(&studio.title);
                    submit_to_bilibili(&bilibili, &studio, submit_api.as_deref()).await?;
                    info!(task_id = id, template_id = upload_config.id, "VOD 视频上传投稿成功");
                }
                Ok::<_, Report<AppError>>(())
            })
            .await;
        guard.finish_result(&result);
        if result.is_err() {
            tracing::error!(task_id = id, template_id = upload_config.id, "VOD 视频上传投稿失败");
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "message": "已加入上传队列",
        })),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::vod::store::{self, NewVodTaskRecord};
    use axum::Router;
    use axum::body::Body;
    use axum::routing::get;

    #[tokio::test]
    async fn serve_task_file_confines_paths_and_sets_attachment_header() {
        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let outside = dir.path().join("outside.mp4");
        std::fs::write(&outside, b"nope").unwrap();
        let inside = downloads.join("sample.mp4");
        std::fs::write(&inside, b"hello-vod").unwrap();

        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let config = Arc::new(RwLock::new(Config {
            recording_dir: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }));
        let vod = Arc::new(VodDownloadManager::new(pool.clone(), config));

        let good = store::insert_task(
            &pool,
            &NewVodTaskRecord {
                url: "https://example.invalid/v1".into(),
                platform: "direct".into(),
                title: "sample".into(),
                uploader: None,
                cover_url: None,
                duration_secs: None,
                page_index: None,
                format_id: "best".into(),
                format_label: "默认画质".into(),
                ext: "mp4".into(),
                status: "completed".into(),
                total_bytes: Some(9),
            },
        )
        .await
        .unwrap();
        store::mark_completed(&pool, good.id, inside.to_str().unwrap(), 9)
            .await
            .unwrap();

        let bad = store::insert_task(
            &pool,
            &NewVodTaskRecord {
                url: "https://example.invalid/v2".into(),
                platform: "direct".into(),
                title: "escape".into(),
                uploader: None,
                cover_url: None,
                duration_secs: None,
                page_index: None,
                format_id: "best".into(),
                format_label: "默认画质".into(),
                ext: "mp4".into(),
                status: "completed".into(),
                total_bytes: Some(4),
            },
        )
        .await
        .unwrap();
        store::mark_completed(&pool, bad.id, outside.to_str().unwrap(), 4)
            .await
            .unwrap();

        let app = Router::new()
            .route("/v1/vod/tasks/{id}/file", get(serve_task_file))
            .with_state(vod);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/vod/tasks/{}/file?download=1", good.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cd = resp
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(cd.starts_with("attachment; filename*=UTF-8''sample.mp4"), "{cd}");
        assert!(resp.headers().contains_key(header::CONTENT_SECURITY_POLICY));

        let blocked = app
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/vod/tasks/{}/file", bad.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn get_platforms_returns_registered_vod_platforms() {
        let Json(platforms) = get_platforms().await;
        assert!(platforms.iter().any(|p| p.id == "bilibili"));
        assert!(platforms.iter().any(|p| p.id == "direct"));
    }
}
