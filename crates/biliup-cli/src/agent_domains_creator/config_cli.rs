//! 一.6 配置管理（`biliup config show|get|set|validate|init`）与服务状态探测（`biliup server status`）。
//!
//! - 默认全面脱敏所有凭据、Cookie、API Key 与密码字段（`--show-secrets` 仅在显式请求时展示明文）
//! - 同时支持读写服务层 SQLite/远端 `/v1/configuration` 与独立配置文件（`--file config.toml|yaml|json`）
//! - `biliup server status` 探测本机/远端 `biliup server` 运行状态、FFmpeg 能力、SQLite 与主机资源

use super::{
    CommandOutput, CreatorContext, format_bytes, is_sensitive_key, mask_secret_str,
    redact_sensitive_json, write_atomic_file,
};
use crate::server::api::redact;
use crate::server::auto_clip::settings::AutoClipConfig;
use crate::server::config::{Config, UserConfig};
use crate::server::errors::{AppError, AppResult};
use clap::{Args, Subcommand, ValueEnum};
use error_stack::{Report, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use url::Url;

#[derive(Args, Debug)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub action: ConfigAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ConfigFileFormat {
    Toml,
    Yaml,
    Json,
}

#[derive(Subcommand, Debug)]
pub enum ConfigAction {
    /// 查看当前生效配置（默认脱敏所有密钥、Cookie 与密码）
    Show {
        /// 读取指定配置文件（.toml / .yaml / .json），不传则读服务层数据库或远端配置
        #[arg(short, long)]
        file: Option<PathBuf>,
        /// 显示未脱敏的敏感配置（高敏感操作，谨慎使用）
        #[arg(long)]
        show_secrets: bool,
    },
    /// 按键名（支持点号路径如 `pool1_size`、`auto_clip.base_url`）读取单个配置项
    Get {
        /// 配置键名或点号路径
        key: String,
        /// 指定配置文件路径
        #[arg(short, long)]
        file: Option<PathBuf>,
        /// 显示未脱敏值
        #[arg(long)]
        show_secrets: bool,
    },
    /// 修改单个配置项并执行合法性校验（支持 JSON 字面量或字符串值）
    Set {
        /// 配置键名或点号路径（如 `pool1_size`、`lines`、`auto_clip.enabled`）
        key: String,
        /// 新值（自动解析 bool / number / null / JSON，否则按字符串处理）
        value: String,
        /// 写入指定配置文件而非服务层数据库
        #[arg(short, long)]
        file: Option<PathBuf>,
    },
    /// 校验配置语法、线程池、分段时长、遮挡与外部工具配置
    Validate {
        /// 校验指定配置文件（不传则校验服务层配置）
        #[arg(short, long)]
        file: Option<PathBuf>,
    },
    /// 初始化一份默认配置文件（config.toml / config.yaml / config.json）
    Init {
        /// 输出文件路径（默认为工作目录下的 `config.toml`）
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// 配置文件格式
        #[arg(long, value_enum, default_value = "toml")]
        format: ConfigFileFormat,
        /// 允许覆盖已存在的文件
        #[arg(long)]
        force: bool,
    },
}

/// `biliup server status` 参数结构体（供 Wave 2 挂载至 `biliup server status`）。
#[derive(Args, Debug, Clone, Default)]
pub struct ServerStatusArgs {
    /// 显式探测的服务端地址（如 `http://127.0.0.1:19159`）
    #[arg(long)]
    pub url: Option<Url>,
}

