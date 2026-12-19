use crate::server::common::download::DownloadTask;
use crate::server::common::recording_policy::Rejection;
use crate::server::common::upload_observation::UploadObservations;
use crate::server::common::util::Recorder;
use crate::server::config::Config;
use crate::server::core::downloader::DownloadConfig;
use crate::server::core::live::streamer_info;
use crate::server::core::slots::Slots;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::models::StreamerInfo;
use crate::server::infrastructure::models::live_streamer::LiveStreamer;
use crate::server::infrastructure::models::upload_streamer::UploadStreamer;
use crate::server::services::douyu_keeper::{DouyuCookieKeeper, apply_douyu_override};
use biliup::client::StatelessClient;
use biliup::downloader::live::LiveStream;
use core::fmt;
use std::sync::{Arc, RwLock};
use tokio::sync::watch;
use tracing::{error, info};

/// 应用程序上下文，包含工作器和扩展信息
#[derive(Debug, Clone)]
pub struct Context {
    pub(crate) download_end: Arc<crate::server::common::downloaded::SessionEnd>,
    id: i64,
    /// 工作器实例
    worker: Arc<Worker>,
    stream: LiveStream,
    streamer_info: StreamerInfo,
    pool: ConnectionPool,
}

impl Context {
    /// 创建新的上下文实例
    ///
    /// # 参数
    /// * `worker` - 工作器实例的Arc引用
    pub fn new(id: i64, worker: Arc<Worker>, pool: ConnectionPool, stream: LiveStream) -> Self {
        let mut streamer_info = streamer_info(&stream);
        streamer_info.id = id;
        Self {
            download_end: Arc::default(),
            id,
            worker,
            stream,
            streamer_info,
            pool,
        }
    }

    pub fn worker_id(&self) -> i64 {
        self.worker.id()
    }

    pub fn id(&self) -> i64 {
        self.id
    }

    pub(crate) fn worker(&self) -> &Arc<Worker> {
        &self.worker
    }

    pub fn live_streamer(&self) -> &LiveStreamer {
        self.worker.get_streamer()
    }

    pub fn stateless_client(&self) -> &StatelessClient {
        &self.worker.client
    }

    pub fn config(&self) -> Config {
        self.worker.get_config()
    }

    pub fn pool(&self) -> &ConnectionPool {
        &self.pool
    }

    pub(crate) fn upload_observations(&self) -> Option<&Arc<UploadObservations>> {
        self.worker.upload_observations.as_ref()
    }

    pub(crate) fn upload_slots(&self) -> Option<&Arc<Slots>> {
        self.worker.upload_slots.as_ref()
    }

    pub async fn change_status(&self, stage: Stage, status: WorkerStatus) {
        self.worker.change_status(stage, status).await;
    }

    pub fn status(&self, stage: Stage) -> WorkerStatus {
        match stage {
            Stage::Download => self.worker.downloader_status.read().unwrap().clone(),
            Stage::Upload => self.worker.uploader_status.read().unwrap().clone(),
        }
    }

    pub fn upload_config(&self) -> &Option<UploadStreamer> {
        self.worker.get_upload_config()
    }

    pub fn recorder(&self, streamer_info: StreamerInfo) -> Recorder {
        // 创建录制器
        Recorder::new(
            self.live_streamer()
                .filename_prefix
                .clone()
                .or(self.config().filename_prefix.clone()),
            streamer_info,
        )
    }

    pub fn live_stream(&self) -> &LiveStream {
        &self.stream
    }

    pub fn streamer_info(&self) -> &StreamerInfo {
        &self.streamer_info
    }

    pub fn download_config(
        &self,
        stream: &LiveStream,
        output_dir: &std::path::Path,
    ) -> DownloadConfig {
        let config = self.config();
        // 确定文件格式后缀
        let suffix = self
            .live_streamer()
            .format
            .clone()
            .unwrap_or_else(|| stream.suffix.to_string());
        let mut stream_info = streamer_info(stream);
        if stream.url == self.stream.url {
            stream_info.id = self.streamer_info.id;
        }
        DownloadConfig {
            // 流URL
            url: stream.raw_stream_url.to_string(),
            mesio_media_proxy: config.mesio_media_proxy,
            segment_time: config.segment_time,
            time_range: self.live_streamer().time_range.clone(),
            file_size: config.file_size,
            headers: stream.stream_headers.clone(),
            recorder: self.recorder(stream_info),
            output_dir: output_dir.to_owned(),
            suffix: suffix.trim().trim_start_matches('.').to_ascii_lowercase(),
            bytes_written: Default::default(),
            preview: Default::default(),
            index_tap: None,
        }
    }
}

