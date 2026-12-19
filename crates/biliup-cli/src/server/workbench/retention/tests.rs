use super::*;
use crate::server::common::util::FileValidator;
use crate::server::infrastructure::connection_pool::ConnectionManager;
use crate::server::infrastructure::models::StreamerInfo;
use crate::server::infrastructure::models::hook_step::{HookStep, process_video};
use crate::server::workbench::index::tests::build_ts;
use crate::server::workbench::markers::{self, MarkerChanges, NewMarker};
use crate::server::workbench::recorder::{ClosedSegment, SessionRecorder, SessionTarget};
use crate::server::workbench::store::{self, FinishedSegment, SegmentState};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use tempfile::TempDir;

mod processed_sources;

const HOUR: i64 = HOUR_MS;

async fn setup() -> (TempDir, ConnectionPool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
        .await
        .unwrap();
    sqlx::query("INSERT INTO livestreamers (id, url, remark) VALUES (1, 'https://a', 'a')")
        .execute(&pool)
        .await
        .unwrap();
    (dir, pool)
}

/// 新开一场，时间轴 0 点为 `started_at`。
async fn session(pool: &ConnectionPool, started_at: i64) -> i64 {
    let info = StreamerInfo::new(
        "a",
        "https://a",
        "标题",
        DateTime::<Utc>::from_timestamp_millis(started_at).unwrap(),
        "",
    );
    let id = store::open_session(pool, 1, &info, started_at, 0)
        .await
        .unwrap()
        .id;
    store::set_started_at(pool, id, started_at).await.unwrap();
    id
}

/// 在场次时间 `[start, end)` 写一个分段文件（`end` 为 `None` 表示还在录），带索引缓存与同名弹幕。
async fn segment(
    pool: &ConnectionPool,
    dir: &Path,
    session_id: i64,
    name: &str,
    start: i64,
    end: Option<i64>,
    bytes: usize,
) -> (i64, PathBuf) {
    let path = dir.join(name);
    std::fs::write(&path, vec![0u8; bytes]).unwrap();
    std::fs::write(index::index_path(&path), b"idx").unwrap();
    std::fs::write(path.with_extension("xml"), b"<i></i>").unwrap();
    let id = store::insert_segment(pool, session_id, &path_string(&path), "flv", start, 0)
        .await
        .unwrap();
    if let Some(end) = end {
        finish(pool, id, &path, end, SegmentState::Finished).await;
    }
    (id, path)
}

async fn finish(pool: &ConnectionPool, id: i64, path: &Path, end: i64, state: SegmentState) {
    store::finish_segment(
        pool,
        id,
        &FinishedSegment {
            path: path_string(path),
            state,
            end_ms: end,
            bytes: std::fs::metadata(path).ok().map(|m| m.len() as i64),
            index_path: Some(path_string(&index::index_path(path))),
            danmaku_path: None,
        },
    )
    .await
    .unwrap();
}

