//! 二.5 视频创作、投稿与稿件管理子命令（`biliup video ...` 写操作与创作者管理面）。
//!
//! 核心能力：
//! - 分离上传与发布：`upload-file`（复用 `uploader.rs` 断点续传 checkpoint）、`upload-cover`、`publish`
//! - 全参数投稿：`upload`（支持 `--dry-run`、`--template`、源文件防重复投稿账本 + `--force`）
//! - 草稿管理：`draft list|get|save|delete|publish`（含 `--dtime > now + 4h` 校验）
//! - 稿件管理：`list`、`status`、`precheck`、`edit`、`visibility`、`append`、`delete`（高风险确认）
//! - 投稿辅助：`categories`、`recommend-tags`

use super::template_cli::apply_template_to_studio;
use super::{CommandOutput, CreatorContext, parse_human_size_usize, write_atomic_file};
use crate::UploadLine;
use crate::cli::expand_path;
use crate::server::errors::{AppError, AppResult};
use crate::uploader::{cover_up, login_by_cookies, upload};
use biliup::uploader::bilibili::{
    ArchiveEdit, BiliBili, MIN_SCHEDULE_AHEAD, Studio, Vid, Video,
};
use biliup::uploader::util::SubmitOption;
use clap::{Args, Subcommand};
use error_stack::{Report, ResultExt, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_TITLE_CHARS: usize = 80;
const MAX_TAGS_COUNT: usize = 12;
const MAX_TAG_CHARS: usize = 20;
const MAX_COVER_BYTES: u64 = 20 * 1024 * 1024;
const LEDGER_MAX_ENTRIES: usize = 500;

#[derive(Args)]
pub struct VideoWriteArgs {
    #[command(subcommand)]
    pub action: VideoWriteAction,
}

#[derive(Subcommand)]
pub enum VideoWriteAction {
    /// 仅上传视频文件并返回/保存已上传分P清单（复用断点续传 checkpoint）
    UploadFile {
        /// 需要上传的一个或多个视频文件路径
        #[arg(required = true)]
        video_paths: Vec<PathBuf>,
        /// 选择上传线路
        #[arg(short, long, value_enum)]
        line: Option<UploadLine>,
        /// 单视频文件最大并发数
        #[arg(long, default_value = "3")]
        limit: usize,
        /// 上传分片大小（支持 K/M/G 后缀）
        #[arg(long, value_parser = parse_human_size_usize)]
        chunk_size: Option<usize>,
        /// 将上传结果清单保存为 JSON 文件，供 `video publish --videos-json` 复用
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// 单独上传封面图片并返回 B 站 BFS 封面 URL
    UploadCover {
        /// 本地封面图片路径（JPEG/PNG/WebP）
        image_path: PathBuf,
    },
    /// 使用已上传的视频清单（filename）与元数据直接发布稿件，无需重复传大视频
    Publish {
        /// 稿件配置文件（支持 .toml / .yaml / .yml / .json）
        #[arg(short, long, value_name = "FILE", conflicts_with = "draft")]
        config: Option<PathBuf>,
        /// 使用本地草稿名称
        #[arg(long, conflicts_with = "config")]
        draft: Option<String>,
        /// 套用服务层投稿模板（ID 或模板名）
        #[arg(long)]
        template: Option<String>,
        /// 已上传的视频清单（JSON 文件路径或内联 JSON 字符串）
        #[arg(long)]
        videos_json: Option<String>,
        /// 提交接口（app / web / b-cut-android）
        #[arg(long)]
        submit: Option<SubmitOption>,
        /// 跳过防重复投稿检查强制提交
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        studio: Studio,
    },
    /// 一体化上传并投稿（兼容 `biliup upload`，支持 --template / --dry-run / 防重复检查）
    Upload {
        /// 提交接口
        #[arg(long)]
        submit: Option<SubmitOption>,
        /// 需要上传的视频路径（若指定 --config 则可省略）
        #[arg()]
        video_paths: Vec<PathBuf>,
        /// 配置文件路径（支持 .toml / .yaml / .yml / .json）
        #[arg(short, long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// 套用服务层投稿模板（ID 或模板名）
        #[arg(long)]
        template: Option<String>,
        /// 选择上传线路
        #[arg(short, long, value_enum)]
        line: Option<UploadLine>,
        /// 单视频文件最大并发数
        #[arg(long, default_value = "3")]
        limit: usize,
        /// 上传分片大小（支持 K/M/G 后缀）
        #[arg(long, value_parser = parse_human_size_usize)]
        chunk_size: Option<usize>,
        /// 跳过防重复投稿检查强制投稿
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        studio: Studio,
    },
    /// 本地投稿草稿管理（list / get / save / delete / publish）
    Draft(DraftArgs),
    /// 列出已投稿稿件（对齐 `biliup list`）
    List {
        /// 只包含审核中/定时中的稿件
        #[arg(long)]
        is_pubing: bool,
        /// 只包含已通过的稿件
        #[arg(long)]
        pubed: bool,
        /// 只包含未通过/被退回的稿件
        #[arg(long)]
        not_pubed: bool,
        /// 起始页码
        #[arg(short, long, default_value = "1")]
        from_page: u32,
        /// 最大获取页数
        #[arg(short, long)]
        max_pages: Option<u32>,
    },
    /// 查询单个稿件的审核状态与退回原因
    #[command(visible_alias = "show")]
    Status {
        /// 稿件 BV 或 av 号
        vid: Vid,
    },
    /// 投稿前预检（标题 ≤80 字、分区、标签 ≤12 个、定时 >4h、封面/视频可读性、重复投稿检查）
    Precheck {
        /// 待检视频文件路径
        #[arg()]
        video_paths: Vec<PathBuf>,
        /// 从配置文件加载元数据
        #[arg(short, long, conflicts_with = "draft")]
        config: Option<PathBuf>,
        /// 从本地草稿加载元数据
        #[arg(long, conflicts_with = "config")]
        draft: Option<String>,
        /// 套用投稿模板
        #[arg(long)]
        template: Option<String>,
        /// 同时执行在线校验（验证登录态与分区 tid 有效性）
        #[arg(long)]
        online: bool,
        #[command(flatten)]
        studio: Studio,
    },
    /// 编辑已有稿件元数据（复用 ArchiveEdit）
    Edit {
        /// 稿件 BV 或 av 号
        vid: Vid,
        #[command(flatten)]
        changes: ArchiveEdit,
        /// 将定时稿件排到定时队列末尾（比最晚定时稿件再晚 1 天）
        #[arg(long, conflicts_with = "dtime")]
        to_end: bool,
    },
    /// 修改稿件可见性（仅自己可见 / 公开）
    Visibility {
        /// 稿件 BV 或 av 号
        vid: Vid,
        /// 设为仅自己可见
        #[arg(long, conflicts_with = "public", required_unless_present = "public")]
        only_self: bool,
        /// 设为公开可见
        #[arg(long, conflicts_with = "only_self", required_unless_present = "only_self")]
        public: bool,
    },
    /// 向已有稿件追加分P视频
    Append {
        /// 提交接口
        #[arg(long)]
        submit: Option<SubmitOption>,
        /// 稿件 BV 或 av 号
        vid: Vid,
        /// 需要追加的视频文件路径
        #[arg(required = true)]
        video_paths: Vec<PathBuf>,
        /// 选择上传线路
        #[arg(short, long, value_enum)]
        line: Option<UploadLine>,
        /// 单视频文件最大并发数
        #[arg(long, default_value = "3")]
        limit: usize,
        /// 上传分片大小
        #[arg(long, value_parser = parse_human_size_usize)]
        chunk_size: Option<usize>,
    },
    /// 删除已投稿件（高风险不可逆操作，必须显式确认 --yes 或先 --dry-run）
    Delete {
        /// 稿件 BV 或 av 号
        vid: Vid,
    },
    /// 查询 B 站可用投稿分区列表
    Categories,
    /// 按标题与分区获取 B 站推荐标签
    RecommendTags {
        /// 稿件标题
        #[arg(long, default_value = "")]
        title: String,
        /// 分区 ID
        #[arg(long, default_value = "171")]
        tid: u16,
        /// 可选已上传 filename key
        #[arg(long, default_value = "")]
        filename: String,
    },
}

#[derive(Args)]
pub struct DraftArgs {
    #[command(subcommand)]
    pub action: DraftAction,
}

#[derive(Subcommand)]
pub enum DraftAction {
    /// 列出全部本地草稿
    List,
    /// 查看指定草稿内容
    Get {
        /// 草稿名称
        name: String,
    },
    /// 创建或覆盖本地草稿（含 --dtime 距今 >4 小时校验）
    Save {
        /// 草稿名称
        name: String,
        /// 从配置文件导入初始内容
        #[arg(long)]
        from_config: Option<PathBuf>,
        /// 套用服务层投稿模板
        #[arg(long)]
        template: Option<String>,
        /// 关联的本地视频路径
        #[arg(long = "video-path")]
        video_paths: Vec<PathBuf>,
        /// 关联的已上传视频清单（文件或内联 JSON）
        #[arg(long)]
        videos_json: Option<String>,
        /// 默认提交接口
        #[arg(long)]
        submit: Option<SubmitOption>,
        /// 默认上传线路
        #[arg(long, value_enum)]
        line: Option<UploadLine>,
        #[command(flatten)]
        studio: Studio,
    },
    /// 删除指定草稿（高风险操作需 --yes）
    Delete {
        /// 草稿名称
        name: String,
    },
    /// 发布本地草稿（若尚未上传分P则先上传再发布）
    Publish {
        /// 草稿名称
        name: String,
        /// 覆盖提交接口
        #[arg(long)]
        submit: Option<SubmitOption>,
        /// 覆盖上传线路
        #[arg(short, long, value_enum)]
        line: Option<UploadLine>,
        /// 并发数
        #[arg(long, default_value = "3")]
        limit: usize,
        /// 分片大小
        #[arg(long, value_parser = parse_human_size_usize)]
        chunk_size: Option<usize>,
        /// 跳过防重复投稿检查
        #[arg(long)]
        force: bool,
    },
}

/// 本地投稿草稿结构（`config_dir/drafts/<name>.json`）。
#[derive(Debug, Serialize, Deserialize)]
pub struct VideoDraft {
    pub name: String,
    pub studio: Studio,
    #[serde(default)]
    pub video_paths: Vec<PathBuf>,
    #[serde(default)]
    pub submit: Option<String>,
    #[serde(default)]
    pub line: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// 防重复投稿账本条目（`config_dir/upload_ledger.json`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileFingerprint {
    pub path: String,
    pub size: u64,
    pub modified_secs: Option<u64>,
    pub content_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub account_mid: u64,
    pub title: String,
    pub bvid: Option<String>,
    pub aid: Option<u64>,
    #[serde(default)]
    pub file_fingerprints: Vec<FileFingerprint>,
    #[serde(default)]
    pub video_filenames: Vec<String>,
    pub submitted_at: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct UploadLedger {
    #[serde(default)]
    pub entries: Vec<LedgerEntry>,
}

impl UploadLedger {
    pub fn path(config_dir: &Path) -> PathBuf {
        config_dir.join("upload_ledger.json")
    }

    pub fn load(config_dir: &Path) -> Self {
        let path = Self::path(config_dir);
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, config_dir: &Path) -> AppResult<()> {
        let path = Self::path(config_dir);
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| AppError::Custom(format!("序列化投稿账本失败: {e}")))?;
        write_atomic_file(&path, &bytes, true)
    }

    pub fn find_duplicate(
        &self,
        account_mid: u64,
        fingerprints: &[FileFingerprint],
        filenames: &[String],
    ) -> Option<&LedgerEntry> {
        self.entries.iter().rev().find(|entry| {
            if entry.account_mid != account_mid {
                return false;
            }
            if !fingerprints.is_empty() && entry.file_fingerprints == fingerprints {
                return true;
            }
            if !filenames.is_empty() && entry.video_filenames == filenames {
                return true;
            }
            false
        })
    }

    pub fn record(&mut self, entry: LedgerEntry) {
        self.entries.push(entry);
        if self.entries.len() > LEDGER_MAX_ENTRIES {
            let excess = self.entries.len() - LEDGER_MAX_ENTRIES;
            self.entries.drain(..excess);
        }
    }
}

/// 预检报告结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrecheckCheck {
    pub name: String,
    pub status: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrecheckReport {
    pub valid: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub checks: Vec<PrecheckCheck>,
    pub duplicate: Option<Value>,
}

pub async fn run(args: VideoWriteArgs, ctx: &CreatorContext) -> AppResult<CommandOutput> {
    Box::pin(run_inner(args, ctx)).await
}

async fn run_inner(args: VideoWriteArgs, ctx: &CreatorContext) -> AppResult<CommandOutput> {
    match args.action {
        VideoWriteAction::UploadFile {
            video_paths,
            line,
            limit,
            chunk_size,
            output,
        } => {
            let expanded: Vec<PathBuf> = video_paths.into_iter().map(expand_path).collect();
            validate_video_paths(&expanded)?;
            let preview_files: Vec<Value> = expanded
                .iter()
                .map(|p| {
                    let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                    json!({ "path": p.display().to_string(), "size": size })
                })
                .collect();
            if let Some(out) = ctx.check_write_gate(
                "video.upload-file",
                &format!("{} files", expanded.len()),
                false,
                json!({
                    "files": preview_files,
                    "limit": limit,
                    "chunk_size": chunk_size,
                    "output_manifest": output.as_ref().map(|p| p.display().to_string()),
                }),
            )? {
                return Ok(out);
            }

            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let videos = upload(&expanded, &bili, line, limit, chunk_size, ctx.proxy.as_deref())
                .await?;
            let manifest = json!({
                "account_mid": bili.login_info.token_info.mid,
                "uploaded_at": chrono::Utc::now().to_rfc3339(),
                "videos": videos,
            });
            if let Some(out_path) = output {
                let bytes = serde_json::to_vec_pretty(&manifest)
                    .map_err(|e| AppError::Custom(format!("序列化上传清单失败: {e}")))?;
                write_atomic_file(&out_path, &bytes, false)?;
            }
            let human = format!(
                "成功上传 {} 个视频文件:\n{}",
                manifest["videos"].as_array().map_or(0, Vec::len),
                videos
                    .iter()
                    .enumerate()
                    .map(|(i, v)| format!(
                        "  P{} filename={} title={}",
                        i + 1,
                        v.filename,
                        v.title.as_deref().unwrap_or("-")
                    ))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            Ok((manifest, human))
        }
        VideoWriteAction::UploadCover { image_path } => {
            let path = expand_path(image_path);
            validate_cover_file(&path)?;
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if let Some(out) = ctx.check_write_gate(
                "video.upload-cover",
                &path.display().to_string(),
                false,
                json!({ "image_path": path.display().to_string(), "size": size }),
            )? {
                return Ok(out);
            }
            let bytes = std::fs::read(&path)
                .map_err(|e| AppError::Custom(format!("读取封面文件 {} 失败: {e}", path.display())))?;
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let cover_url = bili
                .cover_up(&bytes)
                .await
                .change_context(AppError::Unknown)?;
            let data = json!({
                "cover_url": cover_url,
                "source_path": path.display().to_string(),
                "size": size,
            });
            let human = format!("封面上传成功: {cover_url}");
            Ok((data, human))
        }
        VideoWriteAction::Publish {
            config,
            draft,
            template,
            videos_json,
            submit,
            force,
            studio,
        } => {
            let mut merged = build_merged_studio(
                ctx,
                studio,
                config.as_deref(),
                draft.as_deref(),
                template.as_deref(),
            )
            .await?;
            if let Some(vj) = videos_json.as_deref() {
                merged.videos = parse_videos_json_arg(vj)?;
            }
            let report = precheck_studio(&merged, &[], now_unix_secs(), None, None);
            if !report.valid {
                bail!(AppError::Custom(format!(
                    "[INVALID_ARGUMENT] 投稿预检未通过:\n- {}",
                    report.errors.join("\n- ")
                )));
            }
            let submit_opt = submit.unwrap_or(SubmitOption::App);
            let filenames: Vec<String> = merged.videos.iter().map(|v| v.filename.clone()).collect();
            let ledger = UploadLedger::load(&ctx.config_dir);
            let local_mid = read_cookie_mid(&ctx.user_cookie);
            if !force
                && let Some(mid) = local_mid
                && let Some(dup) = ledger.find_duplicate(mid, &[], &filenames)
            {
                bail!(AppError::Custom(format!(
                    "[DUPLICATE_SUBMISSION] 检测到重复投稿：相同视频清单已由账号 {mid} 提交过（bvid={}, aid={}）。如确需再次投稿请传入 --force",
                    dup.bvid.as_deref().unwrap_or("-"),
                    dup.aid.map(|a| a.to_string()).unwrap_or_else(|| "-".into())
                )));
            }

            let preview = json!({
                "submit": format!("{submit_opt:?}"),
                "studio": serde_json::to_value(&merged).unwrap_or_default(),
                "precheck": report,
            });
            if let Some(out) = ctx.check_write_gate("video.publish", &merged.title, true, preview)?
            {
                return Ok(out);
            }

            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let mid = bili.login_info.token_info.mid;
            if !force
                && let Some(dup) = ledger.find_duplicate(mid, &[], &filenames)
            {
                bail!(AppError::Custom(format!(
                    "[DUPLICATE_SUBMISSION] 检测到重复投稿：原稿件 bvid={}。使用 --force 覆盖",
                    dup.bvid.as_deref().unwrap_or("-")
                )));
            }
            upload_local_cover_if_needed(&mut merged, &bili).await?;
            let resp = submit_studio(&bili, &merged, &submit_opt, ctx.proxy.as_deref()).await?;
            record_ledger_entry(&ctx.config_dir, mid, &merged.title, &resp, Vec::new(), filenames);
            Ok(format_submit_output(&merged.title, &resp, merged.videos.len()))
        }
        VideoWriteAction::Upload {
            submit,
            video_paths,
            config,
            template,
            line,
            limit,
            chunk_size,
            force,
            studio,
        } => {
            let expanded: Vec<PathBuf> = video_paths.into_iter().map(expand_path).collect();
            // 当 --config 已指定且未传位置 video_paths 时，校验配置并走配置化批量投稿链路。
            if expanded.is_empty()
                && let Some(cfg_path) = config.as_ref()
            {
                let cfg_path = expand_path(cfg_path.clone());
                let meta = std::fs::metadata(&cfg_path).map_err(|e| {
                    AppError::Custom(format!(
                        "[NOT_FOUND] 投稿配置文件不存在或无法读取 {}: {e}",
                        cfg_path.display()
                    ))
                })?;
                if !meta.is_file() {
                    bail!(AppError::Custom(format!(
                        "[INVALID_ARGUMENT] 投稿配置路径不是普通文件: {}",
                        cfg_path.display()
                    )));
                }
                let parsed_cfg = biliup::uploader::load_config(&cfg_path).map_err(|e| {
                    AppError::Custom(format!(
                        "[INVALID_ARGUMENT] 解析投稿配置文件 {} 失败: {e}",
                        cfg_path.display()
                    ))
                })?;
                let mut patterns: Vec<String> = parsed_cfg.streamers.keys().cloned().collect();
                patterns.sort();
                let effective_submit = submit
                    .clone()
                    .unwrap_or_else(|| parsed_cfg.submit.clone());
                let preview = json!({
                    "mode": "config",
                    "config": cfg_path.display().to_string(),
                    "submit": format!("{effective_submit:?}"),
                    "chunk_size": chunk_size.or(parsed_cfg.chunk_size),
                    "streamers_count": patterns.len(),
                    "patterns": patterns,
                });
                if let Some(out) = ctx.check_write_gate(
                    "video.upload",
                    &cfg_path.display().to_string(),
                    true,
                    preview,
                )? {
                    return Ok(out);
                }
                crate::uploader::upload_by_config(
                    cfg_path.clone(),
                    ctx.user_cookie.clone(),
                    chunk_size,
                    submit,
                    ctx.proxy.as_deref(),
                )
                .await?;
                let data = json!({
                    "submitted": true,
                    "mode": "config",
                    "config": cfg_path.display().to_string(),
                    "streamers_count": parsed_cfg.streamers.len(),
                });
                let human = format!(
                    "已按配置文件完成投稿（共 {} 组匹配规则）: {}",
                    parsed_cfg.streamers.len(),
                    cfg_path.display()
                );
                return Ok((data, human));
            }
            let mut merged = build_merged_studio(
                ctx,
                studio,
                config.as_deref(),
                None,
                template.as_deref(),
            )
            .await?;
            if merged.title.trim().is_empty()
                && let Some(first) = expanded.first()
            {
                merged.title = default_title_from_path(first)?;
            }

            let fingerprints = compute_file_fingerprints(&expanded)?;
            let ledger = UploadLedger::load(&ctx.config_dir);
            let local_mid = read_cookie_mid(&ctx.user_cookie);
            let report = precheck_studio(
                &merged,
                &expanded,
                now_unix_secs(),
                local_mid,
                Some((&ledger, &fingerprints)),
            );
            if !report.valid {
                bail!(AppError::Custom(format!(
                    "[INVALID_ARGUMENT] 投稿预检未通过:\n- {}",
                    report.errors.join("\n- ")
                )));
            }
            if !force && let Some(dup) = &report.duplicate {
                bail!(AppError::Custom(format!(
                    "[DUPLICATE_SUBMISSION] 检测到重复投稿：原稿件 bvid={} (aid={})；如确需再次投稿请加 --force",
                    dup["bvid"].as_str().unwrap_or("-"),
                    dup["aid"]
                )));
            }

            let submit_opt = submit.unwrap_or(SubmitOption::App);
            let preview = json!({
                "submit": format!("{submit_opt:?}"),
                "video_paths": expanded.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                "limit": limit,
                "chunk_size": chunk_size,
                "studio": serde_json::to_value(&merged).unwrap_or_default(),
                "precheck": report,
            });
            if let Some(out) = ctx.check_write_gate("video.upload", &merged.title, true, preview)?
            {
                return Ok(out);
            }

            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let mid = bili.login_info.token_info.mid;
            if !force
                && let Some(dup) = ledger.find_duplicate(mid, &fingerprints, &[])
            {
                bail!(AppError::Custom(format!(
                    "[DUPLICATE_SUBMISSION] 检测到重复投稿：原稿件 bvid={}；使用 --force 覆盖",
                    dup.bvid.as_deref().unwrap_or("-")
                )));
            }
            upload_local_cover_if_needed(&mut merged, &bili).await?;
            merged.videos =
                upload(&expanded, &bili, line, limit, chunk_size, ctx.proxy.as_deref()).await?;
            let filenames: Vec<String> = merged.videos.iter().map(|v| v.filename.clone()).collect();
            let resp = submit_studio(&bili, &merged, &submit_opt, ctx.proxy.as_deref()).await?;
            record_ledger_entry(&ctx.config_dir, mid, &merged.title, &resp, fingerprints, filenames);
            Ok(format_submit_output(&merged.title, &resp, merged.videos.len()))
        }
        VideoWriteAction::Draft(draft_args) => Box::pin(run_draft(draft_args, ctx)).await,
        VideoWriteAction::List {
            is_pubing,
            pubed,
            not_pubed,
            from_page,
            max_pages,
        } => {
            let status = match (is_pubing, pubed, not_pubed) {
                (true, false, false) => "is_pubing",
                (false, true, false) => "pubed",
                (false, false, true) => "not_pubed",
                _ => "is_pubing,pubed,not_pubed",
            };
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let page = bili
                .recent_archives_page(status, from_page, max_pages)
                .await
                .change_context(AppError::Unknown)?;
            let human = if page.archives.is_empty() {
                "暂无稿件".to_string()
            } else {
                let mut lines = vec![format!(
                    "共 {} 条稿件（第 {}/{} 页）:",
                    page.total, page.from_page, page.total_pages
                )];
                for arc in &page.archives {
                    lines.push(format!(
                        "{} | av{} | {} | {} ({})",
                        arc.bvid, arc.aid, arc.title, arc.state_desc, arc.state
                    ));
                }
                lines.join("\n")
            };
            let data = serde_json::to_value(&page).unwrap_or_default();
            Ok((data, human))
        }
        VideoWriteAction::Status { vid } => {
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let view = bili
                .video_data(&vid, ctx.proxy.as_deref())
                .await
                .change_context(AppError::Unknown)?;
            let archives = bili
                .recent_archives("is_pubing,pubed,not_pubed", 1, Some(5))
                .await
                .unwrap_or_default();
            let matched = archives.iter().find(|a| vid.matches(a));
            let archive_obj = &view["archive"];
            let state = matched
                .map(|a| a.state as i64)
                .or_else(|| archive_obj["state"].as_i64())
                .unwrap_or(0);
            let state_desc = matched
                .map(|a| a.state_desc.clone())
                .or_else(|| archive_obj["state_desc"].as_str().map(str::to_string))
                .unwrap_or_else(|| describe_archive_state(state).to_string());
            let reject_reason = matched
                .map(|a| a.reject_reason.clone())
                .or_else(|| archive_obj["reject_reason"].as_str().map(str::to_string))
                .unwrap_or_default();
            let reject_reason_url = matched
                .map(|a| a.reject_reason_url.clone())
                .or_else(|| archive_obj["reject_reason_url"].as_str().map(str::to_string))
                .unwrap_or_default();
            let bvid = archive_obj["bvid"]
                .as_str()
                .map(str::to_string)
                .or_else(|| matched.map(|a| a.bvid.clone()))
                .unwrap_or_default();
            let aid = archive_obj["aid"]
                .as_u64()
                .or_else(|| matched.map(|a| a.aid))
                .unwrap_or(0);
            let title = archive_obj["title"]
                .as_str()
                .map(str::to_string)
                .or_else(|| matched.map(|a| a.title.clone()))
                .unwrap_or_default();
            let dtime = archive_obj["dtime"]
                .as_u64()
                .or_else(|| matched.map(|a| a.dtime))
                .unwrap_or(0);
            let data = json!({
                "vid": vid.to_string(),
                "aid": aid,
                "bvid": bvid,
                "title": title,
                "state": state,
                "state_desc": state_desc,
                "reject_reason": reject_reason,
                "reject_reason_url": reject_reason_url,
                "dtime": dtime,
                "videos_count": view["videos"].as_array().map_or(0, Vec::len),
            });
            let mut human = format!(
                "稿件 {bvid} (av{aid}) `{title}`\n状态: {state_desc} (state={state})"
            );
            if !reject_reason.is_empty() {
                human.push_str(&format!("\n退回原因: {reject_reason}"));
            }
            if !reject_reason_url.is_empty() {
                human.push_str(&format!("\n申诉/说明链接: {reject_reason_url}"));
            }
            Ok((data, human))
        }
        VideoWriteAction::Precheck {
            video_paths,
            config,
            draft,
            template,
            online,
            studio,
        } => {
            let expanded: Vec<PathBuf> = video_paths.into_iter().map(expand_path).collect();
            let mut merged = build_merged_studio(
                ctx,
                studio,
                config.as_deref(),
                draft.as_deref(),
                template.as_deref(),
            )
            .await?;
            if merged.title.trim().is_empty()
                && let Some(first) = expanded.first()
                && let Ok(t) = default_title_from_path(first)
            {
                merged.title = t;
            }
            let ledger = UploadLedger::load(&ctx.config_dir);
            let local_mid = read_cookie_mid(&ctx.user_cookie);
            let fingerprints = compute_file_fingerprints(&expanded).unwrap_or_default();
            let mut report = precheck_studio(
                &merged,
                &expanded,
                now_unix_secs(),
                local_mid,
                Some((&ledger, &fingerprints)),
            );

            if online {
                match login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await {
                    Ok(bili) => {
                        report.checks.push(PrecheckCheck {
                            name: "online.auth".into(),
                            status: "ok".into(),
                            message: format!("登录态有效 (mid={})", bili.login_info.token_info.mid),
                        });
                        match bili.archive_pre().await {
                            Ok(pre) => {
                                let valid_tid = tid_exists_in_archive_pre(&pre, merged.tid);
                                if valid_tid {
                                    report.checks.push(PrecheckCheck {
                                        name: "online.tid".into(),
                                        status: "ok".into(),
                                        message: format!("分区 tid={} 在在线分区列表中有效", merged.tid),
                                    });
                                } else {
                                    let msg = format!(
                                        "分区 tid={} 未出现在 B 站在线可用分区列表中",
                                        merged.tid
                                    );
                                    report.errors.push(msg.clone());
                                    report.valid = false;
                                    report.checks.push(PrecheckCheck {
                                        name: "online.tid".into(),
                                        status: "error".into(),
                                        message: msg,
                                    });
                                }
                            }
                            Err(e) => {
                                report.warnings.push(format!("在线拉取分区列表失败: {e}"));
                            }
                        }
                    }
                    Err(e) => {
                        let msg = format!("在线登录态校验失败: {e}");
                        report.errors.push(msg.clone());
                        report.valid = false;
                        report.checks.push(PrecheckCheck {
                            name: "online.auth".into(),
                            status: "error".into(),
                            message: msg,
                        });
                    }
                }
            }

            let human = format_precheck_human(&report);
            let data = serde_json::to_value(&report).unwrap_or_default();
            Ok((data, human))
        }
        VideoWriteAction::Edit {
            vid,
            mut changes,
            to_end,
        } => {
            if let Some(cover) = changes.cover.as_deref()
                && !cover.trim().is_empty()
                && !cover.starts_with("http://")
                && !cover.starts_with("https://")
            {
                let path = expand_path(PathBuf::from(cover));
                validate_cover_file(&path)?;
            }
            let preview = json!({
                "vid": vid.to_string(),
                "to_end": to_end,
                "changes": serde_json::to_value(&changes).unwrap_or_default(),
            });
            if let Some(out) = ctx.check_write_gate("video.edit", &vid.to_string(), false, preview)?
            {
                return Ok(out);
            }
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            if to_end {
                let others = bili
                    .scheduled_archives()
                    .await
                    .change_context(AppError::Unknown)?;
                let last = others
                    .iter()
                    .filter(|a| !vid.matches(a))
                    .map(|a| a.dtime)
                    .max()
                    .ok_or_else(|| {
                        AppError::Custom("没有其他定时稿件，请使用 --dtime 指定发布时间".into())
                    })?;
                let next = u32::try_from(last)
                    .ok()
                    .and_then(|t| t.checked_add(86_400))
                    .ok_or_else(|| AppError::Custom("队尾发布时间超出支持范围".into()))?;
                changes.dtime = Some(next);
            }
            if let Some(cover) = &mut changes.cover
                && !cover.trim().is_empty()
                && !cover.starts_with("http://")
                && !cover.starts_with("https://")
            {
                let path = expand_path(PathBuf::from(cover.as_str()));
                validate_cover_file(&path)?;
                let bytes = std::fs::read(&path)
                    .map_err(|e| AppError::Custom(format!("读取封面 {} 失败: {e}", path.display())))?;
                *cover = bili
                    .cover_up(&bytes)
                    .await
                    .change_context(AppError::Unknown)?;
            }
            let ret = bili
                .edit_archive(&vid, changes, ctx.proxy.as_deref())
                .await
                .change_context(AppError::Unknown)?;
            Ok((
                json!({ "vid": vid.to_string(), "result": ret }),
                format!("已更新稿件 {vid}"),
            ))
        }
        VideoWriteAction::Visibility {
            vid,
            only_self,
            public,
        } => {
            let target_val: u8 = if only_self { 1 } else { 0 };
            let label = if only_self { "仅自己可见" } else { "公开可见" };
            if let Some(out) = ctx.check_write_gate(
                "video.visibility",
                &vid.to_string(),
                public,
                json!({ "vid": vid.to_string(), "is_only_self": target_val, "visibility": label }),
            )? {
                return Ok(out);
            }
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let ret = bili
                .edit_archive(
                    &vid,
                    ArchiveEdit {
                        is_only_self: Some(target_val),
                        ..Default::default()
                    },
                    ctx.proxy.as_deref(),
                )
                .await
                .change_context(AppError::Unknown)?;
            Ok((
                json!({ "vid": vid.to_string(), "is_only_self": target_val, "visibility": label, "result": ret }),
                format!("已将稿件 {vid} 设为「{label}」"),
            ))
        }
        VideoWriteAction::Append {
            submit,
            vid,
            video_paths,
            line,
            limit,
            chunk_size,
        } => {
            let expanded: Vec<PathBuf> = video_paths.into_iter().map(expand_path).collect();
            validate_video_paths(&expanded)?;
            let submit_opt = submit.unwrap_or(SubmitOption::App);
            if let Some(out) = ctx.check_write_gate(
                "video.append",
                &vid.to_string(),
                false,
                json!({
                    "vid": vid.to_string(),
                    "video_paths": expanded.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                    "submit": format!("{submit_opt:?}"),
                }),
            )? {
                return Ok(out);
            }
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let mut uploaded =
                upload(&expanded, &bili, line, limit, chunk_size, ctx.proxy.as_deref()).await?;
            let added = uploaded.len();
            let mut studio = bili
                .studio_data(&vid, ctx.proxy.as_deref())
                .await
                .change_context(AppError::Unknown)?;
            studio.videos.append(&mut uploaded);
            let ret = match submit_opt {
                SubmitOption::App => bili
                    .edit_by_app(&studio, ctx.proxy.as_deref())
                    .await
                    .change_context(AppError::Unknown)?,
                _ => bili
                    .edit_by_web(&studio)
                    .await
                    .change_context(AppError::Unknown)?,
            };
            Ok((
                json!({ "vid": vid.to_string(), "appended": added, "total_parts": studio.videos.len(), "result": ret }),
                format!(
                    "已向稿件 {vid} 追加 {added} 个分P（当前共 {} P）",
                    studio.videos.len()
                ),
            ))
        }
        VideoWriteAction::Delete { vid } => {
            if let Some(out) = ctx.check_write_gate(
                "video.delete",
                &vid.to_string(),
                true,
                json!({
                    "vid": vid.to_string(),
                    "warning": "删除稿件为不可逆高风险操作，将从 B 站永久移除该稿件",
                }),
            )? {
                return Ok(out);
            }
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let view = bili
                .video_data(&vid, ctx.proxy.as_deref())
                .await
                .change_context(AppError::Unknown)?;
            let aid = view["archive"]["aid"]
                .as_u64()
                .filter(|&a| a > 0)
                .ok_or_else(|| AppError::Custom(format!("无法从稿件 {vid} 解析有效 aid")))?;
            let csrf = extract_csrf_from_bili(&bili)?;
            let resp: Value = bili
                .client
                .post("https://member.bilibili.com/x/web/archive/delete")
                .form(&[("aid", aid.to_string()), ("csrf", csrf)])
                .send()
                .await
                .map_err(|e| AppError::Custom(format!("请求删除稿件接口失败: {e}")))?
                .json()
                .await
                .map_err(|e| AppError::Custom(format!("解析删除稿件响应失败: {e}")))?;
            let code = resp.get("code").and_then(Value::as_i64).unwrap_or(-1);
            if code != 0 {
                let msg = resp
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误");
                bail!(AppError::Custom(format!(
                    "[UPSTREAM_ERROR] 删除稿件 {vid} 失败 (code={code}): {msg}"
                )));
            }
            Ok((
                json!({ "deleted": true, "vid": vid.to_string(), "aid": aid, "response": resp }),
                format!("已删除稿件 {vid} (av{aid})"),
            ))
        }
        VideoWriteAction::Categories => {
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let pre = bili
                .archive_pre()
                .await
                .change_context(AppError::Unknown)?;
            let categories = extract_categories(&pre);
            let mut lines = vec!["分区 ID | 分区名 | 父分区 | 说明".to_string()];
            for c in &categories {
                lines.push(format!(
                    "{} | {} | {} | {}",
                    c["id"],
                    c["name"].as_str().unwrap_or("-"),
                    c["parent_name"].as_str().unwrap_or("-"),
                    c["desc"].as_str().unwrap_or("")
                ));
            }
            Ok((
                json!({ "items": categories, "total": categories.len() }),
                lines.join("\n"),
            ))
        }
        VideoWriteAction::RecommendTags {
            title,
            tid,
            filename,
        } => {
            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let raw = bili
                .recommend_tag(tid, &title, &filename)
                .await
                .change_context(AppError::Unknown)?;
            let tags: Vec<String> = raw
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            item.get("tag")
                                .and_then(Value::as_str)
                                .or_else(|| item.as_str())
                                .map(str::to_string)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let human = if tags.is_empty() {
                "未返回推荐标签".to_string()
            } else {
                format!("推荐标签 ({}): {}", tags.len(), tags.join(", "))
            };
            Ok((
                json!({ "tid": tid, "title": title, "tags": tags, "raw": raw }),
                human,
            ))
        }
    }
}

async fn run_draft(args: DraftArgs, ctx: &CreatorContext) -> AppResult<CommandOutput> {
    let drafts_dir = ctx.config_dir.join("drafts");
    match args.action {
        DraftAction::List => {
            let mut drafts = Vec::new();
            if drafts_dir.is_dir()
                && let Ok(entries) = std::fs::read_dir(&drafts_dir)
            {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) == Some("json")
                        && let Ok(text) = std::fs::read_to_string(&path)
                        && let Ok(d) = serde_json::from_str::<VideoDraft>(&text)
                    {
                        drafts.push(d);
                    }
                }
            }
            drafts.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            let items: Vec<Value> = drafts
                .iter()
                .map(|d| {
                    json!({
                        "name": d.name,
                        "title": d.studio.title,
                        "tid": d.studio.tid,
                        "tag": d.studio.tag,
                        "dtime": d.studio.dtime,
                        "video_paths_count": d.video_paths.len(),
                        "uploaded_videos_count": d.studio.videos.len(),
                        "updated_at": d.updated_at,
                    })
                })
                .collect();
            let human = if drafts.is_empty() {
                "暂无本地投稿草稿".to_string()
            } else {
                let mut lines = vec!["草稿名 | 标题 | 分区 | 视频数 | 更新时间".to_string()];
                for d in &drafts {
                    lines.push(format!(
                        "{} | {} | {} | {}(已传{}) | {}",
                        d.name,
                        if d.studio.title.is_empty() {
                            "-"
                        } else {
                            &d.studio.title
                        },
                        d.studio.tid,
                        d.video_paths.len(),
                        d.studio.videos.len(),
                        d.updated_at
                    ));
                }
                lines.join("\n")
            };
            Ok((json!({ "items": items, "total": items.len() }), human))
        }
        DraftAction::Get { name } => {
            let draft = load_draft(&ctx.config_dir, &name)?;
            let data = serde_json::to_value(&draft).unwrap_or_default();
            let human = serde_json::to_string_pretty(&data).unwrap_or_default();
            Ok((data, human))
        }
        DraftAction::Save {
            name,
            from_config,
            template,
            video_paths,
            videos_json,
            submit,
            line,
            studio,
        } => {
            validate_draft_name(&name)?;
            let mut merged = build_merged_studio(
                ctx,
                studio,
                from_config.as_deref(),
                None,
                template.as_deref(),
            )
            .await?;
            if let Some(vj) = videos_json.as_deref() {
                merged.videos = parse_videos_json_arg(vj)?;
            }
            if let Some(dtime) = merged.dtime {
                validate_dtime_ahead(dtime, now_unix_secs())?;
            }
            let now = chrono::Utc::now().to_rfc3339();
            let created_at = load_draft(&ctx.config_dir, &name)
                .map(|old| old.created_at)
                .unwrap_or_else(|_| now.clone());
            let draft = VideoDraft {
                name: name.clone(),
                studio: merged,
                video_paths: video_paths.into_iter().map(expand_path).collect(),
                submit: submit.map(|s| format!("{s:?}")),
                line: line.and_then(|l| {
                    clap::ValueEnum::to_possible_value(&l).map(|pv| pv.get_name().to_string())
                }),
                created_at,
                updated_at: now,
            };
            let data = serde_json::to_value(&draft).unwrap_or_default();
            if let Some(out) = ctx.check_write_gate("video.draft.save", &name, false, data.clone())?
            {
                return Ok(out);
            }
            save_draft(&ctx.config_dir, &draft)?;
            let human = format!(
                "已保存草稿 `{}` -> {}",
                name,
                draft_file_path(&ctx.config_dir, &name)?.display()
            );
            Ok((data, human))
        }
        DraftAction::Delete { name } => {
            let path = draft_file_path(&ctx.config_dir, &name)?;
            if !path.exists() {
                bail!(AppError::Custom(format!("[NOT_FOUND] 草稿不存在: {name}")));
            }
            if let Some(out) = ctx.check_write_gate(
                "video.draft.delete",
                &name,
                true,
                json!({ "name": name, "path": path.display().to_string() }),
            )? {
                return Ok(out);
            }
            std::fs::remove_file(&path)
                .map_err(|e| AppError::Custom(format!("删除草稿 {} 失败: {e}", path.display())))?;
            Ok((
                json!({ "deleted": true, "name": name }),
                format!("已删除草稿 `{name}`"),
            ))
        }
        DraftAction::Publish {
            name,
            submit,
            line,
            limit,
            chunk_size,
            force,
        } => {
            let mut draft = load_draft(&ctx.config_dir, &name)?;
            let report = precheck_studio(&draft.studio, &draft.video_paths, now_unix_secs(), None, None);
            if !report.valid {
                bail!(AppError::Custom(format!(
                    "[INVALID_ARGUMENT] 草稿 `{name}` 预检未通过:\n- {}",
                    report.errors.join("\n- ")
                )));
            }
            let submit_opt = submit
                .or_else(|| draft.submit.as_deref().and_then(parse_submit_option))
                .unwrap_or(SubmitOption::App);
            let effective_line = line.or_else(|| {
                draft
                    .line
                    .as_deref()
                    .and_then(|l| <UploadLine as clap::ValueEnum>::from_str(l, true).ok())
            });

            if let Some(out) = ctx.check_write_gate(
                "video.draft.publish",
                &name,
                true,
                json!({
                    "draft": name,
                    "submit": format!("{submit_opt:?}"),
                    "needs_upload": draft.studio.videos.is_empty(),
                    "video_paths": draft.video_paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                    "studio": serde_json::to_value(&draft.studio).unwrap_or_default(),
                }),
            )? {
                return Ok(out);
            }

            let bili = login_by_cookies(ctx.user_cookie.clone(), ctx.proxy.as_deref()).await?;
            let mid = bili.login_info.token_info.mid;
            let fingerprints = if !draft.video_paths.is_empty() {
                compute_file_fingerprints(&draft.video_paths)?
            } else {
                Vec::new()
            };
            let ledger = UploadLedger::load(&ctx.config_dir);
            let existing_names: Vec<String> = draft
                .studio
                .videos
                .iter()
                .map(|v| v.filename.clone())
                .collect();
            if !force
                && let Some(dup) = ledger.find_duplicate(mid, &fingerprints, &existing_names)
            {
                bail!(AppError::Custom(format!(
                    "[DUPLICATE_SUBMISSION] 草稿 `{name}` 命中重复投稿记录（bvid={}）；使用 --force 覆盖",
                    dup.bvid.as_deref().unwrap_or("-")
                )));
            }

            upload_local_cover_if_needed(&mut draft.studio, &bili).await?;
            if draft.studio.videos.is_empty() {
                draft.studio.videos = upload(
                    &draft.video_paths,
                    &bili,
                    effective_line,
                    limit,
                    chunk_size,
                    ctx.proxy.as_deref(),
                )
                .await?;
            }
            let filenames: Vec<String> = draft
                .studio
                .videos
                .iter()
                .map(|v| v.filename.clone())
                .collect();
            let resp =
                submit_studio(&bili, &draft.studio, &submit_opt, ctx.proxy.as_deref()).await?;
            record_ledger_entry(
                &ctx.config_dir,
                mid,
                &draft.studio.title,
                &resp,
                fingerprints,
                filenames,
            );
            Ok(format_submit_output(
                &draft.studio.title,
                &resp,
                draft.studio.videos.len(),
            ))
        }
    }
}

/// 校验草稿名称，严防路径穿越。
pub fn validate_draft_name(name: &str) -> AppResult<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        bail!(AppError::Custom(
            "[INVALID_ARGUMENT] 草稿名长度需在 1..=64 之间".into()
        ));
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.starts_with('.')
        || trimmed.chars().any(|c| c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        bail!(AppError::Custom(format!(
            "[INVALID_ARGUMENT] 草稿名包含非法字符: `{name}`"
        )));
    }
    Ok(())
}

