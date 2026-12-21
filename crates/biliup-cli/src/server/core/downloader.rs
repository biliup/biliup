pub mod cover_downloader;
/// FFmpeg下载器实现
pub mod ffmpeg_downloader;
/// mesio（rust-srec）进程内下载 + 修复管线
pub mod mesio;
/// 纯 Rust 进程内点播下载器（移动端及无 yt-dlp 环境替代 yt-dlp）
pub mod native_vod;
/// Stream-gears下载器实现
pub mod stream_gears;
pub mod streamlink;
/// 边录边传（零落盘流式上传）
pub mod sync_downloader;
pub mod ws_expire;
pub mod ytdlp;

use crate::server::common::timerange;
use crate::server::common::util::{Recorder, parse_segment_time};
use crate::server::core::downloader::ffmpeg_downloader::FfmpegDownloader;
use crate::server::core::downloader::mesio::Mesio;
use crate::server::core::downloader::native_vod::NativeVodDownloader;
use crate::server::core::downloader::stream_gears::StreamGears;
use crate::server::core::downloader::streamlink::Streamlink;
use crate::server::core::downloader::sync_downloader::SyncDownloader;
use crate::server::core::downloader::ytdlp::YouTubeDownloader;
use crate::server::errors::{AppError, AppResult};
use async_trait::async_trait;
use biliup::downloader::index_tap::IndexTap;
use biliup::downloader::preview::PreviewHub;
use biliup::downloader::util::ByteCounter;
use danmaku_client::{DanmakuRecorder, RecorderConfig, RecorderHandle};
use error_stack::Report;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use tracing::warn;

/// 把 HTTP 请求头格式化成 FFmpeg `-headers` 接受的 `Key: Value\r\n` 串。
pub(crate) fn format_ffmpeg_headers(headers: &HashMap<String, String>) -> String {
    headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect()
}

/// 追加 FFmpeg 拉流共用的 HTTP 头、读写超时（20s）及 HLS 列表重载上限。
pub(crate) fn push_ffmpeg_http_input_args(
    args: &mut Vec<String>,
    headers: &HashMap<String, String>,
    is_hls: bool,
) {
    if !headers.is_empty() {
        args.extend(["-headers".to_string(), format_ffmpeg_headers(headers)]);
    }
    args.extend(["-rw_timeout".to_string(), "20000000".to_string()]);
    if is_hls {
        args.extend(["-max_reload".to_string(), "1000".to_string()]);
    }
}

/// 追加 Streamlink 共用的线程数、HLS 重载次数与 `--http-header` 参数。
pub(crate) fn push_streamlink_base_args(
    args: &mut Vec<String>,
    headers: &HashMap<String, String>,
) {
    args.extend([
        "--stream-segment-threads".to_string(),
        "3".to_string(),
        "--hls-playlist-reload-attempts".to_string(),
        "1".to_string(),
    ]);
    for (key, value) in headers {
        args.push("--http-header".to_string());
        args.push(format!("{key}={value}"));
    }
}

/// 下载器配置
/// 包含下载过程中需要的各种参数和设置
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct DownloadConfig {
    /// 流 URL
    pub(crate) url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mesio_media_proxy: Option<crate::server::config::MediaProxy>,
    /// 分段时长 (格式: "HH:MM:SS")
    pub segment_time: Option<String>,

    /// 录制时间范围，两个 ISO 8601 时刻的 JSON 数组字符串。
    /// 见 [`crate::server::common::timerange`]。
    pub time_range: Option<String>,

    /// 分段文件大小限制 (字节)
    pub file_size: Option<u64>,

    /// HTTP请求头
    pub headers: HashMap<String, String>,

    /// 录制器实例
    pub recorder: Recorder,

    /// 输出目录路径
    pub output_dir: PathBuf,

    pub suffix: String,

    /// 本次录制任务的写盘字节累计，由各下载器在写出点累加，供界面显示实时速率。
    /// 只是一个原子计数器的句柄：不参与序列化，也不影响任何下载控制流。
    #[serde(skip)]
    pub bytes_written: ByteCounter,

    /// 本次录制任务的直播预览 hub。进程内写盘的下载器（stream-gears / mesio）开始拉流时
    /// 从它 `attach` 一个写入端，在写盘点旁边旁路媒体字节；其它下载器不碰它。
    /// 与 `bytes_written` 一样只是句柄，不参与序列化，不影响任何下载控制流。
    #[serde(skip)]
    pub preview: PreviewHub,

    /// 关键帧索引旁路：进程内写盘的下载器（stream-gears / mesio）在写盘处把每个分段写了什么
    /// 交给录制任务的索引任务，边录边建 `.idx`；为 `None` 或外部进程下载器时关段后扫盘建索引。
    #[serde(skip)]
    pub index_tap: Option<IndexTap>,
}