async fn row(pool: &ConnectionPool, id: i64) -> (String, i64, Option<i64>, Option<String>) {
    sqlx::query_as("SELECT state, pin_count, delete_after, danmaku_path FROM segments WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn state(pool: &ConnectionPool, id: i64) -> String {
    row(pool, id).await.0
}

async fn pins(pool: &ConnectionPool, session_id: i64) -> Vec<i64> {
    sqlx::query_scalar("SELECT pin_count FROM segments WHERE session_id = ? ORDER BY start_ms")
        .bind(session_id)
        .fetch_all(pool)
        .await
        .unwrap()
}

fn gone(path: &Path) -> bool {
    !path.exists() && !index::index_path(path).exists()
}

fn retention(pool: &ConnectionPool, keep_for_ms: i64) -> Retention {
    Retention {
        pool: pool.clone(),
        keep_for_ms,
    }
}

async fn group(pool: &ConnectionPool, members: &[(i64, i64)]) -> i64 {
    let group: i64 = sqlx::query_scalar(
        "INSERT INTO stream_sessions(name, url, title, date, live_cover_path, kind)
         VALUES ('a', 'https://a', 'merged', '2026-09-24 00:00:00', '', 'group') RETURNING id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    for (ordinal, (source, offset)) in members.iter().enumerate() {
        sqlx::query(
            "INSERT INTO session_group_members(group_session_id, source_session_id, ordinal, offset_ms)
             VALUES (?, ?, ?, ?)",
        )
        .bind(group)
        .bind(source)
        .bind(ordinal as i64)
        .bind(offset)
        .execute(pool)
        .await
        .unwrap();
    }
    group
}

#[tokio::test]
async fn group_pins_protect_cross_source_ranges_and_skip_the_gap() {
    let (dir, pool) = setup().await;
    let a = session(&pool, 1_000_000).await;
    let b = session(&pool, 1_002_000).await;
    segment(&pool, dir.path(), a, "a.flv", 0, Some(1000), 10).await;
    let (tail, tail_path) = segment(&pool, dir.path(), b, "b.flv", 0, None, 10).await;
    let group = group(&pool, &[(a, 0), (b, 2000)]).await;
    let mut conn = pool.acquire().await.unwrap();
    pin(&mut conn, "clip:group", group, 900, 2100)
        .await
        .unwrap();
    assert_eq!(pins(&pool, a).await, [1]);
    assert_eq!(pins(&pool, b).await, [1]);
    let stored: (i64, i64, i64) = sqlx::query_as(
        "SELECT session_id, from_ms, to_ms FROM segment_pins WHERE owner = 'clip:group'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored, (group, 900, 2100), "引用保留合并场次坐标");

    pin(&mut conn, "clip:group", group, 1500, 1600)
        .await
        .unwrap();
    assert_eq!(pins(&pool, a).await, [0]);
    assert_eq!(pins(&pool, b).await, [0]);
    pin(&mut conn, "clip:group", group, 2000, 4000)
        .await
        .unwrap();
    finish(&pool, tail, &tail_path, 1000, SegmentState::Finished).await;
    segment(&pool, dir.path(), b, "b-next.flv", 1000, None, 10).await;
    assert_eq!(pins(&pool, b).await, [1, 1], "来源的新分段也应用组引用");
    assert!(unpin(&mut conn, "clip:group").await.unwrap());
    assert_eq!(pins(&pool, b).await, [0, 0]);
}

#[tokio::test]
async fn group_and_source_retention_each_protect_the_real_files() {
    let (dir, pool) = setup().await;
    let now = now_ms();
    let a = session(&pool, now - 10_000).await;
    let b = session(&pool, now - 5_000).await;
    let (id, path) = segment(&pool, dir.path(), a, "kept.flv", 0, Some(1000), 10).await;
    let group = group(&pool, &[(a, 0), (b, 5000)]).await;
    set_session_retention(&pool, group, Some(now + HOUR))
        .await
        .unwrap();
    assert_eq!(
        remove(&retention(&pool, 0), &[&path]).await.unwrap(),
        [Disposal::Deferred]
    );
    assert_eq!(sweep_pending(&pool, now).await.unwrap(), 0);
    set_session_retention(&pool, a, Some(now + 2 * HOUR))
        .await
        .unwrap();
    set_session_retention(&pool, group, None).await.unwrap();
    assert_eq!(sweep_pending(&pool, now + HOUR).await.unwrap(), 0);
    assert!(path.exists(), "取消组保留不取消来源保留");
    assert_eq!(sweep_pending(&pool, now + 2 * HOUR).await.unwrap(), 1);
    assert_eq!(state(&pool, id).await, "deleted");
    assert!(gone(&path));
}

#[tokio::test]
async fn low_disk_orders_group_retention_with_other_references() {
    let (dir, pool) = setup().await;
    let a = session(&pool, 1_000_000).await;
    let b = session(&pool, 2_000_000).await;
    let c = session(&pool, 3_000_000).await;
    let (_, kept) = segment(&pool, dir.path(), a, "kept.flv", 0, Some(1000), 1000).await;
    let (_, unreferenced) = segment(&pool, dir.path(), c, "later.flv", 0, Some(1000), 1000).await;
    let group = group(&pool, &[(a, 0), (b, 2000)]).await;
    set_session_retention(&pool, group, Some(i64::MAX))
        .await
        .unwrap();
    // Synthetic free-space probe requires exactly one deletion.
    let mut probes = 0;
    let deleted = enforce_free_space(&pool, 1, now_ms(), |_| {
        probes += 1;
        Ok(if probes == 1 { 0 } else { 1 })
    })
    .await
    .unwrap();
    assert_eq!(deleted, 1);
    assert!(kept.exists() && gone(&unreferenced));
}

#[tokio::test]
async fn deletion_keeps_files_when_the_retention_database_is_unavailable() {
    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    let (_, video) = segment(&pool, dir.path(), s, "a.flv", 0, Some(1000), 10).await;
    let xml = video.with_extension("xml");
    pool.close().await;
    assert!(remove(&retention(&pool, 0), &[&video, &xml]).await.is_err());
    assert!(video.exists());
    assert!(xml.exists());
    assert!(index::index_path(&video).exists());
}

#[tokio::test]
async fn deletion_keeps_pinned_files_when_deferring_the_delete_fails() {
    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    let (id, video) = segment(&pool, dir.path(), s, "a.flv", 0, Some(1000), 10).await;
    let xml = video.with_extension("xml");
    let mut conn = pool.acquire().await.unwrap();
    pin(&mut conn, "marker:test", s, 0, 1000).await.unwrap();
    drop(conn);
    sqlx::query(
        "CREATE TRIGGER fail_pending_delete BEFORE UPDATE OF state ON segments
         WHEN NEW.state = 'pending_delete'
         BEGIN SELECT RAISE(FAIL, 'retention update failed'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(remove(&retention(&pool, 0), &[&video, &xml]).await.is_err());
    assert!(video.exists());
    assert!(xml.exists());
    assert!(index::index_path(&video).exists());
    assert_eq!(state(&pool, id).await, "finished");
}

#[tokio::test]
async fn pins_follow_time_ranges_including_the_live_tail() {
    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    segment(&pool, dir.path(), s, "a.flv", 0, Some(1000), 10).await;
    segment(&pool, dir.path(), s, "b.flv", 1000, Some(2000), 10).await;
    let (c, c_path) = segment(&pool, dir.path(), s, "c.flv", 2000, None, 10).await;
    let mut conn = pool.acquire().await.unwrap();

    pin(&mut conn, "marker:1", s, 500, 1500).await.unwrap();
    assert_eq!(pins(&pool, s).await, vec![1, 1, 0]);
    // 伸进仍在录的尾部：还没结束的分段算到无穷远
    pin(&mut conn, "marker:2", s, 1800, 9000).await.unwrap();
    assert_eq!(pins(&pool, s).await, vec![1, 2, 1]);
    // 同一个引用方再登记是改区间，不重复计数；起止写反了也一样
    pin(&mut conn, "marker:1", s, 2600, 2500).await.unwrap();
    assert_eq!(pins(&pool, s).await, vec![0, 1, 2]);

    // 尾部之后新写出来的分段落在 marker:2 的区间里，同样被引用
    finish(&pool, c, &c_path, 3000, SegmentState::Finished).await;
    segment(&pool, dir.path(), s, "d.flv", 3000, None, 10).await;
    assert_eq!(pins(&pool, s).await, vec![0, 1, 2, 1]);

    assert!(unpin(&mut conn, "marker:2").await.unwrap());
    assert_eq!(pins(&pool, s).await, vec![0, 0, 1, 0]);
    assert!(!unpin(&mut conn, "marker:2").await.unwrap());
    // 区间端点正好落在分段边界：只算后一段
    pin(&mut conn, "marker:3", s, 1000, 1000).await.unwrap();
    assert_eq!(pins(&pool, s).await, vec![0, 1, 1, 0]);
}

#[tokio::test]
async fn pin_moves_between_sessions_and_accepts_a_transaction() {
    let (dir, pool) = setup().await;
    let s1 = session(&pool, 1_000_000).await;
    segment(&pool, dir.path(), s1, "a.flv", 0, Some(1000), 10).await;
    store::close_session(&pool, s1, 1_001_000).await.unwrap();
    let s2 = session(&pool, 9_000_000).await;
    segment(&pool, dir.path(), s2, "b.flv", 0, Some(1000), 10).await;

    let mut tx = pool.begin().await.unwrap();
    pin(&mut tx, "clip:1", s1, 0, 100).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(pins(&pool, s1).await, vec![0]);

    let mut tx = pool.begin().await.unwrap();
    pin(&mut tx, "clip:1", s1, 0, 100).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(pins(&pool, s1).await, vec![1]);

    let mut conn = pool.acquire().await.unwrap();
    pin(&mut conn, "clip:1", s2, 0, 100).await.unwrap();
    assert_eq!(pins(&pool, s1).await, vec![0]);
    assert_eq!(pins(&pool, s2).await, vec![1]);
}

/// 保留期为 0、没有引用：`rm` 与以前完全一样，立即删视频、弹幕和索引；分段行标 `deleted`。
#[tokio::test]
async fn unreferenced_segments_are_removed_immediately_without_retention() {
    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    let (a, a_path) = segment(&pool, dir.path(), s, "a.flv", 0, Some(1000), 10).await;
    let xml = a_path.with_extension("xml");
    let untracked = dir.path().join("old.flv");
    std::fs::write(&untracked, b"v").unwrap();
    std::fs::write(index::index_path(&untracked), b"i").unwrap();

    let outcome = remove(&retention(&pool, 0), &[&a_path, &xml, &untracked])
        .await
        .unwrap();

    assert_eq!(
        outcome,
        vec![Disposal::Deleted, Disposal::Untracked, Disposal::Untracked]
    );
    assert!(gone(&a_path) && !xml.exists() && gone(&untracked));
    assert_eq!(state(&pool, a).await, "deleted");
    assert_eq!(
        sweep_pending(&pool, now_ms() + 1000 * HOUR).await.unwrap(),
        0
    );
}

/// 同一份后处理配置，给不给数据库结果相同：不用工作台、保留期 0 的用户行为不变。
#[tokio::test]
async fn rm_step_matches_legacy_behaviour_when_retention_is_off() {
    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    let (_, tracked) = segment(&pool, dir.path(), s, "a.flv", 0, Some(1000), 10).await;
    let legacy = dir.path().join("legacy.flv");
    std::fs::write(&legacy, b"v").unwrap();
    std::fs::write(index::index_path(&legacy), b"i").unwrap();
    std::fs::write(legacy.with_extension("xml"), b"d").unwrap();
    let rm = [HookStep::Remove("rm".into())];

    process_video(
        &[&tracked, &tracked.with_extension("xml")],
        &rm,
        Some(&Retention::after_upload(pool.clone(), &Config::default())),
    )
    .await
    .unwrap();
    process_video(&[&legacy, &legacy.with_extension("xml")], &rm, None)
        .await
        .unwrap();

    for path in [&tracked, &legacy] {
        assert!(gone(path) && !path.with_extension("xml").exists());
    }
    // 删不掉（文件已不在）时照旧报错
    assert!(
        process_video(&[&legacy], &rm, Some(&retention(&pool, 0)))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn retention_period_defers_until_the_sweeper_runs_after_expiry() {
    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    let (a, a_path) = segment(&pool, dir.path(), s, "a.flv", 0, Some(1000), 10).await;
    let xml = a_path.with_extension("xml");
    let before = now_ms();

    let outcome = remove(&retention(&pool, 24 * HOUR), &[&a_path, &xml])
        .await
        .unwrap();

    assert_eq!(outcome, vec![Disposal::Deferred, Disposal::Deferred]);
    let (state, _, delete_after, danmaku) = row(&pool, a).await;
    assert_eq!(state, "pending_delete");
    let delete_after = delete_after.unwrap();
    assert!(delete_after >= before + 24 * HOUR && delete_after <= now_ms() + 24 * HOUR);
    assert_eq!(danmaku.as_deref(), Some(path_string(&xml).as_str()));
    assert!(a_path.exists() && xml.exists() && index::index_path(&a_path).exists());

    assert_eq!(sweep_pending(&pool, delete_after - 1).await.unwrap(), 0);
    assert!(a_path.exists());
    assert_eq!(sweep_pending(&pool, delete_after).await.unwrap(), 1);
    assert!(gone(&a_path) && !xml.exists());
    assert_eq!(
        super::super::store::session_segments(&pool, s)
            .await
            .unwrap()[0]
            .state,
        SegmentState::Deleted
    );
}

#[tokio::test]
async fn pinned_segments_wait_for_the_last_reference() {
    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    let (a, a_path) = segment(&pool, dir.path(), s, "a.flv", 0, Some(1000), 10).await;
    let (b, b_path) = segment(&pool, dir.path(), s, "b.flv", 1000, Some(2000), 10).await;
    let mut conn = pool.acquire().await.unwrap();
    pin(&mut conn, "marker:1", s, 200, 300).await.unwrap();
    pin(&mut conn, "clip:1", s, 100, 900).await.unwrap();

    let outcome = remove(&retention(&pool, 0), &[&a_path, &b_path])
        .await
        .unwrap();
    assert_eq!(outcome, vec![Disposal::Deferred, Disposal::Deleted]);
    assert_eq!(row(&pool, a).await.2, None, "只等引用，不按时间等");
    assert!(a_path.exists() && gone(&b_path));
    assert_eq!(state(&pool, b).await, "deleted");

    let later = now_ms() + 1000 * HOUR;
    unpin(&mut conn, "marker:1").await.unwrap();
    assert_eq!(sweep_pending(&pool, later).await.unwrap(), 0);
    assert!(a_path.exists());
    unpin(&mut conn, "clip:1").await.unwrap();
    assert_eq!(sweep_pending(&pool, now_ms()).await.unwrap(), 1);
    assert!(gone(&a_path));
    assert!(
        a_path.with_extension("xml").exists(),
        "弹幕文件不在这次 rm 的列表里，也没有记在分段上，不删"
    );
    assert_eq!(state(&pool, a).await, "deleted");
}

fn new_marker(at_ms: i64, lookback_ms: i64, lookahead_ms: i64) -> NewMarker {
    NewMarker {
        at_ms,
        label: String::new(),
        color: None,
        created_by: None,
        created_at: 1,
        lookback_ms,
        lookahead_ms,
    }
}

/// 标记覆盖的分段在后处理 `rm` 时推迟删除；改名不动引用，改时间 / 范围时引用跟着换分段，
/// 删掉标记后下一轮清理删除。没被标记的分段照常立即删。
#[tokio::test]
async fn marked_footage_waits_for_the_marker() {
    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    let (a, a_path) = segment(&pool, dir.path(), s, "a.flv", 0, Some(60_000), 10).await;
    let (b, b_path) = segment(&pool, dir.path(), s, "b.flv", 60_000, Some(120_000), 10).await;
    let (c, c_path) = segment(&pool, dir.path(), s, "c.flv", 120_000, Some(180_000), 10).await;
    let rm = [HookStep::Remove("rm".into())];
    let after_upload = Retention::after_upload(pool.clone(), &Config::default());

    // 100 s 处的标记，默认带前 60 s：盖住 a 的尾巴和 b
    let marker = markers::insert(&pool, s, &new_marker(100_000, 60_000, 0))
        .await
        .unwrap();
    process_video(&[&a_path, &b_path, &c_path], &rm, Some(&after_upload))
        .await
        .unwrap();
    assert!(a_path.exists() && b_path.exists(), "被标记的分段不能立即删");
    assert_eq!(state(&pool, a).await, "pending_delete");
    assert_eq!(state(&pool, b).await, "pending_delete");
    assert!(gone(&c_path), "没被标记的分段照常立即删");
    assert_eq!(state(&pool, c).await, "deleted");
    assert_eq!(pins(&pool, s).await, vec![1, 1, 0]);

    let renamed = MarkerChanges {
        label: Some("团战".into()),
        ..Default::default()
    };
    markers::update(&pool, s, marker.id, &renamed)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pins(&pool, s).await, vec![1, 1, 0], "改名不动引用");

    let narrower = MarkerChanges {
        lookback_ms: Some(10_000),
        ..Default::default()
    };
    markers::update(&pool, s, marker.id, &narrower)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pins(&pool, s).await, vec![0, 1, 0]);
    assert_eq!(sweep_pending(&pool, now_ms()).await.unwrap(), 1);
    assert!(gone(&a_path) && b_path.exists());

    // 挪到仍在录的尾部，区间伸进还没写出来的时间：之后开出来的分段同样被引用
    let (d, d_path) = segment(&pool, dir.path(), s, "d.flv", 180_000, None, 10).await;
    let moved = MarkerChanges {
        at_ms: Some(200_000),
        lookahead_ms: Some(120_000),
        ..Default::default()
    };
    markers::update(&pool, s, marker.id, &moved)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pins(&pool, s).await, vec![0, 0, 0, 1]);
    assert_eq!(sweep_pending(&pool, now_ms()).await.unwrap(), 1);
    assert!(gone(&b_path) && d_path.exists());
    finish(&pool, d, &d_path, 240_000, SegmentState::Finished).await;
    let (e, e_path) = segment(&pool, dir.path(), s, "e.flv", 240_000, None, 10).await;
    assert_eq!(pins(&pool, s).await, vec![0, 0, 0, 1, 1]);
    finish(&pool, e, &e_path, 300_000, SegmentState::Finished).await;
    process_video(&[&d_path, &e_path], &rm, Some(&after_upload))
        .await
        .unwrap();
    assert_eq!(state(&pool, d).await, "pending_delete");
    assert_eq!(state(&pool, e).await, "pending_delete");

    assert!(markers::delete(&pool, s, marker.id).await.unwrap());
    assert_eq!(pins(&pool, s).await, vec![0; 5]);
    assert_eq!(sweep_pending(&pool, now_ms()).await.unwrap(), 2);
    assert!(gone(&d_path) && gone(&e_path));
    assert_eq!(state(&pool, e).await, "deleted");
}

#[tokio::test]
async fn keep_this_session_holds_segments_until_retain_until() {
    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    let (a, a_path) = segment(&pool, dir.path(), s, "a.flv", 0, Some(1000), 10).await;
    let until = now_ms() + HOUR;
    assert!(set_session_retention(&pool, s, Some(until)).await.unwrap());
    assert!(
        !set_session_retention(&pool, 999, Some(until))
            .await
            .unwrap()
    );

    assert_eq!(
        remove(&retention(&pool, 0), &[&a_path]).await.unwrap(),
        vec![Disposal::Deferred]
    );
    assert_eq!(sweep_pending(&pool, until - 1).await.unwrap(), 0);
    assert_eq!(sweep_pending(&pool, until).await.unwrap(), 1);
    assert_eq!(state(&pool, a).await, "deleted");

    // 取消保留后，下一轮清理就删
    let (b, b_path) = segment(&pool, dir.path(), s, "b.flv", 1000, Some(2000), 10).await;
    set_session_retention(&pool, s, Some(i64::MAX))
        .await
        .unwrap();
    remove(&retention(&pool, 0), &[&b_path]).await.unwrap();
    assert_eq!(sweep_pending(&pool, now_ms()).await.unwrap(), 0);
    set_session_retention(&pool, s, None).await.unwrap();
    assert_eq!(sweep_pending(&pool, now_ms()).await.unwrap(), 1);
    assert_eq!(state(&pool, b).await, "deleted");
}

/// 过滤删除和关段几乎同时发生：删除点先处理、关段事件后落库时，删除点定下的状态不被覆盖。
#[tokio::test]
async fn late_close_event_keeps_the_deletion_decision() {
    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    let (a, a_path) = segment(&pool, dir.path(), s, "a.flv", 0, None, 10).await;
    let (b, b_path) = segment(&pool, dir.path(), s, "b.flv", 5000, None, 10).await;
    let mut conn = pool.acquire().await.unwrap();
    pin(&mut conn, "marker:1", s, 100, 200).await.unwrap();

    let filter = Retention::without_delay(pool.clone());
    assert_eq!(
        remove(&filter, &[&a_path]).await.unwrap(),
        vec![Disposal::Deferred]
    );
    finish(&pool, a, &a_path, 1000, SegmentState::Deleted).await;
    assert_eq!(state(&pool, a).await, "pending_delete");

    unpin(&mut conn, "marker:1").await.unwrap();
    assert_eq!(
        remove(&filter, &[&b_path]).await.unwrap(),
        vec![Disposal::Deleted]
    );
    finish(&pool, b, &b_path, 6000, SegmentState::Missing).await;
    assert_eq!(state(&pool, b).await, "deleted");
}

/// 反过来：关段事件（带 `discard`）先落库、删除点后到，保留中的场次仍然推迟删除。
#[tokio::test]
async fn filtered_segment_closed_first_still_honours_retain_until() {
    let (dir, pool) = setup().await;
    let t0 = now_ms();
    let s = session(&pool, t0).await;
    set_session_retention(&pool, s, Some(t0 + HOUR))
        .await
        .unwrap();
    let recorder = SessionRecorder::spawn(
        pool.clone(),
        SessionTarget {
            session_id: s,
            streamer_id: 1,
            bytes: None,
        },
        None,
    );
    let handle = recorder.handle();
    let path = dir.path().join("tiny.flv");
    std::fs::write(&path, vec![0u8; 10]).unwrap();
    handle.run_started_at(t0);
    handle.opened_at(&path, t0);
    handle.closed_at(
        &path,
        t0 + 100,
        ClosedSegment {
            discard: true,
            ..Default::default()
        },
    );
    recorder.finish().await;

    let id: i64 = sqlx::query_scalar("SELECT id FROM segments WHERE session_id = ?")
        .bind(s)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state(&pool, id).await, "finished");
    assert_eq!(
        remove(&Retention::without_delay(pool.clone()), &[&path])
            .await
            .unwrap(),
        vec![Disposal::Deferred]
    );
    assert!(path.exists());
    assert_eq!(state(&pool, id).await, "pending_delete");
}

/// 过滤删除在关段时立即触发，这时分段行可能还是 `.part` 路径（stream-gears 关段后才改名）。
/// 删除点等录制器处理完关段再查，保留中的场次仍然推迟，行与盘上一致。
#[tokio::test]
async fn filter_deletion_waits_for_the_recorder_to_rename_the_part_file() {
    let (dir, pool) = setup().await;
    let t0 = now_ms();
    let s = session(&pool, t0).await;
    set_session_retention(&pool, s, Some(t0 + HOUR))
        .await
        .unwrap();
    let recorder = SessionRecorder::spawn(
        pool.clone(),
        SessionTarget {
            session_id: s,
            streamer_id: 1,
            bytes: None,
        },
        None,
    );
    let handle = recorder.handle();
    let part = dir.path().join("tiny.flv.part");
    let path = dir.path().join("tiny.flv");
    std::fs::write(&part, vec![0u8; 10]).unwrap();
    handle.run_started_at(t0);
    handle.opened_at(&part, t0);
    std::fs::rename(&part, &path).unwrap();
    handle.closed_at(
        &path,
        t0 + 100,
        ClosedSegment {
            discard: true,
            ..Default::default()
        },
    );
    let validator =
        FileValidator::new(1000, true).with_retention(Retention::without_delay(pool.clone()));
    assert!(validator.validate(&path, handle.settled()).is_err());

    let deferred = "SELECT id FROM segments WHERE session_id = ? AND state = 'pending_delete'";
    for _ in 0..200 {
        let found: Option<i64> = sqlx::query_scalar(deferred)
            .bind(s)
            .fetch_optional(&pool)
            .await
            .unwrap();
        if found.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    recorder.finish().await;
    let id: i64 = sqlx::query_scalar("SELECT id FROM segments WHERE session_id = ?")
        .bind(s)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state(&pool, id).await, "pending_delete");
    assert!(path.exists());
    let stored: String = sqlx::query_scalar("SELECT path FROM segments WHERE id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(Path::new(&stored), path);
}

/// 录制中边写边建索引的分段被过滤删除：删除点不碰索引任务手上的 `.idx`，索引任务关段时存的
/// 那一份由录制器在 `sync` 之后删掉，不留孤儿文件。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_segment_being_indexed_leaves_no_orphan_index() {
    let (dir, pool) = setup().await;
    let t0 = now_ms();
    let s = session(&pool, t0).await;
    let tap = index::live::spawn();
    let recorder = SessionRecorder::spawn(
        pool.clone(),
        SessionTarget {
            session_id: s,
            streamer_id: 1,
            bytes: None,
        },
        Some(tap.clone()),
    );
    let handle = recorder.handle();
    let ts = build_ts(0, 300, false, false);
    let path = dir.path().join("tiny.ts");
    std::fs::write(&path, &ts.bytes).unwrap();
    handle.run_started_at(t0);
    handle.opened_at(&path, t0);
    let file = tap.open(&path);
    let half = ts.bytes.len() / 2;
    file.bytes(0, &Bytes::copy_from_slice(&ts.bytes[..half]));
    tap.sync().await;
    assert!(index::live::is_live(&path));
    while sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM segments WHERE session_id = ?")
        .bind(s)
        .fetch_one(&pool)
        .await
        .unwrap()
        == 0
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    assert_eq!(
        remove(&Retention::without_delay(pool.clone()), &[&path])
            .await
            .unwrap(),
        vec![Disposal::Deleted]
    );
    file.bytes(half as u64, &Bytes::copy_from_slice(&ts.bytes[half..]));
    file.closed(ts.bytes.len() as u64);
    handle.closed_at(
        &path,
        t0 + 10_000,
        ClosedSegment {
            discard: true,
            ..Default::default()
        },
    );
    recorder.finish().await;

    assert!(!index::live::is_live(&path));
    assert!(!path.exists());
    assert!(!index::index_path(&path).exists(), "孤儿 .idx");
    let row: String = sqlx::query_scalar("SELECT state FROM segments WHERE session_id = ?")
        .bind(s)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row, "deleted");
}

/// 清理任务和水位兜底跳过索引任务还没处理完的分段，下一轮再删。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sweeper_waits_for_the_index_task() {
    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    let (a, a_path) = segment(&pool, dir.path(), s, "a.ts", 0, Some(1000), 10).await;
    let mut conn = pool.acquire().await.unwrap();
    pin(&mut conn, "marker:1", s, 0, 10).await.unwrap();
    remove(&retention(&pool, 0), &[&a_path]).await.unwrap();
    assert_eq!(state(&pool, a).await, "pending_delete");
    unpin(&mut conn, "marker:1").await.unwrap();

    let tap = index::live::spawn();
    let file = tap.open(&a_path);
    tap.sync().await;
    assert_eq!(sweep_pending(&pool, now_ms()).await.unwrap(), 0);
    assert_eq!(
        enforce_free_space(&pool, u64::MAX, now_ms(), |_| Ok(0))
            .await
            .unwrap(),
        0
    );
    assert!(a_path.exists());

    file.closed(0);
    tap.sync().await;
    assert!(!index::live::is_live(&a_path));
    assert_eq!(sweep_pending(&pool, now_ms()).await.unwrap(), 1);
    assert!(gone(&a_path));
}

#[tokio::test]
async fn mv_moves_the_index_and_updates_segment_paths() {
    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    let (a, a_path) = segment(&pool, dir.path(), s, "a.flv", 0, Some(1000), 10).await;
    let xml = a_path.with_extension("xml");
    sqlx::query("UPDATE segments SET danmaku_path = ? WHERE id = ?")
        .bind(path_string(&xml))
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
    let target = dir.path().join("archive");
    let mv = HookStep::Move {
        mv: target.display().to_string(),
    };

    mv.execute_with_retention(&[&a_path, &xml], Some(&retention(&pool, 0)))
        .await
        .unwrap();

    let moved_video = target.join("a.flv");
    let row = &store::session_segments(&pool, s).await.unwrap()[0];
    assert_eq!(row.path, path_string(&moved_video));
    assert_eq!(
        row.index_path.as_deref(),
        Some(path_string(&index::index_path(&moved_video)).as_str())
    );
    assert_eq!(
        row.danmaku_path.as_deref(),
        Some(path_string(&target.join("a.xml")).as_str())
    );
    assert_eq!(row.state, SegmentState::Finished);
    assert!(gone(&a_path) && !xml.exists());
    assert_eq!(
        std::fs::read(index::index_path(&moved_video)).unwrap(),
        b"idx"
    );

    // 搬走之后再 rm，按新路径找到分段
    remove(&retention(&pool, 0), &[&moved_video]).await.unwrap();
    assert_eq!(state(&pool, a).await, "deleted");
}

/// 外部 ffmpeg / streamlink 的分段路径带 `./`，库里存的是规范化后的写法；后处理按 `./` 路径
/// 删除或搬移时仍要认出这个分段。
#[tokio::test]
async fn dot_prefixed_paths_from_post_processing_find_the_segment() {
    let (_guard, dir) = crate::server::workbench::tests::dot_prefixed_dir();
    let (_db, pool) = setup().await;
    let t0 = 1_000_000;
    let s = session(&pool, t0).await;
    let recorder = SessionRecorder::spawn(
        pool.clone(),
        SessionTarget {
            session_id: s,
            streamer_id: 1,
            bytes: None,
        },
        None,
    );
    let handle = recorder.handle();
    let part = dir.join("x.flv.part");
    std::fs::write(&part, b"video").unwrap();
    handle.opened_at(&part, t0);
    let video = dir.join("x.flv");
    std::fs::rename(&part, &video).unwrap();
    let xml = dir.join("x.xml");
    std::fs::write(&xml, b"<i></i>").unwrap();
    handle.closed_at(
        &video,
        t0 + 1000,
        ClosedSegment {
            danmaku_path: Some(xml.clone()),
            ..Default::default()
        },
    );
    recorder.finish().await;
    let rows = store::session_segments(&pool, s).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].path.starts_with("./"), "{}", rows[0].path);

    let outcome = remove(&retention(&pool, HOUR), &[&video, &xml])
        .await
        .unwrap();
    assert_eq!(outcome, vec![Disposal::Deferred, Disposal::Deferred]);
    assert!(video.exists() && xml.exists());
    assert_eq!(state(&pool, rows[0].id).await, "pending_delete");

    let archive = dir.join("archive");
    std::fs::create_dir(&archive).unwrap();
    let moved_video = archive.join("x.flv");
    std::fs::rename(&video, &moved_video).unwrap();
    moved(Some(&pool), &video, &moved_video).await;
    let row = &store::session_segments(&pool, s).await.unwrap()[0];
    assert_eq!(row.path, path_string(&moved_video));
    assert!(!row.path.starts_with("./"), "{}", row.path);
}

