//! `biliup dynamic …`：动态时间线、空间动态、详情、发布、转发与删除。

use super::{load_bili_readonly, load_bili_readonly_or_guest, outcome_to_pair, to_app_err};
use crate::server::errors::{AppError, AppResult};
use crate::uploader::login_by_cookies;
use biliup::bilibili_api::dynamic_msg::{DynamicApi, DynamicItem, DynamicTypeFilter};
use biliup::bilibili_api::library::WriteGate;
use clap::{Args, Subcommand, ValueEnum};
use error_stack::Report;
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Args, Debug, Clone)]
pub struct DynamicArgs {
    #[command(subcommand)]
    pub action: DynamicAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum DynamicAction {
    /// 获取关注动态时间线
    Feed {
        #[arg(long = "type", value_enum, default_value_t = DynamicTypeArg::All)]
        dtype: DynamicTypeArg,
        #[arg(long)]
        offset: Option<String>,
        #[arg(long, default_value_t = 1)]
        page: u32,
    },
    /// 获取指定 UP 主空间公开动态
    List {
        uid: u64,
        #[arg(long)]
        offset: Option<String>,
    },
    /// 查看单条动态详情与互动统计
    Get {
        dynamic_id: String,
    },
    /// 发布图文动态
    Post {
        text: String,
        /// 可选附加图片路径列表
        #[arg(long = "images", num_args = 1..)]
        images: Vec<PathBuf>,
    },
    /// 转发动态或视频（支持 dynamic_id 或 BV/av 号）
    Repost {
        target: String,
        #[arg(default_value_t)]
        text: String,
    },
    /// 删除动态
    Delete {
        dynamic_id: String,
    },
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicTypeArg {
    All,
    Video,
    Article,
    Draw,
}

impl From<DynamicTypeArg> for DynamicTypeFilter {
    fn from(value: DynamicTypeArg) -> Self {
        match value {
            DynamicTypeArg::All => Self::All,
            DynamicTypeArg::Video => Self::Video,
            DynamicTypeArg::Article => Self::Article,
            DynamicTypeArg::Draw => Self::Draw,
        }
    }
}

pub async fn run(
    args: DynamicArgs,
    user_cookie: PathBuf,
    proxy: Option<&str>,
    gate: WriteGate,
) -> AppResult<(Value, String)> {
    let bili = match &args.action {
        DynamicAction::List { .. } | DynamicAction::Get { .. } => {
            load_bili_readonly_or_guest(user_cookie, proxy)?
        }
        DynamicAction::Feed { .. } => load_bili_readonly(user_cookie, proxy)?,
        _ if gate.dry_run => load_bili_readonly_or_guest(user_cookie, proxy)?,
        _ => login_by_cookies(user_cookie, proxy)
            .await
            .map_err(|e| Report::new(AppError::Custom(e.to_string())))?,
    };
    execute(&DynamicApi::new(&bili), args, gate).await
}

pub async fn execute(
    api: &DynamicApi<'_>,
    args: DynamicArgs,
    gate: WriteGate,
) -> AppResult<(Value, String)> {
    match args.action {
        DynamicAction::Feed {
            dtype,
            offset,
            page,
        } => {
            let res = api
                .feed(dtype.into(), offset.as_deref(), page)
                .await
                .map_err(to_app_err)?;
            let text = format_dynamic_list(&res.items, "关注动态");
            Ok((serde_json::to_value(res).unwrap_or(Value::Null), text))
        }
        DynamicAction::List { uid, offset } => {
            let res = api.space(uid, offset.as_deref()).await.map_err(to_app_err)?;
            let text = format_dynamic_list(&res.items, &format!("用户 {uid} 动态"));
            Ok((serde_json::to_value(res).unwrap_or(Value::Null), text))
        }
        DynamicAction::Get { dynamic_id } => {
            let item = api.get(&dynamic_id).await.map_err(to_app_err)?;
            let text = format!(
                "动态 {}（{}）\nUP: {} | 赞 {} 评 {} 转 {}\n{}",
                item.id,
                item.item_type,
                item.author_name,
                item.like_count,
                item.comment_count,
                item.forward_count,
                item.text
            );
            Ok((serde_json::to_value(item).unwrap_or(Value::Null), text))
        }
        DynamicAction::Post { text, images } => {
            if gate.dry_run {
                let preview = json!({
                    "dry_run": true,
                    "action": "dynamic.post",
                    "target": "self",
                    "params": { "text": text, "images": images.iter().map(|p| p.display().to_string()).collect::<Vec<_>>() },
                    "effects": ["Uploads images (if any) and publishes a new public Bilibili dynamic post"]
                });
                return Ok((
                    preview,
                    format!("[dry-run] 将发布动态（附带 {} 张图片）：{text}", images.len()),
                ));
            }
            if !gate.confirmed {
                return Err(Report::new(AppError::Custom(
                    "confirmation required for 'dynamic.post'; pass --yes to confirm or --dry-run to preview".into(),
                )));
            }
            let mut uploaded = Vec::with_capacity(images.len());
            for path in &images {
                let bytes = std::fs::read(path).map_err(|e| {
                    Report::new(AppError::Custom(format!(
                        "读取图片 {} 失败：{e}",
                        path.display()
                    )))
                })?;
                let fname = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("image.jpg");
                let pic = api.upload_image(fname, &bytes).await.map_err(to_app_err)?;
                uploaded.push(pic);
            }
            let out = api.post(&text, &uploaded, gate).await.map_err(to_app_err)?;
            outcome_to_pair(out, |_| "动态发布成功".to_string())
        }
        DynamicAction::Repost { target, text } => {
            let out = api.repost(&target, &text, gate).await.map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已转发 {target}"))
        }
        DynamicAction::Delete { dynamic_id } => {
            let out = api.delete(&dynamic_id, gate).await.map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已删除动态 {dynamic_id}"))
        }
    }
}

fn format_dynamic_list(items: &[DynamicItem], heading: &str) -> String {
    if items.is_empty() {
        return format!("{heading}：无动态");
    }
    let mut lines = vec![format!("{heading}（{} 条）：", items.len())];
    for item in items {
        let summary = if !item.text.is_empty() {
            item.text.as_str()
        } else {
            item.archive_title.as_deref().unwrap_or("")
        };
        lines.push(format!(
            "  [{}] {} ({}) 赞{} 评{} 转{} | {}",
            item.id,
            item.author_name,
            item.item_type,
            item.like_count,
            item.comment_count,
            item.forward_count,
            summary
        ));
    }
    lines.join("\n")
}
