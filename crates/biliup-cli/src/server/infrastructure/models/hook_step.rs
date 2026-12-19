use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::workbench::retention::{self, Retention};
use crate::tools;
use error_stack::{ResultExt, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::fs;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tracing::{error, info};

/// 钩子步骤枚举：支持多种操作格式
/// 既支持 key-value 形式（如 {run: "..."}），也支持纯字符串（如 "rm"）
#[derive(PartialEq, Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HookStep {
    /// 执行命令格式：`{run: "command"}`。
    ///
    /// 默认把**换行分隔的文件路径**写到 stdin；加上 `json = true` 后改成写一个
    /// JSON 对象（`name` / `url` / `room_title` / `start_time` / `end_time` / `file_list`），
    /// 与 Python 版 biliup 的 downloaded_processor 入参一致，现有脚本可以直接复用。
    Run {
        run: String,
        #[serde(default, skip_serializing_if = "is_false")]
        json: bool,
    },
    /// 移动文件格式：{mv: "target_dir"}
    Move { mv: String },
    /// 上传结果回调；在任何文件后处理之前由上传流程执行。
    Webhook { webhook: String },
    /// ts→mp4 无重编码 remux 格式：{remux: "mp4"}
    /// 解决 B 站对 .ts 直传时常见的 "时间戳跳变" 转码失败。
    /// 用 ffmpeg `-c copy -fflags +genpts+igndts -bsf:a aac_adtstoasc -movflags +faststart`，
    /// 重新生成 PTS。仅当输入扩展名为 .ts/.m2ts 时生效；其它格式跳过。
    /// 路径列表会被原地替换为新生成的 .mp4，原文件登记为成品的来源，随后由后处理 rm 一起清理。
    Remux { remux: String },
    /// Native masking and danmaku burn-in, sharing the manual export engine.
    Render {
        render: crate::server::common::processing::model::RenderRecipe,
    },
    /// 删除文件格式："rm"
    Remove(String),
}

const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(4 * 60 * 60);
const HOOK_TIMEOUT_ENV: &str = "BILIUP_HOOK_TIMEOUT_SECS";
const DEFAULT_HOOK_LOG: &str = "download.log";

fn configured_hook_timeout() -> Duration {
    std::env::var(HOOK_TIMEOUT_ENV)
        .ok()
        .and_then(|raw| parse_hook_timeout_secs(&raw))
        .unwrap_or(DEFAULT_HOOK_TIMEOUT)
}

fn parse_hook_timeout_secs(raw: &str) -> Option<Duration> {
    let secs = raw.trim().parse::<u64>().ok().filter(|&secs| secs > 0)?;
    Some(Duration::from_secs(secs))
}

struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    fn new(handle: tokio::task::JoinHandle<T>) -> Self {
        Self(Some(handle))
    }

    async fn join(mut self) -> Result<T, tokio::task::JoinError> {
        self.0.take().expect("task handle present").await
    }

    fn abort(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.abort();
    }
}

#[cfg(windows)]
struct ProcessTreeGuard {
    job: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: Windows Job Object HANDLEs are process-wide kernel handles safe to send/share across threads.
#[cfg(windows)]
unsafe impl Send for ProcessTreeGuard {}
#[cfg(windows)]
unsafe impl Sync for ProcessTreeGuard {}

#[cfg(windows)]
impl ProcessTreeGuard {
    fn configure_command(_command: &mut tokio::process::Command) {}