/// 可用空间 = 容量 - 目录里还在的文件大小。
fn fake_disk(capacity: u64) -> impl FnMut(&Path) -> io::Result<u64> {
    move |dir: &Path| {
        let used: u64 = std::fs::read_dir(dir)?
            .filter_map(|e| e.ok()?.metadata().ok())
            .map(|m| m.len())
            .sum();
        Ok(capacity.saturating_sub(used))
    }
}

#[tokio::test]
async fn low_disk_deletes_unreferenced_oldest_first_and_never_the_live_segment() {
    let (dir, pool) = setup().await;
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    const MB: usize = 1 << 20;
    // 场次 1（最早）：录制中的分段最旧，其后一段被引用，再一段没被引用
    let s1 = session(&pool, 1_000_000).await;
    let (live, live_path) = segment(&pool, &disk, s1, "s1-live.flv", 0, None, 10 * MB).await;
    let (pinned, pinned_path) = segment(
        &pool,
        &disk,
        s1,
        "s1-pinned.flv",
        60_000,
        Some(120_000),
        10 * MB,
    )
    .await;
    let (old, old_path) = segment(
        &pool,
        &disk,
        s1,
        "s1-old.flv",
        120_000,
        Some(180_000),
        10 * MB,
    )
    .await;
    // 场次 2（更晚）：两段都没被引用，其中一段已在等保留期
    let s2 = session(&pool, 5_000_000).await;
    let (newer, newer_path) = segment(&pool, &disk, s2, "s2-a.flv", 0, Some(60_000), 10 * MB).await;
    let (newest, newest_path) =
        segment(&pool, &disk, s2, "s2-b.flv", 60_000, Some(120_000), 10 * MB).await;
    remove(&retention(&pool, 24 * HOUR), &[&newest_path])
        .await
        .unwrap();
    // 没有分段记录的文件不碰
    let untracked = disk.join("untracked.flv");
    std::fs::write(&untracked, vec![0u8; 10 * MB]).unwrap();
    let mut conn = pool.acquire().await.unwrap();
    pin(&mut conn, "clip:1", s1, 70_000, 80_000).await.unwrap();
    assert_eq!(
        row(&pool, live).await.1,
        1,
        "引用伸到录制中的分段上也不删它"
    );
    // 容量 70 MB，用了约 60 MB，要求至少 25 MB 可用：得删两段
    let capacity = 70 * MB as u64;
    let deleted = enforce_free_space(&pool, 25 * MB as u64, now_ms(), fake_disk(capacity))
        .await
        .unwrap();
    assert_eq!(deleted, 2);
    assert!(gone(&old_path) && gone(&newer_path));
    assert_eq!(state(&pool, old).await, "deleted");
    assert_eq!(state(&pool, newer).await, "deleted");
    assert!(
        pinned_path.exists() && newest_path.exists() && live_path.exists() && untracked.exists()
    );

    // 还不够时才动被引用的，录制中的始终不删
    let deleted = enforce_free_space(&pool, 60 * MB as u64, now_ms(), fake_disk(capacity))
        .await
        .unwrap();
    assert_eq!(deleted, 2);
    assert!(gone(&newest_path) && gone(&pinned_path));
    assert_eq!(state(&pool, pinned).await, "deleted");
    assert_eq!(state(&pool, newest).await, "deleted");
    assert!(live_path.exists() && untracked.exists());
    assert_eq!(state(&pool, live).await, "recording");
}

