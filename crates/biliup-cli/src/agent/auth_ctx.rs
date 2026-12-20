//! Multi-account credential management (`biliup auth ...`) with full backward
//! compatibility for `cookies.json` and `-u/--user-cookie` (Issue #1963, Part 1.3).

use crate::agent::audit::AuditLogger;
use crate::agent::context::{
    GlobalAgentFlags, atomic_write_private_file, ensure_private_dir, validate_safe_name,
};
use crate::agent::error::{AgentError, AgentResult};
use crate::agent::protocol::{redact_credential_path, redact_str};
use crate::agent::safety::{WriteActionSpec, WriteGateOutcome, check_write_gate};
use biliup::uploader::credential::{
    self, Credential, LoginInfo, bilibili_from_cookies, save_login_info,
};
use chrono::{DateTime, Utc};
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Metadata registry file under `<config_home>`.
pub const ACCOUNTS_INDEX_FILENAME: &str = "accounts.json";

/// Subdirectory holding per-account credential files `<config_home>/accounts/<name>.json`.
pub const ACCOUNTS_SUBDIR: &str = "accounts";

/// Legacy default cookie filename compatible with existing `biliup` CLI invocations.
pub const DEFAULT_COOKIE_FILENAME: &str = "cookies.json";

/// Expiring-soon threshold: warn when estimated remaining lifetime is under 3 days.
const EXPIRING_SOON_SECS: i64 = 3 * 24 * 60 * 60;

/// Origin of a resolved credential file path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "name", rename_all = "snake_case")]
pub enum CookieSource {
    ExplicitFlag,
    NamedAccount(String),
    ActiveAccount(String),
    DefaultFile,
}

/// Resolved credential location along with provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCredential {
    pub path: PathBuf,
    pub source: CookieSource,
    pub account_name: Option<String>,
}

/// Non-sensitive account metadata stored in `<config_home>/accounts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountMeta {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

/// Persisted multi-account registry (`<config_home>/accounts.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountsIndex {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    #[serde(default)]
    pub accounts: BTreeMap<String, AccountMeta>,
}

/// Redacted summary of a managed account returned by `auth list` / `auth export-meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSummary {
    pub name: String,
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_iso: Option<String>,
    pub credential_file: String,
    pub cookie_names: Vec<String>,
    pub has_access_token: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// Offline inspection of a `LoginInfo` JSON file without exposing secret values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalCredentialInspection {
    pub exists: bool,
    pub valid_format: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    pub cookie_names: Vec<String>,
    pub has_sessdata: bool,
    pub has_bili_jct: bool,
    pub has_access_token: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions_warning: Option<String>,
}

/// Manages `<config_home>/accounts.json` and `<config_home>/accounts/<name>.json`.
#[derive(Debug, Clone)]
pub struct AccountStore {
    config_dir: PathBuf,
}

impl AccountStore {
    pub fn new(config_dir: impl AsRef<Path>) -> Self {
        Self {
            config_dir: config_dir.as_ref().to_path_buf(),
        }
    }

    pub fn index_path(&self) -> PathBuf {
        self.config_dir.join(ACCOUNTS_INDEX_FILENAME)
    }

    pub fn accounts_dir(&self) -> PathBuf {
        self.config_dir.join(ACCOUNTS_SUBDIR)
    }

    pub fn account_cookie_path(&self, name: &str) -> AgentResult<PathBuf> {
        validate_safe_name(name, "account")?;
        Ok(self.accounts_dir().join(format!("{name}.json")))
    }

    pub fn load_index(&self) -> AgentResult<AccountsIndex> {
        let path = self.index_path();
        if !path.exists() {
            return Ok(AccountsIndex::default());
        }
        let raw = std::fs::read_to_string(&path)?;
        if raw.trim().is_empty() {
            return Ok(AccountsIndex::default());
        }
        serde_json::from_str(&raw).map_err(AgentError::from)
    }

    pub fn save_index(&self, index: &AccountsIndex) -> AgentResult<()> {
        let mut bytes = serde_json::to_vec_pretty(index)?;
        bytes.push(b'\n');
        atomic_write_private_file(&self.index_path(), &bytes)
    }

    /// Saves a validated `LoginInfo` JSON file into `<config_home>/accounts/<name>.json`
    /// with atomic `0600` write and updates `accounts.json`.
    pub fn save_account_bytes(
        &self,
        name: &str,
        raw_json: &[u8],
        nickname: Option<String>,
        activate: bool,
    ) -> AgentResult<AccountMeta> {
        validate_safe_name(name, "account")?;
        let parsed: LoginInfo = serde_json::from_slice(raw_json).map_err(|e| {
            AgentError::invalid_argument(format!("Invalid Bilibili credential JSON: {e}"))
        })?;
        let raw_val: Value = serde_json::from_slice(raw_json)?;
        let expires_in = raw_val
            .get("token_info")
            .and_then(|t| t.get("expires_in"))
            .and_then(Value::as_i64);
        let now_unix = Utc::now().timestamp();
        let expires_at = expires_in
            .filter(|&secs| secs > 0)
            .map(|secs| now_unix.saturating_add(secs));

        ensure_private_dir(&self.accounts_dir())?;
        let cookie_path = self.account_cookie_path(name)?;
        let mut pretty = serde_json::to_vec_pretty(&parsed)?;
        pretty.push(b'\n');
        atomic_write_private_file(&cookie_path, &pretty)?;

        let mut index = self.load_index()?;
        let now_iso = Utc::now().to_rfc3339();
        let existing_created = index.accounts.get(name).map(|m| m.created_at.clone());
        let existing_nick = index.accounts.get(name).and_then(|m| m.nickname.clone());

        let uid = (parsed.token_info.mid != 0).then_some(parsed.token_info.mid);
        let meta = AccountMeta {
            name: name.to_string(),
            uid,
            nickname: nickname.or(existing_nick),
            platform: parsed.platform.clone(),
            expires_at,
            created_at: existing_created.unwrap_or_else(|| now_iso.clone()),
            updated_at: now_iso,
        };
        index.accounts.insert(name.to_string(), meta.clone());
        if activate || index.active.is_none() {
            index.active = Some(name.to_string());
        }
        self.save_index(&index)?;
        Ok(meta)
    }