    fn new() -> Self {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::JobObjects::{
                CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
        };

        // SAFETY: null security attributes and unnamed job object are valid Win32 inputs.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "创建 Hook Job Object 失败，退回单进程清理"
            );
            return Self {
                job: std::ptr::null_mut(),
            };
        }

        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `info` matches `JobObjectExtendedLimitInformation` layout and size.
        let ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "配置 Hook Job Object KILL_ON_JOB_CLOSE 失败，退回单进程清理"
            );
            // SAFETY: `job` is a valid newly-created handle.
            unsafe {
                let _ = CloseHandle(job);
            }
            return Self {
                job: std::ptr::null_mut(),
            };
        }

        Self { job }
    }

    fn attach(&mut self, child: &tokio::process::Child) {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        if self.job.is_null() {
            return;
        }
        if let Some(raw) = child.raw_handle() {
            // SAFETY: both `self.job` and `raw` (live `Child` process handle) are valid handles.
            let ok = unsafe { AssignProcessToJobObject(self.job, raw.cast()) };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                tracing::debug!(error = %err, "附加子进程至 Hook Job Object 未生效");
            }
        }
    }

    fn terminate(&mut self) {
        use windows_sys::Win32::{
            Foundation::CloseHandle, System::JobObjects::TerminateJobObject,
        };
        if !self.job.is_null() {
            let job = std::mem::replace(&mut self.job, std::ptr::null_mut());
            // SAFETY: `job` is owned exclusively by `self`.
            unsafe {
                let _ = TerminateJobObject(job, 1);
                let _ = CloseHandle(job);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !self.job.is_null() {
            let job = std::mem::replace(&mut self.job, std::ptr::null_mut());
            // SAFETY: `job` is owned exclusively by `self`; closing the last handle with
            // `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` terminates all remaining processes in the job.
            unsafe {
                let _ = CloseHandle(job);
            }
        }
    }
}

#[cfg(unix)]
struct ProcessTreeGuard {
    pgid: Option<libc::pid_t>,
}

#[cfg(unix)]
impl ProcessTreeGuard {
    fn configure_command(command: &mut tokio::process::Command) {
        command.process_group(0);
    }

    fn new() -> Self {
        Self { pgid: None }
    }

    fn attach(&mut self, child: &tokio::process::Child) {
        self.pgid = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|&pgid| pgid > 0);
    }

    fn terminate(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            // SAFETY: `-pgid` signals the dedicated process group created via `process_group(0)`.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[cfg(not(any(unix, windows)))]
struct ProcessTreeGuard;

#[cfg(not(any(unix, windows)))]
impl ProcessTreeGuard {
    fn configure_command(_command: &mut tokio::process::Command) {}
    fn new() -> Self {
        Self
    }
    fn attach(&mut self, _child: &tokio::process::Child) {}
    fn terminate(&mut self) {}
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Only marked stdout lines are parsed, with a bounded line buffer. Stderr and
/// ordinary (possibly non-UTF8) output cannot replace the upload file list.
#[derive(Default)]
struct HookOutputCapture {
    line: Vec<u8>,
    overflow: bool,
    result: Option<String>,
    error: Option<&'static str>,
}
impl HookOutputCapture {
    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if byte == b'\n' {
                self.end_line();
            } else if self.line.len() < 1024 * 1024 {
                self.line.push(byte);
            } else {
                self.overflow = true;
            }
        }
    }
    fn end_line(&mut self) {
        if let Some(json) = self.line.strip_prefix(b"BILIUP_OUTPUT=") {
            if self.overflow {
                self.error = Some("BILIUP_OUTPUT 超过 1 MiB");
            } else if self.result.is_some() {
                self.error = Some("每个脚本只能输出一条 BILIUP_OUTPUT");
            } else {
                match std::str::from_utf8(json) {
                    Ok(json) => self.result = Some(json.trim_end_matches('\r').to_string()),
                    Err(_) => self.error = Some("BILIUP_OUTPUT 必须使用 UTF-8 JSON"),
                }
            }
        }
        self.line.clear();
        self.overflow = false;
    }
    fn finish(mut self) -> AppResult<Option<String>> {
        self.end_line();
        if let Some(error) = self.error {
            bail!(AppError::Custom(error.into()));
        }
        Ok(self.result)
    }
}

impl HookStep {
    /// 执行钩子步骤操作
    ///
    /// # 参数
    /// * `video_paths` - 视频文件路径列表
    ///
    /// # 返回
    /// 执行成功返回Ok(())，失败返回错误信息
    pub async fn execute(&self, video_paths: &[&Path]) -> AppResult<()> {
        self.execute_with_retention(video_paths, None).await
    }

    /// 同 [`Self::execute`]；给了 `retention` 时 `rm` 对切片工作台记录的分段按引用与保留期推迟删除，
    /// `mv` 之后更新分段的路径（见 [`retention`]）。
    pub async fn execute_with_retention(
        &self,
        video_paths: &[&Path],
        retention: Option<&Retention>,
    ) -> AppResult<()> {
        match self {
            HookStep::Run { run, .. } => {
                // 执行自定义命令
                let paths: Vec<String> = video_paths
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                if paths.is_empty() {
                    return Err(AppError::Unknown.into());
                }
                let paths_str = paths.join("\n");
                self.execute_command(run, paths_str.as_bytes()).await?;
            }
            HookStep::Move { mv } => {
                // 移动文件到指定目录
                self.move_file(video_paths, mv, retention.map(|r| &r.pool))
                    .await?;
            }
            HookStep::Webhook { .. } => {
                bail!(AppError::Custom(
                    "webhook 只支持上传结束后的结果回调".into()
                ));
            }
            HookStep::Render { .. } => {
                bail!(AppError::Custom(
                    "render requires the path-mutating processing API".into()
                ));
            }
            HookStep::Remux { remux } => {
                bail!(AppError::Custom(format!(
                    "remux step needs the path-mutating execute_paths API; \
                     called via the legacy execute path with target={}",
                    remux
                )));
            }
            HookStep::Remove(cmd) if cmd == "rm" => match retention {
                Some(retention) => {
                    retention::remove(retention, video_paths)
                        .await
                        .change_context(AppError::Unknown)?;
                }
                None => HookStep::remove_file(video_paths).await?,
            },
            HookStep::Remove(cmd) => {
                // 未知命令，返回错误
                bail!(AppError::Custom(format!("Unknown command: {}", cmd)));
            }
        }
        Ok(())
    }

    /// Path-mutating variant: lets steps swap entries in the working set
    /// (e.g. Remux replaces .ts with the newly-created .mp4).
    pub async fn execute_paths(&self, video_paths: &mut [PathBuf]) -> AppResult<()> {
        self.execute_paths_with_source(video_paths, None).await
    }

    pub async fn execute_paths_with_source(
        &self,
        video_paths: &mut [PathBuf],
        source: Option<&crate::server::common::processing::model::RenderSource>,
    ) -> AppResult<()> {
        match self {
            HookStep::Render { render } => {
                if let Some(input) = video_paths.first() {
                    let xml = video_paths
                        .iter()
                        .skip(1)
                        .find(|p| p.extension().is_some_and(|e| e == "xml"));
                    let output = crate::server::common::processing::engine::process_video(
                        input,
                        xml.map(PathBuf::as_path),
                        render,
                        source,
                    )
                    .await
                    .map_err(AppError::Custom)?;
                    video_paths[0] = output;
                }
            }

            HookStep::Remux { remux } => {
                let target = remux.to_lowercase();
                if target != "mp4" {
                    bail!(AppError::Custom(format!(
                        "remux: only target=\"mp4\" supported, got {}",
                        remux
                    )));
                }
                for p in video_paths.iter_mut() {
                    let ext = p
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_lowercase())
                        .unwrap_or_default();
                    if ext != "ts" && ext != "m2ts" {
                        info!("remux: skipping non-ts file {}", p.display());
                        continue;
                    }
                    let mp4 = p.with_extension("mp4");
                    if mp4.exists()
                        && tokio::fs::metadata(&mp4)
                            .await
                            .map(|m| m.len() > 0)
                            .unwrap_or(false)
                    {
                        info!("remux: reusing existing {}", mp4.display());
                        *p = mp4;
                        continue;
                    }
                    Self::ffmpeg_remux_to_mp4(p, &mp4).await?;
                    *p = mp4;
                }
            }
            other => {
                // For non-path-mutating steps, fall back to the read-only API.
                let refs: Vec<&Path> = video_paths.iter().map(|p| p.as_path()).collect();
                other.execute(&refs).await?;
            }
        }
        Ok(())
    }

    async fn ffmpeg_remux_to_mp4(src: &Path, dst: &Path) -> AppResult<()> {
        let mut observation = crate::server::common::upload_observation::TaskObservation::current()
            .map(|task| task.begin_processing("remux", src));
        let result = Self::ffmpeg_remux_observed(src, dst, observation.as_ref()).await;
        if let Some(observation) = observation.as_mut() {
            match &result {
                Ok(()) => observation.finish(Some(dst), None),
                Err(error) => observation.finish(None, Some(&error.to_string())),
            }
        }
        result
    }

    async fn ffmpeg_remux_observed(
        src: &Path,
        dst: &Path,
        task: Option<&crate::server::common::upload_observation::ProcessingObservation>,
    ) -> AppResult<()> {
        info!("remux ts→mp4: {} → {}", src.display(), dst.display());
        use crate::server::common::processing::engine;
        let cancel = tokio_util::sync::CancellationToken::new();
        let duration = engine::probe(src, &cancel)
            .await
            .map_err(AppError::Custom)?
            .duration_ms;
        if let Some(task) = task {
            task.progress(0, duration);
        }
        // Publish only a completed container; failed/interrupted writes must not be mistaken for reusable MP4s.
        let temp = tempfile::Builder::new()
            .prefix(".biliup-remux-")
            .suffix(".mp4")
            .tempfile_in(dst.parent().unwrap_or_else(|| Path::new(".")))
            .map_err(|e| AppError::Custom(e.to_string()))?
            .into_temp_path();
        let mut command = tools::ffmpeg_command();
        command
            .args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "warning",
                "-y",
                "-progress",
                "pipe:1",
                "-fflags",
                "+genpts+igndts",
                "-i",
            ])
            .arg(src)
            .args([
                "-c",
                "copy",
                "-bsf:a",
                "aac_adtstoasc",
                "-movflags",
                "+faststart",
                "-avoid_negative_ts",
                "make_zero",
            ])
            .arg(&temp);
        engine::run_process(
            command,
            &cancel,
            Duration::from_secs(180),
            |processed, _| {
                if let Some(task) = task {
                    task.progress(processed, duration);
                }
            },
        )
        .await
        .map_err(AppError::Custom)?;
        let meta = tokio::fs::metadata(&temp)
            .await
            .map_err(|e| AppError::Custom(e.to_string()))?;
        if meta.len() == 0 {
            bail!(AppError::Custom("remux produced an empty MP4".into()));
        }
        temp.persist_noclobber(dst)
            .map_err(|e| AppError::Custom(e.to_string()))?;
        if let Some(task) = task {
            task.progress(duration.unwrap_or(0), duration);
        }
        info!(
            "remux done {} ({:.1} MiB)",
            dst.display(),
            meta.len() as f64 / 1048576.0
        );
        Ok(())
    }

    /// 执行钩子步骤操作
    ///
    /// # 参数
    /// * `video_paths` - 视频文件路径列表
    ///
    /// # 返回
    /// 执行成功返回Ok(())，失败返回错误信息
    pub async fn execute_with(&self, src: &[u8]) -> AppResult<()> {
        match self {
            HookStep::Run { run, .. } => {
                self.execute_command(run, src).await?;
            }
            cmd => {
                // 未知命令，返回错误
                bail!(AppError::Custom(format!("不支持的命令: {:?}", cmd)));
            }
        }
        Ok(())
    }

    /// 执行自定义命令，将视频路径作为标准输入传入
    ///
    /// # 参数
    /// * `cmd` - 要执行的命令字符串
    /// * `video_paths` - 视频文件路径列表
    async fn execute_command(&self, cmd: &str, src: &[u8]) -> AppResult<()> {
        self.execute_command_result(cmd, src, false)
            .await
            .map(|_| ())
    }

    /// Downloaded hooks may report exact replacement paths on stdout. Ordinary
    /// output stays byte-for-byte in the log; no directory discovery is used.
    pub(crate) async fn execute_downloaded(&self, src: &[u8]) -> AppResult<Option<String>> {
        match self {
            Self::Run { run, .. } => self.execute_command_result(run, src, true).await,
            _ => bail!(AppError::Custom("downloaded_processor 仅支持 run".into())),
        }
    }

    async fn execute_command_result(
        &self,
        cmd: &str,
        src: &[u8],
        capture: bool,
    ) -> AppResult<Option<String>> {
        self.execute_command_result_inner(
            cmd,
            src,
            capture,
            configured_hook_timeout(),
            Path::new(DEFAULT_HOOK_LOG),
        )
        .await
    }

    async fn execute_command_result_inner(
        &self,
        cmd: &str,
        src: &[u8],
        capture: bool,
        timeout: Duration,
        log_file: &Path,
    ) -> AppResult<Option<String>> {
        // 1. 跨平台 Shell 处理 (对应 shell=True)
        // Windows 使用 "cmd /C"，Unix/Mac 使用 "sh -c"
        #[cfg(windows)]
        let mut command = {
            let mut command = tools::command("cmd");
            // cmd parses shell syntax, not the C runtime's escaped argv syntax.
            // /S removes this outer pair while preserving quotes in the script.
            command
                .args(["/D", "/S", "/C"])
                .raw_arg(format!("\"{cmd}\""));
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = tools::command("sh");
            command.arg("-c").arg(cmd);
            command
        };

        ProcessTreeGuard::configure_command(&mut command);
        let mut tree_guard = ProcessTreeGuard::new();
        let mut process = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .change_context(AppError::Unknown)?;
        tree_guard.attach(&process);

        // Drain stdout/stderr while supplying a potentially large session list.
        // A notification-only command is allowed to close stdin without reading.
        let stdin = process.stdin.take();
        let src = src.to_vec();
        let stdin_task = AbortOnDrop::new(tokio::spawn(async move {
            if let Some(mut stdin) = stdin {
                match stdin.write_all(&src).await {
                    Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                    result => result,
                }
            } else {
                Ok(())
            }
        }));

        let stdout = process
            .stdout
            .take()
            .ok_or(AppError::Custom("Failed to capture stdout".to_string()))?;
        let stderr = process
            .stderr
            .take()
            .ok_or(AppError::Custom("Failed to capture stderr".to_string()))?;

        // 子命令输出可能是 GBK、UTF-8 或任意字节流。这里不能按文本解码，
        // 而是原样转发到控制台并追加到 Web 可查看的日志文件。
        let stdout_log = log_file.to_path_buf();
        let stdout_task = AbortOnDrop::new(tokio::spawn(async move {
            Self::tee_command_result(stdout, tokio::io::stdout(), &stdout_log, capture).await
        }));
        let stderr_log = log_file.to_path_buf();
        let stderr_task = AbortOnDrop::new(tokio::spawn(async move {
            Self::tee_command_output(stderr, tokio::io::stderr(), &stderr_log).await
        }));

        let timed = tokio::time::timeout(timeout, async {
            let status = process.wait().await.change_context(AppError::Unknown)?;
            stdin_task
                .join()
                .await
                .change_context(AppError::Unknown)?
                .change_context(AppError::Unknown)?;
            let result = stdout_task.join().await.change_context(AppError::Unknown)??;
            stderr_task.join().await.change_context(AppError::Unknown)??;
            Ok::<_, error_stack::Report<AppError>>((status, result))
        })
        .await;

        let (status, result) = match timed {
            Ok(outcome) => outcome?,
            Err(_) => {
                error!(
                    timeout_secs = timeout.as_secs(),
                    cmd = cmd,
                    "自定义后处理命令超时，正在终止进程树"
                );
                tree_guard.terminate();
                let _ = process.kill().await;
                let _ = tokio::time::timeout(Duration::from_secs(5), process.wait()).await;
                bail!(AppError::Custom(format!(
                    "Hook command timed out after {:?}",
                    timeout
                )));
            }
        };

        tree_guard.terminate();

        if !status.success() {
            bail!(AppError::Custom(format!(
                "Command failed with status: {}",
                status
            )));
        }

        Ok(result)
    }

    async fn tee_command_output<R, W>(
        reader: R,
        terminal: W,
        log_file: &Path,
    ) -> AppResult<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        Self::tee_command_result(reader, terminal, log_file, false)
            .await
            .map(|_| ())
    }

    async fn tee_command_result<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        mut reader: R,
        mut terminal: W,
        log_file: &Path,
        capture: bool,
    ) -> AppResult<Option<String>> {
        let mut result = HookOutputCapture::default();
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_file)
            .await
            .change_context(AppError::Unknown)?;
        let mut buf = [0; 8192];
        loop {
            let n = reader
                .read(&mut buf)
                .await
                .change_context(AppError::Unknown)?;
            if n == 0 {
                break;
            }
            if capture {
                result.feed(&buf[..n]);
            }
            terminal
                .write_all(&buf[..n])
                .await
                .change_context(AppError::Unknown)?;
            log.write_all(&buf[..n])
                .await
                .change_context(AppError::Unknown)?;
        }
        terminal.flush().await.change_context(AppError::Unknown)?;
        log.flush().await.change_context(AppError::Unknown)?;
        result.finish()
    }

    /// 移动文件到指定目录
    ///
    /// # 参数
    /// * `video_paths` - 视频文件路径列表
    /// * `target_dir` - 目标目录路径
    async fn move_file(
        &self,
        video_paths: &[&Path],
        target_dir: &str,
        pool: Option<&ConnectionPool>,
    ) -> AppResult<()> {
        let target_path = Path::new(target_dir);

        if !target_path.exists() {
            fs::create_dir_all(target_path)
                .await
                .change_context(AppError::Unknown)?;
        }

        for video_path in video_paths {
            let destination = self.move_single_file(video_path, target_path).await?;
            retention::moved(pool, video_path, &destination).await;
        }
        Ok(())
    }

    /// 移动单个文件，支持跨文件系统
    async fn move_single_file(&self, source: &Path, target_dir: &Path) -> AppResult<PathBuf> {
        let file_name = source
            .file_name()
            .ok_or(AppError::Custom("Invalid file name".to_string()))?;
        let destination = target_dir.join(file_name);

        info!("Moving {} to {}", source.display(), destination.display());

        // 先尝试 rename（快速，仅同文件系统）
        match fs::rename(source, &destination).await {
            Ok(_) => Ok(destination),
            Err(e) => {
                // 检查是否是跨文件系统错误
                if HookStep::is_cross_device_error(&e) {
                    info!("检测到跨文件系统操作，使用复制+删除模式");
                    // 复制文件
                    fs::copy(source, &destination)
                        .await
                        .change_context(AppError::Unknown)?;

                    // 删除原文件
                    fs::remove_file(source)
                        .await
                        .change_context(AppError::Unknown)?;

                    Ok(destination)
                } else {
                    Err(e).change_context(AppError::Unknown)?
                }
            }
        }
    }

    /// 判断是否是跨设备/文件系统错误
    fn is_cross_device_error(error: &std::io::Error) -> bool {
        #[cfg(unix)]
        {
            error.raw_os_error() == Some(libc::EXDEV)
        }
        #[cfg(windows)]
        {
            error.raw_os_error() == Some(17) // ERROR_NOT_SAME_DEVICE
        }
        #[cfg(not(any(unix, windows)))]
        {
            error.kind() == std::io::ErrorKind::Other
        }
    }

    /// 删除指定的视频文件
    ///
    /// # 参数
    /// * `video_paths` - 要删除的视频文件路径列表
    pub(crate) async fn remove_file(video_paths: &[&Path]) -> AppResult<()> {
        // 逐个删除视频文件
        for video_path in video_paths {
            info!("删除 - Removing: {}", video_path.display());
            fs::remove_file(video_path)
                .await
                .change_context(AppError::Unknown)?;
            // 切片工作台的关键帧索引缓存随视频一起删
            crate::server::workbench::index::remove(video_path);
        }
        Ok(())
    }
}

