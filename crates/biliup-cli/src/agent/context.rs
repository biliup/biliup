//! Global agent CLI flags, private config directory helpers, execution context
//! management (`local` / `remote`), and `RemoteClient` for `/v1/*` APIs
//! (Issue #1963, Part 1.1 & 1.3).

use crate::agent::audit::AuditLogger;
use crate::agent::error::{AgentError, AgentResult};
use crate::agent::protocol::{OutputFormat, parse_fields, redact_str};
use crate::agent::safety::{WriteActionSpec, WriteGateOutcome, check_write_gate};
use chrono::Utc;
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use url::Url;

/// Environment variable overriding the default biliup config home directory.
pub const ENV_CONFIG_DIR: &str = "BILIUP_CONFIG_DIR";

/// Filename storing execution contexts inside `<config_home>`.
pub const CONTEXTS_FILENAME: &str = "contexts.json";

/// Built-in default local context name.
pub const DEFAULT_CONTEXT_NAME: &str = "local";

/// Global long-only flags shared across all CLI subcommands.
///
/// IMPORTANT: Every flag intentionally omits single-letter short aliases so it
/// never conflicts with existing subcommand short flags (`-q`, `-p`, `-l`, `-c`, `-u`, etc.).
#[derive(Debug, Clone, Default, Args, Serialize, Deserialize)]
pub struct GlobalAgentFlags {
    /// Emit machine-readable JSON envelope `{"success":...,"data":...}`
    #[arg(long, global = true)]
    pub json: bool,

    /// Emit machine-readable JSON Lines (one JSON object per line)
    #[arg(long, global = true)]
    pub jsonl: bool,

    /// Use a named managed account for this command (overrides active account)
    #[arg(long, global = true, value_name = "NAME")]
    pub account: Option<String>,

    /// Use a named execution context for this command (overrides active context)
    #[arg(long, global = true, value_name = "NAME")]
    pub context: Option<String>,

    /// Preview mutating actions without making real changes
    #[arg(long, global = true)]
    pub dry_run: bool,

    /// Automatically confirm high-risk write operations (required in non-interactive mode)
    #[arg(long, global = true)]
    pub yes: bool,

    /// Disable all interactive terminal prompts
    #[arg(long, global = true)]
    pub no_interactive: bool,

    /// Suppress non-essential human-readable output
    #[arg(long, global = true)]
    pub quiet: bool,

    /// Overall command timeout (e.g. `30s`, `2m`, or seconds like `60`)
    #[arg(long, global = true, value_parser = parse_timeout_duration, value_name = "DURATION")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<Duration>,

    /// Reject all mutating operations with `READ_ONLY_MODE`
    #[arg(long, global = true)]
    pub read_only: bool,

    /// Comma-separated list of fields to keep in JSON/JSONL output (e.g. `id,title,owner.name`)
    #[arg(long, global = true, value_name = "FIELDS")]
    pub fields: Option<String>,

    /// Read a JSON object from stdin to supply or override command parameters
    #[arg(long, global = true)]
    pub stdin_json: bool,
}

impl GlobalAgentFlags {
    /// Resolves the effective output format (`--jsonl` takes precedence over `--json`).
    pub fn output_format(&self) -> OutputFormat {
        if self.jsonl {
            OutputFormat::Jsonl
        } else if self.json {
            OutputFormat::Json
        } else {
            OutputFormat::Human
        }
    }

    /// Returns `true` when machine-readable output (`--json` or `--jsonl`) is requested.
    pub fn is_machine_output(&self) -> bool {
        self.json || self.jsonl
    }

    /// Parses `--fields` into a list of field paths, if present and non-empty.
    pub fn parsed_fields(&self) -> Option<Vec<String>> {
        self.fields
            .as_deref()
            .map(parse_fields)
            .filter(|f| !f.is_empty())
    }

    /// Returns `true` when interactive terminal input must not be attempted.
    pub fn is_non_interactive(&self) -> bool {
        self.is_non_interactive_with_tty(std::io::stdin().is_terminal())
    }

    /// Testable helper accepting an explicit TTY indicator.
    pub fn is_non_interactive_with_tty(&self, stdin_is_tty: bool) -> bool {
        self.no_interactive || self.is_machine_output() || !stdin_is_tty
    }
}

/// Parses `--timeout` values accepting either a humantime duration (`30s`, `2m`, `500ms`)
/// or a plain positive integer count of seconds (`60`).
pub fn parse_timeout_duration(raw: &str) -> Result<Duration, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("timeout must not be empty".to_string());
    }
    let dur = if let Ok(secs) = trimmed.parse::<u64>() {
        Duration::from_secs(secs)
    } else {
        humantime::parse_duration(trimmed)
            .map_err(|e| format!("invalid timeout '{raw}': {e}"))?
    };
    if dur.is_zero() {
        return Err("timeout must be greater than zero".to_string());
    }
    Ok(dur)
}

/// Resolves the biliup configuration directory:
/// 1. `BILIUP_CONFIG_DIR` environment variable if set and non-empty
/// 2. `dirs::config_dir()/biliup`
/// 3. Fallback `.biliup` in the current directory
pub fn resolve_config_dir() -> PathBuf {
    let env_val = std::env::var(ENV_CONFIG_DIR).ok();
    resolve_config_dir_with(env_val.as_deref())
}

