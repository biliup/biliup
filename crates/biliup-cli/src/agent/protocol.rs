//! Structured input/output protocol, pagination, field projection, JSONL,
//! stdin JSON ingestion, and automatic secret/path redaction (Issue #1963, Part 1.2).

use crate::agent::error::{AgentError, AgentResult};
use clap::{Args, ValueEnum};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::OnceLock;

/// Output protocol schema version for machine-readable responses.
pub const OUTPUT_PROTOCOL_VERSION: &str = "1.0";

/// Placeholder emitted in place of redacted sensitive values.
pub const REDACTED_VALUE: &str = "[REDACTED]";

/// Output rendering mode chosen via global flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    #[default]
    Human,
    Json,
    Jsonl,
}

/// Standard JSON success envelope: `{"success":true,"data":...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SuccessEnvelope<T> {
    pub success: bool,
    pub data: T,
}

impl<T> SuccessEnvelope<T> {
    pub fn new(data: T) -> Self {
        Self {
            success: true,
            data,
        }
    }
}

/// Standard JSON failure envelope:
/// `{"success":false,"error":{"code":"...","message":"...","hint":"...","retryable":false}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub success: bool,
    pub error: AgentError,
}

impl ErrorEnvelope {
    pub fn new(error: &AgentError) -> Self {
        Self {
            success: false,
            error: error.redacted(),
        }
    }
}

/// Standard paginated list structure for list endpoints and CLI commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaginatedList<T> {
    pub items: Vec<T>,
    pub total: u64,
    pub page: u32,
    pub page_size: u32,
    pub has_more: bool,
}

impl<T> PaginatedList<T> {
    /// Builds a `PaginatedList` and computes `has_more` consistently.
    pub fn new(items: Vec<T>, total: u64, page: u32, page_size: u32) -> Self {
        let page = page.max(1);
        let page_size = page_size.max(1);
        let end = u64::from(page).saturating_mul(u64::from(page_size));
        let has_more = end < total;
        Self {
            items,
            total,
            page,
            page_size,
            has_more,
        }
    }

    /// Slices a full in-memory collection according to `ListQueryArgs`.
    pub fn from_all(all: Vec<T>, query: &ListQueryArgs) -> AgentResult<Self> {
        let page = query.effective_page()?;
        let page_size = query.effective_page_size()?;
        let total = all.len() as u64;
        let start = (page as usize - 1).saturating_mul(page_size as usize);
        let items = if start >= all.len() {
            Vec::new()
        } else {
            all.into_iter().skip(start).take(page_size as usize).collect()
        };
        Ok(Self::new(items, total, page, page_size))
    }
}

/// Sort direction for list queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortOrder {
    Asc,
    Desc,
}

/// Reusable pagination, sorting, and filtering flags for list commands.
/// Uses long-only flags to avoid short-flag collisions with existing subcommands.
#[derive(Debug, Clone, Default, Args, Serialize, Deserialize)]
pub struct ListQueryArgs {
    /// Page number (1-indexed)
    #[arg(long)]
    pub page: Option<u32>,

    /// Number of items per page
    #[arg(long)]
    pub page_size: Option<u32>,

    /// Sort field name
    #[arg(long)]
    pub sort: Option<String>,

    /// Sort order (`asc` or `desc`)
    #[arg(long, value_enum)]
    pub order: Option<SortOrder>,

    /// Filter expressions in `key=value` format (repeatable)
    #[arg(long)]
    pub filter: Vec<String>,
}

impl ListQueryArgs {
    pub const DEFAULT_PAGE: u32 = 1;
    pub const DEFAULT_PAGE_SIZE: u32 = 20;
    pub const MAX_PAGE_SIZE: u32 = 200;

    pub fn effective_page(&self) -> AgentResult<u32> {
        let p = self.page.unwrap_or(Self::DEFAULT_PAGE);
        if p == 0 {
            return Err(AgentError::invalid_argument("--page must be >= 1"));
        }
        Ok(p)
    }

