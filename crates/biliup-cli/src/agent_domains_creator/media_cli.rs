//! 二.10 媒体处理工具箱子命令（`biliup media ...`）。
//!
//! - `info`：`ffprobe` + 纯 Rust FLV / MP4 (ISO-BMFF) / MPEG-TS 头与元数据解析回退
//! - `repair`：`.flv` 使用内置纯 Rust `flv-fix` 修复管线，`.ts` 纯 Rust 188 字节包同步，支持 FFmpeg 回退
//! - `remux` / `clip` / `split` / `concat` / `extract-audio` / `thumbnail`
//! - `mux`：ISO-BMFF 输入优先使用内置纯 Rust `vod::muxer::mux_isobmff_tracks`，其他容器回退 FFmpeg
//! - `keyframes`：纯 Rust FLV/TS/MP4 关键帧扫描 + `ffprobe` 回退
//! - `render-danmaku`：`.xml` 先用内置 `danmaku-factory` 转 `.ass`，再调 FFmpeg 压制
//! - `transcribe`：抽音频后调用配置中的 OpenAI 兼容 `/audio/transcriptions` 接口（无配置给出明确指南）
//! - `highlights`：融合弹幕密度峰值与 SRT/JSON 字幕时间轴计算高光候选切片区间

use super::{
    CommandOutput, CreatorContext, format_bytes, format_hms, parse_duration_flexible,
    parse_time_to_secs, write_atomic_file,
};
use crate::cli::expand_path;
use crate::downloader::safe_ffmpeg_path_arg;
use crate::server::auto_clip::danmaku::{
    self, Alignment, Comment, Paid, align as align_danmaku, density as compute_danmaku_density,
};
use crate::server::auto_clip::model::{
    AudioFile, ClientOptions, Endpoint, ModelClient, TranscribeOptions, TranscriptSegment,
};
use crate::server::auto_clip::settings::{API_KEY_ENV, ASR_API_KEY_ENV};
use crate::server::errors::{AppError, AppResult};
use crate::tools::{command, ffmpeg_command, ffmpeg_status, locate_ffmpeg, render_fonts_dir};
use biliup::downloader::vod::muxer::{is_isobmff_file, mux_isobmff_tracks};
use bytes::Bytes;
use clap::{Args, Subcommand, ValueEnum};
use danmaku_factory::{ConvertOptions, convert_xml_to_ass};
use error_stack::{Report, bail};
use flv::framing::{PREV_TAG_SIZE_FIELD_SIZE, TAG_HEADER_SIZE, parse_tag_header_bytes};
use flv::tag::FlvTagType;
use flv::{FlvData, FlvHeader, FlvTag};
use flv_fix::{
    ContinuityMode, FlvPipeline, FlvPipelineConfig, FlvWriter, FlvWriterConfig, ScriptFillerConfig,
};
use pipeline_common::config::PipelineConfig;
use pipeline_common::{
    CancellationToken, ChannelSpec, PipelineProvider, ProtocolWriter, RunCompletionError,
    SpawnedPipeline, StreamerContext, settle_run, spawn_pipeline,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use url::{Host, Url};

const MAX_BOX_SCAN_BYTES: u64 = 32 * 1024 * 1024;
const HYPE_KEYWORDS: &[&str] = &[
    "哈哈", "草", "666", "牛", "卧槽", "绝了", "精彩", "高能", "离谱", "笑死", "名场面",
    "燃起来", "神操作", "太强", "翻盘", "wow", "insane", "clutch", "pog", "lmao", "gg",
];

#[derive(Args, Debug)]
pub struct MediaArgs {
    #[command(subcommand)]
    pub action: MediaAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum TranscriptFormat {
    Srt,
    Json,
    Txt,
}

#[derive(Subcommand, Debug)]
pub enum MediaAction {
    /// 查看音视频文件时长、封装、分辨率、编码与音视频轨信息（ffprobe + 纯 Rust 回退）
    Info {
        /// 媒体文件路径
        file: PathBuf,
        /// 强制使用内置纯 Rust 解析器（不调用 ffprobe）
        #[arg(long)]
        pure_rust: bool,
    },
    /// 修复损坏或时间戳异常的录制文件（.flv 走内置纯 Rust flv-fix，.ts 纯 Rust 包同步，支持 FFmpeg 回退）
    Repair {
        /// 输入文件路径
        input: PathBuf,
        /// 输出文件路径（默认 `<stem>.repaired.<ext>`）
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// 强制使用 FFmpeg `-c copy` 修复
        #[arg(long)]
        use_ffmpeg: bool,
    },
    /// 无损转封装（如 FLV/TS -> MP4）
    Remux {
        /// 输入文件
        input: PathBuf,
        /// 输出文件
        output: PathBuf,
    },
    /// 按起止时间裁剪视频片段
    Clip {
        /// 输入文件
        input: PathBuf,
        /// 起始时间（如 `00:01:30`、`90`、`1:30.5`）
        #[arg(long)]
        start: String,
        /// 结束时间（如 `00:02:45`、`165`）
        #[arg(long)]
        end: String,
        /// 输出文件路径
        #[arg(short, long)]
        output: PathBuf,
        /// 重新编码以保证帧精确切点（默认流拷贝 `-c copy`）
        #[arg(long)]
        reencode: bool,
    },
    /// 按指定时长将长录像分段切分
    Split {
        /// 输入文件
        input: PathBuf,
        /// 单段时长（如 `10m`、`600s`、`00:10:00`）
        #[arg(long)]
        segment_time: String,
        /// 输出目录（默认与输入同目录）
        #[arg(long)]
        output_dir: Option<PathBuf>,
        /// 输出文件名前缀（默认取输入文件名）
        #[arg(long)]
        prefix: Option<String>,
    },
    /// 无损合并多个同编码视频文件
    Concat {
        /// 输入文件列表（至少 2 个）
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// 输出文件路径
        #[arg(short, long)]
        output: PathBuf,
    },
    /// 从视频中分离/提取纯音频轨
    ExtractAudio {
        /// 输入视频文件
        input: PathBuf,
        /// 输出音频路径（如 `out.m4a`、`out.mp3`）
        #[arg(short, long)]
        output: PathBuf,
        /// 音频编码器（copy / aac / mp3 / flac）
        #[arg(long, default_value = "copy")]
        codec: String,
    },
    /// 音视频混流（ISO-BMFF 输入默认使用内置纯 Rust MP4 混流器，零外部依赖！）
    Mux {
        /// 视频轨文件
        #[arg(long)]
        video: PathBuf,
        /// 音频轨文件
        #[arg(long)]
        audio: PathBuf,
        /// 输出文件路径
        #[arg(short, long)]
        output: PathBuf,
        /// 强制使用 FFmpeg 混流
        #[arg(long)]
        use_ffmpeg: bool,
    },
    /// 提取视频关键帧时间点列表（支持纯 Rust FLV/TS/MP4 扫描与 ffprobe 回退）
    Keyframes {
        /// 输入媒体文件
        input: PathBuf,
        /// 最大返回条数
        #[arg(long, default_value = "200")]
        limit: usize,
        /// 强制使用纯 Rust 扫描器
        #[arg(long)]
        pure_rust: bool,
    },
    /// 从视频指定时间点截取封面缩略图
    Thumbnail {
        /// 输入视频文件
        input: PathBuf,
        /// 截帧时间点（默认 `00:00:05`）
        #[arg(long, default_value = "00:00:05")]
        at: String,
        /// 输出图片路径（如 `cover.jpg`）
        #[arg(short, long)]
        output: PathBuf,
        /// 可选输出宽度（保持纵横比缩放）
        #[arg(long)]
        width: Option<u32>,
    },
    /// 将弹幕（.xml 或 .ass）压制烧录到视频中（.xml 自动用内置 danmaku-factory 转 .ass）
    RenderDanmaku {
        /// 输入视频文件
        #[arg(long)]
        video: PathBuf,
        /// 弹幕文件（.xml 或 .ass）
        #[arg(long)]
        danmaku: PathBuf,
        /// 输出视频文件
        #[arg(short, long)]
        output: PathBuf,
        /// 弹幕画布宽（转换 .xml 时生效）
        #[arg(long, default_value = "1920")]
        width: u32,
        /// 弹幕画布高（转换 .xml 时生效）
        #[arg(long, default_value = "1080")]
        height: u32,
        /// 弹幕基准字号
        #[arg(long, default_value = "38")]
        font_size: i32,
        /// 弹幕不透明度（0.05..=1.0）
        #[arg(long, default_value = "0.8")]
        opacity: f32,
    },
    /// 提取音频并调用 OpenAI 兼容语音转写接口生成字幕/逐字稿
    Transcribe {
        /// 输入视频或音频文件
        input: PathBuf,
        /// 输出文件路径（不传则直接打印）
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// 输出格式（srt / json / txt）
        #[arg(long, value_enum, default_value = "srt")]
        format: TranscriptFormat,
        /// 指定语言（如 zh / en / ja）
        #[arg(long)]
        language: Option<String>,
        /// 指定转写模型名（覆盖配置 `auto_clip.asr_model`）
        #[arg(long)]
        model: Option<String>,
        /// 指定 OpenAI 兼容接口地址（覆盖配置 `auto_clip.asr_base_url` / `base_url`）
        #[arg(long)]
        base_url: Option<String>,
        /// 指定 API Key（覆盖环境变量与配置）
        #[arg(long)]
        api_key: Option<String>,
        /// 转写热词提示词
        #[arg(long)]
        prompt: Option<String>,
        /// 允许请求回环/私网/局域网转写端点（如本机 Whisper 服务）
        #[arg(long)]
        allow_private_endpoint: bool,
    },
    /// 结合弹幕密度峰值与字幕时间轴计算高光候选切片区间（可直接喂给 `media clip`）
    Highlights {
        /// 弹幕 .xml 文件或录像视频文件（若传视频会自动查找同目录同名 .xml / .srt）
        input: PathBuf,
        /// 可选字幕或转写文件（支持 .srt 或 OpenAI/biliup .json）
        #[arg(long)]
        subtitle: Option<PathBuf>,
        /// 返回前 N 个高光候选区间
        #[arg(long, default_value = "5")]
        top: usize,
        /// 统计时间桶秒数（用于字幕密度聚合，默认 10 秒）
        #[arg(long, default_value = "10")]
        bucket_secs: u64,
        /// 单个高光切片最短秒数
        #[arg(long, default_value = "15")]
        min_duration: u64,
        /// 单个高光切片最长秒数
        #[arg(long, default_value = "90")]
        max_duration: u64,
        /// 峰值前置缓冲秒数
        #[arg(long, default_value = "10")]
        pad_before: u64,
        /// 峰值后置缓冲秒数
        #[arg(long, default_value = "15")]
        pad_after: u64,
    },
}

/// 结构化媒体信息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MediaStreamInfo {
    pub kind: String,
    pub codec: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub bitrate_kbps: Option<u64>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MediaInfo {
    pub path: String,
    pub size_bytes: u64,
    pub container: String,
    pub duration_secs: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bitrate_kbps: Option<u64>,
    pub keyframes: Option<usize>,
    pub streams: Vec<MediaStreamInfo>,
    pub parser: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KeyframePoint {
    pub index: usize,
    pub time_secs: f64,
    pub time_hms: String,
    pub offset: Option<u64>,
}

/// 统一字幕/逐字稿片段（供 highlights 与 transcribe 复用）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SubtitleCue {
    pub start_secs: f64,
    pub end_secs: f64,
    pub text: String,
}

/// 高光候选切片区间。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HighlightCandidate {
    pub rank: usize,
    pub start_secs: f64,
    pub end_secs: f64,
    pub duration_secs: f64,
    pub start_hms: String,
    pub end_hms: String,
    pub score: f64,
    pub danmaku_count: u32,
    pub danmaku_ratio: f64,
    pub paid_count: u32,
    pub subtitle_hits: usize,
    pub top_danmaku: Vec<String>,
    pub subtitle_excerpt: String,
    pub reasons: Vec<String>,
    pub clip_command: String,
}

pub async fn run(args: MediaArgs, ctx: &CreatorContext) -> AppResult<CommandOutput> {
    Box::pin(run_inner(args, ctx)).await
}

async fn run_inner(args: MediaArgs, ctx: &CreatorContext) -> AppResult<CommandOutput> {
    match args.action {
        MediaAction::Info { file, pure_rust } => {
            let path = expand_path(file);
            ensure_input_file(&path)?;
            let info = if !pure_rust {
                match probe_media_ffprobe(&path).await {
                    Ok(info) => info,
                    Err(_) => probe_media_pure_rust(&path)?,
                }
            } else {
                probe_media_pure_rust(&path)?
            };
            let dur_str = info
                .duration_secs
                .map(|d| format!("{:.2}s ({})", d, format_hms(d, false)))
                .unwrap_or_else(|| "未知".into());
            let res_str = match (info.width, info.height) {
                (Some(w), Some(h)) => format!("{w}x{h}"),
                _ => "未知".into(),
            };
            let stream_desc: Vec<String> = info
                .streams
                .iter()
                .map(|s| format!("{}:{}", s.kind, s.codec))
                .collect();
            let human = format!(
                "文件: {} ({})\n容器: {} | 时长: {} | 分辨率: {} | 解析器: {}\n轨道: {}",
                info.path,
                format_bytes(info.size_bytes),
                info.container,
                dur_str,
                res_str,
                info.parser,
                if stream_desc.is_empty() {
                    "-".to_string()
                } else {
                    stream_desc.join(", ")
                }
            );
            Ok((serde_json::to_value(&info).unwrap_or_default(), human))
        }
        MediaAction::Repair {
            input,
            output,
            use_ffmpeg,
        } => {
            let input = expand_path(input);
            ensure_input_file(&input)?;
            let out_path = output
                .map(expand_path)
                .unwrap_or_else(|| default_repaired_path(&input));
            ensure_distinct_paths(&input, &out_path)?;

            let ext = file_ext_lower(&input);
            let engine = if !use_ffmpeg && ext == "flv" {
                "pure-rust-flv-fix"
            } else if !use_ffmpeg && ext == "ts" {
                "pure-rust-ts-sync"
            } else {
                "ffmpeg"
            };
            if let Some(out) = ctx.check_write_gate(
                "media.repair",
                &out_path.display().to_string(),
                false,
                json!({
                    "input": input.display().to_string(),
                    "output": out_path.display().to_string(),
                    "engine": engine,
                }),
            )? {
                return Ok(out);
            }

            let stats = match engine {
                "pure-rust-flv-fix" => match repair_flv_pure_rust(&input, &out_path).await {
                    Ok(s) => s,
                    Err(e) if ffmpeg_status().await.available => {
                        run_ffmpeg_repair(&input, &out_path).await?;
                        json!({
                            "engine": "ffmpeg-fallback",
                            "pure_rust_error": e.to_string(),
                        })
                    }
                    Err(e) => return Err(e),
                },
                "pure-rust-ts-sync" => repair_ts_pure_rust(&input, &out_path)?,
                _ => {
                    run_ffmpeg_repair(&input, &out_path).await?;
                    json!({ "engine": "ffmpeg" })
                }
            };
            let out_size = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
            let data = json!({
                "repaired": true,
                "input": input.display().to_string(),
                "output": out_path.display().to_string(),
                "output_bytes": out_size,
                "details": stats,
            });
            let human = format!(
                "媒体修复完成: {} -> {} ({})",
                input.display(),
                out_path.display(),
                format_bytes(out_size)
            );
            Ok((data, human))
        }
        MediaAction::Remux { input, output } => {
            let input = expand_path(input);
            let output = expand_path(output);
            ensure_input_file(&input)?;
            ensure_distinct_paths(&input, &output)?;
            if let Some(out) = ctx.check_write_gate(
                "media.remux",
                &output.display().to_string(),
                false,
                json!({ "input": input.display().to_string(), "output": output.display().to_string() }),
            )? {
                return Ok(out);
            }
            ensure_parent_dir(&output)?;
            let mut args = vec![
                "-y".to_string(),
                "-i".to_string(),
                safe_ffmpeg_path_arg(&input).to_string_lossy().into_owned(),
                "-c".to_string(),
                "copy".to_string(),
            ];
            if file_ext_lower(&output) == "mp4" {
                args.push("-movflags".into());
                args.push("+faststart".into());
            }
            args.push(safe_ffmpeg_path_arg(&output).to_string_lossy().into_owned());
            run_ffmpeg_args(&args).await?;
            let size = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
            Ok((
                json!({ "input": input.display().to_string(), "output": output.display().to_string(), "output_bytes": size }),
                format!("转封装完成: {} ({})", output.display(), format_bytes(size)),
            ))
        }
        MediaAction::Clip {
            input,
            start,
            end,
            output,
            reencode,
        } => {
            let input = expand_path(input);
            let output = expand_path(output);
            ensure_input_file(&input)?;
            ensure_distinct_paths(&input, &output)?;
            let start_s = parse_time_to_secs(&start)?;
            let end_s = parse_time_to_secs(&end)?;
            if end_s <= start_s {
                bail!(AppError::Custom(format!(
                    "[INVALID_ARGUMENT] 结束时间 ({end}) 必须大于起始时间 ({start})"
                )));
            }
            let duration_s = end_s - start_s;
            if let Some(out) = ctx.check_write_gate(
                "media.clip",
                &output.display().to_string(),
                false,
                json!({
                    "input": input.display().to_string(),
                    "output": output.display().to_string(),
                    "start_secs": start_s,
                    "end_secs": end_s,
                    "duration_secs": duration_s,
                    "reencode": reencode,
                }),
            )? {
                return Ok(out);
            }
            ensure_parent_dir(&output)?;
            let mut args = vec![
                "-y".into(),
                "-ss".into(),
                format!("{start_s:.3}"),
                "-i".into(),
                safe_ffmpeg_path_arg(&input).to_string_lossy().into_owned(),
                "-t".into(),
                format!("{duration_s:.3}"),
            ];
            if reencode {
                args.extend(["-c:v".into(), "libx264".into(), "-c:a".into(), "aac".into()]);
            } else {
                args.extend(["-c".into(), "copy".into()]);
            }
            args.push(safe_ffmpeg_path_arg(&output).to_string_lossy().into_owned());
            run_ffmpeg_args(&args).await?;
            let size = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
            Ok((
                json!({
                    "input": input.display().to_string(),
                    "output": output.display().to_string(),
                    "start_secs": start_s,
                    "end_secs": end_s,
                    "duration_secs": duration_s,
                    "output_bytes": size,
                }),
                format!(
                    "裁剪完成: {} [{} -> {}] ({})",
                    output.display(),
                    format_hms(start_s, true),
                    format_hms(end_s, true),
                    format_bytes(size)
                ),
            ))
        }
        MediaAction::Split {
            input,
            segment_time,
            output_dir,
            prefix,
        } => {
            let input = expand_path(input);
            ensure_input_file(&input)?;
            let seg_dur = parse_duration_flexible(&segment_time)?;
            if seg_dur.is_zero() {
                bail!(AppError::Custom("[INVALID_ARGUMENT] --segment-time 必须大于 0".into()));
            }
            let out_dir = output_dir
                .map(expand_path)
                .unwrap_or_else(|| input.parent().unwrap_or_else(|| Path::new(".")).to_path_buf());
            let (stem, ext, pattern) = build_split_pattern(&out_dir, &input, prefix.as_deref())?;

            if let Some(out) = ctx.check_write_gate(
                "media.split",
                &pattern.display().to_string(),
                false,
                json!({
                    "input": input.display().to_string(),
                    "segment_secs": seg_dur.as_secs_f64(),
                    "pattern": pattern.display().to_string(),
                }),
            )? {
                return Ok(out);
            }
            std::fs::create_dir_all(&out_dir)
                .map_err(|e| AppError::Custom(format!("创建分段输出目录失败: {e}")))?;
            let args = vec![
                "-y".into(),
                "-i".into(),
                safe_ffmpeg_path_arg(&input).to_string_lossy().into_owned(),
                "-c".into(),
                "copy".into(),
                "-f".into(),
                "segment".into(),
                "-segment_time".into(),
                format!("{:.3}", seg_dur.as_secs_f64()),
                "-reset_timestamps".into(),
                "1".into(),
                safe_ffmpeg_path_arg(&pattern).to_string_lossy().into_owned(),
            ];
            run_ffmpeg_args(&args).await?;
            let mut produced: Vec<String> = std::fs::read_dir(&out_dir)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(&format!("{stem}_")) && n.ends_with(&format!(".{ext}")))
                })
                .map(|p| p.display().to_string())
                .collect();
            produced.sort();
            Ok((
                json!({
                    "input": input.display().to_string(),
                    "segment_secs": seg_dur.as_secs_f64(),
                    "outputs": produced,
                    "count": produced.len(),
                }),
                format!("分段完成：生成 {} 个文件于 {}", produced.len(), out_dir.display()),
            ))
        }
        MediaAction::Concat { inputs, output } => {
            if inputs.len() < 2 {
                bail!(AppError::Custom("[INVALID_ARGUMENT] concat 至少需要 2 个输入文件".into()));
            }
            let expanded: Vec<PathBuf> = inputs.into_iter().map(expand_path).collect();
            let output = expand_path(output);
            let mut concat_lines = Vec::with_capacity(expanded.len());
            for p in &expanded {
                ensure_input_file(p)?;
                ensure_distinct_paths(p, &output)?;
                concat_lines.push(format_ffmpeg_concat_entry(p)?);
            }
            if let Some(out) = ctx.check_write_gate(
                "media.concat",
                &output.display().to_string(),
                false,
                json!({
                    "inputs": expanded.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                    "output": output.display().to_string(),
                }),
            )? {
                return Ok(out);
            }
            ensure_parent_dir(&output)?;
            let mut list_file = tempfile::Builder::new()
                .prefix("biliup_concat_")
                .suffix(".txt")
                .tempfile()
                .map_err(|e| AppError::Custom(format!("创建临时 concat 清单失败: {e}")))?;
            for line in &concat_lines {
                writeln!(list_file, "{line}")
                    .map_err(|e| AppError::Custom(format!("写入 concat 清单失败: {e}")))?;
            }
            list_file
                .flush()
                .map_err(|e| AppError::Custom(format!("刷新 concat 清单失败: {e}")))?;
            // 先关闭写入句柄再交给 FFmpeg，避免 Windows 文件锁冲突，同时保留临时文件至退出作用域。
            let temp_list_path = list_file.into_temp_path();
            let args = vec![
                "-y".into(),
                "-f".into(),
                "concat".into(),
                "-safe".into(),
                "0".into(),
                "-i".into(),
                safe_ffmpeg_path_arg(&temp_list_path)
                    .to_string_lossy()
                    .into_owned(),
                "-c".into(),
                "copy".into(),
                safe_ffmpeg_path_arg(&output).to_string_lossy().into_owned(),
            ];
            run_ffmpeg_args(&args).await?;
            drop(temp_list_path);
            let size = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
            Ok((
                json!({
                    "inputs_count": expanded.len(),
                    "output": output.display().to_string(),
                    "output_bytes": size,
                }),
                format!(
                    "已无损合并 {} 个文件 -> {} ({})",
                    expanded.len(),
                    output.display(),
                    format_bytes(size)
                ),
            ))
        }
        MediaAction::ExtractAudio {
            input,
            output,
            codec,
        } => {
            let input = expand_path(input);
            let output = expand_path(output);
            ensure_input_file(&input)?;
            ensure_distinct_paths(&input, &output)?;
            if let Some(out) = ctx.check_write_gate(
                "media.extract-audio",
                &output.display().to_string(),
                false,
                json!({
                    "input": input.display().to_string(),
                    "output": output.display().to_string(),
                    "codec": codec,
                }),
            )? {
                return Ok(out);
            }
            ensure_parent_dir(&output)?;
            let args = vec![
                "-y".into(),
                "-i".into(),
                safe_ffmpeg_path_arg(&input).to_string_lossy().into_owned(),
                "-vn".into(),
                "-c:a".into(),
                codec.clone(),
                safe_ffmpeg_path_arg(&output).to_string_lossy().into_owned(),
            ];
            run_ffmpeg_args(&args).await?;
            let size = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
            Ok((
                json!({ "output": output.display().to_string(), "codec": codec, "output_bytes": size }),
                format!("音频提取完成: {} ({})", output.display(), format_bytes(size)),
            ))
        }
        MediaAction::Mux {
            video,
            audio,
            output,
            use_ffmpeg,
        } => {
            let video = expand_path(video);
            let audio = expand_path(audio);
            let output = expand_path(output);
            ensure_input_file(&video)?;
            ensure_input_file(&audio)?;
            ensure_distinct_paths(&video, &output)?;
            ensure_distinct_paths(&audio, &output)?;
            let can_pure_rust = !use_ffmpeg
                && matches!(file_ext_lower(&output).as_str(), "mp4" | "m4v" | "mov")
                && is_isobmff_file(&video)
                && is_isobmff_file(&audio);
            let engine = if can_pure_rust {
                "pure-rust-isobmff"
            } else {
                "ffmpeg"
            };
            if let Some(out) = ctx.check_write_gate(
                "media.mux",
                &output.display().to_string(),
                false,
                json!({
                    "video": video.display().to_string(),
                    "audio": audio.display().to_string(),
                    "output": output.display().to_string(),
                    "engine": engine,
                }),
            )? {
                return Ok(out);
            }
            ensure_parent_dir(&output)?;
            let actual_engine = if can_pure_rust {
                let v = video.clone();
                let a = audio.clone();
                let o = output.clone();
                let pure_res =
                    tokio::task::spawn_blocking(move || mux_isobmff_tracks(&v, &a, &o))
                        .await
                        .map_err(|e| AppError::Custom(format!("纯 Rust 混流任务异常: {e}")))?;
                match pure_res {
                    Ok(()) => "pure-rust-isobmff",
                    Err(e) if ffmpeg_status().await.available => {
                        let args = vec![
                            "-y".into(),
                            "-i".into(),
                            safe_ffmpeg_path_arg(&video).to_string_lossy().into_owned(),
                            "-i".into(),
                            safe_ffmpeg_path_arg(&audio).to_string_lossy().into_owned(),
                            "-c".into(),
                            "copy".into(),
                            safe_ffmpeg_path_arg(&output).to_string_lossy().into_owned(),
                        ];
                        run_ffmpeg_args(&args).await?;
                        tracing::warn!(error = %e, "纯 Rust 混流回退至 FFmpeg");
                        "ffmpeg-fallback"
                    }
                    Err(e) => bail!(AppError::Custom(format!("纯 Rust ISO-BMFF 混流失败: {e}"))),
                }
            } else {
                let args = vec![
                    "-y".into(),
                    "-i".into(),
                    safe_ffmpeg_path_arg(&video).to_string_lossy().into_owned(),
                    "-i".into(),
                    safe_ffmpeg_path_arg(&audio).to_string_lossy().into_owned(),
                    "-c".into(),
                    "copy".into(),
                    safe_ffmpeg_path_arg(&output).to_string_lossy().into_owned(),
                ];
                run_ffmpeg_args(&args).await?;
                "ffmpeg"
            };
            let size = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
            Ok((
                json!({
                    "output": output.display().to_string(),
                    "engine": actual_engine,
                    "output_bytes": size,
                }),
                format!(
                    "混流完成 ({actual_engine}): {} ({})",
                    output.display(),
                    format_bytes(size)
                ),
            ))
        }
        MediaAction::Keyframes {
            input,
            limit,
            pure_rust,
        } => {
            let input = expand_path(input);
            ensure_input_file(&input)?;
            let limit = limit.clamp(1, 50_000);
            let (mut points, parser) = match extract_keyframes_pure_rust(&input) {
                Ok(pts) if !pts.is_empty() || pure_rust => (pts, "pure-rust"),
                _ => {
                    if pure_rust {
                        (Vec::new(), "pure-rust")
                    } else {
                        (extract_keyframes_ffprobe(&input).await?, "ffprobe")
                    }
                }
            };
            let total = points.len();
            points.truncate(limit);
            let human = if points.is_empty() {
                format!("未在 {} 中检测到关键帧", input.display())
            } else {
                let mut lines = vec![format!(
                    "关键帧列表（共 {total} 个，展示前 {} 个，解析器: {parser}）:",
                    points.len()
                )];
                for pt in &points {
                    lines.push(format!(
                        "  #{} {} ({:.3}s){}",
                        pt.index,
                        pt.time_hms,
                        pt.time_secs,
                        pt.offset
                            .map(|o| format!(" @ byte {o}"))
                            .unwrap_or_default()
                    ));
                }
                lines.join("\n")
            };
            Ok((
                json!({
                    "input": input.display().to_string(),
                    "parser": parser,
                    "total": total,
                    "items": points,
                }),
                human,
            ))
        }
        MediaAction::Thumbnail {
            input,
            at,
            output,
            width,
        } => {
            let input = expand_path(input);
            let output = expand_path(output);
            ensure_input_file(&input)?;
            let at_secs = parse_time_to_secs(&at)?;
            if let Some(out) = ctx.check_write_gate(
                "media.thumbnail",
                &output.display().to_string(),
                false,
                json!({
                    "input": input.display().to_string(),
                    "at_secs": at_secs,
                    "output": output.display().to_string(),
                    "width": width,
                }),
            )? {
                return Ok(out);
            }
            ensure_parent_dir(&output)?;
            let mut args = vec![
                "-y".into(),
                "-ss".into(),
                format!("{at_secs:.3}"),
                "-i".into(),
                safe_ffmpeg_path_arg(&input).to_string_lossy().into_owned(),
                "-frames:v".into(),
                "1".into(),
            ];
            if let Some(w) = width.filter(|&w| w > 0) {
                args.extend(["-vf".into(), format!("scale={w}:-2")]);
            }
            args.extend([
                "-q:v".into(),
                "2".into(),
                safe_ffmpeg_path_arg(&output).to_string_lossy().into_owned(),
            ]);
            run_ffmpeg_args(&args).await?;
            let size = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
            Ok((
                json!({
                    "output": output.display().to_string(),
                    "at_secs": at_secs,
                    "output_bytes": size,
                }),
                format!(
                    "已截取缩略图 ({}) -> {} ({})",
                    format_hms(at_secs, true),
                    output.display(),
                    format_bytes(size)
                ),
            ))
        }
        MediaAction::RenderDanmaku {
            video,
            danmaku,
            output,
            width,
            height,
            font_size,
            opacity,
        } => {
            let video = expand_path(video);
            let danmaku = expand_path(danmaku);
            let output = expand_path(output);
            ensure_input_file(&video)?;
            ensure_input_file(&danmaku)?;
            ensure_distinct_paths(&video, &output)?;
            ensure_distinct_paths(&danmaku, &output)?;
            let is_xml = file_ext_lower(&danmaku) == "xml";
            if let Some(out) = ctx.check_write_gate(
                "media.render-danmaku",
                &output.display().to_string(),
                false,
                json!({
                    "video": video.display().to_string(),
                    "danmaku": danmaku.display().to_string(),
                    "convert_xml_to_ass": is_xml,
                    "output": output.display().to_string(),
                    "width": width,
                    "height": height,
                    "font_size": font_size,
                    "opacity": opacity,
                }),
            )? {
                return Ok(out);
            }
            ensure_parent_dir(&output)?;
            let abs_video = absolutize_existing_path(&video)?;
            let abs_output = absolutize_output_path(&output)?;

            let temp_dir = tempfile::tempdir()
                .map_err(|e| AppError::Custom(format!("创建临时目录失败: {e}")))?;
            let target_ass = temp_dir.path().join("danmaku.ass");
            let xml_stats = if is_xml {
                let mut opts = ConvertOptions {
                    width: width.clamp(1, 16384),
                    height: height.clamp(1, 16384),
                    font_size: font_size.clamp(8, 256),
                    opacity: (opacity.clamp(0.05, 1.0) * 255.0).round() as u8,
                    ..Default::default()
                };
                if render_fonts_dir().is_some() {
                    opts.font_name = "Noto Sans CJK SC".to_string();
                }
                let xml_in = danmaku.clone();
                let ass_out = target_ass.clone();
                let stats = tokio::task::spawn_blocking(move || {
                    convert_xml_to_ass(&xml_in, &ass_out, &opts)
                })
                .await
                .map_err(|e| AppError::Custom(format!("弹幕 XML->ASS 线程异常: {e}")))?
                .map_err(|e| AppError::Custom(format!("内置 danmaku-factory 转换 XML 失败: {e}")))?;
                Some(stats)
            } else {
                std::fs::copy(&danmaku, &target_ass)
                    .map_err(|e| AppError::Custom(format!("复制弹幕 ASS 至临时目录失败: {e}")))?;
                None
            };

            let vf = if let Some(fonts_dir) = render_fonts_dir() {
                format!(
                    "ass=danmaku.ass:fontsdir={}",
                    escape_ffmpeg_filter_path(&fonts_dir)
                )
            } else {
                "ass=danmaku.ass".to_string()
            };
            let args = vec![
                "-y".into(),
                "-i".into(),
                safe_ffmpeg_path_arg(&abs_video)
                    .to_string_lossy()
                    .into_owned(),
                "-vf".into(),
                vf,
                "-c:v".into(),
                "libx264".into(),
                "-c:a".into(),
                "copy".into(),
                safe_ffmpeg_path_arg(&abs_output)
                    .to_string_lossy()
                    .into_owned(),
            ];
            run_ffmpeg_args_in_dir(&args, Some(temp_dir.path())).await?;
            let size = std::fs::metadata(&abs_output).map(|m| m.len()).unwrap_or(0);
            Ok((
                json!({
                    "output": output.display().to_string(),
                    "output_bytes": size,
                    "converted_from_xml": is_xml,
                    "danmaku_stats": xml_stats,
                }),
                format!(
                    "弹幕压制完成: {} ({})",
                    output.display(),
                    format_bytes(size)
                ),
            ))
        }
        MediaAction::Transcribe {
            input,
            output,
            format,
            language,
            model,
            base_url,
            api_key,
            prompt,
            allow_private_endpoint,
        } => {
            let input = expand_path(input);
            ensure_input_file(&input)?;
            let bridge = ctx.service_bridge()?;
            let cfg = bridge.get_config().await.unwrap_or_default();
            let auto_clip = cfg.auto_clip.as_ref();

            let cli_base_url = base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let cfg_base_url = auto_clip.and_then(|ac| ac.asr_base_url());
            let base_url_overrides_origin = cli_base_url
                .as_deref()
                .is_some_and(|cli_u| !cfg_base_url.is_some_and(|cfg_u| same_endpoint_origin(cli_u, cfg_u)));

            let resolved_base_url = cli_base_url
                .or_else(|| cfg_base_url.map(str::to_string))
                .ok_or_else(|| {
                    AppError::Custom(
                        "[MISSING_INPUT] 未配置语音转写接口地址（OpenAI 兼容 `/v1`）：\n\
                         请通过以下任一方式配置后重试：\n\
                         1. `biliup config set auto_clip.base_url https://api.openai.com/v1`\n\
                         2. `biliup config set auto_clip.asr_model whisper-1`\n\
                         3. 环境变量 `BILIUP_AUTO_CLIP_ASR_API_KEY`（或 `OPENAI_API_KEY`）\n\
                         4. 命令行直接传入 `--base-url <url> --api-key <key> --model whisper-1`"
                            .to_string(),
                    )
                })?;

            validate_asr_endpoint_url(&resolved_base_url, allow_private_endpoint).await?;

            let explicit_key = api_key
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let resolved_key = if explicit_key.is_some() {
                explicit_key
            } else if base_url_overrides_origin {
                if !allow_private_endpoint {
                    bail!(AppError::Custom(
                        "[INVALID_ARGUMENT] `--base-url` 显式覆盖了配置文件中的接口来源，为防止 API Key 跨源泄漏，已禁止自动读取配置文件或环境变量中的 API Key；请显式传入 `--api-key <KEY>`（若是免鉴权本机/私网 Whisper 服务请同时传入 `--allow-private-endpoint`）"
                            .to_string()
                    ));
                }
                None
            } else {
                auto_clip
                    .and_then(|ac| ac.asr_key())
                    .or_else(|| std::env::var(ASR_API_KEY_ENV).ok().filter(|s| !s.trim().is_empty()))
                    .or_else(|| std::env::var(API_KEY_ENV).ok().filter(|s| !s.trim().is_empty()))
                    .or_else(|| std::env::var("OPENAI_API_KEY").ok().filter(|s| !s.trim().is_empty()))
            };

            let resolved_model = model
                .filter(|s| !s.trim().is_empty())
                .or_else(|| auto_clip.and_then(|ac| ac.asr_model.clone()))
                .unwrap_or_else(|| "whisper-1".to_string());
            let resolved_lang = language
                .filter(|s| !s.trim().is_empty())
                .or_else(|| auto_clip.and_then(|ac| ac.asr_language.clone()));
            let resolved_prompt = prompt
                .filter(|s| !s.trim().is_empty())
                .or_else(|| auto_clip.and_then(|ac| ac.asr_prompt.clone()));

            if let Some(out) = ctx.check_write_gate(
                "media.transcribe",
                &input.display().to_string(),
                false,
                json!({
                    "input": input.display().to_string(),
                    "base_url": resolved_base_url,
                    "model": resolved_model,
                    "has_api_key": resolved_key.is_some(),
                    "format": format!("{format:?}").to_lowercase(),
                    "output": output.as_ref().map(|p| p.display().to_string()),
                }),
            )? {
                return Ok(out);
            }

            let temp_dir = tempfile::tempdir()
                .map_err(|e| AppError::Custom(format!("创建临时音频目录失败: {e}")))?;
            let (audio_path, mime) = prepare_audio_for_asr(&input, temp_dir.path()).await?;
            let bytes = std::fs::read(&audio_path)
                .map_err(|e| AppError::Custom(format!("读取音频文件失败: {e}")))?;
            let audio_file = AudioFile {
                bytes,
                file_name: audio_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("audio.mp3")
                    .to_string(),
                mime,
            };

            let endpoint = Endpoint::new(&resolved_base_url, &resolved_model).with_key(resolved_key);
            let client = ModelClient::new(ClientOptions::default());
            let transcript = client
                .transcribe(
                    &endpoint,
                    &audio_file,
                    &TranscribeOptions {
                        language: resolved_lang,
                        prompt: resolved_prompt,
                    },
                )
                .await
                .map_err(|e| AppError::Custom(format!("语音转写调用失败: {e}")))?;

            let segments: Vec<TranscriptSegment> = transcript.segments.unwrap_or_default();
            let formatted = format_transcript(&transcript.text, &segments, format)?;
            if let Some(out_path) = output.as_ref().map(|p| expand_path(p.clone())) {
                write_atomic_file(&out_path, formatted.as_bytes(), false)?;
            }
            let data = json!({
                "input": input.display().to_string(),
                "model": resolved_model,
                "format": format!("{format:?}").to_lowercase(),
                "output": output.as_ref().map(|p| p.display().to_string()),
                "text": transcript.text,
                "segments": segments,
            });
            let human = if let Some(out_path) = output {
                format!(
                    "语音转写完成（共 {} 句）-> {}",
                    segments.len(),
                    out_path.display()
                )
            } else {
                formatted
            };
            Ok((data, human))
        }
        MediaAction::Highlights {
            input,
            subtitle,
            top,
            bucket_secs,
            min_duration,
            max_duration,
            pad_before,
            pad_after,
        } => {
            let input = expand_path(input);
            ensure_input_file(&input)?;
            let is_xml_input = file_ext_lower(&input) == "xml";
            let danmaku_path = if is_xml_input {
                Some(input.clone())
            } else {
                let sibling_xml = input.with_extension("xml");
                sibling_xml.is_file().then_some(sibling_xml)
            };
            let subtitle_path = subtitle.map(expand_path).or_else(|| {
                let sibling_srt = input.with_extension("srt");
                if sibling_srt.is_file() {
                    return Some(sibling_srt);
                }
                let sibling_json = input.with_extension("json");
                sibling_json.is_file().then_some(sibling_json)
            });

            let danmaku_bytes = match &danmaku_path {
                Some(p) => Some(
                    std::fs::read(p)
                        .map_err(|e| AppError::Custom(format!("读取弹幕文件 {} 失败: {e}", p.display())))?,
                ),
                None => None,
            };
            let cues = match &subtitle_path {
                Some(p) => parse_subtitle_file(p)?,
                None => Vec::new(),
            };
            if danmaku_bytes.is_none() && cues.is_empty() {
                bail!(AppError::Custom(format!(
                    "[MISSING_INPUT] 未找到弹幕 XML（{} 同名 .xml）也未提供 --subtitle 字幕文件，无法计算高光区间",
                    input.display()
                )));
            }

            let clip_source_label = if is_xml_input {
                "<video_file>".to_string()
            } else {
                input.display().to_string()
            };
            let candidates = compute_highlights(
                danmaku_bytes.as_deref(),
                &cues,
                &HighlightParams {
                    top: top.clamp(1, 50),
                    bucket_secs: bucket_secs.clamp(5, 120),
                    min_duration_secs: min_duration.max(5),
                    max_duration_secs: max_duration.max(min_duration.max(5)),
                    pad_before_secs: pad_before,
                    pad_after_secs: pad_after,
                    video_source: clip_source_label,
                },
            );

            let human = if candidates.is_empty() {
                "未检测到明显高光区间".to_string()
            } else {
                let mut lines = vec![format!("高光候选区间（Top {}）:", candidates.len())];
                for c in &candidates {
                    lines.push(format!(
                        "#{} [{} -> {}] ({:.0}s) 得分={:.1} | 弹幕={} (x{:.1}) | 字幕命中={}\n   理由: {}\n   切片命令: {}",
                        c.rank,
                        c.start_hms,
                        c.end_hms,
                        c.duration_secs,
                        c.score,
                        c.danmaku_count,
                        c.danmaku_ratio,
                        c.subtitle_hits,
                        c.reasons.join("; "),
                        c.clip_command
                    ));
                }
                lines.join("\n")
            };
            Ok((
                json!({
                    "input": input.display().to_string(),
                    "danmaku_file": danmaku_path.map(|p| p.display().to_string()),
                    "subtitle_file": subtitle_path.map(|p| p.display().to_string()),
                    "total": candidates.len(),
                    "items": candidates,
                }),
                human,
            ))
        }
    }
}

