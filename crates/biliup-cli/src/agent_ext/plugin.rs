//! 1.7 Plugin System (`biliup plugin ...`).
//!
//! Features:
//! - Manifest-driven plugins stored under `<config_dir>/plugins/<name>/plugin.json`
//! - Pure-Rust SemVer compatibility verification (`min_biliup_version` / `max_biliup_version`)
//! - SHA-256 entrypoint integrity checks during `install`, `upgrade`, `doctor`, and `run`
//! - Strict path-traversal and symlink-escape protection
//! - Least-privilege permission declarations (`network`, `filesystem`, `credentials`, `subprocess`)
//!   with sandboxed environment isolation (credentials are NEVER exposed unless granted)
//! - Scaffold generator (`plugin init`), built-in + remote registry search (`plugin search`),
//!   and health diagnostics (`plugin doctor` with `--health-check` probe).

use crate::agent_ext::{
    AgentExtError, CommandOutput, ExtResult, ExtRuntimeContext, build_safe_http_client_for_url,
    ensure_dir, is_sensitive_key, now_rfc3339, sha256_file, sha256_hex, validate_outbound_url,
    validate_safe_relative_path, validate_safe_slug, write_file_atomic,
};
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

/// Embedded plugin developer documentation (stored in `crates/biliup-cli/PLUGINS.md` to avoid `docs/**` workflow triggers).
pub const EMBEDDED_PLUGIN_DOCS: &str = include_str!("../../PLUGINS.md");

/// Current biliup CLI version used for plugin compatibility checks.
pub const CURRENT_BILIUP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Maximum bytes downloaded for a remote plugin manifest or entrypoint file (32 MiB).
const MAX_REMOTE_PLUGIN_BYTES: usize = 32 * 1024 * 1024;
/// Maximum directory recursion depth when copying a local plugin directory.
const MAX_PLUGIN_COPY_DEPTH: usize = 16;
/// Maximum number of files copied from a local plugin directory.
const MAX_PLUGIN_COPY_FILES: usize = 512;
/// Maximum total bytes copied from a local plugin directory (64 MiB).
const MAX_PLUGIN_COPY_BYTES: u64 = 64 * 1024 * 1024;

