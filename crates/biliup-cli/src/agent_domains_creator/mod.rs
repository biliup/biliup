//! Issue #1963 业务服务层桥接与创作/直播/录制/媒体/任务/配置业务域 CLI 实现。
//!
//! 所有子命令处理函数统一返回 `AppResult<CommandOutput>`，即 `(serde_json::Value, String)`
//! （结构化 JSON `data` 载荷 + 人类可读格式化文本），便于顶层入口无缝对接 `--json` / `--jsonl`
//! 信封输出与全局安全门控。

pub mod config_cli;
pub mod live_cli;
pub mod media_cli;
pub mod record_cli;
pub mod service_bridge;
pub mod task_cli;
pub mod template_cli;
pub mod video_write_cli;

use crate::server::errors::{AppError, AppResult};
use error_stack::{Report, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use url::Url;

/// 每个 CLI 子命令的标准返回：`(结构化 JSON data, 人类可读文本)`。
pub type CommandOutput = (Value, String);

/// 创作/录制/媒体/任务/配置域共享的执行上下文。
///
/// 全局安全标志（`--dry-run`、`--yes`、`--read-only`）由顶层 `GlobalAgentFlags`
/// 统一解析后注入，子命令自身不重复声明这些全局标志名，避免 Clap 参数冲突。
#[derive(Debug, Clone)]
pub struct CreatorContext {
    pub user_cookie: PathBuf,
    pub proxy: Option<String>,
    pub work_dir: PathBuf,
    pub config_dir: PathBuf,
    pub remote_url: Option<Url>,
    pub remote_auth: Option<String>,
    pub dry_run: bool,
    pub confirmed: bool,
    pub read_only: bool,
}

impl Default for CreatorContext {
    fn default() -> Self {
        Self::local(PathBuf::from("cookies.json"), None)
    }
}

impl CreatorContext {
    pub fn local(user_cookie: PathBuf, proxy: Option<String>) -> Self {
        let work_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let config_dir = resolve_default_config_dir();
        Self {
            user_cookie,
            proxy,
            work_dir,
            config_dir,
            remote_url: None,
            remote_auth: None,
            dry_run: false,
            confirmed: false,
            read_only: false,
        }
    }

    pub fn with_dirs(work_dir: PathBuf, config_dir: PathBuf, user_cookie: PathBuf) -> Self {
        Self {
            user_cookie,
            proxy: None,
            work_dir,
            config_dir,
            remote_url: None,
            remote_auth: None,
            dry_run: false,
            confirmed: false,
            read_only: false,
        }
    }

    pub fn remote(
        remote_url: Url,
        remote_auth: Option<String>,
        user_cookie: PathBuf,
        proxy: Option<String>,
    ) -> Self {
        let mut ctx = Self::local(user_cookie, proxy);
        ctx.remote_url = Some(remote_url);
        ctx.remote_auth = remote_auth;
        ctx
    }

    pub fn service_bridge(&self) -> AppResult<service_bridge::ServiceBridge> {
        service_bridge::ServiceBridge::from_context(self)
    }

    /// 统一写操作安全门控：
    /// 1. `--read-only` 直接拒绝写操作；
    /// 2. `--dry-run` 返回标准预览结果 `Ok(Some(...))`，不产生任何副作用；
    /// 3. 高风险写操作未带 `--yes`（`confirmed == false`）时拒绝并返回明确提示。
    pub fn check_write_gate(
        &self,
        action: &str,
        target: &str,
        high_risk: bool,
        preview: Value,
    ) -> AppResult<Option<CommandOutput>> {
        if self.read_only {
            bail!(AppError::Custom(format!(
                "[READ_ONLY_MODE] 当前处于只读模式，禁止执行写操作 `{action}`（目标：{target}）"
            )));
        }
        if self.dry_run {
            let data = json!({
                "dry_run": true,
                "action": action,
                "target": target,
                "high_risk": high_risk,
                "preview": preview,
            });
            let human = format!(
                "[DRY-RUN] 将执行 `{action}`（目标：{target}）\n{}",
                serde_json::to_string_pretty(&data["preview"]).unwrap_or_default()
            );
            return Ok(Some((data, human)));
        }
        if high_risk && !self.confirmed {
            bail!(AppError::Custom(format!(
                "[CONFIRMATION_REQUIRED] 高风险操作 `{action}`（目标：{target}）需要显式确认：请先使用 --dry-run 预览，确认后追加 --yes 执行"
            )));
        }
        Ok(None)
    }
}

/// 解析默认配置目录：优先 `BILIUP_CONFIG_DIR`，其次 `dirs::config_dir()/biliup`，最后 `.biliup`。
pub fn resolve_default_config_dir() -> PathBuf {
    if let Ok(raw) = std::env::var("BILIUP_CONFIG_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::config_dir()
        .map(|d| d.join("biliup"))
        .unwrap_or_else(|| PathBuf::from(".biliup"))
}

/// 原子写入文本文件（临时文件 + rename），Unix 下可选收紧为 `0600`。
pub fn write_atomic_file(path: &Path, content: &[u8], private_mode: bool) -> AppResult<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)
            .map_err(|e| Report::new(AppError::Custom(format!("创建目录失败 {}: {e}", parent.display()))))?;
    }
    let mut tmp = tempfile::NamedTempFile::new_in(if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    })
    .map_err(|e| Report::new(AppError::Custom(format!("创建临时文件失败: {e}"))))?;

    #[cfg(unix)]
    if private_mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = tmp
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = private_mode;

    use std::io::Write;
    tmp.write_all(content)
        .map_err(|e| Report::new(AppError::Custom(format!("写入临时文件失败: {e}"))))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| Report::new(AppError::Custom(format!("刷盘失败: {e}"))))?;
    tmp.persist(path).map_err(|e| {
        Report::new(AppError::Custom(format!(
            "保存文件 {} 失败: {}",
            path.display(),
            e.error
        )))
    })?;
    Ok(())
}