pub async fn run_config(args: ConfigArgs, ctx: &CreatorContext) -> AppResult<CommandOutput> {
    let bridge = ctx.service_bridge()?;

    match args.action {
        ConfigAction::Show { file, show_secrets } => {
            let (mut cfg, source) = load_config_source(file.as_deref(), &bridge).await?;
            if !show_secrets {
                redact::mask_api_keys(&mut cfg);
            }
            let mut val = serde_json::to_value(&cfg)
                .map_err(|e| AppError::Custom(format!("序列化配置失败: {e}")))?;
            if !show_secrets {
                redact_sensitive_json(&mut val);
            }
            let human = format!(
                "# 配置来源: {source}{}\n{}",
                if show_secrets { "" } else { "（敏感字段已自动脱敏）" },
                serde_json::to_string_pretty(&val).unwrap_or_default()
            );
            Ok((
                json!({
                    "source": source,
                    "redacted": !show_secrets,
                    "config": val,
                }),
                human,
            ))
        }
        ConfigAction::Get {
            key,
            file,
            show_secrets,
        } => {
            let (mut cfg, source) = load_config_source(file.as_deref(), &bridge).await?;
            if !show_secrets {
                redact::mask_api_keys(&mut cfg);
            }
            let mut root = serde_json::to_value(&cfg)
                .map_err(|e| AppError::Custom(format!("序列化配置失败: {e}")))?;
            if !show_secrets {
                redact_sensitive_json(&mut root);
            }
            let Some(found) = lookup_dotted_key(&root, &key) else {
                bail!(AppError::Custom(format!(
                    "[NOT_FOUND] 配置项 `{key}` 不存在"
                )));
            };
            let val = if !show_secrets && is_sensitive_key(&key) {
                match found {
                    Value::String(s) => Value::String(mask_secret_str(s)),
                    Value::Null => Value::Null,
                    _ => Value::String("[REDACTED]".into()),
                }
            } else {
                found.clone()
            };
            let human = format!(
                "{key} = {}",
                serde_json::to_string_pretty(&val).unwrap_or_default()
            );
            Ok((
                json!({
                    "source": source,
                    "key": key,
                    "value": val,
                    "redacted": !show_secrets,
                }),
                human,
            ))
        }
        ConfigAction::Set { key, value, file } => {
            let normalized_key = validate_and_normalize_config_key(&key)?;
            let (cfg, source) = load_config_source(file.as_deref(), &bridge).await?;
            let mut root = serde_json::to_value(&cfg)
                .map_err(|e| AppError::Custom(format!("序列化配置失败: {e}")))?;
            let parsed_val = parse_config_value(&value);
            set_dotted_key(&mut root, &normalized_key, parsed_val.clone())?;
            let mut updated: Config = serde_json::from_value(root).map_err(|e| {
                AppError::Custom(format!(
                    "[INVALID_ARGUMENT] 设置 `{key}` 后的配置格式无效: {e}"
                ))
            })?;
            validate_config_semantics(&mut updated)?;

            let preview_val = if is_sensitive_key(&key) {
                Value::String("[REDACTED]".into())
            } else {
                parsed_val.clone()
            };
            if let Some(out) = ctx.check_write_gate(
                "config.set",
                &format!("{source}:{key}"),
                false,
                json!({ "source": source, "key": key, "value": preview_val }),
            )? {
                return Ok(out);
            }

            if let Some(path) = file.as_deref() {
                save_config_file(path, &updated)?;
            } else {
                bridge.save_config(&updated).await?;
            }
            let data = json!({
                "updated": true,
                "source": source,
                "key": key,
                "value": preview_val,
            });
            let human = format!("已更新配置 `{key}` ({source})");
            Ok((data, human))
        }
        ConfigAction::Validate { file } => {
            let (mut cfg, source) = load_config_source(file.as_deref(), &bridge).await?;
            let mut errors = Vec::new();
            let mut warnings = Vec::new();

            cfg.normalize_segment_limits();
            if let Err(e) = cfg.validate_segment_limits() {
                errors.push(e.to_string());
            }
            if let Err(e) = cfg.validate_pool_sizes() {
                errors.push(e);
            }
            if let Err(e) = cfg.validate_mosaic() {
                errors.push(e);
            }
            if let Some(ff) = cfg
                .ffmpeg_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && !Path::new(ff).exists()
            {
                warnings.push(format!("配置的 ffmpeg_path 不存在: {ff}"));
            }
            if let Some(ref ac) = cfg.auto_clip
                && ac.enabled
            {
                if ac
                    .base_url
                    .as_deref()
                    .and_then(|u| Url::parse(u).ok())
                    .is_none()
                {
                    errors.push("auto_clip 已启用但 base_url 未配置或格式无效".into());
                }
                if ac.asr_model.as_deref().unwrap_or("").trim().is_empty() {
                    warnings.push("auto_clip 已启用但未设置 asr_model（建议如 whisper-1）".into());
                }
            }
            let rec_root = cfg.recording_root();
            let resolved_root = if rec_root.is_absolute() {
                rec_root.to_path_buf()
            } else {
                ctx.work_dir.join(rec_root)
            };
            if !resolved_root.exists() {
                warnings.push(format!(
                    "录制目录 {} 尚不存在（运行时需确保可创建）",
                    resolved_root.display()
                ));
            }

            let valid = errors.is_empty();
            let data = json!({
                "source": source,
                "valid": valid,
                "errors": errors,
                "warnings": warnings,
            });
            let mut lines = vec![format!(
                "配置校验 ({source}): {}",
                if valid { "通过 (OK)" } else { "失败 (INVALID)" }
            )];
            for err in data["errors"].as_array().into_iter().flatten() {
                lines.push(format!("  [ERROR] {}", err.as_str().unwrap_or_default()));
            }
            for warn in data["warnings"].as_array().into_iter().flatten() {
                lines.push(format!("  [WARN] {}", warn.as_str().unwrap_or_default()));
            }
            Ok((data, lines.join("\n")))
        }
        ConfigAction::Init {
            output,
            format,
            force,
        } => {
            let ext = match format {
                ConfigFileFormat::Toml => "toml",
                ConfigFileFormat::Yaml => "yaml",
                ConfigFileFormat::Json => "json",
            };
            let target = output.unwrap_or_else(|| ctx.work_dir.join(format!("config.{ext}")));
            if target.exists() && !force {
                bail!(AppError::Custom(format!(
                    "[CONFLICT] 配置文件已存在: {}（如需覆盖请传入 --force）",
                    target.display()
                )));
            }
            if let Some(out) = ctx.check_write_gate(
                "config.init",
                &target.display().to_string(),
                false,
                json!({ "output": target.display().to_string(), "format": ext, "force": force }),
            )? {
                return Ok(out);
            }
            let default_cfg = Config::default();
            save_config_file_with_format(&target, &default_cfg, format)?;
            let data = json!({
                "initialized": true,
                "path": target.display().to_string(),
                "format": ext,
            });
            let human = format!("已初始化默认配置文件: {}", target.display());
            Ok((data, human))
        }
    }
}

