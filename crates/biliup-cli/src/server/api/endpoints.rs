use crate::server::api::access::Caller;
use crate::server::api::live_preview::direct_capability;
use crate::server::api::redact;
use crate::server::auto_clip::runner::streamer_opted_in;
use crate::server::common::recording_policy::{self, Rejection};
use crate::server::common::upload::{build_studio, submit_to_bilibili, upload};
use crate::server::common::upload_observation::{NewTask, UploadObservations};
use crate::server::common::util::Recorder;
use crate::server::config::Config;
use crate::server::core::download_manager::DownloadManager;
use crate::server::errors::{ApiError, AppError, report_to_response};
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::context::{Worker, WorkerStatus};
use crate::server::infrastructure::dto::{LivePreviewResponse, LiveStreamerResponse};
use crate::server::infrastructure::models::live_streamer::{InsertLiveStreamer, LiveStreamer};
use crate::server::infrastructure::models::upload_streamer::{
    InsertUploadStreamer, UploadStreamer,
};
use crate::server::infrastructure::models::{Configuration, FileItem, StreamerInfo};
use crate::server::infrastructure::permissions::Permission;
use crate::server::infrastructure::policy::{Field, Subject};
use crate::server::infrastructure::repositories::{
    delete_bilibili_cookie, get_all_streamer, register_bilibili_cookie,
};
use crate::server::infrastructure::service_register::ServiceRegister;
use crate::server::services::configuration::{ApplyConfigError, apply_config};
use crate::server::services::streamers::{
    AddStreamerError, add_streamer, delete_streamer, toggle_pause, update_streamer,
};
use crate::server::workbench;
use crate::{LogHandle, UploadLine};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use biliup::bilibili_api::library::write_private_file;
use biliup::credential::{Credential, save_login_info};
use biliup::uploader::credential::{LoginInfo, lock_credential_file};
use chrono::Utc;
use clap::ValueEnum;
use error_stack::{Report, ResultExt};
use ormlite::Model;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, UNIX_EPOCH};
use tokio::fs;
use tracing::{info, warn};

/// 主播当前被录制策略挡下的原因，供 `/v1/streamers` 覆盖状态字段。
///
/// 探测前就能判定的条件（录制时间范围）按当前时钟实时计算，不受监控循环节奏影响；
/// 需要房间标题才能判定的条件取最近一次探测的结论。
fn rejection_status(streamer: &LiveStreamer, worker: Option<&Worker>) -> Option<&'static str> {
    if let Some(rejection) = recording_policy::reject_before_probe(streamer) {
        return Some(rejection.status());
    }
    worker
        .and_then(Worker::rejection)
        .as_ref()
        .map(Rejection::status)
}

pub async fn get_streamers_endpoint(
    caller: Caller,
    State(pool): State<ConnectionPool>,
    State(managers): State<Arc<DownloadManager>>,
    State(config): State<Arc<RwLock<Config>>>,
) -> Result<Json<Vec<LiveStreamerResponse>>, Response> {
    let live_streamers = get_all_streamer(&pool).await.map_err(report_to_response)?;
    let workers = managers.get_rooms().await;
    Ok(Json(
        streamer_responses(&caller, &pool, &config, live_streamers, &workers).await,
    ))
}

pub(super) async fn streamer_responses(
    caller: &Caller,
    pool: &ConnectionPool,
    config: &Arc<RwLock<Config>>,
    live_streamers: Vec<LiveStreamer>,
    workers: &[Arc<Worker>],
) -> Vec<LiveStreamerResponse> {
    let mut results = Vec::with_capacity(live_streamers.len());
    let workers: std::collections::HashMap<_, _> = workers.iter().map(|w| (w.id(), w)).collect();
    let show_hooks = caller.can_access(Field::StreamerHooks);
    let show_after_live =
        config.read().unwrap().auto_clip.is_some() && caller.can(Permission::ClipEdit);
    for mut x in live_streamers {
        let option = workers.get(&x.id).copied();

        let (status, live) = match option.as_ref() {
            Some(t) => {
                let downloader_status = t.downloader_status.read().unwrap();
                let live = match &*downloader_status {
                    WorkerStatus::Working(task) => {
                        Some((task.bytes_per_sec(), task.live_media(), {
                            let status = task.preview().status();
                            let source = task.live_source();
                            let direct = direct_capability(&source.platform);
                            LivePreviewResponse::new(status, task.danmaku_available(), direct)
                        }))
                    }
                    _ => None,
                };
                (format!("{:?}", *downloader_status), live)
            }
            None => (String::new(), None),
        };
        // 被录制策略挡下时报告具体原因，否则「不在时间范围内」和「单纯没开播」
        // 在界面上都是「空闲」，用户无从判断配置有没有生效。
        // 时间类条件按当前时钟实时算，不依赖监控循环轮到这个房间，因此不会过期；
        // 依赖房间标题的结论来自最近一次探测。正在录制时不覆盖。
        let status = match rejection_status(&x, option.map(AsRef::as_ref)) {
            Some(reason) if status != "Working" => reason.to_string(),
            _ => status,
        };
        let (live_bytes_per_sec, live_media, preview) = match live {
            Some((rate, media, preview)) => (rate, media, Some(preview)),
            None => (None, Default::default(), None),
        };
        // Cached offline covers are read on demand by /cover, not during every list poll.
        let live_cover_url = live_media.cover_url;

        let auto_clip_after_live = show_after_live.then(|| streamer_opted_in(&x));
        if !show_hooks {
            strip_hooks(&mut x);
        }
        let session_id = preview
            .is_some()
            .then(|| crate::server::workbench::live::session_of_streamer(x.id))
            .flatten();
        results.push(LiveStreamerResponse {
            status,
            inner: x,
            upload_status: option
                .map(|t| format!("{:?}", *t.uploader_status.read().unwrap()))
                .unwrap_or_default(),
            live_bytes_per_sec,
            live_streamer_name: live_media.streamer_name,
            live_cover_url,
            live_avatar_url: live_media.avatar_url,
            session_id,
            marker_count: None,
            preview,
            auto_clip_after_live,
        });
    }
    fill_marker_counts(pool, &mut results).await;
    results
}

/// 给录制中的房间填上本场的标记数；查询失败只记日志，这一轮不带标记数。
async fn fill_marker_counts(pool: &ConnectionPool, results: &mut [LiveStreamerResponse]) {
    let sessions: Vec<i64> = results.iter().filter_map(|r| r.session_id).collect();
    if sessions.is_empty() {
        return;
    }
    match crate::server::workbench::markers::counts(pool, &sessions).await {
        Ok(counts) => {
            for r in results.iter_mut() {
                r.marker_count = r.session_id.map(|id| counts.get(&id).copied().unwrap_or(0));
            }
        }
        Err(e) => tracing::warn!(error = %e, "读取标记数失败"),
    }
}

/// 钩子走 `sh -c`、`override` 能覆盖任意全局配置、ffmpeg 参数能让 ffmpeg 写任意文件，
/// 合起来等于服务器 shell，见 [`Field::StreamerHooks`]。
fn strip_hooks(streamer: &mut LiveStreamer) {
    streamer.override_cfg = None;
    streamer.preprocessor = None;
    streamer.segment_processor = None;
    streamer.downloaded_processor = None;
    streamer.postprocessor = None;
    streamer.opt_args = None;
}

pub async fn post_streamers_endpoint(
    caller: Caller,
    State(service_register): State<ServiceRegister>,
    Json(mut payload): Json<InsertLiveStreamer>,
) -> Result<Json<LiveStreamer>, Response> {
    if !caller.can_access(Field::StreamerHooks) {
        payload.override_cfg = None;
        payload.preprocessor = None;
        payload.segment_processor = None;
        payload.downloaded_processor = None;
        payload.postprocessor = None;
        payload.opt_args = None;
    }
    validate_streamer_mosaic(&payload.override_cfg).map_err(IntoResponse::into_response)?;
    match add_streamer(&service_register, payload).await {
        Ok(live_streamers) => Ok(Json(live_streamers)),
        Err(AddStreamerError::UnsupportedUrl) => {
            Err((StatusCode::BAD_REQUEST, "Not supported url").into_response())
        }
        Err(AddStreamerError::Internal(report)) => Err(report_to_response(report)),
    }
}

