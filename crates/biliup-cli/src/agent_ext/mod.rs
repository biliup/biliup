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

use crate::server::errors::AppError;
use error_stack::Report;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::io::IsTerminal;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use url::Url;

/// Canonical error codes aligned with the Issue #1963 CLI protocol.
pub mod error_codes {
    pub const INVALID_ARGUMENT: &str = "INVALID_ARGUMENT";
    pub const MISSING_INPUT: &str = "MISSING_INPUT";
    pub const AUTH_REQUIRED: &str = "AUTH_REQUIRED";
    pub const AUTH_EXPIRED: &str = "AUTH_EXPIRED";
    pub const PERMISSION_DENIED: &str = "PERMISSION_DENIED";
    pub const READ_ONLY_MODE: &str = "READ_ONLY_MODE";
    pub const CONFIRMATION_REQUIRED: &str = "CONFIRMATION_REQUIRED";
    pub const NOT_FOUND: &str = "NOT_FOUND";
    pub const NETWORK_ERROR: &str = "NETWORK_ERROR";
    pub const UPSTREAM_ERROR: &str = "UPSTREAM_ERROR";
    pub const TIMEOUT: &str = "TIMEOUT";
    pub const CONFLICT: &str = "CONFLICT";
    pub const INTERNAL_ERROR: &str = "INTERNAL_ERROR";
}

/// Structured error for all `agent_ext` commands and services.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentExtError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    pub retryable: bool,
}

impl AgentExtError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            hint: None,
            retryable: false,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn invalid_argument(msg: impl Into<String>) -> Self {
        Self::new(error_codes::INVALID_ARGUMENT, msg)
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(error_codes::NOT_FOUND, msg)
    }

    pub fn permission_denied(msg: impl Into<String>) -> Self {
        Self::new(error_codes::PERMISSION_DENIED, msg)
    }

    pub fn read_only(msg: impl Into<String>) -> Self {
        Self::new(error_codes::READ_ONLY_MODE, msg)
            .with_hint("Re-run without --read-only to execute mutating operations.")
    }

    pub fn confirmation_required(msg: impl Into<String>, hint: impl Into<String>) -> Self {
        Self::new(error_codes::CONFIRMATION_REQUIRED, msg).with_hint(hint)
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::new(error_codes::CONFLICT, msg)
    }

    pub fn timeout(msg: impl Into<String>) -> Self {
        Self::new(error_codes::TIMEOUT, msg).retryable(true)
    }

    pub fn network(msg: impl Into<String>) -> Self {
        Self::new(error_codes::NETWORK_ERROR, msg).retryable(true)
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(error_codes::INTERNAL_ERROR, msg)
    }

    pub fn to_error_envelope(&self) -> Value {
        serde_json::json!({
            "success": false,
            "error": self,
        })
    }

    pub fn into_app_report(self) -> Report<AppError> {
        Report::new(AppError::Custom(self.to_string()))
    }
}

impl fmt::Display for AgentExtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)?;
        if let Some(hint) = &self.hint {
            write!(f, " (hint: {hint})")?;
        }
        Ok(())
    }
}

impl std::error::Error for AgentExtError {}

impl From<AgentExtError> for Report<AppError> {
    fn from(err: AgentExtError) -> Self {
        err.into_app_report()
    }
}

