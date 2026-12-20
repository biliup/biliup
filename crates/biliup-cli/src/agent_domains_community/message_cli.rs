//! `biliup message …`：未读提醒、回复/赞/@、私信会话与发送。

use super::{load_bili_readonly, load_bili_readonly_or_guest, outcome_to_pair, to_app_err};
use crate::server::errors::{AppError, AppResult};
use crate::uploader::login_by_cookies;
use biliup::bilibili_api::dynamic_msg::MessageApi;
use biliup::bilibili_api::library::WriteGate;
use clap::{Args, Subcommand};
use error_stack::Report;
use serde_json::Value;
use std::path::PathBuf;

#[derive(Args, Debug, Clone)]
pub struct MessageArgs {
    #[command(subcommand)]
    pub action: MessageAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum MessageAction {
    /// 查询各类通知与私信未读数
    Unread,
    /// 查看收到的回复通知
    Replies {
        #[arg(long)]
        id: Option<u64>,
        #[arg(long)]
        time: Option<u64>,
    },
    /// 查看收到的赞
    Likes {
        #[arg(long)]
        id: Option<u64>,
        #[arg(long)]
        time: Option<u64>,
    },
    /// 查看 @ 我的通知
    Mentions {
        #[arg(long)]
        id: Option<u64>,
        #[arg(long)]
        time: Option<u64>,
    },
    /// 查询私信会话列表
    Sessions {
        #[arg(long, default_value_t = 20)]
        size: u32,
    },
    /// 查询与指定用户的私信历史
    History {
        talker_id: u64,
        #[arg(long, default_value_t = 20)]
        size: u32,
    },
    /// 向指定用户发送私信（高风险写操作，需确认）
    Send {
        talker_id: u64,
        text: String,
    },
    /// 标记私信会话已读至指定序列号（写操作，需确认）
    Ack {
        talker_id: u64,
        #[arg(long)]
        ack_seqno: u64,
    },
}

pub async fn run(
    args: MessageArgs,
    user_cookie: PathBuf,
    proxy: Option<&str>,
    gate: WriteGate,
) -> AppResult<(Value, String)> {
    let bili = match &args.action {
        MessageAction::Send { .. } | MessageAction::Ack { .. } => {
            if gate.dry_run {
                load_bili_readonly_or_guest(user_cookie, proxy)?
            } else {
                login_by_cookies(user_cookie, proxy)
                    .await
                    .map_err(|e| Report::new(AppError::Custom(e.to_string())))?
            }
        }
        _ => load_bili_readonly(user_cookie, proxy)?,
    };
    execute(&MessageApi::new(&bili), args, gate).await
}

pub async fn execute(
    api: &MessageApi<'_>,
    args: MessageArgs,
    gate: WriteGate,
) -> AppResult<(Value, String)> {
    match args.action {
        MessageAction::Unread => {
            let u = api.unread().await.map_err(to_app_err)?;
            let text = format!(
                "未读消息：回复 {} | @ {} | 点赞 {} | 系统 {} | UP通知 {} | 私信(关注) {} | 私信(未关注) {}",
                u.reply, u.at, u.like, u.sys_msg, u.up, u.dm_follow, u.dm_unfollow
            );
            Ok((serde_json::to_value(u).unwrap_or(Value::Null), text))
        }
        MessageAction::Replies { id, time } => {
            let data = api.replies(id, time).await.map_err(to_app_err)?;
            let count = data
                .get("items")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Ok((data, format!("收到 {count} 条回复通知")))
        }
        MessageAction::Likes { id, time } => {
            let data = api.likes(id, time).await.map_err(to_app_err)?;
            let count = data
                .pointer("/total/items")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Ok((data, format!("收到 {count} 条点赞通知")))
        }
        MessageAction::Mentions { id, time } => {
            let data = api.mentions(id, time).await.map_err(to_app_err)?;
            let count = data
                .get("items")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Ok((data, format!("收到 {count} 条 @ 通知")))
        }
        MessageAction::Sessions { size } => {
            let data = api.sessions(size).await.map_err(to_app_err)?;
            let count = data
                .get("session_list")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Ok((data, format!("私信会话共 {count} 个")))
        }
        MessageAction::History { talker_id, size } => {
            let data = api.session_history(talker_id, size).await.map_err(to_app_err)?;
            let count = data
                .get("messages")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Ok((data, format!("与用户 {talker_id} 的私信共 {count} 条")))
        }
        MessageAction::Send { talker_id, text } => {
            let out = api
                .send_message(talker_id, &text, gate)
                .await
                .map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已向用户 {talker_id} 发送私信"))
        }
        MessageAction::Ack {
            talker_id,
            ack_seqno,
        } => {
            let out = api
                .update_ack(talker_id, ack_seqno, gate)
                .await
                .map_err(to_app_err)?;
            outcome_to_pair(out, |_| {
                format!("已将用户 {talker_id} 的私信会话标记已读至 seqno={ack_seqno}")
            })
        }
    }
}
