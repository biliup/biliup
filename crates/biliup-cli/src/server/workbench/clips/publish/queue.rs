//! 切片发布队列：一次只发一个稿件，不占录播自动上传的 UActor。
//!
//! 一个任务 = 一个稿件（每个切片一个稿件，或几个切片合成一个多 P 稿件），依次：
//! 1. 需要时先导出（没导出过、导出失败、产物不见了的切片按 `mode` 导出，已经在导出的等它）；
//! 2. 登录 B 站、选线路（[`initialize_upload_context`]），逐 P 上传（[`upload_single_file_with_progress`]）；
//! 3. 上传封面、投稿（[`submit_to_bilibili`]），成功后记下稿件号，撤销切片对源录像的引用。
//!
//! B 站返回 601（上传太频繁）时整个队列暂停，等用户点「继续」，不自动重试。失败的任务留着原因，
//! 重试时已经传好的 P 不再重传。任务只在内存里：服务重启后队列清空，已发布的切片不受影响。
//! 进行中的任务移出队列时只记下取消，任务在分块之间、投稿之前看到后停下，记为已取消；
//! 投稿请求发出之后就撤不回了，这时拒绝取消，任务照常记成已发布。
//! 只有「投稿中」落库（`clips.submit_state`）：投稿返回后、记账前服务退出的切片，重启后记为
//! 投稿结果未知，再次发布要用户先去 B 站确认过（`confirm_unknown`）。

use super::{Archive, ClipVars, StudioOverride, cover_file, session_info, template_for};
use crate::server::common::upload::{
    UploadContext, initialize_upload_context, submit_to_bilibili, upload_single_file_with_progress,
};
use crate::server::common::upload_observation::{NewTask, UploadObservations};
use crate::server::config::Config;
use crate::server::errors::AppError;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::models::upload_streamer::UploadStreamer;
use crate::server::workbench::clips::export::ClipExports;
use crate::server::workbench::clips::{self, Clip, Mode, State as ClipState};
use crate::server::workbench::recorder::now_ms;
use crate::server::workbench::store;
use async_trait::async_trait;
use biliup::bilibili::{Studio, Video};
use biliup::client::StatelessClient;
use biliup::error::Kind;
use error_stack::Report;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;
use tokio::sync::Notify;
use tracing::{info, warn};

/// 队列里最多留多少个已结束的任务（成功的先丢）。
const KEEP_FINISHED: usize = 200;
/// 等导出时多久看一次。
const EXPORT_POLL: Duration = Duration::from_millis(500);
/// 发现数据库处于 `exporting` 但内存中没有活跃导出任务时的短暂复核窗口。
const ORPHAN_RECHECK_DELAY: Duration = Duration::from_millis(50);
/// 单个切片等待导出的最长时限，防止异常卡住整个串行发布队列。
const EXPORT_TIMEOUT: Duration = Duration::from_secs(2 * 3600);
pub const RATE_LIMITED: &str = "B 站提示上传太频繁，已暂停，稍后点继续";
pub const UNKNOWN_HINT: &str = "请先到 B 站稿件管理确认是否已投稿";
pub const SUBMITTED: &str = "投稿已提交，无法撤回；投完后这里会显示稿件号";

/// 上传、投稿出错。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// 601：暂停队列。
    RateLimited(String),
    /// 投稿请求的结果未知（例如超时）：请求可能已经到达 B 站，不能自动重发。
    Unknown(String),
    Other(String),
}

impl Failure {
    pub(crate) fn message(&self) -> &str {
        match self {
            Failure::RateLimited(m) | Failure::Unknown(m) | Failure::Other(m) => m,
        }
    }
}

/// 投稿成功。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submitted {
    pub bvid: String,
}

/// B 站那一侧：登录、上传、封面、投稿。真实实现是 [`BiliBackend`]，测试里换成假的。
#[async_trait]
pub trait Bilibili: Send + Sync {
    async fn connect(&self, template: &UploadStreamer) -> Result<Box<dyn Connection>, Failure>;
}

#[async_trait]
pub trait Connection: Send + Sync {
    /// `progress` 在每块上传前拿到这块的字节数，返回 `false` 时停止上传。
    async fn upload(
        &self,
        path: &Path,
        progress: &(dyn Fn(usize) -> bool + Send + Sync),
    ) -> Result<Video, Failure>;
    /// 上传封面，返回 B 站的图片地址。
    async fn cover(&self, path: &Path) -> Result<String, Failure>;
    async fn submit(&self, studio: &Studio) -> Result<Submitted, Failure>;
}

/// 从错误链里挑给人看的话：自己的说明（`AppError::Custom`）加上 B 站客户端的原因。
fn describe(report: &Report<AppError>) -> Failure {
    let mut parts: Vec<String> = Vec::new();
    for frame in report.frames() {
        if let Some(kind) = frame.downcast_ref::<Kind>() {
            if let Kind::RateLimit { message, .. } = kind {
                return Failure::RateLimited(format!("{RATE_LIMITED}（{message}）"));
            }
            parts.push(bilibili_message(&kind.to_string(), "投稿"));
        } else if let Some(AppError::Custom(message)) = frame.downcast_ref::<AppError>() {
            parts.push(message.clone());
        }
    }
    parts.dedup();
    if parts.is_empty() {
        parts.push(report.to_string());
    }
    Failure::Other(parts.join("："))
}

/// 投稿请求的网络错误不能安全重试：请求可能已被 B 站处理，但客户端没有收到响应。
fn describe_submit(report: &Report<AppError>) -> Failure {
    if report
        .frames()
        .filter_map(|frame| frame.downcast_ref::<Kind>())
        .any(Kind::is_transient)
    {
        return Failure::Unknown(format!("{UNKNOWN_HINT}（{}）", describe(report).message()));
    }
    describe(report)
}

/// 投稿 / 封面接口出错时库里只给 `ResponseData { code: .., message: ".." .. }` 的 Debug 串，
/// 挑出 code 和 message；`what` 是被拒的东西（投稿、封面）。
fn bilibili_message(text: &str, what: &str) -> String {
    let code = text
        .split("code: ")
        .nth(1)
        .and_then(|rest| rest.split([',', ' ']).next())
        .and_then(|c| c.parse::<i64>().ok());
    let message = text
        .split("message: \"")
        .nth(1)
        .and_then(|rest| rest.split('"').next());
    match (code, message) {
        (Some(code), Some(message)) if text.starts_with("ResponseData") => {
            format!("B 站拒绝了{what}：{message}（code {code}）")
        }
        _ => text.to_string(),
    }
}

/// 测试里不连 B 站：一连就失败。
#[cfg(test)]
pub(crate) struct Offline;

#[cfg(test)]
#[async_trait]
impl Bilibili for Offline {
    async fn connect(&self, _: &UploadStreamer) -> Result<Box<dyn Connection>, Failure> {
        Err(Failure::Other("测试里不连 B 站".into()))
    }
}

/// 真实的 B 站：用上传模板里的账号登录，按全局配置选线路、并发和投稿接口。
pub struct BiliBackend {
    config: Arc<RwLock<Config>>,
    client: StatelessClient,
    repair_audio: bool,
}

impl BiliBackend {
    pub fn new(config: Arc<RwLock<Config>>, client: StatelessClient) -> Self {
        Self {
            config,
            client,
            repair_audio: true,
        }
    }
    pub(crate) fn preserve_files(mut self) -> Self {
        self.repair_audio = false;
        self
    }
}

