//! Environment and runtime diagnostics (`biliup doctor`) covering CLI version,
//! FFmpeg/ffprobe, danmaku fonts, config syntax, credentials, SQLite migrations,
//! remote context connectivity, plugin integrity, and workspace storage
//! (Issue #1963, Part 1.10).

use crate::agent::auth_ctx::{inspect_login_info_file, resolve_cookie_path};
use crate::agent::context::{ContextKind, ContextStore, GlobalAgentFlags, RemoteClient};
use crate::agent::error::AgentResult;
use crate::agent::protocol::{OUTPUT_PROTOCOL_VERSION, redact_credential_path, redact_str};
use crate::server::config::Config;
use biliup::uploader::credential::bilibili_from_cookies;
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_MIN_FREE_MB: u64 = 1024;
const CRITICAL_FREE_BYTES: u64 = 100 * 1024 * 1024;

/// CLI arguments for `biliup doctor`.
#[derive(Debug, Clone, Default, Args)]
pub struct DoctorArgs {
    /// Explicit server config file (`config.toml` / `config.yaml`) to validate
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Workspace directory to inspect for `data/data.sqlite3`, config, and disk space
    #[arg(long, value_name = "DIR")]
    pub work_dir: Option<PathBuf>,

    /// Skip online probes (Bilibili credential verification and remote server ping)
    #[arg(long)]
    pub offline: bool,

    /// Minimum free disk space threshold in MiB before emitting a warning (default: 1024)
    #[arg(long, default_value_t = DEFAULT_MIN_FREE_MB)]
    pub min_free_mb: u64,
}

/// Diagnostic item severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Error,
}

impl CheckStatus {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// Single diagnostic check result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheckItem {
    pub id: String,
    pub name: String,
    pub status: CheckStatus,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_hint: Option<String>,
}

/// Aggregated environment diagnostic report returned by `biliup doctor`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub overall_status: CheckStatus,
    pub ok_count: usize,
    pub warn_count: usize,
    pub error_count: usize,
    pub checks: Vec<DoctorCheckItem>,
}

impl DoctorReport {
    pub fn from_checks(checks: Vec<DoctorCheckItem>) -> Self {
        let mut ok_count = 0;
        let mut warn_count = 0;
        let mut error_count = 0;
        for item in &checks {
            match item.status {
                CheckStatus::Ok => ok_count += 1,
                CheckStatus::Warn => warn_count += 1,
                CheckStatus::Error => error_count += 1,
            }
        }
        let overall_status = if error_count > 0 {
            CheckStatus::Error
        } else if warn_count > 0 {
            CheckStatus::Warn
        } else {
            CheckStatus::Ok
        };
        Self {
            overall_status,
            ok_count,
            warn_count,
            error_count,
            checks,
        }
    }

    pub fn render_human(&self) -> String {
        let mut lines = vec![format!(
            "biliup doctor — overall: {} ({} ok, {} warn, {} error)",
            self.overall_status.badge(),
            self.ok_count,
            self.warn_count,
            self.error_count
        )];
        for item in &self.checks {
            lines.push(format!(
                "  [{:<5}] {:<22} {}",
                item.status.badge(),
                item.name,
                item.summary
            ));
            if let Some(hint) = &item.fix_hint {
                lines.push(format!("          fix: {hint}"));
            }
        }
        lines.join("\n")
    }
}

/// Executes all environment diagnostic checks and returns structured `(json_data, human_text)`.
pub async fn run_doctor(
    args: &DoctorArgs,
    flags: &GlobalAgentFlags,
    config_dir: &Path,
    explicit_user_cookie: Option<&Path>,
    default_cookie_path: &Path,
    proxy: Option<&str>,
) -> AgentResult<(Value, String)> {
    let work_dir = match &args.work_dir {
        Some(dir) => crate::cli::expand_path(dir.clone()),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };

    let mut checks = Vec::with_capacity(10);
    checks.push(check_cli_version());
    checks.push(check_ffmpeg().await);
    checks.push(check_ffprobe().await);
    checks.push(check_danmaku_fonts());
    checks.push(check_config_file(&work_dir, args.config.as_deref()));
    checks.push(
        check_account_credentials(
            config_dir,
            explicit_user_cookie,
            flags.account.as_deref(),
            default_cookie_path,
            args.offline,
            proxy,
        )
        .await,
    );
    checks.push(check_database(&work_dir).await);
    checks.push(
        check_remote_context(config_dir, flags.context.as_deref(), args.offline, proxy).await,
    );
    checks.push(check_plugins(config_dir));
    checks.push(check_workspace_storage(
        &work_dir,
        args.min_free_mb,
        flags.read_only,
    ));

    let report = DoctorReport::from_checks(checks);
    let human = report.render_human();
    Ok((serde_json::to_value(&report)?, human))
}

