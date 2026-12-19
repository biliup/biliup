//! 未配置、禁用状态启动/运行期切换，以及运行期开启后的延迟恢复与任务消费回归测试。

use super::*;
use crate::server::workbench::retention::{self, Disposal, Retention};
use crate::server::workbench::store::DeleteSessionOutcome;

async fn count_pins(pool: &ConnectionPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM segment_pins")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn segment_pin_count(pool: &ConnectionPool, segment_id: i64) -> i64 {
    sqlx::query_scalar("SELECT pin_count FROM segments WHERE id = ?")
        .bind(segment_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn verify_boot_disabled_cleans_stale_jobs_and_unblocks_delete(boot_config: Config) {
    let dir = tempfile::tempdir().unwrap();
    let pool = database(dir.path()).await;

    // 场次 A：遗留 running 任务 + autoclip-job 引用 + pending_delete 分段
    let session_running = add_session(&pool, Some(60_000)).await;
    let video_a = dir.path().join("running.flv");
    std::fs::write(&video_a, b"flv-a").unwrap();
    let seg_a = add_segment(&pool, session_running, &video_a, 0, 60_000).await;
    let running_job = jobs::insert(
        &pool,
        &NewJob::builder()
            .session_id(session_running)
            .trigger(Trigger::Manual)
            .not_before(0)
            .created_at(10)
            .build(),
    )
    .await
    .unwrap()
    .unwrap();
    jobs::claim(&pool, running_job.id, 20)
        .await
        .unwrap()
        .unwrap();

    // 场次 B：遗留 queued 自动任务 + autoclip-job 引用 + 孤儿 autoclip-job:999999 引用
    let session_queued = add_session(&pool, Some(60_000)).await;
    let video_b = dir.path().join("queued.flv");
    std::fs::write(&video_b, b"flv-b").unwrap();
    let seg_b = add_segment(&pool, session_queued, &video_b, 0, 60_000).await;
    let queued_job = jobs::insert(
        &pool,
        &NewJob::builder()
            .session_id(session_queued)
            .trigger(Trigger::Auto)
            .not_before(900_000)
            .created_at(15)
            .build(),
    )
    .await
    .unwrap()
    .unwrap();
    {
        let mut conn = pool.acquire().await.unwrap();
        retention::pin(&mut conn, "autoclip-job:999999", session_queued, 0, i64::MAX)
            .await
            .unwrap();
    }

    // 恢复前：两场都因活跃任务报 Busy (409)，且录像删除因 pin_count > 0 被推迟
    assert_eq!(
        store::delete_session(&pool, session_running).await.unwrap(),
        DeleteSessionOutcome::Busy
    );
    assert_eq!(
        store::delete_session(&pool, session_queued).await.unwrap(),
        DeleteSessionOutcome::Busy
    );
    let immediate = Retention::without_delay(pool.clone());
    assert_eq!(
        retention::remove(&immediate, &[video_a.as_path()])
            .await
            .unwrap(),
        vec![Disposal::Deferred]
    );
    assert_eq!(count_pins(&pool).await, 3);
    assert_eq!(segment_pin_count(&pool, seg_a).await, 1);
    assert_eq!(segment_pin_count(&pool, seg_b).await, 2);

    // 模拟未配置或 enabled: false 启动
    let runner = Runner::new(
        pool.clone(),
        Arc::new(RwLock::new(boot_config)),
        RunnerOptions::builder().root(dir.path().join("ac")).build(),
    );
    runner.recover().await;
    runner.kick();
    assert!(!runner.is_started());

    // 遗留 running 与 queued 任务均已取消，segment_pins 全部释放
    let after_running = jobs::get(&pool, running_job.id).await.unwrap().unwrap();
    let after_queued = jobs::get(&pool, queued_job.id).await.unwrap().unwrap();
    assert_eq!(after_running.state, JobState::Canceled);
    assert!(after_running.finished_at.is_some());
    assert_eq!(after_queued.state, JobState::Canceled);
    assert!(after_queued.finished_at.is_some());
    assert_eq!(count_pins(&pool).await, 0);
    assert_eq!(segment_pin_count(&pool, seg_a).await, 0);
    assert_eq!(segment_pin_count(&pool, seg_b).await, 0);

    // 磁盘保留清理不再被锁死，DELETE /v1/sessions/{id} 对应的 delete_session 直接成功
    assert_eq!(retention::sweep_pending(&pool, now_ms()).await.unwrap(), 1);
    assert!(!video_a.exists());
    assert_eq!(
        store::delete_session(&pool, session_running).await.unwrap(),
        DeleteSessionOutcome::Deleted
    );
    assert_eq!(
        store::delete_session(&pool, session_queued).await.unwrap(),
        DeleteSessionOutcome::Deleted
    );
}

#[tokio::test]
async fn booting_unconfigured_or_disabled_cleans_stale_jobs_and_unpins_segments() {
    verify_boot_disabled_cleans_stale_jobs_and_unblocks_delete(Config::default()).await;

    let mut disabled = auto_clip("http://127.0.0.1:9/v1");
    disabled.enabled = false;
    verify_boot_disabled_cleans_stale_jobs_and_unblocks_delete(Config {
        auto_clip: Some(disabled),
        ..Config::default()
    })
    .await;
}

#[tokio::test]
async fn runtime_disabling_via_kick_cancels_active_jobs_and_releases_pins() {
    let dir = tempfile::tempdir().unwrap();
    let pool = database(dir.path()).await;
    let session = add_session(&pool, Some(60_000)).await;
    let video = dir.path().join("live.flv");
    std::fs::write(&video, b"flv").unwrap();
    let seg = add_segment(&pool, session, &video, 0, 60_000).await;

    let config = Arc::new(RwLock::new(Config {
        auto_clip: Some(auto_clip("http://127.0.0.1:9/v1")),
        ..Config::default()
    }));
    let runner = Runner::new(
        pool.clone(),
        config.clone(),
        RunnerOptions::builder()
            .root(dir.path().join("ac"))
            .cancel_poll(Duration::from_millis(25))
            .build(),
    );
    runner.recover().await;
    runner.kick();
    assert!(runner.is_started());

    // 排一条尚未到点的排队任务（模拟下播等待合并窗口）
    let job = schedule_after_live(&pool, 10, session, now_ms())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(segment_pin_count(&pool, seg).await, 1);
    assert_eq!(
        store::delete_session(&pool, session).await.unwrap(),
        DeleteSessionOutcome::Busy
    );

    // WebUI 运行期将 enabled 改为 false 并调用 kick()
    config.write().unwrap().auto_clip.as_mut().unwrap().enabled = false;
    runner.kick();

    wait_until("运行期关闭后取消排队任务并释放引用", async || {
        jobs::get(&pool, job.id)
            .await
            .unwrap()
            .is_some_and(|j| j.state == JobState::Canceled)
            && count_pins(&pool).await == 0
    })
    .await;
    assert_eq!(segment_pin_count(&pool, seg).await, 0);
    assert_eq!(
        store::delete_session(&pool, session).await.unwrap(),
        DeleteSessionOutcome::Deleted
    );

    // 若存在正在执行中的任务，运行期关闭后也应立即中断并释放引用
    if ffmpeg_available() {
        let Some(env) = env(Scenario::Delay { millis: 5_000 }).await else {
            return;
        };
        let running_job = env.enqueue(true).await;
        let active_runner = env.runner();
        active_runner.recover().await;
        active_runner.kick();
        wait_until("转写请求发出", async || {
            !env.server.transcriptions().is_empty()
        })
        .await;
        assert_eq!(env.pins().await, 1);

        let started = std::time::Instant::now();
        env.config.write().unwrap().auto_clip = None;
        active_runner.kick();
        wait_until("运行中任务随关闭中断并释放引用", async || {
            jobs::get(&env.pool, running_job.id)
                .await
                .unwrap()
                .is_some_and(|j| j.state == JobState::Canceled)
                && env.pins().await == 0
        })
        .await;
        assert!(started.elapsed() < Duration::from_secs(2), "不等在途请求超时");
        assert_eq!(
            store::delete_session(&env.pool, env.session).await.unwrap(),
            DeleteSessionOutcome::Deleted
        );
    }
}

#[tokio::test]
async fn runtime_kick_without_ffmpeg_still_runs_deferred_recovery_and_consumes_queue() {
    let dir = tempfile::tempdir().unwrap();
    let pool = database(dir.path()).await;
    let session = add_session(&pool, Some(10_000)).await;

    // 构造一条遗留 running 任务（模拟延迟恢复），未先调 recover()，直接运行期开启并 kick()
    let job = jobs::insert(
        &pool,
        &NewJob::builder()
            .session_id(session)
            .trigger(Trigger::Manual)
            .not_before(0)
            .created_at(1)
            .build(),
    )
    .await
    .unwrap()
    .unwrap();
    jobs::claim(&pool, job.id, 2).await.unwrap().unwrap();

    let config = Arc::new(RwLock::new(Config::default()));
    let runner = Runner::new(
        pool.clone(),
        config.clone(),
        RunnerOptions::builder()
            .root(dir.path().join("ac"))
            .cancel_poll(Duration::from_millis(25))
            .build(),
    );
    assert!(!runner.is_started());

    config.write().unwrap().auto_clip = Some(auto_clip("http://127.0.0.1:9/v1"));
    runner.kick();
    assert!(runner.is_started());

    // 延迟恢复将 running -> queued，随后调度循环消费该任务（无分段或无 ffmpeg 时收尾为 Failed）并释放引用
    wait_until("延迟恢复并消费排队任务", async || {
        jobs::get(&pool, job.id)
            .await
            .unwrap()
            .is_some_and(|j| j.state == JobState::Failed)
            && count_pins(&pool).await == 0
    })
    .await;
    assert_eq!(
        store::delete_session(&pool, session).await.unwrap(),
        DeleteSessionOutcome::Deleted
    );
}

#[tokio::test]
async fn runtime_configuring_and_enabling_via_kick_recovers_and_processes_jobs() {
    if !ffmpeg_available() {
        crate::tools::note_skipped_test("没有 ffmpeg");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let pool = database(dir.path()).await;
    let server = FakeServer::start(Scenario::Ok).await;

    // 1. 初始未配置启动：清理掉启动前崩溃遗留的旧任务
    let stale_session = add_session(&pool, Some(30_000)).await;
    let stale_video = dir.path().join("stale.flv");
    std::fs::write(&stale_video, b"stale").unwrap();
    add_segment(&pool, stale_session, &stale_video, 0, 30_000).await;
    let stale_job = jobs::insert(
        &pool,
        &NewJob::builder()
            .session_id(stale_session)
            .trigger(Trigger::Manual)
            .not_before(0)
            .created_at(1)
            .build(),
    )
    .await
    .unwrap()
    .unwrap();
    jobs::claim(&pool, stale_job.id, 2).await.unwrap().unwrap();

    let config = Arc::new(RwLock::new(Config::default()));
    let runner = Runner::new(
        pool.clone(),
        config.clone(),
        RunnerOptions::builder()
            .root(dir.path().join(AUTO_CLIP_DIR))
            .backoff(vec![Duration::from_millis(10)])
            .cancel_poll(Duration::from_millis(25))
            .build(),
    );
    runner.recover().await;
    runner.kick();
    assert!(!runner.is_started());
    assert_eq!(
        store::delete_session(&pool, stale_session).await.unwrap(),
        DeleteSessionOutcome::Deleted
    );

    // 2. 运行期配置并开启 auto_clip，同时检验延迟恢复（running -> queued）与排队任务完整跑完
    let session = add_session(&pool, Some(50_000)).await;
    let media = dir.path().join("media");
    std::fs::create_dir_all(&media).unwrap();
    let piece = Piece {
        name: "b.ts",
        start_ms: 0,
        secs: 20,
        tone_secs: 6,
    };
    let path = synthesize(&media, &piece);
    let seg = add_segment(&pool, session, &path, 0, 20_000).await;

    // 构造一条处于 running（模拟延迟恢复场景）的任务，再在运行期开启配置并 kick()
    let job = jobs::insert(
        &pool,
        &NewJob::builder()
            .session_id(session)
            .trigger(Trigger::Manual)
            .not_before(0)
            .created_at(now_ms())
            .build(),
    )
    .await
    .unwrap()
    .unwrap();
    jobs::claim(&pool, job.id, now_ms()).await.unwrap().unwrap();
    jobs::unpin_session(&pool, job.id).await.unwrap();
    assert_eq!(segment_pin_count(&pool, seg).await, 0);

    config.write().unwrap().auto_clip = Some(auto_clip(server.base_url()));
    runner.kick();
    assert!(runner.is_started());

    wait_until("运行期开启后恢复并跑完任务", async || {
        jobs::get(&pool, job.id)
            .await
            .unwrap()
            .is_some_and(|j| j.state == JobState::Done)
    })
    .await;
    assert_eq!(server.transcriptions().len(), 1);
    assert_eq!(count_pins(&pool).await, 0);
    assert_eq!(segment_pin_count(&pool, seg).await, 0);
    assert_eq!(
        store::delete_session(&pool, session).await.unwrap(),
        DeleteSessionOutcome::Deleted
    );
}
