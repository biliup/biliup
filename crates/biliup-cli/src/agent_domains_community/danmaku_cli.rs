//! `biliup danmaku …`：弹幕读取、过滤、历史弹幕、XML/ASS/JSON 导出、高能密度分析与发送。
//!
//! ASS 导出直接调用仓库内置原生 Rust 排版引擎 `danmaku_factory`，无需外部程序或临时文件。

use super::{
    load_bili_readonly, load_bili_readonly_or_guest, outcome_to_pair, parse_vid, to_app_err,
    write_output,
};
use crate::server::errors::{AppError, AppResult};
use crate::uploader::login_by_cookies;
use biliup::bilibili_api::danmaku_vod::{
    DanmakuApi, DanmakuSendMode, analyze_density, filter_danmaku, parse_color_rgb,
    parse_danmaku_xml, to_normalized_xml,
};
use biliup::bilibili_api::library::WriteGate;
use clap::{Args, Subcommand, ValueEnum};
use danmaku_factory::{ConvertOptions, ConvertStats};
use error_stack::Report;
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Args, Debug, Clone)]
pub struct DanmakuArgs {
    #[command(subcommand)]
    pub action: DanmakuAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum DanmakuAction {
    /// 获取稿件弹幕列表
    List {
        vid: String,
        #[arg(long, default_value_t = 1)]
        page: usize,
        #[arg(long)]
        from: Option<f64>,
        #[arg(long)]
        to: Option<f64>,
        #[arg(long)]
        keyword: Option<String>,
    },
    /// 获取指定日期的历史弹幕
    History {
        vid: String,
        /// 日期 YYYY-MM-DD
        #[arg(long)]
        date: String,
        #[arg(long, default_value_t = 1)]
        page: usize,
        #[arg(long)]
        from: Option<f64>,
        #[arg(long)]
        to: Option<f64>,
        #[arg(long)]
        keyword: Option<String>,
    },
    /// 导出弹幕为 XML / ASS / JSON（ASS 使用内置 danmaku-factory 转换）
    Export {
        vid: String,
        #[arg(long, value_enum, default_value_t = DanmakuExportFormat::Xml)]
        format: DanmakuExportFormat,
        #[arg(long, default_value_t = 1)]
        page: usize,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// 分析弹幕密度曲线与高能互动峰值区间（支持 --local-xml 分析本地录制 XML）
    Density {
        /// 稿件 BV/av 号（若指定 --local-xml 可省略）
        #[arg(required_unless_present = "local_xml")]
        vid: Option<String>,
        #[arg(long, default_value_t = 1)]
        page: usize,
        #[arg(long, default_value_t = 30)]
        bucket_secs: u64,
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// 直接分析本地录制的弹幕 XML 文件
        #[arg(long)]
        local_xml: Option<PathBuf>,
    },
    /// 发送视频弹幕
    Send {
        vid: String,
        text: String,
        /// 出现时间（秒）
        #[arg(long)]
        at: f64,
        #[arg(long, default_value_t = 1)]
        page: usize,
        /// 颜色（如 #FFFFFF / 0xFF0000 / 16777215）
        #[arg(long, default_value = "FFFFFF")]
        color: String,
        #[arg(long, value_enum, default_value_t = DanmakuModeArg::Scroll)]
        mode: DanmakuModeArg,
    },
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DanmakuExportFormat {
    Xml,
    Ass,
    Json,
}

impl DanmakuExportFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Xml => "xml",
            Self::Ass => "ass",
            Self::Json => "json",
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DanmakuModeArg {
    Scroll,
    Top,
    Bottom,
}

impl From<DanmakuModeArg> for DanmakuSendMode {
    fn from(value: DanmakuModeArg) -> Self {
        match value {
            DanmakuModeArg::Scroll => Self::Scroll,
            DanmakuModeArg::Top => Self::Top,
            DanmakuModeArg::Bottom => Self::Bottom,
        }
    }
}

/// 将弹幕 XML 通过仓库内置 `danmaku_factory` 直接转为标准 ASS 字幕文本。
pub fn convert_xml_to_ass_string(raw_xml: &str) -> AppResult<(String, ConvertStats)> {
    let items = parse_danmaku_xml(raw_xml).map_err(to_app_err)?;
    let normalized = to_normalized_xml(&items);
    let mut ass_bytes = Vec::new();
    let stats = danmaku_factory::convert_normalized_xml_to_writer(
        normalized.as_bytes(),
        &mut ass_bytes,
        &ConvertOptions::default(),
    )
    .map_err(|e| Report::new(AppError::Custom(format!("danmaku-factory ASS 转换失败：{e}"))))?;
    let ass = String::from_utf8(ass_bytes)
        .map_err(|e| Report::new(AppError::Custom(format!("ASS UTF-8 编码错误：{e}"))))?;
    Ok((ass, stats))
}

pub async fn run(
    args: DanmakuArgs,
    user_cookie: PathBuf,
    proxy: Option<&str>,
    gate: WriteGate,
) -> AppResult<(Value, String)> {
    match &args.action {
        DanmakuAction::Density {
            local_xml: Some(path),
            bucket_secs,
            top,
            ..
        } => return run_local_density(path, *bucket_secs, *top),
        DanmakuAction::List { .. }
        | DanmakuAction::Density { .. }
        | DanmakuAction::Export { .. } => {
            let bili = load_bili_readonly_or_guest(user_cookie, proxy)?;
            execute(&DanmakuApi::new(&bili), args, gate).await
        }
        DanmakuAction::History { .. } => {
            let bili = load_bili_readonly(user_cookie, proxy)?;
            execute(&DanmakuApi::new(&bili), args, gate).await
        }
        DanmakuAction::Send { .. } => {
            let bili = if gate.dry_run {
                load_bili_readonly_or_guest(user_cookie, proxy)?
            } else {
                login_by_cookies(user_cookie, proxy)
                    .await
                    .map_err(|e| Report::new(AppError::Custom(e.to_string())))?
            };
            execute(&DanmakuApi::new(&bili), args, gate).await
        }
    }
}

pub fn run_local_density(
    path: &std::path::Path,
    bucket_secs: u64,
    top: usize,
) -> AppResult<(Value, String)> {
    let xml = std::fs::read_to_string(path).map_err(|e| {
        Report::new(AppError::Custom(format!(
            "读取本地弹幕文件 {} 失败：{e}",
            path.display()
        )))
    })?;
    let items = parse_danmaku_xml(&xml).map_err(to_app_err)?;
    let report = analyze_density(&items, bucket_secs, top);
    let text = format_density_report(&report, &path.display().to_string());
    Ok((serde_json::to_value(report).unwrap_or(Value::Null), text))
}

pub async fn execute(
    api: &DanmakuApi<'_>,
    args: DanmakuArgs,
    gate: WriteGate,
) -> AppResult<(Value, String)> {
    match args.action {
        DanmakuAction::List {
            vid,
            page,
            from,
            to,
            keyword,
        } => {
            let parsed = parse_vid(&vid)?;
            let (_, _, cid) = api.resolve_cid(&parsed, page).await.map_err(to_app_err)?;
            let xml = api.fetch_xml_by_cid(cid).await.map_err(to_app_err)?;
            let all = parse_danmaku_xml(&xml).map_err(to_app_err)?;
            let items = filter_danmaku(&all, from, to, keyword.as_deref());
            let mut lines = vec![format!("弹幕（cid={cid}，筛选后 {} / {} 条）：", items.len(), all.len())];
            for d in items.iter().take(50) {
                lines.push(format!("  [{:>7.2}s] ({}) {}", d.time_secs, d.mode_name, d.text));
            }
            Ok((
                json!({ "cid": cid, "total": all.len(), "count": items.len(), "items": items }),
                lines.join("\n"),
            ))
        }
        DanmakuAction::History {
            vid,
            date,
            page,
            from,
            to,
            keyword,
        } => {
            let parsed = parse_vid(&vid)?;
            let (_, _, cid) = api.resolve_cid(&parsed, page).await.map_err(to_app_err)?;
            let all = api.fetch_history(cid, &date).await.map_err(to_app_err)?;
            let items = filter_danmaku(&all, from, to, keyword.as_deref());
            let mut lines = vec![format!(
                "历史弹幕（cid={cid}，日期={date}，{} 条）：",
                items.len()
            )];
            for d in items.iter().take(50) {
                lines.push(format!("  [{:>7.2}s] ({}) {}", d.time_secs, d.mode_name, d.text));
            }
            Ok((
                json!({ "cid": cid, "date": date, "count": items.len(), "items": items }),
                lines.join("\n"),
            ))
        }
        DanmakuAction::Export {
            vid,
            format,
            page,
            output,
        } => {
            let parsed = parse_vid(&vid)?;
            if let Some(ref path) = output
                && gate.dry_run
            {
                let preview = json!({
                    "dry_run": true,
                    "action": "danmaku.export",
                    "target": path.display().to_string(),
                    "params": { "vid": vid, "page": page, "format": format.as_str() },
                    "effects": ["Writes exported danmaku file to local disk"]
                });
                return Ok((
                    preview,
                    format!("[dry-run] 将导出 {vid} 弹幕（{}）至 {}", format.as_str(), path.display()),
                ));
            }
            let (_, _, cid) = api.resolve_cid(&parsed, page).await.map_err(to_app_err)?;
            let xml = api.fetch_xml_by_cid(cid).await.map_err(to_app_err)?;
            let (content, meta) = match format {
                DanmakuExportFormat::Xml => (xml, json!({ "format": "xml", "cid": cid })),
                DanmakuExportFormat::Ass => {
                    let (ass, stats) = convert_xml_to_ass_string(&xml)?;
                    (
                        ass,
                        json!({
                            "format": "ass",
                            "cid": cid,
                            "danmaku_count": stats.danmaku_count,
                            "blocked_count": stats.blocked_count,
                        }),
                    )
                }
                DanmakuExportFormat::Json => {
                    let items = parse_danmaku_xml(&xml).map_err(to_app_err)?;
                    let count = items.len();
                    let body = serde_json::to_string_pretty(&items)
                        .map_err(|e| Report::new(AppError::Custom(e.to_string())))?;
                    (body, json!({ "format": "json", "cid": cid, "count": count }))
                }
            };
            if let Some(ref path) = output {
                write_output(path, &content)?;
                let mut payload = meta;
                payload["output"] = json!(path.display().to_string());
                Ok((
                    payload,
                    format!("已导出弹幕（{}）至 {}", format.as_str(), path.display()),
                ))
            } else {
                let mut payload = meta;
                payload["content"] = json!(content);
                Ok((payload, content))
            }
        }
        DanmakuAction::Density {
            vid,
            page,
            bucket_secs,
            top,
            local_xml,
        } => {
            if let Some(ref path) = local_xml {
                return run_local_density(path, bucket_secs, top);
            }
            let vid = vid.ok_or_else(|| {
                Report::new(AppError::Custom("请提供视频 BV/av 号或 --local-xml".into()))
            })?;
            let parsed = parse_vid(&vid)?;
            let (_, _, cid) = api.resolve_cid(&parsed, page).await.map_err(to_app_err)?;
            let xml = api.fetch_xml_by_cid(cid).await.map_err(to_app_err)?;
            let items = parse_danmaku_xml(&xml).map_err(to_app_err)?;
            let report = analyze_density(&items, bucket_secs, top);
            let text = format_density_report(&report, &format!("{vid} (cid={cid})"));
            Ok((serde_json::to_value(report).unwrap_or(Value::Null), text))
        }
        DanmakuAction::Send {
            vid,
            text,
            at,
            page,
            color,
            mode,
        } => {
            let parsed = parse_vid(&vid)?;
            let rgb = parse_color_rgb(&color).map_err(to_app_err)?;
            let out = api
                .send(&parsed, page, &text, at, rgb, mode.into(), gate)
                .await
                .map_err(to_app_err)?;
            outcome_to_pair(out, |_| format!("已于 {at:.2}s 向 {vid} 发送弹幕"))
        }
    }
}

fn format_density_report(
    report: &biliup::bilibili_api::danmaku_vod::DensityReport,
    source: &str,
) -> String {
    let mut lines = vec![format!(
        "弹幕密度分析：{source} | 总计 {} 条 | 桶宽 {}s | 均值 {:.2} | 标准差 {:.2} | 峰值阈值 {:.2}",
        report.total_danmaku, report.bucket_secs, report.mean, report.std_dev, report.peak_threshold
    )];
    for (i, peak) in report.peaks.iter().enumerate() {
        let samples: Vec<String> = peak
            .top_samples
            .iter()
            .take(3)
            .map(|s| format!("{}({})", s.text, s.count))
            .collect();
        lines.push(format!(
            "  {:>2}. [{:>4}s - {:>4}s] {} 条 (z={:.2}) {}  热词: {}",
            i + 1,
            peak.start_secs,
            peak.end_secs,
            peak.count,
            peak.z_score,
            if peak.is_peak { "[高能]" } else { "" },
            samples.join(", ")
        ));
    }
    lines.join("\n")
}