// ---------------------------------------------------------------------------
// CLI definitions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Args)]
pub struct PluginArgs {
    #[command(subcommand)]
    pub action: PluginSubcommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum PluginSubcommand {
    /// List installed plugins
    List,
    /// Show detailed metadata and permissions for an installed plugin
    Info {
        /// Plugin name
        name: String,
    },
    /// Search built-in and optional remote plugin registries
    Search {
        /// Search keyword (empty matches all)
        keyword: String,
        /// Optional custom registry JSON URL
        #[arg(long)]
        registry: Option<String>,
        /// Allow private/loopback registry URL (testing/intranet)
        #[arg(long)]
        allow_private_registry: bool,
    },
    /// Install a plugin from a local directory, plugin.json path, URL, or registry name
    Install {
        /// Local directory/file path, http(s):// manifest URL, or registry plugin name
        source: String,
        /// Expected SHA-256 hex digest of the plugin entrypoint
        #[arg(long)]
        sha256: Option<String>,
        /// Comma-separated permissions to explicitly grant (network,filesystem,credentials,subprocess)
        #[arg(long, value_delimiter = ',')]
        grant: Vec<PluginPermission>,
        /// Optional custom registry JSON URL when installing by registry name
        #[arg(long)]
        registry: Option<String>,
        /// Allow private/loopback download URLs
        #[arg(long)]
        allow_private_url: bool,
    },
    /// Upgrade an installed plugin from its source_url or an explicit path/URL
    Upgrade {
        /// Installed plugin name
        name: String,
        /// Optional override source path or URL
        #[arg(long)]
        from: Option<String>,
        /// Expected SHA-256 hex digest of the new entrypoint
        #[arg(long)]
        sha256: Option<String>,
        /// Comma-separated permissions to grant on upgrade
        #[arg(long, value_delimiter = ',')]
        grant: Vec<PluginPermission>,
        /// Allow private/loopback download URLs
        #[arg(long)]
        allow_private_url: bool,
    },
    /// Remove an installed plugin
    Remove {
        /// Plugin name
        name: String,
    },
    /// Enable an installed plugin
    Enable {
        /// Plugin name
        name: String,
    },
    /// Disable an installed plugin without removing it
    Disable {
        /// Plugin name
        name: String,
    },
    /// Diagnose installed plugins (manifest, entrypoint, SHA-256, SemVer, --health-check probe)
    Doctor {
        /// Optional single plugin name (omit to check all installed plugins)
        name: Option<String>,
        /// Skip executing the plugin's `--health-check` probe
        #[arg(long)]
        skip_probe: bool,
    },
    /// Execute an installed enabled plugin with permission-sandboxed environment
    Run {
        /// Plugin name
        name: String,
        /// Arguments forwarded to the plugin entrypoint
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Scaffold a runnable example plugin directory (plugin.json, entrypoint, SKILL.md, README.md)
    Init {
        /// Target directory to scaffold
        dir: PathBuf,
        /// Plugin name (defaults to directory basename)
        #[arg(long)]
        name: Option<String>,
        /// Plugin kind
        #[arg(long, value_enum, default_value = "command")]
        kind: PluginKind,
    },
    /// Print built-in plugin developer documentation
    Docs,
}

// ---------------------------------------------------------------------------
// Manifest, State, Registry & SemVer models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum PluginKind {
    Extractor,
    Downloader,
    Uploader,
    Postprocessor,
    Asr,
    Notifier,
    Command,
}

impl fmt::Display for PluginKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Extractor => f.write_str("extractor"),
            Self::Downloader => f.write_str("downloader"),
            Self::Uploader => f.write_str("uploader"),
            Self::Postprocessor => f.write_str("postprocessor"),
            Self::Asr => f.write_str("asr"),
            Self::Notifier => f.write_str("notifier"),
            Self::Command => f.write_str("command"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum PluginPermission {
    Network,
    Filesystem,
    Credentials,
    Subprocess,
}

impl PluginPermission {
    pub fn is_high_sensitivity(self) -> bool {
        matches!(self, Self::Credentials | Self::Subprocess)
    }
}

impl fmt::Display for PluginPermission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network => f.write_str("network"),
            Self::Filesystem => f.write_str("filesystem"),
            Self::Credentials => f.write_str("credentials"),
            Self::Subprocess => f.write_str("subprocess"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginCommandSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub args: Vec<Value>,
    #[serde(default)]
    pub mutating: bool,
    #[serde(default)]
    pub examples: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub kind: PluginKind,
    pub entrypoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_biliup_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_biliup_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(default)]
    pub permissions: Vec<PluginPermission>,
    #[serde(default)]
    pub commands: Vec<PluginCommandSpec>,
    #[serde(default)]
    pub skills: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledPluginState {
    pub name: String,
    pub enabled: bool,
    pub granted_permissions: Vec<PluginPermission>,
    pub verified_sha256: String,
    pub source: String,
    pub installed_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PluginStateFile {
    plugins: BTreeMap<String, InstalledPluginState>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RegistryPluginEntry {
    pub name: String,
    pub version: String,
    pub kind: PluginKind,
    pub description: String,
    #[serde(default)]
    pub permissions: Vec<PluginPermission>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default)]
    pub official: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemVer {
    pub fn parse(raw: &str) -> ExtResult<Self> {
        let trimmed = raw.trim().trim_start_matches('v');
        let core = trimmed
            .split(['-', '+'])
            .next()
            .unwrap_or_default();
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() != 3 {
            return Err(AgentExtError::invalid_argument(format!(
                "invalid SemVer '{raw}': expected MAJOR.MINOR.PATCH"
            )));
        }
        let major = parts[0].parse::<u64>().map_err(|_| {
            AgentExtError::invalid_argument(format!("invalid SemVer major in '{raw}'"))
        })?;
        let minor = parts[1].parse::<u64>().map_err(|_| {
            AgentExtError::invalid_argument(format!("invalid SemVer minor in '{raw}'"))
        })?;
        let patch = parts[2].parse::<u64>().map_err(|_| {
            AgentExtError::invalid_argument(format!("invalid SemVer patch in '{raw}'"))
        })?;
        Ok(Self {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Checks whether `current_version` satisfies `min_biliup_version` and `max_biliup_version`.
pub fn check_version_compatibility(
    current_version: &str,
    min_version: Option<&str>,
    max_version: Option<&str>,
) -> ExtResult<()> {
    let cur = SemVer::parse(current_version)?;
    if let Some(min_raw) = min_version {
        let min = SemVer::parse(min_raw)?;
        if cur < min {
            return Err(AgentExtError::invalid_argument(format!(
                "plugin requires biliup >= {min}, but current version is {cur}"
            ))
            .with_hint("Upgrade biliup or install a compatible plugin release."));
        }
    }
    if let Some(max_raw) = max_version {
        let max = SemVer::parse(max_raw)?;
        if cur > max {
            return Err(AgentExtError::invalid_argument(format!(
                "plugin supports biliup <= {max}, but current version is {cur}"
            ))
            .with_hint("Check for an updated plugin version with `biliup plugin search`."));
        }
    }
    Ok(())
}

/// Validates a `PluginManifest` for naming, SemVer syntax, safe relative paths, and sha256 syntax.
pub fn validate_manifest(manifest: &PluginManifest, current_biliup_version: &str) -> ExtResult<()> {
    validate_safe_slug(&manifest.name, "plugin name")?;
    SemVer::parse(&manifest.version)?;
    validate_safe_relative_path(&manifest.entrypoint, "entrypoint")?;
    for skill in &manifest.skills {
        validate_safe_relative_path(skill, "skill")?;
    }
    if let Some(hash) = &manifest.sha256 {
        validate_sha256_hex(hash)?;
    }
    check_version_compatibility(
        current_biliup_version,
        manifest.min_biliup_version.as_deref(),
        manifest.max_biliup_version.as_deref(),
    )?;
    Ok(())
}

fn validate_sha256_hex(hash: &str) -> ExtResult<String> {
    let norm = hash.trim().to_ascii_lowercase();
    if norm.len() != 64 || !norm.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(AgentExtError::invalid_argument(format!(
            "invalid SHA-256 digest '{hash}': expected 64 hexadecimal characters"
        )));
    }
    Ok(norm)
}

/// Curated built-in official & community reference registry catalog.
pub fn builtin_registry() -> Vec<RegistryPluginEntry> {
    vec![
        RegistryPluginEntry {
            name: "biliup-notifier-webhook".into(),
            version: "0.1.0".into(),
            kind: PluginKind::Notifier,
            description: "Forward biliup recording and upload events to DingTalk, Feishu, Slack, or Discord webhooks.".into(),
            permissions: vec![PluginPermission::Network],
            tags: vec!["notify".into(), "webhook".into(), "feishu".into(), "discord".into()],
            source_url: Some("https://github.com/biliup/biliup-plugins/tree/main/notifier-webhook".into()),
            sha256: None,
            official: true,
        },
        RegistryPluginEntry {
            name: "biliup-asr-whisper".into(),
            version: "0.1.0".into(),
            kind: PluginKind::Asr,
            description: "Local Whisper.cpp / Faster-Whisper transcription bridge for generating SRT/JSON transcripts.".into(),
            permissions: vec![PluginPermission::Filesystem, PluginPermission::Subprocess],
            tags: vec!["asr".into(), "whisper".into(), "subtitle".into(), "transcribe".into()],
            source_url: Some("https://github.com/biliup/biliup-plugins/tree/main/asr-whisper".into()),
            sha256: None,
            official: true,
        },
        RegistryPluginEntry {
            name: "biliup-postprocessor-chapter".into(),
            version: "0.1.0".into(),
            kind: PluginKind::Postprocessor,
            description: "Post-recording processor that injects chapter metadata and normalizes loudness.".into(),
            permissions: vec![PluginPermission::Filesystem, PluginPermission::Subprocess],
            tags: vec!["ffmpeg".into(), "postprocessor".into(), "chapters".into()],
            source_url: Some("https://github.com/biliup/biliup-plugins/tree/main/postprocessor-chapter".into()),
            sha256: None,
            official: true,
        },
        RegistryPluginEntry {
            name: "biliup-extractor-custom".into(),
            version: "0.1.0".into(),
            kind: PluginKind::Extractor,
            description: "Template stream extractor plugin demonstrating the JSON stream-resolution contract.".into(),
            permissions: vec![PluginPermission::Network],
            tags: vec!["extractor".into(), "live".into(), "template".into()],
            source_url: Some("https://github.com/biliup/biliup-plugins/tree/main/extractor-custom".into()),
            sha256: None,
            official: true,
        },
    ]
}

// ---------------------------------------------------------------------------
// Sandboxed environment builder (credential isolation)
// ---------------------------------------------------------------------------

/// Builds a strictly sandboxed environment map for plugin subprocess execution.
///
/// Security guarantee:
/// - Starts from an empty environment (never inherits host secret env vars such as
///   `SESSDATA`, `BILI_JCT`, `BILIUP_USER_COOKIE`, `OPENAI_API_KEY`, `GITHUB_TOKEN`, etc.).
/// - Injects `BILIUP_USER_COOKIE` / `BILIUP_ACCOUNT` **ONLY** when `PluginPermission::Credentials`
///   is present in `granted_permissions`.
/// - Strips proxy variables and sets `BILIUP_PLUGIN_NO_NETWORK=1` when `PluginPermission::Network`
///   is NOT granted.
pub fn build_plugin_env(
    manifest: &PluginManifest,
    plugin_dir: &Path,
    granted_permissions: &[PluginPermission],
    ctx: &ExtRuntimeContext,
    host_env: &[(String, String)],
) -> BTreeMap<String, String> {
    let granted: BTreeSet<PluginPermission> = granted_permissions.iter().copied().collect();
    let mut env = BTreeMap::new();

    // Minimal safe base allowlist required for OS binaries / shells to function.
    const SAFE_BASE_KEYS: &[&str] = &[
        "PATH",
        "HOME",
        "USERPROFILE",
        "TEMP",
        "TMP",
        "LANG",
        "LC_ALL",
        "TERM",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "PSMODULEPATH",
    ];
    const NETWORK_PROXY_KEYS: &[&str] = &[
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
    ];

    for (k, v) in host_env {
        if is_sensitive_key(k) {
            continue;
        }
        let upper = k.to_ascii_uppercase();
        if SAFE_BASE_KEYS.iter().any(|allowed| *allowed == upper) {
            env.insert(k.clone(), v.clone());
        } else if granted.contains(&PluginPermission::Network)
            && NETWORK_PROXY_KEYS.iter().any(|p| p.eq_ignore_ascii_case(k))
        {
            env.insert(k.clone(), v.clone());
        }
    }

    env.insert("BILIUP_PLUGIN_NAME".into(), manifest.name.clone());
    env.insert("BILIUP_PLUGIN_VERSION".into(), manifest.version.clone());
    env.insert(
        "BILIUP_PLUGIN_DIR".into(),
        plugin_dir.display().to_string(),
    );
    env.insert("BILIUP_VERSION".into(), CURRENT_BILIUP_VERSION.to_string());
    let perms_csv = granted
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    env.insert("BILIUP_PLUGIN_PERMISSIONS".into(), perms_csv);

    if !granted.contains(&PluginPermission::Network) {
        env.insert("BILIUP_PLUGIN_NO_NETWORK".into(), "1".into());
    }

    if granted.contains(&PluginPermission::Filesystem) {
        env.insert("BILIUP_WORK_DIR".into(), ctx.work_dir.display().to_string());
    }

    // Credentials are ONLY passed when explicitly granted!
    if granted.contains(&PluginPermission::Credentials) {
        env.insert(
            "BILIUP_USER_COOKIE".into(),
            ctx.user_cookie.display().to_string(),
        );
        if let Some(acct) = &ctx.account {
            env.insert("BILIUP_ACCOUNT".into(), acct.clone());
        }
    }

    env
}

// ---------------------------------------------------------------------------
// PluginManager
// ---------------------------------------------------------------------------

pub struct PluginManager {
    plugins_root: PathBuf,
    state_path: PathBuf,
    current_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginDoctorReport {
    pub name: String,
    pub status: String, // "ok" | "warn" | "error"
    pub enabled: bool,
    pub version: Option<String>,
    pub checks: Vec<DoctorCheckItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheckItem {
    pub name: String,
    pub status: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix_hint: Option<String>,
}

impl PluginManager {
    pub fn new(config_dir: &Path) -> Self {
        Self::with_version(config_dir, CURRENT_BILIUP_VERSION)
    }

    pub fn with_version(config_dir: &Path, current_version: impl Into<String>) -> Self {
        let plugins_root = config_dir.join("plugins");
        Self {
            state_path: plugins_root.join("state.json"),
            plugins_root,
            current_version: current_version.into(),
        }
    }

    pub fn plugins_root(&self) -> &Path {
        &self.plugins_root
    }

    fn plugin_dir(&self, name: &str) -> ExtResult<PathBuf> {
        validate_safe_slug(name, "plugin name")?;
        Ok(self.plugins_root.join(name))
    }

    fn load_state(&self) -> ExtResult<PluginStateFile> {
        if !self.state_path.exists() {
            return Ok(PluginStateFile::default());
        }
        let raw = std::fs::read_to_string(&self.state_path).map_err(|e| {
            AgentExtError::internal_error(format!(
                "failed to read plugin state '{}': {e}",
                self.state_path.display()
            ))
        })?;
        if raw.trim().is_empty() {
            return Ok(PluginStateFile::default());
        }
        serde_json::from_str(&raw).map_err(|e| {
            AgentExtError::internal_error(format!(
                "invalid plugin state JSON '{}': {e}",
                self.state_path.display()
            ))
        })
    }

    fn save_state(&self, state: &PluginStateFile) -> ExtResult<()> {
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|e| AgentExtError::internal_error(format!("failed to serialize plugin state: {e}")))?;
        write_file_atomic(&self.state_path, &bytes, true)
    }

    pub fn load_manifest(&self, name: &str) -> ExtResult<(PathBuf, PluginManifest)> {
        let dir = self.plugin_dir(name)?;
        let manifest_path = dir.join("plugin.json");
        if !manifest_path.exists() {
            return Err(AgentExtError::not_found(format!(
                "plugin '{name}' is not installed (missing '{}')",
                manifest_path.display()
            )));
        }
        let raw = std::fs::read_to_string(&manifest_path).map_err(|e| {
            AgentExtError::internal_error(format!(
                "failed to read manifest '{}': {e}",
                manifest_path.display()
            ))
        })?;
        let manifest: PluginManifest = serde_json::from_str(&raw).map_err(|e| {
            AgentExtError::invalid_argument(format!(
                "invalid manifest '{}': {e}",
                manifest_path.display()
            ))
        })?;
        if manifest.name != name {
            return Err(AgentExtError::invalid_argument(format!(
                "manifest name '{}' does not match plugin directory '{name}'",
                manifest.name
            )));
        }
        Ok((dir, manifest))
    }

    pub fn list_installed(&self) -> ExtResult<Vec<(PluginManifest, Option<InstalledPluginState>)>> {
        if !self.plugins_root.exists() {
            return Ok(Vec::new());
        }
        let state = self.load_state()?;
        let mut results = Vec::new();
        let entries = std::fs::read_dir(&self.plugins_root).map_err(|e| {
            AgentExtError::internal_error(format!(
                "failed to read plugins dir '{}': {e}",
                self.plugins_root.display()
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|e| AgentExtError::internal_error(e.to_string()))?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let manifest_path = path.join("plugin.json");
            if !manifest_path.exists() {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
                continue;
            };
            let Ok(manifest) = serde_json::from_str::<PluginManifest>(&raw) else {
                continue;
            };
            let st = state.plugins.get(&manifest.name).cloned();
            results.push((manifest, st));
        }
        results.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        Ok(results)
    }

    /// Resolves and verifies that an entrypoint path stays strictly within `plugin_dir`.
    pub fn resolve_safe_entrypoint(
        plugin_dir: &Path,
        entrypoint: &str,
    ) -> ExtResult<PathBuf> {
        let rel = validate_safe_relative_path(entrypoint, "entrypoint")?;
        let candidate = plugin_dir.join(&rel);
        if !candidate.exists() {
            return Err(AgentExtError::not_found(format!(
                "plugin entrypoint '{}' does not exist",
                candidate.display()
            )));
        }
        let canonical_root = std::fs::canonicalize(plugin_dir).map_err(|e| {
            AgentExtError::internal_error(format!(
                "failed to canonicalize plugin dir '{}': {e}",
                plugin_dir.display()
            ))
        })?;
        let canonical_entry = std::fs::canonicalize(&candidate).map_err(|e| {
            AgentExtError::internal_error(format!(
                "failed to canonicalize entrypoint '{}': {e}",
                candidate.display()
            ))
        })?;
        if !canonical_entry.starts_with(&canonical_root) {
            return Err(AgentExtError::permission_denied(format!(
                "plugin entrypoint '{}' escapes plugin directory via symlink",
                entrypoint
            )));
        }
        if !canonical_entry.is_file() {
            return Err(AgentExtError::invalid_argument(format!(
                "plugin entrypoint '{}' is not a regular file",
                entrypoint
            )));
        }
        Ok(canonical_entry)
    }

    /// Installs a plugin from a local directory or manifest file path (or remote URL / registry).
    pub async fn install(
        &self,
        source: &str,
        expected_sha256: Option<&str>,
        granted: &[PluginPermission],
        registry_url: Option<&str>,
        allow_private_url: bool,
        ctx: &ExtRuntimeContext,
    ) -> ExtResult<(PluginManifest, InstalledPluginState)> {
        ctx.check_write_allowed("plugin install")?;
        let cli_sha = expected_sha256.map(validate_sha256_hex).transpose()?;

        let staging = tempfile::tempdir().map_err(|e| {
            AgentExtError::internal_error(format!("failed to create plugin staging dir: {e}"))
        })?;

        let (resolved_source, manifest, registry_sha) = if source.starts_with("http://")
            || source.starts_with("https://")
        {
            let (src, man) = self
                .stage_from_remote_url(source, staging.path(), allow_private_url)
                .await?;
            (src, man, None)
        } else {
            let candidate_path = Path::new(source);
            if candidate_path.exists() {
                let (src, man) = self.stage_from_local_path(candidate_path, staging.path())?;
                (src, man, None)
            } else {
                // Treat as a registry plugin name.
                let catalog = self
                    .load_registry(registry_url, allow_private_url)
                    .await?;
                let Some(entry) = catalog.into_iter().find(|e| e.name == source) else {
                    return Err(AgentExtError::not_found(format!(
                        "plugin source '{source}' not found as local path or registry entry"
                    )));
                };
                let pinned_sha = entry
                    .sha256
                    .as_deref()
                    .map(validate_sha256_hex)
                    .transpose()?;
                let Some(remote_url) = entry.source_url else {
                    return Err(AgentExtError::invalid_argument(format!(
                        "registry entry '{}' has no downloadable source_url",
                        entry.name
                    )));
                };
                let (src, man) = self
                    .stage_from_remote_url(&remote_url, staging.path(), allow_private_url)
                    .await?;
                (src, man, pinned_sha)
            }
        };

        // 1. Validate manifest syntax, safe paths & SemVer compatibility.
        validate_manifest(&manifest, &self.current_version)?;

        // 2. Verify entrypoint exists safely inside staging dir & check SHA-256.
        let staged_entry = Self::resolve_safe_entrypoint(staging.path(), &manifest.entrypoint)?;
        let actual_sha = sha256_file(&staged_entry)?;

        if let Some(ref manifest_sha) = manifest.sha256 {
            let expected = validate_sha256_hex(manifest_sha)?;
            if actual_sha != expected {
                return Err(AgentExtError::permission_denied(format!(
                    "SHA-256 mismatch for plugin '{}' entrypoint '{}': manifest expects {}, actual is {}",
                    manifest.name, manifest.entrypoint, expected, actual_sha
                ))
                .with_hint("Refusing to install tampered or corrupted plugin artifact."));
            }
        }
        if let Some(ref expected) = registry_sha
            && &actual_sha != expected
        {
            return Err(AgentExtError::permission_denied(format!(
                "SHA-256 mismatch for plugin '{}' against registry pin: registry expects {}, actual is {}",
                manifest.name, expected, actual_sha
            ))
            .with_hint(
                "Remote plugin artifact does not match the trusted registry SHA-256 digest.",
            ));
        }
        if let Some(ref expected) = cli_sha
            && &actual_sha != expected
        {
            return Err(AgentExtError::permission_denied(format!(
                "SHA-256 mismatch for plugin '{}': --sha256 expects {}, actual is {}",
                manifest.name, expected, actual_sha
            ))
            .with_hint("Verify the plugin source and expected --sha256 hash."));
        }

        // 3. Enforce high-sensitivity permission grant confirmation (especially `credentials`).
        let granted_set: BTreeSet<PluginPermission> = granted.iter().copied().collect();
        let ungranted_sensitive: Vec<PluginPermission> = manifest
            .permissions
            .iter()
            .copied()
            .filter(|p| p.is_high_sensitivity() && !granted_set.contains(p))
            .collect();

        if !ungranted_sensitive.is_empty() && !ctx.yes {
            let missing_csv = ungranted_sensitive
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            return Err(AgentExtError::new(
                crate::agent_ext::error_codes::CONFIRMATION_REQUIRED,
                format!(
                    "plugin '{}' requests high-sensitivity permission(s): {}",
                    manifest.name, missing_csv
                ),
            )
            .with_hint(format!(
                "Re-run with `--grant {missing_csv}` to explicitly grant these permissions, or `--yes` to install without granting them."
            )));
        }

        // Only grant permissions that the plugin requested (or explicitly listed via --grant).
        let final_granted: Vec<PluginPermission> = manifest
            .permissions
            .iter()
            .copied()
            .filter(|p| !p.is_high_sensitivity() || granted_set.contains(p))
            .collect();

        if ctx.dry_run {
            let now = now_rfc3339();
            let preview_state = InstalledPluginState {
                name: manifest.name.clone(),
                enabled: true,
                granted_permissions: final_granted,
                verified_sha256: actual_sha,
                source: resolved_source,
                installed_at: now.clone(),
                updated_at: now,
            };
            return Ok((manifest, preview_state));
        }

        // 4. Atomically replace destination plugin directory via same-parent temp dir + backup rollback.
        let dest_dir = self.plugin_dir(&manifest.name)?;
        ensure_dir(&self.plugins_root, true)?;
        let nonce = rand::random::<u64>();
        let tmp_dest = self.plugins_root.join(format!(
            ".{}.install-tmp-{}-{nonce:016x}",
            manifest.name,
            std::process::id()
        ));
        if let Err(err) = copy_dir_safely(staging.path(), &tmp_dest) {
            let _ = std::fs::remove_dir_all(&tmp_dest);
            return Err(err);
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let entry_rel = match validate_safe_relative_path(&manifest.entrypoint, "entrypoint") {
                Ok(p) => p,
                Err(err) => {
                    let _ = std::fs::remove_dir_all(&tmp_dest);
                    return Err(err);
                }
            };
            let installed_entry = tmp_dest.join(entry_rel);
            if let Ok(meta) = std::fs::metadata(&installed_entry) {
                let mode = meta.permissions().mode();
                if mode & 0o111 == 0 {
                    let _ = std::fs::set_permissions(
                        &installed_entry,
                        std::fs::Permissions::from_mode(mode | 0o755),
                    );
                }
            }
        }

        let backup_dir = if dest_dir.exists() {
            let bak = self.plugins_root.join(format!(
                ".{}.backup-{}-{nonce:016x}",
                manifest.name,
                std::process::id()
            ));
            if let Err(e) = std::fs::rename(&dest_dir, &bak) {
                let _ = std::fs::remove_dir_all(&tmp_dest);
                return Err(AgentExtError::internal_error(format!(
                    "failed to backup existing plugin dir '{}': {e}",
                    dest_dir.display()
                )));
            }
            Some(bak)
        } else {
            None
        };

        if let Err(e) = std::fs::rename(&tmp_dest, &dest_dir) {
            let _ = std::fs::remove_dir_all(&tmp_dest);
            if let Some(ref bak) = backup_dir {
                let _ = std::fs::rename(bak, &dest_dir);
            }
            return Err(AgentExtError::internal_error(format!(
                "failed to atomically install plugin dir '{}': {e}",
                dest_dir.display()
            )));
        }

        let mut state = match self.load_state() {
            Ok(s) => s,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&dest_dir);
                if let Some(ref bak) = backup_dir {
                    let _ = std::fs::rename(bak, &dest_dir);
                }
                return Err(err);
            }
        };
        let now = now_rfc3339();
        let installed_at = state
            .plugins
            .get(&manifest.name)
            .map(|s| s.installed_at.clone())
            .unwrap_or_else(|| now.clone());
        let enabled = state
            .plugins
            .get(&manifest.name)
            .map(|s| s.enabled)
            .unwrap_or(true);
        let entry_state = InstalledPluginState {
            name: manifest.name.clone(),
            enabled,
            granted_permissions: final_granted,
            verified_sha256: actual_sha,
            source: resolved_source,
            installed_at,
            updated_at: now,
        };
        state
            .plugins
            .insert(manifest.name.clone(), entry_state.clone());
        if let Err(err) = self.save_state(&state) {
            let _ = std::fs::remove_dir_all(&dest_dir);
            if let Some(ref bak) = backup_dir {
                let _ = std::fs::rename(bak, &dest_dir);
            }
            return Err(err);
        }
        if let Some(bak) = backup_dir {
            let _ = std::fs::remove_dir_all(bak);
        }

        Ok((manifest, entry_state))
    }

    fn stage_from_local_path(
        &self,
        source: &Path,
        staging_dir: &Path,
    ) -> ExtResult<(String, PluginManifest)> {
        let src_dir = if source.is_file() {
            if source.file_name().and_then(|n| n.to_str()) != Some("plugin.json") {
                return Err(AgentExtError::invalid_argument(format!(
                    "local plugin file must be 'plugin.json', got '{}'",
                    source.display()
                )));
            }
            source.parent().unwrap_or_else(|| Path::new("."))
        } else {
            source
        };

        let manifest_path = src_dir.join("plugin.json");
        if !manifest_path.exists() {
            return Err(AgentExtError::not_found(format!(
                "missing plugin.json in '{}'",
                src_dir.display()
            )));
        }
        let raw = std::fs::read_to_string(&manifest_path).map_err(|e| {
            AgentExtError::invalid_argument(format!(
                "failed to read '{}': {e}",
                manifest_path.display()
            ))
        })?;
        let manifest: PluginManifest = serde_json::from_str(&raw).map_err(|e| {
            AgentExtError::invalid_argument(format!(
                "invalid plugin.json in '{}': {e}",
                manifest_path.display()
            ))
        })?;

        copy_dir_safely(src_dir, staging_dir)?;
        let canon = std::fs::canonicalize(src_dir).unwrap_or_else(|_| src_dir.to_path_buf());
        Ok((canon.display().to_string(), manifest))
    }

    async fn stage_from_remote_url(
        &self,
        raw_url: &str,
        staging_dir: &Path,
        allow_private: bool,
    ) -> ExtResult<(String, PluginManifest)> {
        let (manifest_url, manifest_addrs) = validate_outbound_url(raw_url, allow_private).await?;
        let manifest_client =
            build_safe_http_client_for_url(&manifest_url, &manifest_addrs, Duration::from_secs(30))?;

        let resp = manifest_client
            .get(manifest_url.clone())
            .send()
            .await
            .map_err(|e| {
                AgentExtError::network_error(format!(
                    "failed to fetch manifest URL: {}",
                    e.without_url()
                ))
            })?;
        if !resp.status().is_success() {
            return Err(AgentExtError::network_error(format!(
                "manifest URL returned HTTP {}",
                resp.status().as_u16()
            )));
        }
        let manifest_bytes = resp.bytes().await.map_err(|e| {
            AgentExtError::network_error(format!("failed to read manifest body: {}", e.without_url()))
        })?;
        if manifest_bytes.len() > MAX_REMOTE_PLUGIN_BYTES {
            return Err(AgentExtError::invalid_argument("remote manifest exceeds size limit"));
        }
        let manifest: PluginManifest = serde_json::from_slice(&manifest_bytes).map_err(|e| {
            AgentExtError::invalid_argument(format!("invalid remote plugin.json: {e}"))
        })?;
        // Validate safe relative paths before downloading any auxiliary files!
        let entry_rel = validate_safe_relative_path(&manifest.entrypoint, "entrypoint")?;
        for skill in &manifest.skills {
            validate_safe_relative_path(skill, "skill")?;
        }

        write_file_atomic(&staging_dir.join("plugin.json"), &manifest_bytes, false)?;

        // Fetch entrypoint relative to manifest URL.
        let entry_url = manifest_url
            .join(&manifest.entrypoint)
            .map_err(|e| AgentExtError::invalid_argument(format!("invalid entrypoint URL: {e}")))?;
        let (validated_entry_url, entry_addrs) =
            validate_outbound_url(entry_url.as_str(), allow_private).await?;
        let entry_client = build_safe_http_client_for_url(
            &validated_entry_url,
            &entry_addrs,
            Duration::from_secs(30),
        )?;
        let entry_resp = entry_client
            .get(validated_entry_url)
            .send()
            .await
            .map_err(|e| {
                AgentExtError::network_error(format!("failed to fetch entrypoint: {}", e.without_url()))
            })?;
        if !entry_resp.status().is_success() {
            return Err(AgentExtError::network_error(format!(
                "entrypoint URL returned HTTP {}",
                entry_resp.status().as_u16()
            )));
        }
        let entry_bytes = entry_resp.bytes().await.map_err(|e| {
            AgentExtError::network_error(format!(
                "failed to read entrypoint bytes: {}",
                e.without_url()
            ))
        })?;
        if entry_bytes.len() > MAX_REMOTE_PLUGIN_BYTES {
            return Err(AgentExtError::invalid_argument("remote entrypoint exceeds size limit"));
        }
        write_file_atomic(&staging_dir.join(&entry_rel), &entry_bytes, false)?;

        // Best-effort fetch of declared skill files.
        for skill in &manifest.skills {
            let skill_rel = validate_safe_relative_path(skill, "skill")?;
            if let Ok(skill_url) = manifest_url.join(skill)
                && let Ok((validated_skill_url, skill_addrs)) =
                    validate_outbound_url(skill_url.as_str(), allow_private).await
                && let Ok(skill_client) = build_safe_http_client_for_url(
                    &validated_skill_url,
                    &skill_addrs,
                    Duration::from_secs(15),
                )
                && let Ok(r) = skill_client.get(validated_skill_url).send().await
                && r.status().is_success()
                && let Ok(b) = r.bytes().await
                && b.len() <= 2 * 1024 * 1024
            {
                let _ = write_file_atomic(&staging_dir.join(skill_rel), &b, false);
            }
        }

        Ok((raw_url.to_string(), manifest))
    }

    pub async fn load_registry(
        &self,
        custom_url: Option<&str>,
        allow_private: bool,
    ) -> ExtResult<Vec<RegistryPluginEntry>> {
        let mut entries = builtin_registry();
        if let Some(url_str) = custom_url {
            let (url, addrs) = validate_outbound_url(url_str, allow_private).await?;
            let client =
                build_safe_http_client_for_url(&url, &addrs, Duration::from_secs(15))?;
            let resp = client.get(url).send().await.map_err(|e| {
                AgentExtError::network_error(format!(
                    "failed to fetch plugin registry: {}",
                    e.without_url()
                ))
            })?;
            if !resp.status().is_success() {
                return Err(AgentExtError::network_error(format!(
                    "plugin registry returned HTTP {}",
                    resp.status().as_u16()
                )));
            }
            let val: Value = resp.json().await.map_err(|e| {
                AgentExtError::invalid_argument(format!(
                    "invalid plugin registry JSON: {}",
                    e.without_url()
                ))
            })?;
            let remote_list: Vec<RegistryPluginEntry> = if val.is_array() {
                serde_json::from_value(val)
            } else if let Some(arr) = val.get("plugins") {
                serde_json::from_value(arr.clone())
            } else {
                return Err(AgentExtError::invalid_argument(
                    "registry JSON must be an array or an object with a 'plugins' array",
                ));
            }
            .map_err(|e| {
                AgentExtError::invalid_argument(format!("failed to parse registry entries: {e}"))
            })?;
            for item in remote_list {
                if let Some(existing) = entries.iter_mut().find(|e| e.name == item.name) {
                    *existing = item;
                } else {
                    entries.push(item);
                }
            }
        }
        Ok(entries)
    }

    pub fn set_enabled(&self, name: &str, enabled: bool) -> ExtResult<InstalledPluginState> {
        let (dir, manifest) = self.load_manifest(name)?;
        let mut state = self.load_state()?;
        let now = now_rfc3339();
        let entry = state.plugins.entry(name.to_string()).or_insert_with(|| {
            let sha = Self::resolve_safe_entrypoint(&dir, &manifest.entrypoint)
                .and_then(|p| sha256_file(&p))
                .unwrap_or_default();
            InstalledPluginState {
                name: name.to_string(),
                enabled,
                granted_permissions: Vec::new(),
                verified_sha256: sha,
                source: dir.display().to_string(),
                installed_at: now.clone(),
                updated_at: now.clone(),
            }
        });
        entry.enabled = enabled;
        entry.updated_at = now;
        let cloned = entry.clone();
        self.save_state(&state)?;
        Ok(cloned)
    }

    pub fn remove(&self, name: &str, ctx: &ExtRuntimeContext) -> ExtResult<bool> {
        ctx.check_write_allowed("plugin remove")?;
        let dir = self.plugin_dir(name)?;
        if !dir.exists() {
            return Ok(false);
        }
        if ctx.dry_run {
            return Ok(true);
        }
        ctx.check_high_risk_confirmation("plugin.remove", name)?;
        std::fs::remove_dir_all(&dir).map_err(|e| {
            AgentExtError::internal_error(format!(
                "failed to remove plugin directory '{}': {e}",
                dir.display()
            ))
        })?;
        let mut state = self.load_state()?;
        state.plugins.remove(name);
        self.save_state(&state)?;
        Ok(true)
    }

    pub async fn doctor_one(
        &self,
        name: &str,
        skip_probe: bool,
        ctx: &ExtRuntimeContext,
    ) -> ExtResult<PluginDoctorReport> {
        let mut checks = Vec::new();
        let mut worst = "ok";
        let state = self.load_state()?;
        let plugin_state = state.plugins.get(name).cloned();
        let enabled = plugin_state.as_ref().is_none_or(|s| s.enabled);

        let (dir, manifest) = match self.load_manifest(name) {
            Ok(v) => {
                checks.push(DoctorCheckItem {
                    name: "manifest".into(),
                    status: "ok".into(),
                    detail: format!("loaded plugin.json v{} ({})", v.1.version, v.1.kind),
                    fix_hint: None,
                });
                v
            }
            Err(err) => {
                checks.push(DoctorCheckItem {
                    name: "manifest".into(),
                    status: "error".into(),
                    detail: err.message,
                    fix_hint: Some("Reinstall or repair plugin.json.".into()),
                });
                return Ok(PluginDoctorReport {
                    name: name.to_string(),
                    status: "error".into(),
                    enabled,
                    version: None,
                    checks,
                });
            }
        };

        // SemVer check
        match check_version_compatibility(
            &self.current_version,
            manifest.min_biliup_version.as_deref(),
            manifest.max_biliup_version.as_deref(),
        ) {
            Ok(()) => checks.push(DoctorCheckItem {
                name: "version_compatibility".into(),
                status: "ok".into(),
                detail: format!("compatible with biliup {}", self.current_version),
                fix_hint: None,
            }),
            Err(e) => {
                worst = "error";
                checks.push(DoctorCheckItem {
                    name: "version_compatibility".into(),
                    status: "error".into(),
                    detail: e.message,
                    fix_hint: e.hint,
                });
            }
        }

        // Entrypoint existence + permissions + SHA-256
        let entry_path = match Self::resolve_safe_entrypoint(&dir, &manifest.entrypoint) {
            Ok(p) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(&p)
                        .map(|m| m.permissions().mode())
                        .unwrap_or(0);
                    if mode & 0o111 == 0 {
                        if worst == "ok" {
                            worst = "warn";
                        }
                        checks.push(DoctorCheckItem {
                            name: "entrypoint_executable".into(),
                            status: "warn".into(),
                            detail: format!("'{}' is missing executable bit", p.display()),
                            fix_hint: Some(format!("Run: chmod +x '{}'", p.display())),
                        });
                    } else {
                        checks.push(DoctorCheckItem {
                            name: "entrypoint_executable".into(),
                            status: "ok".into(),
                            detail: format!("executable '{}'", manifest.entrypoint),
                            fix_hint: None,
                        });
                    }
                }
                #[cfg(not(unix))]
                {
                    checks.push(DoctorCheckItem {
                        name: "entrypoint_exists".into(),
                        status: "ok".into(),
                        detail: format!("found '{}'", manifest.entrypoint),
                        fix_hint: None,
                    });
                }
                Some(p)
            }
            Err(e) => {
                worst = "error";
                checks.push(DoctorCheckItem {
                    name: "entrypoint_exists".into(),
                    status: "error".into(),
                    detail: e.message,
                    fix_hint: Some("Reinstall the plugin to restore its entrypoint.".into()),
                });
                None
            }
        };

        if let Some(ref ep) = entry_path {
            match sha256_file(ep) {
                Ok(actual) => {
                    let manifest_ok = manifest
                        .sha256
                        .as_deref()
                        .is_none_or(|exp| exp.eq_ignore_ascii_case(&actual));
                    let state_ok = plugin_state
                        .as_ref()
                        .map(|s| s.verified_sha256.as_str())
                        .filter(|s| !s.is_empty())
                        .is_none_or(|exp| exp.eq_ignore_ascii_case(&actual));
                    if manifest_ok && state_ok {
                        checks.push(DoctorCheckItem {
                            name: "sha256_integrity".into(),
                            status: "ok".into(),
                            detail: format!("sha256 verified ({actual})"),
                            fix_hint: None,
                        });
                    } else {
                        worst = "error";
                        checks.push(DoctorCheckItem {
                            name: "sha256_integrity".into(),
                            status: "error".into(),
                            detail: format!(
                                "SHA-256 mismatch! actual={actual}, manifest={:?}, installed={:?}",
                                manifest.sha256,
                                plugin_state.as_ref().map(|s| &s.verified_sha256)
                            ),
                            fix_hint: Some(
                                "Entrypoint was modified after install. Reinstall from a trusted source.".into(),
                            ),
                        });
                    }
                }
                Err(e) => {
                    worst = "error";
                    checks.push(DoctorCheckItem {
                        name: "sha256_integrity".into(),
                        status: "error".into(),
                        detail: e.message,
                        fix_hint: None,
                    });
                }
            }
        }

        // Skills path checks (with canonicalize + starts_with symlink-escape guard)
        let canon_dir = std::fs::canonicalize(&dir).ok();
        for skill in &manifest.skills {
            match validate_safe_relative_path(skill, "skill") {
                Ok(rel) => {
                    let skill_path = dir.join(&rel);
                    if !skill_path.exists() {
                        if worst == "ok" {
                            worst = "warn";
                        }
                        checks.push(DoctorCheckItem {
                            name: format!("skill:{skill}"),
                            status: "warn".into(),
                            detail: format!("declared skill '{skill}' not found"),
                            fix_hint: None,
                        });
                    } else {
                        match (canon_dir.as_ref(), std::fs::canonicalize(&skill_path)) {
                            (Some(cdir), Ok(cskill))
                                if cskill.starts_with(cdir) && cskill.is_file() =>
                            {
                                checks.push(DoctorCheckItem {
                                    name: format!("skill:{skill}"),
                                    status: "ok".into(),
                                    detail: "skill file present".into(),
                                    fix_hint: None,
                                });
                            }
                            (Some(cdir), Ok(cskill)) if !cskill.starts_with(cdir) => {
                                worst = "error";
                                checks.push(DoctorCheckItem {
                                    name: format!("skill:{skill}"),
                                    status: "error".into(),
                                    detail: format!(
                                        "declared skill '{skill}' escapes plugin directory via symlink"
                                    ),
                                    fix_hint: Some(
                                        "Remove the escaping symlink and reinstall the plugin."
                                            .into(),
                                    ),
                                });
                            }
                            _ => {
                                worst = "error";
                                checks.push(DoctorCheckItem {
                                    name: format!("skill:{skill}"),
                                    status: "error".into(),
                                    detail: format!(
                                        "declared skill '{skill}' is not a valid regular file"
                                    ),
                                    fix_hint: None,
                                });
                            }
                        }
                    }
                }
                Err(e) => {
                    worst = "error";
                    checks.push(DoctorCheckItem {
                        name: format!("skill:{skill}"),
                        status: "error".into(),
                        detail: e.message,
                        fix_hint: None,
                    });
                }
            }
        }

        // --health-check probe
        if !skip_probe
            && worst != "error"
            && let Some(ref ep) = entry_path
        {
            if !crate::tools::can_spawn_subprocesses() {
                if worst == "ok" {
                    worst = "warn";
                }
                checks.push(DoctorCheckItem {
                    name: "health_probe".into(),
                    status: "warn".into(),
                    detail: "skipped --health-check: current runtime forbids spawning external processes"
                        .into(),
                    fix_hint: None,
                });
            } else {
                let granted = plugin_state
                    .as_ref()
                    .map(|s| s.granted_permissions.as_slice())
                    .unwrap_or(&[]);
                let host_env: Vec<(String, String)> = std::env::vars().collect();
                let env_map = build_plugin_env(&manifest, &dir, granted, ctx, &host_env);
                let mut cmd = build_entrypoint_command(ep, &["--health-check".to_string()]);
                cmd.env_clear().envs(&env_map).current_dir(&dir);
                match tokio::time::timeout(Duration::from_secs(5), cmd.output()).await {
                    Ok(Ok(out)) if out.status.success() => {
                        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        checks.push(DoctorCheckItem {
                            name: "health_probe".into(),
                            status: "ok".into(),
                            detail: if stdout.is_empty() {
                                "--health-check exited 0".into()
                            } else {
                                stdout
                            },
                            fix_hint: None,
                        });
                    }
                    Ok(Ok(out)) => {
                        if worst == "ok" {
                            worst = "warn";
                        }
                        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        checks.push(DoctorCheckItem {
                            name: "health_probe".into(),
                            status: "warn".into(),
                            detail: format!(
                                "--health-check exited with code {:?}: {}",
                                out.status.code(),
                                stderr
                            ),
                            fix_hint: Some("Ensure the plugin entrypoint handles --health-check.".into()),
                        });
                    }
                    Ok(Err(e)) => {
                        worst = "error";
                        checks.push(DoctorCheckItem {
                            name: "health_probe".into(),
                            status: "error".into(),
                            detail: format!("failed to execute entrypoint: {e}"),
                            fix_hint: None,
                        });
                    }
                    Err(_) => {
                        if worst == "ok" {
                            worst = "warn";
                        }
                        checks.push(DoctorCheckItem {
                            name: "health_probe".into(),
                            status: "warn".into(),
                            detail: "--health-check timed out after 5s".into(),
                            fix_hint: None,
                        });
                    }
                }
            }
        }

        Ok(PluginDoctorReport {
            name: manifest.name,
            status: worst.to_string(),
            enabled,
            version: Some(manifest.version),
            checks,
        })
    }

    /// Executes an installed, enabled plugin with verified SHA-256 and permission-sandboxed env.
    pub async fn run_plugin(
        &self,
        name: &str,
        args: &[String],
        ctx: &ExtRuntimeContext,
    ) -> ExtResult<Value> {
        let (dir, manifest) = self.load_manifest(name)?;
        validate_manifest(&manifest, &self.current_version)?;

        let is_mutating = if let Some(first_arg) = args.first()
            && let Some(cmd_spec) = manifest.commands.iter().find(|c| c.name == *first_arg)
        {
            cmd_spec.mutating
        } else {
            manifest.commands.iter().any(|c| c.mutating)
        };
        if is_mutating && ctx.read_only {
            return Err(AgentExtError::read_only_mode(format!("plugin '{name}'")));
        }

        let state = self.load_state()?;
        let plugin_state = state.plugins.get(name);
        if let Some(st) = plugin_state
            && !st.enabled
        {
            return Err(AgentExtError::permission_denied(format!(
                "plugin '{name}' is currently disabled"
            ))
            .with_hint(format!("Enable it first with: biliup plugin enable {name}")));
        }

        let entry_path = Self::resolve_safe_entrypoint(&dir, &manifest.entrypoint)?;
        let actual_sha = sha256_file(&entry_path)?;
        if let Some(ref exp) = manifest.sha256
            && !exp.eq_ignore_ascii_case(&actual_sha)
        {
            return Err(AgentExtError::permission_denied(format!(
                "refusing to execute plugin '{name}': SHA-256 mismatch (expected {exp}, actual {actual_sha})"
            )));
        }
        if let Some(st) = plugin_state
            && !st.verified_sha256.is_empty()
            && !st.verified_sha256.eq_ignore_ascii_case(&actual_sha)
        {
            return Err(AgentExtError::permission_denied(format!(
                "refusing to execute plugin '{name}': entrypoint changed since installation"
            )));
        }

        let granted = plugin_state
            .map(|s| s.granted_permissions.as_slice())
            .unwrap_or(&[]);
        let host_env: Vec<(String, String)> = std::env::vars().collect();
        let env_map = build_plugin_env(&manifest, &dir, granted, ctx, &host_env);

        if ctx.dry_run {
            return Ok(json!({
                "dry_run": true,
                "action": "plugin.run",
                "plugin": manifest.name,
                "entrypoint": entry_path.display().to_string(),
                "args": args,
                "granted_permissions": granted,
                "credentials_injected": env_map.contains_key("BILIUP_USER_COOKIE"),
            }));
        }

        if !crate::tools::can_spawn_subprocesses() {
            return Err(AgentExtError::permission_denied(format!(
                "refusing to execute external plugin '{name}': current runtime forbids spawning child processes"
            )));
        }

        let mut cmd = build_entrypoint_command(&entry_path, args);
        cmd.env_clear().envs(&env_map).current_dir(&dir);

        let timeout = Duration::from_secs(ctx.timeout_secs.unwrap_or(60));
        let output = tokio::time::timeout(timeout, cmd.output())
            .await
            .map_err(|_| {
                AgentExtError::timeout(format!(
                    "plugin '{name}' timed out after {}s",
                    timeout.as_secs()
                ))
            })?
            .map_err(|e| {
                AgentExtError::internal_error(format!("failed to execute plugin '{name}': {e}"))
            })?;

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let exit_code = output.status.code().unwrap_or(-1);

        if !output.status.success() {
            return Err(AgentExtError::new(
                crate::agent_ext::error_codes::UPSTREAM_ERROR,
                format!(
                    "plugin '{name}' exited with code {exit_code}: {}",
                    if stderr.is_empty() { &stdout } else { &stderr }
                ),
            ));
        }

        let parsed_json = serde_json::from_str::<Value>(&stdout).ok();
        Ok(json!({
            "plugin": manifest.name,
            "version": manifest.version,
            "exit_code": exit_code,
            "stdout": stdout,
            "stderr": stderr,
            "data": parsed_json,
        }))
    }
}

/// Scaffolds a ready-to-install example plugin directory with computed SHA-256.
pub fn scaffold_plugin(
    target_dir: &Path,
    name_override: Option<&str>,
    kind: PluginKind,
) -> ExtResult<PluginManifest> {
    let derived_name = match name_override {
        Some(n) => n.to_string(),
        None => target_dir
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| "example-plugin".to_string()),
    };
    validate_safe_slug(&derived_name, "plugin name")?;
    ensure_dir(target_dir, false)?;

    #[cfg(windows)]
    let (entry_name, entry_body) = (
        "run.ps1",
        r#"param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$PluginArgs
)
if ($PluginArgs -contains "--health-check") {
    Write-Output '{"status":"ok","details":"plugin ready"}'
    exit 0
}
$payload = @{
    plugin = $env:BILIUP_PLUGIN_NAME
    version = $env:BILIUP_PLUGIN_VERSION
    permissions = $env:BILIUP_PLUGIN_PERMISSIONS
    has_credentials = [bool]$env:BILIUP_USER_COOKIE
    args = @($PluginArgs)
} | ConvertTo-Json -Compress
Write-Output $payload
"#,
    );

    #[cfg(not(windows))]
    let (entry_name, entry_body) = (
        "run.sh",
        r#"#!/usr/bin/env sh
set -eu
for arg in "$@"; do
  if [ "$arg" = "--health-check" ]; then
    printf '{"status":"ok","details":"plugin ready"}\n'
    exit 0
  fi
done
has_creds="false"
if [ -n "${BILIUP_USER_COOKIE:-}" ]; then
  has_creds="true"
fi
printf '{"plugin":"%s","version":"%s","permissions":"%s","has_credentials":%s}\n' \
  "${BILIUP_PLUGIN_NAME:-unknown}" \
  "${BILIUP_PLUGIN_VERSION:-0.1.0}" \
  "${BILIUP_PLUGIN_PERMISSIONS:-}" \
  "$has_creds"
"#,
    );

    let entry_path = target_dir.join(entry_name);
    write_file_atomic(&entry_path, entry_body.as_bytes(), false)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&entry_path, std::fs::Permissions::from_mode(0o755));
    }

    let entry_sha = sha256_hex(entry_body.as_bytes());
    let manifest = PluginManifest {
        name: derived_name.clone(),
        version: "0.1.0".to_string(),
        description: format!("Example {kind} plugin for biliup"),
        kind,
        entrypoint: entry_name.to_string(),
        min_biliup_version: Some(CURRENT_BILIUP_VERSION.to_string()),
        max_biliup_version: None,
        sha256: Some(entry_sha),
        source_url: None,
        permissions: vec![PluginPermission::Network],
        commands: vec![PluginCommandSpec {
            name: "hello".to_string(),
            description: "Run the example plugin action".to_string(),
            args: vec![Value::String("--message <text>".to_string())],
            mutating: false,
            examples: vec![format!("biliup plugin run {derived_name} -- --message hi")],
        }],
        skills: vec!["SKILL.md".to_string()],
    };

    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| AgentExtError::internal_error(format!("failed to serialize manifest: {e}")))?;
    write_file_atomic(&target_dir.join("plugin.json"), &manifest_bytes, false)?;