// =============================================================================
// 纯 Rust 媒体头解析（FLV / MP4 ISO-BMFF / MPEG-TS）
// =============================================================================

/// 纯 Rust 解析媒体文件（支持 FLV、MP4/fMP4/MOV、MPEG-TS），在缺少 `ffprobe` 或移动端下无缝回退。
pub fn probe_media_pure_rust(path: &Path) -> AppResult<MediaInfo> {
    let meta = std::fs::metadata(path)
        .map_err(|e| AppError::Custom(format!("读取文件元数据失败 {}: {e}", path.display())))?;
    let size_bytes = meta.len();
    let mut file = File::open(path)
        .map_err(|e| AppError::Custom(format!("打开媒体文件失败 {}: {e}", path.display())))?;
    let mut magic = [0u8; 16];
    let n = file
        .read(&mut magic)
        .map_err(|e| AppError::Custom(format!("读取文件头失败: {e}")))?;
    file.seek(SeekFrom::Start(0)).ok();

    if n >= 9 && &magic[0..3] == b"FLV" {
        return probe_flv_pure_rust(path, &mut file, size_bytes);
    }
    if n >= 8
        && matches!(
            &magic[4..8],
            b"ftyp" | b"styp" | b"moov" | b"moof" | b"mdat" | b"free" | b"wide" | b"skip"
        )
    {
        return probe_mp4_pure_rust(path, &mut file, size_bytes);
    }
    if n >= 1 && magic[0] == 0x47 && (size_bytes >= 188) {
        return probe_ts_pure_rust(path, &mut file, size_bytes);
    }
    bail!(AppError::Custom(format!(
        "纯 Rust 解析器不支持该文件格式（非 FLV/MP4/TS），请安装 ffprobe/FFmpeg: {}",
        path.display()
    )));
}