pub type ExtResult<T> = Result<T, AgentExtError>;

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
    pub fn from_defaults() -> Self {
        let work_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            config_dir: resolve_config_dir(),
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

    pub fn sqlite_db_path(&self) -> PathBuf {
        self.work_dir.join("data").join("data.sqlite3")
    }

    pub fn check_write_allowed(&self, action: &str) -> ExtResult<()> {
        if self.read_only {
            return Err(AgentExtError::read_only(format!(
                "refusing mutating operation '{action}' while --read-only is active"
            )));
        }
        Ok(())
    }

    /// Returns `true` when high-risk operations must fail with `CONFIRMATION_REQUIRED`
    /// unless `--yes` is explicitly supplied (aligned with `agent::safety::check_write_gate`).
    pub fn requires_explicit_yes(&self) -> bool {
        self.requires_explicit_yes_with_tty(std::io::stdin().is_terminal())
    }

    /// Testable variant of [`Self::requires_explicit_yes`] accepting an explicit TTY indicator.
    pub fn requires_explicit_yes_with_tty(&self, stdin_is_tty: bool) -> bool {
        self.no_interactive || self.json || self.jsonl || !stdin_is_tty
    }

    /// Enforces high-risk confirmation consistently across `agent_ext` destructive operations.
    pub fn check_high_risk_confirmation(&self, action: &str, target: &str) -> ExtResult<()> {
        if self.yes || self.dry_run {
            return Ok(());
        }
        if self.requires_explicit_yes() {
            return Err(AgentExtError::confirmation_required(
                format!(
                    "high-risk operation '{action}' on '{}' requires explicit confirmation",
                    redact_inline_secrets(target)
                ),
                "Preview with --dry-run, then re-run with --yes to confirm.",
            ));
        }
        let prompt = format!(
            "Confirm high-risk action '{}' on '{}'?",
            redact_inline_secrets(action),
            redact_inline_secrets(target)
        );
        let confirmed = dialoguer::Confirm::new()
            .with_prompt(prompt)
            .default(false)
            .interact()
            .unwrap_or(false);
        if !confirmed {
            return Err(AgentExtError::confirmation_required(
                format!("high-risk operation '{action}' was cancelled"),
                "Re-run with --yes to confirm.",
            ));
        }
        Ok(())
    }
}

/// Resolves the biliup configuration directory (`$BILIUP_CONFIG_DIR` or OS config dir + `/biliup`).
pub fn resolve_config_dir() -> PathBuf {
    if let Ok(val) = std::env::var("BILIUP_CONFIG_DIR") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("biliup")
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

/// Computes lowercase hex SHA-256 digest of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Computes lowercase hex SHA-256 digest of a file on disk.
pub fn sha256_file(path: &Path) -> ExtResult<String> {
    let bytes = std::fs::read(path).map_err(|e| {
        AgentExtError::internal(format!("failed to read '{}' for sha256: {e}", path.display()))
    })?;
    Ok(sha256_hex(&bytes))
}

/// Ensures a directory exists; on Unix, applies mode `0700` when `private` is true.
pub fn ensure_dir(path: &Path, private: bool) -> ExtResult<()> {
    std::fs::create_dir_all(path).map_err(|e| {
        AgentExtError::internal(format!("failed to create directory '{}': {e}", path.display()))
    })?;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(|e| {
            AgentExtError::internal(format!(
                "failed to set private permissions on '{}': {e}",
                path.display()
            ))
        })?;
    }
    #[cfg(not(unix))]
    let _ = private;
    Ok(())
}

/// Atomically writes bytes to `path`, tightening permissions to `0600` on Unix when `private` is true.
pub fn write_file_atomic(path: &Path, content: &[u8], private: bool) -> ExtResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_dir(parent, private)?;
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(
        ".{file_name}.tmp-{}-{:016x}",
        std::process::id(),
        rand::random::<u64>()
    ));

    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path).map_err(|e| {
            AgentExtError::internal(format!(
                "failed to create temp file '{}': {e}",
                tmp_path.display()
            ))
        })?;
        use std::io::Write as _;
        file.write_all(content).map_err(|e| {
            let _ = std::fs::remove_file(&tmp_path);
            AgentExtError::internal(format!(
                "failed to write temp file '{}': {e}",
                tmp_path.display()
            ))
        })?;
        file.sync_all().map_err(|e| {
            let _ = std::fs::remove_file(&tmp_path);
            AgentExtError::internal(format!(
                "failed to sync temp file '{}': {e}",
                tmp_path.display()
            ))
        })?;
    }

    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }

    replace_file(&tmp_path, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        AgentExtError::internal(format!(
            "failed to replace '{}' atomically: {e}",
            path.display()
        ))
    })
}