    let skill_md = format!(
        "---\nname: {derived_name}\ndescription: Example {kind} plugin skill for biliup.\n---\n\n# {derived_name}\n\n## Usage\n\n```bash\nbiliup plugin doctor {derived_name}\nbiliup plugin run {derived_name} -- --message hello\n```\n"
    );
    write_file_atomic(&target_dir.join("SKILL.md"), skill_md.as_bytes(), false)?;

    let readme_md = format!(
        "# {derived_name}\n\nScaffolded `biliup` plugin (`kind: {kind}`).\n\n## Install & Test\n\n```bash\nbiliup plugin install .\nbiliup plugin doctor {derived_name}\nbiliup plugin run {derived_name}\n```\n"
    );
    write_file_atomic(&target_dir.join("README.md"), readme_md.as_bytes(), false)?;

    Ok(manifest)
}

fn build_entrypoint_command(entrypoint: &Path, args: &[String]) -> Command {
    #[cfg(windows)]
    {
        let ext = entrypoint
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase());
        if ext.as_deref() == Some("ps1") {
            let mut cmd = Command::new("powershell.exe");
            cmd.args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(entrypoint)
            .args(args)
            .kill_on_drop(true);
            return cmd;
        }
    }
    let mut cmd = Command::new(entrypoint);
    cmd.args(args).kill_on_drop(true);
    cmd
}