    pub fn effective_page_size(&self) -> AgentResult<u32> {
        let ps = self.page_size.unwrap_or(Self::DEFAULT_PAGE_SIZE);
        if ps == 0 || ps > Self::MAX_PAGE_SIZE {
            return Err(AgentError::invalid_argument(format!(
                "--page-size must be between 1 and {}",
                Self::MAX_PAGE_SIZE
            )));
        }
        Ok(ps)
    }

    /// Parses `--filter key=value` entries.
    pub fn parsed_filters(&self) -> AgentResult<Vec<(String, String)>> {
        let mut out = Vec::with_capacity(self.filter.len());
        for raw in &self.filter {
            let Some((k, v)) = raw.split_once('=') else {
                return Err(AgentError::invalid_argument(format!(
                    "Invalid --filter '{raw}': expected `key=value`"
                )));
            };
            let k = k.trim();
            if k.is_empty() {
                return Err(AgentError::invalid_argument(format!(
                    "Invalid --filter '{raw}': key must not be empty"
                )));
            }
            out.push((k.to_string(), v.trim().to_string()));
        }
        Ok(out)
    }
}

/// Parses a comma-separated `--fields` specification such as `id,title,owner.name`.
pub fn parse_fields(spec: &str) -> Vec<String> {
    spec.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Projects `data` (or `data.items[]` when `data` is a paginated envelope) to keep
/// only the requested fields (supporting dot-separated nested paths like `owner.name`).
pub fn project_fields(value: Value, fields: &[String]) -> Value {
    if fields.is_empty() {
        return value;
    }
    match value {
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| project_single_object(item, fields))
                .collect(),
        ),
        Value::Object(mut map) => {
            let has_items_array = map.get("items").is_some_and(Value::is_array);
            let explicitly_asked_for_items = fields
                .iter()
                .any(|f| f == "items" || f.starts_with("items."));
            if has_items_array && !explicitly_asked_for_items {
                if let Some(Value::Array(items)) = map.remove("items") {
                    let projected_items: Vec<Value> = items
                        .into_iter()
                        .map(|item| project_single_object(item, fields))
                        .collect();
                    map.insert("items".to_string(), Value::Array(projected_items));
                }
                Value::Object(map)
            } else {
                project_single_object(Value::Object(map), fields)
            }
        }
        other => other,
    }
}

fn project_single_object(value: Value, fields: &[String]) -> Value {
    let Value::Object(source) = value else {
        return value;
    };
    let mut out = Map::new();
    for field in fields {
        let segments: Vec<&str> = field.split('.').filter(|s| !s.is_empty()).collect();
        if segments.is_empty() {
            continue;
        }
        if let Some(found) = lookup_path(&source, &segments) {
            insert_path(&mut out, &segments, found.clone());
        }
    }
    Value::Object(out)
}

fn lookup_path<'a>(map: &'a Map<String, Value>, segments: &[&str]) -> Option<&'a Value> {
    let (first, rest) = segments.split_first()?;
    let val = map.get(*first)?;
    if rest.is_empty() {
        Some(val)
    } else if let Value::Object(nested) = val {
        lookup_path(nested, rest)
    } else {
        None
    }
}

