//! 切片发布接口。
//!
//! - `POST /v1/clips/{cid}/publish`：需要时先导出，再上传、投稿（抢发一条龙）；
//! - `POST /v1/publish-jobs`：勾选的几个切片集中发布，每个切片一个稿件，或合成一个多 P 稿件；
//! - `POST /v1/publish-jobs/preview`：按发布设置算出最终的标题、简介、标签等（不排队）；
//! - `GET /v1/publish-jobs`、`POST /v1/publish-jobs/resume`、`POST /v1/publish-jobs/{jid}/retry`、
//!   `DELETE /v1/publish-jobs/{jid}`：看队列、601 暂停后继续、重试、移出队列；
//! - `GET /v1/sessions/{id}/thumb?t=`：取一帧 JPEG；`PUT / GET / DELETE /v1/clips/{cid}/cover`：切片封面
//!   （取帧、直播间封面或上传的图片）。
//!
//! 上次投稿结果未知（`submit_state` 为 `unknown`，投稿中服务退出）的切片，要带 `confirm_unknown: true`
//! 才能再发布，否则 409 并提示先到 B 站稿件管理确认。
//!
//! 发布、重试、继续要 `upload.submit`，看队列、取帧、看封面要 `file.view`，改封面要 `clip.edit`，
//! 都由策略层按路由表判断。

use crate::server::api::access::Caller;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::workbench::clips::export::ClipExports;
use crate::server::workbench::clips::publish::queue::{
    self, ActionError, ClipPublisher, EnqueueError, JobView, QueueView, Settings,
};
use crate::server::workbench::clips::publish::{
    Cover, MAX_PARTS, Rendered, StudioOverride, cover_file,
};
use crate::server::workbench::clips::thumb::{self, ThumbError};
use crate::server::workbench::clips::{self, Clip, Mode, State as ClipState};
use crate::server::workbench::recorder::now_ms;
use crate::server::workbench::store;
use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, FromRef, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get};
use biliup::client::StatelessClient;
use serde::{Deserialize, Deserializer, Serialize};
use std::sync::Arc;
use tracing::warn;

/// 一次最多发布多少个切片。
pub const MAX_BATCH: usize = 50;

fn internal(error: impl std::fmt::Display) -> Response {
    tracing::error!(error = %error, "切片发布接口出错");
    (StatusCode::INTERNAL_SERVER_ERROR, "切片发布接口出错").into_response()
}

fn bad_request(message: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, message.into()).into_response()
}

fn conflict(message: impl Into<String>) -> Response {
    (StatusCode::CONFLICT, message.into()).into_response()
}

/// 辅助函数里的拒绝：状态码和一句给人看的话。
type Rejection = (StatusCode, String);

fn failed(error: impl std::fmt::Display) -> Rejection {
    tracing::error!(error = %error, "切片发布接口出错");
    (StatusCode::INTERNAL_SERVER_ERROR, "切片发布接口出错".into())
}

fn clip_not_found() -> Response {
    (StatusCode::NOT_FOUND, "切片不存在，可能已经被删掉了").into_response()
}

/// 区分「没给」和「给了 null」。
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// 发布设置：给了就用给的（`template_id: null` = 用主播绑定的模板），没给就用切片存着的。
#[derive(Debug, Default)]
pub struct PublishSettings {
    pub template_id: Option<Option<i64>>,
    pub studio_override: Option<StudioOverride>,
}

impl PublishSettings {
    fn validate(&self) -> Result<(), String> {
        match &self.studio_override {
            Some(over) => over.validate(),
            None => Ok(()),
        }
    }

    /// 与切片存着的设置合起来。
    fn for_clip(&self, clip: &Clip) -> Settings {
        Settings {
            template_id: self.template_id.unwrap_or(clip.template_id),
            over: self
                .studio_override
                .clone()
                .unwrap_or_else(|| StudioOverride::parse(clip.studio_override.as_deref())),
        }
    }
}

/// `POST /v1/clips/{cid}/publish` 的请求体。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishClip {
    #[serde(default, deserialize_with = "present")]
    pub template_id: Option<Option<i64>>,
    #[serde(default)]
    pub studio_override: Option<StudioOverride>,
    /// 还没导出时怎么导出；默认快速剪。
    #[serde(default)]
    pub mode: Option<Mode>,
    /// 切片上次投稿的结果未知时，用户已到 B 站确认过没有这个稿件。
    #[serde(default)]
    pub confirm_unknown: bool,
}

impl PublishClip {
    fn settings(&self) -> PublishSettings {
        PublishSettings {
            template_id: self.template_id,
            studio_override: self.studio_override.clone(),
        }
    }
}