pub fn draft_file_path(config_dir: &Path, name: &str) -> AppResult<PathBuf> {
    validate_draft_name(name)?;
    Ok(config_dir.join("drafts").join(format!("{}.json", name.trim())))
}

pub fn save_draft(config_dir: &Path, draft: &VideoDraft) -> AppResult<PathBuf> {
    let path = draft_file_path(config_dir, &draft.name)?;
    let bytes = serde_json::to_vec_pretty(draft)
        .map_err(|e| AppError::Custom(format!("序列化草稿失败: {e}")))?;
    write_atomic_file(&path, &bytes, false)?;
    Ok(path)
}

pub fn load_draft(config_dir: &Path, name: &str) -> AppResult<VideoDraft> {
    let path = draft_file_path(config_dir, name)?;
    if !path.exists() {
        bail!(AppError::Custom(format!("[NOT_FOUND] 草稿不存在: {name}")));
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| AppError::Custom(format!("读取草稿 {} 失败: {e}", path.display())))?;
    serde_json::from_str(&text)
        .map_err(|e| Report::new(AppError::Custom(format!("解析草稿 {} 失败: {e}", path.display()))))
}

/// 校验定时投稿时间戳（必须距今 > 4 小时）。
pub fn validate_dtime_ahead(dtime: u32, now_secs: u64) -> AppResult<()> {
    let min_allowed = now_secs.saturating_add(MIN_SCHEDULE_AHEAD.as_secs());
    if u64::from(dtime) <= min_allowed {
        bail!(AppError::Custom(format!(
            "[INVALID_ARGUMENT] 定时发布时间 dtime={dtime} 必须晚于当前时间至少 4 小时（须大于 {min_allowed}）"
        )));
    }
    Ok(())
}