fn check_cli_version() -> DoctorCheckItem {
    let features: Vec<&str> = if cfg!(feature = "fleet-net") {
        vec!["fleet-net"]
    } else {
        Vec::new()
    };
    let version = env!("CARGO_PKG_VERSION");
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    DoctorCheckItem {
        id: "cli_version".into(),
        name: "CLI & Platform".into(),
        status: CheckStatus::Ok,
        summary: format!("biliup v{version} ({os}/{arch}, protocol v{OUTPUT_PROTOCOL_VERSION})"),
        details: Some(json!({
            "version": version,
            "os": os,
            "arch": arch,
            "protocol_version": OUTPUT_PROTOCOL_VERSION,
            "features": features,
        })),
        fix_hint: None,
    }
}

async fn check_ffmpeg() -> DoctorCheckItem {
    let status = crate::tools::ffmpeg_status().await;
    if status.available {
        DoctorCheckItem {
            id: "ffmpeg".into(),
            name: "FFmpeg".into(),
            status: CheckStatus::Ok,
            summary: status
                .version
                .clone()
                .unwrap_or_else(|| "ffmpeg available".into()),
            details: Some(json!({
                "available": true,
                "source": status.source,
                "license": status.license,
            })),
            fix_hint: None,
        }
    } else {
        DoctorCheckItem {
            id: "ffmpeg".into(),
            name: "FFmpeg".into(),
            status: CheckStatus::Warn,
            summary: status
                .error
                .unwrap_or_else(|| "FFmpeg not found".into()),
            details: Some(json!({
                "available": false,
                "source": status.source,
            })),
            fix_hint: Some(
                "Install FFmpeg and add it to PATH, or set `ffmpeg_path` in your biliup configuration."
                    .into(),
            ),
        }
    }
}

async fn check_ffprobe() -> DoctorCheckItem {
    let ffprobe_prog = locate_ffprobe();
    let output = crate::tools::command(&ffprobe_prog)
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();

    match tokio::time::timeout(PROBE_TIMEOUT, output).await {
        Ok(Ok(out)) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let first_line = stdout.lines().next().unwrap_or("ffprobe available").trim();
            DoctorCheckItem {
                id: "ffprobe".into(),
                name: "FFprobe".into(),
                status: CheckStatus::Ok,
                summary: first_line.to_string(),
                details: Some(json!({"available": true})),
                fix_hint: None,
            }
        }
        Ok(Ok(out)) => DoctorCheckItem {
            id: "ffprobe".into(),
            name: "FFprobe".into(),
            status: CheckStatus::Warn,
            summary: format!("ffprobe exited with {}", out.status),
            details: Some(json!({"available": false})),
            fix_hint: Some("Reinstall FFmpeg suite so `ffprobe` is available on PATH.".into()),
        },
        Ok(Err(_)) => DoctorCheckItem {
            id: "ffprobe".into(),
            name: "FFprobe".into(),
            status: CheckStatus::Warn,
            summary: "ffprobe not found (media info will fall back to built-in parser)".into(),
            details: Some(json!({"available": false})),
            fix_hint: Some(
                "Install FFmpeg (which includes ffprobe) and add it to PATH for full media inspection."
                    .into(),
            ),
        },
        Err(_) => DoctorCheckItem {
            id: "ffprobe".into(),
            name: "FFprobe".into(),
            status: CheckStatus::Warn,
            summary: format!("ffprobe -version timed out after {}s", PROBE_TIMEOUT.as_secs()),
            details: Some(json!({"available": false})),
            fix_hint: Some("Verify `ffprobe` binary is responsive.".into()),
        },
    }
}