/// `POST /v1/publish-jobs`、`/v1/publish-jobs/preview` 的请求体。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishBatch {
    pub clip_ids: Vec<i64>,
    /// 合成一个多 P 稿件；默认每个切片一个稿件。
    #[serde(default)]
    pub combine: bool,
    #[serde(default, deserialize_with = "present")]
    pub template_id: Option<Option<i64>>,
    #[serde(default)]
    pub studio_override: Option<StudioOverride>,
    #[serde(default)]
    pub mode: Option<Mode>,
    /// 同 [`PublishClip::confirm_unknown`]，对这一批的切片都算。
    #[serde(default)]
    pub confirm_unknown: bool,
}

impl PublishBatch {
    fn settings(&self) -> PublishSettings {
        PublishSettings {
            template_id: self.template_id,
            studio_override: self.studio_override.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Jobs {
    pub jobs: Vec<JobView>,
    /// 没排进队列的切片和原因；都排上了是空数组。
    pub skipped: Vec<Skipped>,
}

/// 集中发布时没排进队列的一组切片（检查之后、排队之前被另一个请求抢先排了）。
#[derive(Debug, Serialize)]
pub struct Skipped {
    pub clip_ids: Vec<i64>,
    pub reason: String,
}

/// 读出切片并检查：都在、属于同一场、没发布过。按时间排序。
async fn load_clips(pool: &ConnectionPool, ids: &[i64]) -> Result<Vec<Clip>, Rejection> {
    if ids.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "没有选切片".into()));
    }
    let mut list: Vec<Clip> = Vec::with_capacity(ids.len());
    for &id in ids {
        if list.iter().any(|c| c.id == id) {
            continue;
        }
        match clips::get(pool, id).await {
            Ok(Some(clip)) => list.push(clip),
            Ok(None) => {
                return Err((StatusCode::NOT_FOUND, format!("切片 #{id} 不存在")));
            }
            Err(e) => return Err(failed(e)),
        }
    }
    list.sort_by_key(|c| (c.session_id, c.in_ms, c.id));
    Ok(list)
}

/// 每个稿件一组（每个切片一个稿件时一个切片一组）。
fn groups(clips: Vec<Clip>, combine: bool) -> Vec<Vec<Clip>> {
    if combine {
        vec![clips]
    } else {
        clips.into_iter().map(|c| vec![c]).collect()
    }
}

fn check_batch(body: &PublishBatch, clips: &[Clip]) -> Result<(), Rejection> {
    if let Err(message) = body.settings().validate() {
        return Err((StatusCode::BAD_REQUEST, message));
    }
    if clips.len() > MAX_BATCH {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("一次最多发布 {MAX_BATCH} 个切片"),
        ));
    }
    if body.combine {
        if clips.len() > MAX_PARTS {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("一个稿件最多 {MAX_PARTS} 个分 P"),
            ));
        }
        if clips.windows(2).any(|w| w[0].session_id != w[1].session_id) {
            return Err((
                StatusCode::BAD_REQUEST,
                "合成一个稿件的切片要来自同一场直播".into(),
            ));
        }
    } else if clips.len() > 1 && body.settings().studio_override.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "每个切片一个稿件时，标题等按各个切片自己的发布设置；要统一填写请合成一个稿件".into(),
        ));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct PreviewArchive {
    pub clip_ids: Vec<i64>,
    pub template_id: Option<i64>,
    /// 算出来的稿件字段；模板找不到时为 `None`，看 `problem`。
    pub rendered: Option<Rendered>,
    /// 发不了的原因（没有模板、没有标签等）。
    pub problem: Option<String>,
    pub cover: Option<Cover>,
}

#[derive(Debug, Serialize)]
pub struct Preview {
    pub archives: Vec<PreviewArchive>,
}

async fn preview_group(
    pool: &ConnectionPool,
    exports: &ClipExports,
    group: &[Clip],
    body: &PublishBatch,
) -> PreviewArchive {
    let settings = body.settings().for_clip(&group[0]);
    let clip_ids = group.iter().map(|c| c.id).collect();
    let session_id = group[0].session_id;
    match queue::archive(pool, exports, session_id, group, &settings).await {
        Ok(archive) => PreviewArchive {
            clip_ids,
            template_id: Some(archive.template.id),
            problem: archive.problem(),
            rendered: Some(archive.render()),
            cover: settings.over.cover.clone(),
        },
        Err(problem) => PreviewArchive {
            clip_ids,
            template_id: settings.template_id,
            rendered: None,
            problem: Some(problem),
            cover: settings.over.cover.clone(),
        },
    }
}

/// `POST /v1/publish-jobs/preview`
pub async fn preview_publish(
    State(pool): State<ConnectionPool>,
    State(exports): State<Arc<ClipExports>>,
    Json(body): Json<PublishBatch>,
) -> Response {
    let clips = match load_clips(&pool, &body.clip_ids).await {
        Ok(clips) => clips,
        Err(rejection) => return rejection.into_response(),
    };
    if let Err(rejection) = check_batch(&body, &clips) {
        return rejection.into_response();
    }
    let mut archives = Vec::new();
    for group in groups(clips, body.combine) {
        archives.push(preview_group(&pool, &exports, &group, &body).await);
    }
    Json(Preview { archives }).into_response()
}