/// 离线综合投稿预检（纯函数，可直接用于单测与 `--dry-run`）。
pub fn precheck_studio(
    studio: &Studio,
    video_paths: &[PathBuf],
    now_secs: u64,
    account_mid: Option<u64>,
    ledger_check: Option<(&UploadLedger, &[FileFingerprint])>,
) -> PrecheckReport {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut checks = Vec::new();

    // 1. 标题（非空且 ≤ 80 字符）
    let title = studio.title.trim();
    let title_chars = title.chars().count();
    if title.is_empty() {
        let msg = "稿件标题不能为空".to_string();
        errors.push(msg.clone());
        checks.push(PrecheckCheck {
            name: "title".into(),
            status: "error".into(),
            message: msg,
        });
    } else if title_chars > MAX_TITLE_CHARS {
        let msg = format!("稿件标题超过 {MAX_TITLE_CHARS} 字上限（当前 {title_chars} 字）");
        errors.push(msg.clone());
        checks.push(PrecheckCheck {
            name: "title".into(),
            status: "error".into(),
            message: msg,
        });
    } else {
        checks.push(PrecheckCheck {
            name: "title".into(),
            status: "ok".into(),
            message: format!("标题长度合规 ({title_chars}/{MAX_TITLE_CHARS})"),
        });
    }

    // 2. 分区 tid
    if studio.tid == 0 {
        let msg = "投稿分区 tid 必须大于 0".to_string();
        errors.push(msg.clone());
        checks.push(PrecheckCheck {
            name: "tid".into(),
            status: "error".into(),
            message: msg,
        });
    } else {
        checks.push(PrecheckCheck {
            name: "tid".into(),
            status: "ok".into(),
            message: format!("分区 tid={}", studio.tid),
        });
    }

    // 3. 标签（≤ 12 个，单个 ≤ 20 字符）
    let tags: Vec<&str> = studio
        .tag
        .split([',', '，'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if tags.len() > MAX_TAGS_COUNT {
        let msg = format!(
            "视频标签数量超过 {MAX_TAGS_COUNT} 个上限（当前 {} 个）",
            tags.len()
        );
        errors.push(msg.clone());
        checks.push(PrecheckCheck {
            name: "tags".into(),
            status: "error".into(),
            message: msg,
        });
    } else if let Some(too_long) = tags.iter().find(|t| t.chars().count() > MAX_TAG_CHARS) {
        let msg = format!("标签 `{too_long}` 超过 {MAX_TAG_CHARS} 字上限");
        errors.push(msg.clone());
        checks.push(PrecheckCheck {
            name: "tags".into(),
            status: "error".into(),
            message: msg,
        });
    } else if tags.is_empty() {
        let msg = "未设置视频标签（建议至少填写 1 个标签以提升推荐）".to_string();
        warnings.push(msg.clone());
        checks.push(PrecheckCheck {
            name: "tags".into(),
            status: "warn".into(),
            message: msg,
        });
    } else {
        checks.push(PrecheckCheck {
            name: "tags".into(),
            status: "ok".into(),
            message: format!("已设置 {} 个标签", tags.len()),
        });
    }

    // 4. 版权与转载来源
    if !matches!(studio.copyright, 1 | 2) {
        let msg = format!("版权类型 copyright 只能为 1(自制) 或 2(转载)，当前 {}", studio.copyright);
        errors.push(msg.clone());
        checks.push(PrecheckCheck {
            name: "copyright".into(),
            status: "error".into(),
            message: msg,
        });
    } else if studio.copyright == 2 && studio.source.trim().is_empty() {
        let msg = "转载稿件 (copyright=2) 必须填写转载来源 (--source)".to_string();
        errors.push(msg.clone());
        checks.push(PrecheckCheck {
            name: "copyright".into(),
            status: "error".into(),
            message: msg,
        });
    } else {
        checks.push(PrecheckCheck {
            name: "copyright".into(),
            status: "ok".into(),
            message: if studio.copyright == 1 {
                "自制稿件".into()
            } else {
                format!("转载稿件，来源已填 ({})", studio.source.trim())
            },
        });
    }

    // 5. 定时发布时间
    if let Some(dtime) = studio.dtime {
        if let Err(err) = validate_dtime_ahead(dtime, now_secs) {
            let msg = err.to_string();
            errors.push(msg.clone());
            checks.push(PrecheckCheck {
                name: "dtime".into(),
                status: "error".into(),
                message: msg,
            });
        } else {
            checks.push(PrecheckCheck {
                name: "dtime".into(),
                status: "ok".into(),
                message: format!("定时发布时间 dtime={dtime} 合规"),
            });
        }
    }

    // 6. 封面存在性与可读性
    let cover = studio.cover.trim();
    if !cover.is_empty() && !cover.starts_with("http://") && !cover.starts_with("https://") {
        let path = expand_path(PathBuf::from(cover));
        match validate_cover_file(&path) {
            Ok(()) => checks.push(PrecheckCheck {
                name: "cover".into(),
                status: "ok".into(),
                message: format!("本地封面可读: {}", path.display()),
            }),
            Err(e) => {
                let msg = e.to_string();
                errors.push(msg.clone());
                checks.push(PrecheckCheck {
                    name: "cover".into(),
                    status: "error".into(),
                    message: msg,
                });
            }
        }
    }

    // 7. 视频文件或已上传分P校验
    if video_paths.is_empty() && studio.videos.is_empty() {
        let msg = "未指定待上传的视频文件，也未提供已上传的 videos 清单".to_string();
        errors.push(msg.clone());
        checks.push(PrecheckCheck {
            name: "videos".into(),
            status: "error".into(),
            message: msg,
        });
    } else if !video_paths.is_empty() {
        match validate_video_paths(video_paths) {
            Ok(()) => checks.push(PrecheckCheck {
                name: "videos".into(),
                status: "ok".into(),
                message: format!("{} 个本地视频文件均存在且可读", video_paths.len()),
            }),
            Err(e) => {
                let msg = e.to_string();
                errors.push(msg.clone());
                checks.push(PrecheckCheck {
                    name: "videos".into(),
                    status: "error".into(),
                    message: msg,
                });
            }
        }
    } else {
        let bad = studio
            .videos
            .iter()
            .any(|v| v.filename.trim().is_empty());
        if bad {
            let msg = "已上传视频清单中存在空 filename".to_string();
            errors.push(msg.clone());
            checks.push(PrecheckCheck {
                name: "videos".into(),
                status: "error".into(),
                message: msg,
            });
        } else {
            checks.push(PrecheckCheck {
                name: "videos".into(),
                status: "ok".into(),
                message: format!("已关联 {} 个已上传分P", studio.videos.len()),
            });
        }
    }

    // 8. 防重复投稿检查
    let mut duplicate = None;
    if let (Some(mid), Some((ledger, fps))) = (account_mid, ledger_check) {
        let names: Vec<String> = studio.videos.iter().map(|v| v.filename.clone()).collect();
        if let Some(hit) = ledger.find_duplicate(mid, fps, &names) {
            let msg = format!(
                "检测到疑似重复投稿（原 bvid={}, 提交于 {}）",
                hit.bvid.as_deref().unwrap_or("-"),
                hit.submitted_at
            );
            warnings.push(msg.clone());
            checks.push(PrecheckCheck {
                name: "duplicate".into(),
                status: "warn".into(),
                message: msg,
            });
            duplicate = Some(serde_json::to_value(hit).unwrap_or_default());
        } else {
            checks.push(PrecheckCheck {
                name: "duplicate".into(),
                status: "ok".into(),
                message: "未发现重复投稿记录".into(),
            });
        }
    }

    PrecheckReport {
        valid: errors.is_empty(),
        errors,
        warnings,
        checks,
        duplicate,
    }
}

/// 计算本地视频文件的稳定指纹（规范路径 + 大小 + 修改秒 + 首尾 64KiB SHA-256）。
pub fn compute_file_fingerprints(paths: &[PathBuf]) -> AppResult<Vec<FileFingerprint>> {
    const SAMPLE_BYTES: usize = 64 * 1024;
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let canonical = p
            .canonicalize()
            .map_err(|e| AppError::Custom(format!("视频文件不存在或无法访问 {}: {e}", p.display())))?;
        let meta = std::fs::metadata(&canonical)
            .map_err(|e| AppError::Custom(format!("读取视频元数据失败 {}: {e}", canonical.display())))?;
        let size = meta.len();
        let modified_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        let mut file = std::fs::File::open(&canonical)
            .map_err(|e| AppError::Custom(format!("打开视频文件失败 {}: {e}", canonical.display())))?;
        let mut hasher = Sha256::new();
        hasher.update(size.to_le_bytes());
        let mut buf = vec![0u8; size.min(SAMPLE_BYTES as u64) as usize];
        if !buf.is_empty() {
            file.read_exact(&mut buf).ok();
            hasher.update(&buf);
        }
        if size > SAMPLE_BYTES as u64 {
            let tail_offset = size.saturating_sub(SAMPLE_BYTES as u64);
            if file.seek(SeekFrom::Start(tail_offset)).is_ok() {
                let mut tail = vec![0u8; SAMPLE_BYTES];
                if let Ok(n) = file.read(&mut tail) {
                    hasher.update(&tail[..n]);
                }
            }
        }
        let digest = hasher.finalize();
        let content_hash: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        out.push(FileFingerprint {
            path: canonical.display().to_string(),
            size,
            modified_secs,
            content_hash,
        });
    }
    Ok(out)
}

pub fn parse_videos_json_arg(raw: &str) -> AppResult<Vec<Video>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!(AppError::Custom("[INVALID_ARGUMENT] --videos-json 不能为空".into()));
    }
    let content = if trimmed.starts_with('[') || trimmed.starts_with('{') {
        trimmed.to_string()
    } else {
        let path = expand_path(PathBuf::from(trimmed));
        std::fs::read_to_string(&path).map_err(|e| {
            AppError::Custom(format!(
                "读取视频清单文件 {} 失败: {e}",
                path.display()
            ))
        })?
    };
    let val: Value = serde_json::from_str(&content)
        .map_err(|e| AppError::Custom(format!("[INVALID_ARGUMENT] 解析视频清单 JSON 失败: {e}")))?;
    let list_val = if val.is_array() {
        val
    } else if let Some(v) = val.get("videos") {
        v.clone()
    } else {
        bail!(AppError::Custom(
            "[INVALID_ARGUMENT] 视频清单应为 JSON 数组或包含 `videos` 字段的对象".into()
        ));
    };
    let videos: Vec<Video> = serde_json::from_value(list_val)
        .map_err(|e| AppError::Custom(format!("[INVALID_ARGUMENT] 视频清单条目格式无效: {e}")))?;
    if videos.is_empty() {
        bail!(AppError::Custom("[INVALID_ARGUMENT] 视频清单不能为空".into()));
    }
    Ok(videos)
}

