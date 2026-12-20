//! 创作者数据中心、多稿件对比、本地指标快照与趋势分析（二.8 Analytics）。

use super::library::{
    DEFAULT_API_HOST, DEFAULT_TIMEOUT, call_bili, current_uid, fetch_view, now_unix_secs, to_csv,
    write_private_file,
};
use crate::error::{Kind, Result};
use crate::uploader::bilibili::{BiliBili, Vid};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_MEMBER_HOST: &str = "https://member.bilibili.com";

/// 单分 P 表现。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageMetric {
    pub page: u32,
    pub cid: u64,
    pub part: String,
    pub duration: u64,
}

/// 单稿件深度互动指标。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoAnalytics {
    pub aid: u64,
    pub bvid: String,
    pub title: String,
    pub pubdate: u64,
    pub duration: u64,
    pub view: u64,
    pub like: u64,
    pub coin: u64,
    pub favorite: u64,
    pub reply: u64,
    pub share: u64,
    pub danmaku: u64,
    pub engagement_rate: f64,
    pub like_rate: f64,
    pub coin_rate: f64,
    pub favorite_rate: f64,
    pub share_rate: f64,
    pub reply_rate: f64,
    pub danmaku_rate: f64,
    pub pages: Vec<PageMetric>,
}

/// 创作者数据概览。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreatorOverview {
    pub mid: u64,
    pub days: u32,
    pub source: String,
    pub captured_at: u64,
    pub follower: u64,
    pub total_view: u64,
    pub total_like: u64,
    pub total_coin: u64,
    pub total_favorite: u64,
    pub total_reply: u64,
    pub total_share: u64,
    pub total_danmaku: u64,
    pub archive_count: usize,
    pub recent_videos: Vec<VideoAnalytics>,
    pub warnings: Vec<String>,
}

/// 多稿件横向对比汇总。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoComparison {
    pub videos: Vec<VideoAnalytics>,
    pub avg_view: f64,
    pub avg_engagement_rate: f64,
    pub top_by_view: Option<String>,
    pub top_by_engagement: Option<String>,
    pub top_by_coin_rate: Option<String>,
}

/// 本地指标快照。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalyticsSnapshot {
    pub id: String,
    pub captured_at: u64,
    pub overview: CreatorOverview,
}

/// 单个稿件的跨快照增量。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoDelta {
    pub bvid: String,
    pub title: String,
    pub view_delta: i64,
    pub like_delta: i64,
    pub coin_delta: i64,
    pub favorite_delta: i64,
    pub reply_delta: i64,
    pub is_new: bool,
}

/// 两个快照间的增长趋势。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotDiff {
    pub from_id: String,
    pub to_id: String,
    pub from_ts: u64,
    pub to_ts: u64,
    pub elapsed_hours: f64,
    pub follower_delta: i64,
    pub view_delta: i64,
    pub like_delta: i64,
    pub coin_delta: i64,
    pub favorite_delta: i64,
    pub reply_delta: i64,
    pub share_delta: i64,
    pub videos: Vec<VideoDelta>,
}

/// 周期运营报告。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalyticsReport {
    pub period: String,
    pub days: u32,
    pub generated_at: u64,
    pub overview: CreatorOverview,
    pub comparison: VideoComparison,
    pub trend: Option<SnapshotDiff>,
}

fn rate(num: u64, view: u64) -> f64 {
    if view == 0 {
        0.0
    } else {
        (num as f64 / view as f64 * 10_000.0).round() / 10_000.0
    }
}

