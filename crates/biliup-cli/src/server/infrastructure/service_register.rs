use crate::LogHandle;
use crate::server::common::room_metadata::spawn_room_cover_refresh;
use crate::server::common::system_stats::SystemMonitor;
use crate::server::common::upload_observation::UploadObservations;
use crate::server::config::Config;
use crate::server::core::download_manager::DownloadManager;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::context::Worker;
use crate::server::infrastructure::models::live_streamer::LiveStreamer;
use crate::server::infrastructure::models::upload_streamer::UploadStreamer;
use crate::server::services::douyu_keeper::DouyuCookieKeeper;
use crate::server::vod::VodDownloadManager;
use crate::server::workbench::clips::export::ClipExports;
use crate::server::workbench::clips::publish::queue::{BiliBackend, ClipPublisher};
use crate::server::workbench::renders::RenderJobs;
use axum::extract::FromRef;
use biliup::client::StatelessClient;
use biliup::downloader::live::builtin_plugins;
use error_stack::Report;
use error_stack::fmt::ColorMode;
use std::sync::{Arc, RwLock};
use tracing::info;

/// 切片产物的目录（相对工作目录）。
pub const CLIPS_DIR: &str = "clips";
/// 原素材的录后合成产物及图片资产目录。
pub use crate::server::common::processing::OUTPUT_DIR as RENDERS_DIR;

/// 服务注册器
/// 负责管理应用程序中的各种服务实例，包括数据库连接池、工作器、下载管理器等
#[derive(FromRef, Clone)]
pub struct ServiceRegister {
    /// 数据库连接池
    pub pool: ConnectionPool,
    /// 下载管理器列表
    pub managers: Arc<DownloadManager>,
    /// 全局配置
    pub config: Arc<RwLock<Config>>,
    /// HTTP客户端
    pub client: StatelessClient,

    pub log_handle: LogHandle,

    /// 控制台首页的系统状态采样（CPU / 内存 / 磁盘 / 网速），随服务启停
    pub system: Arc<SystemMonitor>,
    /// 切片导出任务（产物在工作目录下的 `clips/`）
    pub clips: Arc<ClipExports>,
    /// 录后合成任务；与精确剪和自动遮挡共用转码并发限制。
    pub renders: Arc<RenderJobs>,

    /// 切片发布队列（同一时间只传一个稿件；任务只在内存里）
    pub publisher: Arc<ClipPublisher>,
    pub upload_observations: Arc<UploadObservations>,
    /// 本机斗鱼登录 Cookie 的持久化续期与运行时读取。
    pub douyu_keeper: Arc<DouyuCookieKeeper>,
    /// 多平台通用视频 (VOD) 持久化下载管理器。
    pub vod: Arc<VodDownloadManager>,
    /// 房间封面的后台刷新任务，与服务一起停止。
    pub room_cover_refresh: Option<Arc<tokio::task::JoinHandle<()>>>,
}

/// 简单的服务容器，负责管理API端点通过axum扩展获取的各种服务
impl ServiceRegister {
    /// 创建新的服务注册器实例
    ///
    /// # 参数
    /// * `pool` - 数据库连接池
    /// * `config` - 全局配置
    /// * `actor_handle` - Actor处理器
    /// * `download_manager` - 下载管理器列表
    pub async fn new(
        pool: ConnectionPool,
        config: Arc<RwLock<Config>>,
        download_manager: DownloadManager,
        log_handle: LogHandle,
    ) -> Self {
        Report::set_color_mode(ColorMode::None);
        info!("initializing utility services...");
        // 创建默认的HTTP客户端
        let client = StatelessClient::default();

        info!("utility services initialized, building feature services...");

        // download_manager.push(DownloadManager::new(YY::new(), actor_handle.clone()));
        for plugin in builtin_plugins() {
            download_manager.add_plugin(plugin).await;
        }

        let clips = Arc::new(ClipExports::new(pool.clone(), CLIPS_DIR));
        let renders = Arc::new(RenderJobs::new(pool.clone(), RENDERS_DIR));
        if let Err(error) = renders.initialize().await {
            tracing::warn!(%error, "录后合成任务恢复失败");
        }
        let upload_observations = download_manager.upload_observations();
        if let Err(error) = upload_observations.initialize().await {
            upload_observations.monitor_error(&error.to_string());
        }
        let publisher = Arc::new(
            ClipPublisher::new(
                pool.clone(),
                clips.clone(),
                Arc::new(BiliBackend::new(config.clone(), client.clone())),
            )
            .with_renders(renders.clone())
            .with_observations(upload_observations.clone()),
        );
        publisher.spawn();

        let douyu_keeper = DouyuCookieKeeper::new(pool.clone(), config.clone());
        if douyu_keeper.initialize().await.is_err() {
            tracing::warn!("斗鱼续期状态恢复失败，将在后台重试");
        }

        let vod = Arc::new(VodDownloadManager::new(pool.clone(), config.clone()));
        if let Err(error) = vod.initialize().await {
            tracing::warn!(%error, "VOD 下载任务恢复失败");
        }

        info!("feature services successfully initialized!");
        let managers = Arc::new(download_manager);
        let room_cover_refresh = Some(Arc::new(spawn_room_cover_refresh(&managers, pool.clone())));
        ServiceRegister {
            clips,
            renders,
            publisher,
            upload_observations,
            douyu_keeper,
            vod,
            room_cover_refresh,
            pool,
            managers,
            config: config.clone(),
            client,
            log_handle,
            system: SystemMonitor::spawn(config),
        }
    }

    pub fn worker(
        &self,
        live_streamer: LiveStreamer,
        upload_streamer: Option<UploadStreamer>,
    ) -> Worker {
        Worker::new(
            live_streamer,
            upload_streamer,
            self.config.clone(),
            self.client.clone(),
        )
        .with_douyu_keeper(self.douyu_keeper.clone())
        .with_upload_observations(self.upload_observations.clone())
    }

    pub async fn cleanup(&self) {
        if let Some(task) = &self.room_cover_refresh {
            task.abort();
        }
        self.renders.shutdown().await;
        self.vod.shutdown().await;
        self.douyu_keeper.stop();
        self.managers.cleanup().await;
        self.upload_observations.flush().await;
    }
}

// impl FromRef<ServiceRegister> for ConnectionPool {
//     fn from_ref(app_state: &ServiceRegister) -> ConnectionPool {
//         app_state.pool.clone()
//     }
// }
