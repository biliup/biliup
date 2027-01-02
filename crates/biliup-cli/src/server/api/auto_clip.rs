//! 自动切片的连通性测试与状态。
//!
//! - `POST /v1/auto-clip/test`（`config.edit`）：用表单里当前的值（未保存也能测）测 chat、
//!   看图与转写，结果存下来供缩图「自动」使用。表单里的 key 是掩码时换成已保存的 key，规则同保存。
//! - `GET /v1/auto-clip/status`（`file.view`）：是否启用、模型名、能否看图、上限，不含 key 和地址。
//! - `GET /v1/auto-clip/jobs?session_ids=1,2,3`（`file.view`）：多场各自最近的任务，一次最多
//!   [`MAX_JOB_SESSIONS`] 场。
//! - `GET /v1/sessions/{id}/auto-clip`（`file.view`）：这一场最近的任务与它入队时存下的用量预估，不重算。
//! - `POST /v1/sessions/{id}/auto-clip`（`clip.edit`）：不带 `confirm` 只回现算的预估；`confirm: true`
//!   入队并把预估存进任务行（超过每场转写上限、或转写已齐而 chat 用量超过每场上限时拒绝）。
//! - `DELETE /v1/sessions/{id}/auto-clip`（`clip.edit`）：取消排队或运行中的任务。

use crate::server::api::access::Caller;
use crate::server::auto_clip::analyze::ChatBasis;
use crate::server::auto_clip::jobs::{self, Job, NewJob, Trigger};
use crate::server::auto_clip::probe::{self, CheckStatus, ProbeReport, Targets};
use crate::server::auto_clip::runner::{self, Basis};
use crate::server::auto_clip::settings::{
    self, API_KEY_ENV, ASR_API_KEY_ENV, AutoClipConfig, KeySource, Thumbnails, display_host,
};
use crate::server::config::Config;
use crate::server::errors::ApiError;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::workbench::recorder::now_ms;
use crate::server::workbench::{live, store};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::{Arc, RwLock};
use tracing::{info, warn};

pub async fn test_auto_clip(
    State(config): State<Arc<RwLock<Config>>>,
    State(pool): State<ConnectionPool>,
    Json(form): Json<AutoClipConfig>,
) -> Result<Json<ProbeReport>, (StatusCode, Json<ApiError>)> {
    test_auto_clip_with_env(
        &config,
        &pool,
        form,
        std::env::var(API_KEY_ENV).ok(),
        std::env::var(ASR_API_KEY_ENV).ok(),
    )
    .await
}

pub(crate) async fn test_auto_clip_with_env(
    config: &Arc<RwLock<Config>>,
    pool: &ConnectionPool,
    form: AutoClipConfig,
    chat_env_key: Option<String>,
    asr_env_key: Option<String>,
) -> Result<Json<ProbeReport>, (StatusCode, Json<ApiError>)> {
    let stored = config.read().unwrap().auto_clip.clone();
    let form = form.normalized().unwrap_or_default();
    let form = settings::restore_masked_keys(stored.as_ref(), form)
        .map_err(|message| (StatusCode::BAD_REQUEST, Json(ApiError::new(message))))?;
    let (chat_env, asr_env) =
        settings::resolve_test_env_keys(stored.as_ref(), &form, chat_env_key, asr_env_key)
            .map_err(|message| (StatusCode::BAD_REQUEST, Json(ApiError::new(message))))?;
    let targets = Targets::from_config_with_env(&form, chat_env, asr_env);
    let report = probe::run(&probe::client_for(&form), &targets).await;
    info!(
        base_url = ?report.chat_base_url,
        chat_model = ?report.chat_model,
        asr_base_url = ?report.asr_base_url,
        asr_model = ?report.asr_model,
        chat = ?report.chat.status,
        vision = ?report.vision.status,
        asr = ?report.asr.status,
        "自动切片连通性测试"
    );
    if let Err(error) = probe::save(pool, &report).await {
        warn!(%error, "保存自动切片连通性测试结果失败");
    }
    Ok(Json(report))
}

