use crate::server::common::util::{FileValidator, redact_process_debug};
use crate::server::core::downloader::{
    DownloadConfig as RuntimeDownloadConfig, DownloadStatus, SegmentEvent, SegmentInfo,
};
use crate::server::errors::{AppError, AppResult};
use crate::tools;
use error_stack::{ResultExt, bail};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    sync::watch,
    time::timeout,
};
use tracing::{info, warn};

const MAX_DIAGNOSTIC_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub enum Backend {
    YtDlp,
    YtArchive,
}

#[derive(Clone, Debug)]
pub struct DownloadConfig {
    // URLs
    pub webpage_url: String,
    pub download_url: Option<String>,

    // 输出命名
    pub filename: String,
    pub suffix: String,
    pub working_dir: PathBuf,

    // 模式
    pub backend: Backend,
    pub is_live: bool,

    // 封面下载
    pub use_live_cover: bool,
    pub cover_url: Option<String>,

    // 认证与网络
    pub cookies_file: Option<PathBuf>,
    pub proxy: Option<String>,

    // yt-dlp 参数
    pub prefer_vcodec: Option<String>,
    pub prefer_acodec: Option<String>,
    pub max_filesize: Option<String>,
    pub max_height: Option<u32>,
    pub download_archive: Option<PathBuf>,
    pub two_stream_merge: bool,

    // ytarchive 参数
    pub yta_threads: u8,

    // 可执行文件名
    pub ytdlp_bin: String,
    pub ytarchive_bin: String,
    pub ffmpeg_location: Option<PathBuf>,

    // 附加自定义参数
    pub extra_ytdlp_args: Vec<String>,
    pub extra_yta_args: Vec<String>,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            webpage_url: String::new(),
            download_url: None,
            filename: "output".into(),
            suffix: "mp4".into(),
            working_dir: PathBuf::from("."),
            backend: Backend::YtDlp,
            is_live: false,
            use_live_cover: false,
            cover_url: None,
            cookies_file: None,
            proxy: None,
            prefer_vcodec: None,
            prefer_acodec: None,
            max_filesize: None,
            max_height: None,
            download_archive: Some(PathBuf::from("archive.txt")),
            two_stream_merge: true,
            yta_threads: 3,
            ytdlp_bin: "yt-dlp".into(),
            ytarchive_bin: "ytarchive".into(),
            ffmpeg_location: None,
            extra_ytdlp_args: vec![],
            extra_yta_args: vec![],
        }
    }
}

pub struct YouTubeDownloader {
    cfg: DownloadConfig,
    stop_tx: watch::Sender<bool>,
}

impl YouTubeDownloader {
    pub fn new(cfg: DownloadConfig) -> Self {
        let (stop_tx, _) = watch::channel(false);
        Self { cfg, stop_tx }
    }

    pub(crate) fn proxy(&self) -> Option<&str> {
        self.cfg.proxy.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn extra_ytdlp_args(&self) -> &[String] {
        &self.cfg.extra_ytdlp_args
    }

    pub async fn download<'a>(
        &self,
        mut callback: Box<dyn FnMut(SegmentEvent) + Send + Sync + 'a>,
        runtime_cfg: RuntimeDownloadConfig,
    ) -> AppResult<DownloadStatus> {
        if *self.stop_tx.borrow() {
            return Ok(DownloadStatus::StreamEnded);
        }
        let mut cfg = self.cfg.clone();
        cfg.suffix = runtime_cfg.suffix;
        cfg.filename = runtime_cfg.recorder.generate_filename_in(
            &runtime_cfg.output_dir,
            &["mp4", "flv", "ts", "mkv", "webm"],
        );
        if cfg.proxy.is_none() {
            cfg.proxy = runtime_cfg
                .mesio_media_proxy
                .as_ref()
                .map(|proxy| proxy.as_str().to_string());
        }
        cfg.working_dir = runtime_cfg.output_dir;

        let downloader = Self {
            cfg,
            stop_tx: self.stop_tx.clone(),
        };
        // Even if `stop()` raced with child completion, any finalized media
        // files already recorded in `after_move` / `archive.txt` must still be
        // handed off to segment/upload processing so archived IDs are not lost.
        let paths = downloader.run().await?;
        for (index, path) in paths.into_iter().enumerate() {
            callback(SegmentEvent::Segment(SegmentInfo::new(
                path, None, None, index,
            )));
        }
        Ok(DownloadStatus::StreamEnded)
    }

    async fn run(&self) -> AppResult<Vec<PathBuf>> {
        if *self.stop_tx.borrow() {
            return Ok(Vec::new());
        }
        let cover_handle = self
            .cfg
            .use_live_cover
            .then(|| self.spawn_cover_download())
            .flatten();
        let res = match self.cfg.backend {
            Backend::YtArchive => self.run_ytarchive().await,
            Backend::YtDlp => self.run_ytdlp().await,
        };
        let paths = match res {
            Ok(paths) => paths,
            Err(err) => {
                if let Some(handle) = cover_handle {
                    handle.abort();
                }
                return Err(err);
            }
        };
        if let Some(handle) = cover_handle {
            if handle.is_finished() {
                match handle.await {
                    Ok(Ok(())) => info!("封面已下载"),
                    other => warn!(?other, "封面下载未完成"),
                }
            } else if *self.stop_tx.borrow() {
                handle.abort();
            } else {
                let mut stop_rx = self.stop_tx.subscribe();
                let mut handle = handle;
                tokio::select! {
                    biased;
                    () = wait_for_stop(&mut stop_rx) => {
                        handle.abort();
                        warn!("任务已停止，取消未完成的封面下载");
                    }
                    joined = timeout(Duration::from_secs(20), &mut handle) => {
                        match joined {
                            Ok(Ok(Ok(()))) => info!("封面已下载"),
                            other => warn!(?other, "封面下载未完成"),
                        }
                    }
                }
            }
        }
        Ok(paths)
    }

