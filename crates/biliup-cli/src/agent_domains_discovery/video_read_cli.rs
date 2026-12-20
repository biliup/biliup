//! `biliup video ...` CLI definitions & `(serde_json::Value, String)` handlers.

use super::{fmt_count, fmt_duration, fmt_timestamp};
use biliup::bilibili_api::video_info::{
    SubtitleFormat, extract_video_text, format_compact_timestamp, get_related_videos,
    get_video_chapters, get_video_detail, get_video_stats, get_video_subtitles, get_video_summary,
};
use biliup::bilibili_api::{BiliApiClient, BiliApiResult};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Args, Debug, Clone)]
pub struct VideoArgs {
    #[command(subcommand)]
    pub action: VideoSubcommand,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleFormatArg {
    Srt,
    Vtt,
    Json,
    Txt,
}

impl From<SubtitleFormatArg> for SubtitleFormat {
    fn from(value: SubtitleFormatArg) -> Self {
        match value {
            SubtitleFormatArg::Srt => Self::Srt,
            SubtitleFormatArg::Vtt => Self::Vtt,
            SubtitleFormatArg::Json => Self::Json,
            SubtitleFormatArg::Txt => Self::Txt,
        }
    }
}

#[derive(Subcommand, Debug, Clone)]
pub enum VideoSubcommand {
    /// 获取视频完整详情（标题、简介、封面、标签、分 P、合集、联合投稿）
    Get {
        /// BV 号、av 号、bilibili.com/video/ 链接或 b23.tv 短链
        target: String,
    },
    /// 查询视频互动统计与实时在线人数
    Stats {
        /// BV 号、av 号、视频链接或 b23.tv 短链
        target: String,
    },
    /// 列出或下载转换视频字幕（SRT / VTT / JSON / TXT）
    Subtitle {
        /// BV 号、av 号、视频链接或 b23.tv 短链
        target: String,
        /// 指定字幕语言代码（如 zh-CN / ai-zh / en-US）
        #[arg(long)]
        lang: Option<String>,
        /// 分 P 序号（从 1 开始）
        #[arg(long)]
        page: Option<usize>,
        /// 输出格式
        #[arg(long, value_enum, default_value_t = SubtitleFormatArg::Srt)]
        format: SubtitleFormatArg,
        /// 仅列出可用字幕轨
        #[arg(long)]
        list: bool,
        /// 将转换后的字幕写入指定文件
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// 面向 AI 总结的一键文稿提取（无字幕时回退到简介+标签+章节）
    Text {
        /// BV 号、av 号、视频链接或 b23.tv 短链
        target: String,
        /// 分 P 序号（从 1 开始）
        #[arg(long)]
        page: Option<usize>,
        /// 在每行逐字稿前附带时间戳
        #[arg(long)]
        timestamps: bool,
    },
    /// 获取视频章节时间点（view_points）
    Chapters {
        /// BV 号、av 号、视频链接或 b23.tv 短链
        target: String,
        /// 分 P 序号（从 1 开始）
        #[arg(long)]
        page: Option<usize>,
    },
    /// 获取 B 站官方 AI 视频总结与大纲
    Summary {
        /// BV 号、av 号、视频链接或 b23.tv 短链
        target: String,
        /// 分 P 序号（从 1 开始）
        #[arg(long)]
        page: Option<usize>,
    },
    /// 获取关联推荐视频
    Related {
        /// BV 号、av 号、视频链接或 b23.tv 短链
        target: String,
        /// 返回条数
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
}

pub async fn execute_video(
    client: &BiliApiClient,
    args: VideoArgs,
) -> BiliApiResult<(Value, String)> {
    match args.action {
        VideoSubcommand::Get { target } => {
            let d = get_video_detail(client, &target).await?;
            let data = serde_json::to_value(&d)?;
            let mut lines = vec![
                format!("{} (av{}) — {}", d.bvid, d.aid, d.title),
                format!(
                    "UP: {} (uid {}) | 分区: {} | 时长: {} | 发布: {}",
                    d.owner.name,
                    d.owner.mid,
                    d.tname,
                    fmt_duration(d.duration),
                    fmt_timestamp(d.pubdate)
                ),
                format!(
                    "播放: {} | 弹幕: {} | 点赞: {} | 投币: {} | 收藏: {} | 分享: {} | 评论: {}",
                    fmt_count(d.stat.view),
                    fmt_count(d.stat.danmaku),
                    fmt_count(d.stat.like),
                    fmt_count(d.stat.coin),
                    fmt_count(d.stat.favorite),
                    fmt_count(d.stat.share),
                    fmt_count(d.stat.reply)
                ),
                format!("链接: {}", d.webpage_url),
            ];
            if !d.tags.is_empty() {
                let tag_names: Vec<&str> = d.tags.iter().map(|t| t.tag_name.as_str()).collect();
                lines.push(format!("标签: {}", tag_names.join(", ")));
            }
            if let Some(ref season) = d.ugc_season {
                lines.push(format!("合集: {} (id {}, {} 集)", season.title, season.id, season.ep_count));
            }
            if !d.staff.is_empty() {
                let staff_str: Vec<String> = d
                    .staff
                    .iter()
                    .map(|s| format!("{}({})", s.name, s.title))
                    .collect();
                lines.push(format!("联合投稿: {}", staff_str.join(" / ")));
            }
            if d.pages.len() > 1 {
                lines.push(format!("分 P（共 {} P）:", d.pages.len()));
                for p in &d.pages {
                    lines.push(format!("  P{}: {} ({})", p.page, p.part, fmt_duration(p.duration)));
                }
            }
            if !d.desc.trim().is_empty() {
                lines.push(format!("简介:\n{}", d.desc.trim()));
            }
            Ok((data, lines.join("\n")))
        }
        VideoSubcommand::Stats { target } => {
            let s = get_video_stats(client, &target).await?;
            let data = serde_json::to_value(&s)?;
            let online = s
                .online_total
                .as_deref()
                .map(|t| format!(" | 实时在看: {t}"))
                .unwrap_or_default();
            let text = format!(
                "{} — {}\n播放: {} | 点赞: {} | 投币: {} | 收藏: {} | 分享: {} | 评论: {} | 弹幕: {} | 互动率: {:.2}%{online}",
                s.bvid,
                s.title,
                fmt_count(s.stat.view),
                fmt_count(s.stat.like),
                fmt_count(s.stat.coin),
                fmt_count(s.stat.favorite),
                fmt_count(s.stat.share),
                fmt_count(s.stat.reply),
                fmt_count(s.stat.danmaku),
                s.engagement_rate
            );
            Ok((data, text))
        }
        VideoSubcommand::Subtitle {
            target,
            lang,
            page,
            format,
            list,
            output,
        } => {
            let fmt = SubtitleFormat::from(format);
            let res = get_video_subtitles(client, &target, page, lang.as_deref(), fmt, list).await?;
            let mut data = serde_json::to_value(&res)?;
            if list || res.content.is_none() {
                if res.tracks.is_empty() {
                    return Ok((data, format!("{} P{} 没有可用字幕轨。", res.bvid, res.page)));
                }
                let mut lines = vec![format!(
                    "{} P{} 可用字幕轨（{} 条）:",
                    res.bvid,
                    res.page,
                    res.tracks.len()
                )];
                for t in &res.tracks {
                    lines.push(format!("  - {} ({})", t.lan, t.lan_doc));
                }
                return Ok((data, lines.join("\n")));
            }
            let content = res.content.as_deref().unwrap_or("");
            if let Some(ref out_path) = output {
                if let Some(parent) = out_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(out_path, content)?;
                if let Some(obj) = data.as_object_mut() {
                    obj.insert(
                        "output_path".into(),
                        Value::String(out_path.to_string_lossy().into_owned()),
                    );
                    obj.insert("bytes_written".into(), json!(content.len()));
                }
                let track_lan = res
                    .selected_track
                    .as_ref()
                    .map(|t| t.lan.as_str())
                    .unwrap_or("default");
                return Ok((
                    data,
                    format!(
                        "已导出 {} P{} 字幕 [{}]（{} 行）到 {}",
                        res.bvid,
                        res.page,
                        track_lan,
                        res.line_count,
                        out_path.display()
                    ),
                ));
            }
            Ok((data, content.to_string()))
        }
        VideoSubcommand::Text {
            target,
            page,
            timestamps,
        } => {
            let report = extract_video_text(client, &target, page, timestamps).await?;
            let data = serde_json::to_value(&report)?;
            let header = if report.transcript_available {
                format!(
                    "{} P{} 《{}》[来源: 字幕/{}]",
                    report.bvid,
                    report.page,
                    report.title,
                    report.language.as_deref().unwrap_or("unknown")
                )
            } else {
                format!(
                    "{} P{} 《{}》[无可用字幕，已回退至简介/标签/章节]",
                    report.bvid, report.page, report.title
                )
            };
            Ok((data, format!("{header}\n\n{}", report.text)))
        }
        VideoSubcommand::Chapters { target, page } => {
            let report = get_video_chapters(client, &target, page).await?;
            let data = serde_json::to_value(&report)?;
            if report.chapters.is_empty() {
                return Ok((data, format!("{} P{} 暂无章节时间点。", report.bvid, report.page)));
            }
            let mut lines = vec![format!(
                "{} P{} 《{}》章节（{} 个）:",
                report.bvid,
                report.page,
                report.title,
                report.chapters.len()
            )];
            for c in &report.chapters {
                lines.push(format!(
                    "  [{} - {}] {}",
                    format_compact_timestamp(c.from as f64),
                    format_compact_timestamp(c.to as f64),
                    c.content
                ));
            }
            Ok((data, lines.join("\n")))
        }
        VideoSubcommand::Summary { target, page } => {
            let report = get_video_summary(client, &target, page).await?;
            let data = serde_json::to_value(&report)?;
            if !report.available {
                let msg = report
                    .status_message
                    .as_deref()
                    .unwrap_or("暂无 AI 总结");
                return Ok((data, format!("{} P{}：{msg}", report.bvid, report.page)));
            }
            let mut lines = vec![
                format!("{} P{} 《{}》AI 总结:", report.bvid, report.page, report.title),
                report.summary.clone(),
            ];
            for section in &report.outline {
                lines.push(format!(
                    "\n[{}] {}",
                    format_compact_timestamp(section.timestamp as f64),
                    section.title
                ));
                for part in &section.part_outline {
                    lines.push(format!(
                        "  - [{}] {}",
                        format_compact_timestamp(part.timestamp as f64),
                        part.content
                    ));
                }
            }
            Ok((data, lines.join("\n")))
        }
        VideoSubcommand::Related { target, limit } => {
            let items = get_related_videos(client, &target, limit).await?;
            let data = json!({ "target": target, "items": items, "count": items.len() });
            let mut lines = vec![format!("关联推荐（{} 条）", items.len())];
            for (idx, it) in items.iter().enumerate() {
                lines.push(format!(
                    "{:>2}. {} {}\n    UP: {} | 播放: {} | 时长: {} | {}",
                    idx + 1,
                    it.bvid,
                    it.title,
                    it.owner_name,
                    fmt_count(it.stat.view),
                    fmt_duration(it.duration),
                    it.webpage_url
                ));
            }
            Ok((data, lines.join("\n")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestVideoCli {
        #[command(flatten)]
        video: VideoArgs,
    }

    #[test]
    fn parses_all_video_read_subcommands() {
        assert!(TestVideoCli::try_parse_from(["video", "get", "BV1xx411c7mD"]).is_ok());
        assert!(TestVideoCli::try_parse_from(["video", "stats", "av170001"]).is_ok());
        let sub = TestVideoCli::try_parse_from([
            "video",
            "subtitle",
            "BV1xx411c7mD",
            "--lang",
            "zh-CN",
            "--page",
            "2",
            "--format",
            "vtt",
            "--output",
            "out.vtt",
        ])
        .unwrap();
        assert!(matches!(
            sub.video.action,
            VideoSubcommand::Subtitle {
                format: SubtitleFormatArg::Vtt,
                page: Some(2),
                ..
            }
        ));
        assert!(TestVideoCli::try_parse_from(["video", "text", "BV1xx411c7mD", "--timestamps"]).is_ok());
        assert!(TestVideoCli::try_parse_from(["video", "chapters", "BV1xx411c7mD"]).is_ok());
        assert!(TestVideoCli::try_parse_from(["video", "summary", "BV1xx411c7mD"]).is_ok());
        assert!(TestVideoCli::try_parse_from(["video", "related", "BV1xx411c7mD", "--limit", "5"]).is_ok());
    }
}
