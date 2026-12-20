//! `biliup search ...` and `biliup trending ...` CLI definitions & handlers.

use super::{fmt_count, fmt_duration};
use biliup::bilibili_api::search::{
    SearchQuery, SearchResult, SearchType, TrendingVideo, normalize_duration_filter,
    parse_date_to_timestamp, resolve_category_tid, search, search_hot, search_similar,
    search_suggest, trending_hot, trending_precious, trending_rank, trending_weekly,
};
use biliup::bilibili_api::{BiliApiClient, BiliApiResult};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

#[derive(Args, Debug, Clone)]
pub struct SearchArgs {
    #[command(subcommand)]
    pub action: SearchSubcommand,
}

#[derive(Args, Debug, Clone)]
pub struct SearchFilterArgs {
    /// 搜索关键词
    pub keyword: String,

    /// 排序方式（如 totalrank / plays / click / pubdate / dm / stow / fans / lv）
    #[arg(long)]
    pub order: Option<String>,

    /// 仅搜索最近 N 天内发布的内容
    #[arg(long)]
    pub days: Option<u32>,

    /// 发布时间起始（YYYY-MM-DD、RFC3339 或 Unix 秒时间戳）
    #[arg(long = "from")]
    pub from_date: Option<String>,

    /// 发布时间结束（YYYY-MM-DD、RFC3339 或 Unix 秒时间戳）
    #[arg(long = "to")]
    pub to_date: Option<String>,

    /// 时长筛选（all/0, <10/1, 10-30/2, 30-60/3, >60/4）
    #[arg(long)]
    pub duration: Option<String>,

    /// 分区名称或 TID（如 technology/科技, knowledge/知识, game/游戏, 188）
    #[arg(long, alias = "tid")]
    pub category: Option<String>,

    /// 页码（从 1 开始）
    #[arg(long, default_value_t = 1)]
    pub page: u32,

    /// 每页条数
    #[arg(long, default_value_t = 20)]
    pub page_size: u32,
}