/// 执行 `biliup server status`：探测运行中服务状态与本机系统资源。
pub async fn run_server_status(
    args: ServerStatusArgs,
    ctx: &CreatorContext,
) -> AppResult<CommandOutput> {
    let bridge = ctx.service_bridge()?;
    let mut data = bridge.probe_server_status(args.url.as_ref()).await?;
    redact_sensitive_json(&mut data);

    let running = data["running"].as_bool().unwrap_or(false);
    let endpoint = data["endpoint"].as_str().unwrap_or("-");
    let cli_ver = data["cli_version"].as_str().unwrap_or("-");
    let ff_ok = data
        .pointer("/ffmpeg/available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cpus = data
        .pointer("/local_resources/cpu_logical_cores")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mem_used = data
        .pointer("/local_resources/memory_used_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mem_total = data
        .pointer("/local_resources/memory_total_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let mut lines = vec![
        format!(
            "biliup server 状态: {} ({endpoint})",
            if running { "运行中 (ONLINE)" } else { "未运行 (OFFLINE)" }
        ),
        format!(
            "CLI 版本: {cli_ver} | FFmpeg: {} | Fleet支持: {}",
            if ff_ok { "可用" } else { "不可用" },
            if cfg!(feature = "fleet-net") { "已编译" } else { "未启用" }
        ),
        format!(
            "本机资源: CPU {cpus} 核 | 内存 {} / {}",
            format_bytes(mem_used),
            format_bytes(mem_total)
        ),
    ];
    if let Some(rooms) = data
        .pointer("/server_status/rooms")
        .and_then(Value::as_array)
    {
        lines.push(format!("在线监控房间数: {}", rooms.len()));
    }
    if let Some(err) = data.get("probe_error").and_then(Value::as_str)
        && !running
    {
        lines.push(format!("探测说明: {err}"));
    }

    Ok((data, lines.join("\n")))
}

async fn load_config_source(
    file: Option<&Path>,
    bridge: &super::service_bridge::ServiceBridge,
) -> AppResult<(Config, String)> {
    if let Some(path) = file {
        let cfg = load_config_file(path)?;
        Ok((cfg, format!("file:{}", path.display())))
    } else {
        let cfg = bridge.get_config().await?;
        Ok((cfg, bridge.mode_label()))
    }
}

fn load_config_file(path: &Path) -> AppResult<Config> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if ext.as_deref() == Some("json") {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| AppError::Custom(format!("读取配置 {} 失败: {e}", path.display())))?;
        let mut cfg: Config = serde_json::from_str(&raw)
            .map_err(|e| AppError::Custom(format!("解析 JSON 配置失败: {e}")))?;
        validate_config_semantics(&mut cfg)?;
        return Ok(cfg);
    }
    Config::load(path)
}