/// Testable helper resolving config directory from an optional env value.
pub fn resolve_config_dir_with(env_val: Option<&str>) -> PathBuf {
    if let Some(raw) = env_val.map(str::trim).filter(|s| !s.is_empty()) {
        let expanded = shellexpand::tilde(raw);
        return PathBuf::from(expanded.as_ref());
    }
    dirs::config_dir()
        .map(|base| base.join("biliup"))
        .unwrap_or_else(|| PathBuf::from(".biliup"))
}

/// Creates a directory (and parents); on Unix applies `0700` when `private` is `true`.
pub fn ensure_dir(dir: &Path, private: bool) -> AgentResult<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = private;
    Ok(())
}

/// Creates a directory (and parents) and applies owner-only `0700` permissions on Unix.
pub fn ensure_private_dir(dir: &Path) -> AgentResult<()> {
    ensure_dir(dir, true)
}

/// Atomically writes `bytes` to `path` via a sibling temp file + `sync_all` + rename,
/// tightening Unix permissions to `0600` (and parent dir to `0700`) when `private` is `true`.
pub fn atomic_write_file(path: &Path, bytes: &[u8], private: bool) -> AgentResult<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_dir(parent, private)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("data");

    let mut temp_path;
    let mut temp_file;
    loop {
        temp_path = parent.join(format!(
            ".{file_name}.biliup-tmp-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&temp_path) {
            Ok(f) => {
                temp_file = f;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }

    let write_res = (|| -> std::io::Result<()> {
        temp_file.write_all(bytes)?;
        temp_file.sync_all()?;
        drop(temp_file);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o600));
        }
        replace_file_atomically(&temp_path, path)
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    write_res?;
    Ok(())
}

/// Atomically writes a sensitive configuration or credential file with owner-only `0600`
/// permissions on Unix (and safe replace-existing semantics on Windows).
pub fn atomic_write_private_file(path: &Path, bytes: &[u8]) -> AgentResult<()> {
    atomic_write_file(path, bytes, true)
}

/// Appends a single JSONL line to `path`, creating parent directories and applying `0600`
/// permissions on Unix when `private` is `true`.
pub fn append_jsonl_line(path: &Path, line: &str, private: bool) -> AgentResult<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_dir(parent, private)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    writeln!(file, "{line}")?;
    file.flush()?;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Opens a local SQLite database strictly read-only without ever creating missing files
/// or running migrations. Returns `Ok(None)` if `db_path` does not exist.
pub async fn open_sqlite_readonly(
    db_path: &Path,
    max_connections: u32,
    timeout: Duration,
) -> Result<Option<sqlx::SqlitePool>, sqlx::Error> {
    if !db_path.is_file() {
        return Ok(None);
    }
    let opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(db_path)
        .read_only(true)
        .busy_timeout(timeout);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(timeout)
        .connect_with(opts)
        .await?;
    Ok(Some(pool))
}

fn replace_file_atomically(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        std::fs::rename(src, dst)
    }
    #[cfg(windows)]
    {
        if !dst.exists() {
            return std::fs::rename(src, dst);
        }
        let parent = dst.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        let backup = parent.join(format!(
            ".biliup-bak-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::rename(dst, &backup)?;
        if let Err(err) = std::fs::rename(src, dst) {
            let _ = std::fs::rename(&backup, dst);
            return Err(err);
        }
        let _ = std::fs::remove_file(backup);
        Ok(())
    }
}

/// Validates an account or context name to prevent path traversal or invalid filenames.
pub fn validate_safe_name(name: &str, kind: &str) -> AgentResult<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(AgentError::invalid_argument(format!(
            "Invalid {kind} name '{name}': must be 1..=64 characters"
        )));
    }
    if trimmed == "." || trimmed == ".." || trimmed.starts_with('.') {
        return Err(AgentError::invalid_argument(format!(
            "Invalid {kind} name '{name}': must not start with '.'"
        )));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(AgentError::invalid_argument(format!(
            "Invalid {kind} name '{name}': only ASCII letters, digits, '-', '_', '.' are allowed"
        )));
    }
    Ok(())
}

/// Validates a strict single-segment slug (plugin/skill/draft/workflow ID):
/// 1..=64 chars, starts with ASCII alphanumeric, only ASCII letters/digits/`-`/`_`,
/// and not a Windows reserved DOS device name.
pub fn validate_safe_slug(name: &str, label: &str) -> AgentResult<()> {
    if name.is_empty() || name.len() > 64 {
        return Err(AgentError::invalid_argument(format!(
            "{label} must be between 1 and 64 characters, got '{name}'"
        )));
    }
    if !name.as_bytes()[0].is_ascii_alphanumeric() {
        return Err(AgentError::invalid_argument(format!(
            "{label} must start with an ASCII letter or digit, got '{name}'"
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(AgentError::invalid_argument(format!(
            "{label} may only contain ASCII letters, digits, '-' or '_', got '{name}'"
        )));
    }
    if crate::tools::is_windows_reserved_device_name(name) {
        return Err(AgentError::invalid_argument(format!(
            "{label} '{name}' must not be a Windows reserved device name"
        )));
    }
    Ok(())
}

/// Execution context mode: local workspace vs remote `biliup server`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContextKind {
    Local,
    Remote,
}

impl std::fmt::Display for ContextKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local => f.write_str("local"),
            Self::Remote => f.write_str("remote"),
        }
    }
}

/// Persisted execution context configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextEntry {
    pub name: String,
    pub kind: ContextKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cookie: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub updated_at: String,
}