impl DownloadConfig {
    /// 生成输出文件名
    ///
    /// # 返回
    /// 返回完整的输出文件路径
    fn generate_output_filename(&self, suffix: &str) -> PathBuf {
        self.output_dir
            .join(crate::server::common::util::path_with_suffix(
                &self
                    .recorder
                    .generate_filename_in(&self.output_dir, &[suffix]),
                suffix,
            ))
    }

    /// 本次录制块允许的最长时长（`"HH:MM:SS"`）。
    ///
    /// 即 `segment_time` 按录制时间范围的结束时刻裁剪后的结果：快到窗口结束时缩短本段，
    /// 让录制停在窗口边界。各下载器都以「本段录多久」的语义使用它，
    /// 因此必须用这个方法而不是直接读 [`Self::segment_time`]。
    pub fn segment_duration(&self) -> Option<String> {
        timerange::clamp_segment_time(self.segment_time.as_deref(), self.time_range.as_deref())
    }

    /// 进程内下载器（stream-gears、mesio）按时长分段的上限，已按录制时间范围裁短。
    /// 未配置或为 0 时不按时长分段；无法解析时同样不分段，但打 warn 说明原因。
    pub fn segment_time_limit(&self) -> Option<std::time::Duration> {
        let raw = self.segment_duration()?;
        match parse_segment_time(&raw) {
            Some(limit) if !limit.is_zero() => Some(limit),
            Some(_) => None,
            None => {
                warn!(
                    segment_time = raw,
                    "segment_time 无法解析（支持 HH:MM:SS、MM:SS 或秒数），本次录制不按时长分段"
                );
                None
            }
        }
    }

    /// 距录制时间范围结束还剩多久（`"HH:MM:SS"`）；未配置录制时间范围时为 `None`。
    pub fn time_range_remaining(&self) -> Option<String> {
        timerange::remaining_until_end(self.time_range.as_deref())
    }
}

/// 下载器类型枚举
/// 定义支持的各种下载器类型
#[derive(PartialEq, Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DownloaderType {
    /// Ytarchive下载器
    Ytarchive,
    /// 同步下载器
    #[serde(rename = "sync-downloader")]
    SyncDownloader,
    /// 使用stream-gears
    #[serde(rename = "stream-gears")]
    StreamGears,
    /// FFmpeg下载器
    Ffmpeg,
    /// FFmpeg外部分段
    FfmpegExternal,
    /// FFmpeg内部分段
    FfmpegInternal,
    /// Streamlink下载器
    Streamlink,
    /// yt-dlp下载器
    YtDlp,
    /// mesio（rust-srec）：进程内 FLV/HLS 下载与修复管线
    Mesio,
}

/// 实际的下载器枚举（包含实例）
pub enum DownloaderRuntime {
    Ffmpeg(FfmpegDownloader),
    StreamGears(StreamGears),
    StreamLink(Streamlink),
    YtDlp(Box<YouTubeDownloader>),
    Vod(Box<NativeVodDownloader>),
    Sync(SyncDownloader),
    Mesio(Mesio),
}

impl DownloaderRuntime {
    /// 从配置创建
    pub fn from_type(downloader_type: DownloaderType) -> Self {
        match downloader_type {
            // `ffmpeg-internal` 的 segment muxer 实现从未接通过，与 `ffmpeg` / `ffmpeg-external`
            // 一样按外部分段跑，至少不再静默换成 stream-gears
            DownloaderType::Ffmpeg
            | DownloaderType::FfmpegExternal
            | DownloaderType::FfmpegInternal => Self::Ffmpeg(FfmpegDownloader::new(
                Vec::new(),
                DownloaderType::FfmpegExternal,
            )),
            DownloaderType::SyncDownloader => Self::Sync(SyncDownloader::new()),
            DownloaderType::Mesio => Self::Mesio(Mesio::new()),
            DownloaderType::StreamGears => Self::StreamGears(StreamGears::new(None)),
            // 这三种要用到直播流里的参数，由 `core::live::downloader_runtime` 构造，走不到这里
            DownloaderType::Streamlink | DownloaderType::YtDlp | DownloaderType::Ytarchive => {
                warn!(
                    ?downloader_type,
                    "this downloader needs the live stream to be built, using stream-gears"
                );
                Self::StreamGears(StreamGears::new(None))
            }
        }
    }

