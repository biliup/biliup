//! Agent extension subsystem for Issue #1963:
//! - 1.7 Plugin system (`plugin`)
//! - 1.9 Standard MCP Server (`mcp`)
//! - 2.11 AI Creator & Operations Assistant data/orchestration layer (`assistant`)
//! - 2.12 Event subscription & automation workflows (`events`, `workflow`)

pub mod assistant;
pub mod events;
pub mod mcp;
pub mod plugin;
pub mod workflow;

use crate::agent::context::GlobalAgentFlags;
use crate::agent::error::{AgentError, AgentResult};
use crate::agent::safety::{WriteActionSpec, check_write_gate};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

pub use crate::agent::context::{
    append_jsonl_line, atomic_write_file as write_file_atomic, ensure_dir, resolve_config_dir,
    validate_safe_slug,
};
pub use crate::agent::net::{
    build_safe_http_client_for_url, is_private_or_special_ip, validate_outbound_url,
    validate_outbound_url_static,
};
pub use crate::agent::protocol::{is_sensitive_key, redact_str as redact_inline_secrets};

/// Canonical error codes aligned with the Issue #1963 CLI protocol.
pub mod error_codes {
    use crate::agent::error::ErrorCode;

    pub const INVALID_ARGUMENT: ErrorCode = ErrorCode::InvalidArgument;
    pub const MISSING_INPUT: ErrorCode = ErrorCode::MissingInput;
    pub const AUTH_REQUIRED: ErrorCode = ErrorCode::AuthRequired;
    pub const AUTH_EXPIRED: ErrorCode = ErrorCode::AuthExpired;
    pub const PERMISSION_DENIED: ErrorCode = ErrorCode::PermissionDenied;
    pub const READ_ONLY_MODE: ErrorCode = ErrorCode::ReadOnlyMode;
    pub const CONFIRMATION_REQUIRED: ErrorCode = ErrorCode::ConfirmationRequired;
    pub const NOT_FOUND: ErrorCode = ErrorCode::NotFound;
    pub const NETWORK_ERROR: ErrorCode = ErrorCode::NetworkError;
    pub const UPSTREAM_ERROR: ErrorCode = ErrorCode::UpstreamError;
    pub const TIMEOUT: ErrorCode = ErrorCode::Timeout;
    pub const CONFLICT: ErrorCode = ErrorCode::Conflict;
    pub const INTERNAL_ERROR: ErrorCode = ErrorCode::InternalError;
}

/// Unified structured error alias for all `agent_ext` commands and services.
pub type AgentExtError = AgentError;

pub type ExtResult<T> = AgentResult<T>;

/// Standardized command output: `(structured JSON data, human-readable text)`.
pub type CommandOutput = (Value, String);

/// Shared runtime context passed into `agent_ext` CLI handlers.
#[derive(Debug, Clone)]
pub struct ExtRuntimeContext {
    pub config_dir: PathBuf,
    pub work_dir: PathBuf,
    pub user_cookie: PathBuf,
    pub explicit_cookie: Option<PathBuf>,
    pub account: Option<String>,
    pub context: Option<String>,
    pub proxy: Option<String>,
    pub read_only: bool,
    pub dry_run: bool,
    pub yes: bool,
    pub no_interactive: bool,
    pub json: bool,
    pub jsonl: bool,
    pub timeout_secs: Option<u64>,
}

impl ExtRuntimeContext {
    #[cfg(test)]
    pub fn with_dirs(config_dir: impl Into<PathBuf>, work_dir: impl Into<PathBuf>) -> Self {
        let work_dir = work_dir.into();
        Self {
            config_dir: config_dir.into(),
            user_cookie: work_dir.join("cookies.json"),
            explicit_cookie: None,
            work_dir,
            account: None,
            context: None,
            proxy: None,
            read_only: false,
            dry_run: false,
            yes: false,
            no_interactive: false,
            json: false,
            jsonl: false,
            timeout_secs: None,
        }
    }

    fn safety_flags(&self) -> GlobalAgentFlags {
        GlobalAgentFlags {
            json: self.json,
            jsonl: self.jsonl,
            read_only: self.read_only,
            dry_run: self.dry_run,
            yes: self.yes,
            no_interactive: self.no_interactive,
            ..GlobalAgentFlags::default()
        }
    }

    pub fn sqlite_db_path(&self) -> PathBuf {
        self.work_dir.join("data").join("data.sqlite3")
    }

    pub fn check_write_allowed(&self, action: &str) -> ExtResult<()> {
        if self.read_only {
            return Err(AgentError::read_only_mode(action));
        }
        Ok(())
    }

    /// Testable variant checking whether high-risk operations require explicit `--yes`.
    #[cfg(test)]
    pub fn requires_explicit_yes_with_tty(&self, stdin_is_tty: bool) -> bool {
        self.safety_flags().is_non_interactive_with_tty(stdin_is_tty)
    }

