//! 二.9 录制管理子命令（`biliup record ...`）。
//!
//! 全部读写统一经由 `ServiceBridge`（本地直连 `data/data.sqlite3` 或远程调用 `/v1/*`），
//! 支持房间增删改查、暂停/恢复、单次立即录制、历史场次查询、录制文件清单与按生命周期清理。

use super::{
    CommandOutput, CreatorContext, format_bytes, parse_duration_flexible, parse_human_size,
};
use crate::cli::expand_path;
use crate::downloader::{DownloadCliOptions, download_with_cli_options};
use crate::server::errors::{AppError, AppResult};
use crate::server::infrastructure::models::live_streamer::InsertLiveStreamer;
use clap::{Args, Subcommand};
use error_stack::bail;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

const DEFAULT_RECORD_EXTENSIONS: &[&str] = &[
    "mp4", "flv", "ts", "mkv", "webm", "3gp", "xml", "ass", "m4s",
];

#[derive(Args, Debug)]
pub struct RecordArgs {
    #[command(subcommand)]
    pub action: RecordAction,
}

#[derive(Subcommand, Debug)]
pub enum RecordAction {
    /// 列出所有监控与录制房间
    List,
    /// 查看单个录制房间详情（支持 ID、URL 或备注名）
    Get {
        /// 房间 ID、直播间 URL 或备注名称
        id_or_url: String,
    },
    /// 新增监控录制房间
    Add {
        /// 直播间 URL（支持全平台）
        url: String,
        /// 主播备注名称
        #[arg(long)]
        remark: String,
        /// 绑定的投稿模板 ID 或名称
        #[arg(long)]
        template: Option<String>,
        /// 录制保存格式（如 flv / ts / mp4）
        #[arg(long)]
        format: Option<String>,
        /// 输出文件名前缀模板
        #[arg(long)]
        filename_prefix: Option<String>,
        /// 录制时间范围（如 `08:00:00-23:00:00`）
        #[arg(long)]
        time_range: Option<String>,
        /// 排除标题关键词（逗号分隔）
        #[arg(long)]
        excluded_keywords: Option<String>,
    },
    /// 修改已有录制房间配置（仅覆盖显式传入的字段）
    Update {
        /// 房间 ID、URL 或备注名称
        id_or_url: String,
        /// 新直播间 URL
        #[arg(long)]
        url: Option<String>,
        /// 新备注名称
        #[arg(long)]
        remark: Option<String>,
        /// 绑定新投稿模板 ID 或名称
        #[arg(long, conflicts_with = "clear_template")]
        template: Option<String>,
        /// 解绑当前投稿模板
        #[arg(long, conflicts_with = "template")]
        clear_template: bool,
        /// 录制格式
        #[arg(long)]
        format: Option<String>,
        /// 文件名前缀
        #[arg(long)]
        filename_prefix: Option<String>,
        /// 录制时间范围
        #[arg(long)]
        time_range: Option<String>,
        /// 排除标题关键词（逗号分隔）
        #[arg(long)]
        excluded_keywords: Option<String>,
    },
    /// 移除监控录制房间（高风险操作需 --yes 或 --dry-run）
    Remove {
        /// 房间 ID、URL 或备注名称
        id_or_url: String,
    },
    /// 暂停指定房间的录制监控
    Pause {
        /// 房间 ID、URL 或备注名称
        id_or_url: String,
    },
    /// 恢复指定房间的录制监控
    Resume {
        /// 房间 ID、URL 或备注名称
        id_or_url: String,
    },
    /// 单次立即录制指定直播间（不写入常驻监控列表）
    StartOnce {
        /// 直播间 URL
        url: String,
        /// 输出文件名模板
        #[arg(short, long, default_value = "{title}")]
        output: String,
        /// 按大小分段（如 `2G`、`500M`）
        #[arg(long, value_parser = parse_human_size)]
        split_size: Option<u64>,
        /// 按时长分段（如 `1h`、`30m`）
        #[arg(long)]
        split_time: Option<humantime::Duration>,
    },
    /// 查询录制历史场次（`stream_sessions` 与分段文件）
    History {
        /// 按主播 ID、名称或 URL 关键词筛选
        #[arg(long)]
        streamer: Option<String>,
        /// 最大返回场次数
        #[arg(long, default_value = "20")]
        limit: usize,
    },
    /// 列出录制目录中的媒体文件、大小与修改时间
    Files {
        /// 指定扫描目录（默认取配置中的 recording_dir / 当前工作目录）
        #[arg(long)]
        dir: Option<PathBuf>,
        /// 最大返回条数
        #[arg(long, default_value = "100")]
        limit: usize,
    },
    /// 按保留周期清理过期录制文件并统计释放空间（支持全局 --dry-run 预览，实际删除需 --yes）
    Cleanup {
        /// 指定清理目录（默认取配置 recording_dir）
        #[arg(long)]
        dir: Option<PathBuf>,
        /// 清理早于该时长的录制文件（如 `7d`、`48h`、`30m`）
        #[arg(long, default_value = "7d")]
        older_than: String,
        /// 限定清理的扩展名（逗号分隔，默认常见媒体与弹幕扩展名）
        #[arg(long)]
        extensions: Option<String>,
        /// 递归扫描子目录
        #[arg(long)]
        recursive: bool,
    },
}