fn save_config_file(path: &Path, cfg: &Config) -> AppResult<()> {
    let fmt = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("yaml" | "yml") => ConfigFileFormat::Yaml,
        Some("json") => ConfigFileFormat::Json,
        _ => ConfigFileFormat::Toml,
    };
    save_config_file_with_format(path, cfg, fmt)
}

fn save_config_file_with_format(
    path: &Path,
    cfg: &Config,
    fmt: ConfigFileFormat,
) -> AppResult<()> {
    let content = match fmt {
        ConfigFileFormat::Json => serde_json::to_string_pretty(cfg)
            .map_err(|e| AppError::Custom(format!("序列化 JSON 配置失败: {e}")))?,
        ConfigFileFormat::Yaml => serde_yaml::to_string(cfg)
            .map_err(|e| AppError::Custom(format!("序列化 YAML 配置失败: {e}")))?,
        ConfigFileFormat::Toml => {
            let mut val = serde_json::to_value(cfg)
                .map_err(|e| AppError::Custom(format!("转换配置失败: {e}")))?;
            strip_nulls(&mut val);
            let tv: toml::Value = serde_json::from_value(val)
                .map_err(|e| AppError::Custom(format!("转换 TOML 值失败: {e}")))?;
            toml::to_string_pretty(&tv)
                .map_err(|e| AppError::Custom(format!("序列化 TOML 配置失败: {e}")))?
        }
    };
    write_atomic_file(path, content.as_bytes(), true)
}

fn strip_nulls(v: &mut Value) {
    match v {
        Value::Object(map) => {
            map.retain(|_, val| !val.is_null());
            for val in map.values_mut() {
                strip_nulls(val);
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                strip_nulls(item);
            }
        }
        _ => {}
    }
}

fn validate_config_semantics(cfg: &mut Config) -> AppResult<()> {
    cfg.normalize_segment_limits();
    cfg.validate_segment_limits()?;
    cfg.validate_pool_sizes()
        .map_err(|m| Report::new(AppError::Custom(m)))?;
    cfg.validate_mosaic()
        .map_err(|m| Report::new(AppError::Custom(m)))?;
    Ok(())
}

pub fn lookup_dotted_key<'a>(root: &'a Value, dotted: &str) -> Option<&'a Value> {
    let mut cur = root;
    for part in dotted.split('.').map(str::trim).filter(|s| !s.is_empty()) {
        cur = cur.get(part)?;
    }
    Some(cur)
}