fn insert_path(target: &mut Map<String, Value>, segments: &[&str], value: Value) {
    let Some((first, rest)) = segments.split_first() else {
        return;
    };
    if rest.is_empty() {
        target.insert((*first).to_string(), value);
        return;
    }
    let entry = target
        .entry((*first).to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    if let Value::Object(nested) = entry {
        insert_path(nested, rest, value);
    }
}

/// Sensitive JSON key fragments (case-insensitive).
const SENSITIVE_KEY_EXACT: &[&str] = &[
    "sessdata",
    "bili_jct",
    "dedeuserid__ckmd5",
    "access_token",
    "refresh_token",
    "access_key",
    "cookie",
    "cookies",
    "cookie_info",
    "password",
    "passwd",
    "secret",
    "authorization",
    "api_key",
    "apikey",
    "private_key",
    "auth_token",
    "session_cookie",
    "session_token",
    "setup_token",
    "biliup_sid",
    "biliup.sid",
    "csrf",
    "csrf_token",
];

const SENSITIVE_KEY_SUBSTRINGS: &[&str] = &[
    "sessdata",
    "bili_jct",
    "ckmd5",
    "access_token",
    "refresh_token",
    "access_key",
    "password",
    "passwd",
    "secret",
    "authorization",
    "api_key",
    "apikey",
    "private_key",
    "session_cookie",
    "auth_token",
    "csrf_token",
];

/// Returns `true` if a JSON field name denotes sensitive credential material.
pub fn is_sensitive_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    if SENSITIVE_KEY_EXACT.contains(&lower.as_str()) {
        return true;
    }
    if SENSITIVE_KEY_SUBSTRINGS.iter().any(|pat| lower.contains(pat)) {
        return true;
    }
    // Redact `cookie` / `cookies` keys (e.g. `user_cookie_value`, `raw_cookie`)
    // while keeping non-secret metadata fields like `cookie_names` or `has_cookie`.
    if (lower.contains("cookie")
        && !lower.starts_with("has_")
        && !lower.ends_with("_names")
        && !lower.ends_with("_count")
        && !lower.ends_with("_source")
        && !lower.ends_with("_exists"))
        || (lower.ends_with("_token") && !lower.starts_with("has_"))
    {
        return true;
    }
    false
}

/// Redacts a local credential file path by stripping its absolute directory prefix
/// (preventing disclosure of OS usernames or host directory layout).
pub fn redact_credential_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let normalized = raw.replace('\\', "/");

    if let Some(idx) = normalized.rfind("/accounts/") {
        let tail = &normalized[idx + 1..];
        return format!("<config_dir>/{tail}");
    }
    if let Some(file_name) = path.file_name().and_then(|n| n.to_str()) {
        if path.is_absolute() || normalized.contains('/') {
            return format!("<redacted-dir>/{file_name}");
        }
        return file_name.to_string();
    }
    REDACTED_VALUE.to_string()
}

fn secret_kv_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Matches `SESSDATA=...`, `bili_jct: ...`, `csrf=...`, `csrf_token=...`, `"api_key":"..."`, etc.
        // Uses horizontal whitespace `[ \t]*` around separators and excludes `&`, `;`, `,`, quotes,
        // braces, and newlines from values so multi-credential strings (`SESSDATA=a; SESSDATA=b`)
        // and empty-first values (`SESSDATA=; SESSDATA=real`) redact every credential cleanly.
        Regex::new(
            r#"(?i)\b(SESSDATA|bili_jct|DedeUserID__ckMd5|access_token|refresh_token|access_key|csrf_token|csrf|api_key|apikey|password|passwd|secret|auth_token|session_cookie|session_token|biliup\.sid|cookie)\b([ \t]*[:=][ \t]*|[ \t]*["'][ \t]*[:=][ \t]*["']?)(?:Bearer[ \t]+)?([^\s;,&}"'\r\n]+)"#,
        )
        .expect("static secret kv regex")
    })
}

fn bearer_header_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Matches both `Authorization: Bearer/Basic/Token <secret>` and standalone `Bearer <secret>`
        // tokens (case-insensitive, cursor-advancing across multiple tokens).
        Regex::new(
            r#"(?i)(Authorization[ \t]*:[ \t]*(?:Bearer|Basic|Token)[ \t]+|\bBearer[ \t]+)([^\s;,&}"'\r\n]+)"#,
        )
        .expect("static bearer regex")
    })
}

fn url_userinfo_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"([A-Za-z][A-Za-z0-9+.-]*://)([^/\s:@]+):([^/\s@]+)@"#)
            .expect("static url userinfo regex")
    })
}