pub async fn run(args: RecordArgs, ctx: &CreatorContext) -> AppResult<CommandOutput> {
    let bridge = ctx.service_bridge()?;

    match args.action {
        RecordAction::List => {
            let rooms = bridge.list_streamers().await?;
            let human = if rooms.is_empty() {
                "暂无录制监控房间".to_string()
            } else {
                let mut lines = vec!["ID | 备注 | 状态 | 模板ID | 格式 | URL".to_string()];
                for r in &rooms {
                    lines.push(format!(
                        "{} | {} | {} | {} | {} | {}",
                        r.streamer.id,
                        r.streamer.remark,
                        if r.recording_paused {
                            "Paused"
                        } else if r.status.is_empty() {
                            "Idle"
                        } else {
                            &r.status
                        },
                        r.streamer
                            .upload_streamers_id
                            .map(|id| id.to_string())
                            .unwrap_or_else(|| "-".into()),
                        r.streamer.format.as_deref().unwrap_or("default"),
                        r.streamer.url
                    ));
                }
                lines.join("\n")
            };
            Ok((
                json!({
                    "items": rooms,
                    "total": rooms.len(),
                }),
                human,
            ))
        }
        RecordAction::Get { id_or_url } => {
            let room = bridge
                .get_streamer(&id_or_url)
                .await?
                .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 录制房间不存在: {id_or_url}")))?;
            let data = serde_json::to_value(&room).unwrap_or_default();
            let human = serde_json::to_string_pretty(&data).unwrap_or_default();
            Ok((data, human))
        }
        RecordAction::Add {
            url,
            remark,
            template,
            format,
            filename_prefix,
            time_range,
            excluded_keywords,
        } => {
            validate_http_url(&url)?;
            let remark = remark.trim().to_string();
            if remark.is_empty() {
                bail!(AppError::Custom("[INVALID_ARGUMENT] --remark 备注名不能为空".into()));
            }
            let upload_streamers_id = match template.as_deref() {
                Some(t) => {
                    let tpl = bridge.get_template(t).await?.ok_or_else(|| {
                        AppError::Custom(format!("[NOT_FOUND] 指定的投稿模板不存在: {t}"))
                    })?;
                    Some(tpl.id)
                }
                None => None,
            };
            let payload = InsertLiveStreamer {
                url: url.clone(),
                remark: remark.clone(),
                filename_prefix,
                time_range,
                upload_streamers_id,
                format,
                override_cfg: None,
                preprocessor: None,
                segment_processor: None,
                downloaded_processor: None,
                postprocessor: None,
                opt_args: None,
                excluded_keywords: parse_keywords_value(excluded_keywords.as_deref()),
            };
            let preview = serde_json::to_value(&payload).unwrap_or_default();
            if let Some(out) = ctx.check_write_gate("record.add", &url, false, preview)? {
                return Ok(out);
            }
            let created = bridge.add_streamer(payload).await?;
            let data = serde_json::to_value(&created).unwrap_or_default();
            let human = format!(
                "已添加录制房间 #{} `{}` ({})",
                created.id, created.remark, created.url
            );
            Ok((data, human))
        }
        RecordAction::Update {
            id_or_url,
            url,
            remark,
            template,
            clear_template,
            format,
            filename_prefix,
            time_range,
            excluded_keywords,
        } => {
            let current = bridge
                .get_streamer(&id_or_url)
                .await?
                .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 录制房间不存在: {id_or_url}")))?;
            let mut updated = current.streamer;
            if let Some(new_url) = url {
                validate_http_url(&new_url)?;
                updated.url = new_url;
            }
            if let Some(new_remark) = remark {
                let trimmed = new_remark.trim();
                if trimmed.is_empty() {
                    bail!(AppError::Custom("[INVALID_ARGUMENT] --remark 不能为空".into()));
                }
                updated.remark = trimmed.to_string();
            }
            if clear_template {
                updated.upload_streamers_id = None;
            } else if let Some(t) = template.as_deref() {
                let tpl = bridge.get_template(t).await?.ok_or_else(|| {
                    AppError::Custom(format!("[NOT_FOUND] 指定的投稿模板不存在: {t}"))
                })?;
                updated.upload_streamers_id = Some(tpl.id);
            }
            if let Some(f) = format {
                updated.format = Some(f);
            }
            if let Some(p) = filename_prefix {
                updated.filename_prefix = Some(p);
            }
            if let Some(tr) = time_range {
                updated.time_range = Some(tr);
            }
            if let Some(kw) = excluded_keywords {
                updated.excluded_keywords = parse_keywords_value(Some(&kw));
            }

            let preview = serde_json::to_value(&updated).unwrap_or_default();
            if let Some(out) = ctx.check_write_gate(
                "record.update",
                &format!("#{} ({})", updated.id, updated.remark),
                false,
                preview,
            )? {
                return Ok(out);
            }
            let saved = bridge.update_streamer(updated).await?;
            let data = serde_json::to_value(&saved).unwrap_or_default();
            let human = format!("已更新录制房间 #{} `{}`", saved.id, saved.remark);
            Ok((data, human))
        }
        RecordAction::Remove { id_or_url } => {
            let current = bridge
                .get_streamer(&id_or_url)
                .await?
                .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 录制房间不存在: {id_or_url}")))?;
            if let Some(out) = ctx.check_write_gate(
                "record.remove",
                &format!("#{} ({})", current.streamer.id, current.streamer.remark),
                true,
                json!({
                    "id": current.streamer.id,
                    "remark": current.streamer.remark,
                    "url": current.streamer.url,
                }),
            )? {
                return Ok(out);
            }
            let deleted = bridge.remove_streamer(current.streamer.id).await?;
            Ok((
                json!({ "deleted": true, "streamer": deleted }),
                format!("已移除录制房间 #{} `{}`", deleted.id, deleted.remark),
            ))
        }
        RecordAction::Pause { id_or_url } => {
            let current = bridge
                .get_streamer(&id_or_url)
                .await?
                .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 录制房间不存在: {id_or_url}")))?;
            if let Some(out) = ctx.check_write_gate(
                "record.pause",
                &format!("#{} ({})", current.streamer.id, current.streamer.remark),
                false,
                json!({ "id": current.streamer.id, "paused": true }),
            )? {
                return Ok(out);
            }
            let updated = bridge.set_streamer_paused(current.streamer.id, true).await?;
            Ok((
                serde_json::to_value(&updated).unwrap_or_default(),
                format!(
                    "已暂停录制房间 #{} `{}`",
                    updated.streamer.id, updated.streamer.remark
                ),
            ))
        }
        RecordAction::Resume { id_or_url } => {
            let current = bridge
                .get_streamer(&id_or_url)
                .await?
                .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 录制房间不存在: {id_or_url}")))?;
            if let Some(out) = ctx.check_write_gate(
                "record.resume",
                &format!("#{} ({})", current.streamer.id, current.streamer.remark),
                false,
                json!({ "id": current.streamer.id, "paused": false }),
            )? {
                return Ok(out);
            }
            let updated = bridge.set_streamer_paused(current.streamer.id, false).await?;
            Ok((
                serde_json::to_value(&updated).unwrap_or_default(),
                format!(
                    "已恢复录制房间 #{} `{}`",
                    updated.streamer.id, updated.streamer.remark
                ),
            ))
        }
        RecordAction::StartOnce {
            url,
            output,
            split_size,
            split_time,
        } => {
            validate_http_url(&url)?;
            if let Some(out) = ctx.check_write_gate(
                "record.start-once",
                &url,
                false,
                json!({
                    "url": url,
                    "output": output,
                    "split_size": split_size,
                    "split_time": split_time.map(|d| d.to_string()),
                }),
            )? {
                return Ok(out);
            }
            download_with_cli_options(
                &url,
                output.clone(),
                split_size,
                split_time,
                Some(ctx.user_cookie.as_path()),
                ctx.proxy.as_deref(),
                DownloadCliOptions {
                    force_live: true,
                    ..Default::default()
                },
            )
            .await?;
            Ok((
                json!({ "completed": true, "url": url, "output": output }),
                format!("单次录制已完成: {url}"),
            ))
        }
        RecordAction::History { streamer, limit } => {
            let sessions = bridge.list_sessions(streamer.as_deref(), limit).await?;
            let human = if sessions.is_empty() {
                "暂无录制历史场次".to_string()
            } else {
                let mut lines = vec!["场次ID | 主播 | 分段数 | 日期 | 标题".to_string()];
                for s in &sessions {
                    lines.push(format!(
                        "#{} | {} | {} 段 | {} | {}",
                        s.id,
                        s.name,
                        s.segments.len(),
                        s.date,
                        s.title
                    ));
                }
                lines.join("\n")
            };
            Ok((
                json!({ "items": sessions, "total": sessions.len() }),
                human,
            ))
        }
        RecordAction::Files { dir, limit } => {
            if dir.is_none() && bridge.is_remote() {
                let mut remote_files = bridge.remote_list_videos().await?;
                remote_files.truncate(limit.clamp(1, 2000));
                let total_bytes: u64 = remote_files
                    .iter()
                    .filter_map(|v| v.get("size").and_then(Value::as_u64))
                    .sum();
                let human = format!(
                    "远端录制文件共 {} 个，总计 {}",
                    remote_files.len(),
                    format_bytes(total_bytes)
                );
                return Ok((
                    json!({
                        "remote": true,
                        "total": remote_files.len(),
                        "total_bytes": total_bytes,
                        "items": remote_files,
                    }),
                    human,
                ));
            }
            let root = resolve_recording_dir(dir.as_deref(), &bridge, ctx).await?;
            let exts: HashSet<String> = DEFAULT_RECORD_EXTENSIONS
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            let mut files = scan_recording_files(&root, &exts, false)?;
            files.sort_by(|a, b| b.modified_secs.cmp(&a.modified_secs));
            files.truncate(limit.clamp(1, 2000));
            let total_bytes: u64 = files.iter().map(|f| f.size).sum();
            let human = if files.is_empty() {
                format!("录制目录 {} 中暂无媒体文件", root.display())
            } else {
                let mut lines = vec![format!(
                    "录制目录 {} 共 {} 个文件（总计 {}）:",
                    root.display(),
                    files.len(),
                    format_bytes(total_bytes)
                )];
                for f in &files {
                    lines.push(format!(
                        "  {} | {} | {}",
                        f.name,
                        format_bytes(f.size),
                        f.modified_iso
                    ));
                }
                lines.join("\n")
            };
            Ok((
                json!({
                    "directory": root.display().to_string(),
                    "total": files.len(),
                    "total_bytes": total_bytes,
                    "items": files,
                }),
                human,
            ))
        }
        RecordAction::Cleanup {
            dir,
            older_than,
            extensions,
            recursive,
        } => {
            if bridge.is_remote() {
                bail!(AppError::Custom(format!(
                    "[INVALID_ARGUMENT] 当前处于远端服务上下文（{}），`record cleanup` 仅支持清理本机录制目录，已拒绝在远端模式下扫描删除本机文件；请切换到本地上下文（如 `--context local`）或在目标服务所在机器上执行清理",
                    bridge.mode_label()
                )));
            }
            let max_age = parse_duration_flexible(&older_than)?;
            let root = resolve_recording_dir(dir.as_deref(), &bridge, ctx).await?;
            let exts: HashSet<String> = match extensions.as_deref() {
                Some(raw) => raw
                    .split(',')
                    .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect(),
                None => DEFAULT_RECORD_EXTENSIONS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
            };
            let pinned_raw = bridge.pinned_segment_paths().await.unwrap_or_default();
            let mut pinned = HashSet::with_capacity(pinned_raw.len() * 2);
            for p in pinned_raw {
                if let Ok(canon) = p.canonicalize() {
                    pinned.insert(canon);
                }
                pinned.insert(p);
            }
            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let cutoff_secs = now_secs.saturating_sub(max_age.as_secs());

            let all_files = scan_recording_files(&root, &exts, recursive)?;
            let mut candidates = Vec::new();
            let mut skipped_pinned = Vec::new();
            for f in all_files {
                if f.modified_secs > cutoff_secs {
                    continue;
                }
                let p = PathBuf::from(&f.path);
                let is_pinned = pinned.contains(&p)
                    || p.canonicalize()
                        .ok()
                        .is_some_and(|c| pinned.contains(&c));
                if is_pinned {
                    skipped_pinned.push(f.path);
                    continue;
                }
                candidates.push(f);
            }
            let reclaimable_bytes: u64 = candidates.iter().map(|f| f.size).sum();

            let preview = json!({
                "directory": root.display().to_string(),
                "older_than": older_than,
                "candidate_count": candidates.len(),
                "reclaimable_bytes": reclaimable_bytes,
                "reclaimable_human": format_bytes(reclaimable_bytes),
                "skipped_pinned_count": skipped_pinned.len(),
                "candidates": candidates,
            });
            if let Some(out) = ctx.check_write_gate(
                "record.cleanup",
                &root.display().to_string(),
                true,
                preview,
            )? {
                return Ok(out);
            }

            let mut deleted_count = 0usize;
            let mut freed_bytes = 0u64;
            let mut failed = Vec::new();
            for f in &candidates {
                match std::fs::remove_file(&f.path) {
                    Ok(()) => {
                        deleted_count += 1;
                        freed_bytes += f.size;
                    }
                    Err(e) => {
                        failed.push(json!({ "path": f.path, "error": e.to_string() }));
                    }
                }
            }
            let data = json!({
                "directory": root.display().to_string(),
                "older_than": older_than,
                "deleted_count": deleted_count,
                "freed_bytes": freed_bytes,
                "freed_human": format_bytes(freed_bytes),
                "skipped_pinned_count": skipped_pinned.len(),
                "failed": failed,
            });
            let human = format!(
                "已清理 {} 个过期录制文件，释放 {}（跳过 {} 个被工作台引用文件）",
                deleted_count,
                format_bytes(freed_bytes),
                skipped_pinned.len()
            );
            Ok((data, human))
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
struct RecordingFileEntry {
    name: String,
    path: String,
    ext: String,
    size: u64,
    modified_secs: u64,
    modified_iso: String,
}

async fn resolve_recording_dir(
    explicit: Option<&Path>,
    bridge: &super::service_bridge::ServiceBridge,
    ctx: &CreatorContext,
) -> AppResult<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(expand_path(dir.to_path_buf()));
    }
    let cfg = bridge.get_config().await.unwrap_or_default();
    let root = cfg.recording_root().to_path_buf();
    if root.is_absolute() {
        Ok(root)
    } else if root == Path::new(".") {
        Ok(ctx.work_dir.clone())
    } else {
        Ok(ctx.work_dir.join(root))
    }
}

fn scan_recording_files(
    root: &Path,
    allowed_exts: &HashSet<String>,
    recursive: bool,
) -> AppResult<Vec<RecordingFileEntry>> {
    let mut out = Vec::new();
    if !root.exists() {
        return Ok(out);
    }
    scan_dir_inner(root, allowed_exts, recursive, 0, &mut out)?;
    Ok(out)
}

fn scan_dir_inner(
    dir: &Path,
    allowed_exts: &HashSet<String>,
    recursive: bool,
    depth: usize,
    out: &mut Vec<RecordingFileEntry>,
) -> AppResult<()> {
    if depth > 8 {
        return Ok(());
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if recursive && entry.file_name() != "data" {
                scan_dir_inner(&path, allowed_exts, true, depth + 1, out)?;
            }
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".part") || name == "next-env.d.ts" {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if !allowed_exts.contains(&ext) {
            continue;
        }
        let modified_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let modified_iso = chrono::DateTime::from_timestamp(modified_secs as i64, 0)
            .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .unwrap_or_else(|| modified_secs.to_string());
        out.push(RecordingFileEntry {
            name,
            path: path.display().to_string(),
            ext,
            size: meta.len(),
            modified_secs,
            modified_iso,
        });
    }
    Ok(())
}

fn validate_http_url(raw: &str) -> AppResult<()> {
    let parsed = Url::parse(raw.trim())
        .map_err(|e| AppError::Custom(format!("[INVALID_ARGUMENT] 无效的直播间 URL `{raw}`: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") || !parsed.has_host() {
        bail!(AppError::Custom(format!(
            "[INVALID_ARGUMENT] 直播间 URL 必须是 http/https 地址: `{raw}`"
        )));
    }
    Ok(())
}

fn parse_keywords_value(raw: Option<&str>) -> Option<Value> {
    let list: Vec<Value> = raw?
        .split([',', '，'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_string()))
        .collect();
    (!list.is_empty()).then_some(Value::Array(list))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::time::Duration;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: RecordArgs,
    }

    #[test]
    fn record_subcommands_parse_cleanly() {
        assert!(Wrapper::try_parse_from(["record", "list"]).is_ok());
        assert!(Wrapper::try_parse_from(["record", "add", "https://live.bilibili.com/1", "--remark", "test", "--template", "t1"]).is_ok());
        assert!(Wrapper::try_parse_from(["record", "update", "1", "--remark", "new", "--clear-template"]).is_ok());
        assert!(Wrapper::try_parse_from(["record", "pause", "1"]).is_ok());
        assert!(Wrapper::try_parse_from(["record", "resume", "1"]).is_ok());
        assert!(Wrapper::try_parse_from(["record", "start-once", "https://live.bilibili.com/1", "--split-size", "2G"]).is_ok());
        assert!(Wrapper::try_parse_from(["record", "history", "--streamer", "test", "--limit", "10"]).is_ok());
        assert!(Wrapper::try_parse_from(["record", "files", "--limit", "50"]).is_ok());
        assert!(Wrapper::try_parse_from(["record", "cleanup", "--older-than", "7d"]).is_ok());
    }

    #[tokio::test]
    async fn record_crud_pause_resume_and_cleanup_work_on_tempdir() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = CreatorContext::with_dirs(
            dir.path().to_path_buf(),
            dir.path().join("cfg"),
            dir.path().join("cookies.json"),
        );

        // Add room
        let (added, _) = run(
            RecordArgs {
                action: RecordAction::Add {
                    url: "https://live.bilibili.com/10001".into(),
                    remark: "主播甲".into(),
                    template: None,
                    format: Some("flv".into()),
                    filename_prefix: None,
                    time_range: None,
                    excluded_keywords: Some("回放,重播".into()),
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        let id = added["id"].as_i64().unwrap();

        // Pause & Resume
        let (paused, _) = run(
            RecordArgs {
                action: RecordAction::Pause {
                    id_or_url: id.to_string(),
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(paused["recording_paused"], true);

        let (resumed, _) = run(
            RecordArgs {
                action: RecordAction::Resume {
                    id_or_url: "主播甲".into(),
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(resumed["recording_paused"], false);

        // Cleanup: create one old file and one fresh file + one .part file
        let old_file = dir.path().join("old_recording.flv");
        let fresh_file = dir.path().join("fresh_recording.flv");
        let part_file = dir.path().join("recording_now.flv.part");
        std::fs::write(&old_file, vec![0u8; 4096]).unwrap();
        std::fs::write(&fresh_file, vec![1u8; 2048]).unwrap();
        std::fs::write(&part_file, vec![2u8; 1024]).unwrap();
        let ten_days_ago = SystemTime::now() - Duration::from_secs(10 * 86_400);
        std::fs::File::options()
            .write(true)
            .open(&old_file)
            .unwrap()
            .set_modified(ten_days_ago)
            .unwrap();

        // Dry-run reports candidate without deleting
        ctx.dry_run = true;
        let (dry, _) = run(
            RecordArgs {
                action: RecordAction::Cleanup {
                    dir: Some(dir.path().to_path_buf()),
                    older_than: "7d".into(),
                    extensions: None,
                    recursive: false,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["preview"]["candidate_count"], 1);
        assert_eq!(dry["preview"]["reclaimable_bytes"], 4096);
        assert!(old_file.exists());

        // Real cleanup requires --yes
        ctx.dry_run = false;
        ctx.confirmed = true;
        let (cleaned, _) = run(
            RecordArgs {
                action: RecordAction::Cleanup {
                    dir: Some(dir.path().to_path_buf()),
                    older_than: "7d".into(),
                    extensions: None,
                    recursive: false,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(cleaned["deleted_count"], 1);
        assert_eq!(cleaned["freed_bytes"], 4096);
        assert!(!old_file.exists());
        assert!(fresh_file.exists());
        assert!(part_file.exists());

        // Remove room
        let (removed, _) = run(
            RecordArgs {
                action: RecordAction::Remove {
                    id_or_url: id.to_string(),
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(removed["deleted"], true);
    }

    #[tokio::test]
    async fn record_cleanup_rejects_remote_context_and_protects_relative_pinned_paths() {
        let dir = tempfile::tempdir().unwrap();
        // 1. Remote context must reject local cleanup
        let mut remote_ctx = CreatorContext::remote(
            Url::parse("http://127.0.0.1:19159").unwrap(),
            None,
            dir.path().join("cookies.json"),
            None,
        );
        remote_ctx.work_dir = dir.path().to_path_buf();
        remote_ctx.confirmed = true;
        let err = run(
            RecordArgs {
                action: RecordAction::Cleanup {
                    dir: Some(dir.path().to_path_buf()),
                    older_than: "7d".into(),
                    extensions: None,
                    recursive: false,
                },
            },
            &remote_ctx,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("远端"));

        // 2. Relative pinned segment path in DB must protect the canonicalized candidate file
        let rec_dir = dir.path().join("recs");
        std::fs::create_dir_all(&rec_dir).unwrap();
        let pinned_file = rec_dir.join("keep_me.flv");
        std::fs::write(&pinned_file, vec![0u8; 512]).unwrap();
        let ten_days_ago = SystemTime::now() - Duration::from_secs(10 * 86_400);
        std::fs::File::options()
            .write(true)
            .open(&pinned_file)
            .unwrap()
            .set_modified(ten_days_ago)
            .unwrap();

        let db_path = dir.path().join("data/data.sqlite3");
        let pool = crate::server::infrastructure::connection_pool::ConnectionManager::new_pool(
            db_path.to_str().unwrap(),
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO stream_sessions (id, kind, name, url, title, date, live_cover_path, started_at)
             VALUES (1, 'source', 's1', 'https://live.bilibili.com/1', 't', '2026-10-01', '', 1700000000000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Store a non-canonical relative path with `./`
        sqlx::query(
            "INSERT INTO segments (id, session_id, path, container, state, start_ms, end_ms, bytes)
             VALUES (1, 1, './recs/keep_me.flv', 'flv', 'finished', 0, 1000, 512)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO segment_pins (owner, session_id, from_ms, to_ms)
             VALUES ('clip:test', 1, 0, 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let mut local_ctx = CreatorContext::with_dirs(
            dir.path().to_path_buf(),
            dir.path().join("cfg"),
            dir.path().join("cookies.json"),
        );
        local_ctx.confirmed = true;
        let (cleaned, _) = run(
            RecordArgs {
                action: RecordAction::Cleanup {
                    dir: Some(rec_dir.clone()),
                    older_than: "7d".into(),
                    extensions: None,
                    recursive: false,
                },
            },
            &local_ctx,
        )
        .await
        .unwrap();
        assert_eq!(cleaned["deleted_count"], 0);
        assert_eq!(cleaned["skipped_pinned_count"], 1);
        assert!(pinned_file.exists());
    }
}