    pub async fn stop(&self) -> AppResult<()> {
        self.stop_tx.send_replace(true);
        Ok(())
    }

    fn build_ytdlp_command(
        &self,
        archive_path: Option<&Path>,
        manifest: &Path,
    ) -> tokio::process::Command {
        // 构造格式串
        let format_str = if self.cfg.two_stream_merge {
            let mut s = String::from("bestvideo");
            if let Some(v) = &self.cfg.prefer_vcodec {
                s.push_str(&format!("[vcodec~='^({})']", v));
            }
            if !self.cfg.is_live
                && let Some(f) = &self.cfg.max_filesize
            {
                s.push_str(&format!("[filesize<{}]", f));
            }
            if let Some(h) = self.cfg.max_height {
                s.push_str(&format!("[height<={}]", h));
            }
            s.push_str("+bestaudio");
            if let Some(a) = &self.cfg.prefer_acodec {
                s.push_str(&format!("[acodec~='^({})']", a));
            }
            s
        } else {
            "best".to_string()
        };

        let mut cmd = tools::command(&self.cfg.ytdlp_bin);
        cmd.arg("-o")
            .arg(format!("{}.%(ext)s", self.cfg.filename.replace('%', "%%")))
            .arg("--paths")
            .arg(format!("home:{}", self.cfg.working_dir.display()))
            .arg("--format")
            .arg(format_str);
        if !has_ffmpeg_location_arg(&self.cfg.extra_ytdlp_args)
            && let Some(ffmpeg_loc) = self
                .cfg
                .ffmpeg_location
                .clone()
                .or_else(resolve_ffmpeg_location)
        {
            cmd.arg("--ffmpeg-location").arg(ffmpeg_loc);
        }
        if let Some(cookie) = &self.cfg.cookies_file {
            cmd.arg("--cookies").arg(cookie);
        }
        if let Some(proxy) = &self.cfg.proxy {
            cmd.arg("--proxy").arg(proxy);
        }
        if let Some(archive) = archive_path {
            // 直播也传 --download-archive：yt-dlp 在直播下载完成后同样会写入 archive，
            // 避免直播结束后同一视频被当作回放重复下载（对齐 youtube.py:312, 331-334）
            cmd.arg("--download-archive").arg(archive);
        }

        // 自定义附加参数
        for a in &self.cfg.extra_ytdlp_args {
            cmd.arg(a);
        }

        cmd.arg("--print-to-file")
            .arg("after_move:%(filepath)j")
            .arg(manifest.to_string_lossy().replace('%', "%%"));

        let url = self
            .cfg
            .download_url
            .as_ref()
            .unwrap_or(&self.cfg.webpage_url);
        cmd.arg("--").arg(url);
        cmd
    }

    async fn run_ytdlp(&self) -> AppResult<Vec<PathBuf>> {
        let mut stop_rx = self.stop_tx.subscribe();
        if *stop_rx.borrow() {
            return Ok(Vec::new());
        }

        fs::create_dir_all(&self.cfg.working_dir)
            .await
            .change_context(AppError::Unknown)?;
        // Download and merge in the output directory. Only after_move reports
        // completed media; partial files and sidecars are never discovered by scanning.
        let manifest = tempfile::NamedTempFile::new()
            .change_context(AppError::Unknown)?
            .into_temp_path();
        let staged_archive = match &self.cfg.download_archive {
            Some(archive) => Some(StagedArchive::prepare(archive).await?),
            None => None,
        };

        let cmd =
            self.build_ytdlp_command(staged_archive.as_ref().map(StagedArchive::path), &manifest);

        info!("运行: {}", redact_process_debug(&cmd));
        let outcome = run_child(cmd, &mut stop_rx, || {
            AppError::Custom(format!(
                "运行 {} 失败，请确认已安装并在 PATH 中",
                &self.cfg.ytdlp_bin
            ))
        })
        .await?;

        let reported = match fs::read_to_string(&manifest).await {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).change_context(AppError::Unknown),
        };

        if outcome.stopped {
            let paths = salvage_completed_paths(&reported);
            if let Some(staged) = &staged_archive {
                staged.commit(paths.len()).await?;
            }
            if !paths.is_empty() {
                info!(
                    count = paths.len(),
                    "yt-dlp 停止时已有已完成录像，继续交付上传与后处理"
                );
            }
            return Ok(paths);
        }

        let status = outcome.status.expect("child spawned when not stopped");
        let combined = format!("{}\n{}", outcome.stdout, outcome.stderr);

        // yt-dlp 用退出码 101 表示“已达到 --max-downloads 上限，主动停止”。
        // 这不是失败：该下的文件已经下载完并合并好了，只是不再继续下一个。
        // 若当成失败，会漏掉已写入 archive 的完成产物，下一轮又被 archive 跳过。
        let max_downloads_abort = status.code() == Some(101);

        if !status.success() && !max_downloads_abort {
            if combined.contains("ffmpeg is not installed")
                || combined.contains("ffmpeg not found")
                || combined.contains("ffprobe not found")
            {
                bail!(AppError::Custom(String::from(
                    "ffmpeg 未安装或不可用，无法合并音视频"
                )));
            } else if combined.contains("Requested format is not available") {
                bail!(AppError::Custom(String::from(
                    "无法获取到流，请检查 vcodec/acodec/height/filesize 等筛选设置"
                )));
            } else {
                bail!(AppError::Custom(format!("yt-dlp 执行失败:\n{}", combined)));
            }
        }

        if max_downloads_abort {
            info!("yt-dlp 已达 --max-downloads 上限（exit 101），接收已完成的下载产物");
        }