fn probe_flv_pure_rust(path: &Path, file: &mut File, size_bytes: u64) -> AppResult<MediaInfo> {
    let mut reader = BufReader::new(file);
    let mut hdr = [0u8; 9];
    reader
        .read_exact(&mut hdr)
        .map_err(|e| AppError::Custom(format!("读取 FLV 头失败: {e}")))?;
    let flags = hdr[4];
    let has_audio = (flags & 0x04) != 0;
    let has_video = (flags & 0x01) != 0;
    let data_offset = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as u64;
    if data_offset < 9 || data_offset > size_bytes {
        bail!(AppError::Custom("FLV 文件头 data_offset 无效".into()));
    }
    reader.seek(SeekFrom::Start(data_offset)).ok();

    let mut prev_size = [0u8; 4];
    if reader.read_exact(&mut prev_size).is_err() {
        return Ok(MediaInfo {
            path: path.display().to_string(),
            size_bytes,
            container: "flv".into(),
            duration_secs: None,
            width: None,
            height: None,
            bitrate_kbps: None,
            keyframes: Some(0),
            streams: Vec::new(),
            parser: "pure-rust-flv".into(),
        });
    }

    let mut min_ts: Option<u32> = None;
    let mut max_ts: u32 = 0;
    let mut video_codec: Option<String> = None;
    let mut audio_codec: Option<String> = None;
    let mut keyframes = 0usize;
    let mut meta_duration: Option<f64> = None;
    let mut meta_width: Option<u32> = None;
    let mut meta_height: Option<u32> = None;
    let mut meta_fps: Option<f64> = None;
    let mut meta_vbitrate: Option<u64> = None;
    let mut meta_abitrate: Option<u64> = None;

    let mut pos = data_offset + 4;
    let mut tag_hdr = [0u8; TAG_HEADER_SIZE];
    while pos + (TAG_HEADER_SIZE + PREV_TAG_SIZE_FIELD_SIZE) as u64 <= size_bytes {
        if reader.read_exact(&mut tag_hdr).is_err() {
            break;
        }
        let Ok(parsed) = parse_tag_header_bytes(tag_hdr) else {
            break;
        };
        let data_size = parsed.data_size as u64;
        if pos + TAG_HEADER_SIZE as u64 + data_size > size_bytes {
            break;
        }

        match parsed.tag_type {
            FlvTagType::ScriptData => {
                if data_size <= 1024 * 1024 {
                    let mut payload = vec![0u8; data_size as usize];
                    if reader.read_exact(&mut payload).is_ok() {
                        parse_flv_amf0_metadata(
                            &payload,
                            &mut meta_duration,
                            &mut meta_width,
                            &mut meta_height,
                            &mut meta_fps,
                            &mut meta_vbitrate,
                            &mut meta_abitrate,
                        );
                    }
                } else {
                    let _ = reader.seek(SeekFrom::Current(data_size as i64));
                }
            }
            FlvTagType::Video => {
                min_ts = Some(min_ts.map_or(parsed.timestamp_ms, |m| m.min(parsed.timestamp_ms)));
                max_ts = max_ts.max(parsed.timestamp_ms);
                let peek_len = data_size.min(8) as usize;
                let mut peek = [0u8; 8];
                if peek_len > 0 && reader.read_exact(&mut peek[..peek_len]).is_ok() {
                    let first = peek[0];
                    let enhanced = (first & 0x80) != 0;
                    if enhanced {
                        let frame_type = (first >> 4) & 0x07;
                        if frame_type == 1 && (first & 0x0F) != 0 {
                            keyframes += 1;
                        }
                        if video_codec.is_none() && peek_len >= 5 {
                            video_codec = Some(
                                String::from_utf8_lossy(&peek[1..5])
                                    .trim()
                                    .to_ascii_uppercase(),
                            );
                        }
                    } else {
                        let frame_type = (first >> 4) & 0x0F;
                        let codec_id = first & 0x0F;
                        if frame_type == 1 && (peek_len < 2 || peek[1] != 0) {
                            keyframes += 1;
                        }
                        if video_codec.is_none() {
                            video_codec = Some(
                                match codec_id {
                                    7 => "AVC/H.264",
                                    12 => "HEVC/H.265",
                                    4 | 5 => "VP6",
                                    2 => "H.263",
                                    _ => "VIDEO",
                                }
                                .to_string(),
                            );
                        }
                    }
                }
                let rem = data_size.saturating_sub(peek_len as u64);
                if rem > 0 {
                    let _ = reader.seek(SeekFrom::Current(rem as i64));
                }
            }
            FlvTagType::Audio => {
                min_ts = Some(min_ts.map_or(parsed.timestamp_ms, |m| m.min(parsed.timestamp_ms)));
                max_ts = max_ts.max(parsed.timestamp_ms);
                if data_size > 0 {
                    let mut b0 = [0u8; 1];
                    if reader.read_exact(&mut b0).is_ok() && audio_codec.is_none() {
                        let sound_fmt = (b0[0] >> 4) & 0x0F;
                        audio_codec = Some(
                            match sound_fmt {
                                10 => "AAC",
                                2 => "MP3",
                                13 => "Opus",
                                0 | 3 => "PCM",
                                _ => "AUDIO",
                            }
                            .to_string(),
                        );
                    }
                    if data_size > 1 {
                        let _ = reader.seek(SeekFrom::Current((data_size - 1) as i64));
                    }
                }
            }
            FlvTagType::Unknown(_) => {
                let _ = reader.seek(SeekFrom::Current(data_size as i64));
            }
        }

        if reader.read_exact(&mut prev_size).is_err() {
            break;
        }
        pos += (TAG_HEADER_SIZE + PREV_TAG_SIZE_FIELD_SIZE) as u64 + data_size;
    }

    let duration_secs = meta_duration.filter(|d| d.is_finite() && *d > 0.0).or_else(|| {
        min_ts.map(|min| max_ts.saturating_sub(min) as f64 / 1000.0)
    });
    let mut streams = Vec::new();
    if has_video || video_codec.is_some() {
        streams.push(MediaStreamInfo {
            kind: "video".into(),
            codec: video_codec.unwrap_or_else(|| "unknown".into()),
            width: meta_width,
            height: meta_height,
            fps: meta_fps,
            bitrate_kbps: meta_vbitrate,
            sample_rate: None,
            channels: None,
        });
    }
    if has_audio || audio_codec.is_some() {
        streams.push(MediaStreamInfo {
            kind: "audio".into(),
            codec: audio_codec.unwrap_or_else(|| "unknown".into()),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: meta_abitrate,
            sample_rate: None,
            channels: None,
        });
    }
    let bitrate_kbps = duration_secs
        .filter(|&d| d > 0.1)
        .map(|d| ((size_bytes as f64 * 8.0) / d / 1000.0).round() as u64);

    Ok(MediaInfo {
        path: path.display().to_string(),
        size_bytes,
        container: "flv".into(),
        duration_secs,
        width: meta_width,
        height: meta_height,
        bitrate_kbps,
        keyframes: Some(keyframes),
        streams,
        parser: "pure-rust-flv".into(),
    })
}

