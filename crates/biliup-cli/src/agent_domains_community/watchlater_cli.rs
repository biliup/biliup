//! `biliup watchlater …`：稍后再看列表查询、增删与清理已观看。

use super::{
    load_bili_readonly, load_bili_readonly_or_guest, outcome_to_pair, parse_vid, to_app_err,
};
use crate::server::errors::{AppError, AppResult};
use crate::uploader::login_by_cookies;
use biliup::bilibili_api::library::{WatchlaterApi, WriteGate};
use clap::{Args, Subcommand};
use error_stack::Report;
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Args, Debug, Clone)]
pub struct WatchlaterArgs {
    #[command(subcommand)]
    pub action: WatchlaterAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum WatchlaterAction {
    /// 列出稍后再看列表
    List,
    /// 添加稿件到稍后再看
    Add {
        /// BV 号或 av 号
        vid: String,
    },
    /// 从稍后再看移除稿件
    Remove {
        /// BV 号或 av 号
        vid: String,
    },
    /// 清理已观看条目
    ClearViewed,
}

pub async fn run(
    args: WatchlaterArgs,
    user_cookie: PathBuf,
    proxy: Option<&str>,
    gate: WriteGate,
) -> AppResult<(Value, String)> {
    let bili = match &args.action {
        WatchlaterAction::List => load_bili_readonly(user_cookie, proxy)?,
        _ if gate.dry_run => load_bili_readonly_or_guest(user_cookie, proxy)?,
        _ => login_by_cookies(user_cookie, proxy)
            .await
            .map_err(|e| Report::new(AppError::Custom(e.to_string())))?,
    };
    execute(&WatchlaterApi::new(&bili), args, gate).await
}

pub async fn execute(
    api: &WatchlaterApi<'_>,
    args: WatchlaterArgs,
    gate: WriteGate,
) -> AppResult<(Value, String)> {
    match args.action {
        WatchlaterAction::List => {
            let items = api.list().await.map_err(to_app_err)?;
            let text = if items.is_empty() {
                "稍后再看列表为空".to_string()
            } else {
                let mut lines = vec![format!("稍后再看（{} 条）：", items.len())];
                for (i, item) in items.iter().enumerate() {
                    lines.push(format!(
                        "  {:>3}. {}  {}  UP:{}  进度:{}s/{}s",
                        i + 1,
                        item.bvid,
                        item.title,
                        item.author_name,
                        item.progress,
                        item.duration
                    ));
                }
                lines.join("\n")
            };
            Ok((json!({ "count": items.len(), "items": items }), text))
        }
        WatchlaterAction::Add { vid } => {
            let parsed = parse_vid(&vid)?;
            let out = api.add(&parsed, gate).await.map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已将 {vid} 添加到稍后再看"))
        }
        WatchlaterAction::Remove { vid } => {
            let parsed = parse_vid(&vid)?;
            let out = api.remove(&parsed, gate).await.map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已从稍后再看移除 {vid}"))
        }
        WatchlaterAction::ClearViewed => {
            let out = api.clear_viewed(gate).await.map_err(to_app_err)?;
            outcome_to_pair(out, |_| "已清理稍后再看中已观看的视频".to_string())
        }
    }
}