/// 从 `/x/web-interface/view` 响应构造互动指标。
pub fn video_analytics_from_view(view: &Value) -> VideoAnalytics {
    let stat = view.get("stat").unwrap_or(&Value::Null);
    let view_cnt = stat.get("view").and_then(Value::as_u64).unwrap_or(0);
    let like = stat.get("like").and_then(Value::as_u64).unwrap_or(0);
    let coin = stat.get("coin").and_then(Value::as_u64).unwrap_or(0);
    let favorite = stat.get("favorite").and_then(Value::as_u64).unwrap_or(0);
    let reply = stat.get("reply").and_then(Value::as_u64).unwrap_or(0);
    let share = stat.get("share").and_then(Value::as_u64).unwrap_or(0);
    let danmaku = stat.get("danmaku").and_then(Value::as_u64).unwrap_or(0);
    let total_interactions = like
        .saturating_add(coin)
        .saturating_add(favorite)
        .saturating_add(reply)
        .saturating_add(share)
        .saturating_add(danmaku);
    let pages = view
        .get("pages")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|p| PageMetric {
                    page: p.get("page").and_then(Value::as_u64).unwrap_or(1) as u32,
                    cid: p.get("cid").and_then(Value::as_u64).unwrap_or(0),
                    part: p
                        .get("part")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    duration: p.get("duration").and_then(Value::as_u64).unwrap_or(0),
                })
                .collect()
        })
        .unwrap_or_default();
    VideoAnalytics {
        aid: view.get("aid").and_then(Value::as_u64).unwrap_or(0),
        bvid: view
            .get("bvid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        title: view
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        pubdate: view.get("pubdate").and_then(Value::as_u64).unwrap_or(0),
        duration: view.get("duration").and_then(Value::as_u64).unwrap_or(0),
        view: view_cnt,
        like,
        coin,
        favorite,
        reply,
        share,
        danmaku,
        engagement_rate: rate(total_interactions, view_cnt),
        like_rate: rate(like, view_cnt),
        coin_rate: rate(coin, view_cnt),
        favorite_rate: rate(favorite, view_cnt),
        share_rate: rate(share, view_cnt),
        reply_rate: rate(reply, view_cnt),
        danmaku_rate: rate(danmaku, view_cnt),
        pages,
    }
}

/// 横向对比多个稿件指标。
pub fn compare_videos(videos: Vec<VideoAnalytics>) -> VideoComparison {
    let n = videos.len();
    let avg_view = if n == 0 {
        0.0
    } else {
        videos.iter().map(|v| v.view as f64).sum::<f64>() / n as f64
    };
    let avg_engagement_rate = if n == 0 {
        0.0
    } else {
        videos.iter().map(|v| v.engagement_rate).sum::<f64>() / n as f64
    };
    let top_by_view = videos.iter().max_by_key(|v| v.view).map(|v| v.bvid.clone());
    let top_by_engagement = videos
        .iter()
        .max_by(|a, b| a.engagement_rate.total_cmp(&b.engagement_rate))
        .map(|v| v.bvid.clone());
    let top_by_coin_rate = videos
        .iter()
        .max_by(|a, b| a.coin_rate.total_cmp(&b.coin_rate))
        .map(|v| v.bvid.clone());
    VideoComparison {
        videos,
        avg_view,
        avg_engagement_rate,
        top_by_view,
        top_by_engagement,
        top_by_coin_rate,
    }
}

/// 计算两个快照之间的增量趋势。
pub fn diff_snapshots(older: &AnalyticsSnapshot, newer: &AnalyticsSnapshot) -> SnapshotDiff {
    let old_map: HashMap<&str, &VideoAnalytics> = older
        .overview
        .recent_videos
        .iter()
        .map(|v| (v.bvid.as_str(), v))
        .collect();
    let mut videos: Vec<VideoDelta> = newer
        .overview
        .recent_videos
        .iter()
        .map(|cur| match old_map.get(cur.bvid.as_str()) {
            Some(prev) => VideoDelta {
                bvid: cur.bvid.clone(),
                title: cur.title.clone(),
                view_delta: cur.view as i64 - prev.view as i64,
                like_delta: cur.like as i64 - prev.like as i64,
                coin_delta: cur.coin as i64 - prev.coin as i64,
                favorite_delta: cur.favorite as i64 - prev.favorite as i64,
                reply_delta: cur.reply as i64 - prev.reply as i64,
                is_new: false,
            },
            None => VideoDelta {
                bvid: cur.bvid.clone(),
                title: cur.title.clone(),
                view_delta: cur.view as i64,
                like_delta: cur.like as i64,
                coin_delta: cur.coin as i64,
                favorite_delta: cur.favorite as i64,
                reply_delta: cur.reply as i64,
                is_new: true,
            },
        })
        .collect();
    videos.sort_by(|a, b| b.view_delta.cmp(&a.view_delta));
    let elapsed_hours = newer.captured_at.saturating_sub(older.captured_at) as f64 / 3600.0;
    SnapshotDiff {
        from_id: older.id.clone(),
        to_id: newer.id.clone(),
        from_ts: older.captured_at,
        to_ts: newer.captured_at,
        elapsed_hours,
        follower_delta: newer.overview.follower as i64 - older.overview.follower as i64,
        view_delta: newer.overview.total_view as i64 - older.overview.total_view as i64,
        like_delta: newer.overview.total_like as i64 - older.overview.total_like as i64,
        coin_delta: newer.overview.total_coin as i64 - older.overview.total_coin as i64,
        favorite_delta: newer.overview.total_favorite as i64 - older.overview.total_favorite as i64,
        reply_delta: newer.overview.total_reply as i64 - older.overview.total_reply as i64,
        share_delta: newer.overview.total_share as i64 - older.overview.total_share as i64,
        videos,
    }
}

