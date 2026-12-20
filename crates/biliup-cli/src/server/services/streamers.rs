use crate::server::common::live_image::validate_public_http_url;
use crate::server::core::download_manager::DownloadManager;
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::context::{Stage, WorkerStatus};
use crate::server::infrastructure::models::live_streamer::{InsertLiveStreamer, LiveStreamer};
use crate::server::infrastructure::repositories::{del_streamer, get_upload_config};
use crate::server::infrastructure::service_register::ServiceRegister;
use error_stack::{Report, ResultExt};
use ormlite::{Insert, Model};
use tracing::info;

/// 新增主播失败的原因
#[derive(Debug)]
pub enum AddStreamerError {
    /// 直播间地址无效、指向本机/内网或没有插件支持；不会写入数据库
    UnsupportedUrl,
    /// 落库或调度出错
    Internal(Report<AppError>),
}

impl From<Report<AppError>> for AddStreamerError {
    fn from(report: Report<AppError>) -> Self {
        AddStreamerError::Internal(report)
    }
}

async fn is_supported_streamer_url(services: &ServiceRegister, url: &str) -> bool {
    if validate_public_http_url(url).is_err() {
        return false;
    }
    services.managers.plugin_for(url).await.is_some()
}

/// 新增主播并加入监控
pub async fn add_streamer(
    services: &ServiceRegister,
    streamer: InsertLiveStreamer,
) -> Result<LiveStreamer, AddStreamerError> {
    let url = streamer.url.clone();
    if !is_supported_streamer_url(services, &url).await {
        info!("not supported url: {}", url);
        return Err(AddStreamerError::UnsupportedUrl);
    }
    let live_streamers = streamer
        .insert(&services.pool)
        .await
        .change_context(AppError::Unknown)?;
    let upload_config = match get_upload_config(&services.pool, live_streamers.id).await {
        Ok(cfg) => cfg,
        Err(err) => {
            let _ = del_streamer(&services.pool, live_streamers.id).await;
            return Err(AddStreamerError::Internal(err));
        }
    };
    let Some(_) = services
        .managers
        .add_room(services.worker(live_streamers.clone(), upload_config))
        .await
    else {
        let _ = del_streamer(&services.pool, live_streamers.id).await;
        info!("not supported url: {}", url);
        return Err(AddStreamerError::UnsupportedUrl);
    };

    info!(url = url, "successfully inserted new live streamers");
    Ok(live_streamers)
}

/// 整体覆盖保存主播，并用新设置重建它的监控。暂停状态独立于表单保存，重建时恢复。
pub async fn update_streamer(
    services: &ServiceRegister,
    streamer: LiveStreamer,
) -> AppResult<LiveStreamer> {
    let _edit = services.managers.lock_room_edit(streamer.id).await;
    if !is_supported_streamer_url(services, &streamer.url).await {
        info!("not supported url: {}", streamer.url);
        error_stack::bail!(AppError::Custom("Not supported url".into()));
    }
    let streamer = streamer
        .update_all_fields(&services.pool)
        .await
        .change_context(AppError::Unknown)?;

    let id = streamer.id;
    let paused = services
        .managers
        .get_room_by_id(id)
        .await
        .is_some_and(|worker| {
            matches!(
                *worker.downloader_status.read().unwrap(),
                WorkerStatus::Pause
            )
        });
    services.managers.del_room(id).await;

    let upload_config = get_upload_config(&services.pool, id).await?;

    let worker = services.worker(streamer.clone(), upload_config);
    if paused {
        worker
            .change_status(Stage::Download, WorkerStatus::Pause)
            .await;
    }
    services
        .managers
        .add_room(worker)
        .await
        .ok_or(AppError::Unknown)?;

    info!(id = id, paused, "successfully update live streamers");
    Ok(streamer)
}

/// 停止监控并删除主播，返回删掉的主播
pub async fn delete_streamer(
    pool: &ConnectionPool,
    managers: &DownloadManager,
    id: i64,
) -> AppResult<LiveStreamer> {
    let _edit = managers.lock_room_edit(id).await;
    managers.del_room(id).await;

    let live_streamers = del_streamer(pool, id).await?;
    info!(id = live_streamers.id, url = %live_streamers.url, "successfully deleted live streamer");
    Ok(live_streamers)
}