#[derive(Debug, Serialize, PartialEq)]
pub struct StatusView {
    pub enabled: bool,
    /// 填了接口地址和 chat 模型
    pub configured: bool,
    /// 接口地址的主机名，给隐私提示用
    pub api_host: Option<String>,
    pub chat_model: Option<String>,
    pub asr_host: Option<String>,
    pub asr_model: Option<String>,
    pub key_source: Option<KeySource>,
    pub thumbnails: Thumbnails,
    /// 缩图实际开不开：`auto` 时看连通性测试；还没测过当前模型为 `false`
    pub thumbnails_active: bool,
    /// 当前 chat 模型能否看图；没测过为空
    pub vision: Option<bool>,
    /// 当前转写模型有没有分句时间戳；没测过为空
    pub asr_segments: Option<bool>,
    pub max_asr_minutes: u64,
    pub max_chat_tokens: u64,
    pub last_test: Option<LastTest>,
    /// 本机是否有可用的 FFmpeg（音频抽轨与缩略图强依赖）
    pub ffmpeg_available: bool,
    pub ffmpeg_error: Option<String>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct LastTest {
    pub tested_at: i64,
    pub chat: CheckStatus,
    pub vision: CheckStatus,
    pub asr: CheckStatus,
}

pub async fn auto_clip_status(
    State(config): State<Arc<RwLock<Config>>>,
    State(pool): State<ConnectionPool>,
) -> Json<StatusView> {
    let current = config.read().unwrap().auto_clip.clone().unwrap_or_default();
    let report = probe::load(&pool).await.unwrap_or_else(|error| {
        warn!(%error, "读取自动切片连通性测试结果失败");
        None
    });
    let ffmpeg = crate::tools::ffmpeg_status().await;
    Json(status_view(
        &current,
        report.as_ref(),
        std::env::var(API_KEY_ENV).ok(),
        ffmpeg.available,
        ffmpeg.error,
    ))
}

fn status_view(
    config: &AutoClipConfig,
    report: Option<&ProbeReport>,
    env_key: Option<String>,
    ffmpeg_available: bool,
    ffmpeg_error: Option<String>,
) -> StatusView {
    let vision = report
        .filter(|report| report.matches_chat(config))
        .and_then(|report| report.vision.capable);
    let asr_segments = report
        .filter(|report| report.matches_asr(config))
        .and_then(|report| report.asr.capable);
    let thumbnails = config.thumbnails();
    StatusView {
        enabled: config.enabled,
        configured: config.base_url.is_some() && config.chat_model.is_some(),
        api_host: config.base_url.as_deref().and_then(display_host),
        chat_model: config.chat_model.clone(),
        asr_host: config.asr_base_url().and_then(display_host),
        asr_model: config.asr_model.clone(),
        key_source: config.chat_key_with(env_key).map(|(_, source)| source),
        thumbnails,
        thumbnails_active: match thumbnails {
            Thumbnails::On => true,
            Thumbnails::Off => false,
            Thumbnails::Auto => vision == Some(true),
        },
        vision,
        asr_segments,
        max_asr_minutes: config.max_asr_minutes(),
        max_chat_tokens: config.max_chat_tokens(),
        last_test: report.map(|report| LastTest {
            tested_at: report.tested_at,
            chat: report.chat.status,
            vision: report.vision.status,
            asr: report.asr.status,
        }),
        ffmpeg_available,
        ffmpeg_error,
    }
}

#[derive(Debug, Serialize, PartialEq)]
pub struct SessionAutoClip {
    /// 全局 `auto_clip.enabled`
    pub enabled: bool,
    /// 这一场最近的一条任务
    pub job: Option<Job>,
    /// GET：最近那条任务入队时存下的预估（没有任务或任务早于这一列时为空）；POST：现算的
    pub estimate: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StartAutoClip {
    /// `false`（默认）只回预估，不入队
    pub confirm: bool,
    /// 沿用已转写的部分（默认）；`false` 从头转写
    pub reuse_transcript: bool,
}

impl Default for StartAutoClip {
    fn default() -> Self {
        StartAutoClip {
            confirm: false,
            reuse_transcript: true,
        }
    }
}

use crate::server::errors::{ApiRejection as Rejection, api_error as reject, api_internal};

fn internal(error: sqlx::Error) -> Rejection {
    api_internal("读写自动切片任务失败", error)
}

async fn require_session(pool: &ConnectionPool, id: i64) -> Result<store::SessionRow, Rejection> {
    store::session(pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| reject(StatusCode::NOT_FOUND, "场次不存在"))
}

pub async fn get_session_auto_clip(
    State(config): State<Arc<RwLock<Config>>>,
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
) -> Result<Json<SessionAutoClip>, Rejection> {
    require_session(&pool, id).await?;
    let enabled = config
        .read()
        .unwrap()
        .auto_clip
        .as_ref()
        .is_some_and(|c| c.enabled);
    let job = jobs::latest(&pool, id).await.map_err(internal)?;
    let estimate = job.as_ref().and_then(|job| job.estimate.clone());
    Ok(Json(SessionAutoClip {
        enabled,
        job,
        estimate,
    }))
}

/// 一次最多查多少场：剪辑台一页 10 场，留足余量又不让一条请求拼出过长的 SQL。
pub const MAX_JOB_SESSIONS: usize = 100;

#[derive(Debug, Deserialize)]
pub struct JobsQuery {
    /// 逗号分隔的场次 id
    pub session_ids: String,
}

#[derive(Debug, Serialize)]
pub struct JobList {
    /// 每场最近的一条任务，按场次 id 升序；没有任务的场次不出现
    pub jobs: Vec<Job>,
}

pub async fn list_auto_clip_jobs(
    State(pool): State<ConnectionPool>,
    Query(query): Query<JobsQuery>,
) -> Result<Json<JobList>, Rejection> {
    let mut ids = query
        .session_ids
        .split(',')
        .map(|id| id.trim().parse::<i64>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| reject(StatusCode::BAD_REQUEST, "session_ids 要是逗号分隔的场次 id"))?;
    ids.sort_unstable();
    ids.dedup();
    if ids.len() > MAX_JOB_SESSIONS {
        return Err(reject(
            StatusCode::BAD_REQUEST,
            format!("一次最多查 {MAX_JOB_SESSIONS} 场"),
        ));
    }
    let jobs = jobs::latest_many(&pool, &ids).await.map_err(internal)?;
    Ok(Json(JobList { jobs }))
}

pub async fn start_session_auto_clip(
    State(config): State<Arc<RwLock<Config>>>,
    State(pool): State<ConnectionPool>,
    caller: Caller,
    Path(id): Path<i64>,
    body: Option<Json<StartAutoClip>>,
) -> Result<(StatusCode, Json<SessionAutoClip>), Rejection> {
    let request = body.map(|Json(body)| body).unwrap_or_default();
    let session = require_session(&pool, id).await?;
    let current = config
        .read()
        .unwrap()
        .auto_clip
        .clone()
        .filter(|c| c.enabled)
        .ok_or_else(|| {
            reject(
                StatusCode::CONFLICT,
                "自动切片没有开启：到设置页「自动切片（实验）」里打开并填好转写接口",
            )
        })?;
    if runner::asr_endpoint(&current).is_none() {
        return Err(reject(
            StatusCode::CONFLICT,
            "没有配置转写接口：到设置页「自动切片（实验）」填好转写的接口地址和模型",
        ));
    }
    if runner::chat_endpoint(&current).is_none() {
        return Err(reject(
            StatusCode::CONFLICT,
            "没有配置 chat 接口：到设置页「自动切片（实验）」填好接口地址和 chat 模型",
        ));
    }
    if session.ended_at.is_none() || live::is_recording(id) {
        return Err(reject(StatusCode::CONFLICT, "这一场还在录，下播后再生成"));
    }
    let latest = jobs::latest(&pool, id).await.map_err(internal)?;
    if latest.as_ref().is_some_and(Job::is_active) {
        return Err(reject(
            StatusCode::CONFLICT,
            "这一场已经有排队或运行中的任务",
        ));
    }
    let estimate = runner::estimate(&pool, &current, id, request.reuse_transcript)
        .await
        .map_err(internal)?;
    if estimate.recorded_seconds == 0 {
        return Err(reject(
            StatusCode::CONFLICT,
            "这一场没有录完的分段，没有可以转写的音频",
        ));
    }
    if !request.confirm {
        return Ok((
            StatusCode::OK,
            Json(SessionAutoClip {
                enabled: true,
                job: latest,
                estimate: Some(json!(estimate)),
            }),
        ));
    }
    if estimate.over_limit && estimate.basis == Basis::Silence {
        return Err(reject(
            StatusCode::CONFLICT,
            estimate.message.clone().unwrap_or_default(),
        ));
    }
    if estimate.chat_over_limit && estimate.chat.basis == ChatBasis::Transcript {
        return Err(reject(
            StatusCode::CONFLICT,
            estimate.chat_message.clone().unwrap_or_default(),
        ));
    }
    let now = now_ms();
    let new_job = NewJob::builder()
        .session_id(id)
        .trigger(Trigger::Manual)
        .not_before(now)
        .reuse_transcript(request.reuse_transcript)
        .maybe_created_by(caller.subject.user_id)
        .created_at(now)
        .estimate(json!(estimate))
        .build();
    let job = jobs::insert(&pool, &new_job)
        .await
        .map_err(internal)?
        .ok_or_else(|| reject(StatusCode::CONFLICT, "这一场已经有排队或运行中的任务"))?;
    info!(
        session = id,
        job = job.id,
        asr_seconds = estimate.asr_seconds,
        chat_tokens = estimate.chat.tokens,
        "自动切片：手动生成候选入队"
    );
    runner::kick();
    Ok((
        StatusCode::CREATED,
        Json(SessionAutoClip {
            enabled: true,
            estimate: job.estimate.clone(),
            job: Some(job),
        }),
    ))
}

pub async fn cancel_session_auto_clip(
    State(pool): State<ConnectionPool>,
    Path(id): Path<i64>,
) -> Result<Json<Job>, Rejection> {
    require_session(&pool, id).await?;
    let job = jobs::cancel(&pool, id, now_ms())
        .await
        .map_err(internal)?
        .ok_or_else(|| reject(StatusCode::NOT_FOUND, "这一场没有排队或运行中的任务"))?;
    info!(session = id, job = job.id, "自动切片：任务已取消");
    Ok(Json(job))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod error_scrub_tests {
    use super::*;

    #[test]
    fn internal_error_scrubs_raw_sqlx_details() {
        let (status, Json(err)) = internal(sqlx::Error::Protocol(
            "sqlite3: no such table: auto_clip_jobs".into(),
        ));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let body = serde_json::to_string(&err).unwrap();
        assert!(!body.contains("sqlite3"));
        assert!(!body.contains("auto_clip_jobs"));
    }
}