/// 将稿件指标导出为 RFC 4180 CSV。
pub fn export_analytics_csv(videos: &[VideoAnalytics]) -> String {
    let headers = [
        "bvid",
        "aid",
        "title",
        "pubdate",
        "duration",
        "view",
        "like",
        "coin",
        "favorite",
        "reply",
        "share",
        "danmaku",
        "engagement_rate",
        "like_rate",
        "coin_rate",
        "favorite_rate",
    ];
    let rows: Vec<Vec<String>> = videos
        .iter()
        .map(|v| {
            vec![
                v.bvid.clone(),
                v.aid.to_string(),
                v.title.clone(),
                v.pubdate.to_string(),
                v.duration.to_string(),
                v.view.to_string(),
                v.like.to_string(),
                v.coin.to_string(),
                v.favorite.to_string(),
                v.reply.to_string(),
                v.share.to_string(),
                v.danmaku.to_string(),
                format!("{:.4}", v.engagement_rate),
                format!("{:.4}", v.like_rate),
                format!("{:.4}", v.coin_rate),
                format!("{:.4}", v.favorite_rate),
            ]
        })
        .collect();
    to_csv(&headers, &rows)
}

/// 保存本地分析快照到 `dir/<ts>_<id>.json`（Unix `0600`）。
pub fn save_snapshot(dir: &Path, overview: CreatorOverview) -> Result<(PathBuf, AnalyticsSnapshot)> {
    let ts = overview.captured_at;
    let id = format!("{ts}-{:04x}", rand::random::<u16>());
    let snapshot = AnalyticsSnapshot {
        id: id.clone(),
        captured_at: ts,
        overview,
    };
    let path = dir.join(format!("{id}.json"));
    let bytes = serde_json::to_vec_pretty(&snapshot)?;
    write_private_file(&path, &bytes)?;
    Ok((path, snapshot))
}

/// 读取快照目录中的所有快照（按采集时间升序）。
pub fn list_snapshots(dir: &Path) -> Result<Vec<AnalyticsSnapshot>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut snapshots = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(snap) = serde_json::from_str::<AnalyticsSnapshot>(&text)
        {
            snapshots.push(snap);
        }
    }
    snapshots.sort_by(|a, b| a.captured_at.cmp(&b.captured_at).then_with(|| a.id.cmp(&b.id)));
    Ok(snapshots)
}

fn is_auth_or_risk_error(err: &Kind) -> bool {
    let msg = err.to_string();
    msg.contains("[AUTH_REQUIRED]")
        || msg.contains("[AUTH_EXPIRED]")
        || msg.contains("[RATE_LIMITED]")
        || msg.contains("code -101")
        || msg.contains("code -111")
        || msg.contains("code -412")
        || msg.contains("code -352")
}

/// 创作者数据中心 API 客户端。
pub struct AnalyticsApi<'a> {
    bili: &'a BiliBili,
    api: &'a str,
    member: &'a str,
}

impl<'a> AnalyticsApi<'a> {
    pub fn new(bili: &'a BiliBili) -> Self {
        Self::with_hosts(bili, DEFAULT_API_HOST, DEFAULT_MEMBER_HOST)
    }

    pub fn with_hosts(bili: &'a BiliBili, api: &'a str, member: &'a str) -> Self {
        Self {
            bili,
            api: api.trim_end_matches('/'),
            member: member.trim_end_matches('/'),
        }
    }

    pub async fn video(&self, vid: &Vid) -> Result<VideoAnalytics> {
        let view = fetch_view(self.bili, self.api, vid).await?;
        Ok(video_analytics_from_view(&view))
    }

