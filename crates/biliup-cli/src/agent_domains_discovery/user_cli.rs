//! `biliup user ...` CLI definitions & Bilibili user/social handlers.
//!
//! Preserves existing Web UI admin subcommands (`list`, `reset-password <username>`)
//! so Wave 2 integration remains 100% backward compatible.

use super::{fmt_count, fmt_duration, fmt_timestamp};
use biliup::bilibili_api::user_social::{
    RelationPage, get_followers, get_followings, get_mutuals, get_my_profile, get_user_coins,
    get_user_likes, get_user_live, get_user_masterpieces, get_user_profile, get_user_seasons,
    get_user_videos,
};
use biliup::bilibili_api::{BiliApiClient, BiliApiError, BiliApiResult};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

#[derive(Args, Debug, Clone)]
pub struct UserArgs {
    #[command(subcommand)]
    pub action: UserSubcommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum UserSubcommand {
    /// 列出所有 Web 界面登录用户（保留原管理命令）
    List,
    /// 重置某个 Web 用户的密码并让其所有会话失效（保留原管理命令）
    ResetPassword {
        /// 用户名（大小写不敏感）
        username: String,
    },
    /// 查看当前登录 B 站账号资料与关注/粉丝统计
    Me,
    /// 查询指定 UP 主公开资料、认证信息与粉丝/获赞统计
    #[command(visible_alias = "info")]
    Get {
        /// 用户 UID
        uid: u64,
    },
    /// 查询 UP 主投稿视频列表
    Videos {
        /// 用户 UID
        uid: u64,
        /// 排序方式：pubdate / click / stow
        #[arg(long, default_value = "pubdate")]
        order: String,
        /// 标题关键词筛选
        #[arg(long)]
        keyword: Option<String>,
        #[arg(long, default_value_t = 1)]
        page: u32,
        #[arg(long, default_value_t = 20)]
        page_size: u32,
    },
    /// 查询 UP 主代表作
    Masterpieces {
        /// 用户 UID
        uid: u64,
    },
    /// 查询 UP 主合集与系列列表
    Seasons {
        /// 用户 UID
        uid: u64,
        #[arg(long, default_value_t = 1)]
        page: u32,
        #[arg(long, default_value_t = 20)]
        page_size: u32,
    },
    /// 查询关注列表（省略 uid 时查当前登录账号）
    Following {
        uid: Option<u64>,
        #[arg(long, default_value_t = 1)]
        page: u32,
        #[arg(long, default_value_t = 20)]
        page_size: u32,
        /// 排序：空为最近关注，attention 为最常访问
        #[arg(long)]
        order: Option<String>,
    },
    /// 查询粉丝列表（省略 uid 时查当前登录账号）
    Followers {
        uid: Option<u64>,
        #[arg(long, default_value_t = 1)]
        page: u32,
        #[arg(long, default_value_t = 20)]
        page_size: u32,
    },
    /// 查询当前账号互相关注好友
    Mutuals {
        #[arg(long, default_value_t = 1)]
        page: u32,
        #[arg(long, default_value_t = 20)]
        page_size: u32,
    },
    /// 查询最近点赞过的视频（省略 uid 时查当前登录账号）
    Likes { uid: Option<u64> },
    /// 查询最近投币过的视频（省略 uid 时查当前登录账号）
    Coins { uid: Option<u64> },
    /// 查询指定用户的直播状态与直播间信息
    Live {
        /// 用户 UID
        uid: u64,
    },
}

/// Returns `true` for the legacy Web UI admin actions handled by `crate::web_user_cli`.
pub fn is_web_admin_action(action: &UserSubcommand) -> bool {
    matches!(
        action,
        UserSubcommand::List | UserSubcommand::ResetPassword { .. }
    )
}

fn format_relation_page(title: &str, page: &RelationPage) -> String {
    if page.items.is_empty() {
        return format!("{title}（uid {}，第 {} 页）\n（暂无记录）", page.uid, page.page);
    }
    let mut lines = vec![format!(
        "{title}（uid {}，第 {} 页，共 {} 人）:",
        page.uid, page.page, page.total
    )];
    for (idx, u) in page.items.iter().enumerate() {
        let sign = if u.sign.trim().is_empty() {
            String::new()
        } else {
            format!(" — {}", u.sign.trim())
        };
        lines.push(format!(
            "{:>2}. {} (uid {}){sign}",
            idx + 1,
            u.uname,
            u.mid
        ));
    }
    lines.join("\n")
}

pub async fn execute_user_bili(
    client: &BiliApiClient,
    action: UserSubcommand,
) -> BiliApiResult<(Value, String)> {
    match action {
        UserSubcommand::List | UserSubcommand::ResetPassword { .. } => {
            Err(BiliApiError::InvalidInput(
                "Web 用户管理子命令（list / reset-password）应由 web_user_cli 处理".into(),
            ))
        }
        UserSubcommand::Me => {
            let p = get_my_profile(client).await?;
            let vip = if p.vip_status == 1 && !p.vip_label.is_empty() {
                p.vip_label.as_str()
            } else {
                "普通用户"
            };
            let text = format!(
                "{} (uid {}) | Lv{} | 硬币: {:.1} | 会员: {vip}\n关注: {} | 粉丝: {} | 动态: {}",
                p.uname,
                p.mid,
                p.level,
                p.coins,
                fmt_count(p.following),
                fmt_count(p.follower),
                fmt_count(p.dynamic_count)
            );
            Ok((serde_json::to_value(&p)?, text))
        }
        UserSubcommand::Get { uid } => {
            let p = get_user_profile(client, uid).await?;
            let mut lines = vec![
                format!("{} (uid {}) | Lv{} | {}", p.name, p.mid, p.level, p.space_url),
            ];
            if !p.official.title.is_empty() {
                lines.push(format!("认证: {}", p.official.title));
            }
            if !p.sign.trim().is_empty() {
                lines.push(format!("签名: {}", p.sign.trim()));
            }
            let mut stats = Vec::new();
            if let Some(f) = p.following {
                stats.push(format!("关注: {}", fmt_count(f)));
            }
            if let Some(f) = p.follower {
                stats.push(format!("粉丝: {}", fmt_count(f)));
            }
            if let Some(v) = p.archive_view {
                stats.push(format!("播放: {}", fmt_count(v)));
            }
            if let Some(l) = p.likes {
                stats.push(format!("获赞: {}", fmt_count(l)));
            }
            if !stats.is_empty() {
                lines.push(stats.join(" | "));
            }
            if let Some(ref lr) = p.live_room
                && lr.roomid > 0
            {
                let state = if lr.live_status == 1 { "直播中" } else { "未开播" };
                lines.push(format!("直播间 {}: [{state}] {} ({})", lr.roomid, lr.title, lr.url));
            }
            Ok((serde_json::to_value(&p)?, lines.join("\n")))
        }
        UserSubcommand::Videos {
            uid,
            order,
            keyword,
            page,
            page_size,
        } => {
            let res = get_user_videos(client, uid, &order, keyword.as_deref(), page, page_size).await?;
            let mut lines = vec![format!(
                "UP 主 uid {} 投稿（第 {} 页，共 {} 个，排序 {}）:",
                res.uid, res.page, res.total, res.order
            )];
            for (idx, v) in res.items.iter().enumerate() {
                lines.push(format!(
                    "{:>2}. {} {}\n    播放: {} | 评论: {} | 时长: {} | 发布: {}",
                    idx + 1,
                    v.bvid,
                    v.title,
                    fmt_count(v.play),
                    fmt_count(v.comment),
                    v.length,
                    fmt_timestamp(v.created)
                ));
            }
            Ok((serde_json::to_value(&res)?, lines.join("\n")))
        }
        UserSubcommand::Masterpieces { uid } => {
            let items = get_user_masterpieces(client, uid).await?;
            let data = json!({ "uid": uid, "items": items, "count": items.len() });
            let mut lines = vec![format!("UP 主 uid {} 代表作（{} 个）:", uid, items.len())];
            for (idx, v) in items.iter().enumerate() {
                lines.push(format!(
                    "{:>2}. {} {} | 播放: {} | 点赞: {} | {}",
                    idx + 1,
                    v.bvid,
                    v.title,
                    fmt_count(v.view),
                    fmt_count(v.like),
                    fmt_duration(v.duration)
                ));
            }
            Ok((data, lines.join("\n")))
        }
        UserSubcommand::Seasons {
            uid,
            page,
            page_size,
        } => {
            let res = get_user_seasons(client, uid, page, page_size).await?;
            let mut lines = vec![format!(
                "UP 主 uid {} 合集与系列（合集 {} / 系列 {}，总计 {}）:",
                res.uid,
                res.seasons.len(),
                res.series.len(),
                res.total
            )];
            for s in &res.seasons {
                lines.push(format!("  [合集 {}] {}（{} 个视频）", s.id, s.name, s.total));
            }
            for s in &res.series {
                lines.push(format!("  [系列 {}] {}（{} 个视频）", s.id, s.name, s.total));
            }
            Ok((serde_json::to_value(&res)?, lines.join("\n")))
        }
        UserSubcommand::Following {
            uid,
            page,
            page_size,
            order,
        } => {
            let res = get_followings(client, uid, page, page_size, order.as_deref()).await?;
            let text = format_relation_page("关注列表", &res);
            Ok((serde_json::to_value(&res)?, text))
        }
        UserSubcommand::Followers {
            uid,
            page,
            page_size,
        } => {
            let res = get_followers(client, uid, page, page_size).await?;
            let text = format_relation_page("粉丝列表", &res);
            Ok((serde_json::to_value(&res)?, text))
        }
        UserSubcommand::Mutuals { page, page_size } => {
            let res = get_mutuals(client, page, page_size).await?;
            let text = format_relation_page("互关好友", &res);
            Ok((serde_json::to_value(&res)?, text))
        }
        UserSubcommand::Likes { uid } => {
            let items = get_user_likes(client, uid).await?;
            let data = json!({ "uid": uid, "items": items, "count": items.len() });
            let mut lines = vec![format!("最近点赞视频（{} 条）:", items.len())];
            for (idx, v) in items.iter().enumerate() {
                lines.push(format!(
                    "{:>2}. {} {} | UP: {} | 播放: {}",
                    idx + 1,
                    v.bvid,
                    v.title,
                    v.owner_name,
                    fmt_count(v.view)
                ));
            }
            Ok((data, lines.join("\n")))
        }
        UserSubcommand::Coins { uid } => {
            let items = get_user_coins(client, uid).await?;
            let data = json!({ "uid": uid, "items": items, "count": items.len() });
            let mut lines = vec![format!("最近投币视频（{} 条）:", items.len())];
            for (idx, v) in items.iter().enumerate() {
                lines.push(format!(
                    "{:>2}. {} {} | UP: {} | 播放: {}",
                    idx + 1,
                    v.bvid,
                    v.title,
                    v.owner_name,
                    fmt_count(v.view)
                ));
            }
            Ok((data, lines.join("\n")))
        }
        UserSubcommand::Live { uid } => {
            let s = get_user_live(client, uid).await?;
            let state = if !s.has_room {
                "未开通直播间"
            } else if s.is_live {
                "直播中"
            } else {
                "未开播"
            };
            let mut lines = vec![format!("{} (uid {}) — {state}", s.uname, s.uid)];
            if let Some(room_id) = s.room_id {
                lines.push(format!("直播间 ID: {room_id}"));
            }
            if !s.title.is_empty() {
                lines.push(format!("标题: {}", s.title));
            }
            if let Some(ref url) = s.url {
                lines.push(format!("链接: {url}"));
            }
            if let Some(online) = s.online {
                lines.push(format!("在线人气: {}", fmt_count(online)));
            }
            if let Some(ref area) = s.area_name {
                lines.push(format!("分区: {area}"));
            }
            Ok((serde_json::to_value(&s)?, lines.join("\n")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestUserCli {
        #[command(flatten)]
        user: UserArgs,
    }

    #[test]
    fn preserves_legacy_web_user_commands_and_parses_bili_subcommands() {
        let list = TestUserCli::try_parse_from(["user", "list"]).unwrap();
        assert!(is_web_admin_action(&list.user.action));

        let reset = TestUserCli::try_parse_from(["user", "reset-password", "admin"]).unwrap();
        assert!(is_web_admin_action(&reset.user.action));
        assert!(matches!(
            reset.user.action,
            UserSubcommand::ResetPassword { ref username } if username == "admin"
        ));

        let me = TestUserCli::try_parse_from(["user", "me"]).unwrap();
        assert!(!is_web_admin_action(&me.user.action));

        let get = TestUserCli::try_parse_from(["user", "get", "12345"]).unwrap();
        assert!(matches!(get.user.action, UserSubcommand::Get { uid: 12345 }));

        let info_alias = TestUserCli::try_parse_from(["user", "info", "12345"]).unwrap();
        assert!(matches!(info_alias.user.action, UserSubcommand::Get { uid: 12345 }));

        assert!(
            TestUserCli::try_parse_from([
                "user", "videos", "12345", "--order", "click", "--keyword", "rust", "--page", "2"
            ])
            .is_ok()
        );
        assert!(TestUserCli::try_parse_from(["user", "masterpieces", "12345"]).is_ok());
        assert!(TestUserCli::try_parse_from(["user", "seasons", "12345"]).is_ok());
        assert!(TestUserCli::try_parse_from(["user", "following"]).is_ok());
        assert!(TestUserCli::try_parse_from(["user", "following", "12345"]).is_ok());
        assert!(TestUserCli::try_parse_from(["user", "followers"]).is_ok());
        assert!(TestUserCli::try_parse_from(["user", "mutuals"]).is_ok());
        assert!(TestUserCli::try_parse_from(["user", "likes"]).is_ok());
        assert!(TestUserCli::try_parse_from(["user", "coins", "12345"]).is_ok());
        assert!(TestUserCli::try_parse_from(["user", "live", "12345"]).is_ok());
    }
}
