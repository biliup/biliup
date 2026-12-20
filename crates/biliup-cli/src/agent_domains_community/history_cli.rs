//! `biliup history …`：观看历史查询、导出与本地全文检索索引。

use super::{community_config_dir, load_bili_readonly, to_app_err, write_output};
use crate::server::errors::{AppError, AppResult};
use biliup::bilibili_api::library::{
    HistoryApi, HistoryItem, HistoryKind, WriteGate, format_history_export, search_history_jsonl,
    sync_history_jsonl,
};
use clap::{Args, Subcommand, ValueEnum};
use error_stack::Report;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(Args, Debug, Clone)]
pub struct HistoryArgs {
    #[command(subcommand)]
    pub action: HistoryAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum HistoryAction {
    /// 查询视频观看历史
    Video(HistoryFilterArgs),
    /// 查询直播观看历史
    Live(HistoryFilterArgs),
    /// 查询专栏阅读历史
    Article(HistoryFilterArgs),
    /// 查询全部类型历史记录
    All(HistoryFilterArgs),
    /// 导出观看历史为 JSON / JSONL / CSV
    Export {
        /// 仅导出最近 N 天
        #[arg(long)]
        days: Option<u32>,
        /// 最大导出条数
        #[arg(long, default_value_t = 200)]
        max_items: usize,
        /// 导出格式
        #[arg(long, value_enum, default_value_t = HistoryExportFormat::Json)]
        format: HistoryExportFormat,
        /// 输出文件路径；不指定则直接返回内容
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// 显式将近期历史记录备份到本地 JSONL 索引（权限 0600）
    SyncIndex {
        /// 同步最近 N 天（默认 30 天）
        #[arg(long, default_value_t = 30)]
        days: u32,
        /// 最大拉取条数
        #[arg(long, default_value_t = 500)]
        max_items: usize,
    },
    /// 在本地历史 JSONL 索引中全文检索
    SearchLocal {
        /// 检索关键词（匹配标题/UP主/BV号/URL）
        query: String,
        /// 最多返回条数
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

#[derive(Args, Debug, Clone)]
pub struct HistoryFilterArgs {
    /// 仅显示最近 N 天
    #[arg(long)]
    pub days: Option<u32>,
    /// 按标题或 UP 主关键词过滤
    #[arg(long)]
    pub keyword: Option<String>,
    /// 最多返回条数
    #[arg(long, default_value_t = 50)]
    pub max_items: usize,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryExportFormat {
    Json,
    Jsonl,
    Csv,
}

impl HistoryExportFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Jsonl => "jsonl",
            Self::Csv => "csv",
        }
    }
}

pub fn history_index_path(config_dir: &Path) -> PathBuf {
    config_dir.join("library").join("history.jsonl")
}

pub async fn run(
    args: HistoryArgs,
    user_cookie: PathBuf,
    proxy: Option<&str>,
    gate: WriteGate,
) -> AppResult<(Value, String)> {
    let config_dir = community_config_dir();
    run_with_config_dir(args, user_cookie, proxy, gate, &config_dir).await
}

pub async fn run_with_config_dir(
    args: HistoryArgs,
    user_cookie: PathBuf,
    proxy: Option<&str>,
    gate: WriteGate,
    config_dir: &Path,
) -> AppResult<(Value, String)> {
    match &args.action {
        HistoryAction::SearchLocal { .. } => execute_local(&args, config_dir),
        HistoryAction::SyncIndex { .. } if gate.dry_run => {
            let bili = super::load_bili_readonly_or_guest(user_cookie, proxy)?;
            execute(&HistoryApi::new(&bili), args, gate, config_dir).await
        }
        _ => {
            let bili = load_bili_readonly(user_cookie, proxy)?;
            execute(&HistoryApi::new(&bili), args, gate, config_dir).await
        }
    }
}

pub fn execute_local(args: &HistoryArgs, config_dir: &Path) -> AppResult<(Value, String)> {
    let HistoryAction::SearchLocal { query, limit } = &args.action else {
        return Err(Report::new(AppError::Custom("expected search-local".into())));
    };
    let path = history_index_path(config_dir);
    let items = search_history_jsonl(&path, query, *limit).map_err(to_app_err)?;
    let text = format_history_lines(&items, &format!("本地历史搜索 \"{query}\""));
    Ok((
        json!({ "query": query, "path": path.display().to_string(), "count": items.len(), "items": items }),
        text,
    ))
}

pub async fn execute(
    api: &HistoryApi<'_>,
    args: HistoryArgs,
    gate: WriteGate,
    config_dir: &Path,
) -> AppResult<(Value, String)> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    match args.action {
        HistoryAction::Video(f) => fetch_and_render(api, HistoryKind::Video, f, now).await,
        HistoryAction::Live(f) => fetch_and_render(api, HistoryKind::Live, f, now).await,
        HistoryAction::Article(f) => fetch_and_render(api, HistoryKind::Article, f, now).await,
        HistoryAction::All(f) => fetch_and_render(api, HistoryKind::All, f, now).await,
        HistoryAction::Export {
            days,
            max_items,
            format,
            output,
        } => {
            if let Some(ref path) = output {
                if gate.dry_run {
                    let preview = json!({
                        "dry_run": true,
                        "action": "history.export",
                        "target": path.display().to_string(),
                        "params": { "days": days, "max_items": max_items, "format": format.as_str() },
                        "effects": ["Writes exported watch history file to local disk"]
                    });
                    return Ok((
                        preview,
                        format!("[dry-run] 将导出历史记录至 {}", path.display()),
                    ));
                }
                let items = api
                    .fetch_history(HistoryKind::All, days, None, max_items, now)
                    .await
                    .map_err(to_app_err)?;
                let rendered =
                    format_history_export(&items, format.as_str()).map_err(to_app_err)?;
                write_output(path, &rendered)?;
                let text = format!("已导出 {} 条历史记录至 {}", items.len(), path.display());
                Ok((
                    json!({ "count": items.len(), "format": format.as_str(), "output": path.display().to_string() }),
                    text,
                ))
            } else {
                let items = api
                    .fetch_history(HistoryKind::All, days, None, max_items, now)
                    .await
                    .map_err(to_app_err)?;
                let rendered =
                    format_history_export(&items, format.as_str()).map_err(to_app_err)?;
                Ok((
                    json!({ "count": items.len(), "format": format.as_str(), "content": rendered, "items": items }),
                    rendered,
                ))
            }
        }
        HistoryAction::SyncIndex { days, max_items } => {
            let path = history_index_path(config_dir);
            if gate.dry_run {
                let preview = json!({
                    "dry_run": true,
                    "action": "history.sync_index",
                    "target": path.display().to_string(),
                    "params": { "days": days, "max_items": max_items },
                    "effects": ["Fetches recent watch history and merges deduplicated records into local history.jsonl (0600)"]
                });
                let text = format!(
                    "[dry-run] 将同步最近 {days} 天历史记录（最多 {max_items} 条）到本地索引 {}",
                    path.display()
                );
                return Ok((preview, text));
            }
            let items = api
                .fetch_history(HistoryKind::All, Some(days), None, max_items, now)
                .await
                .map_err(to_app_err)?;
            let (added, total) = sync_history_jsonl(&path, &items).map_err(to_app_err)?;
            let text = format!(
                "已同步本地历史索引 {}（新增 {added} 条，总计 {total} 条）",
                path.display()
            );
            Ok((
                json!({ "path": path.display().to_string(), "fetched": items.len(), "added": added, "total": total }),
                text,
            ))
        }
        HistoryAction::SearchLocal { .. } => execute_local(&args, config_dir),
    }
}

async fn fetch_and_render(
    api: &HistoryApi<'_>,
    kind: HistoryKind,
    filter: HistoryFilterArgs,
    now: u64,
) -> AppResult<(Value, String)> {
    let items = api
        .fetch_history(
            kind,
            filter.days,
            filter.keyword.as_deref(),
            filter.max_items,
            now,
        )
        .await
        .map_err(to_app_err)?;
    let label = format!("历史记录（{}）", kind.business_param());
    let text = format_history_lines(&items, &label);
    Ok((
        json!({ "kind": kind, "count": items.len(), "items": items }),
        text,
    ))
}

fn format_history_lines(items: &[HistoryItem], heading: &str) -> String {
    if items.is_empty() {
        return format!("{heading}：无记录");
    }
    let mut lines = Vec::with_capacity(items.len() + 1);
    lines.push(format!("{heading}（{} 条）：", items.len()));
    for (idx, item) in items.iter().enumerate() {
        let id = if !item.bvid.is_empty() {
            item.bvid.clone()
        } else {
            format!("{}:{}", item.business, item.oid)
        };
        lines.push(format!(
            "  {:>3}. [{}] {}  UP:{}  进度:{}s/{}s",
            idx + 1,
            id,
            item.title,
            item.author_name,
            item.progress,
            item.duration
        ));
    }
    lines.join("\n")
}