fn credential_abs_path_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Matches Unix or Windows absolute paths targeting credential files or `<dir>/accounts/*.json`
        Regex::new(
            r#"(?:[A-Za-z]:[\\/]|/)[^\s"';,<>|]*?[\\/](accounts[\\/][^\\/\s"';,<>|]+\.json|cookies\.json|credentials\.json|accounts\.json|contexts\.json|idempotency\.json|audit\.jsonl)"#,
        )
        .expect("static credential path regex")
    })
}

/// Redacts secrets (tokens, cookies, passwords, auth headers, URL credentials) and
/// local credential absolute path directory prefixes inside arbitrary strings.
pub fn redact_str(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }

    let mut out = bearer_header_regex()
        .replace_all(input, format!("$1{REDACTED_VALUE}"))
        .into_owned();

    out = secret_kv_regex()
        .replace_all(&out, format!("$1$2{REDACTED_VALUE}"))
        .into_owned();

    out = url_userinfo_regex()
        .replace_all(&out, format!("$1$2:{REDACTED_VALUE}@"))
        .into_owned();

    // Hide explicit credential absolute directory prefixes
    out = credential_abs_path_regex()
        .replace_all(&out, |caps: &regex::Captures<'_>| {
            let tail = caps
                .get(1)
                .map(|m| m.as_str().replace('\\', "/"))
                .unwrap_or_default();
            if tail.starts_with("accounts/") {
                format!("<config_dir>/{tail}")
            } else {
                format!("<redacted-dir>/{tail}")
            }
        })
        .into_owned();

    // Also strip current machine's config/home directory prefixes if present
    if let Ok(cfg_env) = std::env::var("BILIUP_CONFIG_DIR") {
        let trimmed = cfg_env.trim();
        if !trimmed.is_empty() && trimmed.len() > 2 {
            out = replace_path_prefix(&out, trimmed, "<config_dir>");
        }
    }
    if let Some(cfg_dir) = dirs::config_dir() {
        let biliup_cfg = cfg_dir.join("biliup");
        if let Some(s) = biliup_cfg.to_str()
            && s.len() > 2
        {
            out = replace_path_prefix(&out, s, "<config_dir>");
        }
    }
    if let Some(home) = dirs::home_dir()
        && let Some(s) = home.to_str()
        && s.len() > 2
    {
        out = replace_path_prefix(&out, s, "~");
    }

    out
}

fn replace_path_prefix(input: &str, prefix: &str, replacement: &str) -> String {
    let mut out = input.replace(prefix, replacement);
    let slash_prefix = prefix.replace('\\', "/");
    if slash_prefix != prefix {
        out = out.replace(&slash_prefix, replacement);
    }
    out
}

/// Recursively redacts sensitive JSON keys, cookie `{name, value}` pairs, and
/// secrets/credential path prefixes embedded inside string values.
pub fn redact_value(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(redact_str(&s)),
        Value::Array(arr) => Value::Array(arr.into_iter().map(redact_value).collect()),
        Value::Object(map) => {
            // Detect `{ "name": "SESSDATA", "value": "..." }` cookie entry objects
            let cookie_entry_sensitive = map
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(is_sensitive_key);

            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if cookie_entry_sensitive && k.eq_ignore_ascii_case("value") {
                    out.insert(k, Value::String(REDACTED_VALUE.to_string()));
                } else if is_sensitive_key(&k) {
                    out.insert(k, redact_sensitive_field(v));
                } else {
                    out.insert(k, redact_value(v));
                }
            }
            Value::Object(out)
        }
        other => other,
    }
}

fn redact_sensitive_field(value: Value) -> Value {
    match value {
        Value::Null | Value::Bool(_) => value,
        Value::Number(_) => value,
        Value::String(s) if s.is_empty() => Value::String(String::new()),
        _ => Value::String(REDACTED_VALUE.to_string()),
    }
}

/// Renders a standard redacted success JSON envelope string.
pub fn render_success_json(data: Value, fields: Option<&[String]>) -> AgentResult<String> {
    let projected = match fields {
        Some(f) if !f.is_empty() => project_fields(data, f),
        _ => data,
    };
    let redacted = redact_value(projected);
    let envelope = SuccessEnvelope::new(redacted);
    serde_json::to_string(&envelope).map_err(AgentError::from)
}