    /// Enforces high-risk confirmation consistently via `agent::safety::check_write_gate`.
    pub fn check_high_risk_confirmation(&self, action: &str, target: &str) -> ExtResult<()> {
        if self.yes || self.dry_run {
            return Ok(());
        }
        let spec = WriteActionSpec::new(action, target).high_risk(true);
        let mut flags = self.safety_flags();
        // `check_write_allowed` handles `--read-only` separately; here we only gate confirmation.
        flags.read_only = false;
        let _ = check_write_gate(&flags, &spec)?;
        Ok(())
    }
}

/// Generates a unique, sortable, collision-resistant ID with a prefix.
pub fn generate_id(prefix: &str) -> String {
    let ts = chrono::Utc::now().timestamp_millis();
    let rnd: u64 = rand::random();
    format!("{prefix}_{ts}_{rnd:08x}")
}

/// Returns current UTC timestamp formatted as RFC 3339.
pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Encodes arbitrary bytes as lowercase hexadecimal.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Computes lowercase hex SHA-256 digest of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

/// Computes lowercase hex SHA-256 digest of a file on disk.
pub fn sha256_file(path: &Path) -> ExtResult<String> {
    let bytes = std::fs::read(path).map_err(|e| {
        AgentError::internal_error(format!("failed to read '{}' for sha256: {e}", path.display()))
    })?;
    Ok(sha256_hex(&bytes))
}

/// Loads a JSON file into `T`, returning `T::default()` if the file is missing or blank.
pub fn load_json_or_default<T: Default + serde::de::DeserializeOwned>(
    path: &Path,
    label: &str,
) -> ExtResult<T> {
    if !path.exists() {
        return Ok(T::default());
    }
    let raw = std::fs::read_to_string(path).map_err(|e| {
        AgentError::internal_error(format!("failed to read {label} '{}': {e}", path.display()))
    })?;
    if raw.trim().is_empty() {
        return Ok(T::default());
    }
    serde_json::from_str(&raw).map_err(|e| {
        AgentError::internal_error(format!("invalid {label} JSON '{}': {e}", path.display()))
    })
}

/// Serializes `value` as pretty JSON and writes it atomically to `path`.
pub fn save_json_atomic<T: Serialize + ?Sized>(
    path: &Path,
    value: &T,
    label: &str,
    private: bool,
) -> ExtResult<()> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| AgentError::internal_error(format!("failed to serialize {label}: {e}")))?;
    write_file_atomic(path, &bytes, private)
}

/// Validates a relative path strictly stays inside its base directory (no `..`, root, prefix, or NUL).
pub fn validate_safe_relative_path(raw: &str, label: &str) -> ExtResult<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(AgentError::invalid_argument(format!(
            "{label} path must be non-empty and contain no NUL bytes"
        )));
    }
    let candidate = Path::new(raw);
    if candidate.is_absolute() {
        return Err(AgentError::invalid_argument(format!(
            "{label} path must be relative, got '{raw}'"
        )));
    }
    let mut clean = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AgentError::invalid_argument(format!(
                    "{label} path contains disallowed traversal component: '{raw}'"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(AgentError::invalid_argument(format!(
            "{label} path resolves to empty path: '{raw}'"
        )));
    }
    Ok(clean)
}

/// Recursively redacts sensitive fields from a JSON value using the unified agent protocol redactor.
pub fn redact_json(value: &Value) -> Value {
    crate::agent::protocol::redact_value(value.clone())
}