pub async fn put_streamers_endpoint(
    caller: Caller,
    State(service_register): State<ServiceRegister>,
    State(pool): State<ConnectionPool>,
    Json(mut payload): Json<LiveStreamer>,
) -> Result<Json<LiveStreamer>, Response> {
    if !caller.can_access(Field::StreamerHooks) {
        // 表单是整体覆盖保存；没有钩子权限的人看不到这几项，这里以库里原值为准，不看请求体。
        let current = LiveStreamer::select()
            .where_("id = ?")
            .bind(payload.id)
            .fetch_optional(&pool)
            .await
            .change_context(AppError::Unknown)
            .map_err(report_to_response)?
            .ok_or_else(|| (StatusCode::NOT_FOUND, "主播不存在").into_response())?;
        payload.override_cfg = current.override_cfg;
        payload.preprocessor = current.preprocessor;
        payload.segment_processor = current.segment_processor;
        payload.downloaded_processor = current.downloaded_processor;
        payload.postprocessor = current.postprocessor;
        payload.opt_args = current.opt_args;
    }
    validate_streamer_mosaic(&payload.override_cfg).map_err(IntoResponse::into_response)?;
    let mut streamer = update_streamer(&service_register, payload)
        .await
        .map_err(|err| {
            if matches!(
                err.downcast_ref::<AppError>(),
                Some(AppError::Custom(msg)) if msg == "Not supported url"
            ) {
                (StatusCode::BAD_REQUEST, "Not supported url").into_response()
            } else {
                report_to_response(err)
            }
        })?;
    if !caller.can_access(Field::StreamerHooks) {
        strip_hooks(&mut streamer);
    }
    Ok(Json(streamer))
}

fn validate_streamer_mosaic(
    patch: &Option<crate::server::config::ConfigPatch>,
) -> Result<(), (StatusCode, Json<ApiError>)> {
    let value = patch
        .as_ref()
        .and_then(|patch| patch.mosaic_config.as_ref())
        .and_then(|value| value.clone());
    let duration = patch
        .as_ref()
        .and_then(|patch| patch.segment_time.as_ref())
        .and_then(|value| value.clone());
    let mut config = Config {
        mosaic_config: value,
        segment_time: duration,
        ..Config::default()
    };
    config.normalize_segment_limits();
    config.validate_segment_limits().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(ApiError::new(
                "视频分段时长格式无效，请输入大于 0 的时:分:秒、分:秒或秒数".to_string(),
            )),
        )
    })?;
    config
        .validate_mosaic()
        .map_err(|message| (StatusCode::BAD_REQUEST, Json(ApiError::new(message))))
}

pub async fn delete_streamers_endpoint(
    State(managers): State<Arc<DownloadManager>>,
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
) -> Result<Json<LiveStreamer>, Response> {
    let live_streamers = delete_streamer(&pool, &managers, id)
        .await
        .map_err(report_to_response)?;
    Ok(Json(live_streamers))
}

// #[axum::debug_handler(state = ServiceRegister)]
pub async fn pause_streamers_endpoint(
    State(managers): State<Arc<DownloadManager>>,
    Path(id): Path<i64>,
) -> Result<Json<()>, Response> {
    toggle_pause(&managers, id)
        .await
        .map_err(report_to_response)?;
    Ok(Json(()))
}

pub async fn get_configuration(
    caller: Caller,
    State(config): State<Arc<RwLock<Config>>>,
) -> Result<Json<serde_json::Value>, Response> {
    let mut config = config.read().unwrap().clone();
    redact::mask_api_keys(&mut config);
    if caller.can_access(Field::ConfigSecrets) {
        return serde_json::to_value(config)
            .map(Json)
            .change_context(AppError::Unknown)
            .map_err(report_to_response);
    }
    Ok(Json(redact::config(&config)))
}

// #[axum_macros::debug_handler(state = ServiceRegister)]
pub async fn put_configuration(
    State(config): State<Arc<RwLock<Config>>>,
    State(pool): State<ConnectionPool>,
    State(managers): State<Arc<DownloadManager>>,
    State(log_handle): State<LogHandle>,
    Json(json_data): Json<Config>,
) -> Result<Json<Config>, Response> {
    apply_config(&config, &pool, &managers, &log_handle, json_data)
        .await
        .map(|mut saved| {
            redact::mask_api_keys(&mut saved);
            Json(saved)
        })
        .map_err(|e| match e {
            ApplyConfigError::Invalid(message) => {
                (StatusCode::BAD_REQUEST, Json(ApiError::new(message))).into_response()
            }
            ApplyConfigError::Internal(report) => report_to_response(report),
        })
}

/// `/v1/streamer-info` 的一行：场次行本身，外加能不能在回看页打开。
#[derive(Debug, Serialize)]
pub struct StreamerInfoView {
    #[serde(flatten)]
    pub info: StreamerInfo,
    /// 这一场有时间轴（升级后录的、写出过分段），能按场次回看。
    pub has_timeline: bool,
}

pub async fn get_streamer_info(
    // Extension(streamers_service): Extension<DynUploadStreamersRepository>,
    State(pool): State<ConnectionPool>,
) -> Result<Json<Vec<StreamerInfoView>>, Response> {
    let streamer_infos = StreamerInfo::select()
        .where_("kind = 'source'")
        .fetch_all(&pool)
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?;
    let with_timeline = workbench::store::sessions_with_timeline(&pool)
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?;

    Ok(Json(
        streamer_infos
            .into_iter()
            .map(|info| StreamerInfoView {
                has_timeline: with_timeline.contains(&info.id),
                info,
            })
            .collect(),
    ))
}

pub async fn get_streamer_info_files(
    // Extension(streamers_service): Extension<DynUploadStreamersRepository>,
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
) -> Result<Json<Vec<FileItem>>, Response> {
    let file_items = FileItem::select()
        .where_("session_id = ?")
        .bind(id)
        .fetch_all(&pool)
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?;

    Ok(Json(file_items))
}

pub async fn get_upload_streamers_endpoint(
    caller: Caller,
    // Extension(streamers_service): Extension<DynUploadStreamersRepository>,
    State(pool): State<ConnectionPool>,
) -> Result<Json<Vec<serde_json::Value>>, Response> {
    let uploader_streamers = UploadStreamer::select()
        .fetch_all(&pool)
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?;
    let mut response = Vec::with_capacity(uploader_streamers.len());
    for template in uploader_streamers {
        response.push(template_view(&caller.subject, &pool, &template).await?);
    }
    Ok(Json(response))
}

async fn template_view(
    subject: &Subject,
    pool: &ConnectionPool,
    template: &impl Serialize,
) -> Result<serde_json::Value, Response> {
    let mut view = serde_json::to_value(template)
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?;
    if !subject.can_access(Field::TemplateCoverPath) {
        view["cover_path"] = serde_json::Value::Null;
    }
    if !subject.can_access(Field::TemplateAccount) {
        let selector = if let Some(path) =
            view["user_cookie"].as_str().filter(|path| !path.is_empty())
        {
            let id: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM configuration WHERE key = 'bilibili-cookies' AND value = ? ORDER BY id LIMIT 1",
            )
            .bind(path)
            .fetch_optional(pool)
            .await
            .change_context(AppError::Unknown)
            .map_err(report_to_response)?;
            Some(id.map_or_else(
                || "account:current".to_string(),
                |id| format!("account:{id}"),
            ))
        } else {
            None
        };
        view["user_cookie"] = serde_json::to_value(selector).unwrap_or_default();
    }
    Ok(view)
}

/// 保存投稿模板时的两个受保护字段：没有 [`Field::TemplateAccount`] 的人只能从已登记的
/// B 站账号里选（新增账号归账号管理）；没有 [`Field::TemplateCoverPath`] 的人封面路径只保留原值。
async fn protect_template_fields(
    subject: &Subject,
    pool: &ConnectionPool,
    upload_streamer: &mut InsertUploadStreamer,
) -> Result<(), Response> {
    let keep_cover = !subject.can_access(Field::TemplateCoverPath);
    let check_account = !subject.can_access(Field::TemplateAccount);
    let current = match upload_streamer.id {
        Some(id) => UploadStreamer::select()
            .where_("id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .change_context(AppError::Unknown)
            .map_err(report_to_response)?,
        None => None,
    };
    if keep_cover {
        upload_streamer.cover_path = current
            .as_ref()
            .and_then(|template| template.cover_path.clone());
    }
    let Some(cookie) = upload_streamer
        .user_cookie
        .as_deref()
        .filter(|c| !c.is_empty())
    else {
        if check_account {
            upload_streamer.user_cookie = current.and_then(|template| template.user_cookie);
        }
        return Ok(());
    };
    // Non-account managers receive an opaque `account:<id>` selector. Resolve
    // it server-side so the API never needs to expose credential file paths.
    let resolved_cookie = if let Some(id) = cookie.strip_prefix("account:") {
        if id == "current" {
            upload_streamer.user_cookie = current
                .as_ref()
                .and_then(|template| template.user_cookie.clone())
                .filter(|path| !path.is_empty());
            if upload_streamer.user_cookie.is_none() {
                return Err((StatusCode::BAD_REQUEST, "没有可保留的投稿账号").into_response());
            }
            return Ok(());
        }
        let id = id
            .parse::<i64>()
            .map_err(|_| (StatusCode::BAD_REQUEST, "账号 ID 无效").into_response())?;
        Configuration::select()
            .where_("id = ? AND key = 'bilibili-cookies'")
            .bind(id)
            .fetch_optional(pool)
            .await
            .change_context(AppError::Unknown)
            .map_err(report_to_response)?
            .ok_or_else(|| (StatusCode::FORBIDDEN, "只能选择已登记的 B 站账号").into_response())?
            .value
    } else {
        cookie.to_string()
    };
    upload_streamer.user_cookie = Some(resolved_cookie.clone());
    if !check_account {
        return Ok(());
    }
    if current
        .as_ref()
        .is_some_and(|template| template.user_cookie.as_deref() == Some(resolved_cookie.as_str()))
    {
        return Ok(());
    }
    let registered: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM configuration WHERE key = 'bilibili-cookies' AND value = ?)",
    )
    .bind(&resolved_cookie)
    .fetch_one(pool)
    .await
    .change_context(AppError::Unknown)
    .map_err(report_to_response)?;
    if registered == 0 {
        return Err((StatusCode::FORBIDDEN, "只能选择已登记的 B 站账号").into_response());
    }
    Ok(())
}

