use super::*;
use crate::server::workbench::clips::tests::flv_session;
use crate::server::workbench::clips::{NewClip, SubmitState, insert};
use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::AtomicBool;
use tempfile::TempDir;

/// 假的 B 站：按脚本返回失败，记下上传了什么、投了什么。
#[derive(Default)]
struct Fake {
    uploads: Mutex<Vec<PathBuf>>,
    covers: Mutex<Vec<PathBuf>>,
    submitted: Mutex<Vec<Studio>>,
    submit_attempts: AtomicU64,
    /// 下一次上传 / 投稿返回的失败（先进先出）。
    upload_failures: Mutex<VecDeque<Failure>>,
    submit_failures: Mutex<VecDeque<Failure>>,
    delay: Duration,
    /// 投稿请求到了 B 站之后不再返回（模拟这时进程退出）。
    hang_after_submit: AtomicBool,
    /// 停在这里等测试放行：到了先通知 `reached`，再等 `release`。
    hold: Mutex<Option<Hold>>,
    reached: Notify,
    release: Notify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// 第一块传完、第二块还没开始。
    BetweenChunks,
    /// 最后一块已经交出去、上传还没返回。
    AfterLastChunk,
    /// 投稿请求已经到了 B 站、还没返回。
    InSubmit,
}

impl Fake {
    async fn pause(&self, at: Hold) {
        if *lock(&self.hold) == Some(at) {
            self.reached.notify_one();
            self.release.notified().await;
        }
    }
}

struct FakeConnection(Arc<Fake>);

#[async_trait]
impl Bilibili for Arc<Fake> {
    async fn connect(&self, template: &UploadStreamer) -> Result<Box<dyn Connection>, Failure> {
        assert_eq!(template.template_name, "切片模板");
        Ok(Box::new(FakeConnection(self.clone())))
    }
}

#[async_trait]
impl Connection for FakeConnection {
    async fn upload(
        &self,
        path: &Path,
        progress: &(dyn Fn(usize) -> bool + Send + Sync),
    ) -> Result<Video, Failure> {
        let stopped = || Err(Failure::Other("上传已取消".into()));
        let len = std::fs::metadata(path).unwrap().len() as usize;
        if !progress(len / 2) {
            return stopped();
        }
        self.0.pause(Hold::BetweenChunks).await;
        tokio::time::sleep(self.0.delay).await;
        if let Some(failure) = lock(&self.0.upload_failures).pop_front() {
            return Err(failure);
        }
        if !progress(len - len / 2) {
            return stopped();
        }
        self.0.pause(Hold::AfterLastChunk).await;
        lock(&self.0.uploads).push(path.to_path_buf());
        let n = lock(&self.0.uploads).len();
        Ok(Video::new(&format!("n{n}")))
    }

    async fn cover(&self, path: &Path) -> Result<String, Failure> {
        lock(&self.0.covers).push(path.to_path_buf());
        Ok("https://i0.hdslb.com/cover.jpg".into())
    }

    async fn submit(&self, studio: &Studio) -> Result<Submitted, Failure> {
        self.0.submit_attempts.fetch_add(1, Ordering::Relaxed);
        tokio::time::sleep(self.0.delay).await;
        if let Some(failure) = lock(&self.0.submit_failures).pop_front() {
            return Err(failure);
        }
        lock(&self.0.submitted)
            .push(serde_json::from_value(serde_json::to_value(studio).unwrap()).unwrap());
        let n = lock(&self.0.submitted).len();
        self.0.pause(Hold::InSubmit).await;
        if self.0.hang_after_submit.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        Ok(Submitted {
            bvid: format!("BV1fake{n}"),
        })
    }
}

struct Env {
    _dir: TempDir,
    pool: ConnectionPool,
    session: i64,
    exports: Arc<ClipExports>,
    fake: Arc<Fake>,
    publisher: Arc<ClipPublisher>,
    observations: Option<Arc<UploadObservations>>,
}

/// 录完的一场（三段 FLV），主播绑定了一个选了「自制」的模板。
async fn env() -> Env {
    env_with_upload_observations(false, true).await
}

