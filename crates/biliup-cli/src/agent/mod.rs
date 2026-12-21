//! Agent-first CLI engineering & architecture core foundation (Issue #1963, Part 1).
//!
//! Provides:
//! - Structured error codes & stable exit codes ([`error`])
//! - JSON/JSONL envelopes, field projection, stdin JSON, pagination & auto-redaction ([`protocol`])
//! - Long-only global flags, `local`/`remote` contexts & `RemoteClient` ([`context`])
//! - Multi-account credential management with `cookies.json` compatibility ([`auth_ctx`])
//! - Non-interactive safety gates, timeouts & anti-duplicate submission ledger ([`safety`])
//! - Redacted append-only audit log ([`audit`])
//! - Dynamic Clap command discovery & self-describing schemas ([`schema`])
//! - Environment diagnostics (`biliup doctor`) ([`doctor`])
//! - Self-management (`biliup self version|completions|update`) ([`self_cmd`])

pub mod audit;
pub mod auth_ctx;
pub mod context;
pub mod doctor;
pub mod error;
pub mod net;
pub mod protocol;
pub mod safety;
pub mod schema;
pub mod self_cmd;

pub use audit::{AUDIT_LOG_FILENAME, AuditLogger, AuditRecord};
pub use auth_ctx::{
    ACCOUNTS_INDEX_FILENAME, ACCOUNTS_SUBDIR, AccountMeta, AccountStore, AccountSummary,
    AccountsIndex, AuthCmd, AuthLoginMethod, AuthSubcommand, CookieSource,
    DEFAULT_COOKIE_FILENAME, LocalCredentialInspection, ResolvedCredential,
    inspect_login_info_file, resolve_cookie_path, run_auth_cmd,
};
pub use context::{
    CONTEXTS_FILENAME, ContextCmd, ContextConfig, ContextEntry, ContextKind, ContextStore,
    ContextSubcommand, ContextSummary, DEFAULT_CONTEXT_NAME, ENV_CONFIG_DIR, GlobalAgentFlags,
    RemoteClient, append_jsonl_line, atomic_write_file, atomic_write_private_file, ensure_dir,
    ensure_private_dir, open_sqlite_readonly, parse_timeout_duration, resolve_config_dir,
    resolve_config_dir_with, run_context_cmd, validate_safe_name, validate_safe_slug,
};
pub use doctor::{CheckStatus, DoctorArgs, DoctorCheckItem, DoctorReport, run_doctor};
pub use error::{AgentError, AgentResult, EXIT_SUCCESS, ErrorCode};
pub use net::{
    build_safe_http_client_for_url, is_private_or_special_ip, validate_outbound_url,
    validate_outbound_url_static,
};
pub use protocol::{
    ErrorEnvelope, OUTPUT_PROTOCOL_VERSION, OutputFormat, REDACTED_VALUE, SuccessEnvelope,
    emit_error, emit_success, is_sensitive_key, parse_fields, project_fields, read_stdin_json,
    read_stdin_json_from, redact_credential_path, redact_str, redact_value, render_error_json,
    render_success_json, write_jsonl_value,
};
#[cfg(test)]
pub use safety::check_write_gate_with_tty;
pub use safety::{
    DryRunPreview, WriteActionSpec, WriteGateOutcome, check_write_gate,
    check_write_gate_with_confirm, with_timeout,
};
pub use schema::{
    ArgGroupSchema, ArgSchema, CommandDescriptor, CommandSchema, CommandSummary, CommandsListArgs,
    SchemaArgs, builtin_descriptors, discover_plugin_commands, extract_command_schema,
    run_commands_list, run_schema,
};
pub use self_cmd::{
    CompletionShell, GITHUB_LATEST_RELEASE_API, GITHUB_RELEASES_PAGE, InstallSource, ReleaseInfo,
    SelfCmd, SelfSubcommand, compare_semver, detect_install_source, fetch_latest_release,
    generate_completions, run_self_cmd,
};