fn parse_flv_amf0_metadata(
    data: &[u8],
    duration: &mut Option<f64>,
    width: &mut Option<u32>,
    height: &mut Option<u32>,
    fps: &mut Option<f64>,
    vbitrate: &mut Option<u64>,
    abitrate: &mut Option<u64>,
) {
    // 扫描 AMF0 字符串键 + Number(0x00) 8字节 IEEE754 double，容错处理 ECMA Array 与 Object。
    let extract_num = |key: &[u8]| -> Option<f64> {
        let klen = (key.len() as u16).to_be_bytes();
        let mut pat = Vec::with_capacity(2 + key.len() + 1);
        pat.extend_from_slice(&klen);
        pat.extend_from_slice(key);
        pat.push(0x00); // AMF0 Number marker
        let idx = data.windows(pat.len()).position(|w| w == pat.as_slice())?;
        let start = idx + pat.len();
        let bytes: [u8; 8] = data.get(start..start + 8)?.try_into().ok()?;
        let val = f64::from_be_bytes(bytes);
        val.is_finite().then_some(val)
    };
    if let Some(d) = extract_num(b"duration").filter(|&v| v > 0.0) {
        *duration = Some(d);
    }
    if let Some(w) = extract_num(b"width").filter(|&v| v > 0.0) {
        *width = Some(w.round() as u32);
    }
    if let Some(h) = extract_num(b"height").filter(|&v| v > 0.0) {
        *height = Some(h.round() as u32);
    }
    if let Some(f) = extract_num(b"framerate").filter(|&v| v > 0.0) {
        *fps = Some(f);
    }
    if let Some(vb) = extract_num(b"videodatarate").filter(|&v| v > 0.0) {
        *vbitrate = Some(vb.round() as u64);
    }
    if let Some(ab) = extract_num(b"audiodatarate").filter(|&v| v > 0.0) {
        *abitrate = Some(ab.round() as u64);
    }
}

fn probe_mp4_pure_rust(path: &Path, file: &mut File, size_bytes: u64) -> AppResult<MediaInfo> {
    let mut offset = 0u64;
    let mut container = "mp4".to_string();
    let mut moov_bytes: Option<Vec<u8>> = None;
    let mut fragmented = false;

    while offset + 8 <= size_bytes {
        let Some((box_type, header_len, box_size)) = read_mp4_box_header(file, offset, size_bytes)
        else {
            break;
        };
        let payload_len = box_size.saturating_sub(header_len);
        match &box_type {
            b"ftyp" if payload_len >= 4 && payload_len <= 1024 => {
                let mut buf = vec![0u8; payload_len as usize];
                if file.seek(SeekFrom::Start(offset + header_len)).is_ok()
                    && file.read_exact(&mut buf).is_ok()
                {
                    let brand = String::from_utf8_lossy(&buf[0..4]).trim().to_string();
                    if !brand.is_empty() {
                        container = format!("mp4 ({brand})");
                    }
                }
            }
            b"moov" if payload_len <= MAX_BOX_SCAN_BYTES => {
                let mut buf = vec![0u8; payload_len as usize];
                if file.seek(SeekFrom::Start(offset + header_len)).is_ok()
                    && file.read_exact(&mut buf).is_ok()
                {
                    moov_bytes = Some(buf);
                }
            }
            b"moof" => {
                fragmented = true;
            }
            _ => {}
        }
        if box_size == 0 {
            break;
        }
        offset = offset.saturating_add(box_size);
    }

    let mut duration_secs: Option<f64> = None;
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut streams: Vec<MediaStreamInfo> = Vec::new();
    let mut keyframes: Option<usize> = None;

    if let Some(moov) = moov_bytes.as_deref() {
        for (btype, payload) in iter_mp4_boxes(moov) {
            match btype {
                b"mvhd" => {
                    if let Some(dur) = parse_mvhd_duration(payload) {
                        duration_secs = Some(dur);
                    }
                }
                b"trak" => {
                    if let Some((stream, kf_count)) = parse_mp4_trak(payload) {
                        if stream.kind == "video" {
                            width = width.or(stream.width);
                            height = height.or(stream.height);
                            if kf_count.is_some() {
                                keyframes = kf_count;
                            }
                        }
                        streams.push(stream);
                    }
                }
                b"mvex" => {
                    fragmented = true;
                }
                _ => {}
            }
        }
    }

    if fragmented && !container.contains("fmp4") {
        container = format!("{container} [fragmented]");
    }
    let bitrate_kbps = duration_secs
        .filter(|&d| d > 0.1)
        .map(|d| ((size_bytes as f64 * 8.0) / d / 1000.0).round() as u64);

    Ok(MediaInfo {
        path: path.display().to_string(),
        size_bytes,
        container,
        duration_secs,
        width,
        height,
        bitrate_kbps,
        keyframes,
        streams,
        parser: "pure-rust-mp4".into(),
    })
}