async fn enqueue(
    caller: &Caller,
    pool: &ConnectionPool,
    exports: &ClipExports,
    publisher: &ClipPublisher,
    body: &PublishBatch,
    clips: Vec<Clip>,
) -> Response {
    if let Err(rejection) = check_batch(body, &clips) {
        return rejection.into_response();
    }
    if let Some(clip) = clips.iter().find(|c| c.state == ClipState::Published) {
        return conflict(format!(
            "切片 #{} 已经发布过了（{}）",
            clip.id,
            clip.archive_bvid.as_deref().unwrap_or("稿件号未知")
        ));
    }
    let groups = groups(clips, body.combine);
    // 先全部检查一遍（模板、标签、封面、是否已在队列里），有一个不行就都不排
    for group in &groups {
        let settings = body.settings().for_clip(&group[0]);
        let problem =
            match queue::archive(pool, exports, group[0].session_id, group, &settings).await {
                Ok(archive) => archive.problem(),
                Err(problem) => Some(problem),
            };
        if let Some(problem) = problem {
            let which = if groups.len() > 1 {
                format!("切片 #{}：", group[0].id)
            } else {
                String::new()
            };
            return conflict(format!("{which}{problem}"));
        }
        match publisher.check(group, body.confirm_unknown) {
            Ok(()) => {}
            Err(EnqueueError::Invalid(m)) => return bad_request(m),
            Err(EnqueueError::Conflict(m)) => return conflict(m),
        }
    }
    let mode = body.mode.unwrap_or(Mode::Quick);
    let (jobs, skipped) = enqueue_groups(publisher, &groups, body, mode, caller.subject.user_id);
    accepted(jobs, skipped)
}

/// 逐组排队。上面已经检查过，这里还排不上的只可能是同时有别的请求排了同一个切片，
/// 记下来告诉调用方，其余照排。
fn enqueue_groups(
    publisher: &ClipPublisher,
    groups: &[Vec<Clip>],
    body: &PublishBatch,
    mode: Mode,
    created_by: Option<i64>,
) -> (Vec<JobView>, Vec<Skipped>) {
    let mut jobs = Vec::new();
    let mut skipped = Vec::new();
    for group in groups {
        let settings = body.settings().for_clip(&group[0]);
        match publisher.enqueue(
            group[0].session_id,
            group,
            settings,
            mode,
            created_by,
            body.confirm_unknown,
        ) {
            Ok(job) => jobs.push(job),
            Err(EnqueueError::Invalid(reason) | EnqueueError::Conflict(reason)) => {
                warn!(%reason, "集中发布时有切片没排进队列");
                skipped.push(Skipped {
                    clip_ids: group.iter().map(|c| c.id).collect(),
                    reason,
                });
            }
        }
    }
    (jobs, skipped)
}

/// 排上了至少一个稿件就是 202，没排上的列在 `skipped` 里；一个都没排上是 409。
fn accepted(jobs: Vec<JobView>, skipped: Vec<Skipped>) -> Response {
    if jobs.is_empty() {
        let reasons: Vec<&str> = skipped.iter().map(|s| s.reason.as_str()).collect();
        return conflict(reasons.join("；"));
    }
    (StatusCode::ACCEPTED, Json(Jobs { jobs, skipped })).into_response()
}

/// `POST /v1/clips/{cid}/publish`：给了发布设置就先存到切片上，再排进发布队列；返回 202。
pub async fn publish_clip(
    caller: Caller,
    State(pool): State<ConnectionPool>,
    State(exports): State<Arc<ClipExports>>,
    State(publisher): State<Arc<ClipPublisher>>,
    Path(cid): Path<i64>,
    Json(body): Json<PublishClip>,
) -> Response {
    if let Err(message) = body.settings().validate() {
        return bad_request(message);
    }
    let _admission = publisher.lock_session_admission().await;
    let mut clip = match clips::get(&pool, cid).await {
        Ok(Some(clip)) => clip,
        Ok(None) => return clip_not_found(),
        Err(e) => return internal(e),
    };
    if body.settings().template_id.is_some() || body.settings().studio_override.is_some() {
        let settings = body.settings().for_clip(&clip);
        match clips::set_publish_settings(
            &pool,
            cid,
            settings.template_id,
            settings.over.to_json().as_deref(),
            now_ms(),
        )
        .await
        {
            Ok(Some(saved)) => clip = saved,
            Ok(None) => return clip_not_found(),
            Err(e) => return internal(e),
        }
    }
    let batch = PublishBatch {
        clip_ids: vec![cid],
        mode: body.mode,
        confirm_unknown: body.confirm_unknown,
        ..PublishBatch::default()
    };
    enqueue(&caller, &pool, &exports, &publisher, &batch, vec![clip]).await
}