        let paths = completed_paths(&reported)?;
        if let Some(staged) = &staged_archive {
            staged.commit(paths.len()).await?;
        }
        if paths.is_empty() {
            info!("yt-dlp 未报告完成的视频（可能命中 archive），跳过上传");
        }
        Ok(paths)
    }

    fn build_ytarchive_command(&self, base: &Path, suffix: &str) -> tokio::process::Command {
        let mut cmd = tools::command(&self.cfg.ytarchive_bin);
        cmd.arg("--threads")
            .arg(self.cfg.yta_threads.to_string())
            // ytarchive appends its own extension; --output is a basename.
            .arg("--output")
            .arg(base.to_string_lossy().replace('%', "%%"))
            .arg("--add-metadata");
        if suffix == "mkv" {
            cmd.arg("--mkv");
        }
        if let Some(cookie) = &self.cfg.cookies_file {
            cmd.arg("--cookies").arg(cookie);
        }
        if let Some(proxy) = &self.cfg.proxy {
            cmd.arg("--proxy").arg(proxy);
        }
        cmd.args(&self.cfg.extra_yta_args)
            .arg("--")
            .arg(&self.cfg.webpage_url)
            .arg("best");
        cmd
    }

    async fn run_ytarchive(&self) -> AppResult<Vec<PathBuf>> {
        let mut stop_rx = self.stop_tx.subscribe();
        if *stop_rx.borrow() {
            return Ok(Vec::new());
        }

        fs::create_dir_all(&self.cfg.working_dir)
            .await
            .change_context(AppError::Unknown)?;
        let working_dir =
            std::fs::canonicalize(&self.cfg.working_dir).change_context(AppError::Unknown)?;
        let suffix = if self
            .cfg
            .suffix
            .trim_start_matches('.')
            .eq_ignore_ascii_case("mkv")
        {
            "mkv"
        } else {
            "mp4"
        };
        let base = working_dir.join(&self.cfg.filename);
        let output_path = working_dir.join(format!("{}.{}", self.cfg.filename, suffix));
        if output_path.exists() {
            bail!(AppError::Custom(format!(
                "ytarchive 输出已存在，拒绝覆盖: {}",
                output_path.display()
            )));
        }
        let cmd = self.build_ytarchive_command(&base, suffix);
        info!("运行: {}", redact_process_debug(&cmd));
        let outcome = run_child(cmd, &mut stop_rx, || AppError::Unknown).await?;
        if outcome.stopped {
            if outcome.status.is_some_and(|status| status.success())
                && FileValidator::validate_completed_video(&output_path).is_ok()
            {
                return Ok(vec![output_path]);
            }
            return Ok(Vec::new());
        }
        let status = outcome.status.expect("child spawned when not stopped");
        if !status.success() {
            bail!(AppError::Custom(format!(
                "ytarchive 执行失败: {}",
                outcome.stderr
            )));
        }
        FileValidator::validate_completed_video(&output_path)?;
        Ok(vec![output_path])
    }

    fn spawn_cover_download(&self) -> Option<tokio::task::JoinHandle<AppResult<()>>> {
        let url = self.cfg.cover_url.clone()?;
        let proxy = self.cfg.proxy.clone();

        let filename = self.cfg.filename.clone();
        let working_dir = self.cfg.working_dir.clone();

        let handle = tokio::spawn(async move {
            fs::create_dir_all(&working_dir).await.ok();

            let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(15));
            if let Some(proxy_url) = proxy.as_deref().map(str::trim).filter(|p| !p.is_empty())
                && let Ok(reqwest_proxy) = reqwest::Proxy::all(proxy_url)
            {
                builder = builder.proxy(reqwest_proxy);
            }
            let client = builder.build().change_context(AppError::Unknown)?;

            let resp = client
                .get(&url)
                .send()
                .await
                .change_context(AppError::Unknown)?;
            if !resp.status().is_success() {
                bail!(AppError::Custom(format!(
                    "封面请求失败: HTTP {}",
                    resp.status()
                )));
            }

            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("image/jpeg")
                .to_string();

            let ext = if content_type.contains("png") {
                "png"
            } else if content_type.contains("webp") {
                "webp"
            } else {
                "jpg"
            };

            let bytes = resp.bytes().await.change_context(AppError::Unknown)?;
            let out = working_dir.join(format!("{}.{}", filename, ext));
            fs::write(&out, &bytes)
                .await
                .change_context(AppError::Custom(format!("写入封面失败: {}", out.display())))?;
            Ok(())
        });

        Some(handle)
    }
}

struct ChildOutcome {
    status: Option<ExitStatus>,
    stdout: String,
    stderr: String,
    stopped: bool,
}

async fn wait_for_stop(stop_rx: &mut watch::Receiver<bool>) {
    loop {
        if *stop_rx.borrow_and_update() {
            return;
        }
        if stop_rx.changed().await.is_err() {
            return;
        }
    }
}

async fn drain_pipe<R: AsyncRead + Unpin>(mut reader: R) -> String {
    let mut tail = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if n >= MAX_DIAGNOSTIC_BYTES {
                    tail.clear();
                    tail.extend_from_slice(&buf[n - MAX_DIAGNOSTIC_BYTES..n]);
                } else {
                    let overflow = (tail.len() + n).saturating_sub(MAX_DIAGNOSTIC_BYTES);
                    if overflow > 0 {
                        tail.drain(..overflow);
                    }
                    tail.extend_from_slice(&buf[..n]);
                }
            }
        }
    }
    String::from_utf8_lossy(&tail).into_owned()
}

#[cfg(windows)]
struct ProcessTreeGuard {
    job: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: Win32 job object handles can be terminated and closed from any thread.
#[cfg(windows)]
unsafe impl Send for ProcessTreeGuard {}
#[cfg(windows)]
unsafe impl Sync for ProcessTreeGuard {}

#[cfg(windows)]
impl ProcessTreeGuard {
    fn attach(child: &tokio::process::Child) -> Option<Self> {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
        };
        let proc_handle = child.raw_handle()?;
        // SAFETY: null security attributes and null name create an unnamed job object.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `info` matches `JobObjectExtendedLimitInformation` layout and size.
        let configured = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if configured == 0 {
            unsafe {
                CloseHandle(job);
            }
            return None;
        }
        // SAFETY: `job` and `proc_handle` are valid Win32 handles.
        if unsafe { AssignProcessToJobObject(job, proc_handle) } == 0 {
            unsafe {
                CloseHandle(job);
            }
            return None;
        }
        Some(Self { job })
    }

