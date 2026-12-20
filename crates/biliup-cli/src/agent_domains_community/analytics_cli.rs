//! `biliup analytics …`：创作者数据概览、单稿件深度分析、多稿件对比、快照趋势与导出。

use super::{
    community_config_dir, load_bili_readonly, load_bili_readonly_or_guest, parse_vid, to_app_err,
    write_output,
};
use crate::server::errors::{AppError, AppResult};
use biliup::bilibili_api::analytics::{
    AnalyticsApi, diff_snapshots, export_analytics_csv, list_snapshots, save_snapshot,
};
use clap::{Args, Subcommand, ValueEnum};
use error_stack::Report;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(Args, Debug, Clone)]
pub struct AnalyticsArgs {
    #[command(subcommand)]
    pub action: AnalyticsAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum AnalyticsAction {
    /// 聚合创作者核心指标（优先创作中心，不可用时优雅回退空间统计 + 稿件汇总）
    Overview {
        /// 统计窗口天数（默认 30，支持 7/30/90 等）
        #[arg(long, default_value_t = 30)]
        days: u32,
    },
    /// 单稿件深度互动指标与分 P 信息
    Video {
        vid: String,
    },
    /// 多稿件横向对比分析
    Compare {
        #[arg(required = true, num_args = 2..)]
        vids: Vec<String>,
    },
    /// 本地指标快照保存、列表与跨期趋势对比
    Snapshot {
        #[command(subcommand)]
        action: SnapshotAction,
    },
    /// 生成周报 / 月报
    Report {
        #[arg(long, value_enum, default_value_t = ReportPeriod::Weekly)]
        period: ReportPeriod,
        #[arg(long)]
        days: Option<u32>,
    },
    /// 导出近期稿件指标为 JSON / CSV（RFC 4180 转义）
    Export {
        #[arg(long, default_value_t = 30)]
        days: u32,
        #[arg(long, value_enum, default_value_t = AnalyticsExportFormat::Csv)]
        format: AnalyticsExportFormat,
        #[arg(long)]
        output: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum SnapshotAction {
    /// 保存当前数据快照到本地
    Save {
        #[arg(long, default_value_t = 30)]
        days: u32,
    },
    /// 列出已保存快照
    List,
    /// 计算两个快照之间的粉丝与播放增量趋势
    Diff {
        /// 较早快照 ID（默认倒数第二个）
        #[arg(long)]
        from: Option<String>,
        /// 较新快照 ID（默认最新一个）
        #[arg(long)]
        to: Option<String>,
    },
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportPeriod {
    Weekly,
    Monthly,
}

impl ReportPeriod {
    fn as_str(self) -> &'static str {
        match self {
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
        }
    }

    fn default_days(self) -> u32 {
        match self {
            Self::Weekly => 7,
            Self::Monthly => 30,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnalyticsExportFormat {
    Json,
    Csv,
}

impl AnalyticsExportFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Csv => "csv",
        }
    }
}

pub fn snapshots_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("analytics").join("snapshots")
}

pub async fn run(
    args: AnalyticsArgs,
    user_cookie: PathBuf,
    proxy: Option<&str>,
) -> AppResult<(Value, String)> {
    let config_dir = community_config_dir();
    run_with_config_dir(args, user_cookie, proxy, &config_dir).await
}

pub async fn run_with_config_dir(
    args: AnalyticsArgs,
    user_cookie: PathBuf,
    proxy: Option<&str>,
    config_dir: &Path,
) -> AppResult<(Value, String)> {
    match &args.action {
        AnalyticsAction::Snapshot {
            action: SnapshotAction::List | SnapshotAction::Diff { .. },
        } => execute_local(&args, config_dir),
        AnalyticsAction::Video { .. } | AnalyticsAction::Compare { .. } => {
            let bili = load_bili_readonly_or_guest(user_cookie, proxy)?;
            execute(&AnalyticsApi::new(&bili), args, config_dir).await
        }
        _ => {
            let bili = load_bili_readonly(user_cookie, proxy)?;
            execute(&AnalyticsApi::new(&bili), args, config_dir).await
        }
    }
}

pub fn execute_local(args: &AnalyticsArgs, config_dir: &Path) -> AppResult<(Value, String)> {
    let dir = snapshots_dir(config_dir);
    let AnalyticsAction::Snapshot { action } = &args.action else {
        return Err(Report::new(AppError::Custom("expected snapshot action".into())));
    };
    match action {
        SnapshotAction::List => {
            let snaps = list_snapshots(&dir).map_err(to_app_err)?;
            let text = if snaps.is_empty() {
                "暂无分析快照".to_string()
            } else {
                let mut lines = vec![format!("分析快照（{} 个）：", snaps.len())];
                for s in &snaps {
                    lines.push(format!(
                        "  {} | ts={} | 粉丝={} | 播放={} | 稿件={}",
                        s.id, s.captured_at, s.overview.follower, s.overview.total_view, s.overview.archive_count
                    ));
                }
                lines.join("\n")
            };
            Ok((json!({ "count": snaps.len(), "snapshots": snaps }), text))
        }
        SnapshotAction::Diff { from, to } => {
            let snaps = list_snapshots(&dir).map_err(to_app_err)?;
            if snaps.len() < 2 {
                return Err(Report::new(AppError::Custom(
                    "至少需要 2 个快照才能执行趋势对比".into(),
                )));
            }
            let newer = match to {
                Some(id) => snaps.iter().find(|s| &s.id == id).ok_or_else(|| {
                    Report::new(AppError::Custom(format!("未找到目标快照 {id}")))
                })?,
                None => snaps.last().expect("len >= 2"),
            };
            let older = match from {
                Some(id) => snaps.iter().find(|s| &s.id == id).ok_or_else(|| {
                    Report::new(AppError::Custom(format!("未找到基线快照 {id}")))
                })?,
                None => &snaps[snaps.len() - 2],
            };
            let diff = diff_snapshots(older, newer);
            let text = format!(
                "快照趋势 {} -> {}（{:.1} 小时）：粉丝 {:+} | 播放 {:+} | 点赞 {:+} | 投币 {:+} | 收藏 {:+}",
                diff.from_id,
                diff.to_id,
                diff.elapsed_hours,
                diff.follower_delta,
                diff.view_delta,
                diff.like_delta,
                diff.coin_delta,
                diff.favorite_delta
            );
            Ok((serde_json::to_value(diff).unwrap_or(Value::Null), text))
        }
        SnapshotAction::Save { .. } => Err(Report::new(AppError::Custom(
            "snapshot save requires API client".into(),
        ))),
    }
}

pub async fn execute(
    api: &AnalyticsApi<'_>,
    args: AnalyticsArgs,
    config_dir: &Path,
) -> AppResult<(Value, String)> {
    let dir = snapshots_dir(config_dir);
    match args.action {
        AnalyticsAction::Overview { days } => {
            let ov = api.overview(days).await.map_err(to_app_err)?;
            let text = format!(
                "创作者概览（source={}，近 {} 天）：粉丝 {} | 播放 {} | 点赞 {} | 投币 {} | 收藏 {} | 评论 {} | 分享 {} | 稿件 {}",
                ov.source,
                ov.days,
                ov.follower,
                ov.total_view,
                ov.total_like,
                ov.total_coin,
                ov.total_favorite,
                ov.total_reply,
                ov.total_share,
                ov.archive_count
            );
            Ok((serde_json::to_value(ov).unwrap_or(Value::Null), text))
        }
        AnalyticsAction::Video { vid } => {
            let parsed = parse_vid(&vid)?;
            let v = api.video(&parsed).await.map_err(to_app_err)?;
            let text = format!(
                "{}「{}」：播放 {} | 互动率 {:.2}% | 赞率 {:.2}% | 投币率 {:.2}% | 收藏率 {:.2}% | {}P",
                v.bvid,
                v.title,
                v.view,
                v.engagement_rate * 100.0,
                v.like_rate * 100.0,
                v.coin_rate * 100.0,
                v.favorite_rate * 100.0,
                v.pages.len()
            );
            Ok((serde_json::to_value(v).unwrap_or(Value::Null), text))
        }
        AnalyticsAction::Compare { vids } => {
            let parsed: Vec<_> = vids.iter().map(|v| parse_vid(v)).collect::<AppResult<_>>()?;
            let cmp = api.compare(&parsed).await.map_err(to_app_err)?;
            let mut lines = vec![format!(
                "稿件横向对比（{} 个，均播 {:.1}，均互动率 {:.2}%）：",
                cmp.videos.len(),
                cmp.avg_view,
                cmp.avg_engagement_rate * 100.0
            )];
            for v in &cmp.videos {
                lines.push(format!(
                    "  {}  播放 {:>8}  赞 {:>6}  币 {:>5}  藏 {:>5}  互动率 {:.2}%  {}",
                    v.bvid,
                    v.view,
                    v.like,
                    v.coin,
                    v.favorite,
                    v.engagement_rate * 100.0,
                    v.title
                ));
            }
            Ok((serde_json::to_value(cmp).unwrap_or(Value::Null), lines.join("\n")))
        }
        AnalyticsAction::Snapshot {
            action: SnapshotAction::Save { days },
        } => {
            let ov = api.overview(days).await.map_err(to_app_err)?;
            let (path, snap) = save_snapshot(&dir, ov).map_err(to_app_err)?;
            let text = format!("已保存快照 {} 至 {}", snap.id, path.display());
            Ok((
                json!({ "path": path.display().to_string(), "snapshot": snap }),
                text,
            ))
        }
        AnalyticsAction::Snapshot { .. } => execute_local(&args, config_dir),
        AnalyticsAction::Report { period, days } => {
            let win = days.unwrap_or_else(|| period.default_days());
            let rep = api
                .report(period.as_str(), win, Some(&dir))
                .await
                .map_err(to_app_err)?;
            let mut text = format!(
                "{} 运营报告（近 {} 天）：粉丝 {} | 播放 {} | 稿件 {}",
                rep.period, rep.days, rep.overview.follower, rep.overview.total_view, rep.overview.archive_count
            );
            if let Some(ref tr) = rep.trend {
                text.push_str(&format!(
                    "\n较上次快照：粉丝 {:+} | 播放 {:+}",
                    tr.follower_delta, tr.view_delta
                ));
            }
            Ok((serde_json::to_value(rep).unwrap_or(Value::Null), text))
        }
        AnalyticsAction::Export {
            days,
            format,
            output,
        } => {
            let ov = api.overview(days).await.map_err(to_app_err)?;
            let content = match format {
                AnalyticsExportFormat::Json => serde_json::to_string_pretty(&ov.recent_videos)
                    .map_err(|e| Report::new(AppError::Custom(e.to_string())))?,
                AnalyticsExportFormat::Csv => export_analytics_csv(&ov.recent_videos),
            };
            if let Some(ref path) = output {
                write_output(path, &content)?;
                Ok((
                    json!({ "count": ov.recent_videos.len(), "format": format.as_str(), "output": path.display().to_string() }),
                    format!("已导出 {} 条稿件指标至 {}", ov.recent_videos.len(), path.display()),
                ))
            } else {
                Ok((
                    json!({ "count": ov.recent_videos.len(), "format": format.as_str(), "content": content }),
                    content,
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::comment_cli::{CommentAction, CommentArgs, DraftAction};
    use super::super::danmaku_cli::{DanmakuAction, DanmakuArgs, convert_xml_to_ass_string, run_local_density};
    use super::super::dynamic_cli::{DynamicAction, DynamicArgs};
    use super::super::favorite_cli::{FavoriteAction, FavoriteArgs};
    use super::super::history_cli::{HistoryAction, HistoryArgs};
    use super::super::message_cli::{MessageAction, MessageArgs};
    use super::super::watchlater_cli::{WatchlaterAction, WatchlaterArgs};
    use super::*;
    use clap::Parser;

    #[derive(Parser, Debug)]
    struct TestCli {
        #[command(subcommand)]
        cmd: TestCmd,
    }

    #[derive(Subcommand, Debug)]
    enum TestCmd {
        History(HistoryArgs),
        Watchlater(WatchlaterArgs),
        Favorite(FavoriteArgs),
        Comment(CommentArgs),
        Danmaku(DanmakuArgs),
        Dynamic(DynamicArgs),
        Message(MessageArgs),
        Analytics(AnalyticsArgs),
    }

    #[test]
    fn parses_all_community_clap_subcommands() {
        let c = TestCli::try_parse_from(["biliup", "history", "video", "--days", "7", "--keyword", "rust"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::History(HistoryArgs { action: HistoryAction::Video(_) })));
        let c = TestCli::try_parse_from(["biliup", "history", "sync-index", "--days", "14"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::History(HistoryArgs { action: HistoryAction::SyncIndex { days: 14, .. } })));
        let c = TestCli::try_parse_from(["biliup", "history", "search-local", "tokio"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::History(HistoryArgs { action: HistoryAction::SearchLocal { .. } })));

        let c = TestCli::try_parse_from(["biliup", "watchlater", "clear-viewed"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::Watchlater(WatchlaterArgs { action: WatchlaterAction::ClearViewed })));
        let c = TestCli::try_parse_from(["biliup", "favorite", "move", "1", "2", "BV1a", "BV1b"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::Favorite(FavoriteArgs { action: FavoriteAction::Move { src_media_id: 1, tar_media_id: 2, .. } })));

        let c = TestCli::try_parse_from(["biliup", "comment", "top", "BV1a", "99", "--unpin"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::Comment(CommentArgs { action: CommentAction::Top { unpin: true, .. } })));
        let c = TestCli::try_parse_from(["biliup", "comment", "draft", "create", "BV1a", "thanks", "--rpid", "7"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::Comment(CommentArgs { action: CommentAction::Draft { action: DraftAction::Create { rpid: Some(7), .. } } })));

        let c = TestCli::try_parse_from(["biliup", "danmaku", "export", "BV1a", "--format", "ass"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::Danmaku(DanmakuArgs { action: DanmakuAction::Export { .. } })));
        let c = TestCli::try_parse_from(["biliup", "danmaku", "density", "--local-xml", "live.xml", "--bucket-secs", "15"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::Danmaku(DanmakuArgs { action: DanmakuAction::Density { bucket_secs: 15, local_xml: Some(_), .. } })));

        let c = TestCli::try_parse_from(["biliup", "dynamic", "feed", "--type", "draw"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::Dynamic(DynamicArgs { action: DynamicAction::Feed { .. } })));
        let c = TestCli::try_parse_from(["biliup", "dynamic", "post", "hi", "--images", "a.png", "b.jpg"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::Dynamic(DynamicArgs { action: DynamicAction::Post { .. } })));

        let c = TestCli::try_parse_from(["biliup", "message", "send", "123", "hello"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::Message(MessageArgs { action: MessageAction::Send { talker_id: 123, .. } })));
        let c = TestCli::try_parse_from(["biliup", "message", "ack", "123", "--ack-seqno", "55"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::Message(MessageArgs { action: MessageAction::Ack { talker_id: 123, ack_seqno: 55 } })));

        let c = TestCli::try_parse_from(["biliup", "analytics", "compare", "BV1a", "BV1b"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::Analytics(AnalyticsArgs { action: AnalyticsAction::Compare { .. } })));
        let c = TestCli::try_parse_from(["biliup", "analytics", "snapshot", "diff"]).unwrap();
        assert!(matches!(c.cmd, TestCmd::Analytics(AnalyticsArgs { action: AnalyticsAction::Snapshot { action: SnapshotAction::Diff { .. } } })));
    }

    #[test]
    fn danmaku_factory_converts_xml_to_valid_ass_and_local_density() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?><i>
<d p="1.500,1,25,16777215,1700000001,0,u1,1">第一条弹幕</d>
<d p="31.000,5,25,16711680,1700000031,0,u2,2">高能时刻</d>
<d p="32.000,1,25,16777215,1700000032,0,u3,3">高能时刻</d>
<d p="33.000,4,25,65280,1700000033,0,u4,4">太强了</d>
</i>"#;
        let (ass, stats) = convert_xml_to_ass_string(xml).unwrap();
        assert_eq!(stats.danmaku_count, 4);
        assert!(ass.contains("[Script Info]"));
        assert!(ass.contains("[Events]"));
        assert!(ass.contains("Dialogue:"));
        assert!(ass.contains("第一条弹幕"));
        assert!(ass.contains("高能时刻"));

        let dir = tempfile::tempdir().unwrap();
        let xml_path = dir.path().join("recorded.xml");
        std::fs::write(&xml_path, xml).unwrap();
        let (data, text) = run_local_density(&xml_path, 30, 5).unwrap();
        assert_eq!(data["total_danmaku"], 4);
        assert_eq!(data["peaks"][0]["start_secs"], 30);
        assert_eq!(data["peaks"][0]["count"], 3);
        assert!(text.contains("高能时刻(2)"));
    }

    #[test]
    fn local_history_and_comment_drafts_and_snapshot_cli_handlers() {
        let dir = tempfile::tempdir().unwrap();
        let (created_val, created_txt) = super::super::comment_cli::execute_draft_local(
            &CommentArgs {
                action: CommentAction::Draft {
                    action: DraftAction::Create {
                        vid: "BV1demo".into(),
                        message: "感谢关注".into(),
                        rpid: Some(42),
                        target_user: Some("alice".into()),
                    },
                },
            },
            dir.path(),
        )
        .unwrap();
        let draft_id = created_val["id"].as_str().unwrap().to_string();
        assert!(created_txt.contains(&draft_id));

        let (list_val, _) = super::super::comment_cli::execute_draft_local(
            &CommentArgs {
                action: CommentAction::Draft {
                    action: DraftAction::List,
                },
            },
            dir.path(),
        )
        .unwrap();
        assert_eq!(list_val["count"], 1);

        let (hist_val, _) = super::super::history_cli::execute_local(
            &HistoryArgs {
                action: HistoryAction::SearchLocal {
                    query: "missing".into(),
                    limit: 10,
                },
            },
            dir.path(),
        )
        .unwrap();
        assert_eq!(hist_val["count"], 0);

        let (snap_val, snap_txt) = execute_local(
            &AnalyticsArgs {
                action: AnalyticsAction::Snapshot {
                    action: SnapshotAction::List,
                },
            },
            dir.path(),
        )
        .unwrap();
        assert_eq!(snap_val["count"], 0);
        assert!(snap_txt.contains("暂无分析快照"));
    }

    #[test]
    fn rejects_invalid_clap_combinations() {
        assert!(TestCli::try_parse_from(["biliup", "danmaku", "density"]).is_err());
        assert!(TestCli::try_parse_from(["biliup", "danmaku", "export", "BV1a", "--format", "mp4"]).is_err());
        assert!(TestCli::try_parse_from(["biliup", "analytics", "compare", "BV1a"]).is_err());
        assert!(TestCli::try_parse_from(["biliup", "favorite", "move", "1", "2"]).is_err());
        assert!(TestCli::try_parse_from(["biliup", "history", "export", "--format", "xml"]).is_err());
    }

    #[tokio::test]
    async fn run_with_config_dir_and_readonly_or_guest_cookie_helpers() {
        let dir = tempfile::tempdir().unwrap();
        let missing_cookie = dir.path().join("missing_cookies.json");

        // Private read must fail with [AUTH_REQUIRED] when cookie file is absent.
        let err = super::super::load_bili_readonly(missing_cookie.clone(), None).unwrap_err();
        assert!(err.to_string().contains("[AUTH_REQUIRED]"), "{err}");

        // Public read helper must succeed in guest mode when cookie file is absent.
        assert!(super::super::load_bili_readonly_or_guest(missing_cookie.clone(), None).is_ok());

        // run_with_config_dir isolates drafts/snapshots/history index to the passed config_dir.
        let (created, _) = super::super::comment_cli::run_with_config_dir(
            CommentArgs {
                action: CommentAction::Draft {
                    action: DraftAction::Create {
                        vid: "BV1cfg".into(),
                        message: "hello".into(),
                        rpid: None,
                        target_user: None,
                    },
                },
            },
            missing_cookie.clone(),
            None,
            biliup::bilibili_api::WriteGate::unconfirmed(),
            dir.path(),
        )
        .await
        .unwrap();
        assert!(dir.path().join("comment_drafts.json").is_file());
        assert_eq!(created["vid"], "BV1cfg");

        let (hist, _) = super::super::history_cli::run_with_config_dir(
            HistoryArgs {
                action: HistoryAction::SearchLocal {
                    query: "none".into(),
                    limit: 5,
                },
            },
            missing_cookie.clone(),
            None,
            biliup::bilibili_api::WriteGate::unconfirmed(),
            dir.path(),
        )
        .await
        .unwrap();
        assert!(
            hist["path"]
                .as_str()
                .unwrap()
                .starts_with(dir.path().to_str().unwrap())
        );

        let (snaps, _) = run_with_config_dir(
            AnalyticsArgs {
                action: AnalyticsAction::Snapshot {
                    action: SnapshotAction::List,
                },
            },
            missing_cookie,
            None,
            dir.path(),
        )
        .await
        .unwrap();
        assert_eq!(snaps["count"], 0);
    }
}