async fn build_merged_studio(
    ctx: &CreatorContext,
    cli_studio: Studio,
    config_path: Option<&Path>,
    draft_name: Option<&str>,
    template_ref: Option<&str>,
) -> AppResult<Studio> {
    if config_path.is_some() && draft_name.is_some() {
        bail!(AppError::Custom(
            "[INVALID_ARGUMENT] `--config` 与 `--draft` 不能同时指定，请仅选择其一".into()
        ));
    }
    let mut base: Studio = if let Some(name) = draft_name {
        load_draft(&ctx.config_dir, name)?.studio
    } else if let Some(path) = config_path {
        load_studio_from_file(&expand_path(path.to_path_buf()))?
    } else {
        serde_json::from_value(json!({ "tid": 171, "title": "" }))
            .map_err(|e| AppError::Custom(format!("初始化默认 Studio 失败: {e}")))?
    };

    if let Some(tpl_name) = template_ref {
        let bridge = ctx.service_bridge()?;
        let tpl = bridge
            .get_template(tpl_name)
            .await?
            .ok_or_else(|| AppError::Custom(format!("[NOT_FOUND] 投稿模板不存在: {tpl_name}")))?;
        apply_template_to_studio(&tpl, &mut base);
    }

    // 显式命令行字段覆盖基础元数据
    if !cli_studio.title.trim().is_empty() {
        base.title = cli_studio.title;
    }
    if cli_studio.tid != 171 || base.tid == 0 {
        base.tid = cli_studio.tid;
    }
    if cli_studio.tid_v2.is_some() {
        base.tid_v2 = cli_studio.tid_v2;
    }
    if cli_studio.copyright != 1 {
        base.copyright = cli_studio.copyright;
    }
    if !cli_studio.source.trim().is_empty() {
        base.source = cli_studio.source;
    }
    if !cli_studio.cover.trim().is_empty() {
        base.cover = cli_studio.cover;
    }
    if !cli_studio.desc.trim().is_empty() {
        base.desc = cli_studio.desc;
    }
    if !cli_studio.dynamic.trim().is_empty() {
        base.dynamic = cli_studio.dynamic;
    }
    if !cli_studio.tag.trim().is_empty() {
        base.tag = cli_studio.tag;
    }
    if cli_studio.dtime.is_some() {
        base.dtime = cli_studio.dtime;
    }
    if cli_studio.interactive != 0 {
        base.interactive = cli_studio.interactive;
    }
    if cli_studio.mission_id.is_some() {
        base.mission_id = cli_studio.mission_id;
    }
    if cli_studio.dolby != 0 {
        base.dolby = cli_studio.dolby;
    }
    if cli_studio.lossless_music != 0 {
        base.lossless_music = cli_studio.lossless_music;
    }
    if cli_studio.no_reprint != 0 {
        base.no_reprint = cli_studio.no_reprint;
    }
    if cli_studio.is_only_self.is_some() {
        base.is_only_self = cli_studio.is_only_self;
    }
    if cli_studio.charging_pay != 0 {
        base.charging_pay = cli_studio.charging_pay;
    }
    if cli_studio.up_selection_reply {
        base.up_selection_reply = true;
    }
    if cli_studio.up_close_reply {
        base.up_close_reply = true;
    }
    if cli_studio.up_close_danmu {
        base.up_close_danmu = true;
    }
    if cli_studio.extra_fields.is_some() {
        base.extra_fields = cli_studio.extra_fields;
    }
    Ok(base)
}