pub async fn add_upload_streamer_endpoint(
    caller: Caller,
    State(pool): State<ConnectionPool>,
    Json(mut upload_streamer): Json<InsertUploadStreamer>,
) -> Result<Json<serde_json::Value>, Response> {
    protect_template_fields(&caller.subject, &pool, &mut upload_streamer).await?;
    let response = if upload_streamer.id.is_none() {
        template_view(
            &caller.subject,
            &pool,
            &ormlite::Insert::insert(upload_streamer, &pool)
                .await
                .change_context(AppError::Unknown)
                .map_err(report_to_response)?,
        )
        .await?
    } else {
        template_view(
            &caller.subject,
            &pool,
            &upload_streamer
                .update_all_fields(&pool)
                .await
                .change_context(AppError::Unknown)
                .map_err(report_to_response)?,
        )
        .await?
    };
    Ok(Json(response))
}

pub async fn get_upload_streamer_endpoint(
    caller: Caller,
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, Response> {
    let uploader_streamer = UploadStreamer::select()
        .where_("id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?;
    Ok(Json(
        template_view(&caller.subject, &pool, &uploader_streamer).await?,
    ))
}
/// 有主播在用的模板不删（409）：`livestreamers.upload_streamers_id` 是 `ON DELETE CASCADE`，
/// 直接删会把绑着它的主播一起从库里删掉，而它们在监控里的房间还照常录、传。
/// 判断与删除在同一条语句里，不会和并发的「主播改用这个模板」错开。
pub async fn delete_template_endpoint(
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
) -> Result<Json<()>, Response> {
    let deleted = sqlx::query(
        "DELETE FROM uploadstreamers WHERE id = ?1
           AND NOT EXISTS (SELECT 1 FROM livestreamers WHERE upload_streamers_id = ?1)",
    )
    .bind(id)
    .execute(&pool)
    .await
    .change_context(AppError::Unknown)
    .map_err(report_to_response)?
    .rows_affected();
    if deleted > 0 {
        return Ok(Json(()));
    }
    let in_use: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM livestreamers WHERE upload_streamers_id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .change_context(AppError::Unknown)
            .map_err(report_to_response)?;
    if in_use > 0 {
        return Err((
            StatusCode::CONFLICT,
            format!("还有 {in_use} 个主播在用这个模板，先给它们换个模板再删除"),
        )
            .into_response());
    }
    Err((StatusCode::NOT_FOUND, "上传模板不存在").into_response())
}

pub async fn get_users_endpoint(
    caller: Caller,
    State(pool): State<ConnectionPool>,
) -> Result<Json<Vec<serde_json::Value>>, Response> {
    let configurations = Configuration::select()
        .where_("key = 'bilibili-cookies'")
        .fetch_all(&pool)
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?;
    let mut res = Vec::new();
    for cookies in configurations {
        let can_see_path = caller.can_access(Field::TemplateAccount);
        res.push(json!({
            "id": cookies.id,
            "name": if can_see_path { cookies.value.clone() } else { format!("账号 #{}", cookies.id) },
            "value": if can_see_path { cookies.value } else { format!("account:{}", cookies.id) },
            "platform": cookies.key,
        }))
    }
    Ok(Json(res))
}

pub async fn add_user_endpoint(
    State(pool): State<ConnectionPool>,
    Json(user): Json<AddBilibiliUser>,
) -> Result<Json<Configuration>, Response> {
    let res = register_bilibili_cookie(&pool, &user.value)
        .await
        .map_err(report_to_response)?
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "凭据文件不存在、不是普通文件或无法访问",
            )
                .into_response()
        })?;
    Ok(Json(res))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddBilibiliUser {
    value: PathBuf,
}

const MAX_BILI_IMPORT_BYTES: usize = 512 * 1024;
const MAX_COOKIE_FILE_IMPORT_BYTES: usize = 1024 * 1024;
const YOUTUBE_COOKIE_REL_PATH: &str = "data/cookies/youtube_cookies.txt";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportBilibiliUser {
    content: String,
}

impl std::fmt::Debug for ImportBilibiliUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportBilibiliUser")
            .field("content", &"<redacted>")
            .finish()
    }
}

/// `POST /v1/users/import`：通过系统或浏览器文件管理器上传 B 站 `LoginInfo` JSON 凭据内容，
/// 严格校验后以 `0o600` 原子写入 `data/{mid}.json` 并登记为 B 站投稿账号。
pub async fn import_user_endpoint(
    State(pool): State<ConnectionPool>,
    Json(payload): Json<ImportBilibiliUser>,
) -> Result<Json<Configuration>, Response> {
    let config = import_user_into_dir(&pool, None, payload).await?;
    Ok(Json(config))
}

async fn import_user_into_dir(
    pool: &ConnectionPool,
    base_dir: Option<&std::path::Path>,
    payload: ImportBilibiliUser,
) -> Result<Configuration, Response> {
    if payload.content.len() > MAX_BILI_IMPORT_BYTES {
        return Err((StatusCode::BAD_REQUEST, "凭据文件过大（超过 512 KiB）").into_response());
    }
    if payload.content.contains('\0') {
        return Err((StatusCode::BAD_REQUEST, "不支持二进制文件，请选择 UTF-8 编码的 cookies.json").into_response());
    }
    let trimmed = payload.content.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "凭据文件内容为空").into_response());
    }
    let info: LoginInfo = serde_json::from_str(trimmed).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "无效的 B 站登录凭据 JSON：请选择由 biliup login 或扫码登录生成的 cookies.json（需包含 token_info 与 cookie_info）",
        )
            .into_response()
    })?;
    let has_cookies = info
        .cookie_info
        .get("cookies")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| !arr.is_empty());
    if info.token_info.mid == 0
        || info.token_info.access_token.trim().is_empty()
        || !has_cookies
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "B 站登录凭据缺少有效的 mid、access_token 或 cookie_info.cookies",
        )
            .into_response());
    }

    let data_dir = match base_dir {
        Some(root) => root.join("data"),
        None => PathBuf::from("data"),
    };
    fs::create_dir_all(&data_dir)
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?;
    let filename = match base_dir {
        Some(_) => data_dir.join(format!("{}.json", info.token_info.mid)),
        None => PathBuf::from(format!("data/{}.json", info.token_info.mid)),
    };
    save_login_info(&filename, &info)
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?;
    let registered = register_bilibili_cookie(pool, &filename)
        .await
        .map_err(report_to_response)?
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "凭据已写入但无法登记账号，请重试",
            )
                .into_response()
        })?;
    info!(mid = info.token_info.mid, "imported Bilibili user credentials via file upload");
    Ok(registered)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportCookieFileRequest {
    platform: String,
    content: String,
}

impl std::fmt::Debug for ImportCookieFileRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportCookieFileRequest")
            .field("platform", &self.platform)
            .field("content", &"<redacted>")
            .finish()
    }
}

/// `POST /v1/configuration/cookie-file`：校验并原子写入平台所需的磁盘 Netscape Cookie 文件（当前仅白名单 `youtube`）。
pub async fn import_cookie_file_endpoint(
    Json(payload): Json<ImportCookieFileRequest>,
) -> Result<Json<serde_json::Value>, Response> {
    let path = import_cookie_file_into_dir(None, payload).await?;
    Ok(Json(json!({ "path": path })))
}

