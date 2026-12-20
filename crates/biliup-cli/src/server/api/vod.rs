use crate::UploadLine;
use crate::server::api::access::Caller;
use crate::server::api::renders::sandbox_media_response;
use crate::server::common::upload::{build_studio, submit_to_bilibili, upload};
use crate::server::common::upload_observation::{NewTask, UploadObservations};
use crate::server::common::util::Recorder;
use crate::server::config::Config;
use crate::server::errors::{ApiError, AppError, report_to_response};
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::models::StreamerInfo;
use crate::server::infrastructure::models::upload_streamer::UploadStreamer;
use crate::server::infrastructure::permissions::Permission;
use crate::server::vod::{CreateVodTaskRequest, VodDownloadManager, VodManagerError, VodTaskView};
use axum::Json;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use biliup::bilibili::Video;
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

#[derive(Default, Deserialize)]
pub struct ProbeRequest {
    pub url: String,
    #[serde(default)]
    pub page: Option<usize>,
    #[serde(default)]
    pub cookie: Option<String>,
}

impl std::fmt::Debug for ProbeRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeRequest")
            .field("url", &self.url)
            .field("page", &self.page)
            .field(
                "has_cookie",
                &self.cookie.as_deref().is_some_and(|s| !s.trim().is_empty()),
            )
            .finish()
    }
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

fn redact_task_view(mut view: VodTaskView, can_edit_config: bool) -> VodTaskView {
    if !can_edit_config {
        view.output_path = None;
    }
    view
}

pub(crate) fn sanitize_upload_override_title(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == '\r' || ch == '\n' || ch == '\t' {
            cleaned.push(' ');
        } else if !ch.is_control() {
            cleaned.push(ch);
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(Video::truncate_title(trimmed, 80))
    }
}

pub async fn get_platforms() -> Json<Vec<VodPlatformMeta>> {
    Json(supported_vod_platforms())
}

pub async fn probe(
    State(vod): State<Arc<VodDownloadManager>>,
    Json(req): Json<ProbeRequest>,
) -> Result<Json<VodInfo>, Response> {
    let mut info = vod
        .probe(&req.url, req.page, req.cookie.as_deref())
        .await
        .map_err(manager_error_response)?;
    for fmt in &mut info.formats {
        fmt.headers.clear();
    }
    Ok(Json(info))
}

pub async fn list_tasks(
    caller: Caller,
    State(vod): State<Arc<VodDownloadManager>>,
) -> Result<Json<Vec<VodTaskView>>, Response> {
    let can_edit_config = caller.can(Permission::ConfigEdit);
    vod.list_tasks()
        .await
        .map(|tasks| {
            Json(
                tasks
                    .into_iter()
                    .map(|t| redact_task_view(t, can_edit_config))
                    .collect(),
            )
        })
        .map_err(manager_error_response)
}

pub async fn create_task(
    caller: Caller,
    State(vod): State<Arc<VodDownloadManager>>,
    Json(req): Json<CreateVodTaskRequest>,
) -> Result<(StatusCode, Json<VodTaskView>), Response> {
    let can_edit_config = caller.can(Permission::ConfigEdit);
    let task = vod.create_task(req).await.map_err(manager_error_response)?;
    Ok((
        StatusCode::CREATED,
        Json(redact_task_view(task, can_edit_config)),
    ))
}

pub async fn get_task(
    caller: Caller,
    State(vod): State<Arc<VodDownloadManager>>,
    Path(id): Path<i64>,
) -> Result<Json<VodTaskView>, Response> {
    let can_edit_config = caller.can(Permission::ConfigEdit);
    vod.get_task(id)
        .await
        .map(|task| Json(redact_task_view(task, can_edit_config)))
        .map_err(manager_error_response)
}

pub async fn cancel_task(
    caller: Caller,
    State(vod): State<Arc<VodDownloadManager>>,
    Path(id): Path<i64>,
) -> Result<Json<VodTaskView>, Response> {
    let can_edit_config = caller.can(Permission::ConfigEdit);
    vod.cancel_task(id)
        .await
        .map(|task| Json(redact_task_view(task, can_edit_config)))
        .map_err(manager_error_response)
}