/// Simple wildcard glob matcher supporting `*` and `?` (case-sensitive).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Parses `key=value` CLI arguments into an ordered map.
pub fn parse_key_value_pairs(pairs: &[String]) -> ExtResult<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in pairs {
        let Some((k, v)) = item.split_once('=') else {
            return Err(AgentExtError::invalid_argument(format!(
                "expected 'key=value' pair, got '{item}'"
            )));
        };
        let key = k.trim();
        if key.is_empty() {
            return Err(AgentExtError::invalid_argument(format!(
                "empty key in '{item}'"
            )));
        }
        map.insert(key.to_string(), v.to_string());
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser, Subcommand};

    #[derive(Parser)]
    struct MockWave2Cli {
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

        #[command(subcommand)]
        command: MockWave2Commands,
    }

    #[derive(Subcommand)]
    enum MockWave2Commands {
        Mcp(mcp::McpArgs),
        Plugin(plugin::PluginArgs),
        Events(events::EventsArgs),
        Workflow(workflow::WorkflowArgs),
        Agent(assistant::AgentArgs),
    }

    #[test]
    fn clap_zero_conflict_with_global_agent_flags() {
        // Panics immediately if any subcommand re-declares a global flag or short option.
        MockWave2Cli::command().debug_assert();

        let parsed_mcp = MockWave2Cli::try_parse_from([
            "biliup",
            "mcp",
            "serve",
            "--read-only",
            "--domains",
            "search,video,analytics,record",
            "--allow-write",
        ])
        .unwrap();
        assert!(parsed_mcp.read_only);
        match parsed_mcp.command {
            MockWave2Commands::Mcp(m) => match m.action {
                mcp::McpSubcommand::Serve(s) => {
                    assert_eq!(s.domains, vec!["search", "video", "analytics", "record"]);
                    assert!(s.allow_write);
                }
                _ => panic!("expected serve"),
            },
            _ => panic!("expected mcp"),
        }

        let parsed_wf = MockWave2Cli::try_parse_from([
            "biliup",
            "workflow",
            "run",
            "demo",
            "--input",
            "a=1",
            "--dry-run",
            "--yes",
        ])
        .unwrap();
        assert!(parsed_wf.dry_run);
        assert!(parsed_wf.yes);

        let parsed_kb = MockWave2Cli::try_parse_from([
            "biliup",
            "agent",
            "kb",
            "search",
            "rust",
            "--account",
            "tech-main",
        ])
        .unwrap();
        assert_eq!(parsed_kb.account.as_deref(), Some("tech-main"));
    }

    #[test]
    fn ssrf_static_validator_blocks_private_loopback_and_metadata_urls() {
        for bad in [
            "http://127.0.0.1:8080/hook",
            "http://localhost/hook",
            "http://foo.localhost/hook",
            "http://10.0.0.1/internal",
            "http://172.16.5.4/internal",
            "http://192.168.1.10/internal",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/cgnat",
            "http://[::1]:8080/hook",
            "http://[::ffff:127.0.0.1]/hook",
            "http://[fc00::1]/hook",
            "http://[fe80::1]/hook",
            "http://[64:ff9b::127.0.0.1]/hook",
            "http://[64:ff9b:1::1]/hook",
            "http://[2002:7f00:0001::1]/hook",
            "http://[2001:0000:4136:e378:8000:63bf:3fff:fdd2]/hook",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_outbound_url_static(bad, false).is_err(),
                "expected SSRF block for {bad}"
            );
        }

        assert!(validate_outbound_url_static("https://hooks.example.com/biliup", false).is_ok());
        assert!(validate_outbound_url_static("http://[2606:4700:4700::1111]/hook", false).is_ok());
        assert!(validate_outbound_url_static("http://127.0.0.1:8080/hook", true).is_ok());
        // Even with allow_private=true, non-http(s) schemes are still rejected.
        assert!(validate_outbound_url_static("file:///etc/passwd", true).is_err());
    }

    #[test]
    fn redaction_masks_sensitive_keys_and_inline_tokens() {
        let val = serde_json::json!({
            "bvid": "BV1xx",
            "SESSDATA": "very-secret",
            "cookies": [
                {"name": "SESSDATA", "value": "cookie-obj-secret"},
                {"name": "DedeUserID", "value": "12345"}
            ],
            "nested": {
                "api_key": "sk-1234",
                "note": "Cookie: SESSDATA=abc123; SESSDATA=def456; sessdata=; SESSDATA=real789; bili_jct=csrf999; Bearer t1; bearer t2; https://u:p@example.com/x; ok=1"
            }
        });
        let redacted = redact_json(&val);
        assert_eq!(redacted["bvid"], "BV1xx");
        assert_eq!(redacted["SESSDATA"], crate::agent::protocol::REDACTED_VALUE);
        assert_eq!(
            redacted["nested"]["api_key"],
            crate::agent::protocol::REDACTED_VALUE
        );
        let serialized = serde_json::to_string(&redacted).unwrap();
        for secret in [
            "very-secret",
            "cookie-obj-secret",
            "sk-1234",
            "abc123",
            "def456",
            "real789",
            "csrf999",
            "t1",
            "t2",
            "u:p@",
        ] {
            assert!(
                !serialized.contains(secret),
                "leaked '{secret}' in {serialized}"
            );
        }
        let note = redacted["nested"]["note"].as_str().unwrap();
        assert!(note.contains("ok=1"));
    }

    #[test]
    fn ext_runtime_context_requires_explicit_yes_for_json_jsonl_or_non_tty() {
        let mut ctx = ExtRuntimeContext::with_dirs(".", ".");
        assert!(!ctx.requires_explicit_yes_with_tty(true));
        assert!(ctx.requires_explicit_yes_with_tty(false));

        ctx.json = true;
        assert!(ctx.requires_explicit_yes_with_tty(true));
        ctx.json = false;

        ctx.jsonl = true;
        assert!(ctx.requires_explicit_yes_with_tty(true));
        ctx.jsonl = false;

        ctx.no_interactive = true;
        assert!(ctx.requires_explicit_yes_with_tty(true));
    }
}