fn read_mp4_box_header(file: &mut File, offset: u64, file_len: u64) -> Option<([u8; 4], u64, u64)> {
    if offset + 8 > file_len {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut hdr = [0u8; 8];
    file.read_exact(&mut hdr).ok()?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
    let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
    if size32 == 1 {
        if offset + 16 > file_len {
            return None;
        }
        let mut ext = [0u8; 8];
        file.read_exact(&mut ext).ok()?;
        let size64 = u64::from_be_bytes(ext);
        if size64 < 16 || offset.saturating_add(size64) > file_len {
            return None;
        }
        Some((box_type, 16, size64))
    } else if size32 == 0 {
        Some((box_type, 8, file_len.saturating_sub(offset)))
    } else if size32 < 8 || offset.saturating_add(size32) > file_len {
        None
    } else {
        Some((box_type, 8, size32))
    }
}

fn iter_mp4_boxes(buf: &[u8]) -> Vec<(&[u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= buf.len() {
        let size32 = u32::from_be_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        let btype: &[u8; 4] = buf[pos + 4..pos + 8].try_into().unwrap();
        let (hdr_len, total_len) = if size32 == 1 {
            if pos + 16 > buf.len() {
                break;
            }
            let s64 = u64::from_be_bytes(buf[pos + 8..pos + 16].try_into().unwrap());
            let Ok(s) = usize::try_from(s64) else {
                break;
            };
            (16, s)
        } else if size32 == 0 {
            (8, buf.len() - pos)
        } else {
            (8, size32)
        };
        if total_len < hdr_len || pos.saturating_add(total_len) > buf.len() {
            break;
        }
        out.push((btype, &buf[pos + hdr_len..pos + total_len]));
        pos += total_len;
    }
    out
}

fn parse_mvhd_duration(payload: &[u8]) -> Option<f64> {
    let version = *payload.first()?;
    if version == 0 && payload.len() >= 20 {
        let timescale = u32::from_be_bytes(payload[12..16].try_into().ok()?);
        let duration = u32::from_be_bytes(payload[16..20].try_into().ok()?);
        (timescale > 0 && duration > 0).then(|| duration as f64 / timescale as f64)
    } else if version == 1 && payload.len() >= 32 {
        let timescale = u32::from_be_bytes(payload[20..24].try_into().ok()?);
        let duration = u64::from_be_bytes(payload[24..32].try_into().ok()?);
        (timescale > 0 && duration > 0).then(|| duration as f64 / timescale as f64)
    } else {
        None
    }
}

fn parse_mp4_trak(trak: &[u8]) -> Option<(MediaStreamInfo, Option<usize>)> {
    let mut tkhd_w: Option<u32> = None;
    let mut tkhd_h: Option<u32> = None;
    let mut kind = String::new();
    let mut codec = String::new();
    let mut stsd_w: Option<u32> = None;
    let mut stsd_h: Option<u32> = None;
    let mut sample_rate: Option<u32> = None;
    let mut channels: Option<u32> = None;
    let mut keyframe_count: Option<usize> = None;

    for (btype, payload) in iter_mp4_boxes(trak) {
        match btype {
            b"tkhd" => {
                if let Some(&ver) = payload.first() {
                    let wh_off = if ver == 1 { 88 } else { 76 };
                    if payload.len() >= wh_off + 8 {
                        let w = u32::from_be_bytes(payload[wh_off..wh_off + 4].try_into().unwrap())
                            >> 16;
                        let h = u32::from_be_bytes(
                            payload[wh_off + 4..wh_off + 8].try_into().unwrap(),
                        ) >> 16;
                        if w > 0 {
                            tkhd_w = Some(w);
                        }
                        if h > 0 {
                            tkhd_h = Some(h);
                        }
                    }
                }
            }
            b"mdia" => {
                for (mtype, mpay) in iter_mp4_boxes(payload) {
                    match mtype {
                        b"hdlr" if mpay.len() >= 12 => {
                            kind = match &mpay[8..12] {
                                b"vide" => "video".into(),
                                b"soun" => "audio".into(),
                                b"subt" | b"sbtl" | b"text" => "subtitle".into(),
                                other => String::from_utf8_lossy(other).into_owned(),
                            };
                        }
                        b"minf" => {
                            for (itype, ipay) in iter_mp4_boxes(mpay) {
                                if itype == b"stbl" {
                                    for (stype, spay) in iter_mp4_boxes(ipay) {
                                        if stype == b"stsd" && spay.len() >= 16 {
                                            // FullBox: 4 bytes version/flags + 4 bytes entry_count
                                            if let Some((entry_fourcc, entry_pay)) =
                                                iter_mp4_boxes(&spay[8..]).into_iter().next()
                                            {
                                                codec = String::from_utf8_lossy(entry_fourcc)
                                                    .into_owned();
                                                if entry_pay.len() >= 28 {
                                                    let w = u16::from_be_bytes(
                                                        entry_pay[24..26].try_into().unwrap(),
                                                    ) as u32;
                                                    let h = u16::from_be_bytes(
                                                        entry_pay[26..28].try_into().unwrap(),
                                                    ) as u32;
                                                    if w > 0 && h > 0 {
                                                        stsd_w = Some(w);
                                                        stsd_h = Some(h);
                                                    }
                                                }
                                                if entry_pay.len() >= 28 && kind == "audio" {
                                                    let ch = u16::from_be_bytes(
                                                        entry_pay[16..18].try_into().unwrap(),
                                                    ) as u32;
                                                    let sr = u32::from_be_bytes(
                                                        entry_pay[24..28].try_into().unwrap(),
                                                    ) >> 16;
                                                    if ch > 0 {
                                                        channels = Some(ch);
                                                    }
                                                    if sr > 0 {
                                                        sample_rate = Some(sr);
                                                    }
                                                }
                                            }
                                        } else if stype == b"stss" && spay.len() >= 8 {
                                            let cnt = u32::from_be_bytes(
                                                spay[4..8].try_into().unwrap(),
                                            ) as usize;
                                            keyframe_count = Some(cnt);
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if kind.is_empty() && codec.is_empty() {
        return None;
    }
    let width = if kind == "video" {
        tkhd_w.or(stsd_w)
    } else {
        None
    };
    let height = if kind == "video" {
        tkhd_h.or(stsd_h)
    } else {
        None
    };
    Some((
        MediaStreamInfo {
            kind: if kind.is_empty() {
                "unknown".into()
            } else {
                kind
            },
            codec: if codec.is_empty() {
                "unknown".into()
            } else {
                codec
            },
            width,
            height,
            fps: None,
            bitrate_kbps: None,
            sample_rate,
            channels,
        },
        keyframe_count,
    ))
}

fn probe_ts_pure_rust(path: &Path, file: &mut File, size_bytes: u64) -> AppResult<MediaInfo> {
    let mut buf = vec![0u8; size_bytes.min(2 * 1024 * 1024) as usize];
    let n = file.read(&mut buf).unwrap_or(0);
    let mut sync_packets = 0usize;
    let mut pos = 0usize;
    while pos + 188 <= n {
        if buf[pos] == 0x47 {
            sync_packets += 1;
            pos += 188;
        } else {
            pos += 1;
        }
    }
    Ok(MediaInfo {
        path: path.display().to_string(),
        size_bytes,
        container: "mpegts".into(),
        duration_secs: None,
        width: None,
        height: None,
        bitrate_kbps: None,
        keyframes: None,
        streams: vec![MediaStreamInfo {
            kind: "transport".into(),
            codec: format!("mpegts ({sync_packets} packets sampled)"),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            sample_rate: None,
            channels: None,
        }],
        parser: "pure-rust-ts".into(),
    })
}

async fn probe_media_ffprobe(path: &Path) -> AppResult<MediaInfo> {
    let ffprobe = locate_ffprobe();
    let output = command(&ffprobe)
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(safe_ffmpeg_path_arg(path))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| AppError::Custom(format!("运行 ffprobe 失败: {e}")))?;
    if !output.status.success() {
        bail!(AppError::Custom(format!(
            "ffprobe 退出码 {}",
            output.status
        )));
    }
    let val: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| AppError::Custom(format!("解析 ffprobe JSON 失败: {e}")))?;
    let size_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let container = val
        .pointer("/format/format_name")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let duration_secs = val
        .pointer("/format/duration")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d >= 0.0);
    let bitrate_kbps = val
        .pointer("/format/bit_rate")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
        .map(|b| b / 1000);
    let mut width = None;
    let mut height = None;
    let mut streams = Vec::new();
    if let Some(arr) = val.get("streams").and_then(Value::as_array) {
        for s in arr {
            let kind = s
                .get("codec_type")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let codec = s
                .get("codec_name")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let w = s.get("width").and_then(Value::as_u64).map(|v| v as u32);
            let h = s.get("height").and_then(Value::as_u64).map(|v| v as u32);
            if kind == "video" {
                width = width.or(w);
                height = height.or(h);
            }
            let fps = s
                .get("avg_frame_rate")
                .and_then(Value::as_str)
                .and_then(parse_ratio_f64);
            let br = s
                .get("bit_rate")
                .and_then(Value::as_str)
                .and_then(|v| v.parse::<u64>().ok())
                .map(|b| b / 1000);
            let sr = s
                .get("sample_rate")
                .and_then(Value::as_str)
                .and_then(|v| v.parse::<u32>().ok());
            let ch = s.get("channels").and_then(Value::as_u64).map(|v| v as u32);
            streams.push(MediaStreamInfo {
                kind,
                codec,
                width: w,
                height: h,
                fps,
                bitrate_kbps: br,
                sample_rate: sr,
                channels: ch,
            });
        }
    }
    Ok(MediaInfo {
        path: path.display().to_string(),
        size_bytes,
        container,
        duration_secs,
        width,
        height,
        bitrate_kbps,
        keyframes: None,
        streams,
        parser: "ffprobe".into(),
    })
}

// =============================================================================
// 纯 Rust FLV 修复（复用 flv-fix）与 TS 包重同步
// =============================================================================

async fn repair_flv_pure_rust(input: &Path, output: &Path) -> AppResult<Value> {
    ensure_parent_dir(output)?;
    let input_owned = input.to_path_buf();
    let temp_dir = tempfile::tempdir()
        .map_err(|e| AppError::Custom(format!("创建临时修复目录失败: {e}")))?;
    let out_dir = temp_dir.path().to_path_buf();
    let base_name = "repaired".to_string();

    let token = CancellationToken::new();
    let context = Arc::new(StreamerContext::new(token));
    let common = PipelineConfig::builder()
        .max_file_size(0)
        .channel_size(64)
        .build();
    let flv_cfg = FlvPipelineConfig::builder()
        .duplicate_tag_filtering(true)
        .continuity_mode(ContinuityMode::Reset)
        .keyframe_index_config(Some(ScriptFillerConfig::default()))
        .build();
    let provider = FlvPipeline::with_config(context, &common, flv_cfg);
    let SpawnedPipeline {
        input_tx,
        output_rx,
        tasks,
    } = spawn_pipeline(provider.build_pipeline(), ChannelSpec::items(64));

    let mut writer = FlvWriter::new(FlvWriterConfig {
        output_dir: out_dir.clone(),
        base_name: base_name.clone(),
    });
    let writer_task = tokio::task::spawn_blocking(move || writer.run(output_rx));

    let feeder = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};

        let raw_file = tokio::fs::File::open(&input_owned)
            .await
            .map_err(|e| AppError::Custom(format!("打开 FLV 失败: {e}")))?;
        let file_len = raw_file
            .metadata()
            .await
            .map_err(|e| AppError::Custom(format!("读取 FLV 大小失败: {e}")))?
            .len();
        let mut file = tokio::io::BufReader::new(raw_file);
        let mut hdr = [0u8; 9];
        file.read_exact(&mut hdr)
            .await
            .map_err(|e| AppError::Custom(format!("读取 FLV 文件头失败: {e}")))?;
        if &hdr[..3] != b"FLV" {
            bail!(AppError::Custom("输入文件不是有效的 FLV 格式".into()));
        }
        let has_audio = (hdr[4] & 0x04) != 0;
        let has_video = (hdr[4] & 0x01) != 0;
        let data_offset = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as u64;
        let _ = file.seek(SeekFrom::Start(data_offset + 4)).await;
        let _ = input_tx
            .send(Ok(FlvData::Header(FlvHeader::new(has_audio, has_video))))
            .await;

        let mut tags_ok = 0usize;
        let mut tags_dropped = 0usize;
        let mut pos = data_offset + 4;
        let mut tag_hdr = [0u8; TAG_HEADER_SIZE];
        let mut prev = [0u8; PREV_TAG_SIZE_FIELD_SIZE];
        while pos + TAG_HEADER_SIZE as u64 <= file_len {
            if file.read_exact(&mut tag_hdr).await.is_err() {
                tags_dropped += 1;
                break;
            }
            let Ok(parsed) = parse_tag_header_bytes(tag_hdr) else {
                tags_dropped += 1;
                break;
            };
            let body_len = parsed.data_size as u64;
            if pos + TAG_HEADER_SIZE as u64 + body_len > file_len {
                tags_dropped += 1;
                break;
            }
            let mut body = vec![0u8; body_len as usize];
            if file.read_exact(&mut body).await.is_err() {
                tags_dropped += 1;
                break;
            }
            let _ = file.read_exact(&mut prev).await;
            let tag = FlvTag::new(
                parsed.timestamp_ms,
                parsed.stream_id,
                parsed.tag_type,
                parsed.is_filtered,
                Bytes::from(body),
            );
            if input_tx.send(Ok(FlvData::Tag(tag))).await.is_err() {
                break;
            }
            tags_ok += 1;
            pos += (TAG_HEADER_SIZE + PREV_TAG_SIZE_FIELD_SIZE) as u64 + body_len;
        }
        drop(input_tx);
        Ok::<(usize, usize), error_stack::Report<AppError>>((tags_ok, tags_dropped))
    });

    let (tags_ok, tags_dropped) = feeder
        .await
        .map_err(|e| AppError::Custom(format!("读取 FLV 任务异常: {e}")))??;
    let writer_result = writer_task
        .await
        .map_err(|e| AppError::Custom(format!("FLV 修复写入任务异常: {e}")))?;
    let stats = match settle_run(writer_result, tasks).await {
        Ok(s) => s,
        Err(RunCompletionError::Writer(e)) => {
            bail!(AppError::Custom(format!("flv-fix writer 失败: {e}")))
        }
        Err(RunCompletionError::Pipeline(e)) => {
            bail!(AppError::Custom(format!("flv-fix pipeline 失败: {e}")))
        }
    };

    // 找到 FlvWriter 在临时目录产出的首个 .flv 文件并原子移动到 output
    let mut produced: Vec<PathBuf> = std::fs::read_dir(&out_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("flv"))
        .collect();
    produced.sort();
    let Some(first) = produced.first() else {
        bail!(AppError::Custom("flv-fix 未生成有效输出文件（输入可能无有效媒体帧）".into()));
    };
    std::fs::copy(first, output)
        .map_err(|e| AppError::Custom(format!("保存修复后的 FLV 失败: {e}")))?;
    Ok(json!({
        "engine": "pure-rust-flv-fix",
        "tags_processed": tags_ok,
        "truncated_tags_dropped": tags_dropped,
        "files_created": stats.files_created,
        "bytes_written": stats.bytes_written,
        "duration_secs": stats.duration_secs,
    }))
}

fn repair_ts_pure_rust(input: &Path, output: &Path) -> AppResult<Value> {
    const TS_PACKET_SIZE: usize = 188;
    const LOOKAHEAD_BYTES: usize = TS_PACKET_SIZE * 2;
    const READ_CHUNK_SIZE: usize = 64 * 1024;

    ensure_parent_dir(output)?;
    let in_file = File::open(input)
        .map_err(|e| AppError::Custom(format!("打开 TS 文件失败: {e}")))?;
    let mut reader = BufReader::with_capacity(READ_CHUNK_SIZE, in_file);

    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    let tmp_dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let tmp = tempfile::NamedTempFile::new_in(tmp_dir)
        .map_err(|e| AppError::Custom(format!("创建临时 TS 输出文件失败: {e}")))?;
    let mut writer = BufWriter::with_capacity(READ_CHUNK_SIZE, tmp);

    let mut chunk = vec![0u8; READ_CHUNK_SIZE];
    let mut pending = Vec::with_capacity(READ_CHUNK_SIZE + LOOKAHEAD_BYTES);
    let mut packets_kept = 0u64;
    let mut bytes_dropped = 0u64;
    let mut synced = false;

    loop {
        let n = reader
            .read(&mut chunk)
            .map_err(|e| AppError::Custom(format!("读取 TS 文件失败: {e}")))?;
        let eof = n == 0;
        if !eof {
            pending.extend_from_slice(&chunk[..n]);
        }

        let mut pos = 0usize;
        while pending.len().saturating_sub(pos) >= TS_PACKET_SIZE {
            let rem = pending.len() - pos;
            if !eof && !synced && rem < LOOKAHEAD_BYTES {
                break;
            }
            let valid_packet = if synced {
                pending[pos] == 0x47
            } else {
                pending[pos] == 0x47
                    && (rem < LOOKAHEAD_BYTES || pending[pos + TS_PACKET_SIZE] == 0x47)
            };
            if valid_packet {
                writer
                    .write_all(&pending[pos..pos + TS_PACKET_SIZE])
                    .map_err(|e| AppError::Custom(format!("写入修复后的 TS 包失败: {e}")))?;
                packets_kept += 1;
                pos += TS_PACKET_SIZE;
                synced = true;
            } else {
                synced = false;
                bytes_dropped += 1;
                pos += 1;
            }
        }
        if pos > 0 {
            pending.drain(..pos);
        }
        if eof {
            bytes_dropped += pending.len() as u64;
            break;
        }
    }

    if packets_kept == 0 {
        bail!(AppError::Custom("TS 文件中未找到合法的 188 字节同步包 (0x47)".into()));
    }
    writer
        .flush()
        .map_err(|e| AppError::Custom(format!("刷新 TS 输出缓冲失败: {e}")))?;
    let tmp = writer
        .into_inner()
        .map_err(|e| AppError::Custom(format!("提交 TS 输出缓冲失败: {}", e.error())))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| AppError::Custom(format!("刷盘 TS 输出文件失败: {e}")))?;
    tmp.persist(output).map_err(|e| {
        AppError::Custom(format!(
            "保存修复后的 TS 文件 {} 失败: {}",
            output.display(),
            e.error
        ))
    })?;

    Ok(json!({
        "engine": "pure-rust-ts-sync",
        "packets_kept": packets_kept,
        "bytes_dropped": bytes_dropped,
    }))
}

async fn run_ffmpeg_repair(input: &Path, output: &Path) -> AppResult<()> {
    ensure_parent_dir(output)?;
    let mut args = vec![
        "-y".into(),
        "-err_detect".into(),
        "ignore_err".into(),
        "-i".into(),
        safe_ffmpeg_path_arg(input).to_string_lossy().into_owned(),
        "-c".into(),
        "copy".into(),
    ];
    if file_ext_lower(output) == "mp4" {
        args.extend(["-movflags".into(), "+faststart".into()]);
    }
    args.push(safe_ffmpeg_path_arg(output).to_string_lossy().into_owned());
    run_ffmpeg_args(&args).await
}

// =============================================================================
// 关键帧提取（纯 Rust FLV / MP4 + ffprobe 回退）
// =============================================================================

pub fn extract_keyframes_pure_rust(path: &Path) -> AppResult<Vec<KeyframePoint>> {
    let ext = file_ext_lower(path);
    if ext == "flv" {
        let mut file = File::open(path)
            .map_err(|e| AppError::Custom(format!("打开 FLV 失败: {e}")))?;
        let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut hdr = [0u8; 9];
        file.read_exact(&mut hdr)
            .map_err(|e| AppError::Custom(format!("读取 FLV 头失败: {e}")))?;
        if &hdr[..3] != b"FLV" {
            bail!(AppError::Custom("非有效 FLV 文件".into()));
        }
        let data_offset = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as u64;
        let mut pos = data_offset + 4;
        file.seek(SeekFrom::Start(pos)).ok();
        let mut points = Vec::new();
        let mut tag_hdr = [0u8; TAG_HEADER_SIZE];
        while pos + (TAG_HEADER_SIZE + PREV_TAG_SIZE_FIELD_SIZE) as u64 <= file_len {
            if file.read_exact(&mut tag_hdr).is_err() {
                break;
            }
            let Ok(parsed) = parse_tag_header_bytes(tag_hdr) else {
                break;
            };
            let body_len = parsed.data_size as u64;
            if pos + TAG_HEADER_SIZE as u64 + body_len > file_len {
                break;
            }
            if parsed.tag_type == FlvTagType::Video && body_len >= 2 {
                let mut peek = [0u8; 2];
                if file.read_exact(&mut peek).is_ok() {
                    let is_kf = if (peek[0] & 0x80) != 0 {
                        ((peek[0] >> 4) & 0x07) == 1 && (peek[0] & 0x0F) != 0
                    } else {
                        ((peek[0] >> 4) & 0x0F) == 1 && peek[1] != 0
                    };
                    if is_kf {
                        let t = parsed.timestamp_ms as f64 / 1000.0;
                        points.push(KeyframePoint {
                            index: points.len(),
                            time_secs: t,
                            time_hms: format_hms(t, true),
                            offset: Some(pos),
                        });
                    }
                }
                let _ = file.seek(SeekFrom::Start(
                    pos + (TAG_HEADER_SIZE + PREV_TAG_SIZE_FIELD_SIZE) as u64 + body_len,
                ));
            } else {
                let _ = file.seek(SeekFrom::Start(
                    pos + (TAG_HEADER_SIZE + PREV_TAG_SIZE_FIELD_SIZE) as u64 + body_len,
                ));
            }
            pos += (TAG_HEADER_SIZE + PREV_TAG_SIZE_FIELD_SIZE) as u64 + body_len;
        }
        return Ok(points);
    }

    // 对标准 MP4 / TS / fMP4 尝试仓库内置关键帧扫描器
    if let Ok(idx) = crate::server::workbench::index::refresh(path, true) {
        return Ok(idx
            .keyframes
            .into_iter()
            .enumerate()
            .map(|(i, kf)| {
                let t = kf.t_ms as f64 / 1000.0;
                KeyframePoint {
                    index: i,
                    time_secs: t,
                    time_hms: format_hms(t, true),
                    offset: Some(kf.offset),
                }
            })
            .collect());
    }
    Ok(Vec::new())
}

async fn extract_keyframes_ffprobe(path: &Path) -> AppResult<Vec<KeyframePoint>> {
    let ffprobe = locate_ffprobe();
    let output = command(&ffprobe)
        .args([
            "-v",
            "quiet",
            "-skip_frame",
            "nokey",
            "-select_streams",
            "v:0",
            "-show_entries",
            "frame=pts_time,pkt_pos",
            "-of",
            "json",
        ])
        .arg(safe_ffmpeg_path_arg(path))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| AppError::Custom(format!("运行 ffprobe 提取关键帧失败: {e}")))?;
    if !output.status.success() {
        bail!(AppError::Custom(format!(
            "ffprobe 关键帧提取失败，退出码 {}",
            output.status
        )));
    }
    let val: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| AppError::Custom(format!("解析 ffprobe 关键帧输出失败: {e}")))?;
    let mut points = Vec::new();
    if let Some(frames) = val.get("frames").and_then(Value::as_array) {
        for (i, frame) in frames.iter().enumerate() {
            let t = frame
                .get("pts_time")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0);
            let offset = frame
                .get("pkt_pos")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok());
            points.push(KeyframePoint {
                index: i,
                time_secs: t,
                time_hms: format_hms(t, true),
                offset,
            });
        }
    }
    Ok(points)
}

// =============================================================================
// 字幕解析 & 高光候选区间计算（弹幕密度峰值 + 字幕语义/密度信号）
// =============================================================================

#[derive(Debug, Clone)]
pub struct HighlightParams {
    pub top: usize,
    pub bucket_secs: u64,
    pub min_duration_secs: u64,
    pub max_duration_secs: u64,
    pub pad_before_secs: u64,
    pub pad_after_secs: u64,
    pub video_source: String,
}

/// 解析 `.srt` 或 `.json`（Whisper `verbose_json` / `segments` 数组 / `SubtitleCue` 数组）字幕文件。
pub fn parse_subtitle_file(path: &Path) -> AppResult<Vec<SubtitleCue>> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| AppError::Custom(format!("读取字幕文件 {} 失败: {e}", path.display())))?;
    let ext = file_ext_lower(path);
    if ext == "json" || raw.trim_start().starts_with('{') || raw.trim_start().starts_with('[') {
        return parse_subtitle_json(&raw);
    }
    Ok(parse_srt(&raw))
}