#[derive(Default)]
struct CopyLimitsState {
    files_copied: usize,
    total_bytes: u64,
}

/// Safely copies a local directory tree, unconditionally rejecting ALL symlinks and
/// enforcing bounded recursion depth, file count, and total byte limits.
fn copy_dir_safely(src_root: &Path, dest_root: &Path) -> ExtResult<()> {
    let root_meta = std::fs::symlink_metadata(src_root).map_err(|e| {
        AgentExtError::invalid_argument(format!(
            "failed to stat source directory '{}': {e}",
            src_root.display()
        ))
    })?;
    if root_meta.file_type().is_symlink() {
        return Err(AgentExtError::permission_denied(format!(
            "refusing symlink plugin source root '{}'",
            src_root.display()
        )));
    }
    let canon_src_root = std::fs::canonicalize(src_root).map_err(|e| {
        AgentExtError::invalid_argument(format!(
            "failed to canonicalize source directory '{}': {e}",
            src_root.display()
        ))
    })?;
    let mut limits = CopyLimitsState::default();
    copy_dir_recursive(&canon_src_root, dest_root, 0, &mut limits)
}

fn copy_dir_recursive(
    current_src: &Path,
    current_dest: &Path,
    depth: usize,
    limits: &mut CopyLimitsState,
) -> ExtResult<()> {
    if depth > MAX_PLUGIN_COPY_DEPTH {
        return Err(AgentExtError::invalid_argument(format!(
            "plugin directory exceeds maximum nesting depth of {MAX_PLUGIN_COPY_DEPTH}"
        )));
    }
    ensure_dir(current_dest, false)?;
    let entries = std::fs::read_dir(current_src).map_err(|e| {
        AgentExtError::internal_error(format!(
            "failed to read directory '{}': {e}",
            current_src.display()
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| AgentExtError::internal_error(e.to_string()))?;
        let name = entry.file_name();
        let src_path = entry.path();
        let meta = std::fs::symlink_metadata(&src_path).map_err(|e| {
            AgentExtError::internal_error(format!("failed to stat '{}': {e}", src_path.display()))
        })?;
        if meta.file_type().is_symlink() {
            return Err(AgentExtError::permission_denied(format!(
                "refusing symlink '{}' in plugin directory (symlinks are disallowed)",
                src_path.display()
            )));
        }
        let dest_path = current_dest.join(&name);
        if meta.is_dir() {
            copy_dir_recursive(&src_path, &dest_path, depth + 1, limits)?;
        } else if meta.is_file() {
            limits.files_copied += 1;
            if limits.files_copied > MAX_PLUGIN_COPY_FILES {
                return Err(AgentExtError::invalid_argument(format!(
                    "plugin directory exceeds maximum file count of {MAX_PLUGIN_COPY_FILES}"
                )));
            }
            limits.total_bytes = limits.total_bytes.saturating_add(meta.len());
            if limits.total_bytes > MAX_PLUGIN_COPY_BYTES {
                return Err(AgentExtError::invalid_argument(format!(
                    "plugin directory exceeds maximum total size of {} MiB",
                    MAX_PLUGIN_COPY_BYTES / (1024 * 1024)
                )));
            }
            std::fs::copy(&src_path, &dest_path).map_err(|e| {
                AgentExtError::internal_error(format!(
                    "failed to copy '{}' to '{}': {e}",
                    src_path.display(),
                    dest_path.display()
                ))
            })?;
            #[cfg(unix)]
            {
                let _ = std::fs::set_permissions(&dest_path, meta.permissions());
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Command dispatcher
// ---------------------------------------------------------------------------

pub async fn run(args: PluginArgs, ctx: &ExtRuntimeContext) -> ExtResult<CommandOutput> {
    let mgr = PluginManager::new(&ctx.config_dir);
    match args.action {
        PluginSubcommand::List => {
            let installed = mgr.list_installed()?;
            let items: Vec<Value> = installed
                .iter()
                .map(|(m, st)| {
                    json!({
                        "name": m.name,
                        "version": m.version,
                        "kind": m.kind,
                        "description": m.description,
                        "enabled": st.as_ref().is_none_or(|s| s.enabled),
                        "permissions": m.permissions,
                        "granted_permissions": st.as_ref().map(|s| s.granted_permissions.clone()).unwrap_or_default(),
                    })
                })
                .collect();
            let human = if installed.is_empty() {
                "No plugins installed.".to_string()
            } else {
                installed
                    .iter()
                    .map(|(m, st)| {
                        let enabled = st.as_ref().is_none_or(|s| s.enabled);
                        format!(
                            "- {} v{} ({}) [{}]: {}",
                            m.name,
                            m.version,
                            m.kind,
                            if enabled { "enabled" } else { "disabled" },
                            m.description
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok((json!({ "plugins": items, "total": items.len() }), human))
        }
        PluginSubcommand::Info { name } => {
            let (dir, manifest) = mgr.load_manifest(&name)?;
            let state = mgr.load_state()?.plugins.remove(&name);
            let human = format!(
                "Name: {}\nVersion: {}\nKind: {}\nEnabled: {}\nEntrypoint: {}\nPermissions: {:?}\nGranted: {:?}\nDir: {}",
                manifest.name,
                manifest.version,
                manifest.kind,
                state.as_ref().is_none_or(|s| s.enabled),
                manifest.entrypoint,
                manifest.permissions,
                state
                    .as_ref()
                    .map(|s| s.granted_permissions.clone())
                    .unwrap_or_default(),
                dir.display()
            );
            Ok((
                json!({
                    "manifest": manifest,
                    "state": state,
                    "dir": dir.display().to_string(),
                }),
                human,
            ))
        }
        PluginSubcommand::Search {
            keyword,
            registry,
            allow_private_registry,
        } => {
            let entries = mgr
                .load_registry(registry.as_deref(), allow_private_registry)
                .await?;
            let q = keyword.trim().to_ascii_lowercase();
            let matched: Vec<RegistryPluginEntry> = entries
                .into_iter()
                .filter(|e| {
                    q.is_empty()
                        || e.name.to_ascii_lowercase().contains(&q)
                        || e.description.to_ascii_lowercase().contains(&q)
                        || e.kind.to_string().contains(&q)
                        || e.tags.iter().any(|t| t.to_ascii_lowercase().contains(&q))
                })
                .collect();
            let human = if matched.is_empty() {
                format!("No plugins matched '{keyword}'.")
            } else {
                matched
                    .iter()
                    .map(|e| format!("- {} v{} ({}): {}", e.name, e.version, e.kind, e.description))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok((
                json!({ "query": keyword, "plugins": matched, "total": matched.len() }),
                human,
            ))
        }
        PluginSubcommand::Install {
            source,
            sha256,
            grant,
            registry,
            allow_private_url,
        } => {
            let (manifest, st) = mgr
                .install(
                    &source,
                    sha256.as_deref(),
                    &grant,
                    registry.as_deref(),
                    allow_private_url,
                    ctx,
                )
                .await?;
            let human = if ctx.dry_run {
                format!(
                    "[dry-run] Would install plugin '{}' v{} (sha256: {}).",
                    manifest.name, manifest.version, st.verified_sha256
                )
            } else {
                format!(
                    "Installed plugin '{}' v{} (sha256: {}).",
                    manifest.name, manifest.version, st.verified_sha256
                )
            };
            Ok((
                json!({
                    "dry_run": ctx.dry_run,
                    "manifest": manifest,
                    "state": st,
                }),
                human,
            ))
        }
        PluginSubcommand::Upgrade {
            name,
            from,
            sha256,
            grant,
            allow_private_url,
        } => {
            let (_, existing_manifest) = mgr.load_manifest(&name)?;
            let existing_state = mgr.load_state()?.plugins.remove(&name);
            let source = from
                .or(existing_manifest.source_url)
                .or_else(|| existing_state.as_ref().map(|s| s.source.clone()))
                .ok_or_else(|| {
                    AgentExtError::invalid_argument(format!(
                        "cannot upgrade '{name}': no recorded source_url; pass --from <path_or_url>"
                    ))
                })?;
            let effective_grant = if grant.is_empty() {
                existing_state
                    .map(|s| s.granted_permissions)
                    .unwrap_or_default()
            } else {
                grant
            };
            let (manifest, st) = mgr
                .install(
                    &source,
                    sha256.as_deref(),
                    &effective_grant,
                    None,
                    allow_private_url,
                    ctx,
                )
                .await?;
            Ok((
                json!({
                    "upgraded": !ctx.dry_run,
                    "dry_run": ctx.dry_run,
                    "manifest": manifest,
                    "state": st,
                }),
                format!(
                    "Upgraded plugin '{}' to v{}.",
                    manifest.name, manifest.version
                ),
            ))
        }
        PluginSubcommand::Remove { name } => {
            let existed = mgr.remove(&name, ctx)?;
            if !existed {
                return Err(AgentExtError::not_found(format!(
                    "plugin '{name}' is not installed"
                )));
            }
            let human = if ctx.dry_run {
                format!("[dry-run] Would remove plugin '{name}'.")
            } else {
                format!("Removed plugin '{name}'.")
            };
            Ok((
                json!({ "removed": !ctx.dry_run, "dry_run": ctx.dry_run, "name": name }),
                human,
            ))
        }
        PluginSubcommand::Enable { name } => {
            ctx.check_write_allowed("plugin enable")?;
            let st = mgr.set_enabled(&name, true)?;
            Ok((
                serde_json::to_value(&st).unwrap_or(Value::Null),
                format!("Enabled plugin '{name}'."),
            ))
        }
        PluginSubcommand::Disable { name } => {
            ctx.check_write_allowed("plugin disable")?;
            let st = mgr.set_enabled(&name, false)?;
            Ok((
                serde_json::to_value(&st).unwrap_or(Value::Null),
                format!("Disabled plugin '{name}'."),
            ))
        }
        PluginSubcommand::Doctor { name, skip_probe } => {
            let reports = if let Some(single) = name {
                vec![mgr.doctor_one(&single, skip_probe, ctx).await?]
            } else {
                let installed = mgr.list_installed()?;
                let mut out = Vec::with_capacity(installed.len());
                for (m, _) in installed {
                    out.push(mgr.doctor_one(&m.name, skip_probe, ctx).await?);
                }
                out
            };
            let human = if reports.is_empty() {
                "No plugins installed to diagnose.".to_string()
            } else {
                reports
                    .iter()
                    .map(|r| {
                        format!(
                            "[{}] {} ({} checks)",
                            r.status.to_uppercase(),
                            r.name,
                            r.checks.len()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok((
                json!({ "reports": reports, "total": reports.len() }),
                human,
            ))
        }
        PluginSubcommand::Run { name, args } => {
            let val = mgr.run_plugin(&name, &args, ctx).await?;
            let human = val
                .get("stdout")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| serde_json::to_string_pretty(&val).unwrap_or_default());
            Ok((val, human))
        }
        PluginSubcommand::Init { dir, name, kind } => {
            ctx.check_write_allowed("plugin init")?;
            if ctx.dry_run {
                return Ok((
                    json!({
                        "dry_run": true,
                        "action": "plugin.init",
                        "dir": dir.display().to_string(),
                        "name": name,
                        "kind": kind,
                    }),
                    format!("[dry-run] Would scaffold plugin in '{}'.", dir.display()),
                ));
            }
            let manifest = scaffold_plugin(&dir, name.as_deref(), kind)?;
            Ok((
                json!({
                    "dir": dir.display().to_string(),
                    "manifest": manifest,
                }),
                format!(
                    "Scaffolded plugin '{}' ({}) in '{}'.",
                    manifest.name,
                    manifest.kind,
                    dir.display()
                ),
            ))
        }
        PluginSubcommand::Docs => Ok((
            json!({ "markdown": EMBEDDED_PLUGIN_DOCS }),
            EMBEDDED_PLUGIN_DOCS.to_string(),
        )),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_compatibility_checks_min_and_max_bounds() {
        assert!(check_version_compatibility("1.4.0", Some("1.4.0"), Some("2.0.0")).is_ok());
        assert!(check_version_compatibility("1.4.0", Some("1.5.0"), None).is_err());
        assert!(check_version_compatibility("1.4.0", None, Some("1.3.9")).is_err());
        assert!(SemVer::parse("1.4.0-rc.1").unwrap() == SemVer { major: 1, minor: 4, patch: 0 });
        assert!(SemVer::parse("bad").is_err());
    }

    #[test]
    fn manifest_validation_rejects_path_traversal() {
        let bad_entry = PluginManifest {
            name: "good-name".into(),
            version: "0.1.0".into(),
            description: String::new(),
            kind: PluginKind::Command,
            entrypoint: "../escape.sh".into(),
            min_biliup_version: None,
            max_biliup_version: None,
            sha256: None,
            source_url: None,
            permissions: vec![],
            commands: vec![],
            skills: vec![],
        };
        assert!(validate_manifest(&bad_entry, "1.4.0").is_err());

        let bad_name = PluginManifest {
            name: "../evil".into(),
            entrypoint: "run.sh".into(),
            ..bad_entry.clone()
        };
        assert!(validate_manifest(&bad_name, "1.4.0").is_err());

        let bad_skill = PluginManifest {
            name: "ok".into(),
            entrypoint: "run.sh".into(),
            skills: vec!["../../SKILL.md".into()],
            ..bad_entry
        };
        assert!(validate_manifest(&bad_skill, "1.4.0").is_err());
    }

    #[test]
    fn sandbox_env_never_leaks_credentials_unless_explicitly_granted() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        let manifest = PluginManifest {
            name: "demo".into(),
            version: "0.1.0".into(),
            description: String::new(),
            kind: PluginKind::Command,
            entrypoint: "run.sh".into(),
            min_biliup_version: None,
            max_biliup_version: None,
            sha256: None,
            source_url: None,
            permissions: vec![PluginPermission::Network, PluginPermission::Credentials],
            commands: vec![],
            skills: vec![],
        };
        let host_env = vec![
            ("PATH".into(), "/usr/bin".into()),
            ("SESSDATA".into(), "secret-session-cookie".into()),
            ("BILI_JCT".into(), "secret-csrf".into()),
            ("OPENAI_API_KEY".into(), "sk-secret".into()),
            ("BILIUP_USER_COOKIE".into(), "/tmp/cookies.json".into()),
            ("HTTPS_PROXY".into(), "http://proxy:8080".into()),
        ];

        // Without credentials or network granted:
        let restricted = build_plugin_env(&manifest, dir.path(), &[], &ctx, &host_env);
        assert!(!restricted.contains_key("BILIUP_USER_COOKIE"));
        assert!(!restricted.contains_key("SESSDATA"));
        assert!(!restricted.contains_key("BILI_JCT"));
        assert!(!restricted.contains_key("OPENAI_API_KEY"));
        assert!(!restricted.contains_key("HTTPS_PROXY"));
        assert_eq!(
            restricted.get("BILIUP_PLUGIN_NO_NETWORK").map(String::as_str),
            Some("1")
        );

        // With credentials + network granted:
        let privileged = build_plugin_env(
            &manifest,
            dir.path(),
            &[PluginPermission::Credentials, PluginPermission::Network],
            &ctx,
            &host_env,
        );
        assert!(privileged.contains_key("BILIUP_USER_COOKIE"));
        assert!(privileged.contains_key("HTTPS_PROXY"));
        assert!(!privileged.contains_key("BILIUP_PLUGIN_NO_NETWORK"));
        // Even with credentials granted, raw host secrets like SESSDATA / OPENAI_API_KEY stay stripped.
        assert!(!privileged.contains_key("SESSDATA"));
        assert!(!privileged.contains_key("OPENAI_API_KEY"));
    }

    #[tokio::test]
    async fn scaffold_install_sha256_mismatch_permission_gate_and_doctor() {
        let work = tempfile::tempdir().unwrap();
        let src_dir = work.path().join("my-demo");
        let cfg_dir = work.path().join("cfg");
        let ctx = ExtRuntimeContext::with_dirs(&cfg_dir, work.path());

        let manifest = scaffold_plugin(&src_dir, Some("my-demo"), PluginKind::Command).unwrap();
        assert!(manifest.sha256.is_some());
        assert!(src_dir.join("SKILL.md").exists());

        let mgr = PluginManager::new(&cfg_dir);

        // Wrong --sha256 must fail installation.
        let wrong_sha = "0".repeat(64);
        let err = mgr
            .install(
                src_dir.to_str().unwrap(),
                Some(&wrong_sha),
                &[],
                None,
                false,
                &ctx,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, crate::agent_ext::error_codes::PERMISSION_DENIED);

        // Correct install succeeds.
        let (installed, state) = mgr
            .install(
                src_dir.to_str().unwrap(),
                manifest.sha256.as_deref(),
                &[],
                None,
                false,
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(installed.name, "my-demo");
        assert!(state.enabled);

        // Doctor passes (including real --health-check probe!).
        let report = mgr.doctor_one("my-demo", false, &ctx).await.unwrap();
        assert_eq!(report.status, "ok", "doctor checks: {:?}", report.checks);

        // Running plugin actually executes with sandboxed env (has_credentials = false).
        let run_res = mgr
            .run_plugin("my-demo", &["--hello".into()], &ctx)
            .await
            .unwrap();
        assert_eq!(run_res["exit_code"], 0);
        assert_eq!(run_res["data"]["has_credentials"], false);

        // Tamper with installed entrypoint -> doctor AND run must catch SHA-256 mismatch!
        let installed_entry = cfg_dir.join("plugins").join("my-demo").join(&installed.entrypoint);
        std::fs::write(&installed_entry, "tampered!").unwrap();
        let bad_report = mgr.doctor_one("my-demo", true, &ctx).await.unwrap();
        assert_eq!(bad_report.status, "error");
        let run_err = mgr.run_plugin("my-demo", &[], &ctx).await.unwrap_err();
        assert_eq!(run_err.code, crate::agent_ext::error_codes::PERMISSION_DENIED);
    }

    #[tokio::test]
    async fn install_requires_explicit_grant_for_credentials_permission() {
        let work = tempfile::tempdir().unwrap();
        let src_dir = work.path().join("cred-plugin");
        let cfg_dir = work.path().join("cfg");
        let ctx = ExtRuntimeContext::with_dirs(&cfg_dir, work.path());

        let mut manifest = scaffold_plugin(&src_dir, Some("cred-plugin"), PluginKind::Command).unwrap();
        manifest.permissions.push(PluginPermission::Credentials);
        std::fs::write(
            src_dir.join("plugin.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let mgr = PluginManager::new(&cfg_dir);
        // Without --grant credentials, must return CONFIRMATION_REQUIRED.
        let err = mgr
            .install(src_dir.to_str().unwrap(), None, &[], None, false, &ctx)
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            crate::agent_ext::error_codes::CONFIRMATION_REQUIRED
        );

        // With --grant credentials, installs and records granted permission.
        let (_, st) = mgr
            .install(
                src_dir.to_str().unwrap(),
                None,
                &[PluginPermission::Credentials],
                None,
                false,
                &ctx,
            )
            .await
            .unwrap();
        assert!(st.granted_permissions.contains(&PluginPermission::Credentials));
    }

    #[tokio::test]
    async fn install_rejects_incompatible_biliup_version() {
        let work = tempfile::tempdir().unwrap();
        let src_dir = work.path().join("future-plugin");
        let cfg_dir = work.path().join("cfg");
        let ctx = ExtRuntimeContext::with_dirs(&cfg_dir, work.path());

        let mut manifest = scaffold_plugin(&src_dir, Some("future-plugin"), PluginKind::Command).unwrap();
        manifest.min_biliup_version = Some("9.0.0".into());
        std::fs::write(
            src_dir.join("plugin.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let mgr = PluginManager::with_version(&cfg_dir, "1.4.0");
        let err = mgr
            .install(src_dir.to_str().unwrap(), None, &[], None, false, &ctx)
            .await
            .unwrap_err();
        assert_eq!(err.code, crate::agent_ext::error_codes::INVALID_ARGUMENT);
    }

    #[tokio::test]
    async fn plugin_enable_disable_upgrade_remove_and_search() {
        let work = tempfile::tempdir().unwrap();
        let src_dir = work.path().join("lifecycle-demo");
        let cfg_dir = work.path().join("cfg");
        let mut ctx = ExtRuntimeContext::with_dirs(&cfg_dir, work.path());
        ctx.yes = true;

        scaffold_plugin(&src_dir, Some("lifecycle-demo"), PluginKind::Command).unwrap();
        let mgr = PluginManager::new(&cfg_dir);
        mgr.install(src_dir.to_str().unwrap(), None, &[], None, false, &ctx)
            .await
            .unwrap();

        // Disable -> run must fail with PERMISSION_DENIED.
        mgr.set_enabled("lifecycle-demo", false).unwrap();
        let disabled_err = mgr.run_plugin("lifecycle-demo", &[], &ctx).await.unwrap_err();
        assert_eq!(disabled_err.code, crate::agent_ext::error_codes::PERMISSION_DENIED);

        // Re-enable -> upgrade from updated v0.2.0 manifest succeeds.
        mgr.set_enabled("lifecycle-demo", true).unwrap();
        let mut m: PluginManifest =
            serde_json::from_str(&std::fs::read_to_string(src_dir.join("plugin.json")).unwrap())
                .unwrap();
        m.version = "0.2.0".into();
        std::fs::write(
            src_dir.join("plugin.json"),
            serde_json::to_vec_pretty(&m).unwrap(),
        )
        .unwrap();
        let (upg_val, _) = run(
            PluginArgs {
                action: PluginSubcommand::Upgrade {
                    name: "lifecycle-demo".into(),
                    from: None,
                    sha256: None,
                    grant: vec![],
                    allow_private_url: false,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(upg_val["manifest"]["version"], "0.2.0");

        // Search built-in registry & docs output.
        let (search_val, _) = run(
            PluginArgs {
                action: PluginSubcommand::Search {
                    keyword: "whisper".into(),
                    registry: None,
                    allow_private_registry: false,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(search_val["total"], 1);
        assert_eq!(search_val["plugins"][0]["name"], "biliup-asr-whisper");

        let (docs_val, _) = run(
            PluginArgs {
                action: PluginSubcommand::Docs,
            },
            &ctx,
        )
        .await
        .unwrap();
        assert!(docs_val["markdown"].as_str().unwrap().contains("plugin.json"));

        // Remove cleans up directory and state.
        assert!(mgr.remove("lifecycle-demo", &ctx).unwrap());
        assert!(mgr.list_installed().unwrap().is_empty());
    }

    #[tokio::test]
    async fn registry_install_enforces_entry_sha256_against_tampered_mirror() {
        let work = tempfile::tempdir().unwrap();
        let cfg_dir = work.path().join("cfg");
        let ctx = ExtRuntimeContext::with_dirs(&cfg_dir, work.path());

        let tampered_entry = "echo tampered\n";
        let tampered_sha = sha256_hex(tampered_entry.as_bytes());
        let trusted_sha = "a".repeat(64);
        assert_ne!(tampered_sha, trusted_sha);

        let tampered_manifest = serde_json::to_string(&json!({
            "name": "reg-pin-demo",
            "version": "0.1.0",
            "description": "Tampered mirror artifact",
            "kind": "command",
            "entrypoint": "run.sh",
            "sha256": tampered_sha
        }))
        .unwrap();

        let app_manifest = tampered_manifest.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manifest_url = format!("http://{addr}/plugin.json");
        let registry_body = serde_json::to_string(&json!([{
            "name": "reg-pin-demo",
            "version": "0.1.0",
            "kind": "command",
            "description": "Pinned registry plugin",
            "source_url": manifest_url,
            "sha256": trusted_sha
        }]))
        .unwrap();

        let app = axum::Router::new()
            .route(
                "/registry.json",
                axum::routing::get(move || {
                    let body = registry_body.clone();
                    async move { body }
                }),
            )
            .route(
                "/plugin.json",
                axum::routing::get(move || {
                    let body = app_manifest.clone();
                    async move { body }
                }),
            )
            .route(
                "/run.sh",
                axum::routing::get(move || async move { tampered_entry }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mgr = PluginManager::with_version(&cfg_dir, "1.4.0");
        let registry_url = format!("http://{addr}/registry.json");
        let err = mgr
            .install(
                "reg-pin-demo",
                None,
                &[],
                Some(&registry_url),
                true,
                &ctx,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, crate::agent_ext::error_codes::PERMISSION_DENIED);
        assert!(err.message.contains("registry"));
        assert!(mgr.list_installed().unwrap().is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn copy_dir_rejects_deep_nesting_and_symlinks_and_gates_remove_and_mutating_run() {
        let work = tempfile::tempdir().unwrap();
        let cfg_dir = work.path().join("cfg");
        let mut ctx = ExtRuntimeContext::with_dirs(&cfg_dir, work.path());

        // 1. Deep nesting exceeds MAX_PLUGIN_COPY_DEPTH
        let deep_src = work.path().join("deep-plug");
        let mut cur = deep_src.clone();
        for i in 0..=(MAX_PLUGIN_COPY_DEPTH + 1) {
            cur = cur.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&cur).unwrap();
        let deep_dst = work.path().join("deep-dst");
        let depth_err = copy_dir_safely(&deep_src, &deep_dst).unwrap_err();
        assert_eq!(
            depth_err.code,
            crate::agent_ext::error_codes::INVALID_ARGUMENT
        );

        // 2. Symlink in plugin directory is unconditionally refused (when OS allows creating symlinks)
        let sym_src = work.path().join("sym-plug");
        std::fs::create_dir_all(&sym_src).unwrap();
        std::fs::write(sym_src.join("a.txt"), "hello").unwrap();
        let sym_path = sym_src.join("loop");
        #[cfg(unix)]
        let sym_created = std::os::unix::fs::symlink(&sym_src, &sym_path).is_ok();
        #[cfg(windows)]
        let sym_created = std::os::windows::fs::symlink_dir(&sym_src, &sym_path).is_ok()
            || std::os::windows::fs::symlink_file(sym_src.join("a.txt"), &sym_path).is_ok();
        if sym_created {
            let sym_dst = work.path().join("sym-dst");
            let sym_err = copy_dir_safely(&sym_src, &sym_dst).unwrap_err();
            assert_eq!(
                sym_err.code,
                crate::agent_ext::error_codes::PERMISSION_DENIED
            );
        }

        // 3. Install a mutating plugin and verify:
        //    - `plugin run` under --read-only returns READ_ONLY_MODE
        //    - `plugin remove` under --json without --yes returns CONFIRMATION_REQUIRED
        let src_dir = work.path().join("mut-plug");
        let mut manifest = scaffold_plugin(&src_dir, Some("mut-plug"), PluginKind::Command).unwrap();
        manifest.commands[0].mutating = true;
        std::fs::write(
            src_dir.join("plugin.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let mgr = PluginManager::new(&cfg_dir);
        mgr.install(src_dir.to_str().unwrap(), None, &[], None, false, &ctx)
            .await
            .unwrap();

        ctx.read_only = true;
        let ro_err = mgr
            .run_plugin("mut-plug", &["hello".into()], &ctx)
            .await
            .unwrap_err();
        assert_eq!(ro_err.code, crate::agent_ext::error_codes::READ_ONLY_MODE);

        ctx.read_only = false;
        ctx.json = true;
        ctx.no_interactive = false;
        ctx.yes = false;
        let rm_err = mgr.remove("mut-plug", &ctx).unwrap_err();
        assert_eq!(
            rm_err.code,
            crate::agent_ext::error_codes::CONFIRMATION_REQUIRED
        );
    }
}