fn validate_and_normalize_netscape_cookies(raw: &str) -> Result<String, &'static str> {
    if raw.len() > MAX_COOKIE_FILE_IMPORT_BYTES {
        return Err("Cookie 文件过大（超过 1 MiB）");
    }
    if raw.contains('\0') {
        return Err("不支持二进制文件，请选择文本格式的 Cookie 文件");
    }
    let cleaned = raw.trim_start_matches('\u{feff}');
    if cleaned.trim().is_empty() {
        return Err("Cookie 文件内容为空");
    }
    let mut normalized_lines = Vec::new();
    let mut has_header = false;
    let mut valid_entries = 0usize;
    for raw_line in cleaned.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') && !trimmed.starts_with("#HttpOnly_") {
            if trimmed.to_ascii_lowercase().contains("netscape http cookie file") {
                has_header = true;
            }
            normalized_lines.push(line.to_string());
            continue;
        }
        if line
            .chars()
            .any(|c| c.is_control() && c != '\t')
        {
            return Err("Cookie 文件包含非法控制字符");
        }
        let effective = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        let cols: Vec<&str> = effective.split('\t').collect();
        if cols.len() < 7 {
            return Err("无效的 Netscape Cookie 行：每条 Cookie 需包含 7 列制表符分隔字段");
        }
        let domain = cols[0].trim();
        let flag = cols[1].trim();
        let path = cols[2].trim();
        let secure = cols[3].trim();
        let expires = cols[4].trim();
        let name = cols[5].trim();
        if domain.is_empty()
            || domain.chars().any(char::is_whitespace)
            || !(flag.eq_ignore_ascii_case("TRUE") || flag.eq_ignore_ascii_case("FALSE"))
            || !path.starts_with('/')
            || !(secure.eq_ignore_ascii_case("TRUE") || secure.eq_ignore_ascii_case("FALSE"))
            || expires.parse::<i64>().is_err()
            || name.is_empty()
        {
            return Err("Cookie 文件包含格式不合法的 Netscape 记录");
        }
        valid_entries += 1;
        normalized_lines.push(line.to_string());
    }
    if valid_entries == 0 {
        return Err("未在文件中找到有效的 Netscape Cookie 记录");
    }
    let mut out = String::new();
    if !has_header {
        out.push_str("# Netscape HTTP Cookie File\n");
    }
    for line in normalized_lines {
        out.push_str(&line);
        out.push('\n');
    }
    Ok(out)
}

async fn import_cookie_file_into_dir(
    base_dir: Option<&std::path::Path>,
    payload: ImportCookieFileRequest,
) -> Result<&'static str, Response> {
    let platform = payload.platform.trim().to_ascii_lowercase();
    if platform != "youtube" {
        return Err((
            StatusCode::BAD_REQUEST,
            "不支持的 Cookie 文件平台（当前仅允许 youtube）",
        )
            .into_response());
    }
    let normalized = validate_and_normalize_netscape_cookies(&payload.content)
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;

    let target_path = match base_dir {
        Some(root) => root.join(YOUTUBE_COOKIE_REL_PATH),
        None => PathBuf::from(YOUTUBE_COOKIE_REL_PATH),
    };
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)
            .await
            .change_context(AppError::Unknown)
            .map_err(report_to_response)?;
    }
    let _guard = lock_credential_file(&target_path)
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?;
    let write_path = target_path.clone();
    tokio::task::spawn_blocking(move || write_private_file(&write_path, normalized.as_bytes()))
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?;

    info!(platform = "youtube", path = YOUTUBE_COOKIE_REL_PATH, "imported platform Netscape cookie file");
    Ok(YOUTUBE_COOKIE_REL_PATH)
}

#[cfg(test)]
mod user_payload_tests {
    use super::{AddBilibiliUser, PostUploads};
    use std::path::Path;

    #[test]
    fn add_user_payload_rejects_a_client_supplied_configuration_key() {
        assert!(
            serde_json::from_value::<AddBilibiliUser>(serde_json::json!({
                "key": "config",
                "value": "cookies.json"
            }))
            .is_err()
        );
        let payload: AddBilibiliUser = serde_json::from_value(serde_json::json!({
            "value": "cookies.json"
        }))
        .unwrap();
        assert_eq!(payload.value, Path::new("cookies.json"));
    }

    #[test]
    fn page_upload_requires_a_server_side_template_id() {
        assert!(
            serde_json::from_value::<PostUploads>(serde_json::json!({
                "files": ["video.mp4"],
                "params": {
                    "id": 99,
                    "user_cookie": "/tmp/client-controlled.json"
                }
            }))
            .is_err()
        );

        let payload: PostUploads = serde_json::from_value(serde_json::json!({
            "files": ["video.mp4"],
            "template_id": 7
        }))
        .unwrap();
        assert_eq!(payload.template_id, 7);
        assert_eq!(payload.files, ["video.mp4"]);
    }

    #[test]
    fn import_payloads_reject_unknown_fields_and_redact_debug_output() {
        use super::{ImportBilibiliUser, ImportCookieFileRequest};

        assert!(
            serde_json::from_value::<ImportBilibiliUser>(serde_json::json!({
                "content": "{}",
                "extra": 1
            }))
            .is_err()
        );
        let user: ImportBilibiliUser = serde_json::from_value(serde_json::json!({
            "content": "super-secret-bili-token-xyz"
        }))
        .unwrap();
        let debug = format!("{user:?}");
        assert!(!debug.contains("super-secret-bili-token-xyz"));
        assert!(debug.contains("<redacted>"));

        assert!(
            serde_json::from_value::<ImportCookieFileRequest>(serde_json::json!({
                "platform": "youtube",
                "content": "",
                "path": "/etc/passwd"
            }))
            .is_err()
        );
        let cookie_req: ImportCookieFileRequest = serde_json::from_value(serde_json::json!({
            "platform": "youtube",
            "content": "super-secret-yt-cookie-xyz"
        }))
        .unwrap();
        let debug = format!("{cookie_req:?}");
        assert!(!debug.contains("super-secret-yt-cookie-xyz"));
        assert!(debug.contains("<redacted>"));
    }