/// 解析标准 SRT 字幕文本。
pub fn parse_srt(raw: &str) -> Vec<SubtitleCue> {
    let mut cues = Vec::new();
    let normalized = raw.replace("\r\n", "\n");
    for block in normalized.split("\n\n") {
        let lines: Vec<&str> = block
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.len() < 2 {
            continue;
        }
        let Some(ts_idx) = lines.iter().position(|l| l.contains("-->")) else {
            continue;
        };
        let Some((lhs, rhs)) = lines[ts_idx].split_once("-->") else {
            continue;
        };
        let Some(start) = parse_srt_timestamp(lhs.trim()) else {
            continue;
        };
        let Some(end) = parse_srt_timestamp(rhs.trim()) else {
            continue;
        };
        let text = lines[ts_idx + 1..].join(" ");
        if !text.trim().is_empty() && end >= start {
            cues.push(SubtitleCue {
                start_secs: start,
                end_secs: end,
                text,
            });
        }
    }
    cues
}

fn parse_srt_timestamp(raw: &str) -> Option<f64> {
    let cleaned = raw.split_whitespace().next()?.replace(',', ".");
    parse_time_to_secs(&cleaned).ok()
}

pub fn parse_subtitle_json(raw: &str) -> AppResult<Vec<SubtitleCue>> {
    let val: Value = serde_json::from_str(raw)
        .map_err(|e| AppError::Custom(format!("解析字幕 JSON 失败: {e}")))?;
    let arr = val
        .as_array()
        .or_else(|| val.get("segments").and_then(Value::as_array))
        .or_else(|| val.get("body").and_then(Value::as_array))
        .ok_or_else(|| AppError::Custom("字幕 JSON 缺少 segments/body 数组".into()))?;
    let mut cues = Vec::new();
    for item in arr {
        let start = item
            .get("start")
            .or_else(|| item.get("start_secs"))
            .or_else(|| item.get("from"))
            .and_then(Value::as_f64);
        let end = item
            .get("end")
            .or_else(|| item.get("end_secs"))
            .or_else(|| item.get("to"))
            .and_then(Value::as_f64);
        let text = item
            .get("text")
            .or_else(|| item.get("content"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if let (Some(s), Some(e)) = (start, end)
            && !text.is_empty()
            && e >= s
        {
            cues.push(SubtitleCue {
                start_secs: s,
                end_secs: e,
                text: text.to_string(),
            });
        }
    }
    Ok(cues)
}

/// 融合弹幕密度峰值与字幕信号计算 Top-N 高光候选区间。
pub fn compute_highlights(
    danmaku_xml: Option<&[u8]>,
    cues: &[SubtitleCue],
    params: &HighlightParams,
) -> Vec<HighlightCandidate> {
    let mut comments: Vec<Comment> = Vec::new();
    let mut paid: Vec<Paid> = Vec::new();
    if let Some(xml_bytes) = danmaku_xml {
        let parsed = danmaku::parse_xml(xml_bytes);
        let (c, p) = align_danmaku(&parsed, Alignment::Segment { start_ms: 0 });
        comments = c;
        paid = p;
    }

    let max_dm_ms = comments
        .iter()
        .map(|c| c.at_ms)
        .chain(paid.iter().map(|p| p.at_ms))
        .max()
        .unwrap_or(0);
    let max_sub_ms = cues
        .iter()
        .map(|c| (c.end_secs * 1000.0).round() as i64)
        .max()
        .unwrap_or(0);
    let end_ms = max_dm_ms.max(max_sub_ms).saturating_add(10_000);
    if end_ms <= 0 {
        return Vec::new();
    }

    #[derive(Clone)]
    struct RawWindow {
        start_secs: f64,
        end_secs: f64,
        score: f64,
        dm_count: u32,
        dm_ratio: f64,
        paid_count: u32,
        sub_hits: usize,
        top_dm: Vec<String>,
        sub_excerpt: String,
        reasons: Vec<String>,
    }

    let mut windows: Vec<RawWindow> = Vec::new();

    // 1. 弹幕峰值候选（直接复用 auto_clip::danmaku 滑动中位数基线 + 峰值合并）
    if !comments.is_empty() || !paid.is_empty() {
        let dens = compute_danmaku_density(&comments, &paid, end_ms);
        for peak in &dens.peaks {
            let mut start_s = (peak.from_ms as f64 / 1000.0 - params.pad_before_secs as f64).max(0.0);
            let mut end_s =
                (peak.to_ms as f64 / 1000.0 + params.pad_after_secs as f64).min(end_ms as f64 / 1000.0);
            clamp_window(&mut start_s, &mut end_s, params, end_ms as f64 / 1000.0);
            snap_to_subtitle_boundaries(&mut start_s, &mut end_s, cues, params);

            let (sub_hits, sub_bonus, sub_excerpt) = score_subtitles_in_range(cues, start_s, end_s);
            let paid_in = dens
                .paid
                .iter()
                .filter(|pb| {
                    let t = pb.from_ms as f64 / 1000.0;
                    t >= start_s && t <= end_s
                })
                .map(|pb| pb.count)
                .sum::<u32>();

            let mut score = peak.ratio * 15.0 + (peak.count as f64).ln_1p() * 8.0;
            score += paid_in as f64 * 12.0 + sub_bonus;

            let mut reasons = vec![format!(
                "弹幕密度峰值 {} 条（基线 {:.1} 倍）",
                peak.count, peak.ratio
            )];
            if paid_in > 0 {
                reasons.push(format!("付费互动 {paid_in} 次"));
            }
            if sub_hits > 0 {
                reasons.push(format!("字幕高能关键词/情绪命中 {sub_hits} 处"));
            }
            windows.push(RawWindow {
                start_secs: start_s,
                end_secs: end_s,
                score,
                dm_count: peak.count,
                dm_ratio: peak.ratio,
                paid_count: paid_in,
                sub_hits,
                top_dm: peak.samples.iter().take(5).map(|s| s.text.clone()).collect(),
                sub_excerpt,
                reasons,
            });
        }
    }

    // 2. 字幕主导候选（无弹幕或字幕存在独立情绪/高能片段时补充）
    if !cues.is_empty() {
        let bucket = params.bucket_secs.max(5) as f64;
        let mut bucket_scores: BTreeMap<usize, (f64, usize)> = BTreeMap::new();
        for cue in cues {
            let b_idx = (cue.start_secs / bucket).floor().max(0.0) as usize;
            let (hits, bonus) = score_single_cue(cue);
            let entry = bucket_scores.entry(b_idx).or_insert((0.0, 0));
            entry.0 += bonus + 1.5;
            entry.1 += hits;
        }
        let mut ranked_buckets: Vec<(usize, f64, usize)> = bucket_scores
            .into_iter()
            .filter(|(_, (score, hits))| *hits > 0 || *score >= 6.0)
            .map(|(b, (s, h))| (b, s, h))
            .collect();
        ranked_buckets.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for (b_idx, sub_score, _) in ranked_buckets.into_iter().take(params.top * 2) {
            let center = (b_idx as f64 + 0.5) * bucket;
            let mut start_s = (center - params.pad_before_secs as f64).max(0.0);
            let mut end_s = (center + params.pad_after_secs as f64).min(end_ms as f64 / 1000.0);
            clamp_window(&mut start_s, &mut end_s, params, end_ms as f64 / 1000.0);
            snap_to_subtitle_boundaries(&mut start_s, &mut end_s, cues, params);

            // 若已被更强的弹幕峰值覆盖超过 50%，跳过重复候选
            let already_covered = windows.iter().any(|w| {
                let overlap = (w.end_secs.min(end_s) - w.start_secs.max(start_s)).max(0.0);
                overlap > (end_s - start_s) * 0.5
            });
            if already_covered {
                continue;
            }
            let dm_in = comments
                .iter()
                .filter(|c| {
                    let t = c.at_ms as f64 / 1000.0;
                    t >= start_s && t <= end_s
                })
                .count() as u32;
            let (sub_hits, _, sub_excerpt) = score_subtitles_in_range(cues, start_s, end_s);
            windows.push(RawWindow {
                start_secs: start_s,
                end_secs: end_s,
                score: sub_score + (dm_in as f64).ln_1p() * 4.0,
                dm_count: dm_in,
                dm_ratio: 1.0,
                paid_count: 0,
                sub_hits,
                top_dm: Vec::new(),
                sub_excerpt,
                reasons: vec![format!("字幕情绪/高能语段密集（命中 {sub_hits} 处）")],
            });
        }
    }

    // 3. 按得分降序去重（贪心非极大值抑制）并截断到 top N
    windows.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.start_secs.total_cmp(&b.start_secs))
    });

    let mut selected: Vec<RawWindow> = Vec::new();
    for w in windows {
        let overlaps = selected.iter().any(|kept| {
            let inter = (kept.end_secs.min(w.end_secs) - kept.start_secs.max(w.start_secs)).max(0.0);
            inter > 5.0
        });
        if !overlaps {
            selected.push(w);
            if selected.len() >= params.top {
                break;
            }
        }
    }

    selected
        .into_iter()
        .enumerate()
        .map(|(idx, w)| {
            let rank = idx + 1;
            let start_hms = format_hms(w.start_secs, false);
            let end_hms = format_hms(w.end_secs, false);
            let clip_command = format!(
                "biliup media clip \"{}\" --start {} --end {} -o highlight_{:02}.mp4",
                params.video_source, start_hms, end_hms, rank
            );
            HighlightCandidate {
                rank,
                start_secs: (w.start_secs * 10.0).round() / 10.0,
                end_secs: (w.end_secs * 10.0).round() / 10.0,
                duration_secs: ((w.end_secs - w.start_secs) * 10.0).round() / 10.0,
                start_hms,
                end_hms,
                score: (w.score * 100.0).round() / 100.0,
                danmaku_count: w.dm_count,
                danmaku_ratio: (w.dm_ratio * 100.0).round() / 100.0,
                paid_count: w.paid_count,
                subtitle_hits: w.sub_hits,
                top_danmaku: w.top_dm,
                subtitle_excerpt: w.sub_excerpt,
                reasons: w.reasons,
                clip_command,
            }
        })
        .collect()
}

fn clamp_window(start: &mut f64, end: &mut f64, params: &HighlightParams, max_secs: f64) {
    let min_d = params.min_duration_secs as f64;
    let max_d = params.max_duration_secs as f64;
    let cur = (*end - *start).max(0.0);
    if cur < min_d {
        let missing = min_d - cur;
        *start = (*start - missing * 0.4).max(0.0);
        *end = (*start + min_d).min(max_secs);
    } else if cur > max_d {
        let center = (*start + *end) / 2.0;
        *start = (center - max_d / 2.0).max(0.0);
        *end = (*start + max_d).min(max_secs);
    }
}

fn snap_to_subtitle_boundaries(
    start: &mut f64,
    end: &mut f64,
    cues: &[SubtitleCue],
    params: &HighlightParams,
) {
    if cues.is_empty() {
        return;
    }
    // 尝试微调起止点对齐 ±3 秒内最近的完整字幕句首/句尾
    if let Some(near_start) = cues
        .iter()
        .filter(|c| (c.start_secs - *start).abs() <= 3.0)
        .min_by(|a, b| (a.start_secs - *start).abs().total_cmp(&(b.start_secs - *start).abs()))
    {
        *start = near_start.start_secs;
    }
    if let Some(near_end) = cues
        .iter()
        .filter(|c| (c.end_secs - *end).abs() <= 3.0 && c.end_secs > *start + 5.0)
        .min_by(|a, b| (a.end_secs - *end).abs().total_cmp(&(b.end_secs - *end).abs()))
        && near_end.end_secs - *start <= params.max_duration_secs as f64 + 5.0
    {
        *end = near_end.end_secs;
    }
}

fn score_single_cue(cue: &SubtitleCue) -> (usize, f64) {
    let lower = cue.text.to_ascii_lowercase();
    let mut hits = 0usize;
    let mut bonus = 0.0;
    for kw in HYPE_KEYWORDS {
        if lower.contains(kw) {
            hits += 1;
            bonus += 5.0;
        }
    }
    if cue.text.contains('!') || cue.text.contains('！') || cue.text.contains('？') || cue.text.contains('?') {
        hits += 1;
        bonus += 2.5;
    }
    (hits, bonus)
}

fn score_subtitles_in_range(cues: &[SubtitleCue], start: f64, end: f64) -> (usize, f64, String) {
    let mut hits = 0usize;
    let mut bonus = 0.0;
    let mut excerpt_parts = Vec::new();
    for cue in cues {
        if cue.end_secs >= start && cue.start_secs <= end {
            let (h, b) = score_single_cue(cue);
            hits += h;
            bonus += b;
            if excerpt_parts.len() < 4 {
                excerpt_parts.push(cue.text.trim().to_string());
            }
        }
    }
    let excerpt = excerpt_parts.join(" / ");
    (hits, bonus.min(40.0), excerpt.chars().take(180).collect())
}

// =============================================================================
// 工具辅助函数
// =============================================================================

async fn prepare_audio_for_asr(input: &Path, temp_dir: &Path) -> AppResult<(PathBuf, String)> {
    let ext = file_ext_lower(input);
    match ext.as_str() {
        "mp3" => return Ok((input.to_path_buf(), "audio/mpeg".into())),
        "wav" => return Ok((input.to_path_buf(), "audio/wav".into())),
        "m4a" | "mp4a" => return Ok((input.to_path_buf(), "audio/mp4".into())),
        "ogg" | "opus" => return Ok((input.to_path_buf(), "audio/ogg".into())),
        "flac" => return Ok((input.to_path_buf(), "audio/flac".into())),
        _ => {}
    }
    let out_mp3 = temp_dir.join("asr_audio.mp3");
    let args = vec![
        "-y".into(),
        "-i".into(),
        safe_ffmpeg_path_arg(input).to_string_lossy().into_owned(),
        "-vn".into(),
        "-ac".into(),
        "1".into(),
        "-ar".into(),
        "16000".into(),
        "-b:a".into(),
        "64k".into(),
        safe_ffmpeg_path_arg(&out_mp3).to_string_lossy().into_owned(),
    ];
    run_ffmpeg_args(&args).await?;
    Ok((out_mp3, "audio/mpeg".into()))
}

pub fn format_transcript(
    text: &str,
    segments: &[TranscriptSegment],
    format: TranscriptFormat,
) -> AppResult<String> {
    match format {
        TranscriptFormat::Txt => Ok(text.to_string()),
        TranscriptFormat::Json => serde_json::to_string_pretty(&json!({
            "text": text,
            "segments": segments,
        }))
        .map_err(|e| Report::new(AppError::Custom(format!("序列化转写 JSON 失败: {e}")))),
        TranscriptFormat::Srt => {
            if segments.is_empty() {
                return Ok(format!("1\n00:00:00,000 --> 00:00:10,000\n{}\n", text.trim()));
            }
            let mut out = String::new();
            for (i, seg) in segments.iter().enumerate() {
                let start = format_hms(seg.start, true).replace('.', ",");
                let end = format_hms(seg.end, true).replace('.', ",");
                out.push_str(&format!(
                    "{}\n{} --> {}\n{}\n\n",
                    i + 1,
                    start,
                    end,
                    seg.text.trim()
                ));
            }
            Ok(out)
        }
    }
}

fn locate_ffprobe() -> PathBuf {
    let (ffmpeg_path, _) = locate_ffmpeg();
    if let Some(parent) = ffmpeg_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let candidate = parent.join(if cfg!(windows) {
            "ffprobe.exe"
        } else {
            "ffprobe"
        });
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("ffprobe")
}

async fn run_ffmpeg_args(args: &[String]) -> AppResult<()> {
    run_ffmpeg_args_in_dir(args, None).await
}

async fn run_ffmpeg_args_in_dir(args: &[String], cwd: Option<&Path>) -> AppResult<()> {
    let mut cmd = ffmpeg_command();
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let output = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| {
            AppError::Custom(format!(
                "启动 FFmpeg 失败（请确认已安装 FFmpeg 或配置 `ffmpeg_path`）: {e}"
            ))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail = stderr.trim();
        let snippet: String = tail
            .chars()
            .rev()
            .take(400)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        bail!(AppError::Custom(format!(
            "FFmpeg 执行失败（退出码 {}）: {snippet}",
            output.status
        )));
    }
    Ok(())
}

