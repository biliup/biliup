//! Post-recording composition APIs. Browser input contains IDs and recipes,
//! never server-side paths. Reads use `file.view`, edits use `clip.edit`.

use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::workbench::clips::publish::queue::ClipPublisher;
use crate::server::workbench::renders::{RenderJobs, RenderRecipe, assets, engine, store};
use crate::server::workbench::{recorder, session_groups, store as recordings};
use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRef, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get};
use serde::{Deserialize, Serialize};
use std::path::{Path as FilePath, PathBuf};
use std::sync::{Arc, LazyLock};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use tower_http::services::ServeFile;

// Debounced browser edits can still overlap during slow XML conversion. Bound
// preview processes independently from the video encoding budget.
static PREVIEW_SLOTS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(2));
const PREVIEW_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const PREVIEW_RENDER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

pub(crate) const INLINE_MEDIA_CSP: &str =
    "default-src 'none'; media-src 'self'; img-src 'self'; style-src 'unsafe-inline'; sandbox";

pub(crate) fn sandbox_media_response(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(INLINE_MEDIA_CSP),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// 构造 RFC 5987 `Content-Disposition` 响应头（ASCII 回退名 + UTF-8 编码显示名）。
pub(crate) fn content_disposition(
    inline: bool,
    ascii_fallback: &str,
    display_name: &str,
) -> Option<HeaderValue> {
    let kind = if inline { "inline" } else { "attachment" };
    let value = format!(
        "{kind}; filename=\"{ascii_fallback}\"; filename*=UTF-8''{}",
        urlencoding::encode(display_name)
    );
    HeaderValue::from_str(&value).ok()
}

/// 通过 `ServeFile` 发送本地文件并统一附加沙箱 CSP 与 `nosniff`。
pub(crate) async fn serve_sandboxed_file(
    path: impl AsRef<FilePath>,
    request: Request,
) -> Response {
    let Ok(response) = ServeFile::new(path).oneshot(request).await;
    sandbox_media_response(response.map(Body::new))
}

fn internal(error: impl std::fmt::Display) -> Response {
    tracing::warn!(%error, "录后合成接口失败");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "读取或保存合成数据失败，请查看服务日志",
    )
        .into_response()
}

fn bad_request(error: impl Into<String>) -> Response {
    crate::server::errors::text_error(StatusCode::BAD_REQUEST, error)
}

fn conflict(error: impl Into<String>) -> Response {
    crate::server::errors::text_error(StatusCode::CONFLICT, error)
}

fn not_found(message: &'static str) -> Response {
    crate::server::errors::text_error(StatusCode::NOT_FOUND, message)
}

async fn require_session(pool: &ConnectionPool, session_id: i64) -> Result<(), Response> {
    match recordings::session(pool, session_id).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(not_found("场次不存在")),
        Err(error) => Err(internal(error)),
    }
}

/// `GET /v1/sessions/{id}/render-recipe` (also `/render-settings`).
pub async fn get_render_recipe(
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
) -> Response {
    if let Err(response) = require_session(&pool, id).await {
        return response;
    }
    match store::recipe(&pool, id).await {
        Ok(recipe) => Json(recipe).into_response(),
        Err(error) => internal(error),
    }
}

/// Validates ownership or an inherited recipe/job reference before saving.
pub async fn put_render_recipe(
    State(pool): State<ConnectionPool>,
    State(jobs): State<Arc<RenderJobs>>,
    Path(id): Path<i64>,
    Json(recipe): Json<RenderRecipe>,
) -> Response {
    if let Err(response) = require_session(&pool, id).await {
        return response;
    }
    if let Err(error) = jobs.validate_assets(id, &recipe).await {
        return bad_request(error);
    }
    match store::save_recipe(&pool, id, &recipe, recorder::now_ms()).await {
        Ok(()) => Json(recipe).into_response(),
        Err(error) => internal(error),
    }
}