/// 递归脱敏 JSON 中所有敏感字段（Cookie、密码、Token、API Key、Secret、Authorization 等）。
pub fn redact_sensitive_json(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_sensitive_key(k) {
                    if !v.is_null() {
                        *v = Value::String(mask_secret_value(v));
                    }
                } else {
                    redact_sensitive_json(v);
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                redact_sensitive_json(item);
            }
        }
        Value::String(text) => {
            if looks_like_inline_secret(text) {
                *text = redact_inline_secret(text);
            }
        }
        _ => {}
    }
}

pub fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("cookie")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("secret")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("access_token")
        || lower.contains("refresh_token")
        || lower.contains("authorization")
        || lower.contains("sessdata")
        || lower.contains("bili_jct")
        || lower.contains("ltp0")
        || lower.contains("user_session")
        || lower.contains("purge_credentials")
        || lower == "token"
        || lower.ends_with("_token")
}

fn mask_secret_value(v: &Value) -> String {
    match v {
        Value::String(s) => mask_secret_str(s),
        _ => "[REDACTED]".to_string(),
    }
}

pub fn mask_secret_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() < 12 {
        return "[REDACTED]".to_string();
    }
    let head: String = chars[..3].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

fn looks_like_inline_secret(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.contains("sessdata=") || lower.contains("bili_jct=") || lower.contains("access_token=")
}

fn redact_inline_secret(s: &str) -> String {
    let mut parts = Vec::new();
    for segment in s.split(';') {
        let trimmed = segment.trim();
        if let Some((k, _)) = trimmed.split_once('=')
            && is_sensitive_key(k.trim())
        {
            parts.push(format!("{}=[REDACTED]", k.trim()));
        } else {
            parts.push(trimmed.to_string());
        }
    }
    parts.join("; ")
}

/// 灵活解析时长字符串：支持 `7d`、`24h`、`30m`、`1h30m`、`90s`、`HH:MM:SS` 或纯秒数。
pub fn parse_duration_flexible(raw: &str) -> AppResult<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!(AppError::Custom("时长参数不能为空".to_string()));
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        if !secs.is_finite() || secs < 0.0 {
            bail!(AppError::Custom(format!("无效的时长秒数: {raw}")));
        }
        return Ok(Duration::from_secs_f64(secs));
    }
    if trimmed.contains(':') {
        let secs = parse_time_to_secs(trimmed)?;
        return Ok(Duration::from_secs_f64(secs));
    }
    // 支持纯整数天/周简写（humantime 支持 d/h/m/s，额外兼容 w）
    if let Some(weeks) = trimmed.strip_suffix('w').or_else(|| trimmed.strip_suffix('W'))
        && let Ok(w) = weeks.trim().parse::<u64>()
    {
        return Ok(Duration::from_secs(w.saturating_mul(7 * 86_400)));
    }
    humantime::parse_duration(trimmed)
        .map_err(|e| Report::new(AppError::Custom(format!("无法解析时长 `{raw}`: {e}"))))
}