    pub async fn compare(&self, vids: &[Vid]) -> Result<VideoComparison> {
        let mut videos = Vec::with_capacity(vids.len());
        for vid in vids {
            videos.push(self.video(vid).await?);
        }
        Ok(compare_videos(videos))
    }

    /// 聚合创作者核心数据：优先尝试创作中心 `/x/web/index/stat`，不可用时自动优雅回退到
    /// 空间关系统计 (`/x/relation/stat`) + 已发稿件列表 + 单稿件详情汇总。
    pub async fn overview(&self, days: u32) -> Result<CreatorOverview> {
        let now = now_unix_secs();
        let cutoff = now.saturating_sub(u64::from(days.max(1)) * 86_400);
        let mut warnings = Vec::new();
        let mut first_fatal: Option<Kind> = None;
        let mut record_fatal = |err: &Kind| {
            if first_fatal.is_none() && is_auth_or_risk_error(err) {
                first_fatal = Some(Kind::Custom(err.to_string()));
            }
        };
        let mid = match current_uid(self.bili) {
            Some(m) => m,
            None => match call_bili(
                self.bili
                    .client
                    .get(format!("{}/x/web-interface/nav", self.api)),
                DEFAULT_TIMEOUT,
                "resolve creator mid",
            )
            .await
            {
                Ok(nav) => nav.get("mid").and_then(Value::as_u64).unwrap_or(0),
                Err(err) => {
                    record_fatal(&err);
                    warnings.push(format!("could not resolve mid from nav: {err}"));
                    0
                }
            },
        };

        let mut follower = 0u64;
        let mut relation_ok = false;
        if mid > 0 {
            match call_bili(
                self.bili
                    .client
                    .get(format!("{}/x/relation/stat", self.api))
                    .query(&[("vmid", mid.to_string())]),
                DEFAULT_TIMEOUT,
                "fetch follower stat",
            )
            .await
            {
                Ok(rel) => {
                    follower = rel.get("follower").and_then(Value::as_u64).unwrap_or(0);
                    relation_ok = true;
                }
                Err(err) => {
                    record_fatal(&err);
                    warnings.push(format!("relation stat unavailable: {err}"));
                }
            }
        }

        // 获取已发布稿件列表
        let mut recent_videos = Vec::new();
        let mut archives_ok = false;
        match call_bili(
            self.bili
                .client
                .get(format!("{}/x/web/archives", self.member))
                .query(&[("status", "pubed"), ("pn", "1"), ("ps", "30")]),
            DEFAULT_TIMEOUT,
            "list published archives",
        )
        .await
        {
            Ok(arc_data) => {
                archives_ok = true;
                if let Some(audits) = arc_data.get("arc_audits").and_then(Value::as_array) {
                    for entry in audits {
                        let arc = entry.get("Archive").unwrap_or(&Value::Null);
                        let bvid = arc.get("bvid").and_then(Value::as_str).unwrap_or("");
                        let ptime = arc.get("ptime").and_then(Value::as_u64).unwrap_or(0);
                        if bvid.is_empty() || (ptime > 0 && ptime < cutoff && recent_videos.len() >= 10)
                        {
                            continue;
                        }
                        if let Ok(stat) = self.video(&Vid::Bvid(bvid.to_string())).await {
                            recent_videos.push(stat);
                        }
                    }
                }
            }
            Err(err) => {
                record_fatal(&err);
                warnings.push(format!("archive list unavailable: {err}"));
            }
        }

        let sum_view: u64 = recent_videos.iter().map(|v| v.view).sum();
        let sum_like: u64 = recent_videos.iter().map(|v| v.like).sum();
        let sum_coin: u64 = recent_videos.iter().map(|v| v.coin).sum();
        let sum_fav: u64 = recent_videos.iter().map(|v| v.favorite).sum();
        let sum_reply: u64 = recent_videos.iter().map(|v| v.reply).sum();
        let sum_share: u64 = recent_videos.iter().map(|v| v.share).sum();
        let sum_dm: u64 = recent_videos.iter().map(|v| v.danmaku).sum();

        match call_bili(
            self.bili
                .client
                .get(format!("{}/x/web/index/stat", self.member)),
            DEFAULT_TIMEOUT,
            "fetch creator center stat",
        )
        .await
        {
            Ok(st) => {
                let cc_follower = st.get("total_fans").and_then(Value::as_u64).unwrap_or(follower);
                Ok(CreatorOverview {
                    mid,
                    days,
                    source: "creator_center".to_string(),
                    captured_at: now,
                    follower: cc_follower.max(follower),
                    total_view: st.get("total_click").and_then(Value::as_u64).unwrap_or(sum_view),
                    total_like: st.get("total_like").and_then(Value::as_u64).unwrap_or(sum_like),
                    total_coin: st.get("total_coin").and_then(Value::as_u64).unwrap_or(sum_coin),
                    total_favorite: st.get("total_fav").and_then(Value::as_u64).unwrap_or(sum_fav),
                    total_reply: st.get("total_reply").and_then(Value::as_u64).unwrap_or(sum_reply),
                    total_share: st.get("total_share").and_then(Value::as_u64).unwrap_or(sum_share),
                    total_danmaku: st.get("total_dm").and_then(Value::as_u64).unwrap_or(sum_dm),
                    archive_count: recent_videos.len(),
                    recent_videos,
                    warnings,
                })
            }
            Err(err) => {
                record_fatal(&err);
                warnings.push(format!(
                    "creator center stat unavailable, fell back to archive aggregation: {err}"
                ));
                let mut total_view = sum_view;
                let mut total_like = sum_like;
                let mut upstat_ok = false;
                if mid > 0 {
                    match call_bili(
                        self.bili
                            .client
                            .get(format!("{}/x/space/upstat", self.api))
                            .query(&[("mid", mid.to_string())]),
                        DEFAULT_TIMEOUT,
                        "fetch space upstat",
                    )
                    .await
                    {
                        Ok(up) => {
                            upstat_ok = true;
                            if let Some(v) = up.pointer("/archive/view").and_then(Value::as_u64) {
                                total_view = total_view.max(v);
                            }
                            if let Some(l) = up.get("likes").and_then(Value::as_u64) {
                                total_like = total_like.max(l);
                            }
                        }
                        Err(up_err) => {
                            record_fatal(&up_err);
                            warnings.push(format!("space upstat unavailable: {up_err}"));
                        }
                    }
                }
                if !archives_ok && !upstat_ok && (first_fatal.is_some() || !relation_ok) {
                    return Err(first_fatal.unwrap_or(err));
                }
                Ok(CreatorOverview {
                    mid,
                    days,
                    source: "archive_fallback".to_string(),
                    captured_at: now,
                    follower,
                    total_view,
                    total_like,
                    total_coin: sum_coin,
                    total_favorite: sum_fav,
                    total_reply: sum_reply,
                    total_share: sum_share,
                    total_danmaku: sum_dm,
                    archive_count: recent_videos.len(),
                    recent_videos,
                    warnings,
                })
            }
        }
    }