pub async fn list_render_assets(
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
) -> Response {
    if let Err(response) = require_session(&pool, id).await {
        return response;
    }
    let ids: Vec<i64> = match sqlx::query_scalar("SELECT a.id FROM render_assets a WHERE a.session_id=?1 OR EXISTS(SELECT 1 FROM render_recipe_assets r WHERE r.session_id=?1 AND r.asset_id=a.id) OR EXISTS(SELECT 1 FROM render_job_assets ja JOIN render_jobs j ON j.id=ja.job_id WHERE j.session_id=?1 AND ja.asset_id=a.id) ORDER BY a.id DESC")
        .bind(id)
        .fetch_all(&pool)
        .await
    {
        Ok(ids) => ids,
        Err(error) => return internal(error),
    };
    let mut views = Vec::new();
    for asset_id in ids {
        match assets::get(&pool, asset_id).await {
            Ok(Some(asset)) => views.push(asset.view()),
            Ok(None) => {}
            Err(error) => return internal(error),
        }
    }
    Json(serde_json::json!({ "assets": views })).into_response()
}

/// Raw PNG/JPEG request body, capped before buffering. No multipart filenames
/// or filesystem paths enter the asset store.
pub fn render_assets_route<S>() -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
    ConnectionPool: FromRef<S>,
    Arc<RenderJobs>: FromRef<S>,
{
    get(list_render_assets)
        .post(upload_render_asset)
        .layer(DefaultBodyLimit::max(assets::MAX_ASSET_BYTES))
}

pub async fn upload_render_asset(
    State(pool): State<ConnectionPool>,
    State(jobs): State<Arc<RenderJobs>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = require_session(&pool, id).await {
        return response;
    }
    let mime = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !matches!(
        mime.split(';').next().unwrap_or("").trim(),
        "image/png" | "image/jpeg"
    ) {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "请直接上传 PNG/JPEG 图片，Content-Type 必须为 image/png 或 image/jpeg",
        )
            .into_response();
    }
    match assets::upload(&pool, jobs.root(), id, mime, &body, recorder::now_ms()).await {
        Ok(asset) => (StatusCode::CREATED, Json(asset)).into_response(),
        Err(error) => bad_request(error),
    }
}

/// Canonicalize managed files so a substituted symlink cannot expose unrelated
/// files even when it has a valid asset/job ID.
async fn owned_file(root: &FilePath, path: &FilePath) -> Result<PathBuf, Response> {
    let root = tokio::fs::canonicalize(root)
        .await
        .map_err(|_| conflict("合成资源目录已丢失"))?;
    let path = tokio::fs::canonicalize(path)
        .await
        .map_err(|_| conflict("合成资源文件已丢失"))?;
    if !path.starts_with(&root) || !tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file()) {
        return Err(conflict("合成资源路径无效"));
    }
    Ok(path)
}

pub async fn get_render_asset(
    State(pool): State<ConnectionPool>,
    State(jobs): State<Arc<RenderJobs>>,
    Path(aid): Path<i64>,
    request: Request,
) -> Response {
    let asset = match assets::get(&pool, aid).await {
        Ok(Some(asset)) => asset,
        Ok(None) => return not_found("图片不存在"),
        Err(error) => return internal(error),
    };
    let path = match owned_file(jobs.root(), &asset.render.path).await {
        Ok(path) => path,
        Err(response) => return response,
    };
    let mut response = serve_sandboxed_file(path, request).await;
    if let Ok(value) = HeaderValue::from_str(&asset.mime) {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    response
}

pub async fn delete_render_asset(
    State(pool): State<ConnectionPool>,
    Path(aid): Path<i64>,
) -> Response {
    match assets::delete(&pool, aid).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => not_found("图片不存在"),
        Err(error) => conflict(error),
    }
}

