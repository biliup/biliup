//! `biliup favorite …`：收藏夹增删改查、稿件加入/移除/移动与清理失效视频。

use super::{
    load_bili_readonly, load_bili_readonly_or_guest, outcome_to_pair, parse_vid, to_app_err,
};
use crate::server::errors::{AppError, AppResult};
use crate::uploader::login_by_cookies;
use biliup::bilibili_api::library::{FavoriteApi, WriteGate};
use clap::{Args, Subcommand};
use error_stack::Report;
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Args, Debug, Clone)]
pub struct FavoriteArgs {
    #[command(subcommand)]
    pub action: FavoriteAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum FavoriteAction {
    /// 列出已创建的收藏夹
    List {
        /// 可选指定用户 UID（默认当前登录账号）
        #[arg(long)]
        uid: Option<u64>,
    },
    /// 查询收藏夹内稿件
    Items {
        /// 收藏夹 media_id
        media_id: u64,
        /// 关键词筛选
        #[arg(long)]
        keyword: Option<String>,
        /// 页码（从 1 开始）
        #[arg(long, default_value_t = 1)]
        page: u32,
        /// 每页条数（1-20）
        #[arg(long, default_value_t = 20)]
        page_size: u32,
    },
    /// 新建收藏夹
    Create {
        /// 标题
        title: String,
        /// 简介
        #[arg(long, default_value_t)]
        intro: String,
        /// 设为私密收藏夹
        #[arg(long)]
        private: bool,
    },
    /// 修改收藏夹
    Edit {
        /// 收藏夹 media_id
        media_id: u64,
        /// 新标题
        title: String,
        /// 新简介
        #[arg(long, default_value_t)]
        intro: String,
        /// 设为私密收藏夹
        #[arg(long)]
        private: bool,
    },
    /// 删除收藏夹
    Delete {
        /// 收藏夹 media_id
        media_id: u64,
    },
    /// 向收藏夹添加稿件
    Add {
        /// 目标收藏夹 media_id
        media_id: u64,
        /// 稿件 BV/av 号
        vid: String,
    },
    /// 从收藏夹移除稿件
    Remove {
        /// 收藏夹 media_id
        media_id: u64,
        /// 稿件 BV/av 号
        vid: String,
    },
    /// 将稿件从一个收藏夹移动到另一个收藏夹
    Move {
        /// 源收藏夹 media_id
        src_media_id: u64,
        /// 目标收藏夹 media_id
        tar_media_id: u64,
        /// 稿件 BV/av 号列表
        #[arg(required = true)]
        vids: Vec<String>,
    },
    /// 清理收藏夹内失效视频
    Clean {
        /// 收藏夹 media_id
        media_id: u64,
    },
}

pub async fn run(
    args: FavoriteArgs,
    user_cookie: PathBuf,
    proxy: Option<&str>,
    gate: WriteGate,
) -> AppResult<(Value, String)> {
    let bili = match &args.action {
        FavoriteAction::List { .. } | FavoriteAction::Items { .. } => {
            load_bili_readonly(user_cookie, proxy)?
        }
        _ if gate.dry_run => load_bili_readonly_or_guest(user_cookie, proxy)?,
        _ => login_by_cookies(user_cookie, proxy)
            .await
            .map_err(|e| Report::new(AppError::Custom(e.to_string())))?,
    };
    execute(&FavoriteApi::new(&bili), args, gate).await
}

pub async fn execute(
    api: &FavoriteApi<'_>,
    args: FavoriteArgs,
    gate: WriteGate,
) -> AppResult<(Value, String)> {
    match args.action {
        FavoriteAction::List { uid } => {
            let folders = api.list_folders(uid).await.map_err(to_app_err)?;
            let text = if folders.is_empty() {
                "暂无收藏夹".to_string()
            } else {
                let mut lines = vec![format!("收藏夹（{} 个）：", folders.len())];
                for f in &folders {
                    lines.push(format!("  {}  {}  ({} 条)", f.id, f.title, f.media_count));
                }
                lines.join("\n")
            };
            Ok((json!({ "count": folders.len(), "folders": folders }), text))
        }
        FavoriteAction::Items {
            media_id,
            keyword,
            page,
            page_size,
        } => {
            let res = api
                .list_items(media_id, keyword.as_deref(), page, page_size)
                .await
                .map_err(to_app_err)?;
            let mut lines = vec![format!(
                "收藏夹 {}「{}」（共 {} 条，当前页 {} 条）：",
                res.media_id,
                res.title,
                res.total,
                res.items.len()
            )];
            for item in &res.items {
                lines.push(format!(
                    "  {}  {}  UP:{}",
                    item.bvid, item.title, item.upper_name
                ));
            }
            let text = lines.join("\n");
            Ok((serde_json::to_value(res).unwrap_or(Value::Null), text))
        }
        FavoriteAction::Create {
            title,
            intro,
            private,
        } => {
            let out = api
                .create_folder(&title, &intro, private, gate)
                .await
                .map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已创建收藏夹「{title}」"))
        }
        FavoriteAction::Edit {
            media_id,
            title,
            intro,
            private,
        } => {
            let out = api
                .edit_folder(media_id, &title, &intro, private, gate)
                .await
                .map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已更新收藏夹 {media_id} -> 「{title}」"))
        }
        FavoriteAction::Delete { media_id } => {
            let out = api.delete_folder(media_id, gate).await.map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已删除收藏夹 {media_id}"))
        }
        FavoriteAction::Add { media_id, vid } => {
            let parsed = parse_vid(&vid)?;
            let out = api
                .deal_item(&parsed, &[media_id], &[], gate)
                .await
                .map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已将 {vid} 加入收藏夹 {media_id}"))
        }
        FavoriteAction::Remove { media_id, vid } => {
            let parsed = parse_vid(&vid)?;
            let out = api
                .deal_item(&parsed, &[], &[media_id], gate)
                .await
                .map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已将 {vid} 移出收藏夹 {media_id}"))
        }
        FavoriteAction::Move {
            src_media_id,
            tar_media_id,
            vids,
        } => {
            let parsed: Vec<_> = vids.iter().map(|v| parse_vid(v)).collect::<AppResult<_>>()?;
            let out = api
                .move_items(src_media_id, tar_media_id, &parsed, gate)
                .await
                .map_err(to_app_err)?;
            outcome_to_pair(out, |_| {
                format!(
                    "已将 {} 个稿件从收藏夹 {src_media_id} 移动至 {tar_media_id}",
                    vids.len()
                )
            })
        }
        FavoriteAction::Clean { media_id } => {
            let out = api.clean_invalid(media_id, gate).await.map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已清理收藏夹 {media_id} 中的失效视频"))
        }
    }
}
