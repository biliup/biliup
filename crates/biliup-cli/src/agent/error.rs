//! Structured error codes, semantic error mappings, and stable exit codes
//! for agent-first CLI execution (Issue #1963, Part 1.2).

use crate::agent::protocol::redact_str;
use crate::server::errors::AppError;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Exit code for successful command execution.
pub const EXIT_SUCCESS: i32 = 0;

/// Stable machine-readable error codes serialized as `SCREAMING_SNAKE_CASE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    InvalidArgument,
    MissingInput,
    InteractionRequired,
    AuthRequired,
    AuthExpired,
    PermissionDenied,
    ReadOnlyMode,
    ConfirmationRequired,
    NotFound,
    RateLimited,
    NetworkError,
    UpstreamError,
    Timeout,
    Conflict,
    DuplicateSubmission,
    UnsupportedPlatform,
    InternalError,
}

impl ErrorCode {
    /// Canonical `SCREAMING_SNAKE_CASE` string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "INVALID_ARGUMENT",
            Self::MissingInput => "MISSING_INPUT",
            Self::InteractionRequired => "INTERACTION_REQUIRED",
            Self::AuthRequired => "AUTH_REQUIRED",
            Self::AuthExpired => "AUTH_EXPIRED",
            Self::PermissionDenied => "PERMISSION_DENIED",
            Self::ReadOnlyMode => "READ_ONLY_MODE",
            Self::ConfirmationRequired => "CONFIRMATION_REQUIRED",
            Self::NotFound => "NOT_FOUND",
            Self::RateLimited => "RATE_LIMITED",
            Self::NetworkError => "NETWORK_ERROR",
            Self::UpstreamError => "UPSTREAM_ERROR",
            Self::Timeout => "TIMEOUT",
            Self::Conflict => "CONFLICT",
            Self::DuplicateSubmission => "DUPLICATE_SUBMISSION",
            Self::UnsupportedPlatform => "UNSUPPORTED_PLATFORM",
            Self::InternalError => "INTERNAL_ERROR",
        }
    }

    /// Stable CLI process exit code grouped by failure category:
    /// - `0`: success (`EXIT_SUCCESS`)
    /// - `1`: internal error
    /// - `2`: invalid arguments / missing input / interactive prompt required / unsupported platform
    /// - `3`: authentication missing or expired
    /// - `4`: permission denied / read-only mode / confirmation required
    /// - `5`: target resource not found
    /// - `6`: retryable network / rate-limit / timeout / upstream error
    /// - `7`: conflict / duplicate submission
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::InvalidArgument
            | Self::MissingInput
            | Self::InteractionRequired
            | Self::UnsupportedPlatform => 2,
            Self::AuthRequired | Self::AuthExpired => 3,
            Self::PermissionDenied | Self::ReadOnlyMode | Self::ConfirmationRequired => 4,
            Self::NotFound => 5,
            Self::RateLimited | Self::NetworkError | Self::UpstreamError | Self::Timeout => 6,
            Self::Conflict | Self::DuplicateSubmission => 7,
            Self::InternalError => 1,
        }
    }

    /// Parses an explicit bracketed error code prefix like `[READ_ONLY_MODE] ...`
    /// emitted by `CreatorContext` or `AgentExtError::Display`.
    pub fn parse_code_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "INVALID_ARGUMENT" => Some(Self::InvalidArgument),
            "MISSING_INPUT" => Some(Self::MissingInput),
            "INTERACTION_REQUIRED" => Some(Self::InteractionRequired),
            "AUTH_REQUIRED" => Some(Self::AuthRequired),
            "AUTH_EXPIRED" => Some(Self::AuthExpired),
            "PERMISSION_DENIED" => Some(Self::PermissionDenied),
            "READ_ONLY_MODE" => Some(Self::ReadOnlyMode),
            "CONFIRMATION_REQUIRED" => Some(Self::ConfirmationRequired),
            "NOT_FOUND" => Some(Self::NotFound),
            "RATE_LIMITED" => Some(Self::RateLimited),
            "NETWORK_ERROR" => Some(Self::NetworkError),
            "UPSTREAM_ERROR" => Some(Self::UpstreamError),
            "TIMEOUT" => Some(Self::Timeout),
            "CONFLICT" => Some(Self::Conflict),
            "DUPLICATE_SUBMISSION" => Some(Self::DuplicateSubmission),
            "UNSUPPORTED_PLATFORM" => Some(Self::UnsupportedPlatform),
            "INTERNAL_ERROR" => Some(Self::InternalError),
            _ => None,
        }
    }

    /// Whether failures of this code are retryable by default.
    pub const fn default_retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::NetworkError | Self::UpstreamError | Self::Timeout
        )
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured agent error payload serialized inside `{"success":false,"error":...}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    pub retryable: bool,
}

/// Convenience result alias for agent-layer operations.
pub type AgentResult<T> = Result<T, AgentError>;

impl AgentError {
    /// Creates an `AgentError` with default retryability and redacted message.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: redact_str(&message.into()),
            hint: None,
            retryable: code.default_retryable(),
        }
    }

    /// Attaches an actionable recovery hint (automatically redacted).
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        let redacted = redact_str(&hint.into());
        if !redacted.trim().is_empty() {
            self.hint = Some(redacted);
        }
        self
    }

    /// Overrides whether the caller may safely retry the command.
    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    /// Stable process exit code for this error.
    pub const fn exit_code(&self) -> i32 {
        self.code.exit_code()
    }

    /// Returns a copy guaranteed to have both `message` and `hint` redacted.
    pub fn redacted(&self) -> Self {
        Self {
            code: self.code,
            message: redact_str(&self.message),
            hint: self.hint.as_deref().map(redact_str),
            retryable: self.retryable,
        }
    }

    /// Bridges into `error_stack::Report<AppError>` for legacy callers.
    pub fn into_app_report(self) -> error_stack::Report<AppError> {
        let msg = self.to_string();
        error_stack::Report::new(self).change_context(AppError::Custom(msg))
    }

    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidArgument, message)
            .with_hint("Run `biliup schema <command>` or `--help` to check parameter requirements.")
    }

    pub fn missing_input(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::MissingInput, message)
            .with_hint("Provide the required arguments or pass structured JSON via `--stdin-json`.")
    }

    pub fn interaction_required(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InteractionRequired, message)
            .with_hint("Run in an interactive terminal or supply explicit non-interactive flags.")
    }

    pub fn auth_required(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::AuthRequired, message)
            .with_hint("Run `biliup auth login` or `biliup auth import <cookies.json>` first.")
    }

    pub fn auth_expired(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::AuthExpired, message)
            .with_hint("Run `biliup auth refresh` or `biliup auth login` to renew credentials.")
    }

    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::PermissionDenied, message)
            .with_hint("Check account/filesystem permissions or switch to an authorized account.")
    }

    pub fn read_only_mode(action: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::ReadOnlyMode,
            format!("Write operation '{}' is blocked in --read-only mode", action.into()),
        )
        .with_hint("Remove `--read-only` to allow mutating operations, or use `--dry-run` to preview.")
    }

    pub fn confirmation_required(action: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::ConfirmationRequired,
            format!(
                "High-risk operation '{}' requires explicit confirmation in non-interactive mode",
                action.into()
            ),
        )
        .with_hint("Preview with `--dry-run`, then re-run with `--yes` to confirm execution.")
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::RateLimited, message)
            .with_retryable(true)
            .with_hint("Wait briefly and retry with exponential backoff.")
    }

    pub fn network_error(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NetworkError, message)
            .with_retryable(true)
            .with_hint("Check network/proxy connectivity and retry.")
    }

    pub fn upstream_error(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::UpstreamError, message)
            .with_retryable(true)
            .with_hint("Upstream service returned an error; retry later if transient.")
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Timeout, message)
            .with_retryable(true)
            .with_hint("Increase `--timeout` or check network latency and retry.")
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }

    pub fn duplicate_submission(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::DuplicateSubmission, message)
            .with_hint("Pass `--force` only if you intentionally want to submit a duplicate archive.")
    }

    pub fn unsupported_platform(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::UnsupportedPlatform, message)
            .with_hint("Verify the URL or platform is supported by this version of biliup.")
    }

    pub fn internal_error(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InternalError, message)
    }

    /// Maps common Bilibili API business error codes into semantic `AgentError`s.
    pub fn from_bilibili_code(code: i64, message: impl Into<String>) -> Self {
        let msg = message.into();
        let detail = if msg.trim().is_empty() {
            format!("Bilibili API returned error code {code}")
        } else {
            format!("Bilibili API error ({code}): {msg}")
        };
        match code {
            -101 => Self::auth_required(detail),
            -111 | -102 | 86038 => Self::auth_expired(detail),
            -403 | 21015 | 21017 => Self::permission_denied(detail),
            -404 | 62002 | 21014 => Self::not_found(detail),
            -412 | -352 | -509 | 601 | 21007 | 21070 => Self::rate_limited(detail),
            -400 => Self::invalid_argument(detail),
            -599..=-500 => Self::upstream_error(detail),
            _ => Self::upstream_error(detail).with_retryable(false),
        }
    }

    /// Heuristic mapping from an unstructured error message (with first-class support
    /// for explicit `[ERROR_CODE]` prefixes emitted by `CreatorContext` and `AgentExtError`).
    pub fn from_message(message: impl Into<String>) -> Self {
        let raw = redact_str(&message.into());
        let trimmed = raw.trim();

        // 1. Exact bracketed prefix `[ERROR_CODE] message (hint: ...)`
        if let Some(after_open) = trimmed.strip_prefix('[')
            && let Some((code_token, rest)) = after_open.split_once(']')
            && let Some(code) = ErrorCode::parse_code_str(code_token)
        {
            let rest = rest.trim();
            let (body, parsed_hint) = if let Some(idx) = rest.rfind(" (hint: ")
                && rest.ends_with(')')
            {
                (
                    rest[..idx].trim(),
                    Some(rest[idx + " (hint: ".len()..rest.len() - 1].trim()),
                )
            } else {
                (rest, None)
            };
            let mut err = Self::new(code, if body.is_empty() { trimmed } else { body });
            if let Some(h) = parsed_hint
                && !h.is_empty()
            {
                err = err.with_hint(h);
            } else {
                err = match code {
                    ErrorCode::ReadOnlyMode => err.with_hint(
                        "Remove `--read-only` to allow mutating operations, or use `--dry-run` to preview.",
                    ),
                    ErrorCode::ConfirmationRequired => err.with_hint(
                        "Preview with `--dry-run`, then re-run with `--yes` to confirm execution.",
                    ),
                    ErrorCode::AuthRequired => err.with_hint(
                        "Run `biliup auth login` or `biliup auth import <cookies.json>` first.",
                    ),
                    ErrorCode::AuthExpired => err.with_hint(
                        "Run `biliup auth refresh` or `biliup auth login` to renew credentials.",
                    ),
                    ErrorCode::DuplicateSubmission => err.with_hint(
                        "Pass `--force` only if you intentionally want to submit a duplicate archive.",
                    ),
                    _ => err,
                };
            }
            return err;
        }

        let lower = raw.to_ascii_lowercase();
        if lower.contains("read-only") || lower.contains("read_only") || raw.contains("只读模式") {
            return Self::new(ErrorCode::ReadOnlyMode, raw).with_hint(
                "Remove `--read-only` to allow mutating operations, or use `--dry-run` to preview.",
            );
        }
        if lower.contains("confirmation required")
            || lower.contains("confirmation_required")
            || (lower.contains("confirm") && lower.contains("--yes"))
            || (raw.contains("确认") && lower.contains("--yes"))
        {
            return Self::new(ErrorCode::ConfirmationRequired, raw).with_hint(
                "Preview with `--dry-run`, then re-run with `--yes` to confirm execution.",
            );
        }
        if lower.contains("timed out") || lower.contains("timeout") || raw.contains("超时") {
            return Self::timeout(raw);
        }
        if lower.contains("rate limit")
            || lower.contains("too many requests")
            || contains_http_status(&lower, "429", "too many")
            || contains_bili_error_code(&lower, "-412")
            || contains_bili_error_code(&lower, "-352")
            || contains_bili_error_code(&lower, "-509")
            || raw.contains("风控")
            || lower.contains("上传过快")
        {
            return Self::rate_limited(raw);
        }
        if lower.contains("expired")
            || contains_bili_error_code(&lower, "-111")
            || lower.contains("csrf")
            || lower.contains("refresh_token")
            || raw.contains("登录态已失效")
        {
            return Self::auth_expired(raw);
        }
        if lower.contains("open cookies file")
            || lower.contains("unauthorized")
            || contains_http_status(&lower, "401", "unauthorized")
            || contains_bili_error_code(&lower, "-101")
            || lower.contains("not logged in")
            || raw.contains("未登录")
            || raw.contains("未找到登录凭据")
            || raw.contains("需要登录")
            || (lower.contains("cookie") && (lower.contains("not found") || lower.contains("missing")))
        {
            return Self::auth_required(raw);
        }
        if lower.contains("permission denied")
            || lower.contains("forbidden")
            || contains_http_status(&lower, "403", "forbidden")
            || contains_bili_error_code(&lower, "-403")
            || raw.contains("无权限")
        {
            return Self::permission_denied(raw);
        }
        if lower.contains("not found")
            || lower.contains("no such file")
            || contains_http_status(&lower, "404", "not found")
            || contains_bili_error_code(&lower, "-404")
            || raw.contains("不存在")
            || raw.contains("没有找到")
        {
            return Self::not_found(raw);
        }
        if lower.contains("duplicate") || lower.contains("重复投稿") {
            return Self::duplicate_submission(raw);
        }
        if lower.contains("already exists")
            || lower.contains("conflict")
            || contains_http_status(&lower, "409", "conflict")
            || raw.contains("已存在")
        {
            return Self::conflict(raw);
        }
        if lower.contains("unsupported platform")
            || lower.contains("not supported url")
            || raw.contains("未启用多机")
        {
            return Self::unsupported_platform(raw);
        }
        if lower.contains("connection refused")
            || lower.contains("dns")
            || lower.contains("network")
            || lower.contains("connect")
        {
            return Self::network_error(raw);
        }
        if lower.contains("invalid")
            || lower.contains("parse")
            || lower.contains("syntax")
            || raw.contains("无效的")
            || raw.contains("参数错误")
        {
            return Self::invalid_argument(raw);
        }
        Self::internal_error(raw)
    }

    fn from_http_status_code(code: u16, msg: String) -> Self {
        match code {
            400 | 422 => Self::invalid_argument(msg),
            401 => Self::auth_required(msg),
            403 => Self::permission_denied(msg),
            404 => Self::not_found(msg),
            408 | 504 => Self::timeout(msg),
            409 => Self::conflict(msg),
            429 => Self::rate_limited(msg),
            500..=599 => Self::upstream_error(msg),
            _ => Self::upstream_error(msg).with_retryable(false),
        }
    }

    fn from_reqwest_error_ref(req_err: &reqwest::Error) -> Self {
        let msg = format_reqwest_error_without_url(req_err);
        if req_err.is_timeout() {
            return Self::timeout(msg);
        }
        if let Some(status) = req_err.status() {
            let code = status.as_u16();
            return Self::from_http_status_code(code, format!("HTTP {code}: {msg}"));
        }
        if req_err.is_connect() || req_err.is_request() || req_err.is_body() {
            return Self::network_error(msg);
        }
        if req_err.is_decode() {
            return Self::upstream_error(msg).with_retryable(false);
        }
        Self::network_error(msg)
    }
}

fn contains_token_with_boundary(haystack: &str, needle: &str) -> bool {
    let mut start = 0;
    while let Some(idx) = haystack[start..].find(needle) {
        let abs = start + idx;
        let before_ok = abs == 0
            || !haystack[..abs]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
        let end = abs + needle.len();
        let after_ok = end == haystack.len()
            || !haystack[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        start = abs + needle.len();
    }
    false
}

fn contains_http_status(lower: &str, code: &str, phrase: &str) -> bool {
    let patterns = [
        format!("http {code}"),
        format!("http/{code}"),
        format!("status {code}"),
        format!("status: {code}"),
        format!("status={code}"),
        format!("status code {code}"),
        format!("code {code}"),
        format!("code: {code}"),
        format!("code={code}"),
        format!("{code} {phrase}"),
    ];
    patterns
        .iter()
        .any(|p| contains_token_with_boundary(lower, p))
}

fn contains_bili_error_code(lower: &str, code: &str) -> bool {
    let patterns = [
        format!("code {code}"),
        format!("code: {code}"),
        format!("code={code}"),
        format!("({code})"),
        format!("error {code}"),
        format!("error: {code}"),
    ];
    if patterns
        .iter()
        .any(|p| contains_token_with_boundary(lower, p))
    {
        return true;
    }
    let mut start = 0;
    while let Some(idx) = lower[start..].find(code) {
        let abs = start + idx;
        let before_ok = abs == 0
            || lower[..abs]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_whitespace() || matches!(c, '(' | '[' | ':' | '=' | ','));
        let end = abs + code.len();
        let after_ok = end == lower.len()
            || !lower[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '-');
        if before_ok && after_ok {
            return true;
        }
        start = abs + code.len();
    }
    false
}

fn format_reqwest_error_without_url(req_err: &reqwest::Error) -> String {
    let raw = req_err.to_string();
    let stripped = if let Some(url) = req_err.url() {
        let needle = format!(" for url ({url})");
        raw.replace(&needle, "")
    } else {
        raw
    };
    redact_str(&stripped)
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)?;
        if let Some(hint) = &self.hint {
            write!(f, " (hint: {hint})")?;
        }
        Ok(())
    }
}

impl std::error::Error for AgentError {}

impl From<std::io::Error> for AgentError {
    fn from(err: std::io::Error) -> Self {
        use std::io::ErrorKind;
        let msg = err.to_string();
        match err.kind() {
            ErrorKind::NotFound => Self::not_found(msg),
            ErrorKind::PermissionDenied => Self::permission_denied(msg),
            ErrorKind::AlreadyExists => Self::conflict(msg),
            ErrorKind::TimedOut => Self::timeout(msg),
            ErrorKind::InvalidInput | ErrorKind::InvalidData => Self::invalid_argument(msg),
            ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::NotConnected
            | ErrorKind::BrokenPipe
            | ErrorKind::AddrNotAvailable => Self::network_error(msg),
            _ => Self::internal_error(msg),
        }
    }
}

impl From<reqwest::Error> for AgentError {
    fn from(err: reqwest::Error) -> Self {
        let stripped = err.without_url();
        if stripped.is_timeout() {
            return Self::timeout(stripped.to_string());
        }
        if let Some(status) = stripped.status() {
            let code = status.as_u16();
            let msg = format!("HTTP {code}: {stripped}");
            return Self::from_http_status_code(code, msg);
        }
        if stripped.is_connect() || stripped.is_request() || stripped.is_body() {
            return Self::network_error(stripped.to_string());
        }
        if stripped.is_decode() {
            return Self::upstream_error(stripped.to_string()).with_retryable(false);
        }
        Self::network_error(stripped.to_string())
    }
}

impl From<serde_json::Error> for AgentError {
    fn from(err: serde_json::Error) -> Self {
        Self::invalid_argument(format!("JSON error: {err}"))
    }
}

impl From<serde_yaml::Error> for AgentError {
    fn from(err: serde_yaml::Error) -> Self {
        Self::invalid_argument(format!("YAML error: {err}"))
    }
}

impl From<toml::de::Error> for AgentError {
    fn from(err: toml::de::Error) -> Self {
        Self::invalid_argument(format!("TOML error: {err}"))
    }
}

impl From<url::ParseError> for AgentError {
    fn from(err: url::ParseError) -> Self {
        Self::invalid_argument(format!("Invalid URL: {err}"))
    }
}

impl From<clap::Error> for AgentError {
    fn from(err: clap::Error) -> Self {
        Self::invalid_argument(err.to_string())
    }
}

impl From<biliup::error::Kind> for AgentError {
    fn from(err: biliup::error::Kind) -> Self {
        use biliup::error::Kind;
        match err {
            Kind::IO(io_err) => Self::from(io_err),
            Kind::Reqwest(req_err) => Self::from(req_err),
            Kind::ReqwestMiddleware(mw_err) => {
                let cleaned = Kind::ReqwestMiddleware(mw_err.without_url());
                let is_transient = cleaned.is_transient();
                let raw = cleaned.to_string();
                let lower = raw.to_ascii_lowercase();
                if lower.contains("timeout") || lower.contains("timed out") {
                    Self::timeout(raw)
                } else if is_transient {
                    Self::network_error(raw)
                } else {
                    Self::from_message(raw)
                }
            }
            Kind::SerdeJson(e) => Self::from(e),
            Kind::SerdeYaml(e) => Self::from(e),
            Kind::SerdeUrl(e) => Self::invalid_argument(format!("URL encoding error: {e}")),
            Kind::InvalidHeaderName(e) => {
                Self::invalid_argument(format!("Invalid HTTP header name: {e}"))
            }
            Kind::InvalidHeaderValue(e) => {
                Self::invalid_argument(format!("Invalid HTTP header value: {e}"))
            }
            Kind::NeedRecaptcha(_) => Self::interaction_required(
                "Bilibili login requires interactive captcha verification",
            ),
            Kind::RateLimit { code, message } => {
                Self::rate_limited(format!("Rate limited (code {code}): {message}"))
            }
            Kind::Custom(msg) => Self::from_message(msg),
        }
    }
}

impl From<biliup::bilibili_api::BiliApiError> for AgentError {
    fn from(err: biliup::bilibili_api::BiliApiError) -> Self {
        use biliup::bilibili_api::BiliApiError;
        match err {
            BiliApiError::NotLoggedIn { code, message } => {
                let detail = format!("Bilibili API error ({code}): {message}");
                if matches!(code, -111 | -102 | 86038) {
                    Self::auth_expired(detail)
                } else {
                    Self::auth_required(detail)
                }
            }
            BiliApiError::NotFound { code, message } => {
                Self::not_found(format!("Bilibili API error ({code}): {message}"))
            }
            BiliApiError::RiskControl { code, message } => {
                Self::rate_limited(format!("Bilibili API error ({code}): {message}"))
            }
            BiliApiError::PermissionDenied { code, message } => {
                Self::permission_denied(format!("Bilibili API error ({code}): {message}"))
            }
            BiliApiError::InvalidInput(msg) => Self::invalid_argument(msg),
            BiliApiError::Api { code, message } => Self::from_bilibili_code(code, message),
            BiliApiError::Http(req_err) => Self::from(req_err),
            BiliApiError::Json(json_err) => Self::from(json_err),
            BiliApiError::Io(io_err) => Self::from(io_err),
            BiliApiError::Url(url_err) => Self::from(url_err),
            BiliApiError::Custom(msg) => Self::from_message(msg),
        }
    }
}

impl From<crate::agent_ext::AgentExtError> for AgentError {
    fn from(err: crate::agent_ext::AgentExtError) -> Self {
        let code = ErrorCode::parse_code_str(&err.code).unwrap_or(ErrorCode::InternalError);
        let mut out = Self::new(code, err.message).with_retryable(err.retryable);
        if let Some(hint) = err.hint {
            out = out.with_hint(hint);
        }
        out
    }
}

impl From<AppError> for AgentError {
    fn from(err: AppError) -> Self {
        match err {
            AppError::Unknown => Self::internal_error("Unknown application error"),
            AppError::Custom(msg) => Self::from_message(msg),
        }
    }
}

impl From<error_stack::Report<AppError>> for AgentError {
    fn from(report: error_stack::Report<AppError>) -> Self {
        if let Some(agent_err) = report.downcast_ref::<AgentError>() {
            return agent_err.redacted();
        }
        if let Some(ext_err) = report.downcast_ref::<crate::agent_ext::AgentExtError>() {
            return Self::from(ext_err.clone());
        }
        if let Some(bili_err) = report.downcast_ref::<biliup::bilibili_api::BiliApiError>() {
            return match bili_err {
                biliup::bilibili_api::BiliApiError::NotLoggedIn { code, message } => {
                    let detail = format!("Bilibili API error ({code}): {message}");
                    if matches!(*code, -111 | -102 | 86038) {
                        Self::auth_expired(detail)
                    } else {
                        Self::auth_required(detail)
                    }
                }
                biliup::bilibili_api::BiliApiError::NotFound { code, message } => {
                    Self::not_found(format!("Bilibili API error ({code}): {message}"))
                }
                biliup::bilibili_api::BiliApiError::RiskControl { code, message } => {
                    Self::rate_limited(format!("Bilibili API error ({code}): {message}"))
                }
                biliup::bilibili_api::BiliApiError::PermissionDenied { code, message } => {
                    Self::permission_denied(format!("Bilibili API error ({code}): {message}"))
                }
                biliup::bilibili_api::BiliApiError::InvalidInput(msg) => {
                    Self::invalid_argument(msg.clone())
                }
                biliup::bilibili_api::BiliApiError::Api { code, message } => {
                    Self::from_bilibili_code(*code, message.clone())
                }
                other => Self::from_message(other.to_string()),
            };
        }
        if let Some(AppError::Custom(msg)) = report.downcast_ref::<AppError>() {
            let trimmed = msg.trim();
            if trimmed.starts_with('[') || trimmed.to_ascii_lowercase().contains("open cookies file") {
                return Self::from_message(msg.clone());
            }
        }
        if let Some(io_err) = report.downcast_ref::<std::io::Error>() {
            return Self::from(std::io::Error::new(io_err.kind(), io_err.to_string()));
        }
        if let Some(json_err) = report.downcast_ref::<serde_json::Error>() {
            return Self::invalid_argument(format!("JSON error: {json_err}"));
        }
        if let Some(kind) = report.downcast_ref::<biliup::error::Kind>() {
            return match kind {
                biliup::error::Kind::Reqwest(req_err) => Self::from_reqwest_error_ref(req_err),
                biliup::error::Kind::RateLimit { code, message } => {
                    Self::rate_limited(format!("Rate limited (code {code}): {message}"))
                }
                biliup::error::Kind::NeedRecaptcha(_) => Self::interaction_required(
                    "Bilibili login requires interactive captcha verification",
                ),
                other if other.is_transient() => Self::network_error(other.to_string()),
                other => Self::from_message(other.to_string()),
            };
        }
        if let Some(req_err) = report.downcast_ref::<reqwest::Error>() {
            return Self::from_reqwest_error_ref(req_err);
        }
        if let Some(AppError::Custom(msg)) = report.downcast_ref::<AppError>() {
            return Self::from_message(msg.clone());
        }
        Self::from_message(format!("{report}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_serialize_as_screaming_snake_case_with_stable_exit_codes() {
        let cases = [
            (ErrorCode::InvalidArgument, "INVALID_ARGUMENT", 2),
            (ErrorCode::MissingInput, "MISSING_INPUT", 2),
            (ErrorCode::InteractionRequired, "INTERACTION_REQUIRED", 2),
            (ErrorCode::UnsupportedPlatform, "UNSUPPORTED_PLATFORM", 2),
            (ErrorCode::AuthRequired, "AUTH_REQUIRED", 3),
            (ErrorCode::AuthExpired, "AUTH_EXPIRED", 3),
            (ErrorCode::PermissionDenied, "PERMISSION_DENIED", 4),
            (ErrorCode::ReadOnlyMode, "READ_ONLY_MODE", 4),
            (ErrorCode::ConfirmationRequired, "CONFIRMATION_REQUIRED", 4),
            (ErrorCode::NotFound, "NOT_FOUND", 5),
            (ErrorCode::RateLimited, "RATE_LIMITED", 6),
            (ErrorCode::NetworkError, "NETWORK_ERROR", 6),
            (ErrorCode::UpstreamError, "UPSTREAM_ERROR", 6),
            (ErrorCode::Timeout, "TIMEOUT", 6),
            (ErrorCode::Conflict, "CONFLICT", 7),
            (ErrorCode::DuplicateSubmission, "DUPLICATE_SUBMISSION", 7),
            (ErrorCode::InternalError, "INTERNAL_ERROR", 1),
        ];

        for (code, expected_str, expected_exit) in cases {
            assert_eq!(code.as_str(), expected_str);
            assert_eq!(serde_json::to_string(&code).unwrap(), format!("\"{expected_str}\""));
            assert_eq!(code.exit_code(), expected_exit);
            let err = AgentError::new(code, "boom");
            assert_eq!(err.exit_code(), expected_exit);
        }
        assert_eq!(EXIT_SUCCESS, 0);
    }

    #[test]
    fn semantic_mappings_cover_io_json_biliup_and_app_errors() {
        let io_nf = AgentError::from(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"));
        assert_eq!(io_nf.code, ErrorCode::NotFound);
        assert_eq!(io_nf.exit_code(), 5);

        let io_perm = AgentError::from(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        ));
        assert_eq!(io_perm.code, ErrorCode::PermissionDenied);
        assert_eq!(io_perm.exit_code(), 4);

        let json_err: serde_json::Error = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        let mapped_json = AgentError::from(json_err);
        assert_eq!(mapped_json.code, ErrorCode::InvalidArgument);
        assert_eq!(mapped_json.exit_code(), 2);

        let rate_err = AgentError::from(biliup::error::Kind::RateLimit {
            code: 601,
            message: "上传过快".into(),
        });
        assert_eq!(rate_err.code, ErrorCode::RateLimited);
        assert!(rate_err.retryable);
        assert_eq!(rate_err.exit_code(), 6);

        let bili_auth = AgentError::from_bilibili_code(-101, "账号未登录");
        assert_eq!(bili_auth.code, ErrorCode::AuthRequired);
        assert_eq!(bili_auth.exit_code(), 3);

        let bili_csrf = AgentError::from_bilibili_code(-111, "csrf 校验失败");
        assert_eq!(bili_csrf.code, ErrorCode::AuthExpired);

        let app_report = AgentError::read_only_mode("auth logout").into_app_report();
        let round_trip = AgentError::from(app_report);
        assert_eq!(round_trip.code, ErrorCode::ReadOnlyMode);
        assert_eq!(round_trip.exit_code(), 4);
    }

    #[test]
    fn maps_bili_api_ext_and_prefixed_creator_errors_accurately() {
        use biliup::bilibili_api::BiliApiError;

        let e_auth = AgentError::from(BiliApiError::NotLoggedIn {
            code: -101,
            message: "未登录".into(),
        });
        assert_eq!(e_auth.code, ErrorCode::AuthRequired);
        assert_eq!(e_auth.exit_code(), 3);

        let e_csrf = AgentError::from(BiliApiError::NotLoggedIn {
            code: -111,
            message: "csrf error".into(),
        });
        assert_eq!(e_csrf.code, ErrorCode::AuthExpired);
        assert_eq!(e_csrf.exit_code(), 3);

        let e_risk = AgentError::from(BiliApiError::RiskControl {
            code: -412,
            message: "blocked".into(),
        });
        assert_eq!(e_risk.code, ErrorCode::RateLimited);
        assert!(e_risk.retryable);
        assert_eq!(e_risk.exit_code(), 6);

        let e_nf = AgentError::from(BiliApiError::NotFound {
            code: -404,
            message: "missing".into(),
        });
        assert_eq!(e_nf.code, ErrorCode::NotFound);
        assert_eq!(e_nf.exit_code(), 5);

        let e_perm = AgentError::from(BiliApiError::PermissionDenied {
            code: -403,
            message: "forbidden".into(),
        });
        assert_eq!(e_perm.code, ErrorCode::PermissionDenied);
        assert_eq!(e_perm.exit_code(), 4);

        let ext = crate::agent_ext::AgentExtError::confirmation_required(
            "needs approval",
            "pass --yes",
        );
        let mapped_ext = AgentError::from(ext);
        assert_eq!(mapped_ext.code, ErrorCode::ConfirmationRequired);
        assert_eq!(mapped_ext.exit_code(), 4);
        assert_eq!(mapped_ext.hint.as_deref(), Some("pass --yes"));

        let ro_report = error_stack::Report::new(AppError::Custom(
            "[READ_ONLY_MODE] 当前处于只读模式，禁止写操作".into(),
        ));
        let ro_err = AgentError::from(ro_report);
        assert_eq!(ro_err.code, ErrorCode::ReadOnlyMode);
        assert_eq!(ro_err.exit_code(), 4);
        assert!(!ro_err.message.starts_with("[READ_ONLY_MODE]"));

        let conf_report = error_stack::Report::new(AppError::Custom(
            "[CONFIRMATION_REQUIRED] 高风险操作需要 --yes".into(),
        ));
        assert_eq!(
            AgentError::from(conf_report).code,
            ErrorCode::ConfirmationRequired
        );

        let nf_report = error_stack::Report::new(AppError::Custom(
            "[NOT_FOUND] 配置项 foo 不存在".into(),
        ));
        assert_eq!(AgentError::from(nf_report).code, ErrorCode::NotFound);

        let conflict_report = error_stack::Report::new(AppError::Custom(
            "[CONFLICT] 模板已存在".into(),
        ));
        let conflict_err = AgentError::from(conflict_report);
        assert_eq!(conflict_err.code, ErrorCode::Conflict);
        assert_eq!(conflict_err.exit_code(), 7);

        let missing_cookie = error_stack::Report::new(biliup::error::Kind::IO(
            std::io::Error::new(std::io::ErrorKind::NotFound, "no file"),
        ))
        .change_context(AppError::Custom("open cookies file: cookies.json".into()));
        let cookie_err = AgentError::from(missing_cookie);
        assert_eq!(cookie_err.code, ErrorCode::AuthRequired);
        assert_eq!(cookie_err.exit_code(), 3);
    }

    #[test]
    fn error_messages_auto_redact_secrets() {
        let err = AgentError::auth_expired(
            "failed with SESSDATA=super_secret_sess; bili_jct=csrf_secret_123",
        );
        assert!(!err.message.contains("super_secret_sess"));
        assert!(!err.message.contains("csrf_secret_123"));
        assert!(err.message.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn reqwest_errors_map_semantically_and_strip_secret_urls() {
        let app = axum::Router::new()
            .route("/401", axum::routing::get(|| async { axum::http::StatusCode::UNAUTHORIZED }))
            .route("/429", axum::routing::get(|| async { axum::http::StatusCode::TOO_MANY_REQUESTS }))
            .route("/503", axum::routing::get(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }))
            .route(
                "/slow",
                axum::routing::get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    axum::http::StatusCode::OK
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();

        let e401 = client
            .get(format!("http://{addr}/401?access_key=secret_q_1"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap_err();
        let a401 = AgentError::from(e401);
        assert_eq!(a401.code, ErrorCode::AuthRequired);
        assert!(!a401.message.contains("secret_q_1"));

        let e429 = client
            .get(format!("http://{addr}/429"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap_err();
        let a429 = AgentError::from(e429);
        assert_eq!(a429.code, ErrorCode::RateLimited);
        assert!(a429.retryable);

        let e503 = client
            .get(format!("http://{addr}/503"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap_err();
        let a503 = AgentError::from(e503);
        assert_eq!(a503.code, ErrorCode::UpstreamError);
        assert!(a503.retryable);

        let e_to = client
            .get(format!("http://{addr}/slow"))
            .timeout(std::time::Duration::from_millis(50))
            .send()
            .await
            .unwrap_err();
        let a_to = AgentError::from(e_to);
        assert_eq!(a_to.code, ErrorCode::Timeout);
        assert!(a_to.retryable);

        server.abort();
    }

    #[test]
    fn from_message_does_not_misclassify_bare_business_numbers_as_http_status() {
        // Regression test: episode 4291 contains "429", room 14030 contains "403", port 14040 contains "404"
        let ep_err = AgentError::from_message("episode 4291 不在这个小节里");
        assert_ne!(ep_err.code, ErrorCode::RateLimited);
        assert!(!ep_err.retryable);

        let room_err = AgentError::from_message("invalid room 14030");
        assert_eq!(room_err.code, ErrorCode::InvalidArgument);

        let port_err = AgentError::from_message("invalid port 14040");
        assert_eq!(port_err.code, ErrorCode::InvalidArgument);

        let conflict_num = AgentError::from_message("invalid vid 40912");
        assert_eq!(conflict_num.code, ErrorCode::InvalidArgument);

        let auth_num = AgentError::from_message("invalid uid 14019");
        assert_eq!(auth_num.code, ErrorCode::InvalidArgument);

        // Contextual HTTP / Bilibili status codes MUST still classify accurately
        assert_eq!(
            AgentError::from_message("HTTP 429 Too Many Requests").code,
            ErrorCode::RateLimited
        );
        assert_eq!(
            AgentError::from_message("status 401 from remote").code,
            ErrorCode::AuthRequired
        );
        assert_eq!(
            AgentError::from_message("status=403 access blocked").code,
            ErrorCode::PermissionDenied
        );
        assert_eq!(
            AgentError::from_message("HTTP 404 item missing").code,
            ErrorCode::NotFound
        );
        assert_eq!(
            AgentError::from_message("status 409 resource version mismatch").code,
            ErrorCode::Conflict
        );
        assert_eq!(
            AgentError::from_message("Bilibili API error (-412): banned").code,
            ErrorCode::RateLimited
        );
    }

    #[tokio::test]
    async fn app_report_reqwest_errors_strip_url_and_map_400_408_409_422_504() {
        let app = axum::Router::new()
            .route("/400", axum::routing::get(|| async { axum::http::StatusCode::BAD_REQUEST }))
            .route("/408", axum::routing::get(|| async { axum::http::StatusCode::REQUEST_TIMEOUT }))
            .route("/409", axum::routing::get(|| async { axum::http::StatusCode::CONFLICT }))
            .route("/422", axum::routing::get(|| async { axum::http::StatusCode::UNPROCESSABLE_ENTITY }))
            .route("/504", axum::routing::get(|| async { axum::http::StatusCode::GATEWAY_TIMEOUT }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();

        for (path, expected) in [
            ("/400", ErrorCode::InvalidArgument),
            ("/408", ErrorCode::Timeout),
            ("/409", ErrorCode::Conflict),
            ("/422", ErrorCode::InvalidArgument),
            ("/504", ErrorCode::Timeout),
        ] {
            let req_err = client
                .get(format!("http://{addr}{path}?csrf=secret_jct_leak"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap_err();
            let report = error_stack::Report::new(req_err).change_context(AppError::Unknown);
            let mapped = AgentError::from(report);
            assert_eq!(mapped.code, expected, "path {path}");
            assert!(
                !mapped.message.contains("secret_jct_leak"),
                "URL query leaked for {path}: {}",
                mapped.message
            );
        }

        server.abort();
    }
}
