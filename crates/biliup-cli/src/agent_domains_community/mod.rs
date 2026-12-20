//! Issue #1963 社区与数据运营域 CLI 子命令集合：
//! - 二.4 历史记录、稍后再看、收藏夹（`history`, `watchlater`, `favorite`）
//! - 二.6 评论与弹幕（`comment`, `danmaku`）
//! - 二.7 动态与消息（`dynamic`, `message`）
//! - 二.8 创作者数据中心（`analytics`）
//!
//! 所有子命令处理函数统一返回 `AppResult<(serde_json::Value, String)>`，
//! 写操作统一接收 [`WriteGate`] 以便 Wave 2 接入全局 `--dry-run` / `--yes` / `--read-only`。

pub mod analytics_cli;
pub mod comment_cli;
pub mod danmaku_cli;
pub mod dynamic_cli;
pub mod favorite_cli;
pub mod history_cli;
pub mod message_cli;
pub mod watchlater_cli;

use crate::server::errors::{AppError, AppResult};
use biliup::bilibili_api::library::{WriteOutcome, write_private_file};
use biliup::error::Kind;
use biliup::uploader::bilibili::{BiliBili, Vid};
use biliup::uploader::credential::{LoginInfo, bilibili_from_cookies, bilibili_from_info};
use error_stack::Report;
use serde::Serialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub use analytics_cli::AnalyticsArgs;
pub use biliup::bilibili_api::WriteGate;
pub use comment_cli::CommentArgs;
pub use danmaku_cli::DanmakuArgs;
pub use dynamic_cli::DynamicArgs;
pub use favorite_cli::FavoriteArgs;
pub use history_cli::HistoryArgs;
pub use message_cli::MessageArgs;
pub use watchlater_cli::WatchlaterArgs;

/// 解析配置目录（优先 `BILIUP_CONFIG_DIR`，支持 `trim` 与 `~` 展开，否则 `dirs::config_dir()/biliup`）。
pub fn community_config_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("BILIUP_CONFIG_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(shellexpand::tilde(trimmed).into_owned());
        }
    }
    dirs::config_dir()
        .map(|d| d.join("biliup"))
        .unwrap_or_else(|| PathBuf::from(".biliup"))
}

/// 只读加载本地 Cookie 凭据（绝不刷新或覆写磁盘 `cookies.json`）。
pub(crate) fn load_bili_readonly(user_cookie: PathBuf, proxy: Option<&str>) -> AppResult<BiliBili> {
    if !user_cookie.is_file() {
        return Err(Report::new(AppError::Custom(format!(
            "[AUTH_REQUIRED] 未找到登录凭据文件: {}",
            user_cookie.display()
        ))));
    }
    bilibili_from_cookies(user_cookie, proxy).map_err(to_app_err)
}

/// 优先只读加载本地 Cookie；无凭据文件时以游客模式构造 `BiliBili` 客户端（用于公开只读查询与 dry-run）。
pub(crate) fn load_bili_readonly_or_guest(
    user_cookie: PathBuf,
    proxy: Option<&str>,
) -> AppResult<BiliBili> {
    if user_cookie.is_file() {
        return bilibili_from_cookies(user_cookie, proxy).map_err(to_app_err);
    }
    let guest: LoginInfo = serde_json::from_value(json!({
        "cookie_info": { "cookies": [] },
        "sso": [],
        "token_info": {
            "access_token": "",
            "expires_in": 0,
            "mid": 0,
            "refresh_token": ""
        },
        "platform": null
    }))
    .map_err(|e| Report::new(AppError::Custom(e.to_string())))?;
    bilibili_from_info(guest, proxy).map_err(to_app_err)
}

pub(crate) fn to_app_err(err: Kind) -> Report<AppError> {
    Report::new(AppError::Custom(err.to_string()))
}

pub(crate) fn parse_vid(raw: &str) -> AppResult<Vid> {
    Vid::from_str(raw.trim()).map_err(|_| {
        Report::new(AppError::Custom(format!(
            "无效的视频标识 '{raw}'（请传入 BV 号、av 号或纯数字 aid）"
        )))
    })
}

pub(crate) fn write_output(path: &Path, content: &str) -> AppResult<()> {
    write_private_file(path, content.as_bytes())
        .map_err(|e| Report::new(AppError::Custom(format!("写入文件 {} 失败：{e}", path.display()))))
}

pub(crate) fn outcome_to_pair<T: Serialize>(
    outcome: WriteOutcome<T>,
    executed_message: impl FnOnce(&T) -> String,
) -> AppResult<(Value, String)> {
    match outcome {
        WriteOutcome::Preview(preview) => {
            let text = format!(
                "[dry-run] 将执行 {}（目标：{}）\n影响：{}\n参数：{}",
                preview.action,
                preview.target,
                preview.effects.join("；"),
                serde_json::to_string(&preview.params).unwrap_or_default()
            );
            let value = serde_json::to_value(preview)
                .map_err(|e| Report::new(AppError::Custom(e.to_string())))?;
            Ok((value, text))
        }
        WriteOutcome::Executed(data) => {
            let text = executed_message(&data);
            let value = serde_json::to_value(data)
                .map_err(|e| Report::new(AppError::Custom(e.to_string())))?;
            Ok((value, text))
        }
    }
}