/// 暂停或恢复主播的监控：暂停中的恢复，其他状态（包括正在录制）一律暂停。
/// 主播不在监控里时什么也不做。
pub async fn toggle_pause(managers: &DownloadManager, id: i64) -> AppResult<()> {
    set_monitor_pause(managers, id, None, None)
        .await
        .map(|_| ())
}

/// A stop command may be delivered more than once. Check identity and desired state under the
/// same room lock as edits and release; retrying a stop must never resume the recording.
pub(crate) async fn set_monitor_pause(
    managers: &DownloadManager,
    id: i64,
    url: Option<&str>,
    desired: Option<bool>,
) -> AppResult<bool> {
    let _edit = managers.lock_room_edit(id).await;
    let worker = managers.get_room_by_id(id).await;
    if let Some(w) = worker {
        if url.is_some_and(|url| w.live_streamer.url != url) {
            return Ok(false);
        }
        let worker_status = w.downloader_status.read().unwrap().clone();
        if desired == Some(matches!(worker_status, WorkerStatus::Pause)) {
            return Ok(true);
        }
        managers
            .persist_pause(id, !matches!(worker_status, WorkerStatus::Pause))
            .await?;
        match worker_status {
            WorkerStatus::Pause => {
                w.change_status(Stage::Download, WorkerStatus::Idle).await;
                managers.resume_room(id).await;
                info!(url=?&w.live_streamer.url, "successfully start live streamers");
            }
            WorkerStatus::Working(_) | WorkerStatus::Pending | WorkerStatus::Idle => {
                w.change_status(Stage::Download, WorkerStatus::Pause).await;
                managers.make_waker(id).await;
                info!(url=?&w.live_streamer.url, "successfully pause live streamers");
            }
        };
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::common::system_stats::SystemMonitor;
    use crate::server::config::Config;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::workbench::clips::export::ClipExports;
    use crate::server::workbench::clips::publish::queue::{BiliBackend, ClipPublisher};
    use async_trait::async_trait;
    use biliup::client::StatelessClient;
    use biliup::downloader::live::{LivePlugin, LiveRequest, LiveResult, LiveStatus};
    use std::sync::{Arc, RwLock};
    use std::time::Duration;
    use tokio::sync::{Semaphore, mpsc};
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::reload;

    /// 只认 `https://stuck.example/` 的平台；检测时把房间地址报给测试，然后一直不返回，
    /// 房间停在「检测中」，状态不会被监控循环改动
    struct StuckPlatform {
        probed: mpsc::UnboundedSender<String>,
    }

    #[async_trait]
    impl LivePlugin for StuckPlatform {
        fn name(&self) -> &'static str {
            "stuck"
        }

        fn matches(&self, url: &str) -> bool {
            url.starts_with("https://stuck.example/")
        }

        async fn check_stream(&self, request: LiveRequest) -> LiveResult<LiveStatus> {
            let _ = self.probed.send(request.url);
            std::future::pending().await
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        services: ServiceRegister,
        probed: mpsc::UnboundedReceiver<String>,
        probe_gate: Option<Arc<Semaphore>>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Some(gate) = &self.probe_gate {
                gate.close();
            }
        }
    }

    /// 只装了 [`StuckPlatform`] 的服务，不会向任何真实平台发请求
    async fn fixture() -> Fixture {
        fixture_with_probe_gate(None).await
    }

    async fn fixture_with_probe_gate(probe_gate: Option<Arc<Semaphore>>) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let config = Config::default();
        let managers = DownloadManager::new(config.pool1_size, config.pool2_size, pool.clone());
        if let Some(gate) = &probe_gate {
            managers.set_probe_gate(gate.clone());
        }
        let (probed_tx, probed) = mpsc::unbounded_channel();
        managers
            .add_plugin(Arc::new(StuckPlatform { probed: probed_tx }))
            .await;
        let (_layer, log_handle) = reload::Layer::new(EnvFilter::new("info"));
        let config = Arc::new(RwLock::new(config));
        let client = StatelessClient::default();
        let clips = Arc::new(ClipExports::new(pool.clone(), dir.path().join("clips")));
        let publisher = Arc::new(ClipPublisher::new(
            pool.clone(),
            clips.clone(),
            Arc::new(BiliBackend::new(config.clone(), client.clone())),
        ));
        let services = ServiceRegister {
            upload_observations: managers.upload_observations(),
            room_cover_refresh: None,
            renders: Arc::new(crate::server::workbench::renders::RenderJobs::new(
                pool.clone(),
                dir.path().join("renders"),
            )),
            douyu_keeper: crate::server::services::douyu_keeper::DouyuCookieKeeper::new(
                pool.clone(),
                config.clone(),
            ),
            vod: Arc::new(crate::server::vod::VodDownloadManager::new(
                pool.clone(),
                config.clone(),
            )),
            clips,
            publisher,
            pool,
            managers: Arc::new(managers),
            system: SystemMonitor::spawn(config.clone()),
            config,
            client,
            log_handle,
        };
        Fixture {
            _dir: dir,
            services,
            probed,
            probe_gate,
        }
    }

    fn insert(url: &str) -> InsertLiveStreamer {
        serde_json::from_value(serde_json::json!({ "url": url, "remark": "原备注" })).unwrap()
    }

    async fn saved(pool: &ConnectionPool, id: i64) -> Option<LiveStreamer> {
        LiveStreamer::select()
            .where_("id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .unwrap()
    }

    async fn saved_pause(pool: &ConnectionPool, id: i64) -> bool {
        sqlx::query_scalar("SELECT recording_paused FROM livestreamers WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn restart(f: &mut Fixture) {
        let pool =
            ConnectionManager::new_pool(f._dir.path().join("data.sqlite3").to_str().unwrap())
                .await
                .unwrap();
        let managers = DownloadManager::new(1, 1, pool.clone());
        f.probe_gate.as_ref().unwrap().close();
        let gate = Arc::new(Semaphore::new(0));
        managers.set_probe_gate(gate.clone());
        f.probe_gate = Some(gate);
        let (probed_tx, probed) = mpsc::unbounded_channel();
        managers
            .add_plugin(Arc::new(StuckPlatform { probed: probed_tx }))
            .await;
        f.services.managers = Arc::new(managers);
        f.services.pool = pool;
        f.probed = probed;
        for streamer in LiveStreamer::select()
            .fetch_all(&f.services.pool)
            .await
            .unwrap()
        {
            f.services
                .managers
                .add_room(f.services.worker(streamer, None))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn pause_and_resume_survive_restart_without_affecting_other_rooms() {
        let gate = Arc::new(Semaphore::new(0));
        let mut f = fixture_with_probe_gate(Some(gate.clone())).await;
        let first = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();
        let other = add_streamer(&f.services, insert("https://stuck.example/2"))
            .await
            .unwrap();
        assert!(!saved_pause(&f.services.pool, first.id).await);
        toggle_pause(&f.services.managers, first.id).await.unwrap();
        assert!(saved_pause(&f.services.pool, first.id).await);
        assert!(!saved_pause(&f.services.pool, other.id).await);

        restart(&mut f).await;
        let room = f.services.managers.get_room_by_id(first.id).await.unwrap();
        assert!(matches!(
            *room.downloader_status.read().unwrap(),
            WorkerStatus::Pause
        ));
        // Only the unpaused room may enter the first check after restart.
        f.probe_gate.as_ref().unwrap().add_permits(1);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), f.probed.recv())
                .await
                .unwrap(),
            Some(other.url)
        );
        assert!(matches!(
            *room.downloader_status.read().unwrap(),
            WorkerStatus::Pause
        ));

        toggle_pause(&f.services.managers, first.id).await.unwrap();
        assert!(!saved_pause(&f.services.pool, first.id).await);
        restart(&mut f).await;
        let room = f.services.managers.get_room_by_id(first.id).await.unwrap();
        assert!(matches!(
            *room.downloader_status.read().unwrap(),
            WorkerStatus::Idle
        ));
    }

    #[tokio::test]
    async fn a_failed_pause_save_keeps_the_runtime_state_unchanged() {
        let mut f = fixture_with_probe_gate(Some(Arc::new(Semaphore::new(0)))).await;
        let row = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();
        let room = f.services.managers.get_room_by_id(row.id).await.unwrap();
        sqlx::query("ALTER TABLE livestreamers DROP COLUMN recording_paused")
            .execute(&f.services.pool)
            .await
            .unwrap();
        assert!(toggle_pause(&f.services.managers, row.id).await.is_err());
        assert!(matches!(
            *room.downloader_status.read().unwrap(),
            WorkerStatus::Idle
        ));
        assert!(f.probed.try_recv().is_err());
    }

    #[tokio::test]
    async fn adding_a_streamer_saves_it_and_starts_monitoring() {
        let mut f = fixture().await;
        let added = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .expect("支持的地址应添加成功");

        assert_eq!(
            saved(&f.services.pool, added.id).await.unwrap().url,
            "https://stuck.example/1"
        );
        let room = f.services.managers.get_room_by_id(added.id).await;
        assert_eq!(room.unwrap().live_streamer.url, "https://stuck.example/1");
        let probed = tokio::time::timeout(Duration::from_secs(5), f.probed.recv())
            .await
            .expect("新房间应很快轮到检测");
        assert_eq!(probed.as_deref(), Some("https://stuck.example/1"));
    }

    /// 不支持或指向内网/非 http(s) 的地址报 `UnsupportedUrl`，且绝不写入数据库
    #[tokio::test]
    async fn unsupported_or_private_urls_are_rejected_without_persisting_rows() {
        let f = fixture().await;
        // 即使启用了匹配任意 http(s) 的 General 插件，本机/内网/云元数据地址依然必须在落库前拦截
        f.services
            .managers
            .add_plugin(Arc::new(biliup::downloader::live::General::new()))
            .await;

        for bad_url in [
            "ftp://stuck.example/1",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "http://127.0.0.1:8080/live",
            "http://localhost:8080/live",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/live",
            "http://192.168.1.1/live",
            "http://100.64.0.1/live",
            "http://[::1]:8080/live",
        ] {
            let result = add_streamer(&f.services, insert(bad_url)).await;
            assert!(
                matches!(result, Err(AddStreamerError::UnsupportedUrl)),
                "expected UnsupportedUrl for {bad_url}, got {result:?}"
            );
        }

        let f_no_general = fixture().await;
        let unknown =
            add_streamer(&f_no_general.services, insert("https://unknown.example/1")).await;
        assert!(
            matches!(unknown, Err(AddStreamerError::UnsupportedUrl)),
            "{unknown:?}"
        );

        for pool in [&f.services.pool, &f_no_general.services.pool] {
            let rows = LiveStreamer::select().fetch_all(pool).await.unwrap();
            assert!(
                rows.is_empty(),
                "被拒绝的地址绝不应写入 livestreamers: {rows:?}"
            );
        }
        assert!(f.services.managers.get_rooms().await.is_empty());
        assert!(f_no_general.services.managers.get_rooms().await.is_empty());
    }

    #[tokio::test]
    async fn updating_a_streamer_to_an_unsupported_or_private_url_keeps_saved_row_and_monitor() {
        let f = fixture().await;
        let added = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();

        for bad_url in [
            "https://unknown.example/1",
            "ftp://stuck.example/1",
            "http://127.0.0.1:8080/internal",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal",
        ] {
            let edited = LiveStreamer {
                url: bad_url.to_string(),
                remark: "被篡改备注".to_string(),
                ..added.clone()
            };
            assert!(
                update_streamer(&f.services, edited).await.is_err(),
                "更新为非法地址应被拒绝: {bad_url}"
            );
            let persisted = saved(&f.services.pool, added.id).await.unwrap();
            assert_eq!(persisted.url, "https://stuck.example/1");
            assert_eq!(persisted.remark, "原备注");
            let room = f.services.managers.get_room_by_id(added.id).await.unwrap();
            assert_eq!(room.live_streamer.url, "https://stuck.example/1");
        }
    }

    #[tokio::test]
    async fn updating_a_streamer_rebuilds_its_room_with_the_new_settings() {
        let f = fixture().await;
        let added = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();

        let edited = LiveStreamer {
            remark: "新备注".to_string(),
            ..added.clone()
        };
        let updated = update_streamer(&f.services, edited).await.unwrap();

        assert_eq!(updated.remark, "新备注");
        assert_eq!(
            saved(&f.services.pool, added.id).await.unwrap().remark,
            "新备注"
        );
        let rooms = f.services.managers.get_rooms().await;
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0].live_streamer.remark, "新备注");
    }

    /// 保存设置不能清掉暂停状态，改个备注后仍保持暂停。
    #[tokio::test]
    async fn updating_a_paused_streamer_keeps_it_paused() {
        let probe_gate = Arc::new(Semaphore::new(0));
        let mut f = fixture_with_probe_gate(Some(probe_gate.clone())).await;
        let added = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();
        probe_gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), f.probed.recv())
            .await
            .expect("新房间应很快轮到检测");
        let managers = &f.services.managers;
        toggle_pause(managers, added.id).await.unwrap();

        let edited = LiveStreamer {
            remark: "新备注".to_string(),
            ..added.clone()
        };
        update_streamer(&f.services, edited).await.unwrap();

        let room = managers.get_room_by_id(added.id).await.unwrap();
        assert_eq!(room.live_streamer.remark, "新备注");
        assert!(saved_pause(&f.services.pool, added.id).await);
        let status = || room.downloader_status.read().unwrap().clone();
        assert!(
            matches!(status(), WorkerStatus::Pause),
            "重建后仍应暂停，实际是 {:?}",
            status()
        );
        // 恢复照常可用
        toggle_pause(managers, added.id).await.unwrap();
        assert!(matches!(status(), WorkerStatus::Idle));
        probe_gate.add_permits(1);
        let restarted = tokio::time::timeout(Duration::from_secs(5), f.probed.recv())
            .await
            .expect("恢复应重新开始检测");
        assert_eq!(restarted.as_deref(), Some(added.url.as_str()));
        assert!(matches!(status(), WorkerStatus::Pending));
    }

    #[tokio::test]
    async fn pause_waiting_on_a_replaced_room_applies_to_its_new_worker() {
        let f = fixture().await;
        let row = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();
        let managers = &f.services.managers;
        let guard = managers.lock_room_edit(row.id).await;
        let edited = LiveStreamer {
            override_cfg: Some(
                serde_json::from_value(serde_json::json!({
                    "mesio_media_proxy": "http://127.0.0.1:3128"
                }))
                .unwrap(),
            ),
            ..row.clone()
        };
        let update = update_streamer(&f.services, edited);
        let pause = set_monitor_pause(managers, row.id, Some(&row.url), Some(true));
        let retry = set_monitor_pause(managers, row.id, Some(&row.url), Some(true));
        tokio::pin!(update, pause, retry);
        // Poll each acquisition once, in order, while the stable room lock is held.
        assert!(futures::poll!(&mut update).is_pending());
        assert!(futures::poll!(&mut pause).is_pending());
        assert!(futures::poll!(&mut retry).is_pending());
        drop(guard);
        let (updated, paused, retried) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(update, pause, retry)
        })
        .await
        .unwrap();
        updated.unwrap();
        assert!(paused.unwrap() && retried.unwrap());
        let room = managers.get_room_by_id(row.id).await.unwrap();
        assert!(matches!(
            *room.downloader_status.read().unwrap(),
            WorkerStatus::Pause
        ));
        assert!(saved_pause(&f.services.pool, row.id).await);
    }

    #[tokio::test]
    async fn fleet_release_rechecks_the_url_after_an_edit() {
        let f = fixture_with_probe_gate(Some(Arc::new(Semaphore::new(0)))).await;
        let row = add_streamer(&f.services, insert("https://stuck.example/old"))
            .await
            .unwrap();
        let other = add_streamer(&f.services, insert("https://stuck.example/other"))
            .await
            .unwrap();
        let managers = &f.services.managers;
        let guard = managers.lock_room_edit(row.id).await;
        let edited = LiveStreamer {
            url: "https://stuck.example/new".into(),
            ..row.clone()
        };
        let update = update_streamer(&f.services, edited);
        let release = managers.release_if_idle(row.id, Some(&row.url));
        tokio::pin!(update, release);
        assert!(futures::poll!(&mut update).is_pending());
        assert!(futures::poll!(&mut release).is_pending());
        let other_worker = managers.get_room_by_id(other.id).await.unwrap();
        // A pending edit/release must not hold up a different room.
        tokio::time::timeout(Duration::from_secs(5), toggle_pause(managers, other.id))
            .await
            .unwrap()
            .unwrap();
        drop(guard);
        let (updated, released) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(update, release)
        })
        .await
        .unwrap();
        let updated = updated.unwrap();
        assert!(!released);
        assert!(
            !set_monitor_pause(managers, row.id, Some(&row.url), Some(true))
                .await
                .unwrap()
        );
        assert!(!saved_pause(&f.services.pool, row.id).await);
        assert!(managers.release_if_idle(row.id, Some(&updated.url)).await);
        assert!(saved(&f.services.pool, row.id).await.is_none());
        assert!(managers.get_room_by_id(row.id).await.is_none());
        assert!(Arc::ptr_eq(
            &other_worker,
            &managers.get_room_by_id(other.id).await.unwrap()
        ));
        assert!(saved_pause(&f.services.pool, other.id).await);
    }

    #[tokio::test]
    async fn deleting_a_streamer_stops_monitoring_and_removes_it() {
        let f = fixture().await;
        let added = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();

        let deleted = delete_streamer(&f.services.pool, &f.services.managers, added.id)
            .await
            .unwrap();

        assert_eq!(deleted.id, added.id);
        assert!(saved(&f.services.pool, added.id).await.is_none());
        assert!(f.services.managers.get_rooms().await.is_empty());
        assert!(
            delete_streamer(&f.services.pool, &f.services.managers, added.id)
                .await
                .is_err(),
            "删除不存在的主播应报错"
        );
    }

    #[tokio::test]
    async fn toggling_pause_alternates_between_paused_and_idle() {
        let probe_gate = Arc::new(Semaphore::new(0));
        let mut f = fixture_with_probe_gate(Some(probe_gate.clone())).await;
        let added = add_streamer(&f.services, insert("https://stuck.example/1"))
            .await
            .unwrap();
        probe_gate.add_permits(1);
        // 只放行首次检测；下一轮检测在 Idle 断言后才由测试放行。
        tokio::time::timeout(Duration::from_secs(5), f.probed.recv())
            .await
            .expect("新房间应很快轮到检测");
        let managers = &f.services.managers;
        let room = managers.get_room_by_id(added.id).await.unwrap();
        let status = || room.downloader_status.read().unwrap().clone();
        assert!(matches!(status(), WorkerStatus::Pending));

        toggle_pause(managers, added.id).await.unwrap();
        assert!(matches!(status(), WorkerStatus::Pause));

        toggle_pause(managers, added.id).await.unwrap();
        assert!(matches!(status(), WorkerStatus::Idle));
        probe_gate.add_permits(1);
        let restarted = tokio::time::timeout(Duration::from_secs(5), f.probed.recv())
            .await
            .expect("恢复应重新开始检测");
        assert_eq!(restarted.as_deref(), Some(added.url.as_str()));
        assert!(matches!(status(), WorkerStatus::Pending));

        toggle_pause(managers, added.id).await.unwrap();
        assert!(matches!(status(), WorkerStatus::Pause));

        // 不在监控里的主播什么也不做
        toggle_pause(managers, added.id + 1).await.unwrap();
    }
}