fn load_studio_from_file(path: &Path) -> AppResult<Studio> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| AppError::Custom(format!("读取配置文件 {} 失败: {e}", path.display())))?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let mut val: Value = match ext.as_deref() {
        Some("toml") => {
            let tv: toml::Value = toml::from_str(&raw)
                .map_err(|e| AppError::Custom(format!("解析 TOML 配置失败: {e}")))?;
            serde_json::to_value(tv)
                .map_err(|e| AppError::Custom(format!("转换 TOML 配置失败: {e}")))?
        }
        Some("yaml" | "yml") => serde_yaml::from_str(&raw)
            .map_err(|e| AppError::Custom(format!("解析 YAML 配置失败: {e}")))?,
        _ => serde_json::from_str(&raw)
            .map_err(|e| AppError::Custom(format!("解析 JSON 配置失败: {e}")))?,
    };
    // 兼容 `studio` 包装键或 `template` 导出格式
    if let Some(inner) = val.get("studio").cloned() {
        val = inner;
    } else if let Some(obj) = val.as_object_mut() {
        if let Some(tags) = obj.remove("tags").and_then(|v| v.as_array().cloned()) {
            let joined = tags
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(",");
            obj.entry("tag").or_insert_with(|| Value::String(joined));
        }
        if let Some(d) = obj.remove("description") {
            obj.entry("desc").or_insert(d);
        }
        if let Some(c) = obj.remove("cover_path") {
            obj.entry("cover").or_insert(c);
        }
        if let Some(s) = obj.remove("copyright_source") {
            obj.entry("source").or_insert(s);
        }
        obj.entry("tid").or_insert_with(|| json!(171));
        obj.entry("title").or_insert_with(|| json!(""));
    }
    serde_json::from_value(val)
        .map_err(|e| Report::new(AppError::Custom(format!("解析 Studio 元数据失败: {e}"))))
}