    fn terminate(&self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: `self.job` is a valid job object handle owned by `self`.
        unsafe {
            TerminateJobObject(self.job, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        // SAFETY: `self.job` is closed once on drop.
        unsafe {
            CloseHandle(self.job);
        }
    }
}

#[cfg(unix)]
struct UnixGroupGuard {
    pgid: Option<i32>,
    armed: bool,
}

#[cfg(unix)]
impl UnixGroupGuard {
    fn new(pid: Option<u32>) -> Self {
        Self {
            pgid: pid.and_then(|p| i32::try_from(p).ok()),
            armed: true,
        }
    }

    fn terminate(&self) {
        if let Some(pgid) = self.pgid {
            // SAFETY: `cmd.process_group(0)` placed the child into its own process group `pgid`.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for UnixGroupGuard {
    fn drop(&mut self) {
        if self.armed {
            self.terminate();
        }
    }
}

async fn run_child(
    mut cmd: tokio::process::Command,
    stop_rx: &mut watch::Receiver<bool>,
    spawn_err: impl FnOnce() -> AppError,
) -> AppResult<ChildOutcome> {
    if *stop_rx.borrow() {
        return Ok(ChildOutcome {
            status: None,
            stdout: String::new(),
            stderr: String::new(),
            stopped: true,
        });
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn().change_context_lazy(spawn_err)?;
    #[cfg(windows)]
    let tree_guard = ProcessTreeGuard::attach(&child);
    #[cfg(unix)]
    let mut group_guard = UnixGroupGuard::new(child.id());

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let mut stdout_task = tokio::spawn(drain_pipe(stdout));
    let mut stderr_task = tokio::spawn(drain_pipe(stderr));

    let mut killed_by_stop = false;
    let status = tokio::select! {
        biased;
        () = wait_for_stop(stop_rx) => {
            killed_by_stop = true;
            #[cfg(windows)]
            if let Some(guard) = &tree_guard {
                guard.terminate();
            }
            #[cfg(unix)]
            group_guard.terminate();
            let _ = child.kill().await;
            child.wait().await.ok()
        }
        res = child.wait() => {
            Some(res.change_context(AppError::Unknown)?)
        }
    };

    let stopped = killed_by_stop || *stop_rx.borrow();
    #[cfg(windows)]
    drop(tree_guard);
    #[cfg(unix)]
    group_guard.disarm();

    let (stdout, stderr) = if killed_by_stop {
        let stdout = match timeout(Duration::from_millis(200), &mut stdout_task).await {
            Ok(Ok(out)) => out,
            _ => {
                stdout_task.abort();
                String::new()
            }
        };
        let stderr = match timeout(Duration::from_millis(200), &mut stderr_task).await {
            Ok(Ok(err)) => err,
            _ => {
                stderr_task.abort();
                String::new()
            }
        };
        (stdout, stderr)
    } else {
        (
            stdout_task.await.unwrap_or_default(),
            stderr_task.await.unwrap_or_default(),
        )
    };

    Ok(ChildOutcome {
        status,
        stdout,
        stderr,
        stopped,
    })
}

/// Stages `--download-archive` in a temporary copy and appends new archive IDs
/// to the real archive file only for completed media files that will actually
/// be handed off to segment/upload processing.
struct StagedArchive {
    target: PathBuf,
    staged: tempfile::TempPath,
    initial_entries: HashSet<String>,
}

impl StagedArchive {
    async fn prepare(target: &Path) -> AppResult<Self> {
        let initial_bytes = match fs::read(target).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).change_context(AppError::Unknown),
        };
        let initial_text = String::from_utf8_lossy(&initial_bytes);
        let initial_entries: HashSet<String> = initial_text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();

        let staged = tempfile::NamedTempFile::new()
            .change_context(AppError::Unknown)?
            .into_temp_path();
        if !initial_bytes.is_empty() {
            let mut staged_bytes = initial_bytes;
            if !staged_bytes.ends_with(b"\n") {
                staged_bytes.push(b'\n');
            }
            fs::write(&staged, &staged_bytes)
                .await
                .change_context(AppError::Unknown)?;
        }

        Ok(Self {
            target: target.to_path_buf(),
            staged,
            initial_entries,
        })
    }

    fn path(&self) -> &Path {
        &self.staged
    }

    async fn commit(&self, completed_count: usize) -> AppResult<()> {
        if completed_count == 0 {
            return Ok(());
        }
        let staged_bytes = match fs::read(&self.staged).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).change_context(AppError::Unknown),
        };
        let existing_bytes = match fs::read(&self.target).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).change_context(AppError::Unknown),
        };

        let mut known = self.initial_entries.clone();
        for line in String::from_utf8_lossy(&existing_bytes)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            known.insert(line.to_owned());
        }

        let mut to_commit = Vec::new();
        for line in String::from_utf8_lossy(&staged_bytes)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            if known.insert(line.to_owned()) {
                to_commit.push(line.to_owned());
                if to_commit.len() >= completed_count {
                    break;
                }
            }
        }
        if to_commit.is_empty() {
            return Ok(());
        }

        if let Some(parent) = self.target.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .await
                .change_context(AppError::Unknown)?;
        }

        let mut payload = String::new();
        if !existing_bytes.is_empty() && !existing_bytes.ends_with(b"\n") {
            payload.push('\n');
        }
        for entry in to_commit {
            payload.push_str(&entry);
            payload.push('\n');
        }

        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.target)
            .await
            .change_context(AppError::Unknown)?;
        file.write_all(payload.as_bytes())
            .await
            .change_context(AppError::Unknown)?;
        file.flush().await.change_context(AppError::Unknown)?;
        Ok(())
    }
}