#[tokio::test]
async fn low_disk_order_counts_kept_sessions_as_referenced() {
    let (dir, pool) = setup().await;
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    let s1 = session(&pool, 1_000_000).await;
    let (_, kept) = segment(&pool, &disk, s1, "kept.flv", 0, Some(1000), 1000).await;
    set_session_retention(&pool, s1, Some(i64::MAX))
        .await
        .unwrap();
    let s2 = session(&pool, 2_000_000).await;
    let (_, later) = segment(&pool, &disk, s2, "later.flv", 0, Some(1000), 1000).await;
    // 两段各约 1 KB，容量 2500 B、要求 600 B 可用：删一段就够
    let deleted = enforce_free_space(&pool, 600, now_ms(), fake_disk(2500))
        .await
        .unwrap();
    assert_eq!(deleted, 1);
    assert!(kept.exists() && gone(&later));
}

/// 默认配置（保留期 0、不设水位）下清理任务什么都不删。
#[tokio::test]
async fn default_config_sweep_touches_nothing() {
    let (dir, pool) = setup().await;
    let config = Config::default();
    assert_eq!(config.retention_hours, 0);
    assert_eq!(config.min_free_space, None);
    let s = session(&pool, 1_000_000).await;
    let (a, a_path) = segment(&pool, dir.path(), s, "a.flv", 0, Some(1000), 10).await;
    sweep_once(&pool, config.min_free_space).await.unwrap();
    assert!(a_path.exists());
    assert_eq!(state(&pool, a).await, "finished");
}