async fn env_with_upload_observations(observe: bool, spawn: bool) -> Env {
    let (dir, pool, session, _) = flv_session().await;
    let template: i64 = sqlx::query_scalar(
        r#"INSERT INTO uploadstreamers (template_name, title, tid, copyright, tags, user_cookie, extra_fields)
           VALUES ('切片模板', '{streamer} 录播', 171, 1, '["直播"]', 'cookies.json', '{"copyright":1}')
           RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let streamer: i64 = sqlx::query_scalar(
        "INSERT INTO livestreamers (url, remark, upload_streamers_id) VALUES ('https://a', 'a', ?)
         RETURNING id",
    )
    .bind(template)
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
    let fake = Arc::new(Fake {
        delay: Duration::from_millis(30),
        ..Default::default()
    });
    let observations = if observe {
        let observations = UploadObservations::new(pool.clone());
        observations.initialize().await.unwrap();
        Some(observations)
    } else {
        None
    };
    let mut publisher = ClipPublisher::new(pool.clone(), exports.clone(), Arc::new(fake.clone()));
    if let Some(observations) = &observations {
        publisher = publisher.with_observations(observations.clone());
    }
    let publisher = Arc::new(publisher);
    if spawn {
        publisher.spawn();
    }
    Env {
        _dir: dir,
        pool,
        session,
        exports,
        fake,
        publisher,
        observations,
    }
}

impl Env {
    async fn clip(&self, in_ms: i64, out_ms: i64, title: &str) -> Clip {
        let new = NewClip {
            marker_id: None,
            in_ms,
            out_ms,
            title: title.into(),
            created_by: None,
            created_at: 1,
        };
        insert(&self.pool, self.session, &new).await.unwrap()
    }

    fn enqueue(&self, clips: &[Clip]) -> JobView {
        self.publisher
            .enqueue(
                self.session,
                clips,
                Settings::default(),
                Mode::Quick,
                Some(7),
                false,
            )
            .unwrap()
    }

    async fn wait(&self, id: u64, state: JobState) -> (JobView, BTreeSet<String>) {
        wait_on(&self.publisher, id, state).await
    }

    async fn pins(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM segment_pins")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

/// 等任务停在 `state`，顺便记下经过了哪些步骤。
async fn wait_on(
    publisher: &ClipPublisher,
    id: u64,
    state: JobState,
) -> (JobView, BTreeSet<String>) {
    let mut seen = BTreeSet::new();
    for _ in 0..3000 {
        let job = publisher.job(id).expect("任务不见了");
        if let Some(step) = job.step {
            seen.insert(format!("{step:?}"));
        }
        if job.state == state {
            return (job, seen);
        }
        assert!(
            !(job.state.finished() || job.state == JobState::Failed) || job.state == state,
            "任务停在 {:?}：{:?}",
            job.state,
            job.error
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("任务没有到 {state:?}：{:?}", publisher.job(id));
}

#[tokio::test]
async fn one_clip_is_exported_uploaded_and_submitted_as_a_reprint() {
    let env = env().await;
    let clip = env.clip(1000, 2000, "名场面").await;
    assert_eq!(clip.state, ClipState::Draft);
    assert!(env.pins().await > 0);

    let job = env.enqueue(std::slice::from_ref(&clip));
    assert_eq!(job.state, JobState::Queued);
    assert_eq!(job.created_by, Some(7));
    let (done, steps) = env.wait(job.id, JobState::Done).await;
    assert_eq!(
        steps,
        ["Export", "Upload", "Submit"].map(String::from).into()
    );
    assert_eq!(done.bvid.as_deref(), Some("BV1fake1"));
    assert_eq!(done.title.as_deref(), Some("名场面"));
    assert_eq!(done.uploaded, 1);
    assert_eq!(done.error, None);

    let studio = lock(&env.fake.submitted).remove(0);
    assert_eq!(studio.copyright, 2, "模板选了自制，切片仍按转载投");
    assert_eq!(studio.source, "https://a", "来源是直播间地址");
    assert!(
        !studio
            .extra_fields
            .as_ref()
            .is_some_and(|e| e.contains_key("copyright"))
    );
    assert_eq!(studio.title, "名场面");
    assert_eq!(studio.tag, "直播");
    assert_eq!(studio.tid, 171);
    assert_eq!(studio.videos.len(), 1);
    assert_eq!(studio.videos[0].title.as_deref(), Some("名场面"));
    assert!(lock(&env.fake.covers).is_empty(), "模板没有封面");

    let clip = clips::get(&env.pool, clip.id).await.unwrap().unwrap();
    assert_eq!(clip.state, ClipState::Published);
    assert_eq!(clip.archive_bvid.as_deref(), Some("BV1fake1"));
    assert!(clip.published_at.is_some());
    assert!(clip.output_path.is_some(), "产物保留");
    assert_eq!(env.pins().await, 0, "发布后撤销对源录像的引用");

    // 已发布的不能再排
    assert!(matches!(
        env.publisher.enqueue(
            env.session,
            &[clip],
            Settings::default(),
            Mode::Quick,
            None,
            false
        ),
        Err(EnqueueError::Conflict(_))
    ));
}

#[tokio::test]
async fn rate_limits_pause_the_whole_queue_until_resumed() {
    let env = env().await;
    let a = env.clip(1000, 2000, "a").await;
    let b = env.clip(3000, 4000, "b").await;
    lock(&env.fake.upload_failures).push_back(Failure::RateLimited(format!(
        "{RATE_LIMITED}（upload too frequently）"
    )));
    let first = env.enqueue(std::slice::from_ref(&a));
    let (paused, _) = env.wait(first.id, JobState::Paused).await;
    assert!(paused.error.as_deref().unwrap().starts_with(RATE_LIMITED));
    let view = env.publisher.view(Some(env.session));
    assert!(view.paused.as_deref().unwrap().starts_with(RATE_LIMITED));

    // 暂停时新任务只排队，不开始，也不自动重试
    let second = env.enqueue(std::slice::from_ref(&b));
    assert_eq!(second.detail, "排队中（队列已暂停）");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        env.publisher.job(second.id).unwrap().state,
        JobState::Queued
    );
    assert_eq!(env.publisher.job(first.id).unwrap().state, JobState::Paused);
    assert!(lock(&env.fake.uploads).is_empty());

    assert!(env.publisher.resume());
    assert_eq!(env.publisher.view(None).paused, None);
    env.wait(first.id, JobState::Done).await;
    env.wait(second.id, JobState::Done).await;
    assert_eq!(lock(&env.fake.submitted).len(), 2);
    assert!(!env.publisher.resume(), "没暂停时继续无事发生");
}

#[tokio::test]
async fn several_clips_can_become_one_multi_part_archive() {
    let env = env().await;
    let a = env.clip(1000, 2000, "开场").await;
    let b = env.clip(3000, 5000, "").await;
    let job = env.enqueue(&[a.clone(), b.clone()]);
    assert!(job.combine);
    let (done, _) = env.wait(job.id, JobState::Done).await;
    assert_eq!(done.uploaded, 2);

    let studio = lock(&env.fake.submitted).remove(0);
    assert_eq!(studio.videos.len(), 2);
    assert_eq!(studio.videos[0].title.as_deref(), Some("开场"));
    assert!(
        studio.videos[1]
            .title
            .as_deref()
            .unwrap()
            .starts_with("P2 ")
    );
    assert!(studio.title.starts_with("a 切片合集 "), "{}", studio.title);
    assert_eq!(studio.copyright, 2);
    for id in [a.id, b.id] {
        let clip = clips::get(&env.pool, id).await.unwrap().unwrap();
        assert_eq!(clip.archive_bvid.as_deref(), Some("BV1fake1"));
    }
    assert_eq!(env.pins().await, 0);
}

#[tokio::test]
async fn failures_keep_their_reason_and_retry_skips_uploaded_parts() {
    let env = env().await;
    let a = env.clip(1000, 2000, "a").await;
    let b = env.clip(3000, 4000, "b").await;
    lock(&env.fake.submit_failures).push_back(Failure::Other(
        "B 站拒绝了投稿：标题含有敏感词（code 21012）".into(),
    ));
    let job = env.enqueue(&[a.clone(), b.clone()]);
    let (failed, _) = env.wait(job.id, JobState::Failed).await;
    assert_eq!(
        failed.error.as_deref(),
        Some("投稿失败：B 站拒绝了投稿：标题含有敏感词（code 21012）")
    );
    assert_eq!(failed.uploaded, 2);
    assert_eq!(lock(&env.fake.uploads).len(), 2);
    let clip = clips::get(&env.pool, a.id).await.unwrap().unwrap();
    assert_eq!(clip.state, ClipState::Ready, "没投成的切片不算发布");
    assert_eq!(clip.submit_state, None, "B 站明确拒绝了，不算投稿结果未知");
    assert!(env.pins().await > 0);

    // 失败的任务还在：同一个切片不能再排一次
    let again = env
        .publisher
        .enqueue(
            env.session,
            std::slice::from_ref(&a),
            Settings::default(),
            Mode::Quick,
            None,
            false,
        )
        .unwrap_err();
    assert!(matches!(again, EnqueueError::Conflict(ref m) if m.contains("重试")));
    assert_eq!(env.publisher.state_of(a.id), Some(JobState::Failed));

    // 改了 b 的范围：重试时 b 重新上传，a 不重传
    env.publisher.forget_upload(b.id);
    assert_eq!(env.publisher.job(job.id).unwrap().uploaded, 1);
    env.publisher.retry(job.id).unwrap();
    assert_eq!(
        env.publisher.retry(job.id).unwrap_err(),
        ActionError::Conflict("只有失败的任务可以重试".into())
    );
    env.wait(job.id, JobState::Done).await;
    assert_eq!(lock(&env.fake.uploads).len(), 3);
    assert_eq!(lock(&env.fake.submitted)[0].videos.len(), 2);
    assert_eq!(env.publisher.state_of(a.id), None);
}

#[tokio::test]
async fn upload_errors_name_the_part_and_missing_templates_fail_early() {
    let env = env().await;
    let a = env.clip(1000, 2000, "a").await;
    let b = env.clip(3000, 4000, "b").await;
    lock(&env.fake.upload_failures).push_back(Failure::Other("连接被重置".into()));
    lock(&env.fake.upload_failures).push_back(Failure::Other("连接被重置".into()));
    let job = env.enqueue(&[a, b]);
    let (failed, _) = env.wait(job.id, JobState::Failed).await;
    assert_eq!(failed.error.as_deref(), Some("上传 P1 失败：连接被重置"));

    env.publisher.remove(job.id).unwrap();
    assert!(env.publisher.job(job.id).is_none());
    assert_eq!(env.publisher.remove(job.id), Err(ActionError::NotFound));

    sqlx::query("UPDATE livestreamers SET upload_streamers_id = NULL")
        .execute(&env.pool)
        .await
        .unwrap();
    let c = env.clip(1000, 1500, "c").await;
    let job = env.enqueue(&[c]);
    let (failed, _) = env.wait(job.id, JobState::Failed).await;
    assert!(failed.error.unwrap().contains("没有绑定上传模板"));
}

impl Env {
    /// 让上传 / 投稿停在 `at`，等它到了再返回。
    async fn hold_at(&self, at: Hold, clip: &Clip) -> JobView {
        *lock(&self.fake.hold) = Some(at);
        let job = self.enqueue(std::slice::from_ref(clip));
        self.fake.reached.notified().await;
        job
    }

    fn release(&self) {
        self.fake.release.notify_one();
    }
}

#[tokio::test]
async fn queued_jobs_are_removed_and_running_jobs_are_cancelled_between_chunks() {
    let env = env().await;
    let a = env.clip(1000, 2000, "a").await;
    let b = env.clip(3000, 4000, "b").await;
    let first = env.hold_at(Hold::BetweenChunks, &a).await;
    let second = env.enqueue(std::slice::from_ref(&b));
    assert!(matches!(
        env.publisher
            .enqueue(env.session, std::slice::from_ref(&a), Settings::default(), Mode::Quick, None, false),
        Err(EnqueueError::Conflict(ref m)) if m.contains("已经在发布队列里")
    ));
    assert_eq!(env.publisher.remove(second.id), Ok(false));
    assert!(env.publisher.job(second.id).is_none());

    assert_eq!(env.publisher.remove(first.id), Ok(true));
    let cancelling = env.publisher.job(first.id).unwrap();
    assert_eq!(cancelling.state, JobState::Running);
    assert!(cancelling.cancelling);
    assert_eq!(cancelling.detail, "正在取消");
    assert!(
        env.publisher
            .check(std::slice::from_ref(&a), false)
            .is_err(),
        "停下之前仍占着切片，不能再排一次"
    );
    env.release();
    let (cancelled, _) = env.wait(first.id, JobState::Cancelled).await;
    assert_eq!(cancelled.detail, "已取消");
    assert!(!cancelled.cancelling);
    assert_eq!(cancelled.uploaded, 0);
    assert!(lock(&env.fake.uploads).is_empty(), "第二块没有传");
    assert!(lock(&env.fake.submitted).is_empty());
    let row = clips::get(&env.pool, a.id).await.unwrap().unwrap();
    assert_ne!(row.state, ClipState::Published);
    assert_eq!(row.submit_state, None);
    assert_eq!(env.publisher.state_of(a.id), None);

    // 取消的任务留在列表里，可以移出；切片可以重新发布
    *lock(&env.fake.hold) = None;
    let again = env.enqueue(std::slice::from_ref(&row));
    env.wait(again.id, JobState::Done).await;
    assert_eq!(lock(&env.fake.submitted).len(), 1);
    assert_eq!(env.publisher.remove(first.id), Ok(false));
    assert!(env.publisher.job(first.id).is_none());
}

#[tokio::test]
async fn cancelling_after_the_upload_stops_before_submitting() {
    let env = env().await;
    let a = env.clip(1000, 2000, "a").await;
    let job = env.hold_at(Hold::AfterLastChunk, &a).await;
    assert_eq!(env.publisher.remove(job.id), Ok(true));
    env.release();
    env.wait(job.id, JobState::Cancelled).await;
    assert_eq!(lock(&env.fake.uploads).len(), 1, "分块都传完了");
    assert!(lock(&env.fake.submitted).is_empty(), "投稿前看到取消");
    let row = clips::get(&env.pool, a.id).await.unwrap().unwrap();
    assert_eq!(row.submit_state, None, "没有进投稿这一步");
    assert_eq!(row.archive_bvid, None);
}

#[tokio::test]
async fn cancelling_after_the_submit_request_went_out_keeps_the_archive() {
    let env = env().await;
    let a = env.clip(1000, 2000, "a").await;
    let job = env.hold_at(Hold::InSubmit, &a).await;
    assert_eq!(
        env.publisher.remove(job.id),
        Err(ActionError::Conflict(SUBMITTED.into()))
    );
    let running = env.publisher.job(job.id).unwrap();
    assert_eq!(running.state, JobState::Running);
    assert!(!running.cancelling);
    env.release();
    let (done, _) = env.wait(job.id, JobState::Done).await;
    assert_eq!(done.bvid.as_deref(), Some("BV1fake1"));
    assert_eq!(done.detail, "已发布");
    assert_eq!(lock(&env.fake.submitted).len(), 1);
    let row = clips::get(&env.pool, a.id).await.unwrap().unwrap();
    assert_eq!(row.state, ClipState::Published);
    assert_eq!(row.archive_bvid.as_deref(), Some("BV1fake1"));
}

#[test]
fn rate_limits_and_bilibili_rejections_are_told_apart() {
    let report = Report::new(Kind::RateLimit {
        code: 601,
        message: "上传视频过快".into(),
    })
    .change_context(AppError::Custom("选择上传线路失败".into()));
    assert_eq!(
        describe(&report),
        Failure::RateLimited(format!("{RATE_LIMITED}（上传视频过快）"))
    );

    let report = Report::new(Kind::Custom(
        r#"ResponseData { code: 21070, data: None, message: "您投稿的频率过快", ttl: Some(1) }"#
            .into(),
    ))
    .change_context(AppError::Custom("提交视频失败".into()));
    let Failure::Other(message) = describe(&report) else {
        panic!()
    };
    assert_eq!(
        message,
        "提交视频失败：B 站拒绝了投稿：您投稿的频率过快（code 21070）"
    );
    assert!(matches!(describe_submit(&report), Failure::Other(_)));
    assert_eq!(
        bilibili_message(
            r#"ResponseData { code: 21566, data: None, message: "封面格式不对", ttl: Some(1) }"#,
            "封面"
        ),
        "B 站拒绝了封面：封面格式不对（code 21566）"
    );
}

#[tokio::test]
async fn submit_timeouts_preserve_the_marker_and_require_confirmation() {
    // A local server accepts the request but never replies, as if the response was lost.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (_socket, _) = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
    });
    let error = biliup::http_client_builder()
        .no_proxy()
        .timeout(Duration::from_millis(30))
        .build()
        .unwrap()
        .post(format!("http://{address}/submit"))
        .send()
        .await
        .unwrap_err();
    server.abort();
    assert!(error.is_timeout());
    let report = Report::new(Kind::from(error)).change_context(AppError::Unknown);
    let failure = describe_submit(&report);
    assert!(matches!(&failure, Failure::Unknown(message) if message.contains(UNKNOWN_HINT)));

    let env = env().await;
    let clip = env.clip(1000, 2000, "a").await;
    lock(&env.fake.submit_failures).push_back(failure);
    let job = env.enqueue(std::slice::from_ref(&clip));
    let (failed, _) = env.wait(job.id, JobState::Failed).await;
    assert_eq!(failed.detail, "投稿结果未知");
    let row = clips::get(&env.pool, clip.id).await.unwrap().unwrap();
    assert_eq!(row.submit_state, Some(SubmitState::Submitting));
    assert_eq!(row.submit_job, Some(job.id as i64));
    assert!(matches!(
        env.publisher.retry(job.id),
        Err(ActionError::Conflict(message)) if message.contains(UNKNOWN_HINT)
    ));
    assert_eq!(env.fake.submit_attempts.load(Ordering::Relaxed), 1);

    env.publisher.remove(job.id).unwrap();
    assert!(
        env.publisher
            .check(std::slice::from_ref(&row), false)
            .is_err()
    );
    let confirmed = env
        .publisher
        .enqueue(
            env.session,
            std::slice::from_ref(&row),
            Settings::default(),
            Mode::Quick,
            None,
            true,
        )
        .unwrap();
    env.wait(confirmed.id, JobState::Done).await;
    assert_eq!(env.fake.submit_attempts.load(Ordering::Relaxed), 2);
    let row = clips::get(&env.pool, clip.id).await.unwrap().unwrap();
    assert_eq!(row.submit_state, None);
}

/// 投稿请求到了 B 站、还没记账时进程退出：重启后切片记为投稿结果未知，再次发布要显式确认。
#[tokio::test]
async fn a_crash_after_submitting_blocks_publishing_again_until_confirmed() {
    let env = env().await;
    let clip = env.clip(1000, 2000, "名场面").await;
    env.fake.hang_after_submit.store(true, Ordering::Relaxed);
    let job = env.enqueue(std::slice::from_ref(&clip));
    for _ in 0..3000 {
        if !lock(&env.fake.submitted).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(lock(&env.fake.submitted).len(), 1, "投稿请求已经发出");
    let row = clips::get(&env.pool, clip.id).await.unwrap().unwrap();
    assert_eq!(row.submit_state, Some(SubmitState::Submitting));
    assert_eq!(row.submit_job, Some(job.id as i64));
    assert!(row.submit_started_at.is_some());
    assert_eq!(row.state, ClipState::Ready);
    assert_eq!(row.archive_bvid, None);

    // 重启：内存里的队列没了，换一个新的发布器，按启动流程收尾
    let fake = Arc::new(Fake::default());
    let publisher = Arc::new(ClipPublisher::new(
        env.pool.clone(),
        env.exports.clone(),
        Arc::new(fake.clone()),
    ));
    publisher.spawn();
    assert_eq!(
        clips::recover_submits(&env.pool, now_ms()).await.unwrap(),
        1
    );
    let row = clips::get(&env.pool, clip.id).await.unwrap().unwrap();
    assert_eq!(row.submit_state, Some(SubmitState::Unknown));
    assert_eq!(row.state, ClipState::Ready, "仍显示未发布");

    let refused = publisher
        .enqueue(
            env.session,
            std::slice::from_ref(&row),
            Settings::default(),
            Mode::Quick,
            None,
            false,
        )
        .unwrap_err();
    assert!(
        matches!(refused, EnqueueError::Conflict(ref m) if m.contains(UNKNOWN_HINT) && m.contains("confirm_unknown")),
        "{refused:?}"
    );
    assert!(publisher.check(std::slice::from_ref(&row), false).is_err());
    assert!(publisher.view(None).jobs.is_empty());
    assert!(lock(&fake.submitted).is_empty());

    publisher.check(std::slice::from_ref(&row), true).unwrap();
    let job = publisher
        .enqueue(
            env.session,
            std::slice::from_ref(&row),
            Settings::default(),
            Mode::Quick,
            None,
            true,
        )
        .unwrap();
    let (done, _) = wait_on(&publisher, job.id, JobState::Done).await;
    assert_eq!(done.error, None);
    let row = clips::get(&env.pool, clip.id).await.unwrap().unwrap();
    assert_eq!(row.state, ClipState::Published);
    assert_eq!(row.archive_bvid.as_deref(), Some("BV1fake1"));
    assert_eq!(row.submit_state, None);
    assert_eq!(row.submit_job, None);
    assert_eq!(
        clips::recover_submits(&env.pool, now_ms()).await.unwrap(),
        0
    );
}

/// 投稿成功但记账失败：任务不再只打一条日志就算成功，切片也不能直接再发一次。
#[tokio::test]
async fn bookkeeping_failures_are_shown_and_block_publishing_again() {
    let env = env().await;
    let clip = env.clip(1000, 2000, "a").await;
    sqlx::query(
        "CREATE TRIGGER no_publish BEFORE UPDATE OF state ON clips WHEN NEW.state = 'published'
         BEGIN SELECT RAISE(ABORT, 'database is locked'); END",
    )
    .execute(&env.pool)
    .await
    .unwrap();
    let job = env.enqueue(std::slice::from_ref(&clip));
    let (done, _) = env.wait(job.id, JobState::Done).await;
    assert_eq!(done.bvid.as_deref(), Some("BV1fake1"));
    assert_eq!(done.detail, "已投稿，但没记上发布结果");
    let warning = done.error.unwrap();
    assert!(warning.contains("不要再发一次"), "{warning}");
    assert!(warning.contains(UNKNOWN_HINT), "{warning}");
    let row = clips::get(&env.pool, clip.id).await.unwrap().unwrap();
    assert_eq!(row.state, ClipState::Ready);
    assert_eq!(row.submit_state, Some(SubmitState::Submitting));

    sqlx::query("DROP TRIGGER no_publish")
        .execute(&env.pool)
        .await
        .unwrap();
    let refused = env
        .publisher
        .enqueue(
            env.session,
            std::slice::from_ref(&row),
            Settings::default(),
            Mode::Quick,
            None,
            false,
        )
        .unwrap_err();
    assert!(matches!(refused, EnqueueError::Conflict(ref m) if m.contains(UNKNOWN_HINT)));
    assert_eq!(lock(&env.fake.submitted).len(), 1);
}

#[tokio::test]
async fn clip_task_is_registered_when_enqueued_with_real_queue_order() {
    let env = env_with_upload_observations(true, false).await;
    let clip = env.clip(1_000, 2_000, "first").await;
    let job = env.enqueue(std::slice::from_ref(&clip));
    let id = lock(&env.publisher.queue)
        .jobs
        .iter()
        .find(|queued| queued.view.id == job.id)
        .and_then(|queued| queued.observation.as_ref())
        .unwrap()
        .observation()
        .id()
        .to_owned();
    let task = env
        .observations
        .as_ref()
        .unwrap()
        .detail(&id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.task.source, "clip");
    assert_eq!(task.task.scheduler_group, "clip-publish");
    assert_eq!(task.task.state, "queued");
    assert_eq!(task.task.queue_position, Some(1));
    lock(&env.publisher.queue)
        .jobs
        .iter_mut()
        .find(|queued| queued.view.id == job.id)
        .unwrap()
        .view
        .state = JobState::Failed;
    env.publisher.retry(job.id).unwrap();
    let retried = env
        .observations
        .as_ref()
        .unwrap()
        .detail(&id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retried.task.id, id);
    assert!(retried.task.order > task.task.order);
    assert_eq!(retried.task.state, "queued");
}

#[tokio::test]
async fn cancelled_or_orphaned_exports_never_wedge_the_publish_queue() {
    use crate::server::workbench::clips::tests::add_segment;
    use crate::server::workbench::index::tests::build_flv;

    let env = env().await;
    // 新建一个正在录的分段，使其出点关键帧尚未落盘，令 ClipExports 保持活跃等待状态
    let live_session: i64 = sqlx::query_scalar(
        "INSERT INTO stream_sessions (name, url, title, date, live_cover_path, started_at, streamer_id)
         SELECT 'live', 'https://a', 'live', '2026-09-24 00:00:00', '', 1, streamer_id
         FROM stream_sessions WHERE id = ? RETURNING id",
    )
    .bind(env.session)
    .fetch_one(&env.pool)
    .await
    .unwrap();
    let flv = build_flv(0, 100, 25, None);
    let cut = flv.keyframes[2].1 as usize + 20;
    let live_path = env._dir.path().join("live_wait.flv.part");
    std::fs::write(&live_path, &flv.bytes[..cut]).unwrap();
    add_segment(&env.pool, live_session, &live_path, "recording", 0, None).await;

    let waiting_clip = insert(
        &env.pool,
        live_session,
        &NewClip {
            marker_id: None,
            in_ms: 500,
            out_ms: 1500,
            title: "waiting".into(),
            created_by: None,
            created_at: 1,
        },
    )
    .await
    .unwrap();
    let exporting = clips::begin_export(&env.pool, waiting_clip.id, Mode::Quick, 2)
        .await
        .unwrap()
        .unwrap();
    env.exports.start(exporting);

    let normal_clip = env.clip(1000, 2000, "normal").await;
    let first = env
        .publisher
        .enqueue(
            live_session,
            std::slice::from_ref(&waiting_clip),
            Settings::default(),
            Mode::Quick,
            None,
            false,
        )
        .unwrap();
    let second = env.enqueue(std::slice::from_ref(&normal_clip));

    for _ in 0..200 {
        if env
            .publisher
            .job(first.id)
            .is_some_and(|j| j.step == Some(Step::Export))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 取消正在进行的导出：数据库状态回退为 failed，当前发布任务失败退出，后续任务正常完成
    assert!(env.exports.cancel(waiting_clip.id).await);
    let (failed_first, _) = env.wait(first.id, JobState::Failed).await;
    assert!(
        failed_first
            .error
            .as_deref()
            .is_some_and(|e| e.contains(clips::CANCELLED)),
        "{failed_first:?}"
    );
    let saved_waiting = clips::get(&env.pool, waiting_clip.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved_waiting.state, ClipState::Failed);

    let (done_second, _) = env.wait(second.id, JobState::Done).await;
    assert_eq!(done_second.bvid.as_deref(), Some("BV1fake1"));

    // 模拟数据库中遗留无内存任务的孤儿 exporting 行：ensure_exported 自动收敛并重导出完成
    let orphan_clip = env.clip(1000, 2000, "orphan").await;
    clips::begin_export(&env.pool, orphan_clip.id, Mode::Quick, 10)
        .await
        .unwrap()
        .unwrap();
    assert!(env.exports.progress(orphan_clip.id).is_none());
    let orphan_job = env.enqueue(std::slice::from_ref(&orphan_clip));
    let (done_orphan, _) = env.wait(orphan_job.id, JobState::Done).await;
    assert_eq!(done_orphan.bvid.as_deref(), Some("BV1fake2"));

    // 验证导出等待超时上限：即使底层导出一直未完成，超过 export_timeout 后也不会无限阻塞队列
    let fast_timeout_pub = Arc::new(
        ClipPublisher::new(
            env.pool.clone(),
            env.exports.clone(),
            Arc::new(env.fake.clone()),
        )
        .with_export_timeout(Duration::from_millis(250)),
    );
    fast_timeout_pub.spawn();
    let stall_clip = insert(
        &env.pool,
        live_session,
        &NewClip {
            marker_id: None,
            in_ms: 500,
            out_ms: 1500,
            title: "stall".into(),
            created_by: None,
            created_at: 20,
        },
    )
    .await
    .unwrap();
    let after_stall = env.clip(1000, 2000, "after-stall").await;
    let stalled_job = fast_timeout_pub
        .enqueue(
            live_session,
            std::slice::from_ref(&stall_clip),
            Settings::default(),
            Mode::Quick,
            None,
            false,
        )
        .unwrap();
    let after_job = fast_timeout_pub
        .enqueue(
            env.session,
            std::slice::from_ref(&after_stall),
            Settings::default(),
            Mode::Quick,
            None,
            false,
        )
        .unwrap();
    let (stalled_out, _) = wait_on(&fast_timeout_pub, stalled_job.id, JobState::Failed).await;
    assert!(
        stalled_out
            .error
            .as_deref()
            .is_some_and(|e| e.contains("导出超时")),
        "{stalled_out:?}"
    );
    assert_ne!(
        clips::get(&env.pool, stall_clip.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ClipState::Exporting
    );
    let (after_out, _) = wait_on(&fast_timeout_pub, after_job.id, JobState::Done).await;
    assert_eq!(after_out.bvid.as_deref(), Some("BV1fake3"));
}

#[tokio::test]
async fn privacy_masked_sessions_never_bypass_render_recipes_in_publish_queue() {
    use crate::server::workbench::renders::{
        self, EffectType, MaskRegion, RenderJobs, RenderRecipe,
    };

    let env = env().await;
    let recipe = RenderRecipe {
        regions: vec![MaskRegion {
            id: "uid-mask".into(),
            effect_type: EffectType::Mosaic,
            x: 0.1,
            y: 0.1,
            width: 0.3,
            height: 0.2,
            ..Default::default()
        }],
        ..Default::default()
    };
    renders::store::save_recipe(&env.pool, env.session, &recipe, now_ms())
        .await
        .unwrap();

    // 1. 未挂载 RenderJobs 时：直接拒绝裸片自动补导出，绝不触发 ClipExports 或上传原片
    let draft = env.clip(1000, 2000, "unexported-masked").await;
    let job = env.enqueue(std::slice::from_ref(&draft));
    let (failed, _) = env.wait(job.id, JobState::Failed).await;
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|e| e.contains("画面遮挡")),
        "{failed:?}"
    );
    assert!(lock(&env.fake.uploads).is_empty());
    assert!(lock(&env.fake.submitted).is_empty());
    assert!(!env.exports.dir(env.session).exists());

    // 2. 挂载 RenderJobs 时：即使切片已有早期裸导出产物，或处于草稿态，也必须走遮挡合成而非裸传
    let renders = Arc::new(RenderJobs::new(
        env.pool.clone(),
        env._dir.path().join("renders"),
    ));
    let masked_pub = Arc::new(
        ClipPublisher::new(
            env.pool.clone(),
            env.exports.clone(),
            Arc::new(env.fake.clone()),
        )
        .with_renders(renders.clone()),
    );
    masked_pub.spawn();

    let stale_raw = env.clip(1000, 2000, "stale-raw").await;
    let raw_dir = env.exports.dir(env.session);
    std::fs::create_dir_all(&raw_dir).unwrap();
    let raw_file = raw_dir.join(format!("{}.flv", stale_raw.id));
    std::fs::write(&raw_file, b"UNMASKED_RAW_VIDEO").unwrap();
    clips::begin_export(&env.pool, stale_raw.id, Mode::Quick, 2)
        .await
        .unwrap();
    clips::finish_export(
        &env.pool,
        stale_raw.id,
        &clips::Exported {
            cut_in_ms: 1000,
            cut_out_ms: 2000,
            output_path: raw_file.to_string_lossy().into_owned(),
            output_bytes: 18,
            duration_ms: 1000,
        },
        3,
    )
    .await
    .unwrap();

    let raw_job = masked_pub
        .enqueue(
            env.session,
            std::slice::from_ref(&stale_raw),
            Settings::default(),
            Mode::Quick,
            None,
            false,
        )
        .unwrap();
    let (raw_failed, _) = wait_on(&masked_pub, raw_job.id, JobState::Failed).await;
    assert!(
        raw_failed.error.is_some(),
        "缺少可用 FFmpeg 合成遮挡时必须失败关闭，不能回退上传裸原片"
    );
    assert!(
        lock(&env.fake.uploads).is_empty(),
        "严禁把遮挡前的裸原片上传到 B 站"
    );
    let render_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM render_jobs WHERE clip_id = ?")
            .bind(stale_raw.id)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    assert_eq!(render_count, 1, "必须委托 RenderJobs 创建遮挡合成任务");

    // 3. 已由 RenderJobs 按当前遮挡区域压制完成的成片允许正常上传发布
    let masked_clip = env.clip(1000, 2000, "masked-ready").await;
    let spec = renders
        .make_spec(env.session, Some(masked_clip.id), None, recipe.clone())
        .await
        .unwrap();
    let record = renders::store::insert(&env.pool, &spec, now_ms())
        .await
        .unwrap();
    clips::begin_render_export(&env.pool, masked_clip.id, record.view.id, now_ms())
        .await
        .unwrap()
        .unwrap();
    renders::store::running(&env.pool, record.view.id, now_ms())
        .await
        .unwrap();
    let masked_output = env._dir.path().join("renders/masked-ready.mp4");
    std::fs::create_dir_all(masked_output.parent().unwrap()).unwrap();
    std::fs::write(&masked_output, b"MASKED_COMPOSED_MP4").unwrap();
    renders::store::finish(
        &env.pool,
        record.view.id,
        masked_output.to_str().unwrap(),
        19,
        1000,
        now_ms(),
    )
    .await
    .unwrap();

    let ready_clip = clips::get(&env.pool, masked_clip.id)
        .await
        .unwrap()
        .unwrap();
    let ok_job = masked_pub
        .enqueue(
            env.session,
            std::slice::from_ref(&ready_clip),
            Settings::default(),
            Mode::Quick,
            None,
            false,
        )
        .unwrap();
    let (done, _) = wait_on(&masked_pub, ok_job.id, JobState::Done).await;
    assert_eq!(done.bvid.as_deref(), Some("BV1fake1"));
    assert_eq!(lock(&env.fake.uploads).as_slice(), &[masked_output]);
}