/// 剥离 Windows `canonicalize()` 产生的 verbatim 前缀（`\\?\UNC\server\share` -> `\\server\share`，
/// `\\?\C:\...` -> `C:\...`），防止 FFmpeg 无法打开路径。
fn strip_windows_verbatim_prefix_str(raw: &str) -> String {
    if let Some(unc_rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc_rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    PathBuf::from(strip_windows_verbatim_prefix_str(&path.to_string_lossy()))
}

fn format_ffmpeg_concat_entry(path: &Path) -> AppResult<String> {
    let raw_str = path.to_string_lossy();
    if raw_str.contains('\r') || raw_str.contains('\n') || raw_str.contains('\0') {
        bail!(AppError::Custom(
            "[INVALID_ARGUMENT] 输入路径包含换行或 NUL 字符，拒绝写入 FFmpeg concat 清单".into()
        ));
    }
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let cleaned = strip_windows_verbatim_prefix_str(&abs.to_string_lossy());
    if cleaned.contains('\r') || cleaned.contains('\n') || cleaned.contains('\0') {
        bail!(AppError::Custom(
            "[INVALID_ARGUMENT] 规范化后的输入路径包含换行或 NUL 字符，拒绝写入 FFmpeg concat 清单"
                .into()
        ));
    }
    let escaped = cleaned.replace('\'', "'\\''");
    Ok(format!("file '{escaped}'"))
}

fn build_split_pattern(
    out_dir: &Path,
    input: &Path,
    prefix: Option<&str>,
) -> AppResult<(String, String, PathBuf)> {
    let stem = match prefix {
        Some(raw) => {
            if raw.trim().is_empty()
                || raw.contains('/')
                || raw.contains('\\')
                || raw.contains("..")
                || raw.contains('\0')
                || raw.contains('\r')
                || raw.contains('\n')
            {
                bail!(AppError::Custom(format!(
                    "[INVALID_ARGUMENT] --prefix `{raw}` 不能包含路径分隔符（`/`、`\\`）、`..` 或控制字符"
                )));
            }
            raw.to_string()
        }
        None => input
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("segment")
            .to_string(),
    };
    let ext = file_ext_lower(input);
    let ext = if ext.is_empty() {
        "mp4".to_string()
    } else {
        ext
    };
    let ffmpeg_stem = stem.replace('%', "%%");
    let pattern = out_dir.join(format!("{ffmpeg_stem}_%03d.{ext}"));
    Ok((stem, ext, pattern))
}

fn absolutize_existing_path(path: &Path) -> AppResult<PathBuf> {
    if let Ok(canon) = path.canonicalize() {
        return Ok(strip_windows_verbatim_prefix(&canon));
    }
    if path.is_absolute() {
        return Ok(strip_windows_verbatim_prefix(path));
    }
    let cwd = std::env::current_dir()
        .map_err(|e| AppError::Custom(format!("获取当前工作目录失败: {e}")))?;
    Ok(strip_windows_verbatim_prefix(&cwd.join(path)))
}

fn absolutize_output_path(path: &Path) -> AppResult<PathBuf> {
    let file_name = path.file_name().ok_or_else(|| {
        AppError::Custom(format!(
            "[INVALID_ARGUMENT] 无效的输出文件路径: {}",
            path.display()
        ))
    })?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => absolutize_existing_path(p)?,
        _ => strip_windows_verbatim_prefix(
            &std::env::current_dir()
                .map_err(|e| AppError::Custom(format!("获取当前工作目录失败: {e}")))?,
        ),
    };
    Ok(parent.join(file_name))
}

/// 按 FFmpeg 滤镜选项解析器 + 滤镜图解析器两级规则安全转义路径（对齐 `processing/engine.rs`）。
fn escape_ffmpeg_filter_path(path: &Path) -> String {
    let text = strip_windows_verbatim_prefix_str(&path.to_string_lossy()).replace('\\', "/");
    let mut option = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '\'' | ':') {
            option.push('\\');
        }
        option.push(c);
    }
    let mut graph = String::with_capacity(option.len());
    for c in option.chars() {
        if matches!(c, '\\' | '\'' | '[' | ']' | ';' | ',') {
            graph.push('\\');
        }
        graph.push(c);
    }
    graph
}

fn same_endpoint_origin(a: &str, b: &str) -> bool {
    let (Ok(ua), Ok(ub)) = (Url::parse(a.trim()), Url::parse(b.trim())) else {
        return false;
    };
    ua.scheme().eq_ignore_ascii_case(ub.scheme())
        && ua.host_str().map(str::to_ascii_lowercase) == ub.host_str().map(str::to_ascii_lowercase)
        && ua.port_or_known_default() == ub.port_or_known_default()
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || (a == 100 && (b & 0xc0) == 64) // CGNAT 100.64.0.0/10 & Alibaba metadata 100.100.100.200
        || (a == 192 && b == 0 && c == 0) // IETF Protocol Assignments
        || (a == 192 && b == 0 && c == 2) // TEST-NET-1
        || (a == 198 && (b == 18 || b == 19)) // Benchmarking
        || (a == 198 && b == 51 && c == 100) // TEST-NET-2
        || (a == 203 && b == 0 && c == 113) // TEST-NET-3
        || a >= 240 // Reserved
}

fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(v4);
    }
    let segs = ip.segments();
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && (segs[6] != 0 || segs[7] > 1) {
        let v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_blocked_ipv4(v4);
    }
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segs[0] & 0xfe00) == 0xfc00 // Unique local fc00::/7
        || (segs[0] & 0xffc0) == 0xfe80 // Link-local fe80::/10
        || (segs[0] & 0xffc0) == 0xfec0 // Site-local deprecated fec0::/10
        || (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0]) // NAT64 64:ff9b::/96
        || segs[0] == 0x2002 // 6to4
        || (segs[0] == 0x2001 && segs[1] == 0x0000) // Teredo
        || (segs[0] == 0x2001 && segs[1] == 0x0db8) // Documentation
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

async fn validate_asr_endpoint_url(raw: &str, allow_private_endpoint: bool) -> AppResult<Url> {
    let parsed = Url::parse(raw.trim()).map_err(|e| {
        AppError::Custom(format!(
            "[INVALID_ARGUMENT] 无效的语音转写接口地址 `{raw}`: {e}"
        ))
    })?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        bail!(AppError::Custom(format!(
            "[INVALID_ARGUMENT] 语音转写接口地址必须是不含内嵌凭据的 http/https URL: `{raw}`"
        )));
    }
    let Some(host) = parsed.host() else {
        bail!(AppError::Custom(format!(
            "[INVALID_ARGUMENT] 语音转写接口地址缺少主机名: `{raw}`"
        )));
    };
    if allow_private_endpoint {
        return Ok(parsed);
    }
    match host {
        Host::Ipv4(v4) => {
            if is_blocked_ipv4(v4) {
                bail!(AppError::Custom(format!(
                    "[INVALID_ARGUMENT] 拒绝向回环/私网/链路本地或云元数据 IP `{v4}` 发送转写请求（如确需调用本机 Whisper 请显式传入 `--allow-private-endpoint`）"
                )));
            }
        }
        Host::Ipv6(v6) => {
            if is_blocked_ipv6(v6) {
                bail!(AppError::Custom(format!(
                    "[INVALID_ARGUMENT] 拒绝向回环/私网/链路本地 IPv6 地址 `{v6}` 发送转写请求（如确需调用本机 Whisper 请显式传入 `--allow-private-endpoint`）"
                )));
            }
        }
        Host::Domain(domain) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower == "localhost"
                || lower.ends_with(".localhost")
                || lower.ends_with(".local")
                || lower.ends_with(".internal")
            {
                bail!(AppError::Custom(format!(
                    "[INVALID_ARGUMENT] 拒绝向本机/内网域名 `{domain}` 发送转写请求（如确需调用本机 Whisper 请显式传入 `--allow-private-endpoint`）"
                )));
            }
            let port = parsed.port_or_known_default().unwrap_or(443);
            let addrs: Vec<_> = tokio::net::lookup_host((domain, port))
                .await
                .map_err(|e| {
                    AppError::Custom(format!(
                        "[INVALID_ARGUMENT] 无法解析转写接口主机 `{domain}`: {e}"
                    ))
                })?
                .collect();
            if addrs.is_empty() {
                bail!(AppError::Custom(format!(
                    "[INVALID_ARGUMENT] 转写接口主机 `{domain}` 未解析到任何 IP 地址"
                )));
            }
            for addr in addrs {
                if is_blocked_ip(addr.ip()) {
                    bail!(AppError::Custom(format!(
                        "[INVALID_ARGUMENT] 转写接口主机 `{domain}` 解析到受限内网/回环/元数据 IP `{}`（如确需调用本机 Whisper 请显式传入 `--allow-private-endpoint`）",
                        addr.ip()
                    )));
                }
            }
        }
    }
    Ok(parsed)
}

fn parse_ratio_f64(s: &str) -> Option<f64> {
    if let Some((n, d)) = s.split_once('/') {
        let num: f64 = n.parse().ok()?;
        let den: f64 = d.parse().ok()?;
        (den > 0.0 && num > 0.0).then(|| (num / den * 100.0).round() / 100.0)
    } else {
        s.parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0)
    }
}

fn default_repaired_path(input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    input.with_file_name(format!("{stem}.repaired.{ext}"))
}

fn file_ext_lower(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default()
}

fn ensure_input_file(path: &Path) -> AppResult<()> {
    let meta = std::fs::metadata(path).map_err(|e| {
        AppError::Custom(format!(
            "[NOT_FOUND] 输入媒体文件不存在或无法读取 {}: {e}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        bail!(AppError::Custom(format!(
            "[INVALID_ARGUMENT] 输入路径不是普通文件: {}",
            path.display()
        )));
    }
    Ok(())
}

fn ensure_distinct_paths(input: &Path, output: &Path) -> AppResult<()> {
    if input == output
        || (input.exists()
            && output.exists()
            && input.canonicalize().ok() == output.canonicalize().ok())
    {
        bail!(AppError::Custom(
            "[INVALID_ARGUMENT] 输出路径不能与输入文件相同，请指定新的输出文件名".into()
        ));
    }
    Ok(())
}