/// 工作器结构体，管理单个主播的录制和上传任务
#[derive(Debug)]
pub struct Worker {
    /// 下载器状态
    pub downloader_status: RwLock<WorkerStatus>,
    /// 上传器状态
    pub uploader_status: RwLock<WorkerStatus>,
    /// 直播主播信息
    pub live_streamer: LiveStreamer,
    /// 上传配置（可选）
    pub upload_streamer: Option<UploadStreamer>,
    /// 全局配置
    config: Arc<RwLock<Config>>,
    douyu_keeper: Option<Arc<DouyuCookieKeeper>>,
    upload_observations: Option<Arc<UploadObservations>>,
    upload_slots: Option<Arc<Slots>>,
    /// HTTP客户端
    pub client: StatelessClient,
    /// 最近一次开播探测被录制策略挡下的原因，仅用于向界面解释「为什么没在录」。
    ///
    /// 不参与任何控制流。只存需要流信息才能判定的结论（如标题命中排除关键词）；
    /// 探测前就能判定的条件（如录制时间范围）由接口侧按当前时钟实时算，不会过期。
    last_rejection: RwLock<Option<Rejection>>,
    /// 暂停或替换工作器时取消正在进行的开播检测。
    monitor_changes: watch::Sender<()>,
}

impl Worker {
    /// 创建新的工作器实例
    ///
    /// # 参数
    /// * `live_streamer` - 直播主播信息
    /// * `upload_streamer` - 上传配置（可选）
    /// * `config` - 全局配置的Arc引用
    /// * `client` - HTTP客户端
    pub fn new(
        live_streamer: LiveStreamer,
        upload_streamer: Option<UploadStreamer>,
        config: Arc<RwLock<Config>>,
        client: StatelessClient,
    ) -> Self {
        Self {
            downloader_status: RwLock::new(Default::default()),
            uploader_status: Default::default(),
            live_streamer,
            upload_streamer,
            config,
            douyu_keeper: None,
            upload_observations: None,
            upload_slots: None,
            client,
            last_rejection: RwLock::new(None),
            monitor_changes: watch::channel(()).0,
        }
    }

    pub fn id(&self) -> i64 {
        self.live_streamer.id
    }

    pub fn with_douyu_keeper(mut self, keeper: Arc<DouyuCookieKeeper>) -> Self {
        self.douyu_keeper = Some(keeper);
        self
    }

    pub fn with_upload_observations(mut self, observations: Arc<UploadObservations>) -> Self {
        self.upload_observations = Some(observations);
        self
    }

    pub(crate) fn with_upload_slots(mut self, slots: Arc<Slots>) -> Self {
        self.upload_slots = Some(slots);
        self
    }

    /// 记录本轮开播探测的策略判定结果（`None` 表示未被挡下）。
    pub fn set_rejection(&self, rejection: Option<Rejection>) {
        *self.last_rejection.write().unwrap() = rejection;
    }

    /// 最近一次探测被挡下的原因。
    pub fn rejection(&self) -> Option<Rejection> {
        self.last_rejection.read().unwrap().clone()
    }

    pub(crate) fn monitor_changes(&self) -> watch::Receiver<()> {
        self.monitor_changes.subscribe()
    }

    /// 与暂停/恢复共用状态锁，避免已结束的旧检测在 spawn 后覆盖暂停状态。
    pub(crate) fn start_download(
        &self,
        task: Arc<DownloadTask>,
        monitor_changes: &watch::Receiver<()>,
    ) -> bool {
        let mut status = self.downloader_status.write().unwrap();
        if monitor_changes.has_changed().unwrap_or(true)
            || !matches!(*status, WorkerStatus::Pending)
        {
            return false;
        }
        *status = WorkerStatus::Working(task);
        true
    }

    /// 获取主播信息
    /// 返回当前工作器关联的直播主播信息
    pub fn get_streamer(&self) -> &LiveStreamer {
        &self.live_streamer
    }

    /// 获取上传配置
    /// 返回当前工作器的上传配置（如果存在）
    pub fn get_upload_config(&self) -> &Option<UploadStreamer> {
        &self.upload_streamer
    }

    /// 获取覆写配置
    /// 返回当前的配置副本
    pub fn get_config(&self) -> Config {
        let mut cfg = self.config.read().unwrap().clone();

        if let Some(cfg_p) = self.live_streamer.override_cfg.clone() {
            apply_douyu_override(&mut cfg, &cfg_p);
        }
        if let Some(keeper) = &self.douyu_keeper {
            keeper.resolve(&mut cfg);
        }
        cfg
    }