    #[tokio::test]
    async fn import_user_validates_writes_private_file_and_registers_account() {
        use super::{ImportBilibiliUser, import_user_into_dir};
        use crate::server::infrastructure::connection_pool::ConnectionManager;
        use axum::http::StatusCode;

        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();

        let valid_json = serde_json::json!({
            "cookie_info": {
                "cookies": [
                    { "name": "SESSDATA", "value": "secret-sess", "http_only": 1, "expires": 1999999999 }
                ],
                "domains": [".bilibili.com"]
            },
            "sso": [],
            "token_info": {
                "access_token": "secret-access-token",
                "expires_in": 15552000,
                "mid": 12345678,
                "refresh_token": "secret-refresh-token"
            },
            "platform": "BiliTV"
        })
        .to_string();

        // Supports UTF-8 BOM
        let config = import_user_into_dir(
            &pool,
            Some(dir.path()),
            ImportBilibiliUser {
                content: format!("\u{feff}{valid_json}"),
            },
        )
        .await
        .unwrap();
        assert_eq!(config.key, "bilibili-cookies");
        let saved_path = dir.path().join("data").join("12345678.json");
        assert!(saved_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&saved_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Rejects non-LoginInfo JSON without echoing secrets
        let bad = import_user_into_dir(
            &pool,
            Some(dir.path()),
            ImportBilibiliUser {
                content: r#"[{"name":"SESSDATA","value":"leaked-secret-value"}]"#.into(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(bad.into_body(), 4096).await.unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("leaked-secret-value"));

        // Rejects LoginInfo with mid == 0
        let zero_mid = import_user_into_dir(
            &pool,
            Some(dir.path()),
            ImportBilibiliUser {
                content: serde_json::json!({
                    "cookie_info": { "cookies": [{ "name": "SESSDATA", "value": "x" }] },
                    "token_info": { "access_token": "tok", "expires_in": 100, "mid": 0, "refresh_token": "r" }
                })
                .to_string(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(zero_mid.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn import_cookie_file_validates_platform_netscape_and_writes_0600() {
        use super::{
            ImportCookieFileRequest, YOUTUBE_COOKIE_REL_PATH, import_cookie_file_into_dir,
        };
        use axum::http::StatusCode;

        let dir = tempfile::tempdir().unwrap();
        let netscape = "\u{feff}# Netscape HTTP Cookie File\n#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t1999999999\tSAPISID\tabc123\r\n.google.com\tTRUE\t/\tTRUE\t1999999999\tSID\txyz789\r\n";
        let path = import_cookie_file_into_dir(
            Some(dir.path()),
            ImportCookieFileRequest {
                platform: "youtube".into(),
                content: netscape.into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(path, YOUTUBE_COOKIE_REL_PATH);
        let written = dir.path().join(YOUTUBE_COOKIE_REL_PATH);
        assert!(written.is_file());
        let saved_text = std::fs::read_to_string(&written).unwrap();
        assert!(!saved_text.starts_with('\u{feff}'));
        assert!(saved_text.contains("#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t1999999999\tSAPISID\tabc123\n"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&written).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Disallowed platform is rejected
        let err = import_cookie_file_into_dir(
            Some(dir.path()),
            ImportCookieFileRequest {
                platform: "../evil".into(),
                content: netscape.into(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);

        // Non-Netscape or NUL-containing input is rejected
        for bad_content in ["", "SESSDATA=123", "# only comment\n", "a\0b"] {
            let err = import_cookie_file_into_dir(
                Some(dir.path()),
                ImportCookieFileRequest {
                    platform: "youtube".into(),
                    content: bad_content.into(),
                },
            )
            .await
            .unwrap_err();
            assert_eq!(err.status(), StatusCode::BAD_REQUEST, "{bad_content:?}");
        }
    }

    #[tokio::test]
    async fn get_tools_exposes_backward_compatible_and_runtime_capability_fields() {
        let axum::Json(v) = super::get_tools().await;
        assert!(v["ffmpeg"].is_object());
        assert!(v["platform"].is_string());
        assert!(v["is_mobile"].is_boolean());
        assert_eq!(v["can_spawn_subprocesses"], !cfg!(target_os = "ios"));
        assert_eq!(v["builtin_muxer"], true);
        assert_eq!(v["builtin"]["mesio"], true);
        assert_eq!(v["builtin"]["danmaku"], true);
        assert_eq!(v["builtin"]["danmaku_factory"], true);
        assert_eq!(v["builtin"]["native_vod"], true);
        assert_eq!(v["builtin"]["quick_remux"], true);
        assert_eq!(v["builtin"]["youtube_native"], true);
        assert_eq!(v["builtin"]["twitch_native"], true);
        assert_eq!(v["builtin"]["general_native"], true);
        assert!(v["render_fonts"]["available"].is_boolean());
        assert!(v["render_fonts"]["count"].is_u64());
        assert_eq!(v["external"]["yt_dlp"]["fallback"], "native_vod");
        assert_eq!(v["external"]["streamlink"]["fallback"], "mesio");
        assert_eq!(v["capabilities"]["live_recording"], true);
        assert_eq!(v["capabilities"]["danmaku_preview"], true);
        assert_eq!(v["capabilities"]["vod_download"], true);
        assert_eq!(v["capabilities"]["quick_clip"], true);
        assert_eq!(
            v["capabilities"]["precise_clip"],
            v["ffmpeg"]["available"]
        );
        assert_eq!(
            v["capabilities"]["shell_hooks"],
            v["can_spawn_subprocesses"]
        );
    }
}

#[cfg(test)]
mod template_field_tests {
    use super::{
        add_upload_streamer_endpoint, get_upload_streamer_endpoint, get_users_endpoint,
        protect_template_fields,
    };
    use crate::server::api::access::Caller;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::infrastructure::models::upload_streamer::InsertUploadStreamer;
    use crate::server::infrastructure::permissions::Role;
    use crate::server::infrastructure::policy::Subject;
    use axum::http::StatusCode;
    use axum::{
        Json,
        extract::{Path, State},
    };
    use ormlite::Model;

    fn template(id: Option<i64>, cookie: &str, cover: &str) -> InsertUploadStreamer {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "template_name": "t",
            "user_cookie": cookie,
            "cover_path": cover,
            "tags": [],
        }))
        .unwrap()
    }

    fn operator() -> Caller {
        let mut caller = Caller::unrestricted();
        caller.subject = Subject::user(2, Role::Operator);
        caller
    }

    #[tokio::test]
    async fn operator_edits_preserve_bindings_without_exposing_credential_paths() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let account = sqlx::query("INSERT INTO configuration (key, value) VALUES ('bilibili-cookies', '/srv/private/account.json')")
            .execute(&pool).await.unwrap().last_insert_rowid();
        let saved = template(None, "/srv/private/account.json", "/srv/private/cover.jpg")
            .insert(&pool)
            .await
            .unwrap();
        let users = get_users_endpoint(operator(), State(pool.clone()))
            .await
            .unwrap()
            .0;
        let selector = format!("account:{account}");
        assert_eq!(users[0]["value"], selector);
        assert!(
            !serde_json::to_string(&users)
                .unwrap()
                .contains("/srv/private")
        );

        let id = saved.id.unwrap();
        let read = get_upload_streamer_endpoint(operator(), State(pool.clone()), Path(id))
            .await
            .unwrap()
            .0;
        assert_eq!(read["user_cookie"], selector);
        assert!(read["cover_path"].is_null());
        // Simulate the edit form: the visible selection and a changed title
        // are submitted, while the hidden cover path remains null.
        let mut edit = template(Some(id), read["user_cookie"].as_str().unwrap(), "");
        edit.title = Some("changed title".into());
        let written = add_upload_streamer_endpoint(operator(), State(pool.clone()), Json(edit))
            .await
            .unwrap()
            .0;
        assert_eq!(written["user_cookie"], selector);
        assert!(written["cover_path"].is_null());
        assert!(!written.to_string().contains("/srv/private"));
        let admin =
            get_upload_streamer_endpoint(Caller::unrestricted(), State(pool.clone()), Path(id))
                .await
                .unwrap()
                .0;
        assert_eq!(admin["user_cookie"], "/srv/private/account.json");
        assert_eq!(admin["cover_path"], "/srv/private/cover.jpg");
        assert_eq!(admin["title"], "changed title");

        let saved = template(None, "unregistered.json", "/srv/private/cover.jpg")
            .insert(&pool)
            .await
            .unwrap();
        let id = saved.id.unwrap();
        let read = get_upload_streamer_endpoint(operator(), State(pool.clone()), Path(id))
            .await
            .unwrap()
            .0;
        assert_eq!(read["user_cookie"], "account:current");
        let edit = template(Some(id), "account:current", "");
        let written = add_upload_streamer_endpoint(operator(), State(pool.clone()), Json(edit))
            .await
            .unwrap()
            .0;
        assert_eq!(written["user_cookie"], "account:current");
        let admin =
            get_upload_streamer_endpoint(Caller::unrestricted(), State(pool.clone()), Path(id))
                .await
                .unwrap()
                .0;
        assert_eq!(admin["user_cookie"], "unregistered.json");

        let mut forged = template(None, "account:current", "");
        assert_eq!(
            protect_template_fields(&operator().subject, &pool, &mut forged)
                .await
                .unwrap_err()
                .status(),
            StatusCode::BAD_REQUEST
        );
        let mut missing = template(None, "account:999999", "");
        assert_eq!(
            protect_template_fields(&operator().subject, &pool, &mut missing)
                .await
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn only_account_managers_bind_any_account_and_set_the_cover_path() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        sqlx::query("INSERT INTO configuration (key, value) VALUES ('bilibili-cookies', 'a.json')")
            .execute(&pool)
            .await
            .unwrap();
        let saved = template(None, "old.json", "/srv/cover.jpg")
            .insert(&pool)
            .await
            .unwrap();

        let operator = Subject::user(2, Role::Operator);
        // 已登记的账号可以选，封面路径回到库里原值
        let mut edit = template(saved.id, "a.json", "/etc/passwd");
        protect_template_fields(&operator, &pool, &mut edit)
            .await
            .unwrap();
        assert_eq!(edit.cover_path.as_deref(), Some("/srv/cover.jpg"));
        assert_eq!(edit.user_cookie.as_deref(), Some("a.json"));
        // 模板原来绑的账号即使没登记也可以保留
        let mut keep = template(saved.id, "old.json", "");
        protect_template_fields(&operator, &pool, &mut keep)
            .await
            .unwrap();
        // 没登记的账号不行
        let mut other = template(saved.id, "/tmp/evil.json", "");
        let rejected = protect_template_fields(&operator, &pool, &mut other)
            .await
            .unwrap_err();
        assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
        // 新建模板没有原值，封面路径清空
        let mut created = template(None, "a.json", "/etc/passwd");
        protect_template_fields(&operator, &pool, &mut created)
            .await
            .unwrap();
        assert_eq!(created.cover_path, None);

        for admin in [Subject::user(1, Role::Admin), Subject::unrestricted()] {
            let mut edit = template(saved.id, "/tmp/any.json", "/srv/new.jpg");
            protect_template_fields(&admin, &pool, &mut edit)
                .await
                .unwrap();
            assert_eq!(edit.cover_path.as_deref(), Some("/srv/new.jpg"));
            assert_eq!(edit.user_cookie.as_deref(), Some("/tmp/any.json"));
        }
    }
}

#[cfg(test)]
mod streamer_hook_tests {
    use super::{get_streamers_endpoint, post_streamers_endpoint, put_streamers_endpoint};
    use crate::server::api::access::Caller;
    use crate::server::config::Config;
    use crate::server::core::download_manager::DownloadManager;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::infrastructure::models::live_streamer::LiveStreamer;
    use crate::server::infrastructure::permissions::Role;
    use crate::server::infrastructure::policy::Subject;
    use crate::server::infrastructure::service_register::ServiceRegister;
    use axum::Json;
    use axum::extract::State;
    use biliup::downloader::live::{LivePlugin, LiveRequest, LiveResult, LiveStatus};
    use ormlite::Model;
    use serde_json::json;
    use std::sync::{Arc, RwLock};
    use tracing_subscriber::{EnvFilter, reload};

    /// 只认 `https://stuck.example/` 的平台；检测一直不返回，不会向任何真实平台发请求
    struct StuckPlatform;

    #[async_trait::async_trait]
    impl LivePlugin for StuckPlatform {
        fn name(&self) -> &'static str {
            "stuck"
        }

        fn matches(&self, url: &str) -> bool {
            url.starts_with("https://stuck.example/")
        }

        async fn check_stream(&self, _request: LiveRequest) -> LiveResult<LiveStatus> {
            std::future::pending().await
        }
    }

    fn operator() -> Caller {
        let mut caller = Caller::unrestricted();
        caller.subject = Subject::user(2, Role::Operator);
        caller
    }

    #[tokio::test]
    async fn operators_neither_see_nor_change_ffmpeg_args() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let managers = DownloadManager::new(1, 1, pool.clone());
        managers.add_plugin(Arc::new(StuckPlatform)).await;
        let (_layer, log_handle) = reload::Layer::new(EnvFilter::new("info"));
        let config = Arc::new(RwLock::new(Config::default()));
        let services = ServiceRegister::new(pool.clone(), config, managers, log_handle).await;
        let stored = |id: i64| {
            let pool = pool.clone();
            async move {
                LiveStreamer::select()
                    .where_("id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
                    .opt_args
            }
        };

        // 新建：没有钩子权限的人带上的 ffmpeg 参数不落库
        let body = json!({
            "url": "https://stuck.example/1",
            "remark": "r",
            "opt_args": ["-f", "ffmetadata", "/tmp/x"],
        });
        let Json(created) = post_streamers_endpoint(
            operator(),
            State(services.clone()),
            Json(serde_json::from_value(body).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(stored(created.id).await, None);

        let admin_args = json!(["-metadata", "comment=admin"]);
        let mut edit = created.clone();
        edit.opt_args = Some(admin_args.clone());
        let Json(saved) = put_streamers_endpoint(
            Caller::unrestricted(),
            State(services.clone()),
            State(pool.clone()),
            Json(edit),
        )
        .await
        .unwrap();
        assert_eq!(saved.opt_args, Some(admin_args.clone()));
        assert_eq!(stored(created.id).await, Some(admin_args.clone()));

        // 列表里看不到
        let list = |caller: Caller| {
            let services = services.clone();
            async move {
                let Json(list) = get_streamers_endpoint(
                    caller,
                    State(services.pool),
                    State(services.managers),
                    State(services.config),
                )
                .await
                .unwrap();
                list[0].inner.opt_args.clone()
            }
        };
        assert_eq!(list(operator()).await, None);
        assert_eq!(list(Caller::unrestricted()).await, Some(admin_args.clone()));

        // 整体覆盖保存：请求体里的 ffmpeg 参数不算数，以库里原值为准，回包里也不带
        let mut edit = created.clone();
        edit.remark = "改了备注".into();
        edit.opt_args = Some(json!(["-f", "ffmetadata", "/tmp/x"]));
        let Json(saved) = put_streamers_endpoint(
            operator(),
            State(services.clone()),
            State(pool.clone()),
            Json(edit),
        )
        .await
        .unwrap();
        assert_eq!(saved.remark, "改了备注");
        assert_eq!(saved.opt_args, None);
        assert_eq!(stored(created.id).await, Some(admin_args));
    }
}

#[cfg(test)]
mod template_delete_tests {
    use super::delete_template_endpoint;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::infrastructure::models::live_streamer::{InsertLiveStreamer, LiveStreamer};
    use crate::server::infrastructure::models::upload_streamer::{
        InsertUploadStreamer, UploadStreamer,
    };
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use ormlite::{Insert, Model};

    /// `livestreamers.upload_streamers_id` 是 `ON DELETE CASCADE`：直接删模板会连带删掉绑着它的主播
    /// （库里没了，监控里的房间却还在录）。有主播在用时必须拒绝，什么都不删。
    #[tokio::test]
    async fn deleting_a_template_in_use_keeps_it_and_its_streamers() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let template = |name: &str| -> InsertUploadStreamer {
            serde_json::from_value(serde_json::json!({ "template_name": name, "tags": [] }))
                .unwrap()
        };
        let used = Insert::insert(template("used"), &pool).await.unwrap();
        let unused = Insert::insert(template("unused"), &pool).await.unwrap();
        let streamer: InsertLiveStreamer = serde_json::from_value(serde_json::json!({
            "url": "https://live.example.com/1",
            "remark": "a",
            "upload_streamers_id": used.id,
        }))
        .unwrap();
        let streamer = streamer.insert(&pool).await.unwrap();

        let rejected = delete_template_endpoint(State(pool.clone()), Path(used.id))
            .await
            .unwrap_err();
        assert_eq!(rejected.status(), StatusCode::CONFLICT);
        let kept = LiveStreamer::select()
            .where_("id = ?")
            .bind(streamer.id)
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert_eq!(
            kept.and_then(|s| s.upload_streamers_id),
            Some(used.id),
            "主播与它绑定的模板都要留着"
        );
        let template_exists = |id: i64| {
            let pool = pool.clone();
            async move {
                UploadStreamer::select()
                    .where_("id = ?")
                    .bind(id)
                    .fetch_optional(&pool)
                    .await
                    .unwrap()
                    .is_some()
            }
        };
        assert!(template_exists(used.id).await);

        // 没人用的模板照常删除；再删一次是 404，不是 500
        assert!(
            delete_template_endpoint(State(pool.clone()), Path(unused.id))
                .await
                .is_ok()
        );
        assert!(!template_exists(unused.id).await);
        let missing = delete_template_endpoint(State(pool.clone()), Path(unused.id))
            .await
            .unwrap_err();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }
}

pub async fn delete_user_endpoint(
    Path(id): Path<i64>,
    State(pool): State<ConnectionPool>,
) -> Result<Json<crate::server::infrastructure::repositories::DeletedBilibiliCookie>, Response> {
    let deleted = delete_bilibili_cookie(&pool, id)
        .await
        .map_err(report_to_response)?;
    info!(
        user_id = deleted.id,
        file_deleted = deleted.file_deleted,
        references_remaining = deleted.references_remaining,
        "deleted Bilibili user registration"
    );
    Ok(Json(deleted))
}

pub async fn get_qrcode() -> Result<Json<serde_json::Value>, Response> {
    let qrcode = Credential::new(None)
        .get_qrcode()
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?;
    Ok(Json(qrcode))
}

pub async fn login_by_qrcode(
    Json(value): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, Response> {
    let info = tokio::time::timeout(
        Duration::from_secs(300),
        Credential::new(None).login_by_qrcode(value),
        // std::future::pending::<AppResult<LoginInfo>>(),
    )
    .await
    .change_context(AppError::Custom("deadline has elapsed".to_string()))
    .map_err(report_to_response)?
    .change_context(AppError::Unknown)
    .map_err(report_to_response)?;

    // extract mid
    let mid = info.token_info.mid;
    let filename = format!("data/{}.json", mid);

    save_login_info(&filename, &info)
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?;

    Ok(Json(json!({ "filename": filename })))
}

/// `GET /v1/videos`：工作目录下的录像文件。属于某一场、能按场次回看的文件另带 `session_id` 和
/// `segment_start_ms`（这一段在场次时间轴上的起点），前端据此打开回看页并定位到这一段。
pub async fn get_videos(
    State(config): State<Arc<RwLock<Config>>>,
    State(pool): State<ConnectionPool>,
) -> Result<Json<Vec<serde_json::Value>>, Response> {
    let media_extensions = [".mp4", ".flv", ".3gp", ".webm", ".mkv", ".ts"];
    let blacklist = ["next-env.d.ts"];
    let segments = match workbench::store::replayable_segment_files(&pool).await {
        Ok(files) => files,
        Err(error) => {
            warn!(%error, "读取分段失败，录像列表不带场次");
            Vec::new()
        }
    };
    let root = config.read().unwrap().recording_root().to_owned();
    let cwd = std::path::absolute(&root).ok();
    let segments = workbench::store::segment_files_in_dir(segments, cwd.as_deref());

    let mut file_list = Vec::new();
    let mut index = 1;

    // **use tokio::fs::read_dir**
    if let Ok(mut entries) = fs::read_dir(&root).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let file_name = entry.file_name().to_string_lossy().into_owned();

            if blacklist.contains(&file_name.as_str()) {
                continue;
            }

            if let Some(ext) = path.extension().and_then(|e| e.to_str())
                && media_extensions
                    .iter()
                    .any(|allowed| ext == allowed.trim_start_matches('.'))
                && let Ok(metadata) = entry.metadata().await
            {
                let mtime = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);

                let mut item = serde_json::json!({
                    "key": index,
                    "name": file_name,
                    "updateTime": mtime,
                    "size": metadata.len(),
                });
                if let Some(segment) = segments.get(&file_name) {
                    item["session_id"] = segment.session_id.into();
                    item["segment_start_ms"] = segment.start_ms.into();
                }
                file_list.push(item);
                index += 1;
            }
        }
    }
    Ok(Json(file_list))
}

fn runtime_platform() -> &'static str {
    if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_os = "ios") {
        "ios"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// 外部工具、内置纯 Rust 引擎、弹幕字体与运行时能力快照。
pub async fn get_tools() -> Json<serde_json::Value> {
    let platform = runtime_platform();
    let is_mobile = matches!(platform, "android" | "ios");
    let can_spawn = crate::tools::can_spawn_subprocesses();
    let ffmpeg = crate::tools::ffmpeg_status().await;
    let render_fonts = crate::tools::render_fonts_status();
    let external = crate::tools::external_tools_status();
    let has_ffmpeg = ffmpeg.available;
    let has_chromium = external.chromium.available;
    Json(json!({
        "ffmpeg": ffmpeg,
        "platform": platform,
        "is_mobile": is_mobile,
        "can_spawn_subprocesses": can_spawn,
        "builtin_muxer": true,
        "builtin": {
            "mesio": true,
            "stream_gears": true,
            "danmaku": true,
            "danmaku_factory": true,
            "native_vod": true,
            "quick_remux": true,
            "youtube_native": true,
            "twitch_native": true,
            "general_native": true,
        },
        "render_fonts": render_fonts,
        "external": external,
        "capabilities": {
            "live_recording": true,
            "live_danmaku": true,
            "danmaku_preview": true,
            "vod_download": true,
            "quick_clip": true,
            "precise_clip": has_ffmpeg,
            "mp4_remux": has_ffmpeg,
            "video_render": has_ffmpeg,
            "mosaic_masking": has_ffmpeg,
            "auto_clip": has_ffmpeg,
            "editor_export": has_ffmpeg && has_chromium,
            "shell_hooks": can_spawn,
            "sync_downloader": has_ffmpeg,
        },
    }))
}

// #[axum::debug_handler(state = ServiceRegister)]
pub async fn get_status(
    caller: Caller,
    State(_service_register): State<ServiceRegister>,
    State(managers): State<Arc<DownloadManager>>,
    State(config): State<Arc<RwLock<Config>>>,
) -> Result<Json<serde_json::Value>, Response> {
    let workers = managers.get_rooms().await;

    let show_hooks = caller.can_access(Field::StreamerHooks);
    let show_account = caller.can_access(Field::TemplateAccount);
    let mut sw = Vec::new();
    for worker in &workers {
        let mut room = serde_json::json!({
            "downloader_status": format!("{:?}", *worker.downloader_status.read().unwrap()),
            "uploader_status": format!("{:?}", *worker.uploader_status.read().unwrap()),
            "live_streamer": worker.live_streamer,
            "upload_streamer": worker.upload_streamer,
        });
        if !show_hooks {
            redact::streamer_hooks(&mut room["live_streamer"]);
        }
        if !show_account {
            redact::upload_template(&mut room["upload_streamer"]);
        }
        sw.push(room);
    }
    let mut config = config.read().unwrap().clone();
    redact::mask_api_keys(&mut config);
    let config = if caller.can_access(Field::ConfigSecrets) {
        serde_json::to_value(&config).unwrap_or_default()
    } else {
        redact::config(&config)
    };

    Ok(Json(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "rooms": sw,
        "download_semaphore": managers.download_pool_size(),
        "update_semaphore": managers.upload_pool_size(),
        "config": config,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostUploads {
    files: Vec<String>,
    template_id: i64,
}

// #[debug_handler]
pub async fn post_uploads(
    State(config): State<Arc<RwLock<Config>>>,
    State(pool): State<ConnectionPool>,
    State(observations): State<Arc<UploadObservations>>,
    Json(json_data): Json<PostUploads>,
) -> Result<Json<serde_json::Value>, Response> {
    let upload_config = UploadStreamer::select()
        .where_("id = ?")
        .bind(json_data.template_id)
        .fetch_optional(&pool)
        .await
        .change_context(AppError::Unknown)
        .map_err(report_to_response)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "上传模板不存在").into_response())?;
    if upload_config.is_noop_uploader() {
        info!(
            uploader = ?upload_config.uploader,
            "Skipping page upload because uploader is Noop"
        );
        return Ok(Json(json!({})));
    }

    let (line, limit, submit_api) = {
        let config = config.read().unwrap();
        let line = UploadLine::from_str(&config.lines, true).ok();
        let limit = config.threads;
        let submit_api = config.submit_api.clone();
        (line, limit, submit_api)
    };
    let root = config.read().unwrap().recording_root().to_owned();
    let files = json_data
        .files
        .iter()
        .map(|file| {
            crate::server::router::resolve_media_path(&root, file).map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("无效或越界的媒体文件名: {file}"),
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(IntoResponse::into_response)?;
    if files.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "至少选择一个媒体文件").into_response());
    }
    info!("通过页面开始上传");
    let guard = observations.register(NewTask {
        source: "manual",
        scheduler_group: "manual",
        title: upload_config
            .title
            .as_deref()
            .unwrap_or(&upload_config.template_name),
        streamer_name: None,
        session_id: None,
        template_name: Some(&upload_config.template_name),
        fifo: false,
    });
    let task_id = guard.observation().id().to_owned();
    let mut queued_files = Vec::with_capacity(files.len());
    for file in &files {
        queued_files.push((
            file.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            fs::metadata(file).await.ok().map(|metadata| metadata.len()),
        ));
    }
    guard.observation().prepare_files(queued_files);
    tokio::spawn(async move {
        let result = guard
            .scope(async {
                guard.observation().phase("initializing");
                let (bilibili, videos) = upload(
                    upload_config
                        .user_cookie
                        .as_deref()
                        .unwrap_or("cookies.json"),
                    None,
                    line,
                    &files,
                    limit as usize,
                )
                .await?;
                if !videos.is_empty() {
                    let recorder = Recorder::new(
                        upload_config.title.clone(),
                        StreamerInfo::new(
                            &upload_config.template_name,
                            "stream_title",
                            "",
                            Utc::now(),
                            "",
                        ),
                    );
                    let studio = build_studio(&upload_config, &bilibili, videos, &recorder).await?;
                    guard.observation().title(&studio.title);
                    submit_to_bilibili(&bilibili, &studio, submit_api.as_deref()).await?;
                    info!(template_id = upload_config.id, "通过页面上传成功");
                }
                Ok::<_, Report<AppError>>(())
            })
            .await;
        guard.finish_result(&result);
        if result.is_err() {
            // Upload failures can wrap upstream response bodies containing
            // short-lived upload authorization. Keep persistent Web logs free
            // of those response bodies.
            tracing::error!(template_id = upload_config.id, "页面上传失败");
        }
    });

    Ok(Json(serde_json::json!({ "task_id": task_id })))
}

#[cfg(test)]
mod recording_policy_status_tests {
    use super::*;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use chrono::{Duration as ChronoDuration, SecondsFormat};
    use ormlite::Insert;
    use serde_json::Value;

    #[tokio::test]
    async fn manual_upload_registers_files_and_reports_initialization_failure() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let template: InsertUploadStreamer = serde_json::from_value(json!({
            "template_name": "手动模板",
            "title": "手动任务",
            "user_cookie": dir.path().join("missing-cookie.json"),
            "tags": []
        }))
        .unwrap();
        let template = ormlite::Insert::insert(template, &pool).await.unwrap();
        let media = tempfile::Builder::new()
            .prefix(".manual-upload-observation-")
            .suffix(".flv")
            .tempfile_in(dir.path())
            .unwrap();
        std::fs::write(media.path(), b"test media").unwrap();
        let file_name = media
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let observations = UploadObservations::new(pool.clone());
        observations.initialize().await.unwrap();
        let config = Arc::new(RwLock::new(Config {
            recording_dir: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }));
        let Json(list) = get_videos(State(config.clone()), State(pool.clone()))
            .await
            .unwrap();
        assert_eq!(list.len(), 1, "只应列出录像目录中的测试媒体");
        let Json(response) = post_uploads(
            State(config),
            State(pool),
            State(observations.clone()),
            Json(PostUploads {
                files: vec![file_name.clone()],
                template_id: template.id,
            }),
        )
        .await
        .unwrap();
        let id = response["task_id"].as_str().unwrap();
        let detail = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let detail = observations.detail(id).await.unwrap().unwrap();
                if detail.task.state == "failed" {
                    break detail;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(detail.task.source, "manual");
        assert_eq!(detail.task.scheduler_group, "manual");
        assert_eq!(detail.task.queue_position, None);
        assert_eq!(detail.task.title, "手动任务");
        assert_eq!(detail.task.bytes_confirmed, 0);
        assert_eq!(detail.task.total_bytes, Some(10));
        assert_eq!(detail.files.len(), 1);
        assert_eq!(detail.files[0].name, file_name);
        assert!(
            !detail
                .task
                .error
                .unwrap()
                .contains(dir.path().to_str().unwrap())
        );
    }

    /// 以当前时刻为基准造窗口，形态与前端 `Date.toISOString()` 写出的一致
    fn window(starts_in: i64, ends_in: i64) -> String {
        let now = Utc::now();
        let iso = |offset: i64| {
            (now + ChronoDuration::seconds(offset)).to_rfc3339_opts(SecondsFormat::Millis, true)
        };
        format!(r#"["{}","{}"]"#, iso(starts_in), iso(ends_in))
    }

    fn insert(url: &str, time_range: Option<String>) -> InsertLiveStreamer {
        InsertLiveStreamer {
            url: url.to_string(),
            remark: url.to_string(),
            filename_prefix: None,
            time_range,
            upload_streamers_id: None,
            format: None,
            override_cfg: None,
            preprocessor: None,
            segment_processor: None,
            downloaded_processor: None,
            postprocessor: None,
            opt_args: None,
            excluded_keywords: None,
        }
    }

    fn worker_for(streamer: LiveStreamer) -> Worker {
        Worker::new(
            streamer,
            None,
            Arc::new(RwLock::new(Config::default())),
            Default::default(),
        )
    }

    #[tokio::test]
    async fn recording_history_excludes_virtual_session_groups() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        for (id, kind) in [(1, "source"), (2, "group")] {
            sqlx::query("INSERT INTO stream_sessions(id,name,url,title,date,live_cover_path,kind) VALUES(?, '主播', 'https://example.com/1', '直播', ?, '', ?)")
                .bind(id)
                .bind(Utc::now())
                .bind(kind)
                .execute(&pool)
                .await
                .unwrap();
        }

        let Json(history) = get_streamer_info(State(pool)).await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].info.id, 1);
    }

    /// 走完整的 数据库 -> /v1/streamers 处理函数 -> JSON 这条路
    #[tokio::test]
    async fn the_streamers_endpoint_reports_why_a_streamer_is_not_recording() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();

        // 窗口尚未开始 -> 应报告 OutOfSchedule
        insert("https://live.example.com/closed", Some(window(3600, 7200)))
            .insert(&pool)
            .await
            .unwrap();
        // 窗口正开着 -> 不该被覆盖
        insert("https://live.example.com/open", Some(window(-60, 3600)))
            .insert(&pool)
            .await
            .unwrap();
        // 没配时间范围 -> 不该被覆盖
        insert("https://live.example.com/always", None)
            .insert(&pool)
            .await
            .unwrap();

        let managers = Arc::new(DownloadManager::new(1, 0, pool.clone()));
        let Json(responses) = get_streamers_endpoint(
            Caller::unrestricted(),
            State(pool),
            State(managers),
            State(Default::default()),
        )
        .await
        .expect("接口应返回成功");

        let status_of = |url: &str| {
            responses
                .iter()
                .find(|r| r.inner.url == url)
                .unwrap_or_else(|| panic!("响应里应有 {url}"))
                .status
                .clone()
        };

        assert_eq!(
            status_of("https://live.example.com/closed"),
            "OutOfSchedule"
        );
        assert_eq!(status_of("https://live.example.com/open"), "");
        assert_eq!(status_of("https://live.example.com/always"), "");
    }

    #[tokio::test]
    async fn the_endpoint_response_serialises_the_status_frontend_switches_on() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        insert("https://live.example.com/closed", Some(window(3600, 7200)))
            .insert(&pool)
            .await
            .unwrap();

        let managers = Arc::new(DownloadManager::new(1, 0, pool.clone()));
        let Json(responses) = get_streamers_endpoint(
            Caller::unrestricted(),
            State(pool),
            State(managers),
            State(Default::default()),
        )
        .await
        .unwrap();

        // 前端 app/(app)/streamers/page.tsx 就是对这个字符串做 switch
        let json: Value = serde_json::to_value(&responses[0]).unwrap();
        assert_eq!(json["status"], "OutOfSchedule");
    }

    #[test]
    fn a_title_excluded_worker_reports_title_excluded() {
        let streamer = LiveStreamer {
            id: 1,
            url: "https://live.example.com/x".to_string(),
            remark: "x".to_string(),
            filename_prefix: None,
            time_range: None,
            upload_streamers_id: None,
            format: None,
            override_cfg: None,
            preprocessor: None,
            segment_processor: None,
            downloaded_processor: None,
            postprocessor: None,
            opt_args: None,
            excluded_keywords: None,
        };
        let worker = worker_for(streamer.clone());

        // 没有任何拦截时不覆盖状态
        assert_eq!(rejection_status(&streamer, Some(&worker)), None);

        // 探测后记录下的标题拦截会被报告出来
        worker.set_rejection(Some(Rejection::ExcludedKeyword("录像".to_string())));
        assert_eq!(
            rejection_status(&streamer, Some(&worker)),
            Some("TitleExcluded")
        );

        // 探测结果推翻后清空
        worker.set_rejection(None);
        assert_eq!(rejection_status(&streamer, Some(&worker)), None);
    }

    #[test]
    fn the_time_window_outranks_a_stale_title_rejection() {
        let streamer = LiveStreamer {
            id: 1,
            url: "https://live.example.com/x".to_string(),
            remark: "x".to_string(),
            filename_prefix: None,
            time_range: Some(window(3600, 7200)),
            upload_streamers_id: None,
            format: None,
            override_cfg: None,
            preprocessor: None,
            segment_processor: None,
            downloaded_processor: None,
            postprocessor: None,
            opt_args: None,
            excluded_keywords: None,
        };
        let worker = worker_for(streamer.clone());
        worker.set_rejection(Some(Rejection::ExcludedKeyword("录像".to_string())));

        // 时间范围按当前时钟实时算、不会过期，优先于上一次探测留下的结论
        assert_eq!(
            rejection_status(&streamer, Some(&worker)),
            Some("OutOfSchedule")
        );
    }
}

#[cfg(test)]
mod configuration_tests {
    use super::*;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use tracing_subscriber::{EnvFilter, reload};

    #[test]
    fn streamer_mosaic_save_rejects_invalid_configuration() {
        let invalid = serde_json::from_value(serde_json::json!({
            "mosaic_config": {"enabled": true, "regions": []}
        }))
        .unwrap();
        assert_eq!(
            validate_streamer_mosaic(&Some(invalid)).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
        assert!(validate_streamer_mosaic(&None).is_ok());
        let disabled = serde_json::from_value(serde_json::json!({
            "mosaic_config": {"enabled": false, "regions": []}
        }))
        .unwrap();
        assert!(validate_streamer_mosaic(&Some(disabled)).is_ok());
    }

    /// Web 界面保存配置后，下载池 / 上传池容量立即换成新值，不需要重启
    #[tokio::test]
    async fn saving_the_configuration_resizes_the_pools_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let config = Arc::new(RwLock::new(Config::default()));
        let managers = Arc::new(DownloadManager::new(
            config.read().unwrap().pool1_size,
            config.read().unwrap().pool2_size,
            pool.clone(),
        ));
        let (_layer, log_handle) = reload::Layer::new(EnvFilter::new("info"));

        let edited = Config {
            pool1_size: 8,
            pool2_size: 1,
            ..Config::default()
        };
        let Json(saved) = put_configuration(
            State(config.clone()),
            State(pool),
            State(managers.clone()),
            State(log_handle),
            Json(edited),
        )
        .await
        .expect("保存配置应成功");

        assert_eq!(saved.pool1_size, 8);
        assert_eq!(config.read().unwrap().pool2_size, 1);
        assert_eq!(managers.download_pool_size(), 8);
        assert_eq!(managers.upload_pool_size(), 1);
    }

    /// 池大小填 0 保存会被拒（400），配置与池容量都不变
    #[tokio::test]
    async fn a_zero_pool_size_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let config = Arc::new(RwLock::new(Config::default()));
        let managers = Arc::new(DownloadManager::new(
            config.read().unwrap().pool1_size,
            config.read().unwrap().pool2_size,
            pool.clone(),
        ));
        let (_layer, log_handle) = reload::Layer::new(EnvFilter::new("info"));
        let before = (managers.download_pool_size(), managers.upload_pool_size());

        for edited in [
            Config {
                pool1_size: 0,
                ..Config::default()
            },
            Config {
                pool2_size: 0,
                ..Config::default()
            },
        ] {
            let response = put_configuration(
                State(config.clone()),
                State(pool.clone()),
                State(managers.clone()),
                State(log_handle.clone()),
                Json(edited),
            )
            .await
            .expect_err("池大小为 0 应被拒");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(
            (managers.download_pool_size(), managers.upload_pool_size()),
            before
        );
        let saved = config.read().unwrap();
        assert!(saved.pool1_size > 0 && saved.pool2_size > 0);
    }

    #[tokio::test]
    async fn get_status_formats_downloader_status_without_lock_wrapper_or_task_debug() {
        use biliup::client::StatelessClient;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let config = Arc::new(RwLock::new(Config::default()));
        let (_layer, log_handle) = reload::Layer::new(EnvFilter::new("info"));
        let download_manager = DownloadManager::new(1, 1, pool.clone());
        let service_register =
            ServiceRegister::new(pool, config.clone(), download_manager, log_handle).await;
        let managers = service_register.managers.clone();

        let streamer = LiveStreamer {
            id: 42,
            url: "https://live.bilibili.com/1".to_string(),
            remark: "status-test".to_string(),
            filename_prefix: None,
            time_range: None,
            upload_streamers_id: None,
            format: None,
            override_cfg: None,
            preprocessor: None,
            segment_processor: None,
            downloaded_processor: None,
            postprocessor: None,
            opt_args: None,
            excluded_keywords: None,
        };
        let worker = Worker::new(streamer, None, config.clone(), StatelessClient::default());
        *worker.downloader_status.write().unwrap() = WorkerStatus::Pause;
        managers.add_room(worker).await.unwrap();

        let Json(payload) = get_status(
            Caller::unrestricted(),
            State(service_register.clone()),
            State(managers),
            State(config),
        )
        .await
        .unwrap();
        service_register.cleanup().await;

        let room = &payload["rooms"][0];
        assert_eq!(room["downloader_status"], "Pause");
        assert_eq!(room["uploader_status"], "Idle");
        assert!(
            !room["downloader_status"]
                .as_str()
                .unwrap()
                .starts_with("Ok(")
        );
    }
}