fn ensure_parent_dir(path: &Path) -> AppResult<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| {
            AppError::Custom(format!("创建输出目录 {} 失败: {e}", parent.display()))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: MediaArgs,
    }

    fn build_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }

    fn synthetic_mp4_bytes() -> Vec<u8> {
        let ftyp = build_box(b"ftyp", b"isom\x00\x00\x02\x00isommp41");

        // mvhd v0: timescale=1000, duration=45000 (45.0s)
        let mut mvhd_pay = vec![0u8; 100];
        mvhd_pay[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd_pay[16..20].copy_from_slice(&45_000u32.to_be_bytes());
        let mvhd = build_box(b"mvhd", &mvhd_pay);

        // tkhd v0: width=1920<<16, height=1080<<16
        let mut tkhd_pay = vec![0u8; 84];
        tkhd_pay[76..80].copy_from_slice(&(1920u32 << 16).to_be_bytes());
        tkhd_pay[80..84].copy_from_slice(&(1080u32 << 16).to_be_bytes());
        let tkhd = build_box(b"tkhd", &tkhd_pay);

        // hdlr: vide
        let mut hdlr_pay = vec![0u8; 24];
        hdlr_pay[8..12].copy_from_slice(b"vide");
        let hdlr = build_box(b"hdlr", &hdlr_pay);

        // stsd -> avc1 entry
        let mut avc1_pay = vec![0u8; 32];
        avc1_pay[24..26].copy_from_slice(&1920u16.to_be_bytes());
        avc1_pay[26..28].copy_from_slice(&1080u16.to_be_bytes());
        let avc1 = build_box(b"avc1", &avc1_pay);
        let mut stsd_pay = vec![0u8; 8];
        stsd_pay[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_pay.extend_from_slice(&avc1);
        let stsd = build_box(b"stsd", &stsd_pay);

        // stss: 3 keyframes
        let mut stss_pay = vec![0u8; 20];
        stss_pay[4..8].copy_from_slice(&3u32.to_be_bytes());
        let stss = build_box(b"stss", &stss_pay);

        let mut stbl_pay = Vec::new();
        stbl_pay.extend_from_slice(&stsd);
        stbl_pay.extend_from_slice(&stss);
        let stbl = build_box(b"stbl", &stbl_pay);
        let minf = build_box(b"minf", &stbl);
        let mut mdia_pay = Vec::new();
        mdia_pay.extend_from_slice(&hdlr);
        mdia_pay.extend_from_slice(&minf);
        let mdia = build_box(b"mdia", &mdia_pay);
        let mut trak_pay = Vec::new();
        trak_pay.extend_from_slice(&tkhd);
        trak_pay.extend_from_slice(&mdia);
        let trak = build_box(b"trak", &trak_pay);

        let mut moov_pay = Vec::new();
        moov_pay.extend_from_slice(&mvhd);
        moov_pay.extend_from_slice(&trak);
        let moov = build_box(b"moov", &moov_pay);
        let mdat = build_box(b"mdat", &[0u8; 16]);

        let mut file = Vec::new();
        file.extend_from_slice(&ftyp);
        file.extend_from_slice(&moov);
        file.extend_from_slice(&mdat);
        file
    }

    fn synthetic_flv_bytes() -> Vec<u8> {
        let mut out = Vec::new();
        // Header: has video (0x01) + has audio (0x04) = 0x05
        out.extend_from_slice(b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00");

        let push_tag = |buf: &mut Vec<u8>, tag_type: u8, ts_ms: u32, payload: &[u8]| {
            buf.push(tag_type);
            let len = payload.len() as u32;
            buf.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
            buf.extend_from_slice(&[
                ((ts_ms >> 16) & 0xFF) as u8,
                ((ts_ms >> 8) & 0xFF) as u8,
                (ts_ms & 0xFF) as u8,
                ((ts_ms >> 24) & 0xFF) as u8,
            ]);
            buf.extend_from_slice(&[0, 0, 0]);
            buf.extend_from_slice(payload);
            buf.extend_from_slice(&((11 + payload.len()) as u32).to_be_bytes());
        };

        // ScriptData tag with AMF0 width=1280, height=720, duration=12.5
        let mut script = Vec::new();
        for (k, v) in [
            (&b"duration"[..], 12.5_f64),
            (&b"width"[..], 1280.0_f64),
            (&b"height"[..], 720.0_f64),
        ] {
            script.extend_from_slice(&(k.len() as u16).to_be_bytes());
            script.extend_from_slice(k);
            script.push(0x00);
            script.extend_from_slice(&v.to_be_bytes());
        }
        push_tag(&mut out, 18, 0, &script);
        // Video AVC sequence header + 2 keyframes at 0ms and 5000ms
        push_tag(&mut out, 9, 0, &[0x17, 0x00, 0x00, 0x00, 0x00, 0x01]);
        push_tag(&mut out, 9, 0, &[0x17, 0x01, 0x00, 0x00, 0x00, 0x65]);
        push_tag(&mut out, 9, 5000, &[0x17, 0x01, 0x00, 0x00, 0x00, 0x65]);
        // Audio AAC tag at 12500ms
        push_tag(&mut out, 8, 12500, &[0xAF, 0x01, 0x12, 0x10]);
        out
    }

    #[test]
    fn media_subcommands_parse_all_variants() {
        assert!(Wrapper::try_parse_from(["media", "info", "a.mp4", "--pure-rust"]).is_ok());
        assert!(Wrapper::try_parse_from(["media", "repair", "a.flv", "-o", "fixed.flv"]).is_ok());
        assert!(Wrapper::try_parse_from(["media", "remux", "a.flv", "a.mp4"]).is_ok());
        assert!(Wrapper::try_parse_from(["media", "clip", "a.mp4", "--start", "00:01:00", "--end", "00:02:00", "-o", "c.mp4"]).is_ok());
        assert!(Wrapper::try_parse_from(["media", "split", "a.mp4", "--segment-time", "10m"]).is_ok());
        assert!(Wrapper::try_parse_from(["media", "concat", "a.mp4", "b.mp4", "-o", "all.mp4"]).is_ok());
        assert!(Wrapper::try_parse_from(["media", "extract-audio", "a.mp4", "-o", "a.m4a"]).is_ok());
        assert!(Wrapper::try_parse_from(["media", "mux", "--video", "v.m4s", "--audio", "a.m4s", "-o", "out.mp4"]).is_ok());
        assert!(Wrapper::try_parse_from(["media", "keyframes", "a.flv", "--pure-rust"]).is_ok());
        assert!(Wrapper::try_parse_from(["media", "thumbnail", "a.mp4", "--at", "00:00:05", "-o", "cover.jpg"]).is_ok());
        assert!(Wrapper::try_parse_from(["media", "render-danmaku", "--video", "a.mp4", "--danmaku", "a.xml", "-o", "out.mp4"]).is_ok());
        assert!(Wrapper::try_parse_from(["media", "transcribe", "a.mp4", "-o", "a.srt"]).is_ok());
        assert!(Wrapper::try_parse_from(["media", "highlights", "a.xml", "--subtitle", "a.srt", "--top", "3"]).is_ok());
    }

    #[test]
    fn pure_rust_media_info_parses_mp4_and_flv_and_keyframes() {
        let dir = tempfile::tempdir().unwrap();

        let mp4_path = dir.path().join("sample.mp4");
        std::fs::write(&mp4_path, synthetic_mp4_bytes()).unwrap();
        let mp4_info = probe_media_pure_rust(&mp4_path).unwrap();
        assert_eq!(mp4_info.parser, "pure-rust-mp4");
        assert!((mp4_info.duration_secs.unwrap() - 45.0).abs() < 1e-6);
        assert_eq!(mp4_info.width, Some(1920));
        assert_eq!(mp4_info.height, Some(1080));
        assert_eq!(mp4_info.keyframes, Some(3));
        assert_eq!(mp4_info.streams[0].codec, "avc1");

        let flv_path = dir.path().join("sample.flv");
        std::fs::write(&flv_path, synthetic_flv_bytes()).unwrap();
        let flv_info = probe_media_pure_rust(&flv_path).unwrap();
        assert_eq!(flv_info.parser, "pure-rust-flv");
        assert!((flv_info.duration_secs.unwrap() - 12.5).abs() < 1e-6);
        assert_eq!(flv_info.width, Some(1280));
        assert_eq!(flv_info.height, Some(720));
        assert_eq!(flv_info.keyframes, Some(2));
        assert_eq!(flv_info.streams.len(), 2);

        let kfs = extract_keyframes_pure_rust(&flv_path).unwrap();
        assert_eq!(kfs.len(), 2);
        assert!((kfs[1].time_secs - 5.0).abs() < 1e-6);
    }

    #[test]
    fn pure_rust_ts_repair_strips_leading_garbage_and_preserves_sync_packets() {
        let dir = tempfile::tempdir().unwrap();
        let bad_ts = dir.path().join("broken.ts");
        let fixed_ts = dir.path().join("fixed.ts");

        let mut data = vec![0xAA, 0xBB, 0xCC, 0xDD]; // 4 bytes leading garbage
        for idx in 0..5u8 {
            let mut pkt = [0u8; 188];
            pkt[0] = 0x47;
            pkt[1] = idx;
            data.extend_from_slice(&pkt);
        }
        data.extend_from_slice(&[0x11, 0x22]); // trailing truncation
        std::fs::write(&bad_ts, &data).unwrap();

        let stats = repair_ts_pure_rust(&bad_ts, &fixed_ts).unwrap();
        assert_eq!(stats["packets_kept"], 5);
        assert_eq!(stats["bytes_dropped"], 6);
        assert_eq!(std::fs::metadata(&fixed_ts).unwrap().len(), 5 * 188);
    }

    #[tokio::test]
    async fn pure_rust_flv_repair_handles_valid_tags_and_drops_truncated_tail() {
        let dir = tempfile::tempdir().unwrap();
        let bad_flv = dir.path().join("broken.flv");
        let fixed_flv = dir.path().join("fixed.flv");

        let mut flv = Vec::new();
        flv.extend_from_slice(b"FLV");
        flv.push(1);
        flv.push(0x05); // audio + video
        flv.extend_from_slice(&9u32.to_be_bytes());
        flv.extend_from_slice(&0u32.to_be_bytes());
        let push_tag = |buf: &mut Vec<u8>, tag_type: u8, ts_ms: u32, payload: &[u8]| {
            buf.push(tag_type);
            let len = payload.len();
            buf.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
            buf.extend_from_slice(&[
                ((ts_ms >> 16) & 0xFF) as u8,
                ((ts_ms >> 8) & 0xFF) as u8,
                (ts_ms & 0xFF) as u8,
                ((ts_ms >> 24) & 0xFF) as u8,
            ]);
            buf.extend_from_slice(&[0, 0, 0]);
            buf.extend_from_slice(payload);
            buf.extend_from_slice(&((11 + payload.len()) as u32).to_be_bytes());
        };
        // AAC + AVC sequence headers and 12 media tags (DefragmentOperator requires >= 10 tags)
        push_tag(&mut flv, 8, 0, &[0xAF, 0x00, 0x12, 0x10]);
        push_tag(
            &mut flv,
            9,
            0,
            &[
                0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x42, 0x00, 0x1E, 0xFF, 0xE1, 0x00, 0x02,
                0x67, 0x42, 0x01, 0x00, 0x02, 0x68, 0xCE,
            ],
        );
        for i in 0..6u32 {
            let ts = i * 200;
            let frame_type = if i == 0 || i == 5 { 0x17 } else { 0x27 };
            push_tag(
                &mut flv,
                9,
                ts,
                &[frame_type, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x65, i as u8],
            );
            push_tag(&mut flv, 8, ts + 40, &[0xAF, 0x01, 0x21, 0x10, i as u8]);
        }
        // Append a truncated trailing tag header claiming 500 bytes of payload
        flv.extend_from_slice(&[9, 0x00, 0x01, 0xF4, 0, 0, 0, 0, 0, 0, 0, 0x17, 0x01]);
        std::fs::write(&bad_flv, &flv).unwrap();

        let stats = repair_flv_pure_rust(&bad_flv, &fixed_flv).await.unwrap();
        assert_eq!(stats["engine"], "pure-rust-flv-fix");
        assert_eq!(stats["tags_processed"], 14);
        assert_eq!(stats["truncated_tags_dropped"], 1);
        assert!(fixed_flv.exists());
        assert!(std::fs::metadata(&fixed_flv).unwrap().len() > 13);
    }

    #[test]
    fn highlights_combines_danmaku_peaks_and_srt_subtitle_signals() {
        // 构造包含 300 秒基线弹幕 + 第 120s 附近爆发高峰的弹幕 XML
        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><i>");
        for sec in (0..300).step_by(10) {
            xml.push_str(&format!("<d p=\"{sec}.0,1,25,16777215,1700000000,0,abc,1\">普通弹幕</d>"));
        }
        for i in 0..25 {
            let sec = 120.0 + (i as f64) * 0.2;
            xml.push_str(&format!("<d p=\"{sec:.1},1,25,16777215,1700000120,0,xyz,2\">666太强了</d>"));
        }
        xml.push_str("</i>");

        let srt = "\
1
00:01:58,000 --> 00:02:05,000
卧槽这波神操作翻盘太精彩了！

2
00:04:00,000 --> 00:04:08,000
哈哈哈哈笑死我了真离谱！
";
        let cues = parse_srt(srt);
        assert_eq!(cues.len(), 2);

        let highlights = compute_highlights(
            Some(xml.as_bytes()),
            &cues,
            &HighlightParams {
                top: 3,
                bucket_secs: 10,
                min_duration_secs: 15,
                max_duration_secs: 60,
                pad_before_secs: 10,
                pad_after_secs: 15,
                video_source: "live_rec.mp4".into(),
            },
        );
        assert!(!highlights.is_empty());
        // 第一名必为 120s 附近的弹幕+字幕双高能区间
        assert!(highlights[0].start_secs <= 120.0 && highlights[0].end_secs >= 120.0);
        assert!(highlights[0].danmaku_count >= 25);
        assert!(highlights[0].subtitle_hits >= 2);
        assert!(highlights[0].clip_command.contains("biliup media clip \"live_rec.mp4\""));
    }

    #[tokio::test]
    async fn transcribe_without_config_returns_clear_setup_guidance() {
        let dir = tempfile::tempdir().unwrap();
        let dummy = dir.path().join("voice.mp3");
        std::fs::write(&dummy, b"ID3fake").unwrap();
        let ctx = CreatorContext::with_dirs(
            dir.path().to_path_buf(),
            dir.path().join("cfg"),
            dir.path().join("cookies.json"),
        );
        let err = run(
            MediaArgs {
                action: MediaAction::Transcribe {
                    input: dummy,
                    output: None,
                    format: TranscriptFormat::Srt,
                    language: None,
                    model: None,
                    base_url: None,
                    api_key: None,
                    prompt: None,
                    allow_private_endpoint: false,
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("auto_clip.base_url"));
    }

    #[tokio::test]
    async fn transcribe_blocks_ssrf_and_cross_origin_api_key_leak() {
        // SSRF blocked by default for loopback, private, and cloud metadata IPs.
        for bad_url in [
            "http://127.0.0.1:8000/v1",
            "http://10.0.0.2/v1",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]:8000/v1",
            "http://localhost:8000/v1",
            "http://metadata.google.internal/v1",
            "http://100.100.100.200/v1",
        ] {
            assert!(
                validate_asr_endpoint_url(bad_url, false).await.is_err(),
                "expected SSRF block for {bad_url}"
            );
            assert!(
                validate_asr_endpoint_url(bad_url, true).await.is_ok(),
                "expected --allow-private-endpoint to allow {bad_url}"
            );
        }

        // Cross-origin --base-url must NOT reuse configured API key when --api-key is omitted.
        let dir = tempfile::tempdir().unwrap();
        let dummy = dir.path().join("voice.mp3");
        std::fs::write(&dummy, b"ID3fake").unwrap();
        let ctx = CreatorContext::with_dirs(
            dir.path().to_path_buf(),
            dir.path().join("cfg"),
            dir.path().join("cookies.json"),
        );
        let bridge = ctx.service_bridge().unwrap();
        let mut cfg = bridge.get_config().await.unwrap();
        cfg.auto_clip = Some(crate::server::auto_clip::settings::AutoClipConfig {
            enabled: true,
            base_url: Some("https://api.openai.com/v1".into()),
            api_key: Some("sk-stored-secret-never-leak".into()),
            asr_model: Some("whisper-1".into()),
            ..Default::default()
        });
        bridge.save_config(&cfg).await.unwrap();

        // Pointing --base-url at a different public IP (93.184.216.34) without --api-key must fail cleanly.
        let err = run(
            MediaArgs {
                action: MediaAction::Transcribe {
                    input: dummy.clone(),
                    output: None,
                    format: TranscriptFormat::Srt,
                    language: None,
                    model: None,
                    base_url: Some("https://93.184.216.34/v1".into()),
                    api_key: None,
                    prompt: None,
                    allow_private_endpoint: false,
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("--api-key"),
            "unexpected error: {err}"
        );

        // With --allow-private-endpoint to a local mock server and no --api-key,
        // the stored secret key MUST NOT be sent in Authorization header.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let saw_auth = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_auth_srv = saw_auth.clone();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.to_ascii_lowercase().contains("authorization:")
                    || req.contains("sk-stored-secret-never-leak")
                {
                    saw_auth_srv.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                let body = r#"{"text":"你好世界","segments":[{"start":0.0,"end":1.5,"text":"你好世界"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (data, _) = run(
            MediaArgs {
                action: MediaAction::Transcribe {
                    input: dummy,
                    output: None,
                    format: TranscriptFormat::Txt,
                    language: None,
                    model: Some("whisper-local".into()),
                    base_url: Some(format!("http://{addr}/v1")),
                    api_key: None,
                    prompt: None,
                    allow_private_endpoint: true,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(data["text"], "你好世界");
        assert!(
            !saw_auth.load(std::sync::atomic::Ordering::SeqCst),
            "stored API key leaked to overridden local endpoint!"
        );
    }

    #[test]
    fn concat_split_mux_and_danmaku_filter_guards() {
        // Windows verbatim prefix stripping
        assert_eq!(
            strip_windows_verbatim_prefix_str(r"\\?\C:\Users\demo\a.mp4"),
            r"C:\Users\demo\a.mp4"
        );
        assert_eq!(
            strip_windows_verbatim_prefix_str(r"\\?\UNC\fileserver\share\a.mp4"),
            r"\\fileserver\share\a.mp4"
        );

        // Newline / CR / NUL injection rejected in concat entries
        assert!(format_ffmpeg_concat_entry(Path::new("good\nfile '/etc/passwd'")).is_err());
        assert!(format_ffmpeg_concat_entry(Path::new("bad\rname.mp4")).is_err());
        assert!(format_ffmpeg_concat_entry(Path::new("bad\0name.mp4")).is_err());

        // Split prefix traversal rejected and `%` escaped to `%%`
        let out_dir = Path::new("out");
        let inp = Path::new("demo.mp4");
        assert!(build_split_pattern(out_dir, inp, Some("../escape")).is_err());
        assert!(build_split_pattern(out_dir, inp, Some("sub/clip")).is_err());
        assert!(build_split_pattern(out_dir, inp, Some(r"sub\clip")).is_err());
        let (stem, ext, pat) = build_split_pattern(out_dir, inp, Some("clip%100")).unwrap();
        assert_eq!(stem, "clip%100");
        assert_eq!(ext, "mp4");
        assert_eq!(pat, out_dir.join("clip%%100_%03d.mp4"));

        // Two-pass FFmpeg filter escaping handles quotes, colons, semicolons, commas, brackets
        let tricky = Path::new(r"\\?\C:\O'Brien;a,b[0]\fonts");
        let escaped = escape_ffmpeg_filter_path(tricky);
        assert!(!escaped.contains(r"\\?\"));
        assert!(escaped.contains(r"C\\:"));
        assert!(escaped.contains(r"\\\'"));
        assert!(escaped.contains(r"\;"));
        assert!(escaped.contains(r"\,"));
        assert!(escaped.contains(r"\[0\]"));
    }

    #[tokio::test]
    async fn concat_and_mux_reject_in_place_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        std::fs::write(&a, b"aaaa").unwrap();
        std::fs::write(&b, b"bbbb").unwrap();
        let ctx = CreatorContext::with_dirs(
            dir.path().to_path_buf(),
            dir.path().join("cfg"),
            dir.path().join("cookies.json"),
        );

        let concat_err = run(
            MediaArgs {
                action: MediaAction::Concat {
                    inputs: vec![a.clone(), b.clone()],
                    output: a.clone(),
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(concat_err.to_string().contains("不能与输入文件相同"));

        let mux_err = run(
            MediaArgs {
                action: MediaAction::Mux {
                    video: a.clone(),
                    audio: b.clone(),
                    output: b.clone(),
                    use_ffmpeg: true,
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(mux_err.to_string().contains("不能与输入文件相同"));
    }

    #[test]
    fn streaming_ts_repair_handles_multichunk_data_across_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let bad_ts = dir.path().join("large_broken.ts");
        let fixed_ts = dir.path().join("large_fixed.ts");

        // Build >140 KiB (>2 * 64 KiB read chunks) with garbage before, mid-stream, and after.
        let mut data = vec![0xDE, 0xAD, 0xBE]; // 3 leading garbage bytes
        for idx in 0..400u16 {
            let mut pkt = [0u8; 188];
            pkt[0] = 0x47;
            pkt[1] = (idx >> 8) as u8;
            pkt[2] = (idx & 0xff) as u8;
            data.extend_from_slice(&pkt);
        }
        data.extend_from_slice(&[0x99, 0x88, 0x77, 0x66, 0x55]); // 5 mid-stream garbage bytes across chunk boundary
        for idx in 400..800u16 {
            let mut pkt = [0u8; 188];
            pkt[0] = 0x47;
            pkt[1] = (idx >> 8) as u8;
            pkt[2] = (idx & 0xff) as u8;
            data.extend_from_slice(&pkt);
        }
        data.extend_from_slice(&[0x01, 0x02]); // 2 trailing bytes
        std::fs::write(&bad_ts, &data).unwrap();

        let stats = repair_ts_pure_rust(&bad_ts, &fixed_ts).unwrap();
        assert_eq!(stats["packets_kept"], 800);
        assert_eq!(stats["bytes_dropped"], 10);
        assert_eq!(std::fs::metadata(&fixed_ts).unwrap().len(), 800 * 188);
    }
}