pub async fn list_renders(State(pool): State<ConnectionPool>, Path(id): Path<i64>) -> Response {
    if let Err(response) = require_session(&pool, id).await {
        return response;
    }
    match store::list(&pool, id).await {
        Ok(jobs) => Json(serde_json::json!({ "jobs": jobs })).into_response(),
        Err(error) => internal(error),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RenderListQuery {
    pub state: Option<String>,
    pub session_id: Option<i64>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}
/// A bounded, newest-first list across all recording sessions.
pub async fn list_all_renders(
    State(pool): State<ConnectionPool>,
    Query(query): Query<RenderListQuery>,
) -> Response {
    if query
        .state
        .as_deref()
        .is_some_and(|s| !matches!(s, "queued" | "running" | "ready" | "failed" | "cancelled"))
        || query.session_id.is_some_and(|id| id <= 0)
        || query.limit.is_some_and(|n| !(1..=100).contains(&n))
        || query.offset.is_some_and(|n| n < 0)
    {
        return bad_request("任务筛选或分页参数无效");
    }
    match store::list_all(
        &pool,
        query.state.as_deref(),
        query.session_id,
        query.limit.unwrap_or(25),
        query.offset.unwrap_or(0),
    )
    .await
    {
        Ok(page) => Json(page).into_response(),
        Err(error) => internal(error),
    }
}

pub async fn render_gpus() -> Response {
    Json(crate::server::workbench::renders::gpu::snapshot().await).into_response()
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRender {
    pub clip_id: Option<i64>,
    /// Absent = snapshot the session's saved recipe.
    pub recipe: Option<RenderRecipe>,
}

pub async fn create_render(
    State(pool): State<ConnectionPool>,
    State(jobs): State<Arc<RenderJobs>>,
    State(publisher): State<Arc<ClipPublisher>>,
    Path(id): Path<i64>,
    Json(body): Json<CreateRender>,
) -> Response {
    if let Err(response) = require_session(&pool, id).await {
        return response;
    }
    if body.clip_id.is_some_and(|id| id <= 0) {
        return bad_request("切片 ID 无效");
    }
    if body
        .clip_id
        .is_some_and(|cid| publisher.state_of(cid).is_some())
    {
        return conflict("切片正在发布队列中，请先移出队列再合成");
    }
    // Existing clips keep their own coordinates and render history after grouping.
    let owner = if let Some(cid) = body.clip_id {
        let clip = match crate::server::workbench::clips::get(&pool, cid).await {
            Ok(Some(clip)) => clip,
            Ok(None) => return not_found("切片不存在"),
            Err(error) => return internal(error),
        };
        match session_groups::view_offset(&pool, id, clip.session_id).await {
            Ok(Some(_)) => clip.session_id,
            Ok(None) => return bad_request("切片不属于这个场次"),
            Err(error) => return internal(error),
        }
    } else {
        id
    };
    let recipe = match body.recipe {
        Some(recipe) => recipe,
        None => match store::recipe(&pool, owner).await {
            Ok(recipe) => recipe,
            Err(error) => return internal(error),
        },
    };
    let spec = match jobs.make_spec(owner, body.clip_id, None, recipe).await {
        Ok(spec) => spec,
        Err(error) => return bad_request(error),
    };
    // enqueue owns the guarded transition to exporting and retains the clip's
    // previous product. Beginning a normal export here would discard it.
    match jobs.enqueue(spec).await {
        Ok(job) => (StatusCode::ACCEPTED, Json(job)).into_response(),
        Err(error) => conflict(error),
    }
}

pub async fn get_render(State(pool): State<ConnectionPool>, Path(jid): Path<i64>) -> Response {
    match store::get(&pool, jid).await {
        Ok(Some(job)) => Json(job.view).into_response(),
        Ok(None) => not_found("合成任务不存在"),
        Err(error) => internal(error),
    }
}

pub async fn cancel_render(
    State(pool): State<ConnectionPool>,
    State(jobs): State<Arc<RenderJobs>>,
    Path(jid): Path<i64>,
) -> Response {
    match store::get(&pool, jid).await {
        Ok(Some(job)) if matches!(job.view.state.as_str(), "queued" | "running") => {}
        Ok(Some(job)) if job.view.state == "cancelled" => {
            return StatusCode::ACCEPTED.into_response();
        }
        Ok(Some(_)) => return conflict("只有排队或运行中的合成任务可以取消"),
        Ok(None) => return not_found("合成任务不存在"),
        Err(error) => return internal(error),
    }
    match jobs.cancel(jid).await {
        Ok(true) => StatusCode::ACCEPTED.into_response(),
        Ok(false) => {
            // The worker can acknowledge the cancelled token before cancel()
            // updates the row. A completed cancellation is still successful.
            match store::get(&pool, jid).await {
                Ok(Some(job)) if job.view.state == "cancelled" => {
                    StatusCode::ACCEPTED.into_response()
                }
                Ok(_) => conflict("任务已经结束，请刷新任务列表"),
                Err(error) => internal(error),
            }
        }
        Err(error) => conflict(error),
    }
}

pub async fn retry_render(
    State(pool): State<ConnectionPool>,
    State(jobs): State<Arc<RenderJobs>>,
    State(publisher): State<Arc<ClipPublisher>>,
    Path(jid): Path<i64>,
) -> Response {
    // A lost response can be retried even if the clip is already being published afterwards.
    match store::retry_for(&pool, jid).await {
        Ok(Some(record)) => return (StatusCode::ACCEPTED, Json(record.view)).into_response(),
        Ok(None) => {}
        Err(error) => return internal(error),
    }
    match store::get(&pool, jid).await {
        Ok(Some(record)) => {
            if record
                .view
                .clip_id
                .is_some_and(|cid| publisher.state_of(cid).is_some())
            {
                return conflict("切片正在发布队列中，请先移出队列再合成");
            }
        }
        Ok(None) => return not_found("合成任务不存在"),
        Err(error) => return internal(error),
    }
    match jobs.retry(jid).await {
        Ok(job) => (StatusCode::ACCEPTED, Json(job)).into_response(),
        Err(error) => conflict(error),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DownloadQuery {
    pub attachment: bool,
}

/// Inline by default for playback; `?attachment=true` downloads. ServeFile
/// handles Range and HEAD without loading the MP4 into memory.
pub async fn download_render(
    State(pool): State<ConnectionPool>,
    State(jobs): State<Arc<RenderJobs>>,
    Path(jid): Path<i64>,
    Query(query): Query<DownloadQuery>,
    request: Request,
) -> Response {
    let record = match store::get(&pool, jid).await {
        Ok(Some(record)) => record,
        Ok(None) => return not_found("合成任务不存在"),
        Err(error) => return internal(error),
    };
    if record.view.state != "ready" {
        return conflict("合成尚未完成");
    }
    let Some(path) = record.output_path else {
        return conflict("合成产物不存在");
    };
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("render-{jid}.mp4"));
    let path = match owned_file(jobs.root(), &path).await {
        Ok(path) => path,
        Err(response) => return response,
    };
    let mut response = serve_sandboxed_file(path, request).await;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
    let ascii_name = if file_name.bytes().all(|byte| (0x20..0x7f).contains(&byte)) {
        file_name.replace('\\', "\\\\").replace('"', "\\\"")
    } else {
        format!("render-{jid}.mp4")
    };
    if let Some(value) = content_disposition(!query.attachment, &ascii_name, &file_name) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewRequest {
    pub recipe: RenderRecipe,
    pub from_ms: i64,
    pub to_ms: i64,
    #[serde(default)]
    pub canvas_segment_id: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct PreviewView {
    pub ass: String,
    pub font_urls: Vec<String>,
    pub width: u32,
    pub height: u32,
    /// Subtract from the scene clock to obtain the ASS clock.
    pub origin_ms: i64,
    pub estimated_timing: bool,
    pub comment_count: usize,
}

async fn run_preview_guarded<T, F, Fut>(
    slots: &Semaphore,
    acquire_timeout: std::time::Duration,
    render_timeout: std::time::Duration,
    work: F,
) -> Result<T, Response>
where
    F: FnOnce(CancellationToken) -> Fut,
    Fut: std::future::Future<Output = Result<T, Response>>,
{
    let _permit = match tokio::time::timeout(acquire_timeout, slots.acquire()).await {
        Ok(Ok(permit)) => permit,
        Ok(Err(error)) => return Err(internal(error)),
        Err(_) => {
            return Err(
                (StatusCode::SERVICE_UNAVAILABLE, "弹幕预览正忙，请稍后重试").into_response(),
            );
        }
    };
    let cancel = CancellationToken::new();
    let _cancel_guard = cancel.clone().drop_guard();
    match tokio::time::timeout(render_timeout, work(cancel.clone())).await {
        Ok(result) => result,
        Err(_) => {
            cancel.cancel();
            Err((
                StatusCode::GATEWAY_TIMEOUT,
                "弹幕预览生成超时，请缩小预览范围或稍后重试",
            )
                .into_response())
        }
    }
}

pub async fn preview_render(
    State(pool): State<ConnectionPool>,
    State(jobs): State<Arc<RenderJobs>>,
    Path(id): Path<i64>,
    Json(body): Json<PreviewRequest>,
) -> Response {
    if let Err(response) = require_session(&pool, id).await {
        return response;
    }
    if body.from_ms < 0 || body.to_ms <= body.from_ms {
        return bad_request("预览范围无效");
    }
    let spec = match jobs
        .make_spec(id, None, Some((body.from_ms, body.to_ms)), body.recipe)
        .await
    {
        Ok(spec) => spec,
        Err(error) => return bad_request(error),
    };
    if spec.sources.len() != 1 {
        return bad_request("弹幕预览请限定在一个录像分段内；切换分段时重新请求预览");
    }
    let canvas_path: Option<String> = if let Some(canvas_id) = body.canvas_segment_id {
        match recordings::session_segments(&pool, id).await {
            Ok(segments) => match segments.into_iter().find(|segment| {
                segment.id == canvas_id
                    && matches!(
                        segment.state,
                        recordings::SegmentState::Finished
                            | recordings::SegmentState::PendingDelete
                    )
            }) {
                Some(segment) => Some(segment.path),
                None => return bad_request("预览画布分段不存在或不属于当前场次"),
            },
            Err(error) => return internal(error),
        }
    } else {
        None
    };
    let source = spec.sources[0].clone();
    let recipe = spec.recipe;
    let start_ms = source.start_ms;
    let segment_id = source.segment_id;
    match run_preview_guarded(
        &PREVIEW_SLOTS,
        PREVIEW_ACQUIRE_TIMEOUT,
        PREVIEW_RENDER_TIMEOUT,
        |cancel| async move {
            engine::preview_on_canvas(
                &source,
                &recipe,
                &cancel,
                canvas_path.as_deref().map(FilePath::new),
            )
            .await
            .map_err(|error| bad_request(format!("分段 {segment_id}：{error}")))
        },
    )
    .await
    {
        Ok(preview) => Json(PreviewView {
            ass: preview.ass,
            font_urls: font_urls(),
            width: preview.width,
            height: preview.height,
            origin_ms: start_ms + preview.time_origin_ms,
            estimated_timing: preview.estimated_timing,
            comment_count: preview.comment_count,
        })
        .into_response(),
        Err(response) => response,
    }
}

fn font_urls() -> Vec<String> {
    let mut urls = Vec::new();
    if crate::tools::render_font().is_some() {
        urls.push("/v1/render-fonts/0".into());
    }
    if crate::tools::render_emoji_font().is_some() {
        urls.push("/v1/render-fonts/1".into());
    }
    urls
}

pub async fn render_tools() -> Response {
    Json(serde_json::json!({ "tools": engine::capabilities().await, "font_urls": font_urls() }))
        .into_response()
}

pub async fn get_render_font(Path(id): Path<usize>, request: Request) -> Response {
    let path = match id {
        0 => crate::tools::render_font(),
        1 => crate::tools::render_emoji_font(),
        _ => None,
    };
    let Some(path) = path else {
        return not_found("字体不存在");
    };
    // Files come exclusively from the configured/bundled font inventory.
    let Ok(response) = ServeFile::new(path).oneshot(request).await;
    let mut response = response.map(Body::new);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    response
}

#[cfg(test)]
mod tests;