impl ContextEntry {
    /// Default implicit local context.
    pub fn default_local() -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            name: DEFAULT_CONTEXT_NAME.to_string(),
            kind: ContextKind::Local,
            work_dir: Some(cwd.clone()),
            data_dir: Some(cwd.join("data")),
            server_url: None,
            auth_token: None,
            session_cookie: None,
            description: Some("Default local workspace".to_string()),
            updated_at: Utc::now().to_rfc3339(),
        }
    }

    /// Produces a safe, non-sensitive summary suitable for CLI output.
    pub fn to_summary(&self, active: bool) -> ContextSummary {
        ContextSummary {
            name: self.name.clone(),
            active,
            kind: self.kind,
            work_dir: self.work_dir.as_ref().map(|p| redact_str(&p.display().to_string())),
            data_dir: self.data_dir.as_ref().map(|p| redact_str(&p.display().to_string())),
            server_url: self.server_url.as_deref().map(redact_str),
            has_auth_token: self.auth_token.as_deref().is_some_and(|s| !s.is_empty()),
            has_session_cookie: self.session_cookie.as_deref().is_some_and(|s| !s.is_empty()),
            description: self.description.clone(),
            updated_at: self.updated_at.clone(),
        }
    }

    /// Validates context fields before persisting.
    pub fn validate(&self) -> AgentResult<()> {
        validate_safe_name(&self.name, "context")?;
        match self.kind {
            ContextKind::Local => Ok(()),
            ContextKind::Remote => {
                let raw = self.server_url.as_deref().map(str::trim).unwrap_or("");
                if raw.is_empty() {
                    return Err(AgentError::missing_input(
                        "Remote context requires `--server-url` (e.g. `http://127.0.0.1:19159`)",
                    ));
                }
                let parsed = Url::parse(raw).map_err(|e| {
                    AgentError::invalid_argument(format!("Invalid --server-url '{raw}': {e}"))
                })?;
                if !matches!(parsed.scheme(), "http" | "https") || !parsed.has_host() {
                    return Err(AgentError::invalid_argument(
                        "Remote context `--server-url` must use http:// or https:// with a valid host",
                    ));
                }
                Ok(())
            }
        }
    }
}

/// Redacted view of a [`ContextEntry`] without secret token or cookie values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSummary {
    pub name: String,
    pub active: bool,
    pub kind: ContextKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    pub has_auth_token: bool,
    pub has_session_cookie: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextConfig {
    pub active: String,
    pub contexts: BTreeMap<String, ContextEntry>,
}

impl Default for ContextConfig {
    fn default() -> Self {
        let mut contexts = BTreeMap::new();
        contexts.insert(DEFAULT_CONTEXT_NAME.to_string(), ContextEntry::default_local());
        Self {
            active: DEFAULT_CONTEXT_NAME.to_string(),
            contexts,
        }
    }
}

/// Manages execution contexts stored in `<config_home>/contexts.json`.
#[derive(Debug, Clone)]
pub struct ContextStore {
    path: PathBuf,
}