#[test]
fn available_space_reports_the_current_disk() {
    assert!(available_space(Path::new(".")).unwrap() > 0);
}

#[tokio::test]
async fn render_sources_survive_low_disk_and_remove_until_worker_finishes() {
    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    let (id, path) = segment(&pool, dir.path(), s, "render.flv", 0, Some(1000), 1000).await;
    let jid: i64 = sqlx::query_scalar("INSERT INTO render_jobs(session_id,state,phase,spec_json,created_at,updated_at) VALUES(?,'running','encoding','{}',0,0) RETURNING id")
        .bind(s).fetch_one(&pool).await.unwrap();
    sqlx::query("INSERT INTO render_sources(job_id,segment_id) VALUES(?,?)")
        .bind(jid)
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        enforce_free_space(&pool, 10_000, now_ms(), |_| Ok(0))
            .await
            .unwrap(),
        0
    );
    assert!(path.exists());
    let result = remove(&Retention::without_delay(pool.clone()), &[path.as_path()])
        .await
        .unwrap();
    assert_eq!(result, vec![Disposal::Deferred]);
    assert_eq!(sweep_pending(&pool, now_ms()).await.unwrap(), 0);
    sqlx::query("UPDATE render_jobs SET state='failed' WHERE id=?")
        .bind(jid)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(sweep_pending(&pool, now_ms()).await.unwrap(), 1);
    assert!(!path.exists());
}