/// Renders a standard redacted error JSON envelope string.
pub fn render_error_json(error: &AgentError) -> AgentResult<String> {
    let envelope = ErrorEnvelope::new(error);
    serde_json::to_string(&envelope).map_err(AgentError::from)
}

/// Writes redacted JSON Lines (one compact JSON object per line) to `writer`.
/// Arrays and paginated objects with an `items` array emit one line per element.
pub fn write_jsonl_value<W: Write>(
    writer: &mut W,
    data: Value,
    fields: Option<&[String]>,
) -> AgentResult<()> {
    let projected = match fields {
        Some(f) if !f.is_empty() => project_fields(data, f),
        _ => data,
    };
    let redacted = redact_value(projected);
    match redacted {
        Value::Array(items) => {
            for item in items {
                serde_json::to_writer(&mut *writer, &item)?;
                writer.write_all(b"\n")?;
            }
        }
        Value::Object(mut map) if map.get("items").is_some_and(Value::is_array) => {
            if let Some(Value::Array(items)) = map.remove("items") {
                for item in items {
                    serde_json::to_writer(&mut *writer, &item)?;
                    writer.write_all(b"\n")?;
                }
            }
        }
        single => {
            serde_json::to_writer(&mut *writer, &single)?;
            writer.write_all(b"\n")?;
        }
    }
    writer.flush()?;
    Ok(())
}

/// Emits a command's successful output according to `OutputFormat` and `--quiet`.
pub fn emit_success<W: Write>(
    writer: &mut W,
    format: OutputFormat,
    data: Value,
    human_text: &str,
    fields: Option<&[String]>,
    quiet: bool,
) -> AgentResult<()> {
    match format {
        OutputFormat::Json => {
            let line = render_success_json(data, fields)?;
            writeln!(writer, "{line}")?;
            writer.flush()?;
        }
        OutputFormat::Jsonl => {
            write_jsonl_value(writer, data, fields)?;
        }
        OutputFormat::Human => {
            if !quiet && !human_text.is_empty() {
                let safe = redact_str(human_text);
                if safe.ends_with('\n') {
                    write!(writer, "{safe}")?;
                } else {
                    writeln!(writer, "{safe}")?;
                }
                writer.flush()?;
            }
        }
    }
    Ok(())
}

/// Emits a command error according to `OutputFormat`.
pub fn emit_error<W: Write>(
    writer: &mut W,
    format: OutputFormat,
    error: &AgentError,
) -> AgentResult<()> {
    let safe_err = error.redacted();
    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            let line = render_error_json(&safe_err)?;
            writeln!(writer, "{line}")?;
            writer.flush()?;
        }
        OutputFormat::Human => {
            writeln!(writer, "Error [{}]: {}", safe_err.code, safe_err.message)?;
            if let Some(hint) = &safe_err.hint {
                writeln!(writer, "Hint: {hint}")?;
            }
            writer.flush()?;
        }
    }
    Ok(())
}

/// Reads and validates a `--stdin-json` JSON object from an arbitrary reader.
/// Empty input, invalid JSON, or non-object JSON fails with `ErrorCode::InvalidArgument`.
pub fn read_stdin_json_from<R: Read>(mut reader: R) -> AgentResult<Map<String, Value>> {
    let mut raw = String::new();
    reader.read_to_string(&mut raw)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AgentError::invalid_argument(
            "--stdin-json was specified, but stdin is empty",
        ));
    }
    let parsed: Value = serde_json::from_str(trimmed)
        .map_err(|e| AgentError::invalid_argument(format!("Invalid --stdin-json payload: {e}")))?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(AgentError::invalid_argument(
            "--stdin-json payload must be a JSON object",
        )),
    }
}