    /// 把房间的「ffmpeg参数」（`opt_args`）追加到 ffmpeg 的输出参数里，与 Python 版一样只对 ffmpeg 生效
    pub fn with_ffmpeg_args(mut self, args: Vec<String>) -> Self {
        match &mut self {
            Self::Ffmpeg(ffmpeg) => ffmpeg.extra_args = args,
            _ if !args.is_empty() => {
                warn!("房间设了 ffmpeg 参数，但本次录制不走 ffmpeg，参数不生效")
            }
            _ => {}
        }
        self
    }

    pub async fn download<'a>(
        &self,
        callback: Box<dyn FnMut(SegmentEvent) + Send + Sync + 'a>,
        download_config: DownloadConfig,
    ) -> AppResult<DownloadStatus> {
        match self {
            Self::Ffmpeg(d) => d.download(callback, download_config).await,
            Self::StreamGears(d) => d.download(callback, download_config).await,
            DownloaderRuntime::StreamLink(d) => d.download(callback, download_config).await,
            Self::YtDlp(d) => d.download(callback, download_config).await,
            Self::Vod(d) => d.download(callback, download_config).await,
            Self::Mesio(d) => d.download(callback, download_config).await,
            Self::Sync(_) => Err(AppError::Custom(
                "sync-downloader 应走边录边传专用流程，而不是落盘分段回调".into(),
            )
            .into()),
        }
    }

    pub async fn stop(&self) -> AppResult<()> {
        match self {
            Self::Ffmpeg(d) => d.stop().await,
            Self::StreamGears(d) => d.stop().await,
            DownloaderRuntime::StreamLink(d) => d.stop().await,
            Self::YtDlp(d) => d.stop().await,
            Self::Vod(d) => d.stop().await,
            Self::Sync(d) => d.stop().await,
            Self::Mesio(d) => d.stop().await,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SegmentInfo {
    /// 分段文件路径
    pub prev_file_path: PathBuf,
    pub danmaku_file_path: Option<PathBuf>,
    pub next_file_path: Option<PathBuf>,
    /// 分段序号
    pub segment_index: usize,
    /// 分段时长（秒）。下载器报告了才有，目前只有 mesio
    pub duration_secs: Option<f64>,
    /// 分段文件的字节数。下载器报告了才有，目前只有 mesio
    pub size_bytes: Option<u64>,
    /// Completed masking must wait for the workbench/index writer to finish
    /// consuming the original file before replacing it.
    pub(crate) ready: Option<SegmentReady>,
    // /// 分段开始时间戳
    // start_time: std::time::SystemTime,
    // /// 分段结束时间戳
    // end_time: std::time::SystemTime,
}

impl SegmentInfo {
    pub fn new(
        prev_file_path: PathBuf,
        danmaku_file_path: Option<PathBuf>,
        next_file_path: Option<PathBuf>,
        segment_index: usize,
    ) -> Self {
        Self {
            prev_file_path,
            danmaku_file_path,
            next_file_path,
            segment_index,
            duration_secs: None,
            size_bytes: None,
            ready: None,
        }
    }

    /// 附上下载器报告的分段时长与字节数。
    pub fn with_stats(mut self, duration_secs: f64, size_bytes: u64) -> Self {
        self.duration_secs = Some(duration_secs);
        self.size_bytes = Some(size_bytes);
        self
    }
}

#[derive(Clone)]
pub(crate) struct SegmentReady(
    pub futures::future::Shared<futures::future::BoxFuture<'static, ()>>,
);

impl std::fmt::Debug for SegmentReady {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SegmentReady")
    }
}

/// 分段事件
/// 当下载器完成一个分段时触发的事件
#[derive(Debug, Clone)]
pub enum SegmentEvent {
    Start {
        /// 分段文件路径
        next_file_path: PathBuf,
    },
    Segment(SegmentInfo),
}

/// 下载状态
/// 表示下载器当前的状态
#[derive(Debug, Clone, PartialEq)]
pub enum DownloadStatus {
    /// 正在下载
    Downloading,
    /// 正常分段（外部分段触发）
    SegmentCompleted,
    /// 直播流结束
    StreamEnded,
    /// 错误
    Error(String),
}

#[async_trait]
// 弹幕客户端 (需要根据实际情况实现)
pub trait DanmakuClient {
    /// Starts danmaku recording and manages lifecycle
    async fn download(&self) -> AppResult<()>;

    async fn stop(&self) -> AppResult<()>;
    /// 滚动保存（用于弹幕等）
    ///
    /// # 参数
    /// * `file_name` - 文件名
    ///
    /// 返回 true 表示本次滚动保存产生了可交给后处理的弹幕文件。
    fn rolling(&self, _file_name: &str) -> Result<bool, Box<dyn std::error::Error>> {
        Ok(false)
    }
}

const DANMAKU_ROLLING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

pub struct RustDanmakuClient {
    config: RecorderConfig,
    #[cfg(test)]
    test_platform: Option<std::sync::Arc<dyn danmaku_client::Platform>>,
    rolling_timeout: std::time::Duration,
    handle: Mutex<Option<(RecorderHandle, tokio::runtime::Handle)>>,
}

impl RustDanmakuClient {
    pub fn new(config: RecorderConfig) -> Self {
        Self {
            config,
            #[cfg(test)]
            test_platform: None,
            rolling_timeout: DANMAKU_ROLLING_TIMEOUT,
            handle: Mutex::new(None),
        }
    }

    #[cfg(test)]
    fn with_test_platform(
        config: RecorderConfig,
        platform: std::sync::Arc<dyn danmaku_client::Platform>,
        rolling_timeout: std::time::Duration,
    ) -> Self {
        Self {
            config,
            test_platform: Some(platform),
            rolling_timeout,
            handle: Mutex::new(None),
        }
    }
}

#[async_trait]
impl DanmakuClient for RustDanmakuClient {
    async fn download(&self) -> AppResult<()> {
        let mut handle = self
            .handle
            .lock()
            .map_err(|_| Report::new(AppError::Custom("danmaku handle lock poisoned".into())))?;
        if handle.is_some() {
            return Ok(());
        }

        #[cfg(test)]
        let recorder = if let Some(platform) = &self.test_platform {
            DanmakuRecorder::with_platform(self.config.clone(), platform.clone())
        } else {
            DanmakuRecorder::new(self.config.clone())
                .map_err(|e| Report::new(AppError::Custom(e.to_string())))?
        };
        #[cfg(not(test))]
        let recorder = DanmakuRecorder::new(self.config.clone())
            .map_err(|e| Report::new(AppError::Custom(e.to_string())))?;

        let rt_handle = tokio::runtime::Handle::current();
        *handle = Some((recorder.start(), rt_handle));
        Ok(())
    }

    async fn stop(&self) -> AppResult<()> {
        let entry = self
            .handle
            .lock()
            .map_err(|_| Report::new(AppError::Custom("danmaku handle lock poisoned".into())))?
            .take();
        if let Some((handle, _)) = entry {
            match tokio::time::timeout(self.rolling_timeout, handle.stop()).await {
                Ok(res) => res.map_err(|e| Report::new(AppError::Custom(e.to_string())))?,
                Err(_) => {
                    warn!(
                        timeout_secs = self.rolling_timeout.as_secs_f64(),
                        "等待弹幕录制停止超时，继续关闭流程"
                    );
                }
            }
        }
        Ok(())
    }

    fn rolling(&self, file_name: &str) -> Result<bool, Box<dyn std::error::Error>> {
        let entry = self
            .handle
            .lock()
            .map_err(|_| "danmaku handle lock poisoned")?
            .clone();
        let Some((handle, saved_rt)) = entry else {
            return Ok(false);
        };
        let target = PathBuf::from(file_name);
        let timeout = self.rolling_timeout;

        match tokio::runtime::Handle::try_current() {
            Ok(rt_handle)
                if rt_handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
            {
                let rolling_fut = handle.enqueue_rolling(Some(target));
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                rt_handle.spawn(async move {
                    let _ = tx.send(tokio::time::timeout(timeout, rolling_fut).await);
                });
                match tokio::task::block_in_place(|| {
                    rx.recv_timeout(timeout.saturating_add(std::time::Duration::from_millis(100)))
                }) {
                    Ok(Ok(result)) => result.map_err(Into::into),
                    Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        warn!(
                            file_name = %file_name,
                            timeout_secs = timeout.as_secs_f64(),
                            "弹幕分段滚动等待超时，跳过本段弹幕绑定以免阻塞视频录制"
                        );
                        Ok(false)
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        Err("danmaku rolling task cancelled".into())
                    }
                }
            }
            Ok(rt_handle) => {
                // On `RuntimeFlavor::CurrentThread`, `block_in_place` and nested `block_on`
                // panic, and blocking the OS thread would freeze the single-threaded reactor.
                // `enqueue_rolling` places the Roll command in the channel immediately so
                // ordering is preserved, and the spawned task bounds completion.
                let rolling_fut = handle.enqueue_rolling(Some(target));
                let file_name_owned = file_name.to_string();
                rt_handle.spawn(async move {
                    match tokio::time::timeout(timeout, rolling_fut).await {
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => {
                            warn!(
                                file_name = %file_name_owned,
                                error = %e,
                                "弹幕分段异步滚动失败"
                            );
                        }
                        Err(_) => {
                            warn!(
                                file_name = %file_name_owned,
                                timeout_secs = timeout.as_secs_f64(),
                                "弹幕分段滚动等待超时，跳过本段弹幕绑定以免阻塞视频录制"
                            );
                        }
                    }
                });
                Ok(false)
            }
            Err(_) => {
                let rolling_fut = handle.enqueue_rolling(Some(target));
                if saved_rt.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
                    match saved_rt.block_on(tokio::time::timeout(timeout, rolling_fut)) {
                        Ok(result) => result.map_err(Into::into),
                        Err(_) => {
                            warn!(
                                file_name = %file_name,
                                timeout_secs = timeout.as_secs_f64(),
                                "弹幕分段滚动等待超时，跳过本段弹幕绑定以免阻塞视频录制"
                            );
                            Ok(false)
                        }
                    }
                } else {
                    let file_name_owned = file_name.to_string();
                    saved_rt.spawn(async move {
                        match tokio::time::timeout(timeout, rolling_fut).await {
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => {
                                warn!(
                                    file_name = %file_name_owned,
                                    error = %e,
                                    "弹幕分段异步滚动失败"
                                );
                            }
                            Err(_) => {
                                warn!(
                                    file_name = %file_name_owned,
                                    timeout_secs = timeout.as_secs_f64(),
                                    "弹幕分段滚动等待超时，跳过本段弹幕绑定以免阻塞视频录制"
                                );
                            }
                        }
                    });
                    Ok(false)
                }
            }
        }
    }
}

