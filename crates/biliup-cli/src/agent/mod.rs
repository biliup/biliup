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
    RemoteClient, atomic_write_private_file, ensure_private_dir, parse_timeout_duration,
    resolve_config_dir, resolve_config_dir_with, run_context_cmd, validate_safe_name,
};
pub use doctor::{CheckStatus, DoctorArgs, DoctorCheckItem, DoctorReport, run_doctor};
pub use error::{AgentError, AgentResult, EXIT_SUCCESS, ErrorCode};
pub use protocol::{
    ErrorEnvelope, ListQueryArgs, OUTPUT_PROTOCOL_VERSION, OutputFormat, PaginatedList,
    REDACTED_VALUE, SortOrder, SuccessEnvelope, emit_error, emit_success, is_sensitive_key,
    merge_json_params, parse_fields, project_fields, read_stdin_json, read_stdin_json_from,
    redact_credential_path, redact_str, redact_value, render_error_json, render_success_json,
    write_jsonl_value,
};
pub use safety::{
    DEFAULT_IDEMPOTENCY_TTL, DryRunPreview, FileFingerprint, IDEMPOTENCY_LEDGER_FILENAME,
    IdempotencyEntry, IdempotencyLedger, SubmissionFingerprint, WriteActionSpec, WriteGateOutcome,
    check_write_gate, check_write_gate_with_confirm, check_write_gate_with_tty, with_timeout,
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
