//! 一.6 统一任务管理子命令（`biliup task list|get|cancel|retry|logs`）。
//!
//! 统一汇总并操作四大任务子系统：
//! - `vod`：多平台 VOD 下载任务（`vod_downloads` / `/v1/vod/tasks`）
//! - `render`：录后合成渲染任务（`render_jobs` / `/v1/renders`）
//! - `autoclip`：自动切片任务（`auto_clip_jobs` / `/v1/auto-clip/jobs`）
//! - `upload`：投稿观察队列任务（`upload_observation_tasks` / `/v1/upload-queue`）

use super::service_bridge::TaskKind;
use super::{CommandOutput, CreatorContext};
use crate::server::errors::{AppError, AppResult};
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::path::Path;

#[derive(Args, Debug)]
pub struct TaskArgs {
    #[command(subcommand)]
    pub action: TaskAction,
}

#[derive(Subcommand, Debug)]
pub enum TaskAction {
    /// 统一列出 VOD / 渲染 / 自动切片 / 投稿队列任务
    List {
        /// 按子系统类型筛选（vod / render / autoclip / upload）
        #[arg(long, value_enum)]
        kind: Option<TaskKind>,
        /// 按状态筛选（如 queued / running / downloading / completed / failed / canceled）
        #[arg(long)]
        status: Option<String>,
        /// 最大返回条数
        #[arg(long, default_value = "50")]
        limit: usize,
    },
    /// 查看单个任务详情（支持带前缀如 `vod:12`、`render:5`、`autoclip:3`、`upload:<id>`）
    Get {
        /// 任务 ID
        id: String,
        /// 当任务 ID 未带前缀时指定子系统类型
        #[arg(long, value_enum)]
        kind: Option<TaskKind>,
    },
    /// 取消排队或运行中的任务
    Cancel {
        /// 任务 ID
        id: String,
        /// 当任务 ID 未带前缀时指定子系统类型
        #[arg(long, value_enum)]
        kind: Option<TaskKind>,
    },
    /// 重试已失败或已取消的任务
    Retry {
        /// 任务 ID
        id: String,
        /// 当任务 ID 未带前缀时指定子系统类型
        #[arg(long, value_enum)]
        kind: Option<TaskKind>,
    },
    /// 查看任务状态摘要与关联日志片段
    Logs {
        /// 任务 ID
        id: String,
        /// 当任务 ID 未带前缀时指定子系统类型
        #[arg(long, value_enum)]
        kind: Option<TaskKind>,
        /// 最多展示的日志行数
        #[arg(long, default_value = "50")]
        lines: usize,
    },
}

pub async fn run(args: TaskArgs, ctx: &CreatorContext) -> AppResult<CommandOutput> {
    let bridge = ctx.service_bridge()?;

    match args.action {
        TaskAction::List {
            kind,
            status,
            limit,
        } => {
            let tasks = bridge.list_tasks(kind, status.as_deref(), limit).await?;
            let human = if tasks.is_empty() {
                "暂无任务记录".to_string()
            } else {
                let mut lines = vec!["任务ID | 类型 | 状态 | 进度 | 更新时间 | 标题".to_string()];
                for t in &tasks {
                    let pct = t
                        .progress
                        .map(|p| format!("{:.0}%", p * 100.0))
                        .unwrap_or_else(|| "-".into());
                    lines.push(format!(
                        "{} | {} | {} | {} | {} | {}",
                        t.id,
                        t.kind.as_str(),
                        t.status,
                        pct,
                        t.updated_at,
                        t.title
                    ));
                }
                lines.join("\n")
            };
            Ok((
                json!({
                    "items": tasks,
                    "total": tasks.len(),
                }),
                human,
            ))
        }
        TaskAction::Get { id, kind } => {
            let task = bridge
                .get_task(&id, kind)
                .await?
                .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 任务不存在: {id}")))?;
            let data = serde_json::to_value(&task).unwrap_or_default();
            let human = serde_json::to_string_pretty(&data).unwrap_or_default();
            Ok((data, human))
        }
        TaskAction::Cancel { id, kind } => {
            if let Some(out) = ctx.check_write_gate(
                "task.cancel",
                &id,
                false,
                json!({ "id": id, "kind": kind.map(TaskKind::as_str) }),
            )? {
                return Ok(out);
            }
            let updated = bridge.cancel_task(&id, kind).await?;
            let data = serde_json::to_value(&updated).unwrap_or_default();
            let human = format!("已取消任务 {} (当前状态: {})", updated.id, updated.status);
            Ok((data, human))
        }
        TaskAction::Retry { id, kind } => {
            if let Some(out) = ctx.check_write_gate(
                "task.retry",
                &id,
                false,
                json!({ "id": id, "kind": kind.map(TaskKind::as_str) }),
            )? {
                return Ok(out);
            }
            let updated = bridge.retry_task(&id, kind).await?;
            let data = serde_json::to_value(&updated).unwrap_or_default();
            let human = format!("已重新排队任务 {} (当前状态: {})", updated.id, updated.status);
            Ok((data, human))
        }
        TaskAction::Logs { id, kind, lines } => {
            let task = bridge
                .get_task(&id, kind)
                .await?
                .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 任务不存在: {id}")))?;
            let max_lines = lines.clamp(1, 500);
            let is_remote = bridge.is_remote();
            let log_lines = if is_remote {
                Vec::new()
            } else {
                collect_task_log_lines(&ctx.work_dir, &task, max_lines)
            };

            let mut summary_lines = vec![format!(
                "任务 {} [{}] 状态={} 创建={} 更新={}",
                task.id,
                task.kind.as_str(),
                task.status,
                task.created_at,
                task.updated_at
            )];
            if let Some(err) = task.error.as_deref() {
                summary_lines.push(format!("错误: {err}"));
            }
            if let Some(out) = task.output_path.as_deref() {
                summary_lines.push(format!("输出: {out}"));
            }
            let remote_note = if is_remote {
                let note = "远端服务模式暂不直接拉取本地日志文件，仅展示任务元数据与错误信息";
                summary_lines.push(format!("（{note}）"));
                Some(note)
            } else if log_lines.is_empty() {
                summary_lines.push("（工作目录日志文件中暂无匹配行）".to_string());
                None
            } else {
                summary_lines.push(format!("--- 关联日志（最近 {} 行）---", log_lines.len()));
                summary_lines.extend(log_lines.iter().cloned());
                None
            };

            let data = json!({
                "task": task,
                "remote": is_remote,
                "note": remote_note,
                "log_lines": log_lines,
                "log_count": log_lines.len(),
            });
            Ok((data, summary_lines.join("\n")))
        }
    }
}