pub fn set_dotted_key(root: &mut Value, dotted: &str, new_val: Value) -> AppResult<()> {
    let parts: Vec<&str> = dotted
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        bail!(AppError::Custom("[INVALID_ARGUMENT] 配置键名不能为空".into()));
    }
    let mut cur = root;
    for part in &parts[..parts.len() - 1] {
        let obj = cur.as_object_mut().ok_or_else(|| {
            AppError::Custom(format!("[INVALID_ARGUMENT] 路径 `{part}` 不是对象类型"))
        })?;
        let entry = obj
            .entry((*part).to_string())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if entry.is_null() {
            *entry = Value::Object(serde_json::Map::new());
        }
        cur = entry;
    }
    let last = parts[parts.len() - 1];
    let obj = cur.as_object_mut().ok_or_else(|| {
        AppError::Custom(format!("[INVALID_ARGUMENT] 无法在非对象上设置键 `{last}`"))
    })?;
    obj.insert(last.to_string(), new_val);
    Ok(())
}

/// `Config` 全部合法顶层字段白名单（包含 `skip_serializing_if` 字段及 `douyu_device_id` 别名）。
const KNOWN_CONFIG_TOP_KEYS: &[&str] = &[
    "downloader",
    "mesio_media_proxy",
    "proxy",
    "recording_dir",
    "sync_save_dir",
    "ffmpeg_path",
    "render_fonts_dir",
    "danmaku_factory_path",
    "file_size",
    "segment_time",
    "filtering_threshold",
    "filename_prefix",
    "segment_processor_parallel",
    "uploader",
    "submit_api",
    "lines",
    "threads",
    "max_upload_limit",
    "delay",
    "event_loop_interval",
    "checker_sleep",
    "pool1_size",
    "pool2_size",
    "live_merge_minutes",
    "retention_hours",
    "min_free_space",
    "preview_transport",
    "preview_max_minutes",
    "auto_clip",
    "auto_clip_after_live",
    "use_live_cover",
    "douyu_cdn",
    "douyu_force_hs",
    "douyu_danmaku",
    "douyu_rate",
    "douyu_deviceId",
    "douyu_device_id",
    "douyu_cookie",
    "douyu_ltp0",
    "douyu_refresh_device_id",
    "douyu_auto_refresh",
    "douyu_codec",
    "douyu_disable_interactive_game",
    "huya_cdn",
    "huya_cdn_fallback",
    "huya_danmaku",
    "huya_max_ratio",
    "huya_protocol",
    "huya_imgplus",
    "huya_mobile_api",
    "huya_codec",
    "douyin_danmaku",
    "douyin_quality",
    "douyin_protocol",
    "douyin_double_screen",
    "douyin_true_origin",
    "kuaishou_cookie",
    "cc_protocol",
    "kila_protocol",
    "bilibili_danmaku",
    "bilibili_danmaku_detail",
    "bilibili_danmaku_raw",
    "bilibili_danmaku_preview",
    "bili_protocol",
    "bili_cdn",
    "bili_force_source",
    "bili_liveapi",
    "bili_fallback_api",
    "bili_cdn_fallback",
    "bili_hls_transcode_timeout",
    "bili_replace_cn01",
    "bili_qn",
    "bili_anonymous_origin",
    "youtube_prefer_vcodec",
    "youtube_prefer_acodec",
    "youtube_max_resolution",
    "youtube_max_videosize",
    "youtube_after_date",
    "youtube_before_date",
    "youtube_enable_download_live",
    "youtube_enable_download_playback",
    "youtube_danmaku",
    "ytb_danmaku",
    "twitch_danmaku",
    "twitch_disable_ads",
    "twitcasting_danmaku",
    "twitcasting_password",
    "twitcasting_quality",
    "streamers",
    "user",
    "loggers_level",
    "mosaic_config",
];