/// Appends a single line to a JSONL file, creating parent directories and tightening permissions.
pub fn append_jsonl_line(path: &Path, line: &str, private: bool) -> ExtResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_dir(parent, private)?;
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).map_err(|e| {
        AgentExtError::internal(format!("failed to open '{}' for append: {e}", path.display()))
    })?;
    use std::io::Write as _;
    writeln!(file, "{line}").map_err(|e| {
        AgentExtError::internal(format!("failed to append line to '{}': {e}", path.display()))
    })?;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn replace_file(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp, dest)
    }
    #[cfg(windows)]
    {
        if !dest.exists() {
            return std::fs::rename(tmp, dest);
        }
        let parent = dest.parent().unwrap_or_else(|| Path::new("."));
        let backup = parent.join(format!(
            ".biliup-bak-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::rename(dest, &backup)?;
        if let Err(err) = std::fs::rename(tmp, dest) {
            let _ = std::fs::rename(&backup, dest);
            return Err(err);
        }
        let _ = std::fs::remove_file(backup);
        Ok(())
    }
}

/// Validates a safe single-segment identifier (plugin name, account name, workflow ID).
pub fn validate_safe_slug(name: &str, label: &str) -> ExtResult<()> {
    if name.is_empty() || name.len() > 64 {
        return Err(AgentExtError::invalid_argument(format!(
            "{label} must be between 1 and 64 characters, got '{name}'"
        )));
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_alphanumeric() {
        return Err(AgentExtError::invalid_argument(format!(
            "{label} must start with an ASCII letter or digit, got '{name}'"
        )));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(AgentExtError::invalid_argument(format!(
            "{label} may only contain ASCII letters, digits, '-' or '_', got '{name}'"
        )));
    }
    Ok(())
}

/// Validates a relative path strictly stays inside its base directory (no `..`, root, prefix, or NUL).
pub fn validate_safe_relative_path(raw: &str, label: &str) -> ExtResult<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(AgentExtError::invalid_argument(format!(
            "{label} path must be non-empty and contain no NUL bytes"
        )));
    }
    let candidate = Path::new(raw);
    if candidate.is_absolute() {
        return Err(AgentExtError::invalid_argument(format!(
            "{label} path must be relative, got '{raw}'"
        )));
    }
    let mut clean = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AgentExtError::invalid_argument(format!(
                    "{label} path contains disallowed traversal component: '{raw}'"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(AgentExtError::invalid_argument(format!(
            "{label} path resolves to empty path: '{raw}'"
        )));
    }
    Ok(clean)
}

/// Returns true if a key or environment variable name looks like a credential or secret.
pub fn is_sensitive_key(key: &str) -> bool {
    crate::agent::protocol::is_sensitive_key(key)
}

/// Recursively redacts sensitive fields from a JSON value using the unified agent protocol redactor.
pub fn redact_json(value: &Value) -> Value {
    crate::agent::protocol::redact_value(value.clone())
}

/// Redacts inline credentials, headers, and URL userinfo using the unified agent protocol redactor.
pub fn redact_inline_secrets(input: &str) -> String {
    crate::agent::protocol::redact_str(input)
}

/// Returns true if an IP address is loopback, private, link-local, unspecified, CGNAT, or multicast.
pub fn is_private_or_special_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_special_ipv4(v4),
        IpAddr::V6(v6) => is_private_or_special_ipv6(v6),
    }
}

fn is_private_or_special_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Shared address space / CGNAT 100.64.0.0/10
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
        // Reserved / benchmarking 198.18.0.0/15
        || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
        // Current network 0.0.0.0/8
        || octets[0] == 0
        // Reserved 240.0.0.0/4
        || octets[0] >= 240
}

fn is_private_or_special_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_private_or_special_ipv4(mapped);
    }
    let segs = ip.segments();
    // Deprecated IPv4-compatible IPv6 ::a.b.c.d
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && (segs[6] != 0 || segs[7] > 1) {
        let embedded = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        if is_private_or_special_ipv4(embedded) {
            return true;
        }
    }
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique local fc00::/7
        || (segs[0] & 0xfe00) == 0xfc00
        // Link-local fe80::/10
        || (segs[0] & 0xffc0) == 0xfe80
        // Site-local deprecated fec0::/10
        || (segs[0] & 0xffc0) == 0xfec0
        // Documentation 2001:db8::/32
        || (segs[0] == 0x2001 && segs[1] == 0x0db8)
        // NAT64 well-known prefix 64:ff9b::/96 & local-use 64:ff9b:1::/48
        || (segs[0] == 0x0064 && segs[1] == 0xff9b && (segs[2] == 0x0001 || segs[2..6] == [0, 0, 0, 0]))
        // 6to4 2002::/16 (can tunnel arbitrary private IPv4)
        || segs[0] == 0x2002
        // Teredo 2001::/32 (can tunnel arbitrary private IPv4)
        || (segs[0] == 0x2001 && segs[1] == 0x0000)
}