/// 解析媒体时间点为秒数：支持 `HH:MM:SS(.ms)`、`MM:SS(.ms)` 或浮点数秒。
pub fn parse_time_to_secs(raw: &str) -> AppResult<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!(AppError::Custom("时间点不能为空".to_string()));
    }
    if !trimmed.contains(':') {
        let secs: f64 = trimmed
            .parse()
            .map_err(|_| Report::new(AppError::Custom(format!("无效的时间点 `{raw}`"))))?;
        if !secs.is_finite() || secs < 0.0 {
            bail!(AppError::Custom(format!("时间点必须为非负有限值: `{raw}`")));
        }
        return Ok(secs);
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        bail!(AppError::Custom(format!(
            "时间格式应为 HH:MM:SS、MM:SS 或秒数，收到 `{raw}`"
        )));
    }
    let mut total = 0.0_f64;
    for (idx, part) in parts.iter().enumerate() {
        let val: f64 = part
            .trim()
            .parse()
            .map_err(|_| Report::new(AppError::Custom(format!("无效的时间段 `{part}` in `{raw}`"))))?;
        if !val.is_finite() || val < 0.0 {
            bail!(AppError::Custom(format!("时间段不能为负: `{raw}`")));
        }
        let mult = match parts.len() - 1 - idx {
            0 => 1.0,
            1 => 60.0,
            2 => 3600.0,
            _ => unreachable!(),
        };
        total += val * mult;
    }
    Ok(total)
}