/// `POST /v1/publish-jobs`：任何一个切片发不了（模板、标签、封面，已发布，已在队列里）就都不排，
/// 返回 409；否则 202，`{"jobs": [...], "skipped": [...]}`。
pub async fn publish_batch(
    caller: Caller,
    State(pool): State<ConnectionPool>,
    State(exports): State<Arc<ClipExports>>,
    State(publisher): State<Arc<ClipPublisher>>,
    Json(body): Json<PublishBatch>,
) -> Response {
    let _admission = publisher.lock_session_admission().await;
    let clips = match load_clips(&pool, &body.clip_ids).await {
        Ok(clips) => clips,
        Err(rejection) => return rejection.into_response(),
    };
    enqueue(&caller, &pool, &exports, &publisher, &body, clips).await
}

#[derive(Debug, Default, Deserialize)]
pub struct JobsQuery {
    /// 只看这一场的任务。
    pub session: Option<i64>,
}

/// `GET /v1/publish-jobs?session=`
pub async fn list_publish_jobs(
    State(pool): State<ConnectionPool>,
    State(publisher): State<Arc<ClipPublisher>>,
    Query(query): Query<JobsQuery>,
) -> Result<Json<QueueView>, Response> {
    let Some(session) = query.session else {
        return Ok(Json(publisher.view(None)));
    };
    let members = crate::server::workbench::session_groups::timeline(&pool, session)
        .await
        .map_err(internal)?;
    let mut view = publisher.view(None);
    view.jobs.retain(|job| {
        job.session_id == session
            || members
                .iter()
                .any(|member| member.source_session_id == job.session_id)
    });
    Ok(Json(view))
}

/// `POST /v1/publish-jobs/resume`：601 暂停后继续。
pub async fn resume_publish(State(publisher): State<Arc<ClipPublisher>>) -> Json<QueueView> {
    publisher.resume();
    Json(publisher.view(None))
}

fn action_error(e: ActionError) -> Response {
    match e {
        ActionError::NotFound => (
            StatusCode::NOT_FOUND,
            "发布任务不存在（服务重启后队列会清空）",
        )
            .into_response(),
        ActionError::Conflict(m) => conflict(m),
    }
}

/// `POST /v1/publish-jobs/{jid}/retry`
pub async fn retry_publish(
    State(publisher): State<Arc<ClipPublisher>>,
    Path(jid): Path<u64>,
) -> Response {
    match publisher.retry(jid) {
        Ok(job) => (StatusCode::ACCEPTED, Json(job)).into_response(),
        Err(e) => action_error(e),
    }
}

/// `DELETE /v1/publish-jobs/{jid}`：进行中的任务返回 202 和正在取消的任务，投稿已发出时 409。
pub async fn remove_publish(
    State(publisher): State<Arc<ClipPublisher>>,
    Path(jid): Path<u64>,
) -> Response {
    match publisher.remove(jid) {
        Ok(true) => (StatusCode::ACCEPTED, Json(publisher.job(jid))).into_response(),
        Ok(false) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => action_error(e),
    }
}

#[derive(Debug, Deserialize)]
pub struct ThumbQuery {
    pub t: i64,
    #[serde(default)]
    pub w: Option<u32>,
}

fn jpeg(bytes: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        bytes,
    )
        .into_response()
}

fn thumb_error(e: ThumbError) -> Response {
    match e {
        ThumbError::NoFfmpeg(m) => (StatusCode::SERVICE_UNAVAILABLE, m).into_response(),
        ThumbError::Unavailable(m) => conflict(m),
        ThumbError::Failed(m) => (StatusCode::UNPROCESSABLE_ENTITY, m).into_response(),
    }
}

/// `GET /v1/sessions/{id}/thumb?t=<场次毫秒>&w=<宽>`：那一帧的 JPEG。
pub async fn get_session_thumb(
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
    Query(query): Query<ThumbQuery>,
) -> Response {
    match store::session(&pool, id).await {
        Ok(Some(_)) => {}
        Ok(None) => return (StatusCode::NOT_FOUND, "场次不存在").into_response(),
        Err(e) => return internal(e),
    }
    match thumb::frame(&pool, id, query.t, query.w.unwrap_or(480)).await {
        Ok(bytes) => jpeg(bytes),
        Err(e) => thumb_error(e),
    }
}

/// 图片类型（按文件头认），不是图片时为 `None`。
fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoverRequest {
    /// 从录像取这一帧（场次毫秒）。
    #[serde(default)]
    pub t: Option<i64>,
    /// 用开播时记下的直播间封面。
    #[serde(default)]
    pub live: bool,
}

pub(super) async fn write_cover(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    static NEXT_COVER_TMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let seq = NEXT_COVER_TMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let part = path.with_extension(format!("{}.{seq}.jpg.part", std::process::id()));
    if let Err(err) = tokio::fs::write(&part, bytes).await {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(err);
    }
    for attempt in 0..5u8 {
        match tokio::fs::rename(&part, path).await {
            Ok(()) => return Ok(()),
            Err(err)
                if cfg!(windows)
                    && attempt < 4
                    && (err.kind() == std::io::ErrorKind::PermissionDenied
                        || matches!(err.raw_os_error(), Some(5 | 32))) =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(5 * u64::from(attempt + 1)))
                    .await;
            }
            Err(err) => {
                let _ = tokio::fs::remove_file(&part).await;
                return Err(err);
            }
        }
    }
    tokio::fs::rename(&part, path).await
}