/// Validates an outbound HTTP(S) URL statically for SSRF protection.
pub fn validate_outbound_url_static(raw_url: &str, allow_private: bool) -> ExtResult<Url> {
    let url = Url::parse(raw_url).map_err(|e| {
        AgentExtError::invalid_argument(format!("invalid URL '{raw_url}': {e}"))
    })?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(AgentExtError::invalid_argument(format!(
                "unsupported URL scheme '{other}'; only http and https are permitted"
            )));
        }
    }
    let host = url.host_str().ok_or_else(|| {
        AgentExtError::invalid_argument(format!("URL '{raw_url}' is missing a host"))
    })?;
    if allow_private {
        return Ok(url);
    }

    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower == "metadata.google.internal"
    {
        return Err(AgentExtError::permission_denied(format!(
            "refusing private/local URL host '{host}' (SSRF protection)"
        ))
        .with_hint("Pass --allow-private-webhook (or explicit private override) if intentional."));
    }

    let trimmed_ip = lower.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = trimmed_ip.parse::<IpAddr>()
        && is_private_or_special_ip(ip)
    {
        return Err(AgentExtError::permission_denied(format!(
            "refusing private or special IP address '{ip}' (SSRF protection)"
        ))
        .with_hint("Pass --allow-private-webhook (or explicit private override) if intentional."));
    }

    Ok(url)
}

/// Validates an outbound HTTP(S) URL including DNS resolution checks and returns
/// `(validated_url, validated_socket_addrs)` so callers can pin the exact resolved IPs
/// via [`build_safe_http_client_for_url`] and prevent DNS-rebinding TOCTOU SSRF.
pub async fn validate_outbound_url(
    raw_url: &str,
    allow_private: bool,
) -> ExtResult<(Url, Vec<SocketAddr>)> {
    let url = validate_outbound_url_static(raw_url, allow_private)?;
    let host = url.host_str().unwrap_or_default();
    let port = url.port_or_known_default().unwrap_or(80);
    let trimmed_ip = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = trimmed_ip.parse::<IpAddr>() {
        if !allow_private && is_private_or_special_ip(ip) {
            return Err(AgentExtError::permission_denied(format!(
                "refusing private or special IP address '{ip}' (SSRF protection)"
            ))
            .with_hint(
                "Pass --allow-private-webhook (or explicit private override) if intentional.",
            ));
        }
        return Ok((url, vec![SocketAddr::new(ip, port)]));
    }
    if allow_private {
        return Ok((url, Vec::new()));
    }
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| AgentExtError::network(format!("failed to resolve host '{host}': {e}")))?
        .collect();
    if resolved.is_empty() {
        return Err(AgentExtError::network(format!(
            "host '{host}' resolved to no addresses"
        )));
    }
    for addr in &resolved {
        if is_private_or_special_ip(addr.ip()) {
            return Err(AgentExtError::permission_denied(format!(
                "host '{host}' resolved to private/special IP '{}' (SSRF protection)",
                addr.ip()
            ))
            .with_hint(
                "Pass --allow-private-webhook (or explicit private override) if intentional.",
            ));
        }
    }
    Ok((url, resolved))
}

/// Builds a `reqwest::Client` pinned to the pre-validated `resolved_addrs` (eliminating
/// DNS-rebinding TOCTOU) with automatic redirects disabled and a bounded timeout.
pub fn build_safe_http_client_for_url(
    url: &Url,
    resolved_addrs: &[SocketAddr],
    timeout: std::time::Duration,
) -> ExtResult<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("biliup/{}", env!("CARGO_PKG_VERSION")));
    if !resolved_addrs.is_empty()
        && let Some(host) = url.host_str()
    {
        let trimmed_ip = host.trim_start_matches('[').trim_end_matches(']');
        if trimmed_ip.parse::<IpAddr>().is_err() {
            builder = builder.resolve_to_addrs(host, resolved_addrs);
        }
    }
    builder.build().map_err(|e| {
        AgentExtError::internal(format!("failed to build HTTP client: {}", e.without_url()))
    })
}

/// Builds a `reqwest::Client` that disables automatic redirects (preventing redirect SSRF)
/// and sets a bounded timeout.
pub fn build_safe_http_client(timeout: std::time::Duration) -> ExtResult<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("biliup/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| {
            AgentExtError::internal(format!("failed to build HTTP client: {}", e.without_url()))
        })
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