    /// Imports an existing `cookies.json` file into the managed multi-account store.
    pub fn import_account(
        &self,
        source_file: &Path,
        name: &str,
        activate: bool,
    ) -> AgentResult<AccountMeta> {
        if !source_file.exists() {
            return Err(AgentError::not_found(format!(
                "Source credential file '{}' not found",
                redact_credential_path(source_file)
            )));
        }
        let raw = std::fs::read(source_file)?;
        self.save_account_bytes(name, &raw, None, activate)
    }

    /// Switches the default active account in `accounts.json`.
    pub fn switch_active(&self, name: &str) -> AgentResult<AccountMeta> {
        validate_safe_name(name, "account")?;
        let mut index = self.load_index()?;
        let cookie_path = self.account_cookie_path(name)?;
        let Some(meta) = index.accounts.get(name).cloned() else {
            return Err(AgentError::not_found(format!(
                "Account '{name}' is not registered"
            ))
            .with_hint("Run `biliup auth list` or `biliup auth import <file> --name <name>`."));
        };
        if !cookie_path.exists() {
            return Err(AgentError::not_found(format!(
                "Credential file for account '{name}' is missing ({})",
                redact_credential_path(&cookie_path)
            )));
        }
        index.active = Some(name.to_string());
        self.save_index(&index)?;
        Ok(meta)
    }

    /// Removes an account from `accounts.json` and deletes its credential file.
    pub fn remove_account(&self, name: &str) -> AgentResult<AccountMeta> {
        validate_safe_name(name, "account")?;
        let mut index = self.load_index()?;
        let removed = index.accounts.remove(name).ok_or_else(|| {
            AgentError::not_found(format!("Account '{name}' is not registered"))
        })?;
        let cookie_path = self.account_cookie_path(name)?;
        if cookie_path.exists() {
            std::fs::remove_file(&cookie_path)?;
        }
        if index.active.as_deref() == Some(name) {
            index.active = index.accounts.keys().next().cloned();
        }
        self.save_index(&index)?;
        Ok(removed)
    }

    /// Builds redacted summaries of all registered accounts.
    pub fn list_summaries(&self) -> AgentResult<Vec<AccountSummary>> {
        let index = self.load_index()?;
        let mut out = Vec::with_capacity(index.accounts.len());
        for (name, meta) in &index.accounts {
            let cookie_path = self.account_cookie_path(name)?;
            let inspection = inspect_login_info_file(&cookie_path);
            let active = index.active.as_deref() == Some(name.as_str());
            let expires_at = meta.expires_at.or(inspection.expires_at);
            let status = if !inspection.exists {
                "missing_file".to_string()
            } else if !inspection.valid_format {
                "invalid".to_string()
            } else {
                expiry_status(expires_at)
            };
            out.push(AccountSummary {
                name: name.clone(),
                active,
                uid: meta.uid.or(inspection.uid),
                nickname: meta.nickname.clone(),
                platform: meta.platform.clone().or(inspection.platform),
                status,
                expires_at,
                expires_at_iso: expires_at.and_then(format_unix_iso),
                credential_file: redact_credential_path(&cookie_path),
                cookie_names: inspection.cookie_names,
                has_access_token: inspection.has_access_token,
                created_at: meta.created_at.clone(),
                updated_at: meta.updated_at.clone(),
            });
        }
        Ok(out)
    }
}

/// Resolves the credential path with strict backward compatibility:
/// 1. If `explicit_user_cookie` is provided and is NOT the default `"cookies.json"`, use it.
/// 2. Else if `account_flag` (`--account <name>`) is given, use `<config_dir>/accounts/<name>.json`.
/// 3. Else if `accounts.json` has an active account whose file exists, use `<config_dir>/accounts/<active>.json`.
/// 4. Else fall back to `default_cookie_path` (typically `cookies.json`).
pub fn resolve_cookie_path(
    config_dir: &Path,
    explicit_user_cookie: Option<&Path>,
    account_flag: Option<&str>,
    default_cookie_path: &Path,
) -> AgentResult<ResolvedCredential> {
    if let Some(explicit) = explicit_user_cookie
        && explicit != Path::new(DEFAULT_COOKIE_FILENAME)
        && !explicit.as_os_str().is_empty()
    {
        return Ok(ResolvedCredential {
            path: crate::cli::expand_path(explicit.to_path_buf()),
            source: CookieSource::ExplicitFlag,
            account_name: None,
        });
    }

    let store = AccountStore::new(config_dir);

    if let Some(account_name) = account_flag.map(str::trim).filter(|s| !s.is_empty()) {
        let path = store.account_cookie_path(account_name)?;
        return Ok(ResolvedCredential {
            path,
            source: CookieSource::NamedAccount(account_name.to_string()),
            account_name: Some(account_name.to_string()),
        });
    }

    if let Ok(index) = store.load_index()
        && let Some(active) = index.active
        && let Ok(path) = store.account_cookie_path(&active)
        && path.exists()
    {
        return Ok(ResolvedCredential {
            path,
            source: CookieSource::ActiveAccount(active.clone()),
            account_name: Some(active),
        });
    }

    Ok(ResolvedCredential {
        path: crate::cli::expand_path(default_cookie_path.to_path_buf()),
        source: CookieSource::DefaultFile,
        account_name: None,
    })
}