impl ContextStore {
    pub fn new(config_dir: impl AsRef<Path>) -> Self {
        Self {
            path: config_dir.as_ref().join(CONTEXTS_FILENAME),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> AgentResult<ContextConfig> {
        if !self.path.exists() {
            return Ok(ContextConfig::default());
        }
        let raw = std::fs::read_to_string(&self.path)?;
        if raw.trim().is_empty() {
            return Ok(ContextConfig::default());
        }
        let mut cfg: ContextConfig = serde_json::from_str(&raw)?;
        cfg.contexts
            .entry(DEFAULT_CONTEXT_NAME.to_string())
            .or_insert_with(ContextEntry::default_local);
        if !cfg.contexts.contains_key(&cfg.active) {
            cfg.active = DEFAULT_CONTEXT_NAME.to_string();
        }
        Ok(cfg)
    }

    pub fn save(&self, cfg: &ContextConfig) -> AgentResult<()> {
        let mut bytes = serde_json::to_vec_pretty(cfg)?;
        bytes.push(b'\n');
        atomic_write_private_file(&self.path, &bytes)
    }

    pub fn list(&self) -> AgentResult<Vec<ContextSummary>> {
        let cfg = self.load()?;
        Ok(cfg
            .contexts
            .values()
            .map(|entry| entry.to_summary(entry.name == cfg.active))
            .collect())
    }

    /// Resolves the effective context, honoring `--context <name>` single-command override.
    pub fn resolve(&self, override_name: Option<&str>) -> AgentResult<ContextEntry> {
        let cfg = self.load()?;
        let target_name = override_name.unwrap_or(&cfg.active);
        cfg.contexts.get(target_name).cloned().ok_or_else(|| {
            AgentError::not_found(format!("Execution context '{target_name}' does not exist"))
                .with_hint("Run `biliup context list` to inspect available contexts.")
        })
    }

    pub fn set(&self, mut entry: ContextEntry, activate: bool) -> AgentResult<ContextEntry> {
        entry.validate()?;
        entry.updated_at = Utc::now().to_rfc3339();
        let mut cfg = self.load()?;
        let name = entry.name.clone();
        cfg.contexts.insert(name.clone(), entry.clone());
        if activate {
            cfg.active = name;
        }
        self.save(&cfg)?;
        Ok(entry)
    }

    pub fn use_context(&self, name: &str) -> AgentResult<ContextEntry> {
        validate_safe_name(name, "context")?;
        let mut cfg = self.load()?;
        let entry = cfg.contexts.get(name).cloned().ok_or_else(|| {
            AgentError::not_found(format!("Execution context '{name}' does not exist"))
                .with_hint("Create it first with `biliup context set <name> ...`.")
        })?;
        cfg.active = name.to_string();
        self.save(&cfg)?;
        Ok(entry)
    }

    pub fn delete(&self, name: &str) -> AgentResult<ContextEntry> {
        validate_safe_name(name, "context")?;
        if name == DEFAULT_CONTEXT_NAME {
            return Err(AgentError::invalid_argument(
                "Cannot delete the built-in 'local' context",
            ));
        }
        let mut cfg = self.load()?;
        let removed = cfg.contexts.remove(name).ok_or_else(|| {
            AgentError::not_found(format!("Execution context '{name}' does not exist"))
        })?;
        if cfg.active == name {
            cfg.active = DEFAULT_CONTEXT_NAME.to_string();
        }
        self.save(&cfg)?;
        Ok(removed)
    }
}

/// CLI arguments for `biliup context ...`.
#[derive(Debug, Clone, Args)]
pub struct ContextCmd {
    #[command(subcommand)]
    pub action: ContextSubcommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ContextSubcommand {
    /// List configured execution contexts
    List,
    /// Show details of the active (or specified) context
    Show {
        /// Optional context name (defaults to `--context` or active context)
        name: Option<String>,
    },
    /// Create or update a local or remote execution context
    Set {
        /// Context name
        name: String,
        /// Context kind (`local` or `remote`)
        #[arg(long, value_enum, default_value = "local")]
        kind: ContextKind,
        /// Working directory (for `local` context)
        #[arg(long)]
        work_dir: Option<PathBuf>,
        /// Data directory containing `data.sqlite3` (for `local` context)
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Remote `biliup server` base URL (required for `remote` context)
        #[arg(long)]
        server_url: Option<String>,
        /// Optional Bearer token for remote server authentication
        #[arg(long)]
        auth_token: Option<String>,
        /// Optional Cookie header (e.g. `biliup.sid=...`) for remote server authentication
        #[arg(long)]
        session_cookie: Option<String>,
        /// Human-readable description
        #[arg(long)]
        description: Option<String>,
        /// Switch to this context immediately after saving
        #[arg(long)]
        activate: bool,
    },
    /// Switch the default active execution context
    Use {
        /// Context name to activate
        name: String,
    },
    /// Delete a configured execution context
    Delete {
        /// Context name to delete
        name: String,
    },
}

/// Executes `biliup context ...` and returns structured `(json_data, human_text)`.
pub async fn run_context_cmd(
    cmd: &ContextCmd,
    flags: &GlobalAgentFlags,
    config_dir: &Path,
) -> AgentResult<(Value, String)> {
    let store = ContextStore::new(config_dir);
    let audit = AuditLogger::new(config_dir);
    let active_ctx_name = store
        .load()
        .map(|c| c.active)
        .unwrap_or_else(|_| DEFAULT_CONTEXT_NAME.to_string());

    match &cmd.action {
        ContextSubcommand::List => {
            let items = store.list()?;
            let mut lines = vec![format!(
                "{:<2} {:<16} {:<8} {:<36} {}",
                "*", "NAME", "KIND", "TARGET", "AUTH"
            )];
            for item in &items {
                let mark = if item.active { "*" } else { " " };
                let target = match item.kind {
                    ContextKind::Remote => item.server_url.as_deref().unwrap_or("-"),
                    ContextKind::Local => item.work_dir.as_deref().unwrap_or("."),
                };
                let auth = if item.has_auth_token || item.has_session_cookie {
                    "configured"
                } else {
                    "none"
                };
                lines.push(format!(
                    "{:<2} {:<16} {:<8} {:<36} {}",
                    mark, item.name, item.kind, target, auth
                ));
            }
            let data = json!({
                "active": active_ctx_name,
                "items": items,
            });
            Ok((data, lines.join("\n")))
        }
        ContextSubcommand::Show { name } => {
            let target = name.as_deref().or(flags.context.as_deref());
            let entry = store.resolve(target)?;
            let summary = entry.to_summary(entry.name == active_ctx_name);
            let human = format!(
                "Context: {} ({})\nActive: {}\nTarget: {}",
                summary.name,
                summary.kind,
                summary.active,
                summary
                    .server_url
                    .as_deref()
                    .or(summary.work_dir.as_deref())
                    .unwrap_or("-")
            );
            Ok((serde_json::to_value(&summary)?, human))
        }
        ContextSubcommand::Set {
            name,
            kind,
            work_dir,
            data_dir,
            server_url,
            auth_token,
            session_cookie,
            description,
            activate,
        } => {
            let entry = ContextEntry {
                name: name.clone(),
                kind: *kind,
                work_dir: work_dir.clone(),
                data_dir: data_dir.clone(),
                server_url: server_url.clone(),
                auth_token: auth_token.clone(),
                session_cookie: session_cookie.clone(),
                description: description.clone(),
                updated_at: Utc::now().to_rfc3339(),
            };
            entry.validate()?;

            let spec = WriteActionSpec::new("context.set", format!("context:{name}"))
                .with_params(json!({
                    "name": name,
                    "kind": kind,
                    "server_url": server_url,
                    "activate": activate,
                    "auth_token": auth_token,
                    "session_cookie": session_cookie,
                }))
                .with_effect(format!("Writes context '{name}' to contexts.json"));

            match check_write_gate(flags, &spec) {
                Ok(WriteGateOutcome::DryRun(preview)) => {
                    let _ = audit.log_write_outcome(
                        flags,
                        &active_ctx_name,
                        "context.set",
                        name,
                        Some(preview.params.clone()),
                        &Ok("dry-run".to_string()),
                        true,
                    );
                    Ok((preview.to_value(), preview.render_human()))
                }
                Ok(WriteGateOutcome::Proceed) => {
                    let res = store.set(entry, *activate);
                    let _ = audit.log_write_outcome(
                        flags,
                        &active_ctx_name,
                        "context.set",
                        name,
                        Some(spec.params.clone()),
                        &res.as_ref()
                            .map(|e| format!("saved {} ({})", e.name, e.kind))
                            .map_err(Clone::clone),
                        false,
                    );
                    let saved = res?;
                    let summary = saved.to_summary(*activate || saved.name == active_ctx_name);
                    let human = format!("Saved context '{}' ({})", saved.name, saved.kind);
                    Ok((serde_json::to_value(&summary)?, human))
                }
                Err(err) => {
                    let _ = audit.log_write_outcome(
                        flags,
                        &active_ctx_name,
                        "context.set",
                        name,
                        Some(spec.params.clone()),
                        &Err(err.clone()),
                        false,
                    );
                    Err(err)
                }
            }
        }
        ContextSubcommand::Use { name } => {
            let spec = WriteActionSpec::new("context.use", format!("context:{name}"))
                .with_params(json!({"name": name}))
                .with_effect(format!("Sets active execution context to '{name}'"));

            match check_write_gate(flags, &spec) {
                Ok(WriteGateOutcome::DryRun(preview)) => {
                    let _ = audit.log_write_outcome(
                        flags,
                        &active_ctx_name,
                        "context.use",
                        name,
                        Some(preview.params.clone()),
                        &Ok("dry-run".to_string()),
                        true,
                    );
                    Ok((preview.to_value(), preview.render_human()))
                }
                Ok(WriteGateOutcome::Proceed) => {
                    let res = store.use_context(name);
                    let _ = audit.log_write_outcome(
                        flags,
                        name,
                        "context.use",
                        name,
                        Some(spec.params.clone()),
                        &res.as_ref()
                            .map(|e| format!("activated {}", e.name))
                            .map_err(Clone::clone),
                        false,
                    );
                    let activated = res?;
                    let summary = activated.to_summary(true);
                    Ok((
                        serde_json::to_value(&summary)?,
                        format!("Switched active context to '{}'", activated.name),
                    ))
                }
                Err(err) => {
                    let _ = audit.log_write_outcome(
                        flags,
                        &active_ctx_name,
                        "context.use",
                        name,
                        Some(spec.params.clone()),
                        &Err(err.clone()),
                        false,
                    );
                    Err(err)
                }
            }
        }
        ContextSubcommand::Delete { name } => {
            let spec = WriteActionSpec::new("context.delete", format!("context:{name}"))
                .with_params(json!({"name": name}))
                .with_effect(format!("Removes context '{name}' from contexts.json"))
                .high_risk(true);

            match check_write_gate(flags, &spec) {
                Ok(WriteGateOutcome::DryRun(preview)) => {
                    let _ = audit.log_write_outcome(
                        flags,
                        &active_ctx_name,
                        "context.delete",
                        name,
                        Some(preview.params.clone()),
                        &Ok("dry-run".to_string()),
                        true,
                    );
                    Ok((preview.to_value(), preview.render_human()))
                }
                Ok(WriteGateOutcome::Proceed) => {
                    let res = store.delete(name);
                    let _ = audit.log_write_outcome(
                        flags,
                        &active_ctx_name,
                        "context.delete",
                        name,
                        Some(spec.params.clone()),
                        &res.as_ref()
                            .map(|e| format!("deleted {}", e.name))
                            .map_err(Clone::clone),
                        false,
                    );
                    let removed = res?;
                    Ok((
                        json!({"deleted": removed.name, "kind": removed.kind}),
                        format!("Deleted context '{}'", removed.name),
                    ))
                }
                Err(err) => {
                    let _ = audit.log_write_outcome(
                        flags,
                        &active_ctx_name,
                        "context.delete",
                        name,
                        Some(spec.params.clone()),
                        &Err(err.clone()),
                        false,
                    );
                    Err(err)
                }
            }
        }
    }
}

/// HTTP client targeting a remote `biliup server` `/v1/*` API, shared by domain commands.
#[derive(Debug, Clone)]
pub struct RemoteClient {
    base_url: Url,
    client: reqwest::Client,
    auth_token: Option<String>,
    session_cookie: Option<String>,
}

impl RemoteClient {
    /// Builds a `RemoteClient` from a `ContextKind::Remote` context entry.
    pub fn from_context(
        entry: &ContextEntry,
        proxy: Option<&str>,
        timeout: Option<Duration>,
    ) -> AgentResult<Self> {
        if entry.kind != ContextKind::Remote {
            return Err(AgentError::invalid_argument(format!(
                "Context '{}' is not a remote context",
                entry.name
            )));
        }
        let url = entry.server_url.as_deref().ok_or_else(|| {
            AgentError::missing_input(format!(
                "Remote context '{}' has no server_url configured",
                entry.name
            ))
        })?;
        Self::new(
            url,
            entry.auth_token.clone(),
            entry.session_cookie.clone(),
            proxy,
            timeout,
        )
    }

    /// Builds a `RemoteClient` from a base URL and a flexible raw auth string
    /// (`cookie:...`, `Bearer ...`, `Basic ...`, raw `k=v` cookie, or raw bearer token).
    pub fn from_auth_header(
        base_url: &str,
        raw_auth: Option<&str>,
        proxy: Option<&str>,
        timeout: Option<Duration>,
    ) -> AgentResult<Self> {
        let mut auth_token = None;
        let mut session_cookie = None;
        if let Some(raw) = raw_auth.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(cookie_val) = raw
                .strip_prefix("cookie:")
                .or_else(|| raw.strip_prefix("Cookie:"))
            {
                session_cookie = Some(cookie_val.trim().to_string());
            } else if raw.starts_with("Bearer ") || raw.starts_with("Basic ") {
                auth_token = Some(raw.to_string());
            } else if raw.contains('=') {
                session_cookie = Some(raw.to_string());
            } else {
                auth_token = Some(format!("Bearer {raw}"));
            }
        }
        Self::new(base_url, auth_token, session_cookie, proxy, timeout)
    }

    /// Builds a `RemoteClient` from explicit base URL and optional credentials.
    pub fn new(
        base_url: &str,
        auth_token: Option<String>,
        session_cookie: Option<String>,
        proxy: Option<&str>,
        timeout: Option<Duration>,
    ) -> AgentResult<Self> {
        let trimmed = base_url.trim().trim_end_matches('/');
        let parsed = Url::parse(trimmed)?;
        if !matches!(parsed.scheme(), "http" | "https") || !parsed.has_host() {
            return Err(AgentError::invalid_argument(
                "Remote server URL must be http:// or https:// with a valid host",
            ));
        }

        let mut builder = biliup::http_client_builder()
            .user_agent(format!("biliup-cli/{}", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout.unwrap_or_else(|| Duration::from_secs(30)));
        if let Some(proxy_url) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
            let p = reqwest::Proxy::all(proxy_url).map_err(|e| {
                AgentError::invalid_argument(format!("Invalid proxy URL: {}", e.without_url()))
            })?;
            builder = builder.proxy(p);
        }
        let client = builder.build().map_err(AgentError::from)?;
        Ok(Self {
            base_url: parsed,
            client,
            auth_token: auth_token.filter(|s| !s.trim().is_empty()),
            session_cookie: session_cookie.filter(|s| !s.trim().is_empty()),
        })
    }

    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    fn endpoint_url(&self, path: &str) -> AgentResult<Url> {
        let clean = path.trim_start_matches('/');
        let joined = format!("{}/{}", self.base_url.as_str().trim_end_matches('/'), clean);
        Url::parse(&joined).map_err(AgentError::from)
    }

    fn apply_auth(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(token) = &self.auth_token {
            let trimmed = token.trim();
            let header_value = if trimmed
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
                || trimmed
                    .get(..6)
                    .is_some_and(|p| p.eq_ignore_ascii_case("basic "))
            {
                trimmed.to_string()
            } else {
                format!("Bearer {trimmed}")
            };
            req = req.header(reqwest::header::AUTHORIZATION, header_value);
        }
        if let Some(cookie) = &self.session_cookie {
            req = req.header(reqwest::header::COOKIE, cookie);
        }
        req
    }

    async fn send_bytes(&self, req: reqwest::RequestBuilder) -> AgentResult<bytes::Bytes> {
        let resp = self.apply_auth(req).send().await.map_err(AgentError::from)?;
        Self::ensure_success_bytes(resp).await
    }

    async fn ensure_success_bytes(resp: reqwest::Response) -> AgentResult<bytes::Bytes> {
        let status = resp.status();
        let body = resp.bytes().await.map_err(AgentError::from)?;
        if !status.is_success() {
            let text = String::from_utf8_lossy(&body);
            let msg = format!(
                "Remote server returned HTTP {}: {}",
                status.as_u16(),
                redact_str(text.trim())
            );
            return Err(match status.as_u16() {
                400 | 422 => AgentError::invalid_argument(msg),
                401 => AgentError::auth_required(msg),
                403 => AgentError::permission_denied(msg),
                404 => AgentError::not_found(msg),
                408 | 504 => AgentError::timeout(msg),
                409 => AgentError::conflict(msg),
                429 => AgentError::rate_limited(msg),
                500..=599 => AgentError::upstream_error(msg),
                _ => AgentError::upstream_error(msg).with_retryable(false),
            });
        }
        Ok(body)
    }

    async fn send_json(&self, req: reqwest::RequestBuilder) -> AgentResult<Value> {
        let body = self.send_bytes(req).await?;
        if body.is_empty() {
            return Ok(Value::Null);
        }
        match serde_json::from_slice::<Value>(&body) {
            Ok(v) => Ok(v),
            Err(_) => Ok(json!({
                "raw": String::from_utf8_lossy(&body).into_owned()
            })),
        }
    }

    pub async fn get_json(&self, path: &str, query: &[(&str, &str)]) -> AgentResult<Value> {
        let url = self.endpoint_url(path)?;
        let req = self.client.get(url).query(query);
        self.send_json(req).await
    }

    pub async fn get_typed<T: serde::de::DeserializeOwned>(&self, path: &str) -> AgentResult<T> {
        let url = self.endpoint_url(path)?;
        let body = self.send_bytes(self.client.get(url)).await?;
        serde_json::from_slice(&body).map_err(AgentError::from)
    }

    pub async fn get_optional<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> AgentResult<Option<T>> {
        let url = self.endpoint_url(path)?;
        let resp = self
            .apply_auth(self.client.get(url))
            .send()
            .await
            .map_err(AgentError::from)?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let body = Self::ensure_success_bytes(resp).await?;
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(AgentError::from)
    }

    pub async fn send_typed<B: Serialize, T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
    ) -> AgentResult<T> {
        let url = self.endpoint_url(path)?;
        let mut req = self.client.request(method, url);
        if let Some(payload) = body {
            req = req.json(payload);
        }
        let bytes = self.send_bytes(req).await?;
        serde_json::from_slice(&bytes).map_err(AgentError::from)
    }

    pub async fn send_empty(&self, method: reqwest::Method, path: &str) -> AgentResult<()> {
        let url = self.endpoint_url(path)?;
        self.send_bytes(self.client.request(method, url)).await?;
        Ok(())
    }

    /// Probes the remote `biliup server` health via `GET /v1/status`.
    pub async fn health_check(&self) -> AgentResult<Value> {
        self.get_json("/v1/status", &[]).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::error::ErrorCode;
    use crate::cli::Commands;
    use clap::{CommandFactory, Parser};

    /// Verifies that flattening `GlobalAgentFlags` onto the existing `Cli` command tree
    /// produces zero short-flag or long-flag collisions across every subcommand.
    #[derive(Parser)]
    struct TestMergedCli {
        #[command(subcommand)]
        command: Commands,
        #[arg(short, long)]
        proxy: Option<String>,
        #[arg(short, long, default_value = "cookies.json")]
        user_cookie: PathBuf,
        #[command(flatten)]
        agent: GlobalAgentFlags,
    }

    #[test]
    fn global_agent_flags_have_no_short_flags_and_never_collide_with_existing_cli() {
        let cmd = TestMergedCli::command();
        cmd.clone().debug_assert();

        // Confirm none of the GlobalAgentFlags define a short option.
        let global_names = [
            "json",
            "jsonl",
            "account",
            "context",
            "dry-run",
            "yes",
            "no-interactive",
            "quiet",
            "timeout",
            "read-only",
            "fields",
            "stdin-json",
        ];
        for name in global_names {
            let arg = cmd
                .get_arguments()
                .find(|a| a.get_long() == Some(name))
                .unwrap_or_else(|| panic!("missing global arg --{name}"));
            assert!(
                arg.get_short().is_none(),
                "global arg --{name} must not define a short flag"
            );
            assert!(arg.is_global_set(), "--{name} must be global");
        }

        // Parse alongside existing short flags (-q, -p, -l, -u)
        let parsed = TestMergedCli::try_parse_from([
            "biliup",
            "--json",
            "--timeout",
            "45s",
            "--account",
            "work",
            "--read-only",
            "-u",
            "custom.json",
            "download",
            "https://www.bilibili.com/video/BV1xx411c7mD",
            "-q",
            "1080p",
            "-p",
            "2",
            "-l",
        ])
        .unwrap();
        assert!(parsed.agent.json);
        assert!(parsed.agent.read_only);
        assert_eq!(parsed.agent.account.as_deref(), Some("work"));
        assert_eq!(parsed.agent.timeout, Some(Duration::from_secs(45)));
    }

    #[test]
    fn context_store_crud_and_single_command_override() {
        let dir = tempfile::tempdir().unwrap();
        let store = ContextStore::new(dir.path());

        // Implicit local context exists by default
        let default_ctx = store.resolve(None).unwrap();
        assert_eq!(default_ctx.name, "local");
        assert_eq!(default_ctx.kind, ContextKind::Local);

        // Add remote context
        let remote = ContextEntry {
            name: "prod".into(),
            kind: ContextKind::Remote,
            work_dir: None,
            data_dir: None,
            server_url: Some("https://biliup.example.com".into()),
            auth_token: Some("secret-bearer-token".into()),
            session_cookie: Some("biliup.sid=secret-sid".into()),
            description: Some("Production recorder".into()),
            updated_at: String::new(),
        };
        store.set(remote, false).unwrap();

        // Active is still local, while override resolves prod
        assert_eq!(store.resolve(None).unwrap().name, "local");
        assert_eq!(store.resolve(Some("prod")).unwrap().name, "prod");

        // Switch active context
        store.use_context("prod").unwrap();
        assert_eq!(store.resolve(None).unwrap().name, "prod");

        // Summary must never expose raw secrets
        let summaries = store.list().unwrap();
        let prod_summary = summaries.iter().find(|s| s.name == "prod").unwrap();
        assert!(prod_summary.active);
        assert!(prod_summary.has_auth_token);
        assert!(prod_summary.has_session_cookie);
        let serialized = serde_json::to_string(&summaries).unwrap();
        assert!(!serialized.contains("secret-bearer-token"));
        assert!(!serialized.contains("secret-sid"));

        // Deleting active custom context resets active back to local
        store.delete("prod").unwrap();
        assert_eq!(store.resolve(None).unwrap().name, "local");

        // Built-in local cannot be deleted
        assert_eq!(
            store.delete("local").unwrap_err().code,
            ErrorCode::InvalidArgument
        );

        // Path traversal rejected
        assert_eq!(
            validate_safe_name("../evil", "context").unwrap_err().code,
            ErrorCode::InvalidArgument
        );
    }

    #[tokio::test]
    async fn remote_client_sends_auth_headers_and_maps_http_status() {
        let app = axum::Router::new()
            .route(
                "/v1/status",
                axum::routing::get(|headers: axum::http::HeaderMap| async move {
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let cookie = headers
                        .get(axum::http::header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth == "Bearer tok-ok" && cookie == "biliup.sid=sid-ok" {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({"version": "1.4.0", "ok": true})),
                        )
                    } else {
                        (
                            axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(json!({"message": "unauthorized"})),
                        )
                    }
                }),
            )
            .route(
                "/v1/rate-limited",
                axum::routing::get(|| async {
                    (axum::http::StatusCode::TOO_MANY_REQUESTS, "slow down")
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = RemoteClient::new(
            &format!("http://{addr}"),
            Some("tok-ok".into()),
            Some("biliup.sid=sid-ok".into()),
            None,
            Some(Duration::from_secs(5)),
        )
        .unwrap();
        let status = client.health_check().await.unwrap();
        assert_eq!(status["ok"], json!(true));

        let err_429 = client.get_json("/v1/rate-limited", &[]).await.unwrap_err();
        assert_eq!(err_429.code, ErrorCode::RateLimited);
        assert!(err_429.retryable);

        let bad_client =
            RemoteClient::new(&format!("http://{addr}"), None, None, None, None).unwrap();
        let err_401 = bad_client.health_check().await.unwrap_err();
        assert_eq!(err_401.code, ErrorCode::AuthRequired);

        server.abort();
    }

    #[tokio::test]
    async fn run_context_cmd_supports_set_list_show_use_delete_and_safety_gates() {
        let dir = tempfile::tempdir().unwrap();
        let flags = GlobalAgentFlags {
            no_interactive: true,
            ..Default::default()
        };

        // Read-only blocks set
        let ro_flags = GlobalAgentFlags {
            read_only: true,
            ..Default::default()
        };
        let set_cmd = ContextCmd {
            action: ContextSubcommand::Set {
                name: "staging".into(),
                kind: ContextKind::Remote,
                work_dir: None,
                data_dir: None,
                server_url: Some("http://127.0.0.1:19159".into()),
                auth_token: Some("secret-tok".into()),
                session_cookie: None,
                description: Some("Staging".into()),
                activate: true,
            },
        };
        assert_eq!(
            run_context_cmd(&set_cmd, &ro_flags, dir.path())
                .await
                .unwrap_err()
                .code,
            ErrorCode::ReadOnlyMode
        );

        // Save and activate staging
        let (saved, _) = run_context_cmd(&set_cmd, &flags, dir.path()).await.unwrap();
        assert_eq!(saved["name"], json!("staging"));
        assert_eq!(saved["has_auth_token"], json!(true));

        // List & show
        let (list_val, _) = run_context_cmd(
            &ContextCmd {
                action: ContextSubcommand::List,
            },
            &flags,
            dir.path(),
        )
        .await
        .unwrap();
        assert_eq!(list_val["active"], json!("staging"));

        // Delete requires --yes when non-interactive
        let del_cmd = ContextCmd {
            action: ContextSubcommand::Delete {
                name: "staging".into(),
            },
        };
        assert_eq!(
            run_context_cmd(&del_cmd, &flags, dir.path())
                .await
                .unwrap_err()
                .code,
            ErrorCode::ConfirmationRequired
        );

        // Delete with --yes succeeds
        let yes_flags = GlobalAgentFlags {
            no_interactive: true,
            yes: true,
            ..Default::default()
        };
        let (del_val, _) = run_context_cmd(&del_cmd, &yes_flags, dir.path())
            .await
            .unwrap();
        assert_eq!(del_val["deleted"], json!("staging"));

        // Config dir resolution prefers BILIUP_CONFIG_DIR
        assert_eq!(
            resolve_config_dir_with(Some("/custom/biliup-cfg")),
            PathBuf::from("/custom/biliup-cfg")
        );
        assert_eq!(parse_timeout_duration("30").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_timeout_duration("2m").unwrap(), Duration::from_secs(120));
        assert!(parse_timeout_duration("0s").is_err());
    }

    #[test]
    fn machine_output_flags_force_non_interactive_even_on_tty() {
        let human = GlobalAgentFlags::default();
        assert!(!human.is_non_interactive_with_tty(true));
        assert!(human.is_non_interactive_with_tty(false));

        let json_flags = GlobalAgentFlags {
            json: true,
            ..Default::default()
        };
        assert!(json_flags.is_non_interactive_with_tty(true));

        let jsonl_flags = GlobalAgentFlags {
            jsonl: true,
            ..Default::default()
        };
        assert!(jsonl_flags.is_non_interactive_with_tty(true));
    }

    #[tokio::test]
    async fn remote_client_does_not_duplicate_bearer_basic_or_follow_redirects() {
        let app = axum::Router::new()
            .route(
                "/v1/auth-echo",
                axum::routing::get(|headers: axum::http::HeaderMap| async move {
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    axum::Json(json!({ "auth": auth }))
                }),
            )
            .route(
                "/v1/redirect",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::FOUND,
                        [(axum::http::header::LOCATION, "http://127.0.0.1/v1/auth-echo")],
                    )
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let bearer_client = RemoteClient::new(
            &format!("http://{addr}"),
            Some("Bearer already-prefixed".into()),
            None,
            None,
            Some(Duration::from_secs(5)),
        )
        .unwrap();
        let echoed = bearer_client.get_json("/v1/auth-echo", &[]).await.unwrap();
        assert_eq!(echoed["auth"], json!("Bearer already-prefixed"));

        let basic_client = RemoteClient::new(
            &format!("http://{addr}"),
            Some("Basic dXNlcjpwYXNz".into()),
            None,
            None,
            Some(Duration::from_secs(5)),
        )
        .unwrap();
        let echoed_basic = basic_client.get_json("/v1/auth-echo", &[]).await.unwrap();
        assert_eq!(echoed_basic["auth"], json!("Basic dXNlcjpwYXNz"));

        // 302 redirect must NOT be followed automatically
        let redir_err = bearer_client
            .get_json("/v1/redirect", &[])
            .await
            .unwrap_err();
        assert!(redir_err.message.contains("302"));

        server.abort();
    }
}