#[tokio::test]
async fn low_disk_preserves_exporting_clips_and_active_auto_clip_including_group_members() {
    let (dir, pool) = setup().await;
    let s_clip = session(&pool, 1_000_000).await;
    let s_group_clip = session(&pool, 2_000_000).await;
    let s_ac = session(&pool, 3_000_000).await;
    let s_group_ac = session(&pool, 4_000_000).await;

    let (_, clip_seg) = segment(&pool, dir.path(), s_clip, "clip.flv", 0, Some(1000), 1000).await;
    let (_, group_clip_seg) = segment(
        &pool,
        dir.path(),
        s_group_clip,
        "group-clip.flv",
        0,
        Some(1000),
        1000,
    )
    .await;
    let (_, ac_seg) = segment(&pool, dir.path(), s_ac, "ac.flv", 0, Some(1000), 1000).await;
    let (_, group_ac_seg) = segment(
        &pool,
        dir.path(),
        s_group_ac,
        "group-ac.flv",
        0,
        Some(1000),
        1000,
    )
    .await;

    let g_clip = group(&pool, &[(s_group_clip, 0)]).await;
    let g_ac = group(&pool, &[(s_group_ac, 0)]).await;

    let mut conn = pool.acquire().await.unwrap();
    pin(&mut conn, "clip:direct", s_clip, 0, 1000)
        .await
        .unwrap();
    pin(&mut conn, "clip:group", g_clip, 0, 1000).await.unwrap();
    pin(&mut conn, "autoclip-job:1", s_ac, 0, i64::MAX)
        .await
        .unwrap();
    pin(&mut conn, "autoclip-job:2", g_ac, 0, i64::MAX)
        .await
        .unwrap();
    drop(conn);

    sqlx::query(
        "INSERT INTO clips (session_id, in_ms, out_ms, title, state, created_at, updated_at)
         VALUES (?1, 0, 1000, 'c1', 'exporting', 1, 1),
                (?2, 0, 1000, 'c2', 'exporting', 1, 1)",
    )
    .bind(s_clip)
    .bind(g_clip)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO auto_clip_jobs (session_id, trigger, state, not_before, created_at)
         VALUES (?1, 'manual', 'queued', 0, 1),
                (?2, 'auto', 'running', 0, 1)",
    )
    .bind(s_ac)
    .bind(g_ac)
    .execute(&pool)
    .await
    .unwrap();

    // 即使磁盘可用空间为 0、水位上限极大（进入 referenced = 1 淘汰阶段），也不能删正在导出切片或活跃自动切片的分段
    assert_eq!(
        enforce_free_space(&pool, u64::MAX, now_ms(), |_| Ok(0))
            .await
            .unwrap(),
        0
    );
    for p in [&clip_seg, &group_clip_seg, &ac_seg, &group_ac_seg] {
        assert!(p.exists(), "{} 被误删", p.display());
    }

    // 任务结束后恢复可淘汰状态
    sqlx::query("UPDATE clips SET state = 'ready'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE auto_clip_jobs SET state = 'done'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        enforce_free_space(&pool, u64::MAX, now_ms(), |_| Ok(0))
            .await
            .unwrap(),
        4
    );
    for p in [&clip_seg, &group_clip_seg, &ac_seg, &group_ac_seg] {
        assert!(gone(p));
    }
}