/// Reads and validates a `--stdin-json` JSON object from process stdin.
pub fn read_stdin_json() -> AgentResult<Map<String, Value>> {
    read_stdin_json_from(std::io::stdin().lock())
}

/// Merges `overrides` into `base` (shallow + recursive object merge), replacing
/// matching keys so `--stdin-json` can cleanly merge or override CLI arguments.
pub fn merge_json_params(base: &mut Value, overrides: &Map<String, Value>) {
    let Value::Object(base_map) = base else {
        *base = Value::Object(overrides.clone());
        return;
    };
    for (k, v) in overrides {
        match (base_map.get_mut(k), v) {
            (Some(Value::Object(dst)), Value::Object(src)) => {
                let mut dst_val = Value::Object(std::mem::take(dst));
                merge_json_params(&mut dst_val, src);
                if let Value::Object(merged) = dst_val {
                    *dst = merged;
                }
            }
            _ => {
                base_map.insert(k.clone(), v.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::error::ErrorCode;
    use serde_json::json;

    #[test]
    fn success_and_error_envelopes_match_issue_protocol() {
        assert_eq!(OUTPUT_PROTOCOL_VERSION, "1.0");

        let ok_str = render_success_json(json!({"bvid": "BV1xx411c7mD", "views": 100}), None)
            .unwrap();
        let ok_val: Value = serde_json::from_str(&ok_str).unwrap();
        assert_eq!(ok_val["success"], json!(true));
        assert_eq!(ok_val["data"]["bvid"], json!("BV1xx411c7mD"));
        assert_eq!(ok_val.as_object().unwrap().len(), 2);

        let err = AgentError::new(ErrorCode::AuthExpired, "登录凭据已过期")
            .with_hint("请运行 biliup auth refresh 或 biliup auth login")
            .with_retryable(false);
        let err_str = render_error_json(&err).unwrap();
        let err_val: Value = serde_json::from_str(&err_str).unwrap();
        assert_eq!(err_val["success"], json!(false));
        assert_eq!(err_val["error"]["code"], json!("AUTH_EXPIRED"));
        assert_eq!(err_val["error"]["message"], json!("登录凭据已过期"));
        assert_eq!(
            err_val["error"]["hint"],
            json!("请运行 biliup auth refresh 或 biliup auth login")
        );
        assert_eq!(err_val["error"]["retryable"], json!(false));
    }

    #[test]
    fn fields_projection_works_on_objects_and_paginated_lists() {
        let obj = json!({
            "bvid": "BV1abc",
            "title": "Demo",
            "owner": {"mid": 42, "name": "UP", "face": "https://example.com/a.jpg"},
            "extra": "drop-me"
        });
        let fields = parse_fields("bvid, owner.name");
        let projected = project_fields(obj, &fields);
        assert_eq!(
            projected,
            json!({"bvid": "BV1abc", "owner": {"name": "UP"}})
        );

        let paged = serde_json::to_value(PaginatedList::new(
            vec![
                json!({"id": 1, "title": "A", "secret_note": "x"}),
                json!({"id": 2, "title": "B", "secret_note": "y"}),
            ],
            5,
            1,
            2,
        ))
        .unwrap();
        let projected_paged = project_fields(paged, &parse_fields("id,title"));
        assert_eq!(projected_paged["total"], json!(5));
        assert_eq!(projected_paged["has_more"], json!(true));
        assert_eq!(
            projected_paged["items"],
            json!([{"id": 1, "title": "A"}, {"id": 2, "title": "B"}])
        );
    }

    #[test]
    fn redaction_hides_sensitive_keys_strings_and_credential_paths() {
        let payload = json!({
            "SESSDATA": "secret_sess_123",
            "bili_jct": "csrf_xyz",
            "DedeUserID__ckMd5": "ckmd5_val",
            "access_token": "tok_abc",
            "refresh_token": "ref_def",
            "password": "my-password",
            "api_key": "sk-123456",
            "authorization": "Bearer eyJ123",
            "cookie_info": {
                "cookies": [
                    {"name": "SESSDATA", "value": "nested_sess"},
                    {"name": "DedeUserID", "value": "12345"}
                ]
            },
            "nested_cookies": [
                {"name": "bili_jct", "value": "nested_jct"},
                {"name": "DedeUserID", "value": "12345"}
            ],
            "entries": [
                {"name": "bili_jct", "value": "entry_jct"},
                {"name": "DedeUserID", "value": "12345"}
            ],
            "note": "Authorization: Bearer raw_bearer_tok; SESSDATA=inline_sess; path=/home/alice/.config/biliup/accounts/work.json",
            "win_path": "C:\\Users\\Alice\\AppData\\Roaming\\biliup\\cookies.json",
            "safe_title": "Bilibili Rust Tutorial",
            "cookie_names": ["SESSDATA", "bili_jct"]
        });

        let redacted = redact_value(payload);
        let serialized = serde_json::to_string(&redacted).unwrap();
        for leaked in [
            "secret_sess_123",
            "csrf_xyz",
            "ckmd5_val",
            "tok_abc",
            "ref_def",
            "my-password",
            "sk-123456",
            "eyJ123",
            "nested_sess",
            "nested_jct",
            "entry_jct",
            "raw_bearer_tok",
            "inline_sess",
            "/home/alice",
            "C:\\Users\\Alice",
        ] {
            assert!(
                !serialized.contains(leaked),
                "secret or path leaked: {leaked} in {serialized}"
            );
        }
        assert_eq!(redacted["safe_title"], json!("Bilibili Rust Tutorial"));
        assert_eq!(redacted["cookie_names"], json!(["SESSDATA", "bili_jct"]));
        assert_eq!(redacted["nested_cookies"], json!(REDACTED_VALUE));
        assert_eq!(redacted["entries"][0]["value"], json!(REDACTED_VALUE));
        assert_eq!(redacted["entries"][1]["value"], json!("12345"));
        assert!(redacted["note"].as_str().unwrap().contains("<config_dir>/accounts/work.json"));
        assert!(redacted["win_path"].as_str().unwrap().contains("<redacted-dir>/cookies.json"));
    }

    #[test]
    fn emit_success_and_error_support_human_quiet_json_and_jsonl() {
        let data = json!({"id": 7, "secret": "hidden_val"});

        let mut json_buf = Vec::new();
        emit_success(&mut json_buf, OutputFormat::Json, data.clone(), "Human text", None, false)
            .unwrap();
        let parsed: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(parsed["success"], json!(true));
        assert_eq!(parsed["data"]["secret"], json!(REDACTED_VALUE));

        let mut quiet_buf = Vec::new();
        emit_success(&mut quiet_buf, OutputFormat::Human, data.clone(), "Human text", None, true)
            .unwrap();
        assert!(quiet_buf.is_empty());

        let mut human_buf = Vec::new();
        emit_success(
            &mut human_buf,
            OutputFormat::Human,
            data,
            "Token SESSDATA=abc123",
            None,
            false,
        )
        .unwrap();
        let human_str = String::from_utf8(human_buf).unwrap();
        assert!(!human_str.contains("abc123"));
        assert!(human_str.contains(REDACTED_VALUE));

        let err = AgentError::auth_expired("expired access_token=tok999");
        let mut err_buf = Vec::new();
        emit_error(&mut err_buf, OutputFormat::Json, &err).unwrap();
        let err_parsed: Value = serde_json::from_slice(&err_buf).unwrap();
        assert_eq!(err_parsed["success"], json!(false));
        assert_eq!(err_parsed["error"]["code"], json!("AUTH_EXPIRED"));
        assert!(!err_parsed["error"]["message"].as_str().unwrap().contains("tok999"));
    }

    #[test]
    fn jsonl_and_stdin_json_work_and_validate_inputs() {
        let mut buf = Vec::new();
        let data = json!({
            "items": [
                {"id": 1, "title": "first", "api_key": "secret1"},
                {"id": 2, "title": "second", "api_key": "secret2"}
            ],
            "total": 2,
            "page": 1,
            "page_size": 20,
            "has_more": false
        });
        write_jsonl_value(&mut buf, data, Some(&parse_fields("id,title,api_key"))).unwrap();
        let lines: Vec<&str> = std::str::from_utf8(&buf).unwrap().lines().collect();
        assert_eq!(lines.len(), 2);
        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["id"], json!(1));
        assert_eq!(first["api_key"], json!(REDACTED_VALUE));

        // stdin-json validation
        let err_empty = read_stdin_json_from("   ".as_bytes()).unwrap_err();
        assert_eq!(err_empty.code, ErrorCode::InvalidArgument);

        let err_bad = read_stdin_json_from("{invalid".as_bytes()).unwrap_err();
        assert_eq!(err_bad.code, ErrorCode::InvalidArgument);

        let err_arr = read_stdin_json_from("[1,2,3]".as_bytes()).unwrap_err();
        assert_eq!(err_arr.code, ErrorCode::InvalidArgument);

        let parsed = read_stdin_json_from(r#"{"title":"New","nested":{"a":2}}"#.as_bytes()).unwrap();
        let mut base = json!({"title":"Old","tid":171,"nested":{"a":1,"b":3}});
        merge_json_params(&mut base, &parsed);
        assert_eq!(base, json!({"title":"New","tid":171,"nested":{"a":2,"b":3}}));
    }

    #[test]
    fn list_query_args_pagination_and_filters() {
        let query = ListQueryArgs {
            page: Some(2),
            page_size: Some(2),
            sort: Some("id".into()),
            order: Some(SortOrder::Desc),
            filter: vec!["status=ok".into(), "tag=rust".into()],
        };
        assert_eq!(
            query.parsed_filters().unwrap(),
            vec![
                ("status".to_string(), "ok".to_string()),
                ("tag".to_string(), "rust".to_string()),
            ]
        );
        let paged = PaginatedList::from_all(vec![10, 20, 30, 40, 50], &query).unwrap();
        assert_eq!(paged.items, vec![30, 40]);
        assert_eq!(paged.total, 5);
        assert!(paged.has_more);

        let bad_page = ListQueryArgs {
            page: Some(0),
            ..Default::default()
        };
        assert_eq!(
            bad_page.effective_page().unwrap_err().code,
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn redaction_handles_multiple_empty_case_insensitive_csrf_apikey_and_url_userinfo() {
        let multi = redact_str(
            "SESSDATA=first_s; SESSDATA=second_s; sessdata=; SESSDATA=real_s; \
             Bearer tok1; bearer tok2; csrf=csrf_a&csrf_token=csrf_b&ok=1; \
             API_KEY=key_a; apikey=key_b; \
             https://alice:pass123@example.com/hook rtmp://user:streamkey@live.example.com/app",
        );
        for secret in [
            "first_s",
            "second_s",
            "real_s",
            "tok1",
            "tok2",
            "csrf_a",
            "csrf_b",
            "key_a",
            "key_b",
            "pass123",
            "streamkey",
        ] {
            assert!(
                !multi.contains(secret),
                "secret '{secret}' leaked in: {multi}"
            );
        }
        assert!(multi.contains("ok=1"));
        assert!(multi.contains("https://alice:[REDACTED]@example.com/hook"));
        assert!(multi.contains("rtmp://user:[REDACTED]@live.example.com/app"));

        // Cookie `{name, value}` object redaction including csrf_token
        let cookie_obj = redact_value(json!([
            {"name": "SESSDATA", "value": "val_sess"},
            {"name": "csrf_token", "value": "val_csrf"},
            {"name": "DedeUserID", "value": "99999"}
        ]));
        assert_eq!(cookie_obj[0]["value"], json!(REDACTED_VALUE));
        assert_eq!(cookie_obj[1]["value"], json!(REDACTED_VALUE));
        assert_eq!(cookie_obj[2]["value"], json!("99999"));
    }
}