const MAX_COVER_REDIRECTS: usize = 5;
const LIVE_COVER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const LIVE_COVER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";

pub(crate) fn is_public_cover_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_unspecified()
                || v.is_broadcast()
                || v.is_documentation()
                || v.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (18..20).contains(&b)))
        }
        std::net::IpAddr::V6(v) => {
            if let Some(v4) = v.to_ipv4_mapped() {
                return is_public_cover_ip(std::net::IpAddr::V4(v4));
            }
            let s = v.segments();
            (s[0] & 0xe000) == 0x2000
                && s[0] != 0x2002
                && !(s[0] == 0x2001 && (s[1] == 0 || s[1] == 0x0db8))
        }
    }
}

fn parse_cover_url(raw: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| "封面地址无效".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
        || url.port_or_known_default().is_none()
    {
        return Err("封面地址必须是合法的 HTTP(S) 地址".into());
    }
    Ok(url)
}

async fn resolve_public_cover_host(
    host: &str,
    port: u16,
) -> Result<Vec<std::net::SocketAddr>, String> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if !is_public_cover_ip(ip) {
            return Err("封面地址不能指向本机、内网或保留网络".into());
        }
        return Ok(vec![std::net::SocketAddr::new(ip, port)]);
    }
    let addresses: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| "无法解析封面域名".to_string())?
        .collect();
    if addresses.is_empty() || addresses.iter().any(|addr| !is_public_cover_ip(addr.ip())) {
        return Err("封面地址不能指向本机、内网或保留网络".into());
    }
    Ok(addresses)
}

