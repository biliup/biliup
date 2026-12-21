//! Shared streaming FFmpeg / PCM helpers for editor media analyzers and waveform generation.
use std::{collections::VecDeque, future::Future, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, ChildStderr, ChildStdout, Command},
};
use tokio_util::sync::CancellationToken;

/// Streams arbitrary byte chunks of little-endian 16-bit PCM into `i16` samples,
/// carrying a trailing odd byte across chunk boundaries.
#[derive(Default)]
pub(crate) struct Pcm16Carry(Option<u8>);

impl Pcm16Carry {
    pub(crate) fn feed(&mut self, bytes: &[u8], mut on_sample: impl FnMut(i16)) {
        let mut at = 0;
        if let (Some(lo), Some(hi)) = (self.0, bytes.first()) {
            self.0 = None;
            on_sample(i16::from_le_bytes([lo, *hi]));
            at = 1;
        }
        while at + 1 < bytes.len() {
            on_sample(i16::from_le_bytes([bytes[at], bytes[at + 1]]));
            at += 2;
        }
        if at < bytes.len() {
            self.0 = Some(bytes[at]);
        }
    }
}

pub(super) fn ffmpeg_input(path: &Path) -> Command {
    let mut command = crate::tools::ffmpeg_command();
    command
        .args([
            "-hide_banner",
            "-nostdin",
            "-nostats",
            "-progress",
            "pipe:2",
            "-i",
        ])
        .arg(path);
    command
}

pub(super) fn spawn_piped(
    command: &mut Command,
    start_err: &str,
) -> Result<(Child, ChildStdout, ChildStderr), String> {
    if !crate::tools::can_spawn_subprocesses() {
        return Err(format!("{start_err}：当前平台（iOS 沙盒）不支持启动外部子进程"));
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|e| format!("{start_err}：{e}"))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    Ok((child, stdout, stderr))
}

pub(super) async fn drain_stderr_lines(
    stderr: ChildStderr,
    max_tail: usize,
    mut on_line: impl FnMut(&str),
) -> Result<String, String> {
    let mut lines = BufReader::new(stderr).lines();
    let mut tail = VecDeque::new();
    while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
        on_line(&line);
        tail.push_back(line);
        if tail.len() > max_tail {
            tail.pop_front();
        }
    }
    Ok(tail.into_iter().collect::<Vec<_>>().join("\n"))
}

pub(super) async fn race_cancel_timeout<T>(
    cancel: &CancellationToken,
    timeout: Duration,
    cancel_msg: &str,
    timeout_msg: &str,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(cancel_msg.into()),
        value = tokio::time::timeout(timeout, work) => {
            value.map_err(|_| timeout_msg.to_string()).and_then(|v| v)
        }
    }
}

pub(super) async fn kill_child(child: &mut Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

pub(crate) fn is_missing_stream_error(tail: &str) -> bool {
    tail.contains("matches no streams")
        || tail.contains("does not contain any stream")
        || tail.contains("Cannot find a matching stream")
        || tail.contains("Failed to set value '0:V:0'")
}

pub(super) async fn run_blocking_cancellable<T, F>(
    cancel: &CancellationToken,
    timeout: Duration,
    cancel_msg: &str,
    timeout_msg: &str,
    f: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&CancellationToken) -> Result<T, String> + Send + 'static,
{
    let child_cancel = cancel.child_token();
    let guard = child_cancel.clone().drop_guard();
    let mut task = tokio::task::spawn_blocking(move || f(&child_cancel));
    let output = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(cancel_msg.into()),
        value = tokio::time::timeout(timeout, &mut task) => value
            .map_err(|_| timeout_msg.to_string())
            .and_then(|v| v.map_err(|e| e.to_string()))
            .and_then(|v| v),
    };
    drop(guard);
    if !task.is_finished() {
        let _ = task.await;
    }
    output
}