// JSON lines preserve Unicode, spaces and embedded newlines in paths.
fn has_ffmpeg_location_arg(extra_args: &[String]) -> bool {
    extra_args
        .iter()
        .any(|arg| arg == "--ffmpeg-location" || arg.starts_with("--ffmpeg-location="))
}

fn resolve_ffmpeg_location() -> Option<PathBuf> {
    resolve_ffmpeg_location_with(tools::locate_ffmpeg(), std::env::var_os("PATH").as_deref())
}

fn resolve_ffmpeg_location_with(
    located: (PathBuf, tools::FfmpegSource),
    path_var: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let (program, source) = located;
    match source {
        tools::FfmpegSource::Config | tools::FfmpegSource::Bundled => {
            if program.is_file() || program.is_dir() {
                return Some(program);
            }
            if cfg!(windows) && program.extension().is_none() {
                let with_exe = program.with_extension("exe");
                if with_exe.is_file() {
                    return Some(with_exe);
                }
            }
            if program.components().count() == 1
                && let Some(name) = program.to_str()
            {
                return find_binary_in_path(name, path_var);
            }
            None
        }
        tools::FfmpegSource::Path => find_binary_in_path("ffmpeg", path_var),
    }
}

fn find_binary_in_path(program: &str, path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let candidates: Vec<String> = if cfg!(windows) {
        if program.to_ascii_lowercase().ends_with(".exe") {
            vec![program.to_string()]
        } else {
            vec![format!("{program}.exe"), program.to_string()]
        }
    } else {
        vec![program.to_string()]
    };
    std::env::split_paths(path_var?)
        .flat_map(|dir| candidates.iter().map(move |name| dir.join(name)))
        .find(|candidate| candidate.is_file())
}