async fn fetch_live_cover_with<F, Fut>(
    raw_url: &str,
    referer: &str,
    mut resolve: F,
) -> Result<Vec<u8>, String>
where
    F: FnMut(String, u16) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<std::net::SocketAddr>, String>>,
{
    let deadline = tokio::time::Instant::now() + LIVE_COVER_TIMEOUT;
    let mut url = parse_cover_url(raw_url)?;
    for hop in 0..=MAX_COVER_REDIRECTS {
        let host = url
            .host_str()
            .ok_or_else(|| "封面地址无效".to_string())?
            .trim_matches(['[', ']'])
            .to_owned();
        let port = url
            .port_or_known_default()
            .ok_or_else(|| "封面端口无效".to_string())?;
        let addresses = tokio::time::timeout_at(deadline, resolve(host.clone(), port))
            .await
            .map_err(|_| "封面 DNS 解析超时".to_string())??;
        if addresses.is_empty() {
            return Err("无法解析封面地址".into());
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("下载超时".into());
        }
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(remaining)
            .timeout(remaining)
            .user_agent(LIVE_COVER_UA);
        if host.parse::<std::net::IpAddr>().is_err() {
            builder = builder.resolve_to_addrs(&host, &addresses);
        }
        let http = builder
            .build()
            .map_err(|_| "初始化封面请求失败".to_string())?;
        let mut request = http.get(url.clone());
        if let Ok(value) = HeaderValue::from_str(referer) {
            request = request.header(header::REFERER, value);
        }
        let mut response = tokio::time::timeout_at(deadline, request.send())
            .await
            .map_err(|_| "下载超时".to_string())?
            .map_err(|e| e.without_url().to_string())?;
        let status = response.status();
        if status.is_redirection() {
            if hop == MAX_COVER_REDIRECTS {
                return Err("封面重定向次数过多".into());
            }
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "封面重定向无效".to_string())?;
            let joined = url
                .join(location)
                .map_err(|_| "封面重定向无效".to_string())?;
            let next = parse_cover_url(joined.as_str())?;
            if url.scheme() == "https" && next.scheme() != "https" {
                return Err("封面重定向不允许降级为 HTTP".into());
            }
            url = next;
            continue;
        }
        if !status.is_success() {
            return Err(format!("HTTP {}", status.as_u16()));
        }
        let declared_len = response.content_length().or_else(|| {
            response
                .headers()
                .get(header::CONTENT_LENGTH)?
                .to_str()
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()
        });
        if declared_len.is_some_and(|len| len > thumb::MAX_JPEG_BYTES as u64) {
            return Err("封面超过 5 MB 上限".into());
        }
        let initial_cap = declared_len.map_or(0, |len| {
            (len as usize).min(thumb::MAX_JPEG_BYTES).min(64 * 1024)
        });
        let mut bytes = Vec::with_capacity(initial_cap);
        while let Some(chunk) = tokio::time::timeout_at(deadline, response.chunk())
            .await
            .map_err(|_| "下载超时".to_string())?
            .map_err(|e| e.without_url().to_string())?
        {
            let next_len = bytes.len().saturating_add(chunk.len());
            if next_len > thumb::MAX_JPEG_BYTES {
                return Err("封面超过 5 MB 上限".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        if image_type(&bytes).is_none() {
            return Err("下载内容不是支持的图片格式".into());
        }
        return Ok(bytes);
    }
    Err("封面重定向次数过多".into())
}

async fn live_cover(
    pool: &ConnectionPool,
    _client: &StatelessClient,
    session_id: i64,
) -> Result<Vec<u8>, Rejection> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT live_cover_path, url FROM stream_sessions WHERE id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await
            .map_err(failed)?;
    let Some((url, room)) = row.filter(|(url, _)| url.starts_with("http")) else {
        return Err((
            StatusCode::CONFLICT,
            "这一场没有记下直播间封面，改用取帧或上传图片".into(),
        ));
    };
    fetch_live_cover_with(&url, &room, |host, port| async move {
        resolve_public_cover_host(&host, port).await
    })
    .await
    .map_err(|reason| {
        (
            StatusCode::CONFLICT,
            format!("直播间封面下载失败（{reason}），改用取帧或上传图片"),
        )
    })
}

const COVER_TOO_LARGE: &str = "封面图片最大 5 MB，压缩或裁小一点再上传";

/// `/v1/clips/{cid}/cover` 的 GET / PUT / DELETE。上传的图片最大 [`thumb::MAX_JPEG_BYTES`]，
/// 比 axum 默认的请求体上限（2 MB）大，所以只在这条路由上放宽。
pub fn cover_route<S>() -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
    ConnectionPool: FromRef<S>,
    Arc<ClipExports>: FromRef<S>,
    StatelessClient: FromRef<S>,
{
    get(get_clip_cover)
        .put(put_clip_cover)
        .delete(delete_clip_cover)
        .layer(DefaultBodyLimit::max(thumb::MAX_JPEG_BYTES))
}

/// `PUT /v1/clips/{cid}/cover`：JSON `{"t": 毫秒}` 取帧、`{"live": true}` 用直播间封面，
/// 或者直接上传图片（`Content-Type: image/jpeg|png|webp`，最大 5 MB）。存好后切片的发布设置改用它。
pub async fn put_clip_cover(
    State(pool): State<ConnectionPool>,
    State(exports): State<Arc<ClipExports>>,
    State(client): State<StatelessClient>,
    Path(cid): Path<i64>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match body {
        Ok(body) => body,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return (StatusCode::PAYLOAD_TOO_LARGE, COVER_TOO_LARGE).into_response();
        }
        Err(rejection) => return rejection.into_response(),
    };
    let clip = match clips::get(&pool, cid).await {
        Ok(Some(clip)) => clip,
        Ok(None) => return clip_not_found(),
        Err(e) => return internal(e),
    };
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let (bytes, cover) = if content_type.starts_with("application/json") {
        let request: CoverRequest = match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => return bad_request(format!("请求体不对：{e}")),
        };
        match (request.t, request.live) {
            (Some(t), false) => {
                match thumb::frame(&pool, clip.session_id, t, thumb::MAX_WIDTH).await {
                    Ok(bytes) => (bytes, Cover::Frame { t_ms: t.max(0) }),
                    Err(e) => return thumb_error(e),
                }
            }
            (None, true) => match live_cover(&pool, &client, clip.session_id).await {
                Ok(bytes) => (bytes, Cover::Live),
                Err(rejection) => return rejection.into_response(),
            },
            _ => return bad_request("要么给 t（取帧），要么给 live: true"),
        }
    } else {
        if body.len() > thumb::MAX_JPEG_BYTES {
            return (StatusCode::PAYLOAD_TOO_LARGE, COVER_TOO_LARGE).into_response();
        }
        if image_type(&body).is_none() {
            return (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "只支持 JPEG、PNG、WebP 图片",
            )
                .into_response();
        }
        (body.to_vec(), Cover::Upload)
    };
    let path = cover_file(&exports.dir(clip.session_id), cid);
    if let Err(e) = write_cover(&path, &bytes).await {
        return internal(format!("保存封面失败：{e}"));
    }
    let mut over = StudioOverride::parse(clip.studio_override.as_deref());
    over.cover = Some(cover);
    match clips::set_publish_settings(
        &pool,
        cid,
        clip.template_id,
        over.to_json().as_deref(),
        now_ms(),
    )
    .await
    {
        Ok(Some(_)) => Json(over).into_response(),
        Ok(None) => clip_not_found(),
        Err(e) => internal(e),
    }
}