/// 处理所有后处理器步骤
/// 处理视频文件的主函数
/// 按顺序执行所有处理器步骤
///
/// # 参数
/// * `video_path` - 视频文件路径列表
/// * `processors` - 处理器步骤列表
pub async fn process_video(
    video_path: &[&Path],
    processors: &[HookStep],
    retention: Option<&Retention>,
) -> AppResult<()> {
    info!("Starting video processing...");

    // 依次执行每个处理器步骤
    for processor in processors {
        processor
            .execute_with_retention(video_path, retention)
            .await?;
    }

    info!("Video processing completed");
    Ok(())
}

/// Path-mutating processor pipeline. After each step the path list reflects any
/// in-place transforms (e.g. Remux replaces .ts with .mp4). Callers can read the
/// final paths to find the actual files to upload / postprocess.
pub async fn process_video_paths(
    video_paths: &mut [PathBuf],
    processors: &[HookStep],
) -> AppResult<()> {
    process_video_paths_with_source(video_paths, processors, None)
        .await
        .map(|_| ())
}

/// Return the replaced inputs separately from the paths passed to upload and
/// user hooks. The caller persists them as cleanup dependencies of the output.
pub async fn process_video_paths_with_source(
    video_paths: &mut [PathBuf],
    processors: &[HookStep],
    source: Option<&crate::server::common::processing::model::RenderSource>,
) -> AppResult<Vec<PathBuf>> {
    info!("Starting video processing (path-mutating)...");
    let mut replaced = Vec::new();
    for processor in processors {
        let before = video_paths.to_vec();
        processor
            .execute_paths_with_source(video_paths, source)
            .await?;
        for path in before {
            if !video_paths.contains(&path) && !replaced.contains(&path) {
                replaced.push(path);
            }
        }
    }
    info!("Video processing completed");
    Ok(replaced)
}