/// Inspects a `LoginInfo` JSON file locally without exposing any sensitive cookie/token values.
pub fn inspect_login_info_file(path: &Path) -> LocalCredentialInspection {
    if !path.exists() {
        return LocalCredentialInspection {
            exists: false,
            valid_format: false,
            uid: None,
            platform: None,
            cookie_names: Vec::new(),
            has_sessdata: false,
            has_bili_jct: false,
            has_access_token: false,
            expires_in: None,
            expires_at: None,
            status: "missing".to_string(),
            permissions_warning: None,
        };
    }

    let permissions_warning = check_credential_permissions(path);
    let Ok(raw) = std::fs::read_to_string(path) else {
        return LocalCredentialInspection {
            exists: true,
            valid_format: false,
            uid: None,
            platform: None,
            cookie_names: Vec::new(),
            has_sessdata: false,
            has_bili_jct: false,
            has_access_token: false,
            expires_in: None,
            expires_at: None,
            status: "unreadable".to_string(),
            permissions_warning,
        };
    };

    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return LocalCredentialInspection {
            exists: true,
            valid_format: false,
            uid: None,
            platform: None,
            cookie_names: Vec::new(),
            has_sessdata: false,
            has_bili_jct: false,
            has_access_token: false,
            expires_in: None,
            expires_at: None,
            status: "invalid_json".to_string(),
            permissions_warning,
        };
    };

    let parsed_login = serde_json::from_value::<LoginInfo>(val.clone()).ok();
    let cookie_names: Vec<String> = val
        .get("cookie_info")
        .and_then(|ci| ci.get("cookies"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.get("name").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let has_sessdata = cookie_names.iter().any(|n| n.eq_ignore_ascii_case("SESSDATA"));
    let has_bili_jct = cookie_names.iter().any(|n| n.eq_ignore_ascii_case("bili_jct"));
    let has_access_token = parsed_login
        .as_ref()
        .is_some_and(|l| !l.token_info.access_token.trim().is_empty());

    let uid = parsed_login
        .as_ref()
        .map(|l| l.token_info.mid)
        .filter(|&m| m != 0)
        .or_else(|| {
            val.get("cookie_info")
                .and_then(|ci| ci.get("cookies"))
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter().find_map(|c| {
                        let name = c.get("name").and_then(Value::as_str)?;
                        if name.eq_ignore_ascii_case("DedeUserID") {
                            c.get("value").and_then(Value::as_str)?.parse::<u64>().ok()
                        } else {
                            None
                        }
                    })
                })
        });

    let expires_in = val
        .get("token_info")
        .and_then(|ti| ti.get("expires_in"))
        .and_then(Value::as_u64);

    let mtime_unix = std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64);

    let expires_at = match (mtime_unix, expires_in) {
        (Some(mt), Some(ei)) if ei > 0 => Some(mt.saturating_add(ei as i64)),
        _ => None,
    };

    let valid_format = parsed_login.is_some() && (has_sessdata || has_access_token);
    let status = if !valid_format {
        "incomplete".to_string()
    } else {
        expiry_status(expires_at)
    };

    LocalCredentialInspection {
        exists: true,
        valid_format,
        uid,
        platform: parsed_login.and_then(|l| l.platform),
        cookie_names,
        has_sessdata,
        has_bili_jct,
        has_access_token,
        expires_in,
        expires_at,
        status,
        permissions_warning,
    }
}

fn check_credential_permissions(path: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return Some(format!(
                    "Credential file permissions are {mode:04o}; recommend `chmod 0600`"
                ));
            }
        }
    }
    let _ = path;
    None
}

fn expiry_status(expires_at: Option<i64>) -> String {
    let Some(exp) = expires_at else {
        return "valid".to_string();
    };
    let now = Utc::now().timestamp();
    if exp <= now {
        "expired".to_string()
    } else if exp - now <= EXPIRING_SOON_SECS {
        "expiring_soon".to_string()
    } else {
        "valid".to_string()
    }
}

fn format_unix_iso(ts: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp(ts, 0).map(|dt| dt.to_rfc3339())
}

/// Login flow options for `biliup auth login`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthLoginMethod {
    Qrcode,
    Browser,
    Password,
    Sms,
    WebCookies,
    WebqrCookies,
}