async fn upload_local_cover_if_needed(studio: &mut Studio, bili: &BiliBili) -> AppResult<()> {
    let cover = studio.cover.trim();
    if !cover.is_empty() && !cover.starts_with("http://") && !cover.starts_with("https://") {
        cover_up(studio, bili).await?;
    }
    Ok(())
}

async fn submit_studio(
    bili: &BiliBili,
    studio: &Studio,
    submit: &SubmitOption,
    proxy: Option<&str>,
) -> AppResult<Value> {
    let resp = match submit {
        SubmitOption::BCutAndroid => bili
            .submit_by_bcut_android(studio, proxy)
            .await
            .change_context(AppError::Unknown)?,
        SubmitOption::Web => bili
            .submit_by_web(studio, proxy)
            .await
            .change_context(AppError::Unknown)?,
        _ => bili
            .submit_by_app(studio, proxy)
            .await
            .change_context(AppError::Unknown)?,
    };
    Ok(serde_json::to_value(resp).unwrap_or_default())
}

fn record_ledger_entry(
    config_dir: &Path,
    account_mid: u64,
    title: &str,
    resp: &Value,
    file_fingerprints: Vec<FileFingerprint>,
    video_filenames: Vec<String>,
) {
    let bvid = resp
        .pointer("/data/bvid")
        .and_then(Value::as_str)
        .map(str::to_string);
    let aid = resp.pointer("/data/aid").and_then(Value::as_u64);
    let mut ledger = UploadLedger::load(config_dir);
    ledger.record(LedgerEntry {
        account_mid,
        title: title.to_string(),
        bvid,
        aid,
        file_fingerprints,
        video_filenames,
        submitted_at: chrono::Utc::now().to_rfc3339(),
    });
    let _ = ledger.save(config_dir);
}