fn validate_and_normalize_config_key(dotted: &str) -> AppResult<String> {
    let parts: Vec<&str> = dotted
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        bail!(AppError::Custom("[INVALID_ARGUMENT] 配置键名不能为空".into()));
    }
    let top = parts[0];
    if !KNOWN_CONFIG_TOP_KEYS.contains(&top) {
        bail!(AppError::Custom(format!(
            "[INVALID_ARGUMENT] 未知的配置项 `{dotted}`：顶层字段 `{top}` 不在 Config 定义中（请用 `biliup config show` 查看可用字段）"
        )));
    }
    if parts.len() > 1 {
        match top {
            "auto_clip" => {
                if parts.len() != 2 {
                    bail!(AppError::Custom(format!(
                        "[INVALID_ARGUMENT] 未知的配置项 `{dotted}`：`auto_clip` 仅支持一级子字段"
                    )));
                }
                let schema = serde_json::to_value(AutoClipConfig::default()).unwrap_or_default();
                if !schema
                    .as_object()
                    .is_some_and(|m| m.contains_key(parts[1]))
                {
                    bail!(AppError::Custom(format!(
                        "[INVALID_ARGUMENT] 未知的配置项 `{dotted}`：`auto_clip` 下不存在字段 `{}`",
                        parts[1]
                    )));
                }
            }
            "user" => {
                if parts.len() != 2 {
                    bail!(AppError::Custom(format!(
                        "[INVALID_ARGUMENT] 未知的配置项 `{dotted}`：`user` 仅支持一级子字段"
                    )));
                }
                let schema = serde_json::to_value(UserConfig::default()).unwrap_or_default();
                if !schema
                    .as_object()
                    .is_some_and(|m| m.contains_key(parts[1]))
                {
                    bail!(AppError::Custom(format!(
                        "[INVALID_ARGUMENT] 未知的配置项 `{dotted}`：`user` 下不存在字段 `{}`",
                        parts[1]
                    )));
                }
            }
            "streamers" | "mosaic_config" => {}
            _ => {
                bail!(AppError::Custom(format!(
                    "[INVALID_ARGUMENT] 配置项 `{top}` 不是对象字段，不能设置嵌套路径 `{dotted}`"
                )));
            }
        }
    }
    let mut normalized_parts = parts;
    if normalized_parts[0] == "douyu_device_id" {
        normalized_parts[0] = "douyu_deviceId";
    }
    Ok(normalized_parts.join("."))
}