fn locate_ffprobe() -> PathBuf {
    let (ffmpeg_path, _) = crate::tools::locate_ffmpeg();
    if let Some(parent) = ffmpeg_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let sibling_name = if cfg!(windows) {
            "ffprobe.exe"
        } else {
            "ffprobe"
        };
        let sibling = parent.join(sibling_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("ffprobe")
}

fn check_danmaku_fonts() -> DoctorCheckItem {
    let dir = crate::tools::render_fonts_dir();
    let files = crate::tools::render_font_files();
    let cjk = crate::tools::render_font();
    let emoji = crate::tools::render_emoji_font();

    if cjk.is_some() {
        DoctorCheckItem {
            id: "danmaku_fonts".into(),
            name: "Danmaku Fonts".into(),
            status: CheckStatus::Ok,
            summary: format!(
                "{} font file(s) ready (CJK: yes, Emoji: {})",
                files.len(),
                if emoji.is_some() { "yes" } else { "no" }
            ),
            details: Some(json!({
                "font_count": files.len(),
                "has_cjk_font": true,
                "has_emoji_font": emoji.is_some(),
                "configured_dir_present": dir.is_some(),
            })),
            fix_hint: None,
        }
    } else {
        DoctorCheckItem {
            id: "danmaku_fonts".into(),
            name: "Danmaku Fonts".into(),
            status: CheckStatus::Warn,
            summary: "No CJK danmaku render fonts detected".into(),
            details: Some(json!({
                "font_count": files.len(),
                "has_cjk_font": false,
                "has_emoji_font": emoji.is_some(),
            })),
            fix_hint: Some(
                "Set `render_fonts_dir` in config or place NotoSansSC-Regular.otf under `render-tools/fonts/` beside the binary."
                    .into(),
            ),
        }
    }
}

fn check_config_file(work_dir: &Path, explicit_config: Option<&Path>) -> DoctorCheckItem {
    let candidate = if let Some(p) = explicit_config {
        Some(crate::cli::expand_path(p.to_path_buf()))
    } else {
        ["config.toml", "config.yaml", "config.yml"]
            .into_iter()
            .map(|name| work_dir.join(name))
            .find(|p| p.exists())
    };

    let Some(path) = candidate else {
        return DoctorCheckItem {
            id: "config_file".into(),
            name: "Config File".into(),
            status: CheckStatus::Ok,
            summary: "No static config file found (using SQLite/default settings)".into(),
            details: Some(json!({"present": false})),
            fix_hint: None,
        };
    };

    if !path.exists() {
        return DoctorCheckItem {
            id: "config_file".into(),
            name: "Config File".into(),
            status: CheckStatus::Error,
            summary: format!("Configured file '{}' does not exist", redact_credential_path(&path)),
            details: Some(json!({"present": false})),
            fix_hint: Some("Check `--config <FILE>` path or remove the option.".into()),
        };
    }

    match Config::load(&path) {
        Ok(cfg) => DoctorCheckItem {
            id: "config_file".into(),
            name: "Config File".into(),
            status: CheckStatus::Ok,
            summary: format!(
                "Valid configuration ({} streamer(s) defined)",
                cfg.streamers.len()
            ),
            details: Some(json!({
                "present": true,
                "valid": true,
                "streamers": cfg.streamers.len(),
            })),
            fix_hint: None,
        },
        Err(err) => DoctorCheckItem {
            id: "config_file".into(),
            name: "Config File".into(),
            status: CheckStatus::Error,
            summary: format!("Invalid configuration syntax: {}", redact_str(&err.to_string())),
            details: Some(json!({"present": true, "valid": false})),
            fix_hint: Some("Fix syntax or invalid field values in the configuration file.".into()),
        },
    }
}

async fn check_account_credentials(
    config_dir: &Path,
    explicit_user_cookie: Option<&Path>,
    account_flag: Option<&str>,
    default_cookie_path: &Path,
    offline: bool,
    proxy: Option<&str>,
) -> DoctorCheckItem {
    let resolved = match resolve_cookie_path(
        config_dir,
        explicit_user_cookie,
        account_flag,
        default_cookie_path,
    ) {
        Ok(r) => r,
        Err(err) => {
            return DoctorCheckItem {
                id: "account_credentials".into(),
                name: "Account Credentials".into(),
                status: CheckStatus::Error,
                summary: err.message,
                details: None,
                fix_hint: err.hint,
            };
        }
    };

    let inspection = inspect_login_info_file(&resolved.path);
    let safe_path = redact_credential_path(&resolved.path);

    if !inspection.exists {
        return DoctorCheckItem {
            id: "account_credentials".into(),
            name: "Account Credentials".into(),
            status: CheckStatus::Warn,
            summary: format!("No credential file found at {safe_path}"),
            details: Some(json!({
                "exists": false,
                "account": resolved.account_name,
                "credential_file": safe_path,
            })),
            fix_hint: Some(
                "Run `biliup auth login` or `biliup auth import cookies.json --name main`.".into(),
            ),
        };
    }

    if !inspection.valid_format {
        return DoctorCheckItem {
            id: "account_credentials".into(),
            name: "Account Credentials".into(),
            status: CheckStatus::Error,
            summary: format!(
                "Credential file {safe_path} is malformed or incomplete ({})",
                inspection.status
            ),
            details: Some(json!({
                "exists": true,
                "valid_format": false,
                "status": inspection.status,
                "credential_file": safe_path,
            })),
            fix_hint: Some("Re-authenticate with `biliup auth login`.".into()),
        };
    }

    if inspection.status == "expired" {
        return DoctorCheckItem {
            id: "account_credentials".into(),
            name: "Account Credentials".into(),
            status: CheckStatus::Error,
            summary: format!("Credentials for {} appear expired", safe_path),
            details: Some(json!({
                "exists": true,
                "uid": inspection.uid,
                "status": "expired",
                "credential_file": safe_path,
            })),
            fix_hint: Some("Run `biliup auth refresh` or `biliup auth login`.".into()),
        };
    }

    let mut status = if inspection.status == "expiring_soon"
        || inspection.permissions_warning.is_some()
    {
        CheckStatus::Warn
    } else {
        CheckStatus::Ok
    };
    let mut online_verified = false;
    let mut fix_hint = inspection.permissions_warning.clone();
    let mut summary = format!(
        "Credential valid locally (uid={}, status={})",
        inspection
            .uid
            .map(|u| u.to_string())
            .unwrap_or_else(|| "-".into()),
        inspection.status
    );

    if !offline {
        match bilibili_from_cookies(&resolved.path, proxy) {
            Ok(bili) => match bili.my_info().await {
                Ok(info) => {
                    let code = info.get("code").and_then(Value::as_i64).unwrap_or(-1);
                    if code == 0 {
                        online_verified = true;
                        let uname = info
                            .get("data")
                            .and_then(|d| d.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("-");
                        summary = format!(
                            "Verified online (uid={}, nickname={uname})",
                            inspection
                                .uid
                                .map(|u| u.to_string())
                                .unwrap_or_else(|| "-".into())
                        );
                    } else if code == -101 || code == -111 {
                        status = CheckStatus::Error;
                        summary = format!("Online verification rejected credentials (code {code})");
                        fix_hint = Some("Run `biliup auth refresh` or `biliup auth login`.".into());
                    } else {
                        status = CheckStatus::Warn;
                        summary = format!("Online verification returned code {code}");
                    }
                }
                Err(e) => {
                    status = CheckStatus::Warn;
                    summary = format!("Local credential OK; online verification skipped ({})", redact_str(&e.to_string()));
                }
            },
            Err(e) => {
                status = CheckStatus::Error;
                summary = format!("Failed to initialize Bilibili client: {}", redact_str(&e.to_string()));
                fix_hint = Some("Re-import or re-login credentials via `biliup auth login`.".into());
            }
        }
    }

    DoctorCheckItem {
        id: "account_credentials".into(),
        name: "Account Credentials".into(),
        status,
        summary,
        details: Some(json!({
            "exists": true,
            "account": resolved.account_name,
            "uid": inspection.uid,
            "online_verified": online_verified,
            "cookie_names": inspection.cookie_names,
            "credential_file": safe_path,
        })),
        fix_hint,
    }
}

async fn check_database(work_dir: &Path) -> DoctorCheckItem {
    let db_path = work_dir.join("data").join("data.sqlite3");
    let embedded = sqlx::migrate!();
    let expected_versions: Vec<i64> = embedded.iter().map(|m| m.version).collect();
    let expected_latest = expected_versions.last().copied().unwrap_or(0);

    if !db_path.exists() {
        return DoctorCheckItem {
            id: "database".into(),
            name: "SQLite Database".into(),
            status: CheckStatus::Warn,
            summary: "data/data.sqlite3 not initialized yet".into(),
            details: Some(json!({
                "exists": false,
                "expected_latest_migration": expected_latest,
            })),
            fix_hint: Some(
                "Run `biliup server` or any local storage command in the workspace to initialize the database."
                    .into(),
            ),
        };
    }

    // Open strictly read-only so `biliup doctor` never mutates or creates sidecar files.
    let opts = SqliteConnectOptions::new()
        .filename(&db_path)
        .read_only(true);
    let pool = match SqlitePoolOptions::new()
        .max_connections(1)
        .acquire_timeout(PROBE_TIMEOUT)
        .connect_with(opts)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            return DoctorCheckItem {
                id: "database".into(),
                name: "SQLite Database".into(),
                status: CheckStatus::Error,
                summary: format!("Failed to open data/data.sqlite3: {}", redact_str(&e.to_string())),
                details: Some(json!({"exists": true, "connected": false})),
                fix_hint: Some(
                    "Verify file permissions and that data/data.sqlite3 is a valid SQLite database."
                        .into(),
                ),
            };
        }
    };

    let has_migrations_table: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();

    if has_migrations_table.is_none() {
        pool.close().await;
        return DoctorCheckItem {
            id: "database".into(),
            name: "SQLite Database".into(),
            status: CheckStatus::Warn,
            summary: "Connected, but `_sqlx_migrations` table is missing".into(),
            details: Some(json!({
                "exists": true,
                "connected": true,
                "applied_migrations": 0,
                "expected_latest_migration": expected_latest,
            })),
            fix_hint: Some("Start `biliup server` once to apply database migrations.".into()),
        };
    }

    let rows: Result<Vec<(i64, bool)>, _> = sqlx::query_as(
        "SELECT version, success FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(&pool)
    .await;
    pool.close().await;

    match rows {
        Ok(applied) => {
            let failed: Vec<i64> = applied
                .iter()
                .filter(|(_, ok)| !ok)
                .map(|(v, _)| *v)
                .collect();
            let applied_ok: Vec<i64> = applied
                .iter()
                .filter(|(_, ok)| *ok)
                .map(|(v, _)| *v)
                .collect();
            let current_latest = applied_ok.last().copied().unwrap_or(0);
            let pending = expected_versions
                .iter()
                .filter(|v| !applied_ok.contains(v))
                .count();

            if !failed.is_empty() {
                DoctorCheckItem {
                    id: "database".into(),
                    name: "SQLite Database".into(),
                    status: CheckStatus::Error,
                    summary: format!("Database has failed migrations: {failed:?}"),
                    details: Some(json!({
                        "exists": true,
                        "connected": true,
                        "applied_count": applied_ok.len(),
                        "failed_versions": failed,
                        "latest_applied": current_latest,
                        "expected_latest": expected_latest,
                    })),
                    fix_hint: Some(
                        "Back up data/data.sqlite3 and inspect failed entries in `_sqlx_migrations`."
                            .into(),
                    ),
                }
            } else if pending > 0 {
                DoctorCheckItem {
                    id: "database".into(),
                    name: "SQLite Database".into(),
                    status: CheckStatus::Warn,
                    summary: format!(
                        "Connected (v{current_latest}); {pending} pending migration(s) up to v{expected_latest}"
                    ),
                    details: Some(json!({
                        "exists": true,
                        "connected": true,
                        "applied_count": applied_ok.len(),
                        "pending_count": pending,
                        "latest_applied": current_latest,
                        "expected_latest": expected_latest,
                    })),
                    fix_hint: Some("Start `biliup server` to apply pending schema migrations.".into()),
                }
            } else {
                DoctorCheckItem {
                    id: "database".into(),
                    name: "SQLite Database".into(),
                    status: CheckStatus::Ok,
                    summary: format!(
                        "Connected and up-to-date ({} migrations, latest v{current_latest})",
                        applied_ok.len()
                    ),
                    details: Some(json!({
                        "exists": true,
                        "connected": true,
                        "applied_count": applied_ok.len(),
                        "latest_applied": current_latest,
                        "expected_latest": expected_latest,
                    })),
                    fix_hint: None,
                }
            }
        }
        Err(e) => DoctorCheckItem {
            id: "database".into(),
            name: "SQLite Database".into(),
            status: CheckStatus::Error,
            summary: format!("Failed querying migrations: {}", redact_str(&e.to_string())),
            details: Some(json!({"exists": true, "connected": true})),
            fix_hint: Some("Inspect data/data.sqlite3 integrity with `sqlite3`.".into()),
        },
    }
}

async fn check_remote_context(
    config_dir: &Path,
    context_override: Option<&str>,
    offline: bool,
    proxy: Option<&str>,
) -> DoctorCheckItem {
    let store = ContextStore::new(config_dir);
    let entry = match store.resolve(context_override) {
        Ok(e) => e,
        Err(err) => {
            return DoctorCheckItem {
                id: "remote_context".into(),
                name: "Execution Context".into(),
                status: CheckStatus::Error,
                summary: err.message,
                details: None,
                fix_hint: err.hint,
            };
        }
    };

    if entry.kind == ContextKind::Local {
        return DoctorCheckItem {
            id: "remote_context".into(),
            name: "Execution Context".into(),
            status: CheckStatus::Ok,
            summary: format!("Active context '{}' is local", entry.name),
            details: Some(json!({
                "name": entry.name,
                "kind": "local",
            })),
            fix_hint: None,
        };
    }

    let url = entry.server_url.as_deref().unwrap_or("-");
    if offline {
        return DoctorCheckItem {
            id: "remote_context".into(),
            name: "Execution Context".into(),
            status: CheckStatus::Ok,
            summary: format!(
                "Remote context '{}' configured ({}) — connectivity check skipped (--offline)",
                entry.name,
                redact_str(url)
            ),
            details: Some(json!({
                "name": entry.name,
                "kind": "remote",
                "server_url": redact_str(url),
                "checked": false,
            })),
            fix_hint: None,
        };
    }

    let client = match RemoteClient::from_context(&entry, proxy, Some(PROBE_TIMEOUT)) {
        Ok(c) => c,
        Err(err) => {
            return DoctorCheckItem {
                id: "remote_context".into(),
                name: "Execution Context".into(),
                status: CheckStatus::Error,
                summary: err.message,
                details: Some(json!({"name": entry.name, "kind": "remote"})),
                fix_hint: Some("Update remote context with `biliup context set`.".into()),
            };
        }
    };

    let started = std::time::Instant::now();
    match client.health_check().await {
        Ok(payload) => DoctorCheckItem {
            id: "remote_context".into(),
            name: "Execution Context".into(),
            status: CheckStatus::Ok,
            summary: format!(
                "Remote context '{}' reachable ({}ms)",
                entry.name,
                started.elapsed().as_millis()
            ),
            details: Some(json!({
                "name": entry.name,
                "kind": "remote",
                "server_url": redact_str(url),
                "latency_ms": started.elapsed().as_millis() as u64,
                "status_payload": payload,
            })),
            fix_hint: None,
        },
        Err(err) => DoctorCheckItem {
            id: "remote_context".into(),
            name: "Execution Context".into(),
            status: CheckStatus::Error,
            summary: format!(
                "Remote context '{}' unreachable: {}",
                entry.name, err.message
            ),
            details: Some(json!({
                "name": entry.name,
                "kind": "remote",
                "server_url": redact_str(url),
                "error_code": err.code,
            })),
            fix_hint: Some(
                "Ensure the remote `biliup server` is running and credentials/URL in `biliup context show` are correct."
                    .into(),
            ),
        },
    }
}

fn check_plugins(config_dir: &Path) -> DoctorCheckItem {
    let plugins_dir = config_dir.join("plugins");
    if !plugins_dir.exists() {
        return DoctorCheckItem {
            id: "plugins".into(),
            name: "Plugins".into(),
            status: CheckStatus::Ok,
            summary: "No plugins installed".into(),
            details: Some(json!({"installed": 0, "healthy": 0, "issues": []})),
            fix_hint: None,
        };
    }

    let Ok(entries) = std::fs::read_dir(&plugins_dir) else {
        return DoctorCheckItem {
            id: "plugins".into(),
            name: "Plugins".into(),
            status: CheckStatus::Warn,
            summary: "Unable to read plugins directory".into(),
            details: None,
            fix_hint: Some("Check permissions on <config_dir>/plugins.".into()),
        };
    };

    let mut installed = 0usize;
    let mut healthy = 0usize;
    let mut issues: Vec<String> = Vec::new();

    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        installed += 1;
        let dir_name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();
        let manifest_path = dir.join("plugin.json");
        let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
            issues.push(format!("{dir_name}: missing plugin.json"));
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<Value>(&raw) else {
            issues.push(format!("{dir_name}: invalid plugin.json syntax"));
            continue;
        };
        let Some(entrypoint) = manifest
            .get("entrypoint")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            issues.push(format!("{dir_name}: missing entrypoint in plugin.json"));
            continue;
        };
        let ep_rel = Path::new(entrypoint);
        if ep_rel.is_absolute()
            || ep_rel
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
        {
            issues.push(format!("{dir_name}: unsafe entrypoint path '{entrypoint}'"));
            continue;
        }
        let ep_path = dir.join(ep_rel);
        let Ok(canon_dir) = std::fs::canonicalize(&dir) else {
            issues.push(format!("{dir_name}: unable to canonicalize plugin directory"));
            continue;
        };
        let Ok(canon_ep) = std::fs::canonicalize(&ep_path) else {
            issues.push(format!("{dir_name}: entrypoint '{entrypoint}' not found"));
            continue;
        };
        if !canon_ep.starts_with(&canon_dir) {
            issues.push(format!(
                "{dir_name}: entrypoint '{entrypoint}' escapes plugin directory via symlink"
            ));
            continue;
        }
        if !canon_ep.is_file() {
            issues.push(format!(
                "{dir_name}: entrypoint '{entrypoint}' is not a regular file"
            ));
            continue;
        }
        if let Some(skills) = manifest.get("skills").and_then(Value::as_array) {
            let mut skill_escape = false;
            for skill_val in skills {
                if let Some(skill) = skill_val.as_str() {
                    let s_rel = Path::new(skill);
                    if s_rel.is_absolute()
                        || s_rel.components().any(|c| {
                            matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_))
                        })
                    {
                        issues.push(format!("{dir_name}: unsafe skill path '{skill}'"));
                        skill_escape = true;
                        break;
                    }
                    let s_path = dir.join(s_rel);
                    if s_path.exists() {
                        match std::fs::canonicalize(&s_path) {
                            Ok(canon_s) if canon_s.starts_with(&canon_dir) && canon_s.is_file() => {}
                            Ok(_) => {
                                issues.push(format!(
                                    "{dir_name}: skill '{skill}' escapes plugin directory via symlink"
                                ));
                                skill_escape = true;
                                break;
                            }
                            Err(_) => {
                                issues.push(format!(
                                    "{dir_name}: unable to resolve skill '{skill}'"
                                ));
                                skill_escape = true;
                                break;
                            }
                        }
                    }
                }
            }
            if skill_escape {
                continue;
            }
        }
        if let Some(expected_sha) = manifest
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            match std::fs::read(&canon_ep) {
                Ok(bytes) => {
                    let actual = format!("{:x}", Sha256::digest(&bytes));
                    if !actual.eq_ignore_ascii_case(expected_sha.trim()) {
                        issues.push(format!("{dir_name}: entrypoint SHA-256 mismatch"));
                        continue;
                    }
                }
                Err(_) => {
                    issues.push(format!("{dir_name}: unable to read entrypoint for SHA-256 check"));
                    continue;
                }
            }
        }
        healthy += 1;
    }

    if issues.is_empty() {
        DoctorCheckItem {
            id: "plugins".into(),
            name: "Plugins".into(),
            status: CheckStatus::Ok,
            summary: format!("{healthy}/{installed} plugin(s) healthy"),
            details: Some(json!({"installed": installed, "healthy": healthy, "issues": issues})),
            fix_hint: None,
        }
    } else {
        DoctorCheckItem {
            id: "plugins".into(),
            name: "Plugins".into(),
            status: CheckStatus::Error,
            summary: format!(
                "{healthy}/{installed} plugin(s) healthy; {} issue(s): {}",
                issues.len(),
                issues.join("; ")
            ),
            details: Some(json!({"installed": installed, "healthy": healthy, "issues": issues})),
            fix_hint: Some("Run `biliup plugin doctor` or reinstall affected plugins.".into()),
        }
    }
}