fn completed_paths(reported: &str) -> AppResult<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for line in reported.lines().filter(|line| !line.trim().is_empty()) {
        let path: PathBuf = serde_json::from_str(line).change_context(AppError::Unknown)?;
        FileValidator::validate_completed_video(&path)?;
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn salvage_completed_paths(reported: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in reported.lines().filter(|line| !line.trim().is_empty()) {
        match serde_json::from_str::<PathBuf>(line) {
            Ok(path) => match FileValidator::validate_completed_video(&path) {
                Ok(()) => {
                    if !paths.contains(&path) {
                        paths.push(path);
                    }
                }
                Err(err) => {
                    warn!(path = %path.display(), error = %err, "停止时跳过未完成的输出记录");
                }
            },
            Err(err) => {
                warn!(error = %err, "停止时忽略截断的 yt-dlp 输出记录");
            }
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::time::Instant;

    async fn write_test_script(
        dir: &Path,
        name: &str,
        windows_src: &str,
        unix_src: &str,
    ) -> PathBuf {
        let script = dir.join(if cfg!(windows) {
            format!("{name}.cmd")
        } else {
            name.to_string()
        });
        let source = if cfg!(windows) { windows_src } else { unix_src };
        fs::write(&script, source).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .await
                .unwrap();
        }
        script
    }

    async fn wait_for_file(path: &Path) {
        timeout(Duration::from_secs(10), async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for marker {}", path.display()));
    }

    #[tokio::test]
    async fn download_exit_never_deletes_leftover_media() {
        for exit_code in [1, 0] {
            let dir = tempfile::tempdir().unwrap();
            #[cfg(windows)]
            let win_src = format!(
                "@echo off\r\n:next\r\nif \"%~1\"==\"\" goto done\r\nset \"arg=%~1\"\r\nif \"%arg:~0,5%\"==\"temp:\" exit /b 2\r\nif \"%arg:~0,5%\"==\"home:\" set \"output=%arg:~5%\"\r\nshift\r\ngoto next\r\n:done\r\necho partial>\"%output%\\unfinished.mp4.part\"\r\nexit /b {exit_code}\r\n",
            );
            #[cfg(not(windows))]
            let win_src = String::new();
            #[cfg(not(windows))]
            let unix_src = format!(
                "#!/bin/sh\nfor arg do\n case \"$arg\" in\n temp:*) exit 2;;\n home:*) output=${{arg#home:}};;\n esac\ndone\nprintf partial > \"$output/unfinished.mp4.part\"\nexit {exit_code}\n",
            );
            #[cfg(windows)]
            let unix_src = String::new();
            let script = write_test_script(dir.path(), "yt-dlp", &win_src, &unix_src).await;
            let downloader = YouTubeDownloader::new(DownloadConfig {
                ytdlp_bin: script.to_string_lossy().into_owned(),
                webpage_url: "https://example.invalid/video".into(),
                working_dir: dir.path().join("output"),
                download_archive: None,
                ..Default::default()
            });
            let result = downloader.run_ytdlp().await;
            assert_eq!(result.is_err(), exit_code != 0);
            assert!(
                dir.path().join("output/unfinished.mp4.part").is_file(),
                "exit {exit_code} removed unfinished media"
            );
        }
    }

    #[tokio::test]
    async fn only_reported_outputs_are_published_regardless_of_configured_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let actual = dir.path().join("video with spaces.webm");
        let stale = dir.path().join("video with spaces.mp4");
        fs::write(&actual, b"webm").await.unwrap();
        fs::write(&stale, b"old mp4").await.unwrap();
        fs::write(dir.path().join("video with spaces.info.json"), b"{}")
            .await
            .unwrap();
        let report = serde_json::to_string(&actual).unwrap();
        assert_eq!(
            completed_paths(&format!("{report}\n{report}\n")).unwrap(),
            [actual]
        );
        assert!(
            completed_paths("").unwrap().is_empty(),
            "archive hits must not reuse old files"
        );
    }

    #[test]
    fn resolve_ffmpeg_location_handles_config_bundled_and_path_sources() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let ffmpeg_bin = bin_dir.join(if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        });
        std::fs::write(&ffmpeg_bin, b"fake-ffmpeg").unwrap();

        assert_eq!(
            resolve_ffmpeg_location_with((ffmpeg_bin.clone(), tools::FfmpegSource::Config), None),
            Some(ffmpeg_bin.clone())
        );
        assert_eq!(
            resolve_ffmpeg_location_with((ffmpeg_bin.clone(), tools::FfmpegSource::Bundled), None),
            Some(ffmpeg_bin.clone())
        );

        let path_var = std::env::join_paths([bin_dir.as_path()]).unwrap();
        assert_eq!(
            resolve_ffmpeg_location_with(
                (PathBuf::from("ffmpeg"), tools::FfmpegSource::Path),
                Some(&path_var)
            ),
            Some(ffmpeg_bin)
        );
        assert_eq!(
            resolve_ffmpeg_location_with(
                (PathBuf::from("ffmpeg"), tools::FfmpegSource::Path),
                Some(std::ffi::OsStr::new(""))
            ),
            None
        );
        assert_eq!(
            resolve_ffmpeg_location_with(
                (
                    dir.path().join("missing-ffmpeg"),
                    tools::FfmpegSource::Config
                ),
                None
            ),
            None
        );
    }

    #[tokio::test]
    async fn ytdlp_receives_ffmpeg_location_and_runtime_proxy() {
        use crate::server::config::MediaProxy;

        let dir = tempfile::tempdir().unwrap();
        let args_log = dir.path().join("args.txt");
        let fake_ffmpeg = dir.path().join(if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        });
        fs::write(&fake_ffmpeg, b"ffmpeg-stub").await.unwrap();

        let script = dir.path().join(if cfg!(windows) {
            "yt-dlp.cmd"
        } else {
            "yt-dlp"
        });
        #[cfg(windows)]
        let source = format!(
            "@echo off\r\n:loop\r\nif \"%~1\"==\"\" exit /b 0\r\necho %~1>>\"{}\"\r\nshift\r\ngoto loop\r\n",
            args_log.display()
        );
        #[cfg(not(windows))]
        let source = format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  printf '%s\\n' \"$arg\" >> \"{}\"\ndone\nexit 0\n",
            args_log.display()
        );
        fs::write(&script, source).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .await
                .unwrap();
        }

        let downloader = YouTubeDownloader::new(DownloadConfig {
            ytdlp_bin: script.to_string_lossy().into_owned(),
            webpage_url: "https://example.invalid/watch?v=123".into(),
            ffmpeg_location: Some(fake_ffmpeg.clone()),
            download_archive: None,
            ..Default::default()
        });
        let runtime_cfg = RuntimeDownloadConfig {
            output_dir: dir.path().join("out"),
            suffix: "mp4".into(),
            mesio_media_proxy: Some(
                MediaProxy::try_from("http://127.0.0.1:7890".to_string()).unwrap(),
            ),
            ..Default::default()
        };

        downloader
            .download(Box::new(|_| {}), runtime_cfg)
            .await
            .unwrap();

        let recorded: Vec<String> = fs::read_to_string(&args_log)
            .await
            .unwrap()
            .lines()
            .map(|line| line.trim().to_string())
            .collect();
        let ff_pos = recorded
            .iter()
            .position(|a| a == "--ffmpeg-location")
            .expect("--ffmpeg-location should be passed to yt-dlp");
        assert_eq!(
            recorded.get(ff_pos + 1).map(String::as_str),
            Some(fake_ffmpeg.to_string_lossy().as_ref())
        );
        let proxy_pos = recorded
            .iter()
            .position(|a| a == "--proxy")
            .expect("--proxy should be passed to yt-dlp");
        assert_eq!(
            recorded.get(proxy_pos + 1).map(String::as_str),
            Some("http://127.0.0.1:7890")
        );
    }

    #[tokio::test]
    async fn missing_partial_and_non_media_reports_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "missing.mp4",
            "video.mp4.part",
            "video.info.json",
            "empty.mp4",
        ] {
            let path = dir.path().join(name);
            if name != "missing.mp4" {
                fs::write(
                    &path,
                    if name == "empty.mp4" {
                        b"".as_slice()
                    } else {
                        b"fixture"
                    },
                )
                .await
                .unwrap();
            }
            assert!(completed_paths(&serde_json::to_string(&path).unwrap()).is_err());
        }
    }

    #[test]
    fn positional_url_is_preceded_by_double_dash_terminator() {
        let downloader = YouTubeDownloader::new(DownloadConfig {
            webpage_url: "--exec=evil".into(),
            download_url: Some("-o=injected".into()),
            ..Default::default()
        });
        let ytdlp_cmd = downloader
            .build_ytdlp_command(Some(Path::new("archive.txt")), Path::new("manifest.jsonl"));
        let ytdlp_args: Vec<String> = ytdlp_cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            ytdlp_args.ends_with(&["--".to_string(), "-o=injected".to_string()]),
            "yt-dlp args must end with `-- <url>`, got: {ytdlp_args:?}"
        );

        let yta_cmd = downloader.build_ytarchive_command(Path::new("out/video"), "mp4");
        let yta_args: Vec<String> = yta_cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            yta_args.ends_with(&[
                "--".to_string(),
                "--exec=evil".to_string(),
                "best".to_string()
            ]),
            "ytarchive args must end with `-- <url> best`, got: {yta_args:?}"
        );
    }

    #[tokio::test]
    async fn stop_promptly_kills_active_child_without_pipe_deadlock() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started.marker");
        let archive = dir.path().join("archive.txt");

        // Write ~195 KiB (>3x 64 KiB pipe buffer) to BOTH stdout and stderr
        // BEFORE touching `started.marker`, then block in a long-running child.
        // Without concurrent pipe draining, the child would deadlock before
        // creating `started.marker`; without active kill, `stop()` would wait 30s.
        let win_src = "@echo off\r\n\
set \"line=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"\r\n\
for /L %%i in (1,1,1500) do (\r\n\
    echo %line%\r\n\
    echo %line% 1>&2\r\n\
)\r\n\
echo ready>\"%~dp0started.marker\"\r\n\
ping -n 31 127.0.0.1 >nul\r\n";
        let unix_src = "#!/bin/sh\n\
line='0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'\n\
i=0\n\
while [ \"$i\" -lt 1500 ]; do\n\
    printf '%s\\n' \"$line\"\n\
    printf '%s\\n' \"$line\" >&2\n\
    i=$((i + 1))\n\
done\n\
printf ready > \"$(dirname \"$0\")/started.marker\"\n\
sleep 30\n";
        let script = write_test_script(dir.path(), "yt-dlp", win_src, unix_src).await;

        let downloader = Arc::new(YouTubeDownloader::new(DownloadConfig {
            ytdlp_bin: script.to_string_lossy().into_owned(),
            webpage_url: "https://example.invalid/live".into(),
            download_archive: Some(archive.clone()),
            ..Default::default()
        }));
        let runtime_cfg = RuntimeDownloadConfig {
            output_dir: dir.path().join("output"),
            suffix: "mp4".into(),
            ..Default::default()
        };

        let segments = Arc::new(Mutex::new(Vec::new()));
        let seg_clone = segments.clone();
        let dl_clone = downloader.clone();
        let handle = tokio::spawn(async move {
            dl_clone
                .download(
                    Box::new(move |ev| {
                        if let SegmentEvent::Segment(info) = ev {
                            seg_clone.lock().unwrap().push(info.prev_file_path);
                        }
                    }),
                    runtime_cfg,
                )
                .await
        });

        wait_for_file(&marker).await;

        let stop_started = Instant::now();
        downloader.stop().await.unwrap();
        let status = timeout(Duration::from_secs(1), handle)
            .await
            .expect("download task must exit within <1s after stop()")
            .unwrap()
            .unwrap();

        assert!(
            stop_started.elapsed() < Duration::from_secs(1),
            "stop took {:?}",
            stop_started.elapsed()
        );
        assert_eq!(status, DownloadStatus::StreamEnded);
        assert!(segments.lock().unwrap().is_empty());
        assert!(
            !archive.exists(),
            "killed incomplete download must not create archive.txt"
        );
    }

    #[tokio::test]
    async fn completed_files_archived_at_stop_race_boundary_are_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("archived.marker");
        let archive = dir.path().join("archive.txt");
        fs::write(&archive, "youtube already_done\n").await.unwrap();

        // Simulate `stop()` hitting `yt-dlp` right after `after_move` and
        // `--download-archive` recorded the finalized video, while post-video
        // cleanup is still running.
        let win_src = "@echo off\r\n\
set \"script_dir=%~dp0\"\r\n\
:next\r\n\
if \"%~1\"==\"\" goto done\r\n\
if \"%~1\"==\"--download-archive\" goto take_archive\r\n\
if \"%~1\"==\"--print-to-file\" goto take_manifest\r\n\
set \"arg=%~1\"\r\n\
if \"%arg:~0,5%\"==\"home:\" set \"output=%arg:~5%\"\r\n\
shift /1\r\n\
goto next\r\n\
:take_archive\r\n\
shift /1\r\n\
set \"archive=%~1\"\r\n\
shift /1\r\n\
goto next\r\n\
:take_manifest\r\n\
shift /1\r\n\
shift /1\r\n\
set \"manifest=%~1\"\r\n\
shift /1\r\n\
goto next\r\n\
:done\r\n\
set \"video=%output%\\finalized.mp4\"\r\n\
echo completed-video-payload>\"%video%\"\r\n\
set \"json_video=%video:\\=/%\"\r\n\
echo \"%json_video%\">>\"%manifest%\"\r\n\
echo youtube race_video_42>>\"%archive%\"\r\n\
echo ready>\"%script_dir%archived.marker\"\r\n\
ping -n 31 127.0.0.1 >nul\r\n";
        let unix_src = "#!/bin/sh\n\
while [ \"$#\" -gt 0 ]; do\n\
    case \"$1\" in\n\
        --download-archive)\n\
            archive=\"$2\"\n\
            shift 2\n\
            ;;\n\
        --print-to-file)\n\
            manifest=\"$3\"\n\
            shift 3\n\
            ;;\n\
        home:*)\n\
            output=\"${1#home:}\"\n\
            shift\n\
            ;;\n\
        *)\n\
            shift\n\
            ;;\n\
    esac\n\
done\n\
video=\"$output/finalized.mp4\"\n\
printf 'completed-video-payload' > \"$video\"\n\
printf '\"%s\"\\n' \"$video\" >> \"$manifest\"\n\
printf 'youtube race_video_42\\n' >> \"$archive\"\n\
printf ready > \"$(dirname \"$0\")/archived.marker\"\n\
sleep 30\n";
        let script = write_test_script(dir.path(), "yt-dlp", win_src, unix_src).await;

        let downloader = Arc::new(YouTubeDownloader::new(DownloadConfig {
            ytdlp_bin: script.to_string_lossy().into_owned(),
            webpage_url: "https://example.invalid/watch?v=race_video_42".into(),
            download_archive: Some(archive.clone()),
            ..Default::default()
        }));
        let out_dir = dir.path().join("output");
        let runtime_cfg = RuntimeDownloadConfig {
            output_dir: out_dir.clone(),
            suffix: "mp4".into(),
            ..Default::default()
        };

        let delivered = Arc::new(Mutex::new(Vec::new()));
        let delivered_clone = delivered.clone();
        let dl_clone = downloader.clone();
        let handle = tokio::spawn(async move {
            dl_clone
                .download(
                    Box::new(move |ev| {
                        if let SegmentEvent::Segment(info) = ev {
                            delivered_clone.lock().unwrap().push(info.prev_file_path);
                        }
                    }),
                    runtime_cfg,
                )
                .await
        });

        wait_for_file(&marker).await;

        let stop_started = Instant::now();
        downloader.stop().await.unwrap();
        let status = timeout(Duration::from_secs(1), handle)
            .await
            .expect("stopped task must finish within <1s")
            .unwrap()
            .unwrap();

        assert!(stop_started.elapsed() < Duration::from_secs(1));
        assert_eq!(status, DownloadStatus::StreamEnded);

        let paths = delivered.lock().unwrap().clone();
        assert_eq!(paths.len(), 1, "completed video must be handed off on stop");
        assert!(paths[0].ends_with("finalized.mp4"));
        assert!(paths[0].is_file());

        let archive_content = fs::read_to_string(&archive).await.unwrap();
        assert!(archive_content.contains("youtube already_done"));
        assert!(archive_content.contains("youtube race_video_42"));
    }

    #[tokio::test]
    async fn stop_without_completed_media_never_poisons_archive() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("staged.marker");
        let archive = dir.path().join("archive.txt");
        fs::write(&archive, "youtube keep_me\n").await.unwrap();

        // Even if a child process wrote to `--download-archive` while only a
        // `.part` file existed (no `after_move` completed video), `stop()` must
        // not commit that un-delivered video ID into the real `archive.txt`.
        let win_src = "@echo off\r\n\
set \"script_dir=%~dp0\"\r\n\
:next\r\n\
if \"%~1\"==\"\" goto done\r\n\
if \"%~1\"==\"--download-archive\" goto take_archive\r\n\
set \"arg=%~1\"\r\n\
if \"%arg:~0,5%\"==\"home:\" set \"output=%arg:~5%\"\r\n\
shift /1\r\n\
goto next\r\n\
:take_archive\r\n\
shift /1\r\n\
set \"archive=%~1\"\r\n\
shift /1\r\n\
goto next\r\n\
:done\r\n\
echo partial>\"%output%\\incomplete.mp4.part\"\r\n\
echo youtube unmerged_99>>\"%archive%\"\r\n\
echo ready>\"%script_dir%staged.marker\"\r\n\
ping -n 31 127.0.0.1 >nul\r\n";
        let unix_src = "#!/bin/sh\n\
while [ \"$#\" -gt 0 ]; do\n\
    case \"$1\" in\n\
        --download-archive)\n\
            archive=\"$2\"\n\
            shift 2\n\
            ;;\n\
        home:*)\n\
            output=\"${1#home:}\"\n\
            shift\n\
            ;;\n\
        *)\n\
            shift\n\
            ;;\n\
    esac\n\
done\n\
printf partial > \"$output/incomplete.mp4.part\"\n\
printf 'youtube unmerged_99\\n' >> \"$archive\"\n\
printf ready > \"$(dirname \"$0\")/staged.marker\"\n\
sleep 30\n";
        let script = write_test_script(dir.path(), "yt-dlp", win_src, unix_src).await;

        let downloader = Arc::new(YouTubeDownloader::new(DownloadConfig {
            ytdlp_bin: script.to_string_lossy().into_owned(),
            webpage_url: "https://example.invalid/watch?v=unmerged_99".into(),
            download_archive: Some(archive.clone()),
            ..Default::default()
        }));
        let runtime_cfg = RuntimeDownloadConfig {
            output_dir: dir.path().join("output"),
            suffix: "mp4".into(),
            ..Default::default()
        };

        let delivered = Arc::new(Mutex::new(Vec::new()));
        let delivered_clone = delivered.clone();
        let dl_clone = downloader.clone();
        let handle = tokio::spawn(async move {
            dl_clone
                .download(
                    Box::new(move |ev| {
                        if let SegmentEvent::Segment(info) = ev {
                            delivered_clone.lock().unwrap().push(info.prev_file_path);
                        }
                    }),
                    runtime_cfg,
                )
                .await
        });

        wait_for_file(&marker).await;
        downloader.stop().await.unwrap();
        let status = timeout(Duration::from_secs(1), handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        assert_eq!(status, DownloadStatus::StreamEnded);
        assert!(delivered.lock().unwrap().is_empty());
        assert!(dir.path().join("output/incomplete.mp4.part").is_file());

        let archive_content = fs::read_to_string(&archive).await.unwrap();
        assert_eq!(archive_content, "youtube keep_me\n");
    }

    #[tokio::test]
    async fn ytarchive_stop_kills_active_child_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("yta_started.marker");

        let win_src = "@echo off\r\n\
echo ready>\"%~dp0yta_started.marker\"\r\n\
ping -n 31 127.0.0.1 >nul\r\n";
        let unix_src = "#!/bin/sh\n\
printf ready > \"$(dirname \"$0\")/yta_started.marker\"\n\
sleep 30\n";
        let script = write_test_script(dir.path(), "ytarchive", win_src, unix_src).await;

        let downloader = Arc::new(YouTubeDownloader::new(DownloadConfig {
            backend: Backend::YtArchive,
            ytarchive_bin: script.to_string_lossy().into_owned(),
            webpage_url: "https://example.invalid/live".into(),
            ..Default::default()
        }));
        let runtime_cfg = RuntimeDownloadConfig {
            output_dir: dir.path().join("output"),
            suffix: "mp4".into(),
            ..Default::default()
        };

        let dl_clone = downloader.clone();
        let handle =
            tokio::spawn(async move { dl_clone.download(Box::new(|_| {}), runtime_cfg).await });

        wait_for_file(&marker).await;
        let stop_started = Instant::now();
        downloader.stop().await.unwrap();
        let status = timeout(Duration::from_secs(1), handle)
            .await
            .expect("ytarchive task must exit within <1s after stop()")
            .unwrap()
            .unwrap();

        assert!(stop_started.elapsed() < Duration::from_secs(1));
        assert_eq!(status, DownloadStatus::StreamEnded);
    }
}