#[tokio::test]
async fn clip_export_expands_segment_pins_immediately_upon_computing_plan() {
    use crate::server::workbench::clips::{
        self, Mode, NewClip, State as ClipState, export::ClipExports,
    };
    use crate::server::workbench::index::tests::build_flv;

    let (dir, pool) = setup().await;
    let s = session(&pool, 1_000_000).await;
    // build_flv(0, 100, 25, None)：关键帧在 0 / 1000 / 2000 / 3000 ms，段长 3965 ms
    let flv1 = build_flv(0, 100, 25, None);
    let flv2 = build_flv(5_000_000, 100, 25, None);
    let seg1_path = dir.path().join("seg1.flv");
    let seg2_path = dir.path().join("seg2.flv");
    std::fs::write(&seg1_path, &flv1.bytes).unwrap();
    std::fs::write(&seg2_path, &flv2.bytes).unwrap();

    let id1 = store::insert_segment(&pool, s, &path_string(&seg1_path), "flv", 0, 0)
        .await
        .unwrap();
    finish(&pool, id1, &seg1_path, 3965, SegmentState::Finished).await;
    let id2 = store::insert_segment(&pool, s, &path_string(&seg2_path), "flv", 3965, 0)
        .await
        .unwrap();
    finish(&pool, id2, &seg2_path, 7930, SegmentState::Finished).await;

    // 选 [500, 3500]：新建时仅覆盖 seg1，但算出计划后 cut_in_ms = 0, cut_out_ms = 3965 触及 seg2 边界
    let clip = clips::insert(
        &pool,
        s,
        &NewClip {
            marker_id: None,
            in_ms: 500,
            out_ms: 3500,
            title: "expand".into(),
            created_by: None,
            created_at: 1,
        },
    )
    .await
    .unwrap();
    assert_eq!(pins(&pool, s).await, vec![1, 0]);

    // 用同名文件挡住输出目录创建，使导出在 plan::resolve 之后、quick_cut / finish_export 之前失败退出，
    // 验证 plan 算完当下就已经把外扩区间写进 segment_pins（而不是等到 finish_export）
    let clips_root = dir.path().join("clips");
    std::fs::create_dir_all(&clips_root).unwrap();
    let blocker = clips_root.join(s.to_string());
    std::fs::write(&blocker, b"block-dir").unwrap();

    let exports = Arc::new(ClipExports::new(pool.clone(), &clips_root));
    let exporting = clips::begin_export(&pool, clip.id, Mode::Quick, 2)
        .await
        .unwrap()
        .unwrap();
    exports.start(exporting);
    for _ in 0..300 {
        if clips::get(&pool, clip.id).await.unwrap().unwrap().state != ClipState::Exporting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let failed = clips::get(&pool, clip.id).await.unwrap().unwrap();
    assert_eq!(failed.state, ClipState::Failed);
    let pinned_range: (i64, i64) =
        sqlx::query_as("SELECT from_ms, to_ms FROM segment_pins WHERE owner = ?")
            .bind(clips::pin_owner(clip.id))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pinned_range, (0, 3965));
    assert_eq!(pins(&pool, s).await, vec![1, 1]);
}

#[cfg(windows)]
#[tokio::test]
async fn locked_first_part_does_not_strand_later_uploaded_parts() {
    use std::os::windows::fs::OpenOptionsExt;
    let (dir, pool) = setup().await;
    let sid = session(&pool, now_ms()).await;
    let (a, first) = segment(&pool, dir.path(), sid, "locked.flv", 0, Some(1), 10).await;
    let (b, second) = segment(&pool, dir.path(), sid, "next.flv", 1, Some(2), 10).await;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&first)
        .unwrap();
    let xml = first.with_extension("xml");
    let xml2 = second.with_extension("xml");
    let result = remove(&retention(&pool, 0), &[&first, &xml, &second, &xml2]).await;
    assert!(result.is_err(), "仍需向调用方报告占用");
    assert_eq!(state(&pool, a).await, "pending_delete");
    assert!(xml.exists());
    assert_eq!(
        state(&pool, b).await,
        "deleted",
        "后面的分段不能因前一个被锁而永久遗留"
    );
    assert!(!second.exists() && !xml2.exists());
    drop(lock);
    sweep_pending(&pool, now_ms() + 1000).await.unwrap();
    assert!(!first.exists() && !xml.exists());
}