fn parse_config_value(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed == "null" {
        return Value::Null;
    }
    if trimmed == "true" {
        return Value::Bool(true);
    }
    if trimmed == "false" {
        return Value::Bool(false);
    }
    if let Ok(i) = trimmed.parse::<i64>() {
        return Value::Number(i.into());
    }
    if let Ok(u) = trimmed.parse::<u64>() {
        return Value::Number(u.into());
    }
    if let Ok(f) = trimmed.parse::<f64>()
        && f.is_finite()
        && let Some(num) = serde_json::Number::from_f64(f)
    {
        return Value::Number(num);
    }
    let looks_json = (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('"') && trimmed.ends_with('"'));
    if looks_json && let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        return parsed;
    }
    Value::String(raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: ConfigArgs,
    }

    #[test]
    fn config_subcommands_parse_cleanly() {
        assert!(Wrapper::try_parse_from(["config", "show"]).is_ok());
        assert!(Wrapper::try_parse_from(["config", "get", "pool1_size"]).is_ok());
        assert!(Wrapper::try_parse_from(["config", "set", "pool1_size", "8"]).is_ok());
        assert!(Wrapper::try_parse_from(["config", "validate"]).is_ok());
        assert!(Wrapper::try_parse_from(["config", "init", "--format", "yaml"]).is_ok());
    }

    #[tokio::test]
    async fn config_set_get_show_redacts_secrets_and_validates_on_tempdir_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = CreatorContext::with_dirs(
            dir.path().to_path_buf(),
            dir.path().join("cfg"),
            dir.path().join("cookies.json"),
        );

        // Set normal value
        run_config(
            ConfigArgs {
                action: ConfigAction::Set {
                    key: "pool1_size".into(),
                    value: "6".into(),
                    file: None,
                },
            },
            &ctx,
        )
        .await
        .unwrap();

        // Reject invalid pool1_size = 0
        assert!(
            run_config(
                ConfigArgs {
                    action: ConfigAction::Set {
                        key: "pool1_size".into(),
                        value: "0".into(),
                        file: None,
                    }
                },
                &ctx
            )
            .await
            .is_err()
        );

        // Set secret key and confirm `show` and `get` redact it by default
        run_config(
            ConfigArgs {
                action: ConfigAction::Set {
                    key: "kuaishou_cookie".into(),
                    value: "userId=topsecret1234567890".into(),
                    file: None,
                },
            },
            &ctx,
        )
        .await
        .unwrap();

        let (shown, _) = run_config(
            ConfigArgs {
                action: ConfigAction::Show {
                    file: None,
                    show_secrets: false,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(shown["config"]["pool1_size"], 6);
        assert!(!shown.to_string().contains("topsecret1234567890"));

        let (got, _) = run_config(
            ConfigArgs {
                action: ConfigAction::Get {
                    key: "kuaishou_cookie".into(),
                    file: None,
                    show_secrets: false,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert!(!got.to_string().contains("topsecret1234567890"));

        // Init TOML file and validate it
        let out_toml = dir.path().join("generated.toml");
        run_config(
            ConfigArgs {
                action: ConfigAction::Init {
                    output: Some(out_toml.clone()),
                    format: ConfigFileFormat::Toml,
                    force: false,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert!(out_toml.is_file());

        let (val, _) = run_config(
            ConfigArgs {
                action: ConfigAction::Validate {
                    file: Some(out_toml),
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(val["valid"], true);
    }

    #[tokio::test]
    async fn server_status_reports_local_resources_even_when_offline() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = CreatorContext::with_dirs(
            dir.path().to_path_buf(),
            dir.path().join("cfg"),
            dir.path().join("cookies.json"),
        );
        // Point to an unused local port to guarantee quick offline probe
        let unused = Url::parse("http://127.0.0.1:1").unwrap();
        let (data, human) = run_server_status(ServerStatusArgs { url: Some(unused) }, &ctx)
            .await
            .unwrap();
        assert_eq!(data["running"], false);
        assert!(data["local_resources"]["cpu_logical_cores"].as_u64().unwrap_or(0) > 0);
        assert!(human.contains("OFFLINE"));
    }

    #[tokio::test]
    async fn config_set_rejects_unknown_keys_and_parses_floats() {
        // Every default-serialized Config key must exist in KNOWN_CONFIG_TOP_KEYS.
        let default_json = serde_json::to_value(Config::default()).unwrap();
        for key in default_json.as_object().unwrap().keys() {
            assert!(
                KNOWN_CONFIG_TOP_KEYS.contains(&key.as_str()),
                "Config key `{key}` missing from KNOWN_CONFIG_TOP_KEYS"
            );
        }

        // Float parsing works and rejects non-finite strings back to Value::String.
        assert_eq!(parse_config_value("0.75"), json!(0.75));
        assert_eq!(parse_config_value("-2.5"), json!(-2.5));
        assert_eq!(parse_config_value("42"), json!(42));
        assert_eq!(parse_config_value("NaN"), json!("NaN"));

        let dir = tempfile::tempdir().unwrap();
        let ctx = CreatorContext::with_dirs(
            dir.path().to_path_buf(),
            dir.path().join("cfg"),
            dir.path().join("cookies.json"),
        );

        // Typo in top-level key must fail instead of silently succeeding.
        let err = run_config(
            ConfigArgs {
                action: ConfigAction::Set {
                    key: "pool1_siz".into(),
                    value: "8".into(),
                    file: None,
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("未知的配置项"));

        // Typo in nested auto_clip key must also fail.
        let nested_err = run_config(
            ConfigArgs {
                action: ConfigAction::Set {
                    key: "auto_clip.nonexistent_flag".into(),
                    value: "true".into(),
                    file: None,
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(nested_err.to_string().contains("auto_clip"));

        // Float setting inside valid mosaic_config succeeds and preserves floating point value.
        run_config(
            ConfigArgs {
                action: ConfigAction::Set {
                    key: "mosaic_config".into(),
                    value: r#"{"enabled":false,"regions":[]}"#.into(),
                    file: None,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        let (res, _) = run_config(
            ConfigArgs {
                action: ConfigAction::Set {
                    key: "mosaic_config.opacity".into(),
                    value: "0.75".into(),
                    file: None,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(res["value"], json!(0.75));
    }
}