    pub async fn report(
        &self,
        period: &str,
        days: u32,
        snapshot_dir: Option<&Path>,
    ) -> Result<AnalyticsReport> {
        let overview = self.overview(days).await?;
        let comparison = compare_videos(overview.recent_videos.clone());
        let trend = if let Some(dir) = snapshot_dir {
            let snaps = list_snapshots(dir)?;
            snaps.last().map(|prev| {
                let current_snap = AnalyticsSnapshot {
                    id: "current".to_string(),
                    captured_at: overview.captured_at,
                    overview: overview.clone(),
                };
                diff_snapshots(prev, &current_snap)
            })
        } else {
            None
        };
        Ok(AnalyticsReport {
            period: period.to_string(),
            days,
            generated_at: now_unix_secs(),
            overview,
            comparison,
            trend,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::State;
    use axum::http::Uri;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn test_bili() -> BiliBili {
        BiliBili {
            client: reqwest::Client::new(),
            login_info: serde_json::from_value(json!({
                "cookie_info": {"cookies": [{"name": "DedeUserID", "value": "42"}]},
                "sso": [],
                "token_info": {"access_token": "", "expires_in": 0, "mid": 42, "refresh_token": ""},
                "platform": null
            }))
            .unwrap(),
        }
    }

    #[test]
    fn video_metrics_comparison_and_csv_escape() {
        let v1 = video_analytics_from_view(&json!({
            "aid": 1, "bvid": "BV1", "title": "A, \"B\"", "pubdate": 100, "duration": 60,
            "stat": {"view": 1000, "like": 100, "coin": 50, "favorite": 30, "reply": 10, "share": 5, "danmaku": 5},
            "pages": [{"page": 1, "cid": 11, "part": "P1", "duration": 60}]
        }));
        let v2 = video_analytics_from_view(&json!({
            "aid": 2, "bvid": "BV2", "title": "Simple", "pubdate": 200, "duration": 120,
            "stat": {"view": 2000, "like": 100, "coin": 20, "favorite": 40, "reply": 10, "share": 10, "danmaku": 20},
            "pages": []
        }));
        assert_eq!(v1.engagement_rate, 0.2);
        assert_eq!(v1.coin_rate, 0.05);
        let cmp = compare_videos(vec![v1.clone(), v2]);
        assert_eq!(cmp.avg_view, 1500.0);
        assert_eq!(cmp.top_by_view.as_deref(), Some("BV2"));
        assert_eq!(cmp.top_by_engagement.as_deref(), Some("BV1"));
        assert_eq!(cmp.top_by_coin_rate.as_deref(), Some("BV1"));

        let csv = export_analytics_csv(&[v1]);
        assert!(csv.contains("\"A, \"\"B\"\"\""));
        assert!(csv.ends_with("\r\n"));
    }

    #[test]
    fn snapshot_save_list_and_diff_computes_trends() {
        let dir = tempfile::tempdir().unwrap();
        let snap_dir = dir.path().join("snapshots");
        let ov1 = CreatorOverview {
            mid: 42,
            days: 30,
            source: "archive_fallback".into(),
            captured_at: 1_700_000_000,
            follower: 100,
            total_view: 1000,
            total_like: 50,
            total_coin: 10,
            total_favorite: 20,
            total_reply: 5,
            total_share: 2,
            total_danmaku: 3,
            archive_count: 1,
            recent_videos: vec![video_analytics_from_view(&json!({
                "aid": 1, "bvid": "BV1", "title": "Old", "stat": {"view": 1000, "like": 50, "coin": 10, "favorite": 20, "reply": 5}
            }))],
            warnings: vec![],
        };
        let mut ov2 = ov1.clone();
        ov2.captured_at = 1_700_086_400; // +24h
        ov2.follower = 125;
        ov2.total_view = 1800;
        ov2.total_like = 90;
        ov2.recent_videos = vec![
            video_analytics_from_view(&json!({
                "aid": 1, "bvid": "BV1", "title": "Old", "stat": {"view": 1500, "like": 70, "coin": 15, "favorite": 25, "reply": 8}
            })),
            video_analytics_from_view(&json!({
                "aid": 2, "bvid": "BV2", "title": "New", "stat": {"view": 300, "like": 20, "coin": 5, "favorite": 5, "reply": 2}
            })),
        ];

        let (_, s1) = save_snapshot(&snap_dir, ov1).unwrap();
        let (_, s2) = save_snapshot(&snap_dir, ov2).unwrap();
        let loaded = list_snapshots(&snap_dir).unwrap();
        assert_eq!(loaded.len(), 2);
        let diff = diff_snapshots(&s1, &s2);
        assert_eq!(diff.follower_delta, 25);
        assert_eq!(diff.view_delta, 800);
        assert!((diff.elapsed_hours - 24.0).abs() < 0.001);
        assert_eq!(diff.videos.len(), 2);
        assert_eq!(diff.videos[0].bvid, "BV1");
        assert_eq!(diff.videos[0].view_delta, 500);
        assert!(diff.videos[1].is_new);
    }

    #[tokio::test]
    async fn overview_falls_back_gracefully_when_creator_center_unavailable() {
        async fn h(State(routes): State<Arc<HashMap<String, Value>>>, u: Uri) -> axum::Json<Value> {
            axum::Json(
                routes
                    .get(u.path())
                    .cloned()
                    .unwrap_or_else(|| json!({"code": -404, "message": "not found"})),
            )
        }
        let routes: HashMap<String, Value> = [
            ("/x/web/index/stat", json!({"code": -101, "message": "no access"})),
            ("/x/relation/stat", json!({"code": 0, "data": {"follower": 321}})),
            ("/x/space/upstat", json!({"code": 0, "data": {"archive": {"view": 9999}, "likes": 456}})),
            ("/x/web/archives", json!({"code": 0, "data": {"arc_audits": [{"Archive": {"bvid": "BV10", "ptime": 1_800_000_000}}]}})),
            ("/x/web-interface/view", json!({"code": 0, "data": {"aid": 10, "bvid": "BV10", "title": "Vid10", "stat": {"view": 500, "like": 25, "coin": 10, "favorite": 15, "reply": 5, "share": 2, "danmaku": 3}}})),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let app = Router::new().fallback(h).with_state(Arc::new(routes));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let bili = test_bili();
        let api = AnalyticsApi::with_hosts(&bili, &base, &base);
        let ov = api.overview(30).await.unwrap();
        assert_eq!(ov.source, "archive_fallback");
        assert_eq!(ov.follower, 321);
        assert_eq!(ov.total_view, 9999);
        assert_eq!(ov.total_like, 456);
        assert_eq!(ov.total_coin, 10);
        assert_eq!(ov.recent_videos.len(), 1);
        assert!(!ov.warnings.is_empty());
    }

    #[test]
    fn zero_view_metrics_never_produce_nan_or_infinity() {
        let v = video_analytics_from_view(&json!({
            "aid": 1, "bvid": "BV0", "title": "Zero", "stat": {"view": 0, "like": 0, "coin": 0}
        }));
        assert_eq!(v.engagement_rate, 0.0);
        assert!(v.engagement_rate.is_finite());
        assert_eq!(v.coin_rate, 0.0);
    }

    #[tokio::test]
    async fn overview_uses_creator_center_when_available() {
        async fn h(State(routes): State<Arc<HashMap<String, Value>>>, u: Uri) -> axum::Json<Value> {
            axum::Json(routes.get(u.path()).cloned().unwrap_or_else(|| json!({"code": -404})))
        }
        let routes: HashMap<String, Value> = [
            ("/x/web/index/stat", json!({"code": 0, "data": {"total_fans": 500, "total_click": 20000, "total_like": 1200, "total_coin": 300, "total_fav": 400, "total_reply": 80, "total_share": 40, "total_dm": 150}})),
            ("/x/relation/stat", json!({"code": 0, "data": {"follower": 499}})),
            ("/x/web/archives", json!({"code": 0, "data": {"arc_audits": []}})),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let app = Router::new().fallback(h).with_state(Arc::new(routes));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let bili = test_bili();
        let api = AnalyticsApi::with_hosts(&bili, &base, &base);
        let ov = api.overview(7).await.unwrap();
        assert_eq!(ov.source, "creator_center");
        assert_eq!(ov.follower, 500);
        assert_eq!(ov.total_view, 20000);
        assert_eq!(ov.total_coin, 300);
    }

    #[tokio::test]
    async fn overview_returns_err_when_auth_or_risk_control_fails_all_core_apis() {
        async fn h101() -> axum::Json<Value> {
            axum::Json(json!({"code": -101, "message": "not login"}))
        }
        let app1 = Router::new().fallback(h101);
        let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b1 = format!("http://{}", l1.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l1, app1).await.unwrap() });
        let bili = test_bili();
        let err1 = AnalyticsApi::with_hosts(&bili, &b1, &b1)
            .overview(30)
            .await
            .unwrap_err();
        assert!(err1.to_string().contains("[AUTH_REQUIRED]"), "{err1}");

        async fn h412() -> axum::Json<Value> {
            axum::Json(json!({"code": -412, "message": "blocked"}))
        }
        let app2 = Router::new().fallback(h412);
        let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b2 = format!("http://{}", l2.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l2, app2).await.unwrap() });
        let err2 = AnalyticsApi::with_hosts(&bili, &b2, &b2)
            .overview(30)
            .await
            .unwrap_err();
        assert!(err2.to_string().contains("[RATE_LIMITED]"), "{err2}");

        // Even if public relation/stat succeeds, auth/risk failure of both archives & index/stat & upstat must fail.
        async fn h_partial(u: Uri) -> axum::Json<Value> {
            if u.path() == "/x/relation/stat" {
                axum::Json(json!({"code": 0, "data": {"follower": 100}}))
            } else {
                axum::Json(json!({"code": -111, "msg": "csrf expired"}))
            }
        }
        let app3 = Router::new().fallback(h_partial);
        let l3 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b3 = format!("http://{}", l3.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l3, app3).await.unwrap() });
        let err3 = AnalyticsApi::with_hosts(&bili, &b3, &b3)
            .overview(30)
            .await
            .unwrap_err();
        assert!(err3.to_string().contains("[AUTH_EXPIRED]"), "{err3}");
    }
}