fn format_submit_output(title: &str, resp: &Value, videos_count: usize) -> CommandOutput {
    let bvid = resp
        .pointer("/data/bvid")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let aid = resp.pointer("/data/aid").and_then(Value::as_u64);
    let data = json!({
        "submitted": true,
        "title": title,
        "bvid": bvid,
        "aid": aid,
        "videos_count": videos_count,
        "response": resp,
    });
    let human = format!(
        "投稿成功: `{title}` -> bvid={bvid} (aid={}, 共 {videos_count} P)",
        aid.map(|a| a.to_string()).unwrap_or_else(|| "-".into())
    );
    (data, human)
}

fn validate_video_paths(paths: &[PathBuf]) -> AppResult<()> {
    if paths.is_empty() {
        bail!(AppError::Custom("[INVALID_ARGUMENT] 请至少提供一个视频文件路径".into()));
    }
    for p in paths {
        let meta = std::fs::metadata(p).map_err(|e| {
            AppError::Custom(format!("[NOT_FOUND] 视频文件不存在或无法读取 {}: {e}", p.display()))
        })?;
        if !meta.is_file() {
            bail!(AppError::Custom(format!(
                "[INVALID_ARGUMENT] 路径不是普通文件: {}",
                p.display()
            )));
        }
        if meta.len() == 0 {
            bail!(AppError::Custom(format!(
                "[INVALID_ARGUMENT] 视频文件为空 (0 B): {}",
                p.display()
            )));
        }
        std::fs::File::open(p).map_err(|e| {
            AppError::Custom(format!("[PERMISSION_DENIED] 无法打开视频文件 {}: {e}", p.display()))
        })?;
    }
    Ok(())
}

fn validate_cover_file(path: &Path) -> AppResult<()> {
    let meta = std::fs::metadata(path).map_err(|e| {
        AppError::Custom(format!("[NOT_FOUND] 封面文件不存在 {}: {e}", path.display()))
    })?;
    if !meta.is_file() {
        bail!(AppError::Custom(format!(
            "[INVALID_ARGUMENT] 封面路径不是普通文件: {}",
            path.display()
        )));
    }
    if meta.len() == 0 {
        bail!(AppError::Custom(format!(
            "[INVALID_ARGUMENT] 封面文件为空: {}",
            path.display()
        )));
    }
    if meta.len() > MAX_COVER_BYTES {
        bail!(AppError::Custom(format!(
            "[INVALID_ARGUMENT] 封面文件过大 ({} bytes > 20 MiB): {}",
            meta.len(),
            path.display()
        )));
    }
    Ok(())
}

fn default_title_from_path(path: &Path) -> AppResult<String> {
    path.file_stem()
        .filter(|s| !s.is_empty())
        .or_else(|| path.file_name())
        .map(|s| s.to_string_lossy().trim().to_string())
        .filter(|s| !s.is_empty() && s != "." && s != "..")
        .ok_or_else(|| {
            Report::new(AppError::Custom(format!(
                "无法从文件名推导标题，请显式传入 --title: {}",
                path.display()
            )))
        })
}

fn read_cookie_mid(cookie_path: &Path) -> Option<u64> {
    let raw = std::fs::read_to_string(cookie_path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.pointer("/token_info/mid").and_then(Value::as_u64)
}

fn extract_csrf_from_bili(bili: &BiliBili) -> AppResult<String> {
    bili.login_info
        .cookie_info
        .get("cookies")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|c| c.get("name").and_then(Value::as_str) == Some("bili_jct"))
                .and_then(|c| c.get("value").and_then(Value::as_str))
        })
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            Report::new(AppError::Custom(
                "[AUTH_REQUIRED] 凭据中缺少 bili_jct (CSRF Token)，请重新登录".into(),
            ))
        })
}

fn extract_categories(pre: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(list) = pre.pointer("/data/typelist").and_then(Value::as_array) else {
        return out;
    };
    for parent in list {
        let parent_id = parent.get("id").and_then(Value::as_u64).unwrap_or(0);
        let parent_name = parent
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(children) = parent.get("children").and_then(Value::as_array) {
            for child in children {
                out.push(json!({
                    "id": child.get("id").and_then(Value::as_u64).unwrap_or(0),
                    "name": child.get("name").and_then(Value::as_str).unwrap_or_default(),
                    "desc": child.get("desc").and_then(Value::as_str).unwrap_or_default(),
                    "parent_id": parent_id,
                    "parent_name": parent_name,
                }));
            }
        } else {
            out.push(json!({
                "id": parent_id,
                "name": parent_name,
                "desc": parent.get("desc").and_then(Value::as_str).unwrap_or_default(),
                "parent_id": 0,
                "parent_name": "",
            }));
        }
    }
    out
}

fn tid_exists_in_archive_pre(pre: &Value, tid: u16) -> bool {
    let target = u64::from(tid);
    extract_categories(pre)
        .iter()
        .any(|c| c.get("id").and_then(Value::as_u64) == Some(target))
}

fn describe_archive_state(state: i64) -> &'static str {
    match state {
        0 => "开放浏览",
        -1 => "待审",
        -2 => "被打回",
        -3 => "网警锁定",
        -4 => "被锁定",
        -6 => "修复待审",
        -7 => "暂缓审核",
        -9 => "等待转码",
        -10 => "延迟审核",
        -16 => "转码失败",
        -30 => "创建已提交/审核中",
        -40 => "定时发布",
        -100 => "用户删除",
        _ => "未知状态",
    }
}