pub async fn process(input: &[u8], processors: &Option<Vec<HookStep>>) {
    if let Some(hooks) = processors {
        // 依次执行每个处理器步骤
        for processor in hooks {
            info!(processor=?processor, "Starting processing...");
            if let Err(e) = processor.execute_with(input).await {
                error!(error=?e, "自定义处理执行出错");
            }
            info!(processor=?processor, "processing completed");
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn output_capture_keeps_logs_out_of_results_and_handles_chunk_boundaries() {
        let mut capture = super::HookOutputCapture::default();
        capture.feed(b"normal log\n\xff\xfe\nBILIUP_OUT");
        capture.feed(b"PUT={\"files\":[]}\r\nmore logs");
        assert_eq!(capture.finish().unwrap().as_deref(), Some("{\"files\":[]}"));
        let mut duplicate = super::HookOutputCapture::default();
        duplicate.feed(b"BILIUP_OUTPUT={}\nBILIUP_OUTPUT={}\n");
        assert!(duplicate.finish().is_err());
    }

    use super::*;

    #[test]
    fn deserialize_yaml_variants() {
        let yaml = r#"
- run: "echo hi"
- mv: "/dst"
- remux: "mp4"
- "rm"
"#;
        let steps: Vec<HookStep> = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(steps.len(), 4);
        assert!(matches!(steps[0], HookStep::Run { .. }));
        assert!(matches!(steps[1], HookStep::Move { .. }));
        assert!(matches!(steps[2], HookStep::Remux { .. }));
        assert!(matches!(steps[3], HookStep::Remove(_)));
    }

    #[test]
    fn run_step_json_flag_is_opt_in() {
        // 不写 json 时保持原行为：换行分隔的文件路径
        let yaml = "- run: \"sh ./a.sh\"\n- run: \"sh ./cover.sh\"\n  json: true\n";
        let steps: Vec<HookStep> = serde_yaml::from_str(yaml).unwrap();
        match &steps[0] {
            HookStep::Run { json, .. } => assert!(!*json, "默认必须是路径模式"),
            other => panic!("应为 run 步骤: {other:?}"),
        }
        match &steps[1] {
            HookStep::Run { json, .. } => assert!(*json, "显式 json = true 才走 JSON"),
            other => panic!("应为 run 步骤: {other:?}"),
        }
        // 序列化时不写出默认值，避免配置文件被写脏
        let back = serde_yaml::to_string(&steps).unwrap();
        assert!(!back.contains("json: false"), "默认值不应被序列化: {back}");
    }

    #[test]
    fn deserialize_json_variants() {
        let json = r#"[
            {"run": "echo hi"},
            {"mv": "/dst"},
            {"remux": "mp4"},
            "rm"
        ]"#;
        let steps: Vec<HookStep> = serde_json::from_str(json).unwrap();
        assert_eq!(steps.len(), 4);
        assert!(matches!(steps[2], HookStep::Remux { .. }));
    }

    #[tokio::test]
    async fn remux_skips_non_ts() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("foo.mp4");
        std::fs::write(&p, b"not a real mp4 but we shouldn't touch it").unwrap();
        let mut paths = vec![p.clone()];
        let step = HookStep::Remux {
            remux: "mp4".into(),
        };
        step.execute_paths(&mut paths).await.unwrap();
        // Already .mp4 → unchanged.
        assert_eq!(paths[0], p);
    }

    #[tokio::test]
    async fn move_uses_explicit_paths_without_inferred_xml() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&dst).unwrap();
        let video = src.join("segment.mp4");
        let danmaku = src.join("segment.xml");
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(&danmaku, b"danmaku").unwrap();
        let paths = vec![video.as_path(), danmaku.as_path()];
        let step = HookStep::Move {
            mv: dst.display().to_string(),
        };

        step.execute(&paths).await.unwrap();

        assert!(!video.exists());
        assert!(!danmaku.exists());
        assert_eq!(std::fs::read(dst.join("segment.mp4")).unwrap(), b"video");
        assert_eq!(std::fs::read(dst.join("segment.xml")).unwrap(), b"danmaku");
    }

    #[tokio::test]
    async fn remove_uses_explicit_paths_without_inferred_xml() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("segment.mp4");
        let danmaku = dir.path().join("segment.xml");
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(&danmaku, b"danmaku").unwrap();
        let paths = vec![video.as_path(), danmaku.as_path()];
        let step = HookStep::Remove("rm".into());

        step.execute(&paths).await.unwrap();

        assert!(!video.exists());
        assert!(!danmaku.exists());
    }

    /// 复现 pipeline_upload_videos 的 fault-tolerance 触发条件：
    /// segment_processor 在 ffmpeg 退非 0 时返回 Err。生产事故就是这一步因磁盘满
    /// 而失败，调用方必须能从 Err 恢复（log + continue 而不是 ? 早退）。
    #[tokio::test]
    async fn remux_fails_when_ffmpeg_cannot_read_input() {
        let dir = tempfile::tempdir().unwrap();
        let bogus = dir.path().join("does_not_exist.ts");
        let mut paths = vec![bogus.clone()];
        let step = HookStep::Remux {
            remux: "mp4".into(),
        };
        let result = step.execute_paths(&mut paths).await;
        assert!(
            result.is_err(),
            "ffmpeg 读不到输入应返回 Err，调用方才能在 pipeline 里做 log+continue"
        );
        // 失败时不要把破损的 mp4 留在磁盘上（idempotent retry 前提）
        assert!(!bogus.with_extension("mp4").exists());
    }

    #[test]
    fn hook_timeout_env_parser_accepts_positive_seconds_and_rejects_invalid_values() {
        assert_eq!(DEFAULT_HOOK_TIMEOUT, Duration::from_secs(4 * 60 * 60));
        assert_eq!(
            parse_hook_timeout_secs("1800"),
            Some(Duration::from_secs(1800))
        );
        assert_eq!(
            parse_hook_timeout_secs(" 45 "),
            Some(Duration::from_secs(45))
        );
        assert_eq!(parse_hook_timeout_secs("0"), None);
        assert_eq!(parse_hook_timeout_secs(""), None);
        assert_eq!(parse_hook_timeout_secs("-5"), None);
        assert_eq!(parse_hook_timeout_secs("invalid"), None);
    }

    #[tokio::test]
    async fn execute_command_drains_large_pipes_without_deadlock_and_captures_output() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("hook.log");

        #[cfg(windows)]
        let cmd = {
            let script = dir.path().join("flood.cmd");
            std::fs::write(
                &script,
                "@echo off\r\n\
                 for /L %%i in (1,1,3000) do (\r\n\
                   echo stdout-line-0123456789abcdef0123456789abcdef0123456789abcdef\r\n\
                   echo stderr-line-0123456789abcdef0123456789abcdef0123456789abcdef 1>&2\r\n\
                 )\r\n\
                 echo BILIUP_OUTPUT={\"files\":[\"out.mp4\"]}\r\n",
            )
            .unwrap();
            format!("\"{}\"", script.display())
        };
        #[cfg(not(windows))]
        let cmd = "i=0; while [ $i -lt 3000 ]; do \
                   printf 'stdout-line-0123456789abcdef0123456789abcdef0123456789abcdef\\n'; \
                   printf 'stderr-line-0123456789abcdef0123456789abcdef0123456789abcdef\\n' >&2; \
                   i=$((i+1)); done; \
                   printf 'BILIUP_OUTPUT={\"files\":[\"out.mp4\"]}\\n'"
            .to_string();

        let step = HookStep::Run {
            run: cmd.clone(),
            json: false,
        };
        let input = vec![b'a'; 128 * 1024];
        let captured = step
            .execute_command_result_inner(
                &cmd,
                &input,
                true,
                Duration::from_secs(30),
                &log_path,
            )
            .await
            .expect("并发排空大流量管道不应死锁");

        assert_eq!(captured.as_deref(), Some("{\"files\":[\"out.mp4\"]}"));
        let logged = std::fs::metadata(&log_path).unwrap().len();
        assert!(logged > 256 * 1024, "日志应完整落盘: {logged} bytes");
    }

    #[cfg(windows)]
    fn build_hanging_grandchild_command(dir: &Path) -> (String, PathBuf) {
        let lock_file = dir.join("grandchild.lock");
        let child_script = dir.join("hang_tree.cmd");
        std::fs::write(
            &child_script,
            format!(
                "@echo off\r\nping -n 60 127.0.0.1 > \"{}\"\r\n",
                lock_file.display()
            ),
        )
        .unwrap();
        (format!("call \"{}\"", child_script.display()), lock_file)
    }

    #[cfg(unix)]
    fn build_hanging_grandchild_command(dir: &Path) -> (String, PathBuf) {
        let pid_file = dir.join("grandchild.pid");
        let cmd = format!(
            "sleep 60 & pid=$!; printf '%s\\n' \"$pid\" > '{}'; wait \"$pid\"",
            pid_file.display()
        );
        (cmd, pid_file)
    }

    async fn wait_for_grandchild_marker(marker: &Path) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            #[cfg(windows)]
            if marker.exists() && std::fs::remove_file(marker).is_err() {
                return;
            }
            #[cfg(unix)]
            if let Ok(raw) = std::fs::read_to_string(marker)
                && let Ok(pid) = raw.trim().parse::<libc::pid_t>()
                && pid > 0
                && unsafe { libc::kill(pid, 0) } == 0
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "等待孙进程启动标记超时: {}",
                marker.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn assert_grandchild_cleaned_up(marker: &Path) {
        assert!(
            marker.exists(),
            "测试前置条件：孙进程标记文件应当已创建: {}",
            marker.display()
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            #[cfg(windows)]
            if std::fs::remove_file(marker).is_ok() {
                return;
            }
            #[cfg(unix)]
            if let Ok(raw) = std::fs::read_to_string(marker)
                && let Ok(pid) = raw.trim().parse::<libc::pid_t>()
                && unsafe { libc::kill(pid, 0) } != 0
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "孙进程未在预期时间内终止或仍持有文件句柄: {}",
                marker.display()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn execute_command_timeout_kills_shell_and_grandchild_processes() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("hook.log");
        let (cmd, marker) = build_hanging_grandchild_command(dir.path());
        let step = HookStep::Run {
            run: cmd.clone(),
            json: false,
        };

        let handle = tokio::spawn({
            let log_path = log_path.clone();
            async move {
                step.execute_command_result_inner(
                    &cmd,
                    b"segment.mp4\n",
                    false,
                    Duration::from_millis(1500),
                    &log_path,
                )
                .await
            }
        });

        wait_for_grandchild_marker(&marker).await;

        let result = handle.await.expect("任务不应 panic");
        let err = result.expect_err("挂起脚本必须在超时后返回错误");
        let msg = format!("{err:?}");
        assert!(msg.contains("timed out"), "错误信息应指明超时: {msg}");
        assert_grandchild_cleaned_up(&marker).await;
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn dropping_hook_execution_future_kills_shell_and_grandchild_processes() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("hook.log");
        let (cmd, marker) = build_hanging_grandchild_command(dir.path());
        let step = HookStep::Run {
            run: cmd.clone(),
            json: false,
        };

        let handle = tokio::spawn({
            let log_path = log_path.clone();
            async move {
                step.execute_command_result_inner(
                    &cmd,
                    b"segment.mp4\n",
                    false,
                    Duration::from_secs(60),
                    &log_path,
                )
                .await
            }
        });

        wait_for_grandchild_marker(&marker).await;

        // 模拟录制取消 / 停机直接 abort（Drop 在途 Hook Future）
        handle.abort();
        let join_err = handle.await.expect_err("任务应被取消");
        assert!(join_err.is_cancelled());

        assert_grandchild_cleaned_up(&marker).await;
    }
}