const MAX_LOG_TAIL_BYTES: u64 = 2 * 1024 * 1024;

fn read_file_tail_utf8(path: &Path, max_bytes: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let truncated = len > max_bytes;
    if truncated {
        file.seek(SeekFrom::End(-(max_bytes as i64))).ok()?;
    }
    let mut buf = Vec::with_capacity(len.min(max_bytes) as usize);
    file.take(max_bytes).read_to_end(&mut buf).ok()?;
    let slice = if truncated {
        match buf.iter().position(|&b| b == b'\n') {
            Some(idx) => &buf[idx + 1..],
            None => &buf[..],
        }
    } else {
        &buf[..]
    };
    Some(String::from_utf8_lossy(slice).into_owned())
}

fn collect_task_log_lines(
    work_dir: &Path,
    task: &super::service_bridge::UnifiedTask,
    max_lines: usize,
) -> Vec<String> {
    let candidates: &[&str] = match task.kind {
        TaskKind::Upload => &["upload.log", "ds_update.log"],
        TaskKind::Vod => &["download.log", "ds_update.log"],
        TaskKind::Render | TaskKind::Autoclip => &["ds_update.log"],
    };
    let mut needles = vec![task.raw_id.clone(), task.id.clone()];
    if !task.title.is_empty() && task.title.chars().count() >= 3 {
        needles.push(task.title.clone());
    }
    if let Some(sid) = task.details.get("session_id").and_then(Value::as_i64) {
        needles.push(format!("session_id={sid}"));
        needles.push(format!("session {sid}"));
    }

    let mut matched = Vec::new();
    for file_name in candidates {
        let path = work_dir.join(file_name);
        let Some(content) = read_file_tail_utf8(&path, MAX_LOG_TAIL_BYTES) else {
            continue;
        };
        for line in content.lines() {
            if needles.iter().any(|n| contains_log_needle(line, n.as_str())) {
                matched.push(format!("[{file_name}] {line}"));
            }
        }
    }
    if matched.len() > max_lines {
        matched.drain(..matched.len() - max_lines);
    }
    matched
}