pub async fn retry_task(
    caller: Caller,
    State(vod): State<Arc<VodDownloadManager>>,
    Path(id): Path<i64>,
) -> Result<Json<VodTaskView>, Response> {
    let can_edit_config = caller.can(Permission::ConfigEdit);
    vod.retry_task(id)
        .await
        .map(|task| Json(redact_task_view(task, can_edit_config)))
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
    if record.status != "completed" {
        return manager_error_response(VodManagerError::Conflict(
            "下载尚未完成，文件暂不可用".into(),
        ));
    }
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
    let ascii_ext: String = canonical
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or(&record.ext)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    let ascii_ext = if ascii_ext.is_empty() {
        "mp4"
    } else {
        &ascii_ext
    };
    let mut response = ServeFile::new(&canonical)
        .oneshot(request)
        .await
        .into_response();
    if parse_truthy(query.download.as_deref()) {
        let disposition = format!(
            "attachment; filename=\"vod-{id}.{ascii_ext}\"; filename*=UTF-8''{}",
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

    let cookie_file = upload_config
        .user_cookie
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("cookies.json")
        .to_string();
    if !tokio::fs::metadata(std::path::Path::new(&cookie_file))
        .await
        .is_ok_and(|m| m.is_file())
    {
        return Err(manager_error_response(VodManagerError::BadRequest(format!(
            "B 站登录凭据文件不存在（{cookie_file}），请先在账号管理中扫码登录"
        ))));
    }

    let (line, limit, submit_api, proxy) = {
        let cfg = config.read().unwrap();
        let line = UploadLine::from_str(&cfg.lines, true).ok();
        let limit = cfg.threads;
        let submit_api = cfg.submit_api.clone();
        let proxy = cfg.effective_proxy().map(ToOwned::to_owned);
        (line, limit, submit_api, proxy)
    };

    let override_title = sanitize_upload_override_title(req.title.as_deref());
    let task_title = override_title
        .clone()
        .unwrap_or_else(|| Video::truncate_title(&record.title, 80));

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
                    &cookie_file,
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
        assert_eq!(
            cd,
            format!(
                "attachment; filename=\"vod-{}.mp4\"; filename*=UTF-8''sample.mp4",
                good.id
            )
        );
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

    #[tokio::test]
    async fn serve_task_file_rejects_incomplete_tasks_with_409_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let half_muxed = downloads.join("muxing_now.mp4");
        std::fs::write(&half_muxed, b"partial-mux").unwrap();

        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let config = Arc::new(RwLock::new(Config {
            recording_dir: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }));
        let vod = Arc::new(VodDownloadManager::new(pool.clone(), config));

        let muxing = store::insert_task(
            &pool,
            &NewVodTaskRecord {
                url: "https://example.invalid/v_mux".into(),
                platform: "direct".into(),
                title: "muxing_now".into(),
                uploader: None,
                cover_url: None,
                duration_secs: None,
                page_index: None,
                format_id: "best".into(),
                format_label: "默认画质".into(),
                ext: "mp4".into(),
                status: "muxing".into(),
                total_bytes: Some(11),
            },
        )
        .await
        .unwrap();
        store::set_output_path(&pool, muxing.id, half_muxed.to_str().unwrap())
            .await
            .unwrap();

        let app = Router::new()
            .route("/v1/vod/tasks/{id}/file", get(serve_task_file))
            .with_state(vod);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/vod/tasks/{}/file", muxing.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn probe_strips_format_headers_and_redacts_output_path_for_non_admin() {
        use crate::server::infrastructure::permissions::Role;
        use crate::server::infrastructure::policy::Subject;
        use axum::routing::post;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let config = Arc::new(RwLock::new(Config {
            recording_dir: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }));
        let vod = Arc::new(VodDownloadManager::new(pool.clone(), config));
        vod.set_allow_private_urls_for_test(true);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 32\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });

        // ProbeRequest Debug redacts cookie.
        let req_dbg = ProbeRequest {
            url: format!("http://{addr}/secret.mp4"),
            page: None,
            cookie: Some("sid=super_secret_cookie".into()),
        };
        assert!(!format!("{req_dbg:?}").contains("super_secret_cookie"));

        let app = Router::new()
            .route("/v1/vod/probe", post(probe))
            .with_state(Arc::clone(&vod));

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/vod/probe")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "url": format!("http://{addr}/secret.mp4"),
                            "cookie": "sid=super_secret_cookie"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body_str = String::from_utf8_lossy(&body_bytes);
        assert!(
            !body_str.contains("super_secret_cookie"),
            "probe response leaked cookie header: {body_str}"
        );
        let parsed: VodInfo = serde_json::from_slice(&body_bytes).unwrap();
        assert!(parsed.formats.iter().all(|f| f.headers.is_empty()));

        // Gate VodTaskView.output_path on Permission::ConfigEdit (Admin sees it, Operator/Viewer get None).
        let row = store::insert_task(
            &pool,
            &NewVodTaskRecord {
                url: "https://example.invalid/v".into(),
                platform: "direct".into(),
                title: "demo".into(),
                uploader: None,
                cover_url: None,
                duration_secs: None,
                page_index: None,
                format_id: "best".into(),
                format_label: "默认画质".into(),
                ext: "mp4".into(),
                status: "completed".into(),
                total_bytes: Some(10),
            },
        )
        .await
        .unwrap();
        store::mark_completed(&pool, row.id, "/host/private/downloads/demo.mp4", 10)
            .await
            .unwrap();

        let raw_view = vod.get_task(row.id).await.unwrap();
        let operator_subject = Subject::user(2, Role::Operator);
        let viewer_subject = Subject::user(3, Role::Viewer);
        let admin_caller = Caller::unrestricted();
        assert!(!operator_subject.can(Permission::ConfigEdit));
        assert!(!viewer_subject.can(Permission::ConfigEdit));
        assert!(admin_caller.can(Permission::ConfigEdit));

        let operator_view = redact_task_view(
            raw_view.clone(),
            operator_subject.can(Permission::ConfigEdit),
        );
        let admin_view = redact_task_view(raw_view, admin_caller.can(Permission::ConfigEdit));
        assert!(operator_view.output_path.is_none());
        assert_eq!(operator_view.file_name.as_deref(), Some("demo.mp4"));
        assert_eq!(
            admin_view.output_path.as_deref(),
            Some("/host/private/downloads/demo.mp4")
        );
    }

    #[tokio::test]
    async fn upload_task_validates_cookie_file_synchronously_and_truncates_80_char_titles() {
        use crate::server::infrastructure::models::upload_streamer::InsertUploadStreamer;
        use crate::server::infrastructure::repositories::upsert_upload_streamer_by_template_name;

        // 1. Title control-char stripping & 80-char truncation.
        let long_title = format!("  第一行\n第二行\x00{}  ", "超长标题测试字符".repeat(15));
        let cleaned = sanitize_upload_override_title(Some(&long_title)).unwrap();
        assert!(!cleaned.contains('\n') && !cleaned.contains('\0'));
        assert!(
            cleaned.chars().count() <= 80,
            "expected <= 80 chars, got {}",
            cleaned.chars().count()
        );
        assert!(sanitize_upload_override_title(Some("  \n\t  ")).is_none());

        // 2. Missing cookie file must return 400 Bad Request BEFORE registering UploadObservations!
        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let video_file = downloads.join("ready.mp4");
        std::fs::write(&video_file, b"mp4-content").unwrap();

        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let config = Arc::new(RwLock::new(Config {
            recording_dir: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }));
        let vod = Arc::new(VodDownloadManager::new(pool.clone(), config.clone()));
        let observations = UploadObservations::new(pool.clone());

        let task = store::insert_task(
            &pool,
            &NewVodTaskRecord {
                url: "https://www.bilibili.com/video/BV1xx411c7mD".into(),
                platform: "bilibili".into(),
                title: "Ready Video".into(),
                uploader: Some("UP".into()),
                cover_url: None,
                duration_secs: Some(10.0),
                page_index: None,
                format_id: "80".into(),
                format_label: "1080P".into(),
                ext: "mp4".into(),
                status: "completed".into(),
                total_bytes: Some(11),
            },
        )
        .await
        .unwrap();
        store::mark_completed(&pool, task.id, video_file.to_str().unwrap(), 11)
            .await
            .unwrap();

        let missing_cookie = dir.path().join("nonexistent_cookie.json");
        let tpl = upsert_upload_streamer_by_template_name(
            &pool,
            InsertUploadStreamer {
                id: None,
                template_name: "tpl1".into(),
                user_cookie: Some(missing_cookie.to_string_lossy().into_owned()),
                tags: vec!["test".into()],
                ..serde_json::from_value(json!({
                    "template_name": "tpl1",
                    "tags": ["test"]
                }))
                .unwrap()
            },
        )
        .await
        .unwrap();

        let res = upload_task(
            State(vod),
            State(pool),
            State(config),
            State(Arc::clone(&observations)),
            Path(task.id),
            Json(UploadTaskRequest {
                template_id: tpl.id,
                title: Some(long_title),
            }),
        )
        .await;

        let err_resp = res.expect_err("missing cookie file must fail synchronously before 202");
        assert_eq!(err_resp.status(), StatusCode::BAD_REQUEST);

        let queue = observations.list(None, None, 10, 0, false).await;
        assert_eq!(
            queue.total, 0,
            "missing cookie file must not register phantom UploadObservations task"
        );
    }
}