fn check_workspace_storage(
    work_dir: &Path,
    min_free_mb: u64,
    read_only_flag: bool,
) -> DoctorCheckItem {
    if !work_dir.exists() || !work_dir.is_dir() {
        return DoctorCheckItem {
            id: "workspace_storage".into(),
            name: "Workspace & Disk".into(),
            status: CheckStatus::Error,
            summary: "Workspace directory does not exist".into(),
            details: Some(json!({"writable": false})),
            fix_hint: Some("Create the working directory or pass a valid `--work-dir`.".into()),
        };
    }

    let readable = std::fs::read_dir(work_dir).is_ok();
    let writable = if read_only_flag {
        !std::fs::metadata(work_dir)
            .map(|m| m.permissions().readonly())
            .unwrap_or(true)
    } else {
        tempfile::NamedTempFile::new_in(work_dir).is_ok()
    };

    let disk = query_disk_space(work_dir).ok();
    let min_free_bytes = min_free_mb.saturating_mul(1024 * 1024);

    if !readable || !writable {
        return DoctorCheckItem {
            id: "workspace_storage".into(),
            name: "Workspace & Disk".into(),
            status: CheckStatus::Error,
            summary: format!(
                "Workspace directory permissions insufficient (readable={readable}, writable={writable})"
            ),
            details: Some(json!({
                "readable": readable,
                "writable": writable,
                "available_bytes": disk.as_ref().map(|d| d.available),
                "total_bytes": disk.as_ref().map(|d| d.total),
            })),
            fix_hint: Some("Ensure the current user has read/write permissions on the workspace directory.".into()),
        };
    }

    if let Some(space) = disk {
        let avail_mb = space.available / (1024 * 1024);
        let total_gb = (space.total as f64) / (1024.0 * 1024.0 * 1024.0);
        let avail_gb = (space.available as f64) / (1024.0 * 1024.0 * 1024.0);

        let (status, fix_hint) = if space.available < CRITICAL_FREE_BYTES {
            (
                CheckStatus::Error,
                Some("Critically low disk space (<100 MiB). Free space or run `biliup record cleanup`.".into()),
            )
        } else if space.available < min_free_bytes {
            (
                CheckStatus::Warn,
                Some(format!(
                    "Free disk space ({avail_mb} MiB) is below threshold ({min_free_mb} MiB). Clean up old recordings."
                )),
            )
        } else {
            (CheckStatus::Ok, None)
        };

        DoctorCheckItem {
            id: "workspace_storage".into(),
            name: "Workspace & Disk".into(),
            status,
            summary: format!(
                "Workspace writable; {avail_gb:.2} GiB free / {total_gb:.2} GiB total"
            ),
            details: Some(json!({
                "readable": true,
                "writable": true,
                "available_bytes": space.available,
                "total_bytes": space.total,
                "available_mb": avail_mb,
                "threshold_mb": min_free_mb,
            })),
            fix_hint,
        }
    } else {
        DoctorCheckItem {
            id: "workspace_storage".into(),
            name: "Workspace & Disk".into(),
            status: CheckStatus::Warn,
            summary: "Workspace writable, but unable to query free disk space".into(),
            details: Some(json!({"readable": true, "writable": true})),
            fix_hint: None,
        }
    }
}