/// 将秒数格式化为 `HH:MM:SS`（带可选毫秒）。
pub fn format_hms(secs: f64, with_millis: bool) -> String {
    let clamped = if secs.is_finite() && secs >= 0.0 {
        secs
    } else {
        0.0
    };
    let total_ms = (clamped * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let s = total_s % 60;
    let m = (total_s / 60) % 60;
    let h = total_s / 3600;
    if with_millis {
        format!("{h:02}:{m:02}:{s:02}.{ms:03}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

/// 格式化人类可读字节数。
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// 解析尺寸字符串（如 `100M`, `2G`, `512K`, `1048576`）。
pub fn parse_human_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("大小不能为空".into());
    }
    let bytes = s.as_bytes();
    let (num_str, mult) = match bytes.last().copied() {
        Some(b'K' | b'k') => (&s[..s.len() - 1], 1_000.0_f64),
        Some(b'M' | b'm') => (&s[..s.len() - 1], 1_000_000.0_f64),
        Some(b'G' | b'g') => (&s[..s.len() - 1], 1_000_000_000.0_f64),
        _ => (s, 1.0_f64),
    };
    let val: f64 = num_str
        .trim()
        .parse()
        .map_err(|e| format!("无效的大小 `{s}`: {e}"))?;
    let total = val * mult;
    if !total.is_finite() || total < 1.0 || total >= u64::MAX as f64 {
        return Err(format!("大小 `{s}` 超出有效范围"));
    }
    Ok(total as u64)
}

pub fn parse_human_size_usize(s: &str) -> Result<usize, String> {
    let b = parse_human_size(s)?;
    usize::try_from(b).map_err(|_| format!("大小 `{s}` 超出平台 usize 上限"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{Args, Parser, Subcommand};

    /// 模拟 Wave 2 集成时的全局参数集，验证所有子命令挂载后零 Clap 标志冲突！
    #[derive(Args, Debug)]
    struct MockGlobalAgentFlags {
        #[arg(long, global = true)]
        json: bool,
        #[arg(long, global = true)]
        jsonl: bool,
        #[arg(long, global = true)]
        account: Option<String>,
        #[arg(long, global = true)]
        context: Option<String>,
        #[arg(long, global = true)]
        dry_run: bool,
        #[arg(long, global = true)]
        yes: bool,
        #[arg(long, global = true)]
        no_interactive: bool,
        #[arg(long, global = true)]
        quiet: bool,
        #[arg(long, global = true)]
        timeout: Option<u64>,
        #[arg(long, global = true)]
        read_only: bool,
        #[arg(long, global = true)]
        fields: Option<String>,
        #[arg(long, global = true)]
        stdin_json: bool,
    }

    #[derive(Parser)]
    struct MockRootCli {
        #[command(flatten)]
        global: MockGlobalAgentFlags,
        #[command(subcommand)]
        cmd: MockCommands,
    }

    #[derive(Subcommand)]
    enum MockCommands {
        Video(video_write_cli::VideoWriteArgs),
        Template(template_cli::TemplateArgs),
        Live(live_cli::LiveArgs),
        Record(record_cli::RecordArgs),
        Media(media_cli::MediaArgs),
        Task(task_cli::TaskArgs),
        Config(config_cli::ConfigArgs),
        ServerStatus(config_cli::ServerStatusArgs),
    }

    #[test]
    fn all_creator_domain_commands_have_zero_clap_conflicts_with_global_agent_flags() {
        use clap::CommandFactory;
        MockRootCli::command().debug_assert();

        // 抽检带全局标志的组合解析
        let parsed = MockRootCli::try_parse_from([
            "biliup",
            "--json",
            "--dry-run",
            "--yes",
            "record",
            "add",
            "https://live.bilibili.com/12345",
            "--remark",
            "测试主播",
        ])
        .unwrap();
        assert!(parsed.global.json);
        assert!(parsed.global.dry_run);
        assert!(parsed.global.yes);
    }

    #[test]
    fn write_gate_enforces_read_only_dry_run_and_confirmation() {
        let mut ctx = CreatorContext::default();
        ctx.read_only = true;
        let err = ctx
            .check_write_gate("video.delete", "BV1xx", true, json!({}))
            .unwrap_err();
        assert!(err.to_string().contains("READ_ONLY_MODE"));

        ctx.read_only = false;
        ctx.dry_run = true;
        let preview = ctx
            .check_write_gate("video.delete", "BV1xx", true, json!({"vid": "BV1xx"}))
            .unwrap()
            .expect("dry-run should return preview");
        assert_eq!(preview.0["dry_run"], true);
        assert_eq!(preview.0["action"], "video.delete");

        ctx.dry_run = false;
        ctx.confirmed = false;
        let err = ctx
            .check_write_gate("video.delete", "BV1xx", true, json!({}))
            .unwrap_err();
        assert!(err.to_string().contains("CONFIRMATION_REQUIRED"));

        ctx.confirmed = true;
        assert!(
            ctx.check_write_gate("video.delete", "BV1xx", true, json!({}))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn duration_and_time_parsers_handle_common_formats() {
        assert_eq!(parse_duration_flexible("7d").unwrap(), Duration::from_secs(7 * 86400));
        assert_eq!(parse_duration_flexible("2w").unwrap(), Duration::from_secs(14 * 86400));
        assert_eq!(parse_duration_flexible("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration_flexible("90").unwrap(), Duration::from_secs(90));
        assert!((parse_time_to_secs("01:02:03.5").unwrap() - 3723.5).abs() < 1e-6);
        assert!((parse_time_to_secs("05:30").unwrap() - 330.0).abs() < 1e-6);
        assert_eq!(format_hms(3723.5, true), "01:02:03.500");
        assert_eq!(format_hms(3723.0, false), "01:02:03");
    }

    #[test]
    fn redaction_masks_cookies_and_api_keys_recursively() {
        let mut v = json!({
            "pool1_size": 5,
            "kuaishou_cookie": "userId=1234567890abcdef",
            "auto_clip": {
                "base_url": "https://api.example.com/v1",
                "api_key": "sk-proj-0123456789abcdef"
            },
            "raw": "SESSDATA=supersecret; path=/"
        });
        redact_sensitive_json(&mut v);
        assert_eq!(v["pool1_size"], 5);
        assert_eq!(v["auto_clip"]["base_url"], "https://api.example.com/v1");
        assert!(!v.to_string().contains("0123456789"));
        assert!(!v.to_string().contains("supersecret"));
        assert_eq!(v["auto_clip"]["api_key"], "sk-…cdef");
    }
}