#[derive(Subcommand, Debug, Clone)]
pub enum SearchSubcommand {
    /// 搜索视频
    Video(SearchFilterArgs),
    /// 搜索 UP 主 / 用户
    User(SearchFilterArgs),
    /// 搜索直播间与主播
    Live(SearchFilterArgs),
    /// 搜索专栏文章
    Article(SearchFilterArgs),
    /// 搜索动态 / 话题
    Dynamic(SearchFilterArgs),
    /// 搜索番剧
    Bangumi(SearchFilterArgs),
    /// 搜索影视
    Media(SearchFilterArgs),
    /// 综合搜索全部类型
    All(SearchFilterArgs),
    /// 获取当前热搜词榜单
    Hot {
        /// 返回条数
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// 获取搜索联想词
    Suggest {
        /// 输入前缀
        term: String,
    },
    /// 查找与指定视频相似的内容（按标题/标签相似度排序）
    Similar {
        /// BV 号、av 号、视频链接或 b23.tv 短链
        target: String,
        /// 返回条数
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
}

#[derive(Args, Debug, Clone)]
pub struct TrendingArgs {
    #[command(subcommand)]
    pub action: TrendingSubcommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum TrendingSubcommand {
    /// 综合热门视频
    Hot {
        #[arg(long, default_value_t = 1)]
        page: u32,
        #[arg(long, default_value_t = 20)]
        page_size: u32,
    },
    /// 分区排行榜（支持英文/中文分区别名或 TID）
    Rank {
        /// 分区名或 TID（默认 all/0）
        #[arg(long, alias = "tid")]
        category: Option<String>,
        /// 榜单类型：all / origin / rookie
        #[arg(long = "type", default_value = "all")]
        rank_type: String,
    },
    /// 每周必看（不传 --number 时获取最新一期）
    Weekly {
        #[arg(long)]
        number: Option<u32>,
    },
    /// 入站必刷
    Precious {
        #[arg(long, default_value_t = 1)]
        page: u32,
        #[arg(long, default_value_t = 20)]
        page_size: u32,
    },
}

fn build_search_query(search_type: SearchType, f: &SearchFilterArgs) -> BiliApiResult<SearchQuery> {
    let duration = f
        .duration
        .as_deref()
        .map(normalize_duration_filter)
        .transpose()?;
    let tid = f
        .category
        .as_deref()
        .map(resolve_category_tid)
        .transpose()?;
    let pubtime_begin_s = f
        .from_date
        .as_deref()
        .map(|s| parse_date_to_timestamp(s, false))
        .transpose()?;
    let pubtime_end_s = f
        .to_date
        .as_deref()
        .map(|s| parse_date_to_timestamp(s, true))
        .transpose()?;

    Ok(SearchQuery {
        keyword: f.keyword.clone(),
        search_type,
        order: f.order.clone(),
        duration,
        tid,
        days: f.days,
        pubtime_begin_s,
        pubtime_end_s,
        page: f.page,
        page_size: f.page_size,
    })
}

fn format_search_result(res: &SearchResult) -> String {
    if res.items.is_empty() {
        return format!("未找到与 `{}` 相关的 {} 结果。", res.keyword, res.search_type);
    }
    let mut lines = vec![format!(
        "搜索 [{}] `{}` — 第 {} 页，返回 {} 条（总计约 {} 条）",
        res.search_type,
        res.keyword,
        res.page,
        res.items.len(),
        res.num_results
    )];
    for (idx, item) in res.items.iter().enumerate() {
        let mut meta = Vec::new();
        if !item.author.is_empty() {
            meta.push(format!("UP: {}", item.author));
        }
        if let Some(play) = item.play_count {
            let label = match item.kind.as_str() {
                "user" => "稿件",
                "live" => "人气",
                _ => "播放",
            };
            meta.push(format!("{label}: {}", fmt_count(play)));
        }
        if let Some(fans) = item.fans {
            meta.push(format!("粉丝: {}", fmt_count(fans)));
        }
        if let Some(ref dur) = item.duration
            && !dur.is_empty()
        {
            meta.push(dur.clone());
        }
        if let Some(score) = item.score {
            meta.push(format!("评分: {score:.1}"));
        }
        lines.push(format!(
            "{:>2}. [{}] {} ({})\n    {}",
            idx + 1,
            item.id,
            item.title,
            meta.join(" · "),
            item.url
        ));
    }
    lines.join("\n")
}

fn format_trending_videos(heading: &str, items: &[TrendingVideo]) -> String {
    if items.is_empty() {
        return format!("{heading}\n（暂无条目）");
    }
    let mut lines = vec![heading.to_string()];
    for (idx, v) in items.iter().enumerate() {
        let reason = v
            .rcmd_reason
            .as_deref()
            .map(|r| format!(" [{r}]"))
            .unwrap_or_default();
        lines.push(format!(
            "{:>2}. {} {}{reason}\n    UP: {} | 播放: {} | 点赞: {} | 时长: {} | {}",
            idx + 1,
            v.bvid,
            v.title,
            v.owner_name,
            fmt_count(v.view),
            fmt_count(v.like),
            fmt_duration(v.duration),
            v.webpage_url
        ));
    }
    lines.join("\n")
}

pub async fn execute_search(
    client: &BiliApiClient,
    args: SearchArgs,
) -> BiliApiResult<(Value, String)> {
    match args.action {
        SearchSubcommand::Video(f) => run_typed_search(client, SearchType::Video, &f).await,
        SearchSubcommand::User(f) => run_typed_search(client, SearchType::User, &f).await,
        SearchSubcommand::Live(f) => run_typed_search(client, SearchType::Live, &f).await,
        SearchSubcommand::Article(f) => run_typed_search(client, SearchType::Article, &f).await,
        SearchSubcommand::Dynamic(f) => run_typed_search(client, SearchType::Dynamic, &f).await,
        SearchSubcommand::Bangumi(f) => run_typed_search(client, SearchType::Bangumi, &f).await,
        SearchSubcommand::Media(f) => run_typed_search(client, SearchType::Media, &f).await,
        SearchSubcommand::All(f) => run_typed_search(client, SearchType::All, &f).await,
        SearchSubcommand::Hot { limit } => {
            let items = search_hot(client, limit).await?;
            let data = json!({ "items": items, "count": items.len() });
            let mut lines = vec![format!("B 站热搜榜（Top {}）", items.len())];
            for item in &items {
                let heat = item
                    .heat_score
                    .map(|h| format!(" (热度 {})", fmt_count(h)))
                    .unwrap_or_default();
                lines.push(format!("{:>2}. {}{heat}", item.position, item.show_name));
            }
            Ok((data, lines.join("\n")))
        }
        SearchSubcommand::Suggest { term } => {
            let items = search_suggest(client, &term).await?;
            let data = json!({ "term": term, "items": items, "count": items.len() });
            let mut lines = vec![format!("搜索联想 `{term}`（{} 条）", items.len())];
            for (idx, it) in items.iter().enumerate() {
                lines.push(format!("{:>2}. {}", idx + 1, it.value));
            }
            Ok((data, lines.join("\n")))
        }
        SearchSubcommand::Similar { target, limit } => {
            let res = search_similar(client, &target, limit).await?;
            let data = serde_json::to_value(&res)?;
            let mut lines = vec![format!(
                "与 {}《{}》相似的视频（{} 条）",
                res.source_id,
                res.source_title,
                res.items.len()
            )];
            for (idx, it) in res.items.iter().enumerate() {
                lines.push(format!(
                    "{:>2}. {} {} [相似度 {:.3}]\n    UP: {} | 播放: {} | {}",
                    idx + 1,
                    it.bvid,
                    it.title,
                    it.similarity_score,
                    it.owner_name,
                    fmt_count(it.view),
                    it.webpage_url
                ));
            }
            Ok((data, lines.join("\n")))
        }
    }
}

async fn run_typed_search(
    client: &BiliApiClient,
    search_type: SearchType,
    filters: &SearchFilterArgs,
) -> BiliApiResult<(Value, String)> {
    let query = build_search_query(search_type, filters)?;
    let res = search(client, &query).await?;
    let text = format_search_result(&res);
    let data = serde_json::to_value(&res)?;
    Ok((data, text))
}

pub async fn execute_trending(
    client: &BiliApiClient,
    args: TrendingArgs,
) -> BiliApiResult<(Value, String)> {
    match args.action {
        TrendingSubcommand::Hot { page, page_size } => {
            let res = trending_hot(client, page, page_size).await?;
            let text = format_trending_videos(
                &format!("B 站综合热门（第 {} 页，{} 条）", res.page, res.items.len()),
                &res.items,
            );
            Ok((serde_json::to_value(&res)?, text))
        }
        TrendingSubcommand::Rank {
            category,
            rank_type,
        } => {
            let items = trending_rank(client, category.as_deref(), &rank_type).await?;
            let cat_label = category.as_deref().unwrap_or("all");
            let data = json!({
                "category": cat_label,
                "rank_type": rank_type,
                "items": items,
                "count": items.len(),
            });
            let text = format_trending_videos(
                &format!("B 站排行榜 [分区: {cat_label}, 类型: {rank_type}]（{} 条）", items.len()),
                &items,
            );
            Ok((data, text))
        }
        TrendingSubcommand::Weekly { number } => {
            let issue = trending_weekly(client, number).await?;
            let text = format_trending_videos(
                &format!(
                    "每周必看 第 {} 期：{}（{} 条）",
                    issue.number,
                    issue.subject,
                    issue.items.len()
                ),
                &issue.items,
            );
            Ok((serde_json::to_value(&issue)?, text))
        }
        TrendingSubcommand::Precious { page, page_size } => {
            let res = trending_precious(client, page, page_size).await?;
            let text = format_trending_videos(
                &format!("入站必刷（第 {} 页，{} 条）", res.page, res.items.len()),
                &res.items,
            );
            Ok((serde_json::to_value(&res)?, text))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestSearchCli {
        #[command(flatten)]
        search: SearchArgs,
    }

    #[derive(Parser)]
    struct TestTrendingCli {
        #[command(flatten)]
        trending: TrendingArgs,
    }

    #[test]
    fn parses_all_search_and_trending_cli_flags() {
        let parsed = TestSearchCli::try_parse_from([
            "search",
            "video",
            "rust",
            "--order",
            "plays",
            "--days",
            "7",
            "--duration",
            "10-30",
            "--category",
            "technology",
            "--page",
            "2",
            "--page-size",
            "10",
        ])
        .unwrap();
        let SearchSubcommand::Video(f) = parsed.search.action else {
            panic!("expected video subcommand");
        };
        assert_eq!(f.keyword, "rust");
        assert_eq!(f.order.as_deref(), Some("plays"));
        assert_eq!(f.days, Some(7));
        assert_eq!(f.duration.as_deref(), Some("10-30"));
        assert_eq!(f.category.as_deref(), Some("technology"));
        assert_eq!(f.page, 2);
        assert_eq!(f.page_size, 10);

        let tid_alias = TestSearchCli::try_parse_from([
            "search", "video", "cli", "--tid", "188", "--from", "2026-01-01", "--to", "2026-01-31",
        ])
        .unwrap();
        assert!(matches!(tid_alias.search.action, SearchSubcommand::Video(_)));

        assert!(TestSearchCli::try_parse_from(["search", "hot", "--limit", "15"]).is_ok());
        assert!(TestSearchCli::try_parse_from(["search", "suggest", "ru"]).is_ok());
        assert!(TestSearchCli::try_parse_from(["search", "similar", "BV1xx411c7mD"]).is_ok());
        assert!(TestSearchCli::try_parse_from(["search", "all", "ai"]).is_ok());

        assert!(TestTrendingCli::try_parse_from(["trending", "hot"]).is_ok());
        assert!(TestTrendingCli::try_parse_from(["trending", "rank", "--category", "科技"]).is_ok());
        assert!(TestTrendingCli::try_parse_from(["trending", "weekly", "--number", "280"]).is_ok());
        assert!(TestTrendingCli::try_parse_from(["trending", "precious"]).is_ok());
    }
}