struct DiskSpaceInfo {
    total: u64,
    available: u64,
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn query_disk_space(path: &Path) -> io::Result<DiskSpaceInfo> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;

    let abs = std::path::absolute(path)?;
    let c_path = CString::new(abs.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    loop {
        // SAFETY: `c_path` is NUL-terminated and `stat` points to valid memory.
        if unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) } == 0 {
            break;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    // SAFETY: `statvfs` succeeded and initialized `stat`.
    let stat = unsafe { stat.assume_init() };
    let block = if stat.f_frsize != 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    Ok(DiskSpaceInfo {
        total: block.saturating_mul(stat.f_blocks as u64),
        available: block.saturating_mul(stat.f_bavail as u64),
    })
}

#[cfg(windows)]
fn query_disk_space(path: &Path) -> io::Result<DiskSpaceInfo> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let abs = std::path::absolute(path)?;
    let mut wide: Vec<u16> = abs.as_os_str().encode_wide().collect();
    if !matches!(wide.last(), Some(&c) if c == u16::from(b'\\') || c == u16::from(b'/')) {
        wide.push(u16::from(b'\\'));
    }
    wide.push(0);
    let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated and output pointers are valid local u64s.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(DiskSpaceInfo { total, available })
}

#[cfg(not(any(unix, windows)))]
fn query_disk_space(_path: &Path) -> io::Result<DiskSpaceInfo> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "disk space query unsupported on this target",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::infrastructure::connection_pool::ConnectionManager;

    #[tokio::test]
    async fn doctor_runs_all_checks_and_detects_db_config_and_plugin_issues() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("cfg");
        let work_dir = dir.path().join("work");
        std::fs::create_dir_all(&work_dir).unwrap();

        // Create a real migrated SQLite database
        let db_path = work_dir.join("data").join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db_path.to_str().unwrap())
            .await
            .unwrap();
        pool.close().await;

        // Create a valid config.toml
        std::fs::write(work_dir.join("config.toml"), "threads = 3\n").unwrap();

        // Create one valid plugin (with matching SHA-256) and one broken plugin (mismatch SHA-256)
        let good_plugin = config_dir.join("plugins").join("good-plug");
        std::fs::create_dir_all(&good_plugin).unwrap();
        let ep_bytes = b"#!/bin/sh\necho ok\n";
        std::fs::write(good_plugin.join("run.sh"), ep_bytes).unwrap();
        let good_sha = format!("{:x}", Sha256::digest(ep_bytes));
        std::fs::write(
            good_plugin.join("plugin.json"),
            serde_json::to_vec_pretty(&json!({
                "name": "good-plug",
                "version": "1.0.0",
                "entrypoint": "run.sh",
                "sha256": good_sha
            }))
            .unwrap(),
        )
        .unwrap();

        let args = DoctorArgs {
            config: None,
            work_dir: Some(work_dir.clone()),
            offline: true,
            min_free_mb: 1,
        };
        let flags = GlobalAgentFlags::default();
        let default_cookie = work_dir.join("cookies.json");

        let (val, human) = run_doctor(&args, &flags, &config_dir, None, &default_cookie, None)
            .await
            .unwrap();
        assert!(human.contains("biliup doctor"));
        let checks = val["checks"].as_array().unwrap();
        assert_eq!(checks.len(), 10);

        let find_status = |id: &str| {
            checks
                .iter()
                .find(|c| c["id"] == id)
                .unwrap()["status"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(find_status("cli_version"), "ok");
        assert_eq!(find_status("config_file"), "ok");
        assert_eq!(find_status("database"), "ok");
        assert_eq!(find_status("remote_context"), "ok");
        assert_eq!(find_status("plugins"), "ok");
        assert_eq!(find_status("workspace_storage"), "ok");

        // Now corrupt plugin SHA-256 and config syntax; doctor should report errors
        std::fs::write(good_plugin.join("run.sh"), b"tampered").unwrap();
        std::fs::write(work_dir.join("config.toml"), "invalid = [toml").unwrap();

        let (val2, _) = run_doctor(&args, &flags, &config_dir, None, &default_cookie, None)
            .await
            .unwrap();
        assert_eq!(val2["overall_status"], json!("error"));
        let checks2 = val2["checks"].as_array().unwrap();
        let cfg_check = checks2.iter().find(|c| c["id"] == "config_file").unwrap();
        assert_eq!(cfg_check["status"], json!("error"));
        let plug_check = checks2.iter().find(|c| c["id"] == "plugins").unwrap();
        assert_eq!(plug_check["status"], json!("error"));
        assert!(plug_check["summary"].as_str().unwrap().contains("SHA-256 mismatch"));
    }

    #[tokio::test]
    async fn doctor_checks_remote_context_reachability() {
        let app = axum::Router::new().route(
            "/v1/status",
            axum::routing::get(|| async { axum::Json(json!({"ok": true})) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = ContextStore::new(dir.path());
        store
            .set(
                crate::agent::context::ContextEntry {
                    name: "lab".into(),
                    kind: ContextKind::Remote,
                    work_dir: None,
                    data_dir: None,
                    server_url: Some(format!("http://{addr}")),
                    auth_token: None,
                    session_cookie: None,
                    description: None,
                    updated_at: String::new(),
                },
                true,
            )
            .unwrap();

        let check = check_remote_context(dir.path(), None, false, None).await;
        assert_eq!(check.status, CheckStatus::Ok);
        server.abort();
    }

    #[tokio::test]
    async fn doctor_is_read_only_and_does_not_create_missing_database() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("cfg");
        let work_dir = dir.path().join("empty_work");
        std::fs::create_dir_all(&work_dir).unwrap();

        let args = DoctorArgs {
            config: None,
            work_dir: Some(work_dir.clone()),
            offline: true,
            min_free_mb: 1,
        };
        let flags = GlobalAgentFlags {
            read_only: true,
            ..Default::default()
        };
        let default_cookie = work_dir.join("cookies.json");

        let (val, _) = run_doctor(&args, &flags, &config_dir, None, &default_cookie, None)
            .await
            .unwrap();
        assert!(!work_dir.join("data").exists(), "doctor must not create data/");
        let db_check = val["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "database")
            .unwrap();
        assert_eq!(db_check["status"], json!("warn"));
        assert!(db_check["fix_hint"].as_str().is_some());
    }
}