/// CLI arguments for `biliup auth ...`.
#[derive(Debug, Clone, Args)]
pub struct AuthCmd {
    #[command(subcommand)]
    pub action: AuthSubcommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum AuthSubcommand {
    /// Inspect current authentication status (online via Bilibili `my_info` unless `--offline`)
    Status {
        /// Skip online API verification and inspect local credential file only
        #[arg(long)]
        offline: bool,
    },
    /// List all managed accounts with redacted metadata and expiration status
    List,
    /// Log in to Bilibili and store credentials under a named account or default cookie file
    Login {
        /// Save credentials as a managed account with this name (defaults to `--account` if set)
        #[arg(long)]
        name: Option<String>,
        /// Login method (interactive prompts require a TTY)
        #[arg(long, value_enum)]
        method: Option<AuthLoginMethod>,
        /// Set this account as the active default account after login
        #[arg(long)]
        activate: bool,
    },
    /// Switch the default active account
    Switch {
        /// Managed account name to activate
        name: String,
    },
    /// Refresh login tokens using `credential::renew_login_info_file`
    Refresh {
        /// Optional managed account name (defaults to `--account` or active credential)
        #[arg(long)]
        name: Option<String>,
    },
    /// Log out and remove stored credentials (supports `--dry-run` and requires `--yes` when non-interactive)
    Logout {
        /// Optional managed account name (defaults to `--account` or active credential)
        #[arg(long)]
        name: Option<String>,
    },
    /// Import an existing `cookies.json` file into the managed multi-account store
    Import {
        /// Path to an existing Bilibili credential JSON file
        source: PathBuf,
        /// Name for the imported account
        #[arg(long)]
        name: String,
        /// Activate the imported account immediately
        #[arg(long)]
        activate: bool,
    },
    /// Export non-sensitive account metadata (UID, nickname, cookie names, expiry — never raw secrets)
    ExportMeta {
        /// Optional account name (omit to export all managed accounts)
        #[arg(long)]
        name: Option<String>,
    },
}

/// Executes `biliup auth ...` and returns structured `(json_data, human_text)`.
pub async fn run_auth_cmd(
    cmd: &AuthCmd,
    flags: &GlobalAgentFlags,
    config_dir: &Path,
    explicit_user_cookie: Option<&Path>,
    default_cookie_path: &Path,
    proxy: Option<&str>,
) -> AgentResult<(Value, String)> {
    let store = AccountStore::new(config_dir);
    let audit = AuditLogger::new(config_dir);
    let ctx_label = flags.context.as_deref().unwrap_or("local");

    match &cmd.action {
        AuthSubcommand::Status { offline } => {
            let resolved = resolve_cookie_path(
                config_dir,
                explicit_user_cookie,
                flags.account.as_deref(),
                default_cookie_path,
            )?;
            let inspection = inspect_login_info_file(&resolved.path);
            let index = store.load_index().unwrap_or_default();
            let stored_meta = resolved
                .account_name
                .as_deref()
                .and_then(|n| index.accounts.get(n));

            let mut nickname = stored_meta.and_then(|m| m.nickname.clone());
            let mut uid = inspection.uid.or_else(|| stored_meta.and_then(|m| m.uid));
            let mut level: Option<u64> = None;
            let mut online_verified = false;
            let mut logged_in = inspection.exists && inspection.valid_format && inspection.status != "expired";
            let mut status = inspection.status.clone();
            let mut verify_note: Option<String> = None;

            if !*offline && inspection.exists && inspection.valid_format {
                match bilibili_from_cookies(&resolved.path, proxy) {
                    Ok(bili) => match bili.my_info().await {
                        Ok(info) => {
                            let code = info.get("code").and_then(Value::as_i64).unwrap_or(-1);
                            if code == 0 {
                                online_verified = true;
                                logged_in = true;
                                status = "valid".to_string();
                                if let Some(data) = info.get("data") {
                                    if let Some(name) = data.get("name").and_then(Value::as_str) {
                                        nickname = Some(name.to_string());
                                    }
                                    if let Some(mid) = data.get("mid").and_then(Value::as_u64) {
                                        uid = Some(mid);
                                    }
                                    level = data.get("level").and_then(Value::as_u64);
                                }
                            } else {
                                logged_in = false;
                                status = if code == -101 || code == -111 {
                                    "expired".to_string()
                                } else {
                                    "unverified".to_string()
                                };
                                let msg = info
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown error");
                                verify_note = Some(redact_str(&format!("Bilibili code {code}: {msg}")));
                            }
                        }
                        Err(e) => {
                            verify_note = Some(redact_str(&format!("Online check failed: {e}")));
                        }
                    },
                    Err(e) => {
                        logged_in = false;
                        status = "invalid".to_string();
                        verify_note = Some(redact_str(&format!("Failed to load cookie file: {e}")));
                    }
                }
            }

            let expires_at = stored_meta
                .and_then(|m| m.expires_at)
                .or(inspection.expires_at);
            let data = json!({
                "logged_in": logged_in,
                "status": status,
                "online_verified": online_verified,
                "source": resolved.source,
                "account": resolved.account_name,
                "uid": uid,
                "nickname": nickname,
                "level": level,
                "platform": inspection.platform.or_else(|| stored_meta.and_then(|m| m.platform.clone())),
                "credential_file": redact_credential_path(&resolved.path),
                "cookie_names": inspection.cookie_names,
                "has_access_token": inspection.has_access_token,
                "expires_at": expires_at,
                "expires_at_iso": expires_at.and_then(format_unix_iso),
                "permissions_warning": inspection.permissions_warning,
                "note": verify_note,
            });
            let human = format!(
                "Auth Status: {} (logged_in={})\nAccount: {}\nUID: {}\nNickname: {}\nCredential: {}",
                status,
                logged_in,
                resolved.account_name.as_deref().unwrap_or("<default>"),
                uid.map(|u| u.to_string()).unwrap_or_else(|| "-".into()),
                nickname.as_deref().unwrap_or("-"),
                redact_credential_path(&resolved.path),
            );
            Ok((data, human))
        }

        AuthSubcommand::List => {
            let index = store.load_index()?;
            let summaries = store.list_summaries()?;
            let default_exists = default_cookie_path.exists();
            let mut lines = vec![format!(
                "{:<2} {:<16} {:<14} {:<18} {:<14} {}",
                "*", "ACCOUNT", "UID", "NICKNAME", "STATUS", "EXPIRES"
            )];
            for item in &summaries {
                let mark = if item.active { "*" } else { " " };
                let uid_str = item
                    .uid
                    .map(|u| u.to_string())
                    .unwrap_or_else(|| "-".into());
                let nick = item.nickname.as_deref().unwrap_or("-");
                let exp = item.expires_at_iso.as_deref().unwrap_or("-");
                lines.push(format!(
                    "{:<2} {:<16} {:<14} {:<18} {:<14} {}",
                    mark, item.name, uid_str, nick, item.status, exp
                ));
            }
            if summaries.is_empty() {
                lines.push(if default_exists {
                    "No named accounts configured; falling back to default cookies.json.".into()
                } else {
                    "No accounts configured. Run `biliup auth login` or `biliup auth import`.".into()
                });
            }
            let data = json!({
                "active": index.active,
                "default_cookie_fallback_exists": default_exists,
                "items": summaries,
            });
            Ok((data, lines.join("\n")))
        }

        AuthSubcommand::Login {
            name,
            method,
            activate,
        } => {
            let target_account = name.as_deref().or(flags.account.as_deref());
            if let Some(acc) = target_account {
                validate_safe_name(acc, "account")?;
            }
            let target_path = if let Some(acc) = target_account {
                store.account_cookie_path(acc)?
            } else {
                resolve_cookie_path(
                    config_dir,
                    explicit_user_cookie,
                    None,
                    default_cookie_path,
                )?
                .path
            };

            let spec = WriteActionSpec::new(
                "auth.login",
                target_account
                    .map(|a| format!("account:{a}"))
                    .unwrap_or_else(|| redact_credential_path(&target_path)),
            )
            .with_params(json!({
                "account": target_account,
                "method": method,
                "activate": activate,
            }))
            .with_effect(format!(
                "Authenticates with Bilibili and writes credential file {}",
                redact_credential_path(&target_path)
            ));

            match check_write_gate(flags, &spec) {
                Ok(WriteGateOutcome::DryRun(preview)) => {
                    let _ = audit.log_write_outcome_with_account(
                        target_account,
                        ctx_label,
                        "auth.login",
                        &spec.target,
                        Some(preview.params.clone()),
                        &Ok("dry-run".to_string()),
                        true,
                    );
                    Ok((preview.to_value(), preview.render_human()))
                }
                Ok(WriteGateOutcome::Proceed) => {
                    if flags.is_non_interactive() {
                        return Err(AgentError::interaction_required(
                            "Interactive login is not available in non-interactive mode",
                        )
                        .with_hint(
                            "Use `biliup auth import <cookies.json> --name <account>` in headless/CI environments.",
                        ));
                    }

                    let cred = Credential::new(proxy);
                    let info = match method {
                        Some(AuthLoginMethod::Qrcode) => crate::uploader::login_by_qrcode(cred).await,
                        Some(AuthLoginMethod::Browser) => crate::uploader::login_by_browser(cred).await,
                        Some(AuthLoginMethod::Password) => crate::uploader::login_by_password(cred).await,
                        Some(AuthLoginMethod::Sms) => crate::uploader::login_by_sms(cred).await,
                        Some(AuthLoginMethod::WebCookies) => {
                            crate::uploader::login_by_web_cookies(cred).await
                        }
                        Some(AuthLoginMethod::WebqrCookies) => {
                            crate::uploader::login_by_webqr_cookies(cred).await
                        }
                        None => crate::uploader::login_by_qrcode(cred).await,
                    }
                    .map_err(AgentError::from)?;

                    if let Some(acc) = target_account {
                        let raw = serde_json::to_vec(&info)?;
                        let meta = store.save_account_bytes(acc, &raw, None, *activate)?;
                        let _ = audit.log_write_outcome_with_account(
                            Some(acc),
                            ctx_label,
                            "auth.login",
                            acc,
                            Some(spec.params.clone()),
                            &Ok(format!("logged in uid={:?}", meta.uid)),
                            false,
                        );
                        Ok((
                            json!({
                                "account": meta.name,
                                "uid": meta.uid,
                                "platform": meta.platform,
                                "credential_file": redact_credential_path(&target_path),
                            }),
                            format!("Logged in and saved account '{}'", meta.name),
                        ))
                    } else {
                        if let Some(parent) = target_path.parent()
                            && !parent.as_os_str().is_empty()
                        {
                            ensure_private_dir(parent)?;
                        }
                        save_login_info(&target_path, &info)
                            .await
                            .map_err(AgentError::from)?;
                        let _ = audit.log_write_outcome_with_account(
                            flags.account.as_deref(),
                            ctx_label,
                            "auth.login",
                            &redact_credential_path(&target_path),
                            Some(spec.params.clone()),
                            &Ok(format!("logged in uid={}", info.token_info.mid)),
                            false,
                        );
                        Ok((
                            json!({
                                "uid": info.token_info.mid,
                                "platform": info.platform,
                                "credential_file": redact_credential_path(&target_path),
                            }),
                            format!(
                                "Logged in (uid={}) and saved credentials to {}",
                                info.token_info.mid,
                                redact_credential_path(&target_path)
                            ),
                        ))
                    }
                }
                Err(err) => {
                    let _ = audit.log_write_outcome_with_account(
                        target_account,
                        ctx_label,
                        "auth.login",
                        &spec.target,
                        Some(spec.params.clone()),
                        &Err(err.clone()),
                        false,
                    );
                    Err(err)
                }
            }
        }

        AuthSubcommand::Switch { name } => {
            let spec = WriteActionSpec::new("auth.switch", format!("account:{name}"))
                .with_params(json!({"account": name}))
                .with_effect(format!("Sets active default account to '{name}'"));

            match check_write_gate(flags, &spec) {
                Ok(WriteGateOutcome::DryRun(preview)) => {
                    let _ = audit.log_write_outcome_with_account(
                        Some(name),
                        ctx_label,
                        "auth.switch",
                        name,
                        Some(preview.params.clone()),
                        &Ok("dry-run".to_string()),
                        true,
                    );
                    Ok((preview.to_value(), preview.render_human()))
                }
                Ok(WriteGateOutcome::Proceed) => {
                    let res = store.switch_active(name);
                    let _ = audit.log_write_outcome_with_account(
                        Some(name),
                        ctx_label,
                        "auth.switch",
                        name,
                        Some(spec.params.clone()),
                        &res.as_ref()
                            .map(|m| format!("switched to {}", m.name))
                            .map_err(Clone::clone),
                        false,
                    );
                    let meta = res?;
                    Ok((
                        json!({
                            "active": meta.name,
                            "uid": meta.uid,
                            "nickname": meta.nickname,
                        }),
                        format!("Switched active account to '{}'", meta.name),
                    ))
                }
                Err(err) => {
                    let _ = audit.log_write_outcome_with_account(
                        Some(name),
                        ctx_label,
                        "auth.switch",
                        name,
                        Some(spec.params.clone()),
                        &Err(err.clone()),
                        false,
                    );
                    Err(err)
                }
            }
        }

        AuthSubcommand::Refresh { name } => {
            let account_override = name.as_deref().or(flags.account.as_deref());
            let resolved = resolve_cookie_path(
                config_dir,
                explicit_user_cookie,
                account_override,
                default_cookie_path,
            )?;
            let target_label = resolved
                .account_name
                .as_deref()
                .map(|a| format!("account:{a}"))
                .unwrap_or_else(|| redact_credential_path(&resolved.path));

            let spec = WriteActionSpec::new("auth.refresh", &target_label)
                .with_params(json!({"account": resolved.account_name}))
                .with_effect(format!(
                    "Refreshes Bilibili OAuth/cookie tokens in {}",
                    redact_credential_path(&resolved.path)
                ));

            match check_write_gate(flags, &spec) {
                Ok(WriteGateOutcome::DryRun(preview)) => {
                    let _ = audit.log_write_outcome_with_account(
                        resolved.account_name.as_deref(),
                        ctx_label,
                        "auth.refresh",
                        &target_label,
                        Some(preview.params.clone()),
                        &Ok("dry-run".to_string()),
                        true,
                    );
                    Ok((preview.to_value(), preview.render_human()))
                }
                Ok(WriteGateOutcome::Proceed) => {
                    if !resolved.path.exists() {
                        return Err(AgentError::auth_required(format!(
                            "Credential file {} does not exist",
                            redact_credential_path(&resolved.path)
                        )));
                    }
                    let res = credential::renew_login_info_file(&resolved.path, proxy)
                        .await
                        .map_err(AgentError::from);
                    let _ = audit.log_write_outcome_with_account(
                        resolved.account_name.as_deref(),
                        ctx_label,
                        "auth.refresh",
                        &target_label,
                        Some(spec.params.clone()),
                        &res.as_ref()
                            .map(|()| "refreshed".to_string())
                            .map_err(Clone::clone),
                        false,
                    );
                    res?;
                    let inspection = inspect_login_info_file(&resolved.path);
                    if let Some(acc) = &resolved.account_name
                        && let Ok(mut index) = store.load_index()
                        && let Some(meta) = index.accounts.get_mut(acc)
                    {
                        meta.updated_at = Utc::now().to_rfc3339();
                        if inspection.expires_at.is_some() {
                            meta.expires_at = inspection.expires_at;
                        }
                        let _ = store.save_index(&index);
                    }
                    Ok((
                        json!({
                            "refreshed": true,
                            "account": resolved.account_name,
                            "uid": inspection.uid,
                            "expires_at": inspection.expires_at,
                            "expires_at_iso": inspection.expires_at.and_then(format_unix_iso),
                            "credential_file": redact_credential_path(&resolved.path),
                        }),
                        format!("Refreshed credentials for {target_label}"),
                    ))
                }
                Err(err) => {
                    let _ = audit.log_write_outcome_with_account(
                        resolved.account_name.as_deref(),
                        ctx_label,
                        "auth.refresh",
                        &target_label,
                        Some(spec.params.clone()),
                        &Err(err.clone()),
                        false,
                    );
                    Err(err)
                }
            }
        }

        AuthSubcommand::Logout { name } => {
            let account_override = name.as_deref().or(flags.account.as_deref());
            let resolved = resolve_cookie_path(
                config_dir,
                explicit_user_cookie,
                account_override,
                default_cookie_path,
            )?;
            let target_label = resolved
                .account_name
                .as_deref()
                .map(|a| format!("account:{a}"))
                .unwrap_or_else(|| redact_credential_path(&resolved.path));

            let spec = WriteActionSpec::new("auth.logout", &target_label)
                .with_params(json!({
                    "account": resolved.account_name,
                    "credential_file": redact_credential_path(&resolved.path),
                }))
                .with_effect(format!(
                    "Deletes stored credential file {}",
                    redact_credential_path(&resolved.path)
                ))
                .high_risk(true);

            match check_write_gate(flags, &spec) {
                Ok(WriteGateOutcome::DryRun(preview)) => {
                    let _ = audit.log_write_outcome_with_account(
                        resolved.account_name.as_deref(),
                        ctx_label,
                        "auth.logout",
                        &target_label,
                        Some(preview.params.clone()),
                        &Ok("dry-run".to_string()),
                        true,
                    );
                    Ok((preview.to_value(), preview.render_human()))
                }
                Ok(WriteGateOutcome::Proceed) => {
                    let outcome: AgentResult<Value> = if let Some(acc) = &resolved.account_name {
                        let removed = store.remove_account(acc)?;
                        Ok(json!({
                            "logged_out": true,
                            "account": removed.name,
                            "uid": removed.uid,
                        }))
                    } else if resolved.path.exists() {
                        std::fs::remove_file(&resolved.path)?;
                        Ok(json!({
                            "logged_out": true,
                            "credential_file": redact_credential_path(&resolved.path),
                        }))
                    } else {
                        Err(AgentError::not_found(format!(
                            "Credential file {} does not exist",
                            redact_credential_path(&resolved.path)
                        )))
                    };

                    let _ = audit.log_write_outcome_with_account(
                        resolved.account_name.as_deref(),
                        ctx_label,
                        "auth.logout",
                        &target_label,
                        Some(spec.params.clone()),
                        &outcome
                            .as_ref()
                            .map(|_| "logged out".to_string())
                            .map_err(Clone::clone),
                        false,
                    );
                    let data = outcome?;
                    Ok((data, format!("Logged out {target_label}")))
                }
                Err(err) => {
                    let _ = audit.log_write_outcome_with_account(
                        resolved.account_name.as_deref(),
                        ctx_label,
                        "auth.logout",
                        &target_label,
                        Some(spec.params.clone()),
                        &Err(err.clone()),
                        false,
                    );
                    Err(err)
                }
            }
        }

        AuthSubcommand::Import {
            source,
            name,
            activate,
        } => {
            validate_safe_name(name, "account")?;
            let expanded = crate::cli::expand_path(source.clone());
            let spec = WriteActionSpec::new("auth.import", format!("account:{name}"))
                .with_params(json!({
                    "account": name,
                    "source": redact_credential_path(&expanded),
                    "activate": activate,
                }))
                .with_effect(format!(
                    "Imports credentials into <config_dir>/accounts/{name}.json (0600)"
                ));

            match check_write_gate(flags, &spec) {
                Ok(WriteGateOutcome::DryRun(preview)) => {
                    let _ = audit.log_write_outcome_with_account(
                        Some(name),
                        ctx_label,
                        "auth.import",
                        name,
                        Some(preview.params.clone()),
                        &Ok("dry-run".to_string()),
                        true,
                    );
                    Ok((preview.to_value(), preview.render_human()))
                }
                Ok(WriteGateOutcome::Proceed) => {
                    let res = store.import_account(&expanded, name, *activate);
                    let _ = audit.log_write_outcome_with_account(
                        Some(name),
                        ctx_label,
                        "auth.import",
                        name,
                        Some(spec.params.clone()),
                        &res.as_ref()
                            .map(|m| format!("imported {} (uid={:?})", m.name, m.uid))
                            .map_err(Clone::clone),
                        false,
                    );
                    let meta = res?;
                    Ok((
                        json!({
                            "imported": true,
                            "account": meta.name,
                            "uid": meta.uid,
                            "platform": meta.platform,
                            "expires_at": meta.expires_at,
                            "expires_at_iso": meta.expires_at.and_then(format_unix_iso),
                        }),
                        format!(
                            "Imported account '{}' (uid={})",
                            meta.name,
                            meta.uid
                                .map(|u| u.to_string())
                                .unwrap_or_else(|| "-".into())
                        ),
                    ))
                }
                Err(err) => {
                    let _ = audit.log_write_outcome_with_account(
                        Some(name),
                        ctx_label,
                        "auth.import",
                        name,
                        Some(spec.params.clone()),
                        &Err(err.clone()),
                        false,
                    );
                    Err(err)
                }
            }
        }

        AuthSubcommand::ExportMeta { name } => {
            let summaries = store.list_summaries()?;
            if let Some(target) = name.as_deref().or(flags.account.as_deref()) {
                let found = summaries
                    .into_iter()
                    .find(|s| s.name == target)
                    .ok_or_else(|| {
                        AgentError::not_found(format!("Account '{target}' is not registered"))
                    })?;
                let human = format!(
                    "Account: {}\nActive: {}\nUID: {}\nStatus: {}\nCookies: {}",
                    found.name,
                    found.active,
                    found
                        .uid
                        .map(|u| u.to_string())
                        .unwrap_or_else(|| "-".into()),
                    found.status,
                    found.cookie_names.join(", "),
                );
                Ok((serde_json::to_value(&found)?, human))
            } else {
                let human = format!("Exported metadata for {} managed account(s).", summaries.len());
                Ok((json!({"accounts": summaries}), human))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::error::ErrorCode;

    fn sample_login_json(mid: u64, sess: &str, expires_in: u32) -> Vec<u8> {
        serde_json::to_vec_pretty(&json!({
            "cookie_info": {
                "cookies": [
                    {"name": "SESSDATA", "value": sess},
                    {"name": "bili_jct", "value": "csrf_secret_val"},
                    {"name": "DedeUserID", "value": mid.to_string()}
                ]
            },
            "sso": ["https://passport.bilibili.com"],
            "token_info": {
                "access_token": "tok_secret_val",
                "expires_in": expires_in,
                "mid": mid,
                "refresh_token": "ref_secret_val"
            },
            "platform": "BiliTV"
        }))
        .unwrap()
    }

    #[test]
    fn multi_account_crud_and_cookie_fallback_priority() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("cfg");
        let work_dir = dir.path().join("work");
        std::fs::create_dir_all(&work_dir).unwrap();
        let default_cookie = work_dir.join("cookies.json");
        std::fs::write(&default_cookie, sample_login_json(1001, "sess-default", 864000)).unwrap();

        // 1. With no managed accounts, falls back to default cookies.json
        let r0 = resolve_cookie_path(&config_dir, None, None, &default_cookie).unwrap();
        assert_eq!(r0.source, CookieSource::DefaultFile);
        assert_eq!(r0.path, default_cookie);

        // 2. Import two managed accounts
        let store = AccountStore::new(&config_dir);
        store.import_account(&default_cookie, "main", true).unwrap();
        let alt_file = work_dir.join("alt.json");
        std::fs::write(&alt_file, sample_login_json(2002, "sess-alt", 864000)).unwrap();
        store.import_account(&alt_file, "work", false).unwrap();

        // Active account is now "main"
        let r1 = resolve_cookie_path(
            &config_dir,
            Some(Path::new("cookies.json")),
            None,
            &default_cookie,
        )
        .unwrap();
        assert_eq!(r1.source, CookieSource::ActiveAccount("main".into()));
        assert_eq!(r1.account_name.as_deref(), Some("main"));

        // 3. --account overrides active account
        let r2 = resolve_cookie_path(
            &config_dir,
            Some(Path::new("cookies.json")),
            Some("work"),
            &default_cookie,
        )
        .unwrap();
        assert_eq!(r2.source, CookieSource::NamedAccount("work".into()));

        // 4. Explicit non-default --user-cookie wins over everything
        let explicit = work_dir.join("override.json");
        let r3 = resolve_cookie_path(&config_dir, Some(&explicit), Some("work"), &default_cookie)
            .unwrap();
        assert_eq!(r3.source, CookieSource::ExplicitFlag);
        assert_eq!(r3.path, explicit);

        // 5. Switch active account & verify list/export-meta never leak secrets
        store.switch_active("work").unwrap();
        let summaries = store.list_summaries().unwrap();
        assert_eq!(summaries.len(), 2);
        let serialized = serde_json::to_string(&summaries).unwrap();
        for secret in ["sess-default", "sess-alt", "csrf_secret_val", "tok_secret_val", "ref_secret_val"] {
            assert!(!serialized.contains(secret), "leaked secret: {secret}");
        }
        let work_summary = summaries.iter().find(|s| s.name == "work").unwrap();
        assert!(work_summary.active);
        assert_eq!(work_summary.uid, Some(2002));
        assert_eq!(work_summary.status, "valid");
    }

    #[tokio::test]
    async fn auth_logout_respects_dry_run_and_confirmation_gate() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("cfg");
        let src = dir.path().join("cookies.json");
        std::fs::write(&src, sample_login_json(3003, "sess-3003", 864000)).unwrap();

        let store = AccountStore::new(&config_dir);
        store.import_account(&src, "bot", true).unwrap();

        let logout_cmd = AuthCmd {
            action: AuthSubcommand::Logout {
                name: Some("bot".into()),
            },
        };

        // Dry-run does not delete the account
        let dr_flags = GlobalAgentFlags {
            dry_run: true,
            no_interactive: true,
            ..Default::default()
        };
        let (preview, _) = run_auth_cmd(&logout_cmd, &dr_flags, &config_dir, None, &src, None)
            .await
            .unwrap();
        assert_eq!(preview["dry_run"], json!(true));
        assert!(store.account_cookie_path("bot").unwrap().exists());

        // Non-interactive without --yes fails with CONFIRMATION_REQUIRED
        let ni_flags = GlobalAgentFlags {
            no_interactive: true,
            ..Default::default()
        };
        let err = run_auth_cmd(&logout_cmd, &ni_flags, &config_dir, None, &src, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ConfirmationRequired);
        assert!(store.account_cookie_path("bot").unwrap().exists());

        // With --yes deletes cleanly and records audit log
        let yes_flags = GlobalAgentFlags {
            no_interactive: true,
            yes: true,
            ..Default::default()
        };
        let (res, _) = run_auth_cmd(&logout_cmd, &yes_flags, &config_dir, None, &src, None)
            .await
            .unwrap();
        assert_eq!(res["logged_out"], json!(true));
        assert!(!store.account_cookie_path("bot").unwrap().exists());

        let audit_entries = AuditLogger::new(&config_dir).read_recent(10).unwrap();
        assert!(audit_entries.iter().any(|e| e.action == "auth.logout" && e.result_code == "OK"));
    }

    #[tokio::test]
    async fn auth_status_offline_and_export_meta() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("cfg");
        let src = dir.path().join("cookies.json");
        std::fs::write(&src, sample_login_json(4004, "sess-4004", 864000)).unwrap();

        let store = AccountStore::new(&config_dir);
        store.import_account(&src, "studio", true).unwrap();

        let flags = GlobalAgentFlags::default();
        let status_cmd = AuthCmd {
            action: AuthSubcommand::Status { offline: true },
        };
        let (status_val, _) = run_auth_cmd(&status_cmd, &flags, &config_dir, None, &src, None)
            .await
            .unwrap();
        assert_eq!(status_val["logged_in"], json!(true));
        assert_eq!(status_val["uid"], json!(4004));
        assert_eq!(status_val["account"], json!("studio"));

        let export_cmd = AuthCmd {
            action: AuthSubcommand::ExportMeta {
                name: Some("studio".into()),
            },
        };
        let (meta_val, _) = run_auth_cmd(&export_cmd, &flags, &config_dir, None, &src, None)
            .await
            .unwrap();
        assert_eq!(meta_val["uid"], json!(4004));
        assert!(!serde_json::to_string(&meta_val).unwrap().contains("sess-4004"));
    }

    #[tokio::test]
    async fn auth_login_non_interactive_returns_interaction_required_and_import_switch_work() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("cfg");
        let src = dir.path().join("cookies.json");
        std::fs::write(&src, sample_login_json(5005, "sess-5005", 864000)).unwrap();

        let ni_flags = GlobalAgentFlags {
            no_interactive: true,
            ..Default::default()
        };
        let login_cmd = AuthCmd {
            action: AuthSubcommand::Login {
                name: Some("ci".into()),
                method: Some(AuthLoginMethod::Qrcode),
                activate: true,
            },
        };
        let err = run_auth_cmd(&login_cmd, &ni_flags, &config_dir, None, &src, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InteractionRequired);
        assert_eq!(err.exit_code(), 2);

        // Import and switch via CLI handler
        let import_cmd = AuthCmd {
            action: AuthSubcommand::Import {
                source: src.clone(),
                name: "ci".into(),
                activate: true,
            },
        };
        let (imp, _) = run_auth_cmd(&import_cmd, &ni_flags, &config_dir, None, &src, None)
            .await
            .unwrap();
        assert_eq!(imp["imported"], json!(true));
        assert_eq!(imp["uid"], json!(5005));

        let list_cmd = AuthCmd {
            action: AuthSubcommand::List,
        };
        let (listed, _) = run_auth_cmd(&list_cmd, &ni_flags, &config_dir, None, &src, None)
            .await
            .unwrap();
        assert_eq!(listed["active"], json!("ci"));
        assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    }
}