    /// 更改工作器状态
    ///
    /// # 参数
    /// * `stage` - 工作阶段（下载或上传）
    /// * `status` - 新的工作状态
    pub async fn change_status(&self, stage: Stage, status: WorkerStatus) {
        match stage {
            Stage::Download => {
                let task = {
                    let mut current = self.downloader_status.write().unwrap();
                    let task = if let WorkerStatus::Working(task) = &*current
                        && !matches!(status, WorkerStatus::Working(_))
                    {
                        Some(task.clone())
                    } else {
                        None
                    };
                    if matches!(status, WorkerStatus::Pause | WorkerStatus::Idle) {
                        self.monitor_changes.send_replace(());
                    }
                    *current = status;
                    task
                };

                if let Some(task) = task
                    && let Err(e) = task.stop().await
                {
                    error!(error = ?e, "Failed to stop downloader");
                }
            }
            Stage::Upload => {
                *self.uploader_status.write().unwrap() = status;
            }
        }
    }
}

pub fn find_worker(workers: &[Arc<Worker>], id: i64) -> Option<&Arc<Worker>> {
    workers.iter().find(|worker| worker.live_streamer.id == id)
}

impl Drop for Worker {
    /// 工作器销毁时的清理逻辑
    fn drop(&mut self) {
        info!("Dropping worker {}", self.live_streamer.id);
    }
}

impl PartialEq for Worker {
    /// 比较两个工作器是否相等（基于主播ID）
    fn eq(&self, other: &Self) -> bool {
        self.live_streamer.id == other.live_streamer.id
    }
}

impl Eq for Worker {}

/// 工作阶段枚举
#[derive(Debug)]
pub enum Stage {
    /// 下载阶段
    Download,
    /// 上传阶段
    Upload,
}

/// 工作器状态枚举
#[derive(Default, Clone)]
pub enum WorkerStatus {
    /// 正在工作
    Working(Arc<DownloadTask>),
    /// 等待中
    Pending,
    /// 空闲状态（默认）
    #[default]
    Idle,
    /// 下载暂停中
    Pause,
}

// 简单 Debug：打印状态名，忽略内部 downloader
impl fmt::Debug for WorkerStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            WorkerStatus::Working(_) => "Working",
            WorkerStatus::Pending => "Pending",
            WorkerStatus::Idle => "Idle",
            WorkerStatus::Pause => "Pause",
        };
        f.write_str(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::config::ConfigPatch;
    use crate::server::core::downloader::DownloaderType;
    use crate::server::core::downloader::sync_downloader::align_file_size;

    fn streamer_with_override(override_cfg: Option<ConfigPatch>) -> LiveStreamer {
        LiveStreamer {
            id: 1,
            url: "https://live.bilibili.com/1".into(),
            remark: "test".into(),
            filename_prefix: None,
            time_range: None,
            upload_streamers_id: None,
            format: None,
            override_cfg,
            preprocessor: None,
            segment_processor: None,
            downloaded_processor: None,
            postprocessor: None,
            opt_args: None,
            excluded_keywords: None,
        }
    }

    /// 复现：全局 file_size=100MB，主播覆写只选了 sync-downloader，
    /// 覆写经落库回传后 worker 取到的配置必须仍是 100MB，边录边传按 100MiB 切段。
    #[test]
    fn worker_config_keeps_global_file_size_when_override_never_set_it() {
        let global_size = 104_857_600u64;
        let config = Arc::new(RwLock::new(Config {
            file_size: Some(global_size),
            ..Config::default()
        }));
        // 与 WebUI 保存后的路径一致：反序列化 -> 落库序列化 -> 再反序列化
        let submitted: ConfigPatch =
            serde_json::from_str(r#"{"downloader":"sync-downloader"}"#).unwrap();
        let stored = serde_json::to_string(&submitted).unwrap();
        let loaded: ConfigPatch = serde_json::from_str(&stored).unwrap();

        let worker = Worker::new(
            streamer_with_override(Some(loaded)),
            None,
            config,
            StatelessClient::default(),
        );
        let effective = worker.get_config();

        assert_eq!(effective.downloader, Some(DownloaderType::SyncDownloader));
        assert_eq!(effective.file_size, Some(global_size));
        assert_eq!(
            align_file_size(effective.file_size),
            100 * 1024 * 1024,
            "边录边传应按全局 100MB（10MiB 对齐后 100MiB）切段，而不是 2GiB 默认值"
        );
    }
}