/// 日志行匹配：对于短数字/纯 ASCII ID 要求非字母数字边界，避免 `id=1` 误命中 `2026-12-20` 等时间戳。
fn contains_log_needle(line: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let require_boundary = needle.len() < 4 || needle.bytes().all(|b| b.is_ascii_digit());
    if !require_boundary {
        return line.contains(needle);
    }
    let bytes = line.as_bytes();
    let mut offset = 0usize;
    while let Some(rel) = line[offset..].find(needle) {
        let start = offset + rel;
        let end = start + needle.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        offset = start + line[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::vod::store as vod_store;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: TaskArgs,
    }

    #[test]
    fn task_subcommands_parse_cleanly() {
        assert!(Wrapper::try_parse_from(["task", "list", "--kind", "vod", "--status", "failed"]).is_ok());
        assert!(Wrapper::try_parse_from(["task", "get", "vod:12"]).is_ok());
        assert!(Wrapper::try_parse_from(["task", "cancel", "render:5"]).is_ok());
        assert!(Wrapper::try_parse_from(["task", "retry", "autoclip:3"]).is_ok());
        assert!(Wrapper::try_parse_from(["task", "logs", "vod:12", "--lines", "30"]).is_ok());
    }

    #[tokio::test]
    async fn task_cli_lists_cancels_retries_and_reads_logs_on_tempdir_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data/data.sqlite3");
        let pool = ConnectionManager::new_pool(db.to_str().unwrap())
            .await
            .unwrap();
        let rec = vod_store::insert_task(
            &pool,
            &vod_store::NewVodTaskRecord {
                url: "https://example.com/v.mp4".into(),
                platform: "direct".into(),
                title: "ClipAlpha".into(),
                uploader: None,
                cover_url: None,
                duration_secs: None,
                page_index: None,
                format_id: "best".into(),
                format_label: "Best".into(),
                ext: "mp4".into(),
                status: "downloading".into(),
                total_bytes: Some(200),
            },
        )
        .await
        .unwrap();
        pool.close().await;

        std::fs::write(
            dir.path().join("ds_update.log"),
            format!("2026-12-20 INFO starting vod task {} ClipAlpha\n2026-12-20 INFO unrelated line\n", rec.id),
        )
        .unwrap();

        let ctx = CreatorContext::with_dirs(
            dir.path().to_path_buf(),
            dir.path().join("cfg"),
            dir.path().join("cookies.json"),
        );

        let (listed, _) = run(
            TaskArgs {
                action: TaskAction::List {
                    kind: None,
                    status: None,
                    limit: 20,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(listed["total"], 1);
        let task_id = listed["items"][0]["id"].as_str().unwrap().to_string();

        let (logs, _) = run(
            TaskArgs {
                action: TaskAction::Logs {
                    id: task_id.clone(),
                    kind: None,
                    lines: 20,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(logs["log_count"], 1);

        let (canceled, _) = run(
            TaskArgs {
                action: TaskAction::Cancel {
                    id: task_id.clone(),
                    kind: None,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(canceled["status"], "canceled");

        let (retried, _) = run(
            TaskArgs {
                action: TaskAction::Retry {
                    id: task_id,
                    kind: None,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(retried["status"], "queued");
    }

    #[test]
    fn contains_log_needle_handles_multibyte_utf8_and_tail_reader_bounds_large_logs() {
        // Multibyte UTF-8 needle adjacent to ASCII alphanumeric must advance by char_len_utf8 without panicking.
        assert!(!contains_log_needle("a中 b中", "中"));
        assert!(contains_log_needle("a中 中", "中"));
        assert!(!contains_log_needle("a中1", "中"));
        assert!(contains_log_needle("log id=7 done", "7"));
        assert!(!contains_log_needle("2026-12-27 INFO ok", "7"));

        // Large file > 2 MiB reads only bounded tail and finds recent lines while skipping ancient head.
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("ds_update.log");
        let mut content = String::with_capacity(2_600_000);
        content.push_str("2026-01-01 ANCIENT_MARKER_HEAD\n");
        let filler = "2026-01-01 INFO filler padding line 0123456789abcdef\n";
        while content.len() < 2_400_000 {
            content.push_str(filler);
        }
        content.push_str("2026-12-20 RECENT_MARKER_TAIL\n");
        std::fs::write(&log_path, &content).unwrap();

        let tail = read_file_tail_utf8(&log_path, MAX_LOG_TAIL_BYTES).unwrap();
        assert!(tail.len() <= MAX_LOG_TAIL_BYTES as usize);
        assert!(!tail.contains("ANCIENT_MARKER_HEAD"));
        assert!(tail.contains("RECENT_MARKER_TAIL"));
    }

    #[tokio::test]
    async fn task_logs_in_remote_mode_does_not_read_local_work_dir_logs() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let body = json!({
                    "id": 77,
                    "session_id": 5,
                    "session_title": "远端任务",
                    "state": "failed",
                    "error": "remote ffmpeg failed",
                    "created_at": 1700000000000_i64,
                    "updated_at": 1700000010000_i64
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("ds_update.log"),
            "2026-12-20 LOCAL_SECRET_SHOULD_NOT_APPEAR render:77\n",
        )
        .unwrap();
        let mut ctx = CreatorContext::remote(
            url::Url::parse(&format!("http://{addr}")).unwrap(),
            None,
            dir.path().join("cookies.json"),
            None,
        );
        ctx.work_dir = dir.path().to_path_buf();

        let (data, human) = run(
            TaskArgs {
                action: TaskAction::Logs {
                    id: "render:77".into(),
                    kind: None,
                    lines: 20,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(data["remote"], true);
        assert_eq!(data["log_count"], 0);
        assert!(!human.contains("LOCAL_SECRET_SHOULD_NOT_APPEAR"));
        assert!(human.contains("remote ffmpeg failed"));
        assert!(human.contains("远端"));
    }
}