/// `GET /v1/clips/{cid}/cover`
pub async fn get_clip_cover(
    State(pool): State<ConnectionPool>,
    State(exports): State<Arc<ClipExports>>,
    Path(cid): Path<i64>,
) -> Response {
    let clip = match clips::get(&pool, cid).await {
        Ok(Some(clip)) => clip,
        Ok(None) => return clip_not_found(),
        Err(e) => return internal(e),
    };
    let path = cover_file(&exports.dir(clip.session_id), cid);
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let kind = image_type(&bytes).unwrap_or("application/octet-stream");
            crate::server::api::renders::sandbox_media_response(
                (
                    [
                        (header::CONTENT_TYPE, HeaderValue::from_static(kind)),
                        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                    ],
                    bytes,
                )
                    .into_response(),
            )
        }
        Err(_) => (StatusCode::NOT_FOUND, "这个切片没有自己的封面").into_response(),
    }
}

/// `DELETE /v1/clips/{cid}/cover`：删掉切片封面，改回模板的封面。
pub async fn delete_clip_cover(
    State(pool): State<ConnectionPool>,
    State(exports): State<Arc<ClipExports>>,
    Path(cid): Path<i64>,
) -> Response {
    let clip = match clips::get(&pool, cid).await {
        Ok(Some(clip)) => clip,
        Ok(None) => return clip_not_found(),
        Err(e) => return internal(e),
    };
    let _ = tokio::fs::remove_file(cover_file(&exports.dir(clip.session_id), cid)).await;
    let mut over = StudioOverride::parse(clip.studio_override.as_deref());
    over.cover = None;
    match clips::set_publish_settings(
        &pool,
        cid,
        clip.template_id,
        over.to_json().as_deref(),
        now_ms(),
    )
    .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => internal(e),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod live_cover_tests {
    use super::*;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use axum::Router;
    use axum::body::Body;
    use axum::routing::get;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn private_loopback_link_local_and_mapped_ips_are_rejected() {
        for blocked in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            "::ffff:127.0.0.1".parse().unwrap(),
            "fe80::1".parse().unwrap(),
            "fc00::1".parse().unwrap(),
            "2001:db8::1".parse().unwrap(),
        ] {
            assert!(!is_public_cover_ip(blocked), "{blocked} must be blocked");
        }
        for allowed in [
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            "2606:2800:220:1:248:1893:25c8:1946".parse().unwrap(),
        ] {
            assert!(is_public_cover_ip(allowed), "{allowed} must be allowed");
        }
    }

    #[tokio::test]
    async fn live_cover_blocks_loopback_and_private_ssrf_before_connecting() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let internal_app = Router::new().fallback(get(move || {
            let hits = hits_clone.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Bytes::from_static(b"\x89PNG\r\n\x1a\n00000000")
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, internal_app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let client = StatelessClient::default();

        for ssrf_url in [
            format!("http://127.0.0.1:{}/cover.png", addr.port()),
            format!("http://localhost:{}/cover.png", addr.port()),
            format!("http://[::1]:{}/cover.png", addr.port()),
            "http://169.254.169.254/latest/meta-data/".to_string(),
            "http://10.0.0.1/cover.png".to_string(),
            "http://192.168.1.1/cover.png".to_string(),
        ] {
            let session_id: i64 = sqlx::query_scalar(
                "INSERT INTO stream_sessions (name, url, title, date, live_cover_path, started_at, ended_at)
                 VALUES ('主播', 'https://live.bilibili.com/9', '直播', '2026-09-24 00:00:00', ?, 1, 2)
                 RETURNING id",
            )
            .bind(&ssrf_url)
            .fetch_one(&pool)
            .await
            .unwrap();

            let (status, message) = live_cover(&pool, &client, session_id).await.unwrap_err();
            assert_eq!(status, StatusCode::CONFLICT, "{ssrf_url}");
            assert!(
                message.contains("内网") || message.contains("下载失败"),
                "{message}"
            );

            let clip = clips::insert(
                &pool,
                session_id,
                &clips::NewClip {
                    marker_id: None,
                    in_ms: 0,
                    out_ms: 1000,
                    title: "ssrf".into(),
                    created_by: None,
                    created_at: 1,
                },
            )
            .await
            .unwrap();
            #[derive(Clone, FromRef)]
            struct CoverTestState {
                pool: ConnectionPool,
                exports: Arc<ClipExports>,
                client: StatelessClient,
            }
            let app = Router::new()
                .route("/v1/clips/{cid}/cover", cover_route())
                .with_state(CoverTestState {
                    pool: pool.clone(),
                    exports: Arc::new(ClipExports::new(pool.clone(), dir.path().join("clips"))),
                    client: client.clone(),
                });
            let req = axum::http::Request::builder()
                .method("PUT")
                .uri(format!("/v1/clips/{}/cover", clip.id))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{\"live\":true}"))
                .unwrap();
            let resp = tower::ServiceExt::oneshot(app, req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::CONFLICT, "{ssrf_url}");
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "内网/环回地址必须在建连前被拦截"
        );
    }

    #[tokio::test]
    async fn live_cover_aborts_oversized_streams_and_blocks_redirect_ssrf() {
        let internal_hits = Arc::new(AtomicUsize::new(0));
        let internal_hits_clone = internal_hits.clone();
        let internal_app = Router::new().fallback(get(move || {
            let hits = internal_hits_clone.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Bytes::from_static(b"\x89PNG\r\n\x1a\n00000000")
            }
        }));
        let internal_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let internal_addr = internal_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(internal_listener, internal_app).await.unwrap() });

        let declared_chunks = Arc::new(AtomicUsize::new(0));
        let stream_chunks = Arc::new(AtomicUsize::new(0));
        let seen_referer = Arc::new(std::sync::Mutex::new(None));
        let declared_clone = declared_chunks.clone();
        let stream_clone = stream_chunks.clone();
        let referer_clone = seen_referer.clone();

        let cdn_app = Router::new()
            .route(
                "/ok.png",
                get(move |headers: HeaderMap| {
                    let referer_slot = referer_clone.clone();
                    async move {
                        *referer_slot.lock().unwrap() = headers
                            .get(header::REFERER)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
                        png.extend_from_slice(&[0u8; 64]);
                        ([("content-type", "image/png")], png)
                    }
                }),
            )
            .route(
                "/redirect-internal",
                get(move || async move {
                    (
                        StatusCode::FOUND,
                        [(
                            header::LOCATION,
                            format!("http://{internal_addr}/secret.png"),
                        )],
                    )
                }),
            )
            .route(
                "/declared-huge.jpg",
                get(move || {
                    let produced = declared_clone.clone();
                    async move {
                        let stream = futures::stream::iter((0..16usize).map(move |_| {
                            produced.fetch_add(1, Ordering::SeqCst);
                            Ok::<_, std::io::Error>(Bytes::from(vec![0xff; 1024 * 1024]))
                        }));
                        (
                            [(
                                header::CONTENT_LENGTH,
                                (thumb::MAX_JPEG_BYTES + 1024 * 1024).to_string(),
                            )],
                            Body::from_stream(stream),
                        )
                    }
                }),
            )
            .route(
                "/stream-huge.jpg",
                get(move || {
                    let produced = stream_clone.clone();
                    async move {
                        // 共 50 MiB 分块流（无 Content-Length），客户端必须在刚越过 5 MiB 时立即断开
                        let stream = futures::stream::iter((0..50usize).map(move |idx| {
                            produced.fetch_add(1, Ordering::SeqCst);
                            let mut chunk = vec![0u8; 1024 * 1024];
                            if idx == 0 {
                                chunk[..3].copy_from_slice(&[0xff, 0xd8, 0xff]);
                            }
                            Ok::<_, std::io::Error>(Bytes::from(chunk))
                        }));
                        Body::from_stream(stream)
                    }
                }),
            );
        let cdn_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cdn_addr = cdn_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(cdn_listener, cdn_app).await.unwrap() });

        let resolver = move |host: String, port: u16| async move {
            if host == "cdn.public.example" {
                Ok(vec![std::net::SocketAddr::new(cdn_addr.ip(), port)])
            } else {
                resolve_public_cover_host(&host, port).await
            }
        };

        // 1. 合法公网图片（带 Referer）成功下载
        let ok = fetch_live_cover_with(
            &format!("http://cdn.public.example:{}/ok.png", cdn_addr.port()),
            "https://live.bilibili.com/9",
            resolver,
        )
        .await
        .unwrap();
        assert_eq!(image_type(&ok), Some("image/png"));
        assert_eq!(
            seen_referer.lock().unwrap().as_deref(),
            Some("https://live.bilibili.com/9")
        );

        // 2. 公网 URL 302 跳转到环回内网地址：在跳转目标建连前拦截
        let err = fetch_live_cover_with(
            &format!(
                "http://cdn.public.example:{}/redirect-internal",
                cdn_addr.port()
            ),
            "https://live.bilibili.com/9",
            resolver,
        )
        .await
        .unwrap_err();
        assert!(err.contains("内网"), "{err}");
        assert_eq!(internal_hits.load(Ordering::SeqCst), 0);

        // 3. Content-Length 超 5 MiB：在读取响应体前直接拒绝
        let err = fetch_live_cover_with(
            &format!(
                "http://cdn.public.example:{}/declared-huge.jpg",
                cdn_addr.port()
            ),
            "https://live.bilibili.com/9",
            resolver,
        )
        .await
        .unwrap_err();
        assert!(err.contains("5 MB"), "{err}");

        // 4. 无 Content-Length 的 50 MiB 分块流：刚超过 5 MiB 立即中断，绝不全量缓冲进内存
        let err = fetch_live_cover_with(
            &format!(
                "http://cdn.public.example:{}/stream-huge.jpg",
                cdn_addr.port()
            ),
            "https://live.bilibili.com/9",
            resolver,
        )
        .await
        .unwrap_err();
        assert!(err.contains("5 MB"), "{err}");
        let produced = stream_chunks.load(Ordering::SeqCst);
        assert!(
            (6..20).contains(&produced),
            "50 MiB 分块流应在超过 5 MiB 后立即中断，实际生成了 {produced} 个 1 MiB 块"
        );
    }
}