struct BiliConnection {
    context: UploadContext,
    submit_api: Option<String>,
    repair_audio: bool,
}

#[async_trait]
impl Bilibili for BiliBackend {
    async fn connect(&self, template: &UploadStreamer) -> Result<Box<dyn Connection>, Failure> {
        let config = self
            .config
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let context = initialize_upload_context(&config, &self.client, template)
            .await
            .map_err(|e| describe(&e))?;
        Ok(Box::new(BiliConnection {
            context,
            submit_api: config.submit_api.clone(),
            repair_audio: self.repair_audio,
        }))
    }
}

#[async_trait]
impl Connection for BiliConnection {
    async fn upload(
        &self,
        path: &Path,
        progress: &(dyn Fn(usize) -> bool + Send + Sync),
    ) -> Result<Video, Failure> {
        let result = if self.repair_audio {
            upload_single_file_with_progress(path, &self.context, progress).await
        } else {
            crate::server::common::upload::upload_prepared_file_with_progress(
                path,
                &self.context,
                progress,
            )
            .await
        };
        result.map_err(|e| describe(&e))
    }

    async fn cover(&self, path: &Path) -> Result<String, Failure> {
        let meta = tokio::fs::metadata(path)
            .await
            .map_err(|_| Failure::Other("读取封面文件失败：封面不存在或不可访问".into()))?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_COVER_BYTES {
            return Err(Failure::Other("封面必须为不超过 5 MiB 的图片文件".into()));
        }
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|_| Failure::Other("读取封面文件失败".into()))?;
        self.context
            .bilibili
            .cover_up(&bytes)
            .await
            .map_err(|e| Failure::Other(bilibili_message(&e.to_string(), "封面")))
    }

    async fn submit(&self, studio: &Studio) -> Result<Submitted, Failure> {
        let ret = submit_to_bilibili(&self.context.bilibili, studio, self.submit_api.as_deref())
            .await
            .map_err(|e| describe_submit(&e))?;
        let bvid = ret
            .data
            .as_ref()
            .and_then(|d| d.get("bvid"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_default();
        Ok(Submitted { bvid })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Queued,
    Running,
    /// 601 后暂停，等「继续」。
    Paused,
    Failed,
    Done,
    /// 投稿前被取消，没有投稿。
    Cancelled,
}

impl JobState {
    fn finished(self) -> bool {
        matches!(self, JobState::Done | JobState::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Step {
    Export,
    Upload,
    Submit,
}

/// 发布设置（入队时的快照）。
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub template_id: Option<i64>,
    pub over: StudioOverride,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobView {
    pub id: u64,
    pub session_id: i64,
    /// 各 P 的切片（合成多 P 时有多个）。
    pub clip_ids: Vec<i64>,
    pub combine: bool,
    pub state: JobState,
    pub step: Option<Step>,
    /// 现在在做什么（给人看）。
    pub detail: String,
    pub ratio: Option<f64>,
    /// 已经传好的 P 数。
    pub uploaded: usize,
    pub error: Option<String>,
    pub bvid: Option<String>,
    /// 进行中的任务已被要求取消，还没停下。
    pub cancelling: bool,
    /// 稿件标题（开始上传后才有）。
    pub title: Option<String>,
    pub created_by: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// B 站 UPOS 预上传分片未绑定稿件时的安全复用窗口（6 小时）。
const VIDEO_TOKEN_TTL_MS: i64 = 6 * 60 * 60 * 1000;
const MAX_COVER_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone)]
struct CachedVideo {
    video: Video,
    uploaded_at_ms: i64,
}

impl CachedVideo {
    fn is_expired(&self, now: i64) -> bool {
        now.saturating_sub(self.uploaded_at_ms) >= VIDEO_TOKEN_TTL_MS
    }
}

fn invalidate_expired_videos(videos: &mut [Option<CachedVideo>], now: i64) -> usize {
    let mut cleared = 0;
    for slot in videos.iter_mut() {
        if slot.as_ref().is_some_and(|cached| cached.is_expired(now)) {
            *slot = None;
            cleared += 1;
        }
    }
    cleared
}

fn is_stale_video_submit_error(message: &str) -> bool {
    const STALE_CODES: [&str; 5] = [
        "code 21004",
        "code 21005",
        "code 21026",
        "code 21070",
        "code 21104",
    ];
    if STALE_CODES.iter().any(|code| message.contains(code)) {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("filename")
        || message.contains("视频不存在")
        || message.contains("视频文件不存在")
        || message.contains("视频已过期")
        || message.contains("视频已失效")
        || message.contains("分片不存在")
        || message.contains("分片已过期")
        || message.contains("分P不存在")
        || message.contains("未上传完成")
}

fn data_root_from_exports(exports: &ClipExports) -> PathBuf {
    let Some(exports_root) = exports.dir(0).parent().map(Path::to_path_buf) else {
        return PathBuf::from(".");
    };
    if exports_root.file_name().is_some_and(|n| n == "clips") {
        match exports_root.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => PathBuf::from("."),
        }
    } else if exports_root.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        exports_root
    }
}

struct Job {
    view: JobView,
    settings: Settings,
    mode: Mode,
    /// 各 P 传好之后的结果（含上传完成时间），未过期且未被拒时重试不重传。
    videos: Vec<Option<CachedVideo>>,
    /// 这一轮已经过了投稿前的最后一次取消检查，投稿请求随时会到 B 站。
    submitting: bool,
    /// 投稿请求结果未知；只能由用户确认后重新入队。
    submit_unknown: bool,
    observation: Option<crate::server::common::upload_observation::TaskGuard>,
}

#[derive(Default)]
struct Queue {
    jobs: Vec<Job>,
    paused: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct QueueView {
    /// 暂停的原因（601）；`None` = 没暂停。
    pub paused: Option<String>,
    pub jobs: Vec<JobView>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum EnqueueError {
    Invalid(String),
    Conflict(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum ActionError {
    NotFound,
    Conflict(String),
}

pub struct ClipPublisher {
    pool: ConnectionPool,
    exports: Arc<ClipExports>,
    renders: Option<Arc<crate::server::workbench::renders::RenderJobs>>,
    backend: Arc<dyn Bilibili>,
    observations: Option<Arc<UploadObservations>>,
    export_timeout: Duration,
    /// Serializes session deletion with publication validation and in-memory admission.
    session_admission: tokio::sync::Mutex<()>,
    #[cfg(test)]
    session_admission_attempts: Mutex<Option<tokio::sync::mpsc::UnboundedSender<()>>>,
    queue: Mutex<Queue>,
    wake: Notify,
    cancel_wake: Notify,
    next_id: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 任务出错后怎么收场。
enum Outcome {
    Done {
        bvid: String,
        title: String,
        /// 投稿成功但没记上账。
        warning: Option<String>,
    },
    Paused(String),
    Failed(String),
    SubmitUnknown(String),
    Cancelled,
}

impl ClipPublisher {
    pub fn new(
        pool: ConnectionPool,
        exports: Arc<ClipExports>,
        backend: Arc<dyn Bilibili>,
    ) -> Self {
        Self {
            pool,
            exports,
            renders: None,
            backend,
            observations: None,
            export_timeout: EXPORT_TIMEOUT,
            session_admission: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            session_admission_attempts: Mutex::new(None),
            queue: Mutex::new(Queue::default()),
            wake: Notify::new(),
            cancel_wake: Notify::new(),
            next_id: AtomicU64::new(1),
        }
    }

    pub fn with_renders(
        mut self,
        renders: Arc<crate::server::workbench::renders::RenderJobs>,
    ) -> Self {
        self.renders = Some(renders);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_export_timeout(mut self, timeout: Duration) -> Self {
        self.export_timeout = timeout;
        self
    }

    pub fn with_observations(mut self, observations: Arc<UploadObservations>) -> Self {
        self.observations = Some(observations);
        self
    }

    /// Holds the shared boundary while an API validates a session's clips and admits jobs,
    /// or while the session deletion endpoint checks and deletes that session.
    pub async fn lock_session_admission(&self) -> tokio::sync::MutexGuard<'_, ()> {
        #[cfg(test)]
        if let Some(attempts) = lock(&self.session_admission_attempts).as_ref() {
            let _ = attempts.send(());
        }
        self.session_admission.lock().await
    }

    #[cfg(test)]
    pub fn watch_session_admission_attempts(&self) -> tokio::sync::mpsc::UnboundedReceiver<()> {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        *lock(&self.session_admission_attempts) = Some(sender);
        receiver
    }

    /// 启动后台的发布循环（整个进程一个）。
    pub fn spawn(self: &Arc<Self>) {
        let this = self.clone();
        tokio::spawn(async move { this.run_loop().await });
    }

    pub fn view(&self, session_id: Option<i64>) -> QueueView {
        let queue = lock(&self.queue);
        QueueView {
            paused: queue.paused.clone(),
            jobs: queue
                .jobs
                .iter()
                .filter(|j| session_id.is_none_or(|s| j.view.session_id == s))
                .map(|j| j.view.clone())
                .collect(),
        }
    }

    pub fn job(&self, id: u64) -> Option<JobView> {
        lock(&self.queue)
            .jobs
            .iter()
            .find(|j| j.view.id == id)
            .map(|j| j.view.clone())
    }

    /// 这些切片现在能不能排进队列（不排）：没发布过，也不在队列里未完成的任务中；投稿结果未知的
    /// 要 `confirm_unknown`（用户确认过 B 站那边没有这个稿件）。
    pub fn check(&self, clips: &[Clip], confirm_unknown: bool) -> Result<(), EnqueueError> {
        check_clips(clips)?;
        check_queue(&lock(&self.queue), clips)?;
        check_submit(clips, confirm_unknown)
    }

    /// 排进队列。`clips` 已按时间排好、都属于 `session_id`；调用方已检查过状态。
    pub fn enqueue(
        &self,
        session_id: i64,
        clips: &[Clip],
        settings: Settings,
        mode: Mode,
        created_by: Option<i64>,
        confirm_unknown: bool,
    ) -> Result<JobView, EnqueueError> {
        check_clips(clips)?;
        let mut queue = lock(&self.queue);
        check_queue(&queue, clips)?;
        check_submit(clips, confirm_unknown)?;
        let now = now_ms();
        let view = JobView {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            session_id,
            clip_ids: clips.iter().map(|c| c.id).collect(),
            combine: clips.len() > 1,
            state: JobState::Queued,
            step: None,
            detail: if queue.paused.is_some() {
                "排队中（队列已暂停）".into()
            } else {
                "排队中".into()
            },
            ratio: None,
            uploaded: 0,
            error: None,
            bvid: None,
            cancelling: false,
            title: None,
            created_by,
            created_at: now,
            updated_at: now,
        };
        let observation = self.observations.as_ref().map(|observations| {
            let mut observation = observations.register(NewTask {
                source: "clip",
                scheduler_group: "clip-publish",
                title: "切片投稿",
                streamer_name: None,
                session_id: Some(session_id),
                template_name: None,
                fifo: true,
            });
            observation.pin();
            observation
        });
        queue.jobs.push(Job {
            view: view.clone(),
            settings,
            mode,
            videos: vec![None; clips.len()],
            submitting: false,
            submit_unknown: false,
            observation,
        });
        prune(&mut queue.jobs);
        drop(queue);
        self.wake.notify_one();
        Ok(view)
    }

    /// 601 暂停后继续。
    pub fn resume(&self) -> bool {
        let mut queue = lock(&self.queue);
        let was = queue.paused.take().is_some();
        let now = now_ms();
        for job in &mut queue.jobs {
            if job.view.state == JobState::Paused {
                if invalidate_expired_videos(&mut job.videos, now) > 0 {
                    job.view.uploaded = job.videos.iter().filter(|v| v.is_some()).count();
                }
                if let Some(observation) = &mut job.observation {
                    observation.reopen();
                    observation.observation().queued();
                }
                job.view.state = JobState::Queued;
                job.view.detail = "排队中".into();
                job.view.error = None;
                job.view.updated_at = now;
            } else if job.view.state == JobState::Queued {
                if invalidate_expired_videos(&mut job.videos, now) > 0 {
                    job.view.uploaded = job.videos.iter().filter(|v| v.is_some()).count();
                }
                job.view.detail = "排队中".into();
            }
        }
        drop(queue);
        self.wake.notify_one();
        was
    }

    /// 失败的任务重新排队；未过期的已传分 P 不重传，过期分 P 自动作废重传。
    pub fn retry(&self, id: u64) -> Result<JobView, ActionError> {
        let mut queue = lock(&self.queue);
        let paused = queue.paused.is_some();
        let job = queue
            .jobs
            .iter_mut()
            .find(|j| j.view.id == id)
            .ok_or(ActionError::NotFound)?;
        if job.view.state != JobState::Failed {
            return Err(ActionError::Conflict("只有失败的任务可以重试".into()));
        }
        if job.submit_unknown {
            return Err(ActionError::Conflict(format!(
                "{}；确认没有之后再发布时带上 confirm_unknown: true",
                UNKNOWN_HINT
            )));
        }
        let now = now_ms();
        if invalidate_expired_videos(&mut job.videos, now) > 0 {
            job.view.uploaded = job.videos.iter().filter(|v| v.is_some()).count();
        }
        if let Some(observation) = &mut job.observation {
            observation.reopen();
            observation.observation().requeue();
        }
        job.view.state = JobState::Queued;
        job.view.error = None;
        job.view.detail = if paused {
            "排队中（队列已暂停）".into()
        } else {
            "排队中".into()
        };
        job.view.updated_at = now;
        let view = job.view.clone();
        // 重试的排到队尾，与新任务一样按先来后到
        let index = queue.jobs.iter().position(|j| j.view.id == id).unwrap();
        let job = queue.jobs.remove(index);
        queue.jobs.push(job);
        drop(queue);
        self.wake.notify_one();
        Ok(view)
    }

    /// 移出队列：不在进行中的直接移除，返回 `false`；进行中的只记下取消、留在列表里，返回 `true`，
    /// 任务在下一个上传分块之前或投稿之前停下，记为已取消。投稿请求已经发出时拒绝（撤不回）。
    pub fn remove(&self, id: u64) -> Result<bool, ActionError> {
        let mut queue = lock(&self.queue);
        let index = queue
            .jobs
            .iter()
            .position(|j| j.view.id == id)
            .ok_or(ActionError::NotFound)?;
        let job = &mut queue.jobs[index];
        if job.view.state == JobState::Running {
            if job.submitting {
                return Err(ActionError::Conflict(SUBMITTED.into()));
            }
            job.view.cancelling = true;
            job.view.detail = "正在取消".into();
            job.view.updated_at = now_ms();
            drop(queue);
            self.cancel_wake.notify_waiters();
            return Ok(true);
        }
        if let Some(observation) = queue.jobs[index].observation.take() {
            observation.finish("cancelled", None, None);
        }
        queue.jobs.remove(index);
        drop(queue);
        self.wake.notify_one();
        Ok(false)
    }

    /// 切片所在的未完成任务的状态（排队、进行中、暂停、失败）；不在队列里时为 `None`。
    pub fn state_of(&self, clip_id: i64) -> Option<JobState> {
        lock(&self.queue)
            .jobs
            .iter()
            .find(|j| !j.view.state.finished() && j.view.clip_ids.contains(&clip_id))
            .map(|j| j.view.state)
    }

    /// 切片的范围改了：失败任务里已经传好的这一 P 作废，重试时重新导出、上传。
    pub fn forget_upload(&self, clip_id: i64) {
        let mut queue = lock(&self.queue);
        for job in &mut queue.jobs {
            if job.view.state != JobState::Failed {
                continue;
            }
            if let Some(index) = job.view.clip_ids.iter().position(|&c| c == clip_id) {
                job.videos[index] = None;
                job.view.uploaded = job.videos.iter().filter(|v| v.is_some()).count();
            }
        }
    }

    fn clear_cached_videos(&self, id: u64) {
        self.update(id, |job| {
            job.videos.fill(None);
            job.view.uploaded = 0;
        });
    }

    #[cfg(test)]
    fn backdate_uploads(&self, id: u64, uploaded_at_ms: i64) {
        self.update(id, |job| {
            for cached in job.videos.iter_mut().flatten() {
                cached.uploaded_at_ms = uploaded_at_ms;
            }
        });
    }

    fn update(&self, id: u64, f: impl FnOnce(&mut Job)) {
        if let Some(job) = lock(&self.queue).jobs.iter_mut().find(|j| j.view.id == id) {
            f(job);
            job.view.updated_at = now_ms();
        }
    }

    fn progress(&self, id: u64, step: Step, detail: impl Into<String>, ratio: Option<f64>) {
        let detail = detail.into();
        self.update(id, |job| {
            job.view.step = Some(step);
            if !job.view.cancelling {
                job.view.detail = detail;
            }
            job.view.ratio = ratio;
        });
    }

    /// 任务被要求取消了（或已经不在列表里）。
    fn cancelled(&self, id: u64) -> bool {
        lock(&self.queue)
            .jobs
            .iter()
            .find(|j| j.view.id == id)
            .is_none_or(|j| j.view.cancelling)
    }

    /// 投稿前最后一次看取消，与 [`Self::remove`] 在同一把锁里：没取消就记下投稿已发出，之后不能再取消。
    fn start_submit(&self, id: u64) -> bool {
        let mut queue = lock(&self.queue);
        match queue.jobs.iter_mut().find(|j| j.view.id == id) {
            Some(job) if !job.view.cancelling => {
                job.submitting = true;
                true
            }
            _ => false,
        }
    }

    /// 取下一个排队的任务，标成进行中；暂停时不取。
    fn take_next(&self) -> Option<u64> {
        let mut queue = lock(&self.queue);
        if queue.paused.is_some() {
            return None;
        }
        let job = queue
            .jobs
            .iter_mut()
            .find(|j| j.view.state == JobState::Queued)?;
        job.view.state = JobState::Running;
        job.view.error = None;
        job.view.detail = "准备中".into();
        job.view.updated_at = now_ms();
        Some(job.view.id)
    }

    async fn run_loop(self: Arc<Self>) {
        loop {
            let notified = self.wake.notified();
            let Some(id) = self.take_next() else {
                notified.await;
                continue;
            };
            let this = self.clone();
            let outcome = match tokio::spawn(async move { this.run(id).await }).await {
                Ok(outcome) => outcome,
                Err(e) => Outcome::Failed(format!("发布任务异常退出：{e}")),
            };
            self.finish_observation(id, &outcome);
            self.finish(id, outcome);
        }
    }

    fn finish(&self, id: u64, outcome: Outcome) {
        let mut queue = lock(&self.queue);
        let Some(job) = queue.jobs.iter_mut().find(|j| j.view.id == id) else {
            return;
        };
        job.submitting = false;
        job.view.updated_at = now_ms();
        job.view.ratio = None;
        // 取消后上传以错误结束、或碰上 601，都按取消收场；投稿发出后不会再被取消，Done 照记
        let outcome = match outcome {
            Outcome::Done { .. } => outcome,
            _ if job.view.cancelling => Outcome::Cancelled,
            _ => outcome,
        };
        match outcome {
            Outcome::Cancelled => {
                info!(job = id, "切片发布已取消，没有投稿");
                job.view.state = JobState::Cancelled;
                job.view.cancelling = false;
                job.view.detail = "已取消".into();
                job.view.error = None;
                job.videos.clear();
                job.view.uploaded = 0;
            }
            Outcome::Done {
                bvid,
                title,
                warning,
            } => {
                info!(job = id, %bvid, %title, "切片发布成功");
                job.view.state = JobState::Done;
                job.view.step = None;
                job.view.detail = if warning.is_some() {
                    "已投稿，但没记上发布结果".into()
                } else {
                    "已发布".into()
                };
                job.view.error = warning;
                job.view.bvid = Some(bvid);
                job.view.title = Some(title);
                job.videos.clear();
            }
            Outcome::Paused(message) => {
                warn!(job = id, %message, "B 站限流，切片发布队列暂停");
                job.view.state = JobState::Paused;
                job.view.detail = "已暂停".into();
                job.view.error = Some(message.clone());
                queue.paused = Some(message);
            }
            Outcome::Failed(message) => {
                warn!(job = id, %message, "切片发布失败");
                job.view.state = JobState::Failed;
                job.view.detail = "失败".into();
                job.view.error = Some(message);
            }
            Outcome::SubmitUnknown(message) => {
                warn!(job = id, %message, "投稿结果未知，禁止自动重试");
                job.view.state = JobState::Failed;
                job.view.detail = "投稿结果未知".into();
                job.view.error = Some(message);
                job.submit_unknown = true;
            }
        }
        prune(&mut queue.jobs);
    }

    fn snapshot(&self, id: u64) -> Option<(JobView, Settings, Mode, Vec<Option<CachedVideo>>)> {
        lock(&self.queue)
            .jobs
            .iter()
            .find(|j| j.view.id == id)
            .map(|j| (j.view.clone(), j.settings.clone(), j.mode, j.videos.clone()))
    }

    async fn run(&self, id: u64) -> Outcome {
        if self.snapshot(id).is_none() {
            return Outcome::Failed("任务不见了".into());
        }
        let observation = lock(&self.queue)
            .jobs
            .iter()
            .find(|job| job.view.id == id)
            .and_then(|job| job.observation.as_ref().map(|guard| guard.observation()));

        if let Some(observation) = &observation {
            observation.scope(self.run_inner(id)).await
        } else {
            self.run_inner(id).await
        }
    }

    fn finish_observation(&self, id: u64, outcome: &Outcome) {
        let mut queue = lock(&self.queue);
        if let Some(job) = queue.jobs.iter_mut().find(|job| job.view.id == id)
            && let Some(guard) = &mut job.observation
        {
            match &outcome {
                Outcome::Done { bvid, .. } => {
                    guard.finish_and_keep("succeeded", None, Some(bvid));
                }
                Outcome::Paused(message) => guard.finish_and_keep("paused", Some(message), None),
                Outcome::SubmitUnknown(message) => {
                    guard.finish_and_keep("unknown", Some(message), None);
                }
                Outcome::Failed(message) => {
                    let observation = guard.observation();
                    if observation.is_submitting() {
                        guard.finish_and_keep("unknown", Some(message), None);
                    } else {
                        guard.finish_and_keep("failed", Some(message), None);
                    }
                }
                Outcome::Cancelled => {
                    guard.finish_and_keep("cancelled", None, None);
                }
            }
        }
    }

    async fn run_inner(&self, id: u64) -> Outcome {
        let Some((view, settings, mode, mut videos)) = self.snapshot(id) else {
            return Outcome::Failed("任务不见了".into());
        };
        let task = crate::server::common::upload_observation::TaskObservation::current();
        if let Some(task) = &task {
            task.phase("preparing_clips");
        }
        // 1. 导出
        let mut parts: Vec<Clip> = Vec::with_capacity(view.clip_ids.len());
        let total = view.clip_ids.len();
        for (index, &clip_id) in view.clip_ids.iter().enumerate() {
            let label = if total > 1 {
                format!("P{}/{total} ", index + 1)
            } else {
                String::new()
            };
            match self.ensure_exported(id, clip_id, mode, &label).await {
                Ok(clip) => parts.push(clip),
                Err(message) => return Outcome::Failed(message),
            }
        }
        // 2. 稿件内容
        let archive = match archive(
            &self.pool,
            &self.exports,
            view.session_id,
            &parts,
            &settings,
        )
        .await
        {
            Ok(archive) => archive,
            Err(message) => return Outcome::Failed(message),
        };
        if let Some(problem) = archive.problem() {
            return Outcome::Failed(problem);
        }
        let title = archive.render().title;
        self.update(id, |job| job.view.title = Some(title.clone()));
        if let Some(task) = crate::server::common::upload_observation::TaskObservation::current() {
            task.title(&title);
            task.template_name(Some(&archive.template.template_name));
        }
        // 3. 登录、上传
        if let Some(task) = &task {
            task.phase("initializing");
        }
        self.progress(id, Step::Upload, "登录 B 站、选上传线路", None);
        let connection = match self.backend.connect(&archive.template).await {
            Ok(c) => c,
            Err(Failure::RateLimited(m)) => return Outcome::Paused(m),
            Err(Failure::Other(m) | Failure::Unknown(m)) => {
                return Outcome::Failed(format!("登录 B 站失败：{m}"));
            }
        };
        let sizes: Vec<u64> = parts
            .iter()
            .map(|c| c.output_bytes.unwrap_or(0).max(0) as u64)
            .collect();
        let all: u64 = sizes.iter().sum::<u64>().max(1);
        for (index, clip) in parts.iter().enumerate() {
            if videos[index]
                .as_ref()
                .is_some_and(|cached| !cached.is_expired(now_ms()))
            {
                continue;
            }
            if videos[index].take().is_some() {
                self.update(id, |job| {
                    job.videos[index] = None;
                    job.view.uploaded = job.videos.iter().filter(|v| v.is_some()).count();
                });
            }
            if self.cancelled(id) {
                return Outcome::Cancelled;
            }
            let done_before: u64 = sizes[..index].iter().sum();
            let label = if total > 1 {
                format!("上传 P{}/{total}", index + 1)
            } else {
                "上传中".into()
            };
            self.progress(
                id,
                Step::Upload,
                &label,
                Some(done_before as f64 / all as f64),
            );
            let path = PathBuf::from(clip.output_path.as_deref().unwrap_or_default());
            let read = AtomicU64::new(0);
            let report = |len: usize| {
                let n = read.fetch_add(len as u64, Ordering::Relaxed) + len as u64;
                let ratio = ((done_before + n.min(sizes[index])) as f64 / all as f64).min(1.0);
                let mut go_on = false;
                self.update(id, |job| {
                    job.view.ratio = Some(ratio);
                    go_on = !job.view.cancelling;
                });
                go_on
            };
            match connection.upload(&path, &report).await {
                Ok(video) => {
                    let cached = CachedVideo {
                        video,
                        uploaded_at_ms: now_ms(),
                    };
                    videos[index] = Some(cached.clone());
                    self.update(id, |job| {
                        job.videos[index] = Some(cached);
                        job.view.uploaded = job.videos.iter().filter(|v| v.is_some()).count();
                    });
                }
                Err(Failure::RateLimited(m)) => return Outcome::Paused(m),
                Err(Failure::Other(m) | Failure::Unknown(m)) => {
                    let which = if total > 1 {
                        format!("上传 P{} 失败", index + 1)
                    } else {
                        "上传失败".into()
                    };
                    return Outcome::Failed(format!("{which}：{m}"));
                }
            }
        }
        // 4. 封面、投稿
        self.progress(id, Step::Submit, "投稿中", None);
        let videos = videos
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(index, cached)| {
                let mut video = cached.video;
                video.title = Some(archive.part_title(index));
                video
            })
            .collect();
        let mut studio = archive.studio(videos);
        if !studio.cover.is_empty() {
            let from_template = archive.cover.is_none();
            let cover_path = if from_template {
                let data_root = data_root_from_exports(&self.exports);
                match super::resolve_template_cover(&data_root, &studio.cover).await {
                    Ok(path) => path,
                    Err(message) => {
                        return Outcome::Failed(format!(
                            "封面上传失败：{message}；在发布设置里换一个封面，或修正上传模板的封面"
                        ));
                    }
                }
            } else {
                let session_dir = self.exports.dir(view.session_id);
                let canon_dir = tokio::fs::canonicalize(&session_dir).await;
                let canon_cover = tokio::fs::canonicalize(&studio.cover).await;
                match (canon_dir, canon_cover) {
                    (Ok(dir), Ok(file)) if file.starts_with(&dir) => file,
                    _ => {
                        return Outcome::Failed(
                            "封面上传失败：选的封面文件无效；重试，或在发布设置里改用模板封面"
                                .into(),
                        );
                    }
                }
            };
            match connection.cover(&cover_path).await {
                Ok(url) => studio.cover = url,
                Err(failure) => {
                    let hint = if from_template {
                        "在发布设置里换一个封面，或修正上传模板的封面"
                    } else {
                        "重试，或在发布设置里改用模板封面"
                    };
                    return Outcome::Failed(format!("封面上传失败：{}；{hint}", failure.message()));
                }
            }
        }
        // 先落库再投稿：投稿返回之后、记账之前服务退出的话，重启后能认出这些切片
        let ids: Vec<i64> = parts.iter().map(|c| c.id).collect();
        if !self.start_submit(id) {
            return Outcome::Cancelled;
        }
        let job = i64::try_from(id).unwrap_or(i64::MAX);
        if let Err(e) = clips::begin_submit(&self.pool, &ids, job, now_ms()).await {
            return Outcome::Failed(format!("投稿前写数据库出错，没有投稿：{e}"));
        }
        let submitted = match connection.submit(&studio).await {
            Ok(s) => s,
            Err(Failure::Unknown(message)) => return Outcome::SubmitUnknown(message),
            Err(failure) => {
                if let Err(e) = clips::end_submit(&self.pool, &ids, job).await {
                    warn!(job = id, error = %e, "投稿失败后清除投稿中标记失败");
                }
                return match failure {
                    Failure::RateLimited(m) => Outcome::Paused(m),
                    Failure::Unknown(_) => unreachable!(),
                    Failure::Other(m) => {
                        if is_stale_video_submit_error(&m) {
                            info!(job = id, %m, "B 站拒绝已缓存的视频分片，重试时将重新上传");
                            self.clear_cached_videos(id);
                        }
                        Outcome::Failed(format!("投稿失败：{m}"))
                    }
                };
            }
        };
        let warning = match clips::mark_published(&self.pool, &ids, &submitted.bvid, now_ms()).await
        {
            Ok(()) => None,
            Err(e) => {
                warn!(job = id, error = %e, bvid = %submitted.bvid, "已投稿，但记录发布结果失败");
                Some(format!(
                    "已投稿，但没记上发布结果（{e}），切片暂时仍显示未发布；不要再发一次，\
                     再次发布前{UNKNOWN_HINT}"
                ))
            }
        };
        Outcome::Done {
            bvid: submitted.bvid,
            title: studio.title,
            warning,
        }
    }

    /// 切片导出好了就返回；没导出、失败或产物不见了按 `mode`（或场次遮挡合成配方）导出；正在导出的等它。
    async fn ensure_exported(
        &self,
        id: u64,
        clip_id: i64,
        mode: Mode,
        label: &str,
    ) -> Result<Clip, String> {
        let deadline = tokio::time::Instant::now() + self.export_timeout;
        let mut started = false;
        let mut started_render: Option<i64> = None;
        let mut waited_live = false;
        let mut orphan_checks: u8 = 0;
        loop {
            if self.cancelled(id) {
                if let Some(render_id) = started_render.take()
                    && let Some(renders) = &self.renders
                {
                    let _ = renders.cancel(render_id).await;
                } else if started {
                    self.exports.cancel(clip_id).await;
                }
                return Err("已取消".into());
            }
            let clip = clips::get(&self.pool, clip_id)
                .await
                .map_err(|e| format!("读切片出错：{e}"))?
                .ok_or_else(|| format!("切片 #{clip_id} 已经被删掉了"))?;
            let mask_recipe = clips::session_mask_recipe(
                &self.pool,
                clip.session_id,
                Some((clip.in_ms, clip.out_ms)),
            )
            .await?;
            match clip.state {
                ClipState::Ready | ClipState::Published => {
                    let exists = match clip.output_path.as_deref() {
                        Some(path) => tokio::fs::try_exists(path).await.unwrap_or(false),
                        None => false,
                    };
                    if exists {
                        if let Some(recipe) = &mask_recipe {
                            if clips::has_matching_masked_output(&self.pool, &clip, &recipe.regions)
                                .await?
                            {
                                return Ok(clip);
                            }
                            if clip.state == ClipState::Published || started || waited_live {
                                return Err(format!(
                                    "切片 #{clip_id} 的产物未包含当前画面遮挡，请重新合成导出后再发布"
                                ));
                            }
                        } else {
                            return Ok(clip);
                        }
                    } else if clip.state == ClipState::Published || started || waited_live {
                        return Err(format!("切片 #{clip_id} 的文件不见了"));
                    }
                }
                ClipState::Exporting => {
                    if tokio::time::Instant::now() >= deadline {
                        if let Some(render_id) = started_render.take().or(clip.active_render_id)
                            && let Some(renders) = &self.renders
                        {
                            let _ = renders.cancel(render_id).await;
                        } else {
                            self.exports.cancel(clip_id).await;
                        }
                        self.exports
                            .reconcile_exporting(Some(clip.session_id), clip_id, "导出超时，请重试")
                            .await;
                        return Err(format!("{label}导出超时，请重试"));
                    }
                    if let Some(render_id) = clip.active_render_id {
                        let render_job =
                            crate::server::workbench::renders::store::get(&self.pool, render_id)
                                .await
                                .map_err(|e| format!("读合成任务出错：{e}"))?;
                        if let Some(record) = render_job
                            && matches!(record.view.state.as_str(), "queued" | "running")
                        {
                            waited_live = true;
                            orphan_checks = 0;
                            self.progress(
                                id,
                                Step::Export,
                                format!("{label}合成导出 · {}", record.view.phase),
                                record.view.ratio,
                            );
                            tokio::select! {
                                _ = tokio::time::sleep(EXPORT_POLL) => {}
                                _ = tokio::time::sleep_until(deadline) => {}
                                _ = self.cancel_wake.notified() => {}
                            }
                            continue;
                        }
                        if orphan_checks == 0 {
                            orphan_checks = 1;
                            tokio::time::sleep(ORPHAN_RECHECK_DELAY).await;
                            continue;
                        }
                        let _ = clips::fail_render_export(
                            &self.pool,
                            clip_id,
                            render_id,
                            clips::ORPHANED_EXPORT,
                            now_ms(),
                        )
                        .await;
                        orphan_checks = 0;
                        continue;
                    }
                    if mask_recipe.is_some() {
                        self.exports.cancel(clip_id).await;
                        orphan_checks = 0;
                        continue;
                    }
                    if let Some(progress) = self.exports.progress(clip_id) {
                        waited_live = true;
                        orphan_checks = 0;
                        self.progress(
                            id,
                            Step::Export,
                            format!("{label}导出 · {}", progress.phase),
                            progress.ratio,
                        );
                        tokio::select! {
                            _ = tokio::time::sleep(EXPORT_POLL) => {}
                            _ = tokio::time::sleep_until(deadline) => {}
                            _ = self.cancel_wake.notified() => {}
                        }
                        continue;
                    }
                    if orphan_checks == 0 {
                        orphan_checks = 1;
                        tokio::time::sleep(ORPHAN_RECHECK_DELAY).await;
                        continue;
                    }
                    self.exports
                        .reconcile_exporting(Some(clip.session_id), clip_id, clips::ORPHANED_EXPORT)
                        .await;
                    orphan_checks = 0;
                    continue;
                }
                ClipState::Failed if started || waited_live => {
                    return Err(format!(
                        "{label}导出失败：{}",
                        clip.error.as_deref().unwrap_or("原因未知")
                    ));
                }
                ClipState::Discarded => {
                    return Err(format!("切片 #{clip_id} 已经放弃了"));
                }
                ClipState::Draft | ClipState::Failed => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("{label}导出超时，请重试"));
            }
            orphan_checks = 0;
            if let Some(recipe) = mask_recipe {
                let Some(renders) = &self.renders else {
                    return Err("该场次配置了画面遮挡，请先执行合成导出后再发布".into());
                };
                self.progress(id, Step::Export, format!("{label}开始遮挡合成导出"), None);
                let view = renders
                    .enqueue_clip(&clip, recipe)
                    .await
                    .map_err(|e| format!("{label}开始遮挡合成导出失败：{e}"))?;
                started = true;
                started_render = Some(view.id);
                continue;
            }
            let mode = if clip.state == ClipState::Draft {
                mode
            } else {
                clip.mode.unwrap_or(mode)
            };
            self.progress(id, Step::Export, format!("{label}开始导出"), None);
            match clips::begin_export(&self.pool, clip_id, mode, now_ms()).await {
                Ok(Some(exporting)) => self.exports.start(exporting),
                Ok(None) => {}
                Err(e) => return Err(format!("开始导出时读写数据库出错：{e}")),
            }
            started = true;
        }
    }
}

/// 按发布设置拼出稿件内容。`parts` 按时间排好、都属于 `session_id`；导出前后都能调（入队时先检查一遍）。
pub async fn archive(
    pool: &ConnectionPool,
    exports: &ClipExports,
    session_id: i64,
    parts: &[Clip],
    settings: &Settings,
) -> Result<Archive, String> {
    let template = template_for(pool, session_id, settings.template_id)
        .await
        .map_err(|e| e.to_string())?;
    let info = session_info(pool, session_id)
        .await
        .map_err(|e| e.to_string())?;
    let started_at = store::session(pool, session_id)
        .await
        .map_err(|e| format!("读场次出错：{e}"))?
        .and_then(|s| s.started_at)
        .unwrap_or_else(|| info.date.timestamp_millis());
    let cover = match (&settings.over.cover, parts.first()) {
        (Some(_), Some(first)) => {
            let path = cover_file(&exports.dir(session_id), first.id);
            if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
                return Err("选的封面文件不见了，在发布设置里重新选一次封面".into());
            }
            Some(path)
        }
        _ => None,
    };
    Ok(Archive {
        template,
        over: settings.over.clone(),
        info,
        parts: parts
            .iter()
            .map(|c| ClipVars {
                id: c.id,
                title: c.title.clone(),
                at_ms: started_at + c.in_ms,
            })
            .collect(),
        cover,
    })
}

fn check_clips(clips: &[Clip]) -> Result<(), EnqueueError> {
    if clips.is_empty() {
        return Err(EnqueueError::Invalid("没有选切片".into()));
    }
    if let Some(clip) = clips.iter().find(|c| c.state == ClipState::Published) {
        return Err(EnqueueError::Conflict(format!(
            "切片 #{} 已经发布过了（{}）",
            clip.id,
            clip.archive_bvid.as_deref().unwrap_or("稿件号未知")
        )));
    }
    Ok(())
}

fn check_queue(queue: &Queue, clips: &[Clip]) -> Result<(), EnqueueError> {
    for job in &queue.jobs {
        if job.view.state.finished() {
            continue;
        }
        if let Some(id) = clips
            .iter()
            .map(|c| c.id)
            .find(|id| job.view.clip_ids.contains(id))
        {
            let why = if job.view.state == JobState::Failed {
                "上次发布失败的任务还在：点「重试」，或先把它移出队列"
            } else {
                "已经在发布队列里"
            };
            return Err(EnqueueError::Conflict(format!("切片 #{id} {why}")));
        }
    }
    Ok(())
}

/// 投稿中（本进程里记账失败）或投稿结果未知（投稿中服务退出）的切片，B 站那边可能已经有稿件。
/// 正在投稿的任务在队列里，先由 [`check_queue`] 挡下。
fn check_submit(clips: &[Clip], confirm_unknown: bool) -> Result<(), EnqueueError> {
    if confirm_unknown {
        return Ok(());
    }
    match clips.iter().find(|c| c.submit_state.is_some()) {
        Some(clip) => Err(EnqueueError::Conflict(format!(
            "切片 #{} 上次投稿的结果未知（投稿请求发出后服务退出了，或没记上结果），可能已经投稿成功。\
             {UNKNOWN_HINT}，确认没有之后再发布时带上 confirm_unknown: true",
            clip.id
        ))),
        None => Ok(()),
    }
}

/// 已结束的任务最多留 [`KEEP_FINISHED`] 个，先丢成功、取消的旧任务，失败的留给用户处理。
fn prune(jobs: &mut Vec<Job>) {
    while jobs.iter().filter(|j| j.view.state.finished()).count() > KEEP_FINISHED {
        if let Some(index) = jobs.iter().position(|j| j.view.state.finished()) {
            jobs.remove(index);
        }
    }
}

#[cfg(test)]
mod cover_and_expiry_tests {
    use super::*;
    use crate::server::workbench::clips::tests::flv_session;
    use crate::server::workbench::clips::{NewClip, insert};
    use std::collections::VecDeque;
    use tempfile::TempDir;

    #[derive(Default)]
    struct MockBili {
        uploads: Mutex<Vec<PathBuf>>,
        covers: Mutex<Vec<PathBuf>>,
        submitted: Mutex<Vec<Studio>>,
        submit_seq: AtomicU64,
        submit_failures: Mutex<VecDeque<Failure>>,
    }

    struct MockConn(Arc<MockBili>);

    #[async_trait]
    impl Bilibili for Arc<MockBili> {
        async fn connect(&self, _: &UploadStreamer) -> Result<Box<dyn Connection>, Failure> {
            Ok(Box::new(MockConn(self.clone())))
        }
    }

    #[async_trait]
    impl Connection for MockConn {
        async fn upload(
            &self,
            path: &Path,
            progress: &(dyn Fn(usize) -> bool + Send + Sync),
        ) -> Result<Video, Failure> {
            let len = std::fs::metadata(path)
                .map(|m| m.len() as usize)
                .unwrap_or(16);
            if !progress(len) {
                return Err(Failure::Other("上传已取消".into()));
            }
            let mut uploads = lock(&self.0.uploads);
            uploads.push(path.to_path_buf());
            Ok(Video::new(&format!("upos_{}", uploads.len())))
        }

        async fn cover(&self, path: &Path) -> Result<String, Failure> {
            lock(&self.0.covers).push(path.to_path_buf());
            Ok("https://i0.hdslb.com/bfs/archive/cover.jpg".into())
        }

        async fn submit(&self, studio: &Studio) -> Result<Submitted, Failure> {
            if let Some(failure) = lock(&self.0.submit_failures).pop_front() {
                return Err(failure);
            }
            let mut submitted = lock(&self.0.submitted);
            submitted.push(serde_json::from_value(serde_json::to_value(studio).unwrap()).unwrap());
            let seq = self.0.submit_seq.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(Submitted {
                bvid: format!("BV1ok{seq}"),
            })
        }
    }

    struct Harness {
        dir: TempDir,
        pool: ConnectionPool,
        session: i64,
        template_id: i64,
        mock: Arc<MockBili>,
        publisher: Arc<ClipPublisher>,
    }

    async fn harness() -> Harness {
        let (dir, pool, session, _) = flv_session().await;
        let template_id: i64 = sqlx::query_scalar(
            r#"INSERT INTO uploadstreamers (template_name, title, tid, copyright, tags, user_cookie)
               VALUES ('切片模板', '{streamer} 录播', 171, 1, '["直播"]', 'cookies.json')
               RETURNING id"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let streamer: i64 = sqlx::query_scalar(
            "INSERT INTO livestreamers (url, remark, upload_streamers_id) VALUES ('https://a', 'a', ?)
             RETURNING id",
        )
        .bind(template_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE stream_sessions SET streamer_id = ? WHERE id = ?")
            .bind(streamer)
            .bind(session)
            .execute(&pool)
            .await
            .unwrap();
        let exports = Arc::new(ClipExports::new(pool.clone(), dir.path().join("clips")));
        let mock = Arc::new(MockBili::default());
        let publisher = Arc::new(ClipPublisher::new(
            pool.clone(),
            exports,
            Arc::new(mock.clone()),
        ));
        publisher.spawn();
        Harness {
            dir,
            pool,
            session,
            template_id,
            mock,
            publisher,
        }
    }

    impl Harness {
        async fn clip(&self, in_ms: i64, out_ms: i64, title: &str) -> Clip {
            insert(
                &self.pool,
                self.session,
                &NewClip {
                    marker_id: None,
                    in_ms,
                    out_ms,
                    title: title.into(),
                    created_by: None,
                    created_at: 1,
                },
            )
            .await
            .unwrap()
        }

        async fn wait_state(&self, id: u64, target: JobState) -> JobView {
            for _ in 0..2500 {
                let view = self.publisher.job(id).expect("job exists");
                if view.state == target {
                    return view;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            panic!(
                "job {id} did not reach {target:?}: {:?}",
                self.publisher.job(id)
            );
        }
    }

    #[tokio::test]
    async fn retry_reuploads_expired_or_rejected_video_parts_but_keeps_fresh_parts() {
        let h = harness().await;
        let c1 = h.clip(1000, 2000, "p1").await;
        let c2 = h.clip(2000, 3000, "p2").await;

        // Case 1: Fresh cached videos are reused when retrying a non-video submit failure.
        lock(&h.mock.submit_failures).push_back(Failure::Other(
            "B 站拒绝了投稿：标题包含敏感词（code 21015）".into(),
        ));
        let job = h
            .publisher
            .enqueue(
                h.session,
                &[c1, c2],
                Settings::default(),
                Mode::Quick,
                None,
                false,
            )
            .unwrap();
        let failed = h.wait_state(job.id, JobState::Failed).await;
        assert_eq!(failed.uploaded, 2);
        assert_eq!(lock(&h.mock.uploads).len(), 2);

        // Next submit fails after expiry -> let's first test expired TTL on retry:
        lock(&h.mock.submit_failures).push_back(Failure::Other(
            "B 站拒绝了投稿：稿件视频不存在（code 21004）".into(),
        ));
        let retried = h.publisher.retry(job.id).unwrap();
        assert_eq!(
            retried.uploaded, 2,
            "fresh tokens (< TTL) are kept initially"
        );

        // Submit fails with code 21004 (rejected stale remote filename):
        let failed_stale = h.wait_state(job.id, JobState::Failed).await;
        assert_eq!(
            lock(&h.mock.uploads).len(),
            2,
            "reused fresh tokens before seeing 21004"
        );
        assert_eq!(
            failed_stale.uploaded, 0,
            "rejected remote filename immediately invalidates cached videos"
        );

        // Retrying after 21004 re-uploads both parts cleanly and succeeds!
        h.publisher.retry(job.id).unwrap();
        let done = h.wait_state(job.id, JobState::Done).await;
        assert_eq!(done.bvid.as_deref(), Some("BV1ok1"));
        assert_eq!(
            lock(&h.mock.uploads).len(),
            4,
            "both parts were re-uploaded"
        );
        let submitted = lock(&h.mock.submitted).remove(0);
        assert_eq!(
            submitted
                .videos
                .iter()
                .map(|v| v.filename.as_str())
                .collect::<Vec<_>>(),
            vec!["upos_3", "upos_4"]
        );

        // Case 2: TTL-expired cached videos are evicted on retry() and resume().
        let c3 = h.clip(3000, 4000, "p3").await;
        lock(&h.mock.submit_failures).push_back(Failure::RateLimited(RATE_LIMITED.into()));
        let job2 = h
            .publisher
            .enqueue(
                h.session,
                std::slice::from_ref(&c3),
                Settings::default(),
                Mode::Quick,
                None,
                false,
            )
            .unwrap();
        let paused = h.wait_state(job2.id, JobState::Paused).await;
        assert_eq!(paused.uploaded, 1);
        assert_eq!(lock(&h.mock.uploads).len(), 5);

        // Simulate overnight pause exceeding VIDEO_TOKEN_TTL_MS, then resume + fail + retry:
        h.publisher
            .backdate_uploads(job2.id, now_ms() - VIDEO_TOKEN_TTL_MS - 1000);
        lock(&h.mock.submit_failures).push_back(Failure::Other(
            "B 站拒绝了投稿：服务繁忙（code -500）".into(),
        ));
        assert!(h.publisher.resume());
        let failed2 = h.wait_state(job2.id, JobState::Failed).await;
        assert_eq!(
            lock(&h.mock.uploads).len(),
            6,
            "resume() invalidated expired video and re-uploaded"
        );
        assert_eq!(failed2.uploaded, 1);

        // Backdate again and call retry():
        h.publisher
            .backdate_uploads(job2.id, now_ms() - VIDEO_TOKEN_TTL_MS - 1000);
        let retried2 = h.publisher.retry(job2.id).unwrap();
        assert_eq!(
            retried2.uploaded, 0,
            "retry() invalidated TTL-expired video token"
        );
        let done2 = h.wait_state(job2.id, JobState::Done).await;
        assert_eq!(done2.bvid.as_deref(), Some("BV1ok2"));
        assert_eq!(lock(&h.mock.uploads).len(), 7);
        let submitted2 = lock(&h.mock.submitted).remove(0);
        assert_eq!(submitted2.videos[0].filename, "upos_7");
    }

    #[tokio::test]
    async fn queue_confines_template_cover_to_managed_covers_dir() {
        let h = harness().await;
        let outside = tempfile::tempdir().unwrap();
        let outside_cover = outside.path().join("secret.jpg");
        std::fs::write(&outside_cover, b"fake-jpeg").unwrap();

        let covers_dir = h.dir.path().join("covers");
        std::fs::create_dir_all(&covers_dir).unwrap();
        let managed_cover = covers_dir.join("ok.jpg");
        std::fs::write(&managed_cover, b"managed-jpeg").unwrap();

        // 1. Arbitrary host path outside `covers/` is rejected before `connection.cover` runs.
        sqlx::query("UPDATE uploadstreamers SET cover_path = ? WHERE id = ?")
            .bind(outside_cover.to_str().unwrap())
            .bind(h.template_id)
            .execute(&h.pool)
            .await
            .unwrap();
        let clip = h.clip(1000, 2000, "cover-check").await;
        let job = h
            .publisher
            .enqueue(
                h.session,
                std::slice::from_ref(&clip),
                Settings::default(),
                Mode::Quick,
                None,
                false,
            )
            .unwrap();
        let failed = h.wait_state(job.id, JobState::Failed).await;
        assert!(lock(&h.mock.covers).is_empty());
        let err_msg = failed.error.unwrap_or_default();
        assert!(err_msg.contains("封面上传失败"), "{err_msg}");
        assert!(
            !err_msg.contains("secret.jpg"),
            "must not echo outside host path: {err_msg}"
        );

        // 2. Managed cover inside `<data_root>/covers/ok.jpg` succeeds on retry.
        sqlx::query("UPDATE uploadstreamers SET cover_path = 'covers/ok.jpg' WHERE id = ?")
            .bind(h.template_id)
            .execute(&h.pool)
            .await
            .unwrap();
        h.publisher.retry(job.id).unwrap();
        let done = h.wait_state(job.id, JobState::Done).await;
        assert_eq!(done.bvid.as_deref(), Some("BV1ok1"));
        assert_eq!(lock(&h.mock.covers).len(), 1);
    }
}

#[cfg(test)]
mod tests;
