//! `biliup comment …`：评论查询、楼中楼、增删置顶、收件箱、导出与本地草稿箱。

use super::{
    community_config_dir, load_bili_readonly, load_bili_readonly_or_guest, outcome_to_pair,
    parse_vid, to_app_err, write_output,
};
use crate::server::errors::{AppError, AppResult};
use crate::uploader::login_by_cookies;
use biliup::bilibili_api::comment::{
    CommentApi, CommentDraftStore, CommentSort, format_comments_export,
};
use biliup::bilibili_api::library::WriteGate;
use clap::{Args, Subcommand, ValueEnum};
use error_stack::Report;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(Args, Debug, Clone)]
pub struct CommentArgs {
    #[command(subcommand)]
    pub action: CommentAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum CommentAction {
    /// 获取稿件评论列表
    List {
        vid: String,
        #[arg(long, value_enum, default_value_t = CommentSortArg::Hot)]
        sort: CommentSortArg,
        #[arg(long, default_value_t = 1)]
        page: u32,
        #[arg(long, default_value_t = 20)]
        page_size: u32,
    },
    /// 获取楼中楼回复
    Replies {
        vid: String,
        root_rpid: u64,
        #[arg(long, default_value_t = 1)]
        page: u32,
        #[arg(long, default_value_t = 20)]
        page_size: u32,
    },
    /// 发布顶层评论
    Add {
        vid: String,
        message: String,
    },
    /// 回复指定评论
    Reply {
        vid: String,
        rpid: u64,
        message: String,
        /// 可选指定楼中楼根评论 rpid（默认同 rpid）
        #[arg(long)]
        root: Option<u64>,
    },
    /// 删除评论
    Delete {
        vid: String,
        rpid: u64,
    },
    /// 置顶或取消置顶评论
    Top {
        vid: String,
        rpid: u64,
        /// 取消置顶
        #[arg(long)]
        unpin: bool,
    },
    /// 查看收到的评论回复通知
    Inbox {
        /// 仅显示尚未回复的有效评论/提问
        #[arg(long)]
        unanswered: bool,
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    /// 导出评论为 JSON / JSONL / CSV
    Export {
        vid: String,
        #[arg(long, default_value_t = 5)]
        max_pages: u32,
        #[arg(long, value_enum, default_value_t = CommentSortArg::Hot)]
        sort: CommentSortArg,
        #[arg(long, value_enum, default_value_t = CommentExportFormat::Json)]
        format: CommentExportFormat,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// 本地评论回复草稿管理
    Draft {
        #[command(subcommand)]
        action: DraftAction,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum DraftAction {
    /// 创建回复草稿
    Create {
        vid: String,
        message: String,
        #[arg(long)]
        rpid: Option<u64>,
        #[arg(long)]
        target_user: Option<String>,
    },
    /// 列出本地草稿
    List,
    /// 人工确认后正式发出草稿
    Send {
        draft_id: String,
    },
    /// 删除草稿
    Delete {
        draft_id: String,
    },
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentSortArg {
    Hot,
    Time,
}

impl From<CommentSortArg> for CommentSort {
    fn from(value: CommentSortArg) -> Self {
        match value {
            CommentSortArg::Hot => Self::Hot,
            CommentSortArg::Time => Self::Time,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentExportFormat {
    Json,
    Jsonl,
    Csv,
}

impl CommentExportFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Jsonl => "jsonl",
            Self::Csv => "csv",
        }
    }
}

pub fn drafts_path(config_dir: &Path) -> PathBuf {
    config_dir.join("comment_drafts.json")
}

pub async fn run(
    args: CommentArgs,
    user_cookie: PathBuf,
    proxy: Option<&str>,
    gate: WriteGate,
) -> AppResult<(Value, String)> {
    let config_dir = community_config_dir();
    run_with_config_dir(args, user_cookie, proxy, gate, &config_dir).await
}

pub async fn run_with_config_dir(
    args: CommentArgs,
    user_cookie: PathBuf,
    proxy: Option<&str>,
    gate: WriteGate,
    config_dir: &Path,
) -> AppResult<(Value, String)> {
    match &args.action {
        CommentAction::Draft {
            action: DraftAction::Create { .. } | DraftAction::List | DraftAction::Delete { .. },
        } => execute_draft_local(&args, config_dir),
        CommentAction::List { .. }
        | CommentAction::Replies { .. }
        | CommentAction::Export { .. } => {
            let bili = load_bili_readonly_or_guest(user_cookie, proxy)?;
            execute(&CommentApi::new(&bili), args, gate, config_dir).await
        }
        CommentAction::Inbox { .. } => {
            let bili = load_bili_readonly(user_cookie, proxy)?;
            execute(&CommentApi::new(&bili), args, gate, config_dir).await
        }
        _ => {
            let bili = if gate.dry_run {
                load_bili_readonly_or_guest(user_cookie, proxy)?
            } else {
                login_by_cookies(user_cookie, proxy)
                    .await
                    .map_err(|e| Report::new(AppError::Custom(e.to_string())))?
            };
            execute(&CommentApi::new(&bili), args, gate, config_dir).await
        }
    }
}

pub fn execute_draft_local(args: &CommentArgs, config_dir: &Path) -> AppResult<(Value, String)> {
    let CommentAction::Draft { action } = &args.action else {
        return Err(Report::new(AppError::Custom("expected draft action".into())));
    };
    let path = drafts_path(config_dir);
    match action {
        DraftAction::Create {
            vid,
            message,
            rpid,
            target_user,
        } => {
            let draft = CommentDraftStore::create(&path, vid, *rpid, target_user.clone(), message)
                .map_err(to_app_err)?;
            let text = format!("已保存草稿 {}（目标 {}）", draft.id, draft.vid);
            Ok((serde_json::to_value(draft).unwrap_or(Value::Null), text))
        }
        DraftAction::List => {
            let drafts = CommentDraftStore::load(&path).map_err(to_app_err)?;
            let text = if drafts.is_empty() {
                "暂无评论草稿".to_string()
            } else {
                let mut lines = vec![format!("评论草稿（{} 条）：", drafts.len())];
                for d in &drafts {
                    lines.push(format!(
                        "  {} [{}] {} rpid={:?} {}",
                        d.id, d.status, d.vid, d.rpid, d.message
                    ));
                }
                lines.join("\n")
            };
            Ok((json!({ "count": drafts.len(), "drafts": drafts }), text))
        }
        DraftAction::Delete { draft_id } => {
            let removed = CommentDraftStore::delete(&path, draft_id).map_err(to_app_err)?;
            if !removed {
                return Err(Report::new(AppError::Custom(format!(
                    "未找到草稿 {draft_id}"
                ))));
            }
            Ok((
                json!({ "deleted": true, "draft_id": draft_id }),
                format!("已删除草稿 {draft_id}"),
            ))
        }
        DraftAction::Send { .. } => Err(Report::new(AppError::Custom(
            "draft send requires API client".into(),
        ))),
    }
}

pub async fn execute(
    api: &CommentApi<'_>,
    args: CommentArgs,
    gate: WriteGate,
    config_dir: &Path,
) -> AppResult<(Value, String)> {
    match args.action {
        CommentAction::List {
            vid,
            sort,
            page,
            page_size,
        } => {
            let parsed = parse_vid(&vid)?;
            let res = api
                .list(&parsed, sort.into(), page, page_size)
                .await
                .map_err(to_app_err)?;
            let mut lines = vec![format!(
                "评论（共 {} 条，第 {} 页 {} 条）：",
                res.total,
                res.page,
                res.replies.len()
            )];
            for c in &res.replies {
                lines.push(format!(
                    "  [rpid={}] {} (赞 {}): {}",
                    c.rpid, c.uname, c.like, c.message
                ));
            }
            let text = lines.join("\n");
            Ok((serde_json::to_value(res).unwrap_or(Value::Null), text))
        }
        CommentAction::Replies {
            vid,
            root_rpid,
            page,
            page_size,
        } => {
            let parsed = parse_vid(&vid)?;
            let res = api
                .replies(&parsed, root_rpid, page, page_size)
                .await
                .map_err(to_app_err)?;
            let mut lines = vec![format!(
                "楼中楼 replies（root={root_rpid}，{} 条）：",
                res.replies.len()
            )];
            for c in &res.replies {
                lines.push(format!("  [rpid={}] {}: {}", c.rpid, c.uname, c.message));
            }
            let text = lines.join("\n");
            Ok((serde_json::to_value(res).unwrap_or(Value::Null), text))
        }
        CommentAction::Add { vid, message } => {
            let parsed = parse_vid(&vid)?;
            let out = api.add(&parsed, &message, gate).await.map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已在 {vid} 发布评论"))
        }
        CommentAction::Reply {
            vid,
            rpid,
            message,
            root,
        } => {
            let parsed = parse_vid(&vid)?;
            let out = api
                .reply(&parsed, root.unwrap_or(rpid), rpid, &message, gate)
                .await
                .map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已回复 {vid} 的评论 {rpid}"))
        }
        CommentAction::Delete { vid, rpid } => {
            let parsed = parse_vid(&vid)?;
            let out = api.delete(&parsed, rpid, gate).await.map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已删除 {vid} 的评论 {rpid}"))
        }
        CommentAction::Top { vid, rpid, unpin } => {
            let parsed = parse_vid(&vid)?;
            let out = api
                .top(&parsed, rpid, unpin, gate)
                .await
                .map_err(to_app_err)?;
            let label = if unpin { "取消置顶" } else { "置顶" };
            outcome_to_pair(out, |_| format!("已{label} {vid} 的评论 {rpid}"))
        }
        CommentAction::Inbox { unanswered, limit } => {
            let items = api.inbox(unanswered, limit).await.map_err(to_app_err)?;
            let mut lines = vec![format!(
                "评论收件箱（{} 条{}）：",
                items.len(),
                if unanswered { "，仅未回复" } else { "" }
            )];
            for item in &items {
                lines.push(format!(
                    "  [source={}] {} @ {}: {}",
                    item.source_id, item.from_user, item.title, item.message
                ));
            }
            let text = lines.join("\n");
            Ok((json!({ "count": items.len(), "items": items }), text))
        }
        CommentAction::Export {
            vid,
            max_pages,
            sort,
            format,
            output,
        } => {
            let parsed = parse_vid(&vid)?;
            if let Some(ref path) = output
                && gate.dry_run
            {
                let preview = json!({
                    "dry_run": true,
                    "action": "comment.export",
                    "target": path.display().to_string(),
                    "params": { "vid": vid, "max_pages": max_pages, "format": format.as_str() },
                    "effects": ["Writes exported video comments to local disk"]
                });
                return Ok((
                    preview,
                    format!("[dry-run] 将导出 {vid} 的评论至 {}", path.display()),
                ));
            }
            let items = api
                .export(&parsed, max_pages, sort.into())
                .await
                .map_err(to_app_err)?;
            let rendered = format_comments_export(&items, format.as_str()).map_err(to_app_err)?;
            if let Some(ref path) = output {
                write_output(path, &rendered)?;
                Ok((
                    json!({ "count": items.len(), "format": format.as_str(), "output": path.display().to_string() }),
                    format!("已导出 {} 条评论至 {}", items.len(), path.display()),
                ))
            } else {
                Ok((
                    json!({ "count": items.len(), "format": format.as_str(), "content": rendered, "items": items }),
                    rendered,
                ))
            }
        }
        CommentAction::Draft {
            action: DraftAction::Send { draft_id },
        } => {
            let path = drafts_path(config_dir);
            let draft = CommentDraftStore::get(&path, &draft_id)
                .map_err(to_app_err)?
                .ok_or_else(|| Report::new(AppError::Custom(format!("未找到草稿 {draft_id}"))))?;
            let parsed = parse_vid(&draft.vid)?;
            let out = if let Some(rpid) = draft.rpid {
                api.reply(&parsed, rpid, rpid, &draft.message, gate)
                    .await
                    .map_err(to_app_err)?
            } else {
                api.add(&parsed, &draft.message, gate)
                    .await
                    .map_err(to_app_err)?
            };
            if !out.is_preview() {
                let _ = CommentDraftStore::mark_sent(&path, &draft_id);
            }
            outcome_to_pair(out, |_| format!("已发送草稿 {draft_id}"))
        }
        CommentAction::Draft { .. } => execute_draft_local(&args, config_dir),
    }
}