// 使用示例
// #[tokio::main]
// async fn main() -> Result<(), Box<dyn std::error::Error>> {
//     let config = DownloadConfig {
//         format: "mp4".to_string(),
//         segment_time: Some("01:00:00".to_string()),
//         file_size: Some(2 * 1024 * 1024 * 1024), // 2GB
//         headers: HashMap::from([("User-Agent".to_string(), "Mozilla/5.0".to_string())]),
//         extra_args: vec![],
//         downloader_type: DownloaderType::FfmpegInternal,
//         filename_prefix: "stream".to_string(),
//     };
//
//     // 分段回调
//     let segment_callback = Arc::new(|event: SegmentEvent| {
//         println!("New segment: {:?}", event.file_path);
//         // 这里可以触发上传等后续处理
//     });
//
//     let downloader = FfmpegDownloader::new(
//         "http://example.com/stream.m3u8".to_string(),
//         config,
//         PathBuf::from("./downloads"),
//         Some(segment_callback),
//     );
//
//     // 检查流
//     // if downloader.check_stream().await? {
//     //     // 开始下载
//     //     let status = downloader.download().await?;
//     //     println!("Download completed with status: {:?}", status);
//     // }
//
//     Ok(())
// }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_downloader_is_not_silently_mapped_to_stream_gears() {
        let runtime = DownloaderRuntime::from_type(DownloaderType::SyncDownloader);
        assert!(
            matches!(runtime, DownloaderRuntime::Sync(_)),
            "选择 sync-downloader 必须走边录边传，不能再落到 stream-gears 落盘"
        );
        let gears = DownloaderRuntime::from_type(DownloaderType::StreamGears);
        assert!(matches!(gears, DownloaderRuntime::StreamGears(_)));
    }

    #[test]
    fn segment_time_limit_is_shared_by_the_in_process_downloaders() {
        let limit = |segment_time: &str| {
            DownloadConfig {
                segment_time: Some(segment_time.to_string()),
                ..Default::default()
            }
            .segment_time_limit()
        };
        let secs = |s| Some(std::time::Duration::from_secs(s));
        assert_eq!(limit("01:00:00"), secs(3600));
        assert_eq!(limit("30:00"), secs(1800));
        assert_eq!(limit("3600"), secs(3600));
        assert_eq!(limit("00:07:30"), secs(450));
        assert_eq!(limit("7:30"), secs(450));
        assert_eq!(limit("450"), secs(450));
        assert_eq!(
            limit("00:07:30.5"),
            Some(std::time::Duration::from_millis(450500))
        );
        assert_eq!(limit("00:00:00"), None);
        assert_eq!(limit("abc"), None);
        assert_eq!(DownloadConfig::default().segment_time_limit(), None);
    }

    #[test]
    fn ffmpeg_variants_are_not_silently_mapped_to_stream_gears() {
        for configured in ["\"ffmpeg\"", "\"ffmpeg-external\"", "\"ffmpeg-internal\""] {
            let downloader_type: DownloaderType = serde_json::from_str(configured).unwrap();
            match DownloaderRuntime::from_type(downloader_type) {
                DownloaderRuntime::Ffmpeg(ffmpeg) => {
                    assert_eq!(ffmpeg.downloader_type, DownloaderType::FfmpegExternal)
                }
                _ => panic!("{configured} must run ffmpeg"),
            }
        }
    }

    #[test]
    fn mesio_maps_to_its_own_runtime_and_kebab_case_name() {
        let runtime = DownloaderRuntime::from_type(DownloaderType::Mesio);
        assert!(matches!(runtime, DownloaderRuntime::Mesio(_)));
        assert_eq!(
            serde_json::to_string(&DownloaderType::Mesio).unwrap(),
            "\"mesio\""
        );
        assert_eq!(
            serde_json::from_str::<DownloaderType>("\"mesio\"").unwrap(),
            DownloaderType::Mesio
        );
    }

    struct StalledWsTestPlatform {
        ws_url: String,
    }

    #[async_trait]
    impl danmaku_client::Platform for StalledWsTestPlatform {
        fn name(&self) -> &'static str {
            "StalledWsTest"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            _context: &danmaku_client::PlatformContext,
        ) -> danmaku_client::Result<danmaku_client::ConnectionInfo> {
            Ok(danmaku_client::ConnectionInfo::new(self.ws_url.clone()))
        }

        fn heartbeat_config(&self) -> danmaku_client::HeartbeatConfig {
            danmaku_client::HeartbeatConfig::none()
        }

        fn decode_message(
            &self,
            _data: &[u8],
        ) -> danmaku_client::Result<danmaku_client::DecodeResult> {
            Ok(danmaku_client::DecodeResult::empty())
        }
    }

    struct WedgedDecodePlatform {
        addr: String,
        entered_decode: std::sync::Arc<tokio::sync::Notify>,
        release_decode: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    #[async_trait]
    impl danmaku_client::Platform for WedgedDecodePlatform {
        fn name(&self) -> &'static str {
            "WedgedDecode"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            _context: &danmaku_client::PlatformContext,
        ) -> danmaku_client::Result<danmaku_client::ConnectionInfo> {
            Ok(
                danmaku_client::ConnectionInfo::new(format!("tcp://{}", self.addr))
                    .with_tcp_transport(),
            )
        }

        fn heartbeat_config(&self) -> danmaku_client::HeartbeatConfig {
            danmaku_client::HeartbeatConfig::none()
        }

        fn decode_message(
            &self,
            _data: &[u8],
        ) -> danmaku_client::Result<danmaku_client::DecodeResult> {
            self.entered_decode.notify_one();
            if let Some(rx) = self.release_decode.lock().unwrap().take() {
                let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
            }
            Ok(danmaku_client::DecodeResult::empty())
        }
    }

    fn temp_danmaku_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "biliup-dmk-{tag}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn rust_danmaku_client_rolling_is_safe_on_current_thread_runtime() {
        assert_eq!(
            tokio::runtime::Handle::current().runtime_flavor(),
            tokio::runtime::RuntimeFlavor::CurrentThread
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = std::sync::Arc::new(tokio::sync::Notify::new());
        let server_accepted = accepted.clone();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            server_accepted.notify_one();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });

        let dir = temp_danmaku_dir("current-thread");
        let client = RustDanmakuClient::with_test_platform(
            RecorderConfig::new("https://example.invalid/live", dir.join("danmaku")),
            std::sync::Arc::new(StalledWsTestPlatform {
                ws_url: format!("ws://{addr}"),
            }),
            DANMAKU_ROLLING_TIMEOUT,
        );
        client.download().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), accepted.notified())
            .await
            .unwrap();

        let seg1 = dir.join("seg1.xml");
        let start = std::time::Instant::now();
        // Must NOT panic with `block_in_place` on `CurrentThread`!
        let rolled = client.rolling(&seg1.display().to_string()).unwrap();
        assert!(!rolled);
        assert!(start.elapsed() < std::time::Duration::from_millis(500));

        client.stop().await.unwrap();
        assert!(
            seg1.exists(),
            "queued rolling command must still rotate seg1.xml"
        );
        assert!(
            std::fs::read_to_string(&seg1)
                .unwrap()
                .trim_end()
                .ends_with("</i>")
        );

        server.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rust_danmaku_client_rolling_succeeds_on_multi_thread_when_upstream_stalls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = std::sync::Arc::new(tokio::sync::Notify::new());
        let server_accepted = accepted.clone();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            server_accepted.notify_one();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });

        let dir = temp_danmaku_dir("multi-thread-ok");
        let client = std::sync::Arc::new(RustDanmakuClient::with_test_platform(
            RecorderConfig::new("https://example.invalid/live", dir.join("danmaku")),
            std::sync::Arc::new(StalledWsTestPlatform {
                ws_url: format!("ws://{addr}"),
            }),
            DANMAKU_ROLLING_TIMEOUT,
        ));
        client.download().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), accepted.notified())
            .await
            .unwrap();

        let seg1 = dir.join("seg1.xml");
        let seg1_str = seg1.display().to_string();
        let client_in_worker = client.clone();
        let rolled = tokio::spawn(async move { client_in_worker.rolling(&seg1_str).unwrap() })
            .await
            .unwrap();
        assert!(rolled);
        assert!(seg1.exists());

        client.stop().await.unwrap();
        server.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rust_danmaku_client_rolling_bounds_wait_with_timeout_when_recorder_is_wedged() {
        use tokio::io::AsyncWriteExt;

        assert_eq!(DANMAKU_ROLLING_TIMEOUT, std::time::Duration::from_secs(3));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let len = 12u32;
            let mut frame = Vec::new();
            frame.extend_from_slice(&len.to_le_bytes());
            frame.extend_from_slice(&len.to_le_bytes());
            frame.extend_from_slice(&690u32.to_le_bytes());
            frame.extend_from_slice(b"test");
            socket.write_all(&frame).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        });

        let dir = temp_danmaku_dir("multi-thread-timeout");
        let entered_decode = std::sync::Arc::new(tokio::sync::Notify::new());
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let bounded_timeout = std::time::Duration::from_millis(150);
        let client = std::sync::Arc::new(RustDanmakuClient::with_test_platform(
            RecorderConfig::new("https://example.invalid/live", dir.join("danmaku")),
            std::sync::Arc::new(WedgedDecodePlatform {
                addr,
                entered_decode: entered_decode.clone(),
                release_decode: std::sync::Mutex::new(Some(release_rx)),
            }),
            bounded_timeout,
        ));
        client.download().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), entered_decode.notified())
            .await
            .unwrap();

        let seg1 = dir.join("wedged_seg1.xml");
        let seg1_str = seg1.display().to_string();
        let client_in_worker = client.clone();
        let start = std::time::Instant::now();
        let rolled = tokio::spawn(async move { client_in_worker.rolling(&seg1_str).unwrap() })
            .await
            .unwrap();
        let elapsed = start.elapsed();

        assert!(
            !rolled,
            "timed-out rolling must return Ok(false) so video segment rotation continues"
        );
        assert!(
            elapsed >= std::time::Duration::from_millis(120)
                && elapsed < std::time::Duration::from_secs(1),
            "rolling timeout should bound wait near {bounded_timeout:?}, got {elapsed:?}"
        );

        drop(release_tx);
        client.stop().await.unwrap();
        server.abort();
        let _ = std::fs::remove_dir_all(dir);
    }
}