fn parse_submit_option(raw: &str) -> Option<SubmitOption> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "app" => Some(SubmitOption::App),
        "web" => Some(SubmitOption::Web),
        "bcutandroid" | "b-cut-android" | "b_cut_android" => Some(SubmitOption::BCutAndroid),
        _ => None,
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn format_precheck_human(report: &PrecheckReport) -> String {
    let mut lines = vec![format!(
        "投稿预检结果: {}",
        if report.valid { "通过 (OK)" } else { "未通过 (FAILED)" }
    )];
    for check in &report.checks {
        lines.push(format!("  [{}] {}: {}", check.status.to_uppercase(), check.name, check.message));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: VideoWriteArgs,
    }

    fn make_studio(title: &str, tid: u16, tag: &str) -> Studio {
        serde_json::from_value(json!({
            "title": title,
            "tid": tid,
            "tag": tag,
            "copyright": 1,
        }))
        .unwrap()
    }

    #[test]
    fn video_write_subcommands_parse_all_variants() {
        assert!(Wrapper::try_parse_from(["video", "upload-file", "a.mp4", "b.mp4", "--limit", "4", "-o", "manifest.json"]).is_ok());
        assert!(Wrapper::try_parse_from(["video", "upload-cover", "cover.jpg"]).is_ok());
        assert!(Wrapper::try_parse_from(["video", "publish", "--draft", "my-draft", "--videos-json", "manifest.json", "--force"]).is_ok());
        assert!(Wrapper::try_parse_from(["video", "upload", "a.mp4", "--template", "game", "--title", "测试"]).is_ok());
        assert!(Wrapper::try_parse_from(["video", "draft", "save", "d1", "--title", "草稿", "--video-path", "a.mp4"]).is_ok());
        assert!(Wrapper::try_parse_from(["video", "status", "BV1xx411c7mD"]).is_ok());
        assert!(Wrapper::try_parse_from(["video", "visibility", "BV1xx411c7mD", "--only-self"]).is_ok());
        assert!(Wrapper::try_parse_from(["video", "visibility", "BV1xx411c7mD", "--only-self", "--public"]).is_err());
        assert!(Wrapper::try_parse_from(["video", "delete", "av12345"]).is_ok());
        assert!(Wrapper::try_parse_from(["video", "categories"]).is_ok());
        assert!(Wrapper::try_parse_from(["video", "recommend-tags", "--title", "Rust教程", "--tid", "188"]).is_ok());
    }

    #[test]
    fn precheck_catches_title_over_80_chars_too_many_tags_missing_files_and_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("demo.mp4");
        std::fs::write(&video, b"fake mp4 payload bytes").unwrap();

        // 1. 81-char Chinese title fails
        let long_title = "测".repeat(81);
        let studio = make_studio(&long_title, 171, "Rust,CLI");
        let report = precheck_studio(&studio, std::slice::from_ref(&video), 1_700_000_000, None, None);
        assert!(!report.valid);
        assert!(report.errors.iter().any(|e| e.contains("80")));

        // 2. 13 tags fails
        let thirteen_tags = (1..=13).map(|i| format!("t{i}")).collect::<Vec<_>>().join(",");
        let studio = make_studio("正常标题", 171, &thirteen_tags);
        let report = precheck_studio(&studio, std::slice::from_ref(&video), 1_700_000_000, None, None);
        assert!(!report.valid);
        assert!(report.errors.iter().any(|e| e.contains("12")));

        // 3. Missing video file & reprint without source fail
        let mut studio = make_studio("转载测试", 171, "搬运");
        studio.copyright = 2;
        let report = precheck_studio(&studio, &[dir.path().join("missing.mp4")], 1_700_000_000, None, None);
        assert!(!report.valid);
        assert!(report.errors.len() >= 2);

        // 4. Scheduled dtime within 4 hours fails
        let mut studio = make_studio("定时测试", 171, "测试");
        studio.dtime = Some(1_700_000_000 + 3600);
        let report = precheck_studio(&studio, std::slice::from_ref(&video), 1_700_000_000, None, None);
        assert!(!report.valid);
        assert!(report.errors.iter().any(|e| e.contains("4 小时")));

        // 5. Duplicate submission detected via UploadLedger
        let fps = compute_file_fingerprints(std::slice::from_ref(&video)).unwrap();
        let mut ledger = UploadLedger::default();
        ledger.record(LedgerEntry {
            account_mid: 42,
            title: "首次投稿".into(),
            bvid: Some("BV1duplicate00".into()),
            aid: Some(999),
            file_fingerprints: fps.clone(),
            video_filenames: vec!["upos_key_1".into()],
            submitted_at: "2026-01-01T00:00:00Z".into(),
        });
        let ok_studio = make_studio("再次投稿", 171, "Rust");
        let report = precheck_studio(
            &ok_studio,
            std::slice::from_ref(&video),
            1_700_000_000,
            Some(42),
            Some((&ledger, &fps)),
        );
        assert!(report.valid);
        assert_eq!(
            report.duplicate.as_ref().unwrap()["bvid"],
            json!("BV1duplicate00")
        );
    }

    #[tokio::test]
    async fn draft_save_get_list_delete_and_path_traversal_guard() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = CreatorContext::with_dirs(
            dir.path().to_path_buf(),
            dir.path().join("cfg"),
            dir.path().join("cookies.json"),
        );

        // Reject path traversal
        assert!(validate_draft_name("../escape").is_err());
        assert!(validate_draft_name("a/b").is_err());
        assert!(validate_draft_name("..").is_err());

        // Reject dtime <= now + 4h
        let bad_dtime_studio: Studio = serde_json::from_value(json!({
            "title": "定时失败",
            "tid": 171,
            "dtime": 1_000_000_000u32,
        }))
        .unwrap();
        assert!(
            run_draft(
                DraftArgs {
                    action: DraftAction::Save {
                        name: "bad-sched".into(),
                        from_config: None,
                        template: None,
                        video_paths: vec![],
                        videos_json: None,
                        submit: None,
                        line: None,
                        studio: bad_dtime_studio,
                    }
                },
                &ctx
            )
            .await
            .is_err()
        );

        // Save valid draft
        let good_studio: Studio = serde_json::from_value(json!({
            "title": "我的草稿标题",
            "tid": 188,
            "tag": "科技,Rust",
            "dtime": (now_unix_secs() + 5 * 3600) as u32,
        }))
        .unwrap();
        run_draft(
            DraftArgs {
                action: DraftAction::Save {
                    name: "episode-1".into(),
                    from_config: None,
                    template: None,
                    video_paths: vec![PathBuf::from("ep1.mp4")],
                    videos_json: Some(r#"[{"filename":"k1","title":"P1","desc":""}]"#.into()),
                    submit: Some(SubmitOption::Web),
                    line: None,
                    studio: good_studio,
                },
            },
            &ctx,
        )
        .await
        .unwrap();

        let (listed, _) = run_draft(DraftArgs { action: DraftAction::List }, &ctx)
            .await
            .unwrap();
        assert_eq!(listed["total"], 1);
        assert_eq!(listed["items"][0]["name"], "episode-1");

        let (got, _) = run_draft(
            DraftArgs {
                action: DraftAction::Get {
                    name: "episode-1".into(),
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(got["studio"]["title"], "我的草稿标题");
        assert_eq!(got["studio"]["videos"][0]["filename"], "k1");

        // Delete requires confirmation
        assert!(
            run_draft(
                DraftArgs {
                    action: DraftAction::Delete {
                        name: "episode-1".into()
                    }
                },
                &ctx
            )
            .await
            .is_err()
        );
        ctx.confirmed = true;
        let (deleted, _) = run_draft(
            DraftArgs {
                action: DraftAction::Delete {
                    name: "episode-1".into(),
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(deleted["deleted"], true);
    }

    #[test]
    fn parse_videos_json_accepts_inline_array_and_manifest_file() {
        let arr = parse_videos_json_arg(r#"[{"filename":"f1","title":"T1","desc":""}]"#).unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0].filename, "f1");

        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("manifest.json");
        std::fs::write(
            &manifest,
            r#"{"account_mid":1,"videos":[{"filename":"f2","title":"T2","desc":"d"}]}"#,
        )
        .unwrap();
        let from_file = parse_videos_json_arg(manifest.to_str().unwrap()).unwrap();
        assert_eq!(from_file.len(), 1);
        assert_eq!(from_file[0].filename, "f2");
    }

    #[tokio::test]
    async fn high_risk_gates_config_upload_draft_conflict_and_edit_cover_validation() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("demo.mp4");
        std::fs::write(&video, b"fake video bytes").unwrap();
        let mut ctx = CreatorContext::with_dirs(
            dir.path().to_path_buf(),
            dir.path().join("cfg"),
            dir.path().join("cookies.json"),
        );

        // 1. video publish with both --config and --draft fails with explicit conflict
        let cfg_file = dir.path().join("upload.yaml");
        std::fs::write(
            &cfg_file,
            "streamers:\n  \"*.mp4\":\n    title: \"配置投稿\"\n    tid: 171\n    tag: \"Rust\"\n",
        )
        .unwrap();
        let conflict_err = run(
            VideoWriteArgs {
                action: VideoWriteAction::Publish {
                    config: Some(cfg_file.clone()),
                    draft: Some("d1".into()),
                    template: None,
                    videos_json: Some(r#"[{"filename":"k1","title":"P1","desc":""}]"#.into()),
                    submit: None,
                    force: false,
                    studio: make_studio("冲突测试", 171, "Rust"),
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(conflict_err.to_string().contains("--config"));
        assert!(conflict_err.to_string().contains("--draft"));

        // 2. video publish requires --yes (high_risk = true)
        let pub_err = run(
            VideoWriteArgs {
                action: VideoWriteAction::Publish {
                    config: None,
                    draft: None,
                    template: None,
                    videos_json: Some(r#"[{"filename":"k1","title":"P1","desc":""}]"#.into()),
                    submit: None,
                    force: false,
                    studio: make_studio("高风险发布", 171, "Rust"),
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(pub_err.to_string().contains("CONFIRMATION_REQUIRED"));

        // 3. video upload requires --yes (both positional and --config without positional video_paths)
        let up_err = run(
            VideoWriteArgs {
                action: VideoWriteAction::Upload {
                    submit: None,
                    video_paths: vec![video.clone()],
                    config: None,
                    template: None,
                    line: None,
                    limit: 3,
                    chunk_size: None,
                    force: false,
                    studio: make_studio("高风险上传", 171, "Rust"),
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(up_err.to_string().contains("CONFIRMATION_REQUIRED"));

        let cfg_up_err = run(
            VideoWriteArgs {
                action: VideoWriteAction::Upload {
                    submit: None,
                    video_paths: vec![],
                    config: Some(cfg_file.clone()),
                    template: None,
                    line: None,
                    limit: 3,
                    chunk_size: None,
                    force: false,
                    studio: make_studio("", 171, ""),
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(cfg_up_err.to_string().contains("CONFIRMATION_REQUIRED"));

        // --dry-run on video upload --config <file> without positional paths succeeds with preview
        ctx.dry_run = true;
        let (cfg_preview, _) = run(
            VideoWriteArgs {
                action: VideoWriteAction::Upload {
                    submit: None,
                    video_paths: vec![],
                    config: Some(cfg_file.clone()),
                    template: None,
                    line: None,
                    limit: 3,
                    chunk_size: None,
                    force: false,
                    studio: make_studio("", 171, ""),
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(cfg_preview["dry_run"], true);
        assert_eq!(cfg_preview["high_risk"], true);
        assert_eq!(cfg_preview["preview"]["mode"], "config");
        assert_eq!(cfg_preview["preview"]["streamers_count"], 1);
        ctx.dry_run = false;

        // 4. video visibility --public requires --yes, while --only-self previews as non-high-risk
        let vis_err = run(
            VideoWriteArgs {
                action: VideoWriteAction::Visibility {
                    vid: "BV1xx411c7mD".parse().unwrap(),
                    only_self: false,
                    public: true,
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(vis_err.to_string().contains("CONFIRMATION_REQUIRED"));

        ctx.dry_run = true;
        let (vis_self_preview, _) = run(
            VideoWriteArgs {
                action: VideoWriteAction::Visibility {
                    vid: "BV1xx411c7mD".parse().unwrap(),
                    only_self: true,
                    public: false,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(vis_self_preview["high_risk"], false);
        ctx.dry_run = false;

        // 5. video draft publish requires --yes
        let mut draft_studio = make_studio("草稿发布", 171, "Rust");
        draft_studio.videos = parse_videos_json_arg(r#"[{"filename":"k1","title":"P1","desc":""}]"#).unwrap();
        save_draft(
            &ctx.config_dir,
            &VideoDraft {
                name: "pub-draft".into(),
                studio: draft_studio,
                video_paths: vec![],
                submit: None,
                line: None,
                created_at: "2026-01-01T00:00:00Z".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
        let dp_err = run_draft(
            DraftArgs {
                action: DraftAction::Publish {
                    name: "pub-draft".into(),
                    submit: None,
                    line: None,
                    limit: 3,
                    chunk_size: None,
                    force: false,
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(dp_err.to_string().contains("CONFIRMATION_REQUIRED"));

        // 6. video edit validates local cover file (rejects missing/empty cover)
        let empty_cover = dir.path().join("empty.jpg");
        std::fs::write(&empty_cover, b"").unwrap();
        let edit_err = run(
            VideoWriteArgs {
                action: VideoWriteAction::Edit {
                    vid: "BV1xx411c7mD".parse().unwrap(),
                    changes: ArchiveEdit {
                        cover: Some(empty_cover.display().to_string()),
                        ..Default::default()
                    },
                    to_end: false,
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(edit_err.to_string().contains("封面文件为空"));
    }
}
