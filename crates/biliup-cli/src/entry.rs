//! Native CLI entry point: argument parsing, stdout-safe logging, unified agent
//! execution pipeline, in-process MCP executor, and Web server startup.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use biliup::bilibili_api::WriteGate;
use biliup::uploader::credential;
use biliup::uploader::util::SubmitOption;
use clap::{CommandFactory, Parser};
use error_stack::ResultExt;
use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use time::macros::format_description;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, reload};
use url::Url;

use crate::LogHandle;
use crate::agent::{
    self, AgentError, AgentResult, AuditLogger, ContextKind, ContextStore, DEFAULT_COOKIE_FILENAME,
    GlobalAgentFlags, WriteActionSpec, WriteGateOutcome, check_write_gate, emit_success,
    read_stdin_json, redact_credential_path, redact_value, resolve_config_dir, resolve_cookie_path,
    with_timeout,
};
use crate::agent_domains_community::analytics_cli::{self, AnalyticsAction, SnapshotAction};
use crate::agent_domains_community::comment_cli::{self, CommentAction, DraftAction};
use crate::agent_domains_community::danmaku_cli::{self, DanmakuAction};
use crate::agent_domains_community::dynamic_cli::{self, DynamicAction};
use crate::agent_domains_community::favorite_cli::{self, FavoriteAction};
use crate::agent_domains_community::history_cli::{self, HistoryAction};
use crate::agent_domains_community::message_cli::{self, MessageAction};
use crate::agent_domains_community::watchlater_cli::{self, WatchlaterAction};
use crate::agent_domains_creator::CreatorContext;
use crate::agent_domains_creator::config_cli::{self, ConfigAction};
use crate::agent_domains_creator::live_cli::{self, LiveAction};
use crate::agent_domains_creator::media_cli::{self, MediaAction};
use crate::agent_domains_creator::record_cli::{self, RecordAction};
use crate::agent_domains_creator::task_cli::{self, TaskAction};
use crate::agent_domains_creator::template_cli::{self, TemplateAction};
use crate::agent_domains_creator::video_write_cli::{self, VideoWriteAction, VideoWriteArgs};
use crate::agent_domains_discovery::{
    UserSubcommand, VideoArgs, VideoSubcommand, execute_search, execute_trending, execute_user_bili,
    execute_video, is_web_admin_action, load_api_client,
};
use crate::agent_ext::ExtRuntimeContext;
use crate::agent_ext::assistant::{
    self, AgentSubcommand, ApprovalsSubcommand, KbSubcommand, ProfileSubcommand,
};
use crate::agent_ext::events::{self, EventsSubcommand};
use crate::agent_ext::mcp::{self, McpCommandExecutor, McpSubcommand};
use crate::agent_ext::plugin::{self, PluginKind, PluginManager, PluginSubcommand};
use crate::agent_ext::workflow::{self, WorkflowSubcommand};
use crate::agent_skill_cli::{self, SkillAction};
use crate::cli::{
    Cli, Commands, NodeAction, ServerAction, UnifiedVideoSubcommand, UserAction, expand_path,
};
use crate::downloader::{
    DownloadCliOptions, download_with_extended_options, generate_json,
    probe_vod_formats_structured,
};
use crate::season_cli::{self, SeasonAction};
use crate::server::errors::{AppError, AppResult};
use crate::server::fleet::FleetOptions;
use crate::uploader::{
    append, comments, edit, list, login, login_by_cookies, renew, reply, show, upload_by_command,
    upload_by_config,
};

pub const DEFAULT_LOG_FILTER: &str = "tower_http=debug,info";
pub const QUIET_LOG_FILTER: &str = "warn";
pub const LOG_FILE: &str = "ds_update.log";

static LOG_HANDLE: OnceLock<LogHandle> = OnceLock::new();
static LOG_TO_STDERR: AtomicBool = AtomicBool::new(false);

/// Dynamic console writer that routes tracing output strictly to `stderr`
/// whenever `--json`, `--jsonl`, `--quiet`, `mcp serve`, or `events listen` is active.
#[derive(Clone, Copy, Default)]
struct ConsoleLogWriter;

enum ConsoleWriterGuard {
    Stdout(std::io::Stdout),
    Stderr(std::io::Stderr),
}

impl Write for ConsoleWriterGuard {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Stdout(out) => out.write(buf),
            Self::Stderr(err) => err.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Stdout(out) => out.flush(),
            Self::Stderr(err) => err.flush(),
        }
    }
}

impl<'a> MakeWriter<'a> for ConsoleLogWriter {
    type Writer = ConsoleWriterGuard;

    fn make_writer(&'a self) -> Self::Writer {
        if LOG_TO_STDERR.load(Ordering::Relaxed) {
            ConsoleWriterGuard::Stderr(std::io::stderr())
        } else {
            ConsoleWriterGuard::Stdout(std::io::stdout())
        }
    }
}

/// Returns `true` if raw CLI arguments (before `--`) request `--json` or `--jsonl`.
pub fn raw_args_request_machine_output<I, T>(args: I) -> bool
where
    I: IntoIterator<Item = T>,
    T: AsRef<std::ffi::OsStr>,
{
    for arg in args {
        let s = arg.as_ref().to_string_lossy();
        if s == "--" {
            break;
        }
        if s == "--json" || s == "--jsonl" {
            return true;
        }
    }
    false
}

/// Fills in the default subcommand: no subcommand, or the legacy `start`, means `server`.
///
/// Skips leading known global/top-level flags (and their values) to locate the first
/// positional subcommand token:
/// - If that token is `"start"`, rewrites it in-place to `"server"`.
/// - If no positional token is present and either no arguments were given or only known
///   global agent flags (`--account`, `--context`, `--json`, etc.) were supplied, appends `"server"`.
/// - Preserves legacy `["biliup", "-u", "start"]` semantics unchanged (does not rewrite `-u`'s value).
pub fn with_default_command<I, T>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mut args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    if args.is_empty() {
        args.extend(["biliup".into(), "server".into()]);
        return args;
    }
    if args.len() == 1 {
        args.push("server".into());
        return args;
    }

    let mut i = 1usize;
    let mut saw_agent_global = false;
    while i < args.len() {
        let Some(s) = args[i].to_str() else {
            // Non-UTF8 positional token: stop scanning.
            return args;
        };

        if s == "--" {
            return args;
        }
        if matches!(s, "-h" | "--help" | "-V" | "--version") {
            return args;
        }

        // Known GlobalAgentFlags (boolean)
        if matches!(
            s,
            "--json"
                | "--jsonl"
                | "--dry-run"
                | "--yes"
                | "--no-interactive"
                | "--quiet"
                | "--read-only"
                | "--stdin-json"
        ) {
            saw_agent_global = true;
            i += 1;
            continue;
        }

        // Known GlobalAgentFlags (value-taking, `--flag value` or `--flag=value`)
        if matches!(s, "--account" | "--context" | "--timeout" | "--fields") {
            saw_agent_global = true;
            if i + 1 >= args.len() {
                return args;
            }
            i += 2;
            continue;
        }
        if s.starts_with("--account=")
            || s.starts_with("--context=")
            || s.starts_with("--timeout=")
            || s.starts_with("--fields=")
        {
            saw_agent_global = true;
            i += 1;
            continue;
        }

        // Known legacy top-level `Cli` value-taking flags
        if matches!(s, "-p" | "--proxy" | "-u" | "--user-cookie" | "--rust-log") {
            if i + 1 >= args.len() {
                return args;
            }
            i += 2;
            continue;
        }
        if s.starts_with("--proxy=")
            || s.starts_with("--user-cookie=")
            || s.starts_with("--rust-log=")
            || (s.starts_with("-p") && s.len() > 2)
            || (s.starts_with("-u") && s.len() > 2)
        {
            i += 1;
            continue;
        }

        // Unknown flag: let Clap report the parse error as-is.
        if s.starts_with('-') {
            return args;
        }

        // First positional subcommand token located!
        if s == "start" {
            args[i] = "server".into();
        }
        return args;
    }

    // Reached end of argv with no positional subcommand.
    if saw_agent_global {
        args.push("server".into());
    }
    args
}

/// Parses command-line arguments (including `argv[0]`) after applying [`with_default_command`].
pub fn parse<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    Cli::try_parse_from(with_default_command(args))
}

/// An explicit `--rust-log` wins over `RUST_LOG`, which wins over [`DEFAULT_LOG_FILTER`].
pub fn log_filter_directives(cli_value: Option<&str>, env_value: Option<&str>) -> String {
    cli_value
        .or(env_value.filter(|value| !value.trim().is_empty()))
        .unwrap_or(DEFAULT_LOG_FILTER)
        .to_owned()
}

/// Returns `true` when console logs must be routed to `stderr` to keep `stdout` pure.
pub fn uses_stderr_logging(cli: &Cli) -> bool {
    cli.agent.is_machine_output()
        || cli.agent.quiet
        || is_mcp_serve(&cli.command)
        || matches!(
            cli.command,
            Commands::Events(ref e) if matches!(e.action, EventsSubcommand::Listen { .. })
        )
}

fn is_mcp_serve(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Mcp(m) if matches!(m.action, McpSubcommand::Serve(_))
    )
}

/// Computes the effective log filter: explicit `--rust-log` > `RUST_LOG` >
/// `"warn"` (when `--quiet` or `mcp serve`) > [`DEFAULT_LOG_FILTER`].
pub fn effective_log_filter(cli: &Cli, env_value: Option<&str>) -> String {
    if let Some(explicit) = cli.rust_log.as_deref() {
        return explicit.to_owned();
    }
    if let Some(env) = env_value.filter(|value| !value.trim().is_empty()) {
        return env.to_owned();
    }
    if cli.agent.quiet || is_mcp_serve(&cli.command) {
        return QUIET_LOG_FILTER.to_owned();
    }
    DEFAULT_LOG_FILTER.to_owned()
}

/// Only starting the HTTP Web server (`biliup server` with no subcommand) writes `ds_update.log`.
pub fn writes_log_file(command: &Commands) -> bool {
    matches!(command, Commands::Server { action: None, .. })
}

/// Keeps the log file writer alive; drop it only after the command has finished.
pub struct Logging {
    handle: LogHandle,
    _file_guard: Option<WorkerGuard>,
}

impl Logging {
    pub fn handle(&self) -> LogHandle {
        self.handle.clone()
    }
}

/// Initialises logging for `cli`: console output (routed to `stderr` in machine/quiet/MCP modes),
/// plus `ds_update.log` in the working directory when starting `biliup server`.
pub fn init_tracing(cli: &Cli) -> Logging {
    let env = std::env::var("RUST_LOG").ok();
    let filter = effective_log_filter(cli, env.as_deref());
    let to_stderr = uses_stderr_logging(cli);
    init_tracing_inner(&filter, writes_log_file(&cli.command), to_stderr)
}

/// Installs the global subscriber on the first call. Later calls in the same
/// process keep the existing layers and only swap the filter.
pub fn init_tracing_with(filter: &str, log_file: bool) -> Logging {
    init_tracing_inner(filter, log_file, false)
}

fn init_tracing_inner(filter: &str, log_file: bool, to_stderr: bool) -> Logging {
    LOG_TO_STDERR.store(to_stderr, Ordering::Relaxed);

    if let Some(handle) = LOG_HANDLE.get() {
        let _ = handle.modify(|current| *current = EnvFilter::new(filter));
        return Logging {
            handle: handle.clone(),
            _file_guard: None,
        };
    }

    let timer = tracing_subscriber::fmt::time::LocalTime::new(format_description!(
        "[year]-[month]-[day] [hour]:[minute]:[second]"
    ));
    let (filter_layer, handle) = reload::Layer::new(EnvFilter::new(filter));

    let (file_layer, file_guard) = if log_file {
        let file_appender = tracing_appender::rolling::never(".", LOG_FILE);
        let (file_writer, file_guard) = tracing_appender::non_blocking(file_appender);
        let file_layer = tracing_subscriber::fmt::layer()
            .with_timer(timer.clone())
            .with_writer(file_writer)
            .with_ansi(false);
        (Some(file_layer), Some(file_guard))
    } else {
        (None, None)
    };

    let installed = tracing_subscriber::registry()
        .with(filter_layer)
        .with(
            tracing_subscriber::fmt::layer()
                .with_timer(timer)
                .with_writer(ConsoleLogWriter),
        )
        .with(file_layer)
        .try_init()
        .is_ok();
    if installed {
        let _ = LOG_HANDLE.set(handle.clone());
    }
    Logging {
        handle,
        _file_guard: file_guard,
    }
}

/// Initialises logging and runs the command described by `cli` with structured [`AgentError`]s.
pub async fn run_agent(cli: Cli) -> AgentResult<()> {
    let logging = init_tracing(&cli);
    dispatch_agent(cli, logging.handle()).await
}

/// Legacy compatibility entry point returning `AppResult<()>`.
pub async fn run(cli: Cli) -> AppResult<()> {
    run_agent(cli).await.map_err(AgentError::into_app_report)
}

/// Legacy compatibility dispatcher returning `AppResult<()>`.
pub async fn dispatch(cli: Cli, log_handle: LogHandle) -> AppResult<()> {
    dispatch_agent(cli, log_handle)
        .await
        .map_err(AgentError::into_app_report)
}

/// Dispatches `cli` using the unified agent protocol (`--json`, `--jsonl`, `--fields`,
/// `--timeout`, `--stdin-json`, `--quiet`, safety gates, and audit logging).
pub async fn dispatch_agent(cli: Cli, log_handle: LogHandle) -> AgentResult<()> {
    let format = cli.agent.output_format();
    let fields = cli.agent.parsed_fields();
    let quiet = cli.agent.quiet;
    let timeout = cli.agent.timeout;

    let stdin_params = if cli.agent.stdin_json && !is_mcp_serve(&cli.command) {
        Some(read_stdin_json()?)
    } else {
        None
    };

    let outcome = with_timeout(
        timeout,
        execute_command(cli, log_handle, None, stdin_params),
    )
    .await?;

    match outcome {
        CommandDispatchOutcome::Structured { data, human } => {
            emit_success(
                &mut std::io::stdout(),
                format,
                data,
                &human,
                fields.as_deref(),
                quiet,
            )?;
        }
        CommandDispatchOutcome::AlreadyEmitted => {}
    }

    Ok(())
}

/// Result of executing a parsed CLI command in-process.
#[derive(Debug)]
pub enum CommandDispatchOutcome {
    Structured { data: Value, human: String },
    AlreadyEmitted,
}

/// In-process [`McpCommandExecutor`] that invokes the unified CLI dispatcher directly
/// without spawning subprocesses while inheriting `account`, `context`, explicit `user_cookie`,
/// `proxy`, and `config_dir`.
pub struct InProcessMcpExecutor {
    pub account: Option<String>,
    pub context: Option<String>,
    pub explicit_cookie: Option<PathBuf>,
    pub proxy: Option<String>,
    pub config_dir: PathBuf,
    pub log_handle: LogHandle,
}

#[async_trait::async_trait]
impl McpCommandExecutor for InProcessMcpExecutor {
    async fn run_cli_json(&self, args: Vec<String>) -> Result<Value, Value> {
        let mut argv: Vec<String> = vec![
            "biliup".to_string(),
            "--json".to_string(),
            "--no-interactive".to_string(),
        ];
        if let Some(ref proxy) = self.proxy
            && !proxy.trim().is_empty()
        {
            argv.push("--proxy".to_string());
            argv.push(proxy.clone());
        }
        if let Some(ref cookie) = self.explicit_cookie
            && !cookie.as_os_str().is_empty()
        {
            argv.push("--user-cookie".to_string());
            argv.push(cookie.to_string_lossy().into_owned());
        }
        if let Some(ref account) = self.account
            && !account.trim().is_empty()
        {
            argv.push("--account".to_string());
            argv.push(account.clone());
        }
        if let Some(ref context) = self.context
            && !context.trim().is_empty()
        {
            argv.push("--context".to_string());
            argv.push(context.clone());
        }
        argv.extend(args);

        let sub_cli = Cli::try_parse_from(&argv).map_err(|e| {
            let err = AgentError::invalid_argument(e.to_string());
            serde_json::to_value(err.redacted()).unwrap_or_else(|_| {
                json!({
                    "code": "INVALID_ARGUMENT",
                    "message": e.to_string(),
                    "retryable": false,
                })
            })
        })?;

        if is_mcp_serve(&sub_cli.command)
            || matches!(sub_cli.command, Commands::Server { action: None, .. })
        {
            let err = AgentError::invalid_argument(
                "Long-running `server` and `mcp serve` commands cannot be invoked recursively via MCP tools",
            );
            return Err(serde_json::to_value(err.redacted()).unwrap_or(Value::Null));
        }

        let timeout = sub_cli.agent.timeout;
        let fields = sub_cli.agent.parsed_fields();
        let fut = execute_command(
            sub_cli,
            self.log_handle.clone(),
            Some(self.config_dir.clone()),
            None,
        );
        let outcome = with_timeout(timeout, fut).await;
        match outcome {
            Ok(CommandDispatchOutcome::Structured { data, .. }) => {
                let projected = match fields.as_deref() {
                    Some(f) if !f.is_empty() => agent::project_fields(data, f),
                    _ => data,
                };
                Ok(redact_value(projected))
            }
            Ok(CommandDispatchOutcome::AlreadyEmitted) => Ok(json!({ "ok": true })),
            Err(agent_err) => {
                let safe = agent_err.redacted();
                Err(serde_json::to_value(&safe).unwrap_or_else(|_| {
                    json!({
                        "code": safe.code.as_str(),
                        "message": safe.message,
                        "retryable": safe.retryable,
                    })
                }))
            }
        }
    }
}

/// Resolved execution context shared across all domains for one CLI invocation.
struct ResolvedRuntime {
    config_dir: PathBuf,
    context_name: String,
    configured_work_dir: Option<PathBuf>,
    work_dir: PathBuf,
    explicit_cookie: Option<PathBuf>,
    default_cookie: PathBuf,
    user_cookie: PathBuf,
    account_name: Option<String>,
    proxy: Option<String>,
    creator_ctx: CreatorContext,
    ext_ctx: ExtRuntimeContext,
    audit: AuditLogger,
}

impl ResolvedRuntime {
    fn resolve(cli: &Cli, config_dir_override: Option<PathBuf>) -> AgentResult<Self> {
        let config_dir = config_dir_override.unwrap_or_else(resolve_config_dir);
        let ctx_store = ContextStore::new(&config_dir);
        let context_entry = ctx_store.resolve(cli.agent.context.as_deref())?;

        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let configured_work_dir = match context_entry.kind {
            ContextKind::Local => context_entry.work_dir.clone().map(expand_path),
            ContextKind::Remote => None,
        };
        let work_dir = configured_work_dir.clone().unwrap_or(cwd);

        let explicit_cookie = if cli.user_cookie != Path::new(DEFAULT_COOKIE_FILENAME)
            && !cli.user_cookie.as_os_str().is_empty()
        {
            Some(expand_path(cli.user_cookie.clone()))
        } else {
            None
        };
        let default_cookie = work_dir.join(DEFAULT_COOKIE_FILENAME);
        let resolved_cred = resolve_cookie_path(
            &config_dir,
            explicit_cookie.as_deref(),
            cli.agent.account.as_deref(),
            &default_cookie,
        )?;

        let (remote_url, remote_auth) = if context_entry.kind == ContextKind::Remote {
            let raw_url = context_entry.server_url.as_deref().ok_or_else(|| {
                AgentError::invalid_argument(format!(
                    "Remote context '{}' is missing server_url",
                    context_entry.name
                ))
            })?;
            let parsed_url = Url::parse(raw_url).map_err(AgentError::from)?;
            let auth = context_entry
                .auth_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|t| {
                    if t.starts_with("Bearer ") || t.starts_with("Basic ") {
                        t.to_string()
                    } else {
                        format!("Bearer {t}")
                    }
                })
                .or_else(|| {
                    context_entry
                        .session_cookie
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|c| format!("cookie:{c}"))
                });
            (Some(parsed_url), auth)
        } else {
            (None, None)
        };

        let account_name = resolved_cred
            .account_name
            .clone()
            .or_else(|| cli.agent.account.clone());

        let creator_ctx = CreatorContext {
            user_cookie: resolved_cred.path.clone(),
            proxy: cli.proxy.clone(),
            work_dir: work_dir.clone(),
            config_dir: config_dir.clone(),
            remote_url,
            remote_auth,
            dry_run: cli.agent.dry_run,
            confirmed: cli.agent.yes,
            read_only: cli.agent.read_only,
        };

        let ext_ctx = ExtRuntimeContext {
            config_dir: config_dir.clone(),
            work_dir: work_dir.clone(),
            user_cookie: resolved_cred.path.clone(),
            explicit_cookie: explicit_cookie.clone(),
            account: account_name.clone(),
            context: Some(context_entry.name.clone()),
            proxy: cli.proxy.clone(),
            read_only: cli.agent.read_only,
            dry_run: cli.agent.dry_run,
            yes: cli.agent.yes,
            no_interactive: cli.agent.no_interactive,
            json: cli.agent.json,
            jsonl: cli.agent.jsonl,
            timeout_secs: cli.agent.timeout.map(|d| d.as_secs().max(1)),
        };

        let audit = AuditLogger::new(&config_dir);

        Ok(Self {
            config_dir,
            context_name: context_entry.name,
            configured_work_dir,
            work_dir,
            explicit_cookie,
            default_cookie,
            user_cookie: resolved_cred.path,
            account_name,
            proxy: cli.proxy.clone(),
            creator_ctx,
            ext_ctx,
            audit,
        })
    }

    fn log_audit(
        &self,
        flags: &GlobalAgentFlags,
        action: &str,
        target: &str,
        params: Option<Value>,
        res: &AgentResult<(Value, String)>,
        dry_run: bool,
    ) {
        let outcome = match res {
            Ok((_, human)) => {
                let first_line = human.lines().next().unwrap_or("ok").to_string();
                Ok(first_line)
            }
            Err(err) => Err(err.clone()),
        };
        let effective_account = self
            .account_name
            .as_deref()
            .or(flags.account.as_deref());
        let _ = self.audit.log_write_outcome_with_account(
            effective_account,
            &self.context_name,
            action,
            target,
            params,
            &outcome,
            dry_run,
        );
    }
}

/// Core command execution function shared by `dispatch_agent` and [`InProcessMcpExecutor`].
///
/// Returns a heap-pinned [`BoxFuture`] so the returned future stays pointer-sized (16 bytes)
/// instead of inlining all 44 subcommand state machines into callers' stack frames under
/// unoptimized (`opt-level=0`) builds.
pub fn execute_command(
    cli: Cli,
    log_handle: LogHandle,
    config_dir_override: Option<PathBuf>,
    stdin_params: Option<Map<String, Value>>,
) -> BoxFuture<'static, AgentResult<CommandDispatchOutcome>> {
    Box::pin(execute_command_inner(
        cli,
        log_handle,
        config_dir_override,
        stdin_params,
    ))
}

async fn execute_command_inner(
    mut cli: Cli,
    log_handle: LogHandle,
    config_dir_override: Option<PathBuf>,
    stdin_params: Option<Map<String, Value>>,
) -> AgentResult<CommandDispatchOutcome> {
    if let Some(ref map) = stdin_params {
        apply_stdin_json_overrides(&mut cli.command, map);
    }

    let rt = ResolvedRuntime::resolve(&cli, config_dir_override)?;
    let flags = cli.agent;

    let fut: BoxFuture<'_, AgentResult<CommandDispatchOutcome>> = match cli.command {
        // Core Agent Architecture (auth, context, commands, schema, doctor, self)
        cmd @ (Commands::Auth(_)
        | Commands::Context(_)
        | Commands::Commands(_)
        | Commands::Schema(_)
        | Commands::Doctor(_)
        | Commands::SelfCmd(_)) => dispatch_core(cmd, &rt, &flags),

        // Discovery Domain (search, trending, video read/write, user bili + web admin)
        cmd @ (Commands::Search(_)
        | Commands::Trending(_)
        | Commands::Video(_)
        | Commands::User { .. }) => dispatch_discovery(cmd, &rt, &flags),

        // Community & Analytics Domains
        cmd @ (Commands::History(_)
        | Commands::Watchlater(_)
        | Commands::Favorite(_)
        | Commands::Comment(_)
        | Commands::Danmaku(_)
        | Commands::Dynamic(_)
        | Commands::Message(_)
        | Commands::Analytics(_)) => dispatch_community(cmd, &rt, &flags),

        // Creator / Service Bridge Domains
        cmd @ (Commands::Template(_)
        | Commands::Live(_)
        | Commands::Record(_)
        | Commands::Media(_)
        | Commands::Task(_)
        | Commands::Config(_)) => dispatch_creator(cmd, &rt, &flags),

        // Agent Extension Subsystems & External Plugin Commands
        cmd @ (Commands::Events(_)
        | Commands::Workflow(_)
        | Commands::Agent(_)
        | Commands::Plugin(_)
        | Commands::Skill(_)
        | Commands::Mcp(_)
        | Commands::External(_)) => dispatch_ext(cmd, &rt, &flags, log_handle),

        // Server, Node & Season
        cmd @ (Commands::Server { .. } | Commands::Node { .. } | Commands::Season(_)) => {
            dispatch_infra(cmd, &rt, &flags, log_handle)
        }

        // Legacy Top-Level Commands (Backward Compatible + Agent Safety/JSON)
        cmd @ (Commands::Login
        | Commands::Renew
        | Commands::Upload { .. }
        | Commands::Append { .. }
        | Commands::Show { .. }
        | Commands::Edit { .. }
        | Commands::Comments { .. }
        | Commands::Reply { .. }
        | Commands::DumpFlv { .. }
        | Commands::Download { .. }
        | Commands::List { .. }) => dispatch_legacy(cmd, &rt, &flags),
    };

    fut.await
}

// ---------------------------------------------------------------------------
// Domain Dispatchers (each returns a boxed Future to isolate opt-level=0 stack frames)
// ---------------------------------------------------------------------------

fn dispatch_core<'a>(
    cmd: Commands,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    match cmd {
        Commands::Auth(cmd) => dispatch_core_auth(cmd, rt, flags),
        Commands::Context(cmd) => dispatch_core_context(cmd, rt, flags),
        Commands::Commands(args) => dispatch_core_commands(args, rt),
        Commands::Schema(args) => dispatch_core_schema(args, rt),
        Commands::Doctor(args) => dispatch_core_doctor(args, rt, flags),
        Commands::SelfCmd(cmd) => dispatch_core_self(cmd, rt, flags),
        _ => unreachable!("non-core command routed to dispatch_core"),
    }
}

fn dispatch_core_auth<'a>(
    cmd: agent::AuthCmd,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        let (data, human) = Box::pin(agent::run_auth_cmd(
            &cmd,
            flags,
            &rt.config_dir,
            rt.explicit_cookie.as_deref(),
            &rt.default_cookie,
            proxy,
        ))
        .await?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_core_context<'a>(
    cmd: agent::ContextCmd,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let (data, human) = Box::pin(agent::run_context_cmd(&cmd, flags, &rt.config_dir)).await?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_core_commands<'a>(
    args: agent::CommandsListArgs,
    rt: &'a ResolvedRuntime,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let root = Cli::command();
        let (data, human) = agent::run_commands_list(&root, &args, &rt.config_dir)?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_core_schema<'a>(
    args: agent::SchemaArgs,
    rt: &'a ResolvedRuntime,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let root = Cli::command();
        let (data, human) = agent::run_schema(&root, &args, &rt.config_dir)?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_core_doctor<'a>(
    mut args: agent::DoctorArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if args.work_dir.is_none() {
            args.work_dir = Some(rt.work_dir.clone());
        }
        let (data, human) = Box::pin(agent::run_doctor(
            &args,
            flags,
            &rt.config_dir,
            rt.explicit_cookie.as_deref(),
            &rt.default_cookie,
            proxy,
        ))
        .await?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_core_self<'a>(
    cmd: agent::SelfCmd,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        let root = Cli::command();
        let (data, human) = Box::pin(agent::run_self_cmd(&cmd, &root, flags, proxy)).await?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_discovery<'a>(
    cmd: Commands,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    match cmd {
        Commands::Search(args) => dispatch_discovery_search(args, rt),
        Commands::Trending(args) => dispatch_discovery_trending(args, rt),
        Commands::Video(video_args) => match video_args.action {
            UnifiedVideoSubcommand::Read(read_action) => {
                dispatch_discovery_video_read(read_action, rt, flags)
            }
            UnifiedVideoSubcommand::Write(write_action) => {
                dispatch_discovery_video_write(write_action, rt, flags)
            }
        },
        Commands::User { action } => dispatch_discovery_user(action, rt, flags),
        _ => unreachable!("non-discovery command routed to dispatch_discovery"),
    }
}

fn dispatch_discovery_search<'a>(
    args: crate::agent_domains_discovery::SearchArgs,
    rt: &'a ResolvedRuntime,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        let client =
            load_api_client(Some(&rt.user_cookie), proxy, true).map_err(AgentError::from)?;
        let (data, human) = Box::pin(execute_search(&client, args))
            .await
            .map_err(AgentError::from)?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_discovery_trending<'a>(
    args: crate::agent_domains_discovery::TrendingArgs,
    rt: &'a ResolvedRuntime,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        let client =
            load_api_client(Some(&rt.user_cookie), proxy, true).map_err(AgentError::from)?;
        let (data, human) = Box::pin(execute_trending(&client, args))
            .await
            .map_err(AgentError::from)?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_discovery_video_read<'a>(
    read_action: VideoSubcommand,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if let VideoSubcommand::Subtitle {
            ref target,
            ref lang,
            page,
            list: false,
            output: Some(ref path),
            ..
        } = read_action
        {
            let spec = WriteActionSpec::new("video.subtitle", path.display().to_string())
                .with_params(json!({
                    "target": target,
                    "lang": lang,
                    "page": page,
                    "output": path.display().to_string(),
                }))
                .with_effect(format!(
                    "Writes extracted video subtitle to {}",
                    path.display()
                ));
            match check_write_gate(flags, &spec) {
                Ok(WriteGateOutcome::DryRun(preview)) => {
                    let pair = (preview.to_value(), preview.render_human());
                    rt.log_audit(
                        flags,
                        &spec.action,
                        &spec.target,
                        Some(spec.params),
                        &Ok(pair.clone()),
                        true,
                    );
                    return Ok(CommandDispatchOutcome::Structured {
                        data: pair.0,
                        human: pair.1,
                    });
                }
                Ok(WriteGateOutcome::Proceed) => {
                    let res = async {
                        let client = load_api_client(Some(&rt.user_cookie), proxy, true)
                            .map_err(AgentError::from)?;
                        Box::pin(execute_video(&client, VideoArgs { action: read_action }))
                            .await
                            .map_err(AgentError::from)
                    }
                    .await;
                    rt.log_audit(
                        flags,
                        &spec.action,
                        &spec.target,
                        Some(spec.params),
                        &res,
                        false,
                    );
                    let (data, human) = res?;
                    return Ok(CommandDispatchOutcome::Structured { data, human });
                }
                Err(err) => {
                    rt.log_audit(
                        flags,
                        &spec.action,
                        &spec.target,
                        Some(spec.params),
                        &Err(err.clone()),
                        false,
                    );
                    return Err(err);
                }
            }
        }
        let client =
            load_api_client(Some(&rt.user_cookie), proxy, true).map_err(AgentError::from)?;
        let (data, human) = Box::pin(execute_video(&client, VideoArgs { action: read_action }))
            .await
            .map_err(AgentError::from)?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_discovery_video_write<'a>(
    write_action: VideoWriteAction,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let audit_meta = video_write_audit_meta(&write_action);
        let res = Box::pin(video_write_cli::run(
            VideoWriteArgs {
                action: write_action,
            },
            &rt.creator_ctx,
        ))
        .await
        .map_err(AgentError::from);
        if let Some((act, target)) = audit_meta {
            rt.log_audit(flags, act, &target, None, &res, flags.dry_run);
        }
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_discovery_user<'a>(
    action: UserAction,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if is_web_admin_action(&action) {
            let audit_meta = match &action {
                UserAction::ResetPassword { username } => {
                    Some(("user.reset-password", username.clone()))
                }
                _ => None,
            };
            let res =
                Box::pin(crate::web_user_cli::run_structured(action, &rt.work_dir, flags)).await;
            if let Some((act, target)) = audit_meta {
                rt.log_audit(flags, act, &target, None, &res, flags.dry_run);
            }
            let (data, human) = res?;
            Ok(CommandDispatchOutcome::Structured { data, human })
        } else {
            let allow_guest = user_bili_allows_guest(&action);
            let client = load_api_client(Some(&rt.user_cookie), proxy, allow_guest)
                .map_err(AgentError::from)?;
            let (data, human) = Box::pin(execute_user_bili(&client, action))
                .await
                .map_err(AgentError::from)?;
            Ok(CommandDispatchOutcome::Structured { data, human })
        }
    })
}

fn dispatch_community<'a>(
    cmd: Commands,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    match cmd {
        Commands::History(args) => dispatch_community_history(args, rt, flags),
        Commands::Watchlater(args) => dispatch_community_watchlater(args, rt, flags),
        Commands::Favorite(args) => dispatch_community_favorite(args, rt, flags),
        Commands::Comment(args) => dispatch_community_comment(args, rt, flags),
        Commands::Danmaku(args) => dispatch_community_danmaku(args, rt, flags),
        Commands::Dynamic(args) => dispatch_community_dynamic(args, rt, flags),
        Commands::Message(args) => dispatch_community_message(args, rt, flags),
        Commands::Analytics(args) => dispatch_community_analytics(args, rt, flags),
        _ => unreachable!("non-community command routed to dispatch_community"),
    }
}

fn dispatch_community_history<'a>(
    args: crate::agent_domains_community::HistoryArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if let Some(spec) = history_write_spec(&args.action) {
            match check_write_gate(flags, &spec) {
                Ok(WriteGateOutcome::DryRun(preview)) => {
                    let pair = (preview.to_value(), preview.render_human());
                    let res = Ok(pair.clone());
                    rt.log_audit(
                        flags,
                        &spec.action,
                        &spec.target,
                        Some(spec.params),
                        &res,
                        true,
                    );
                    return Ok(CommandDispatchOutcome::Structured {
                        data: pair.0,
                        human: pair.1,
                    });
                }
                Ok(WriteGateOutcome::Proceed) => {
                    let res = Box::pin(history_cli::run_with_config_dir(
                        args,
                        rt.user_cookie.clone(),
                        proxy,
                        WriteGate::confirmed(),
                        &rt.config_dir,
                    ))
                    .await
                    .map_err(AgentError::from);
                    rt.log_audit(
                        flags,
                        &spec.action,
                        &spec.target,
                        Some(spec.params),
                        &res,
                        false,
                    );
                    let (data, human) = res?;
                    return Ok(CommandDispatchOutcome::Structured { data, human });
                }
                Err(err) => {
                    let res: AgentResult<(Value, String)> = Err(err.clone());
                    rt.log_audit(
                        flags,
                        &spec.action,
                        &spec.target,
                        Some(spec.params),
                        &res,
                        false,
                    );
                    return Err(err);
                }
            }
        }
        let (data, human) = if matches!(args.action, HistoryAction::SearchLocal { .. }) {
            history_cli::execute_local(&args, &rt.config_dir).map_err(AgentError::from)?
        } else {
            Box::pin(history_cli::run_with_config_dir(
                args,
                rt.user_cookie.clone(),
                proxy,
                WriteGate::default(),
                &rt.config_dir,
            ))
            .await
            .map_err(AgentError::from)?
        };
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_community_watchlater<'a>(
    args: crate::agent_domains_community::WatchlaterArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if let Some(spec) = watchlater_write_spec(&args.action) {
            let user_cookie = rt.user_cookie.clone();
            return run_gated_community_write(rt, flags, spec, |gate| async move {
                Box::pin(watchlater_cli::run(args, user_cookie, proxy, gate))
                    .await
                    .map_err(AgentError::from)
            })
            .await;
        }
        let (data, human) = Box::pin(watchlater_cli::run(
            args,
            rt.user_cookie.clone(),
            proxy,
            WriteGate::default(),
        ))
        .await
        .map_err(AgentError::from)?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_community_favorite<'a>(
    args: crate::agent_domains_community::FavoriteArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if let Some(spec) = favorite_write_spec(&args.action) {
            let user_cookie = rt.user_cookie.clone();
            return run_gated_community_write(rt, flags, spec, |gate| async move {
                Box::pin(favorite_cli::run(args, user_cookie, proxy, gate))
                    .await
                    .map_err(AgentError::from)
            })
            .await;
        }
        let (data, human) = Box::pin(favorite_cli::run(
            args,
            rt.user_cookie.clone(),
            proxy,
            WriteGate::default(),
        ))
        .await
        .map_err(AgentError::from)?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_community_comment<'a>(
    args: crate::agent_domains_community::CommentArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if let Some(spec) = comment_write_spec(&args.action) {
            let is_local_draft = matches!(
                args.action,
                CommentAction::Draft {
                    action: DraftAction::Create { .. } | DraftAction::Delete { .. }
                }
            );
            let config_dir = rt.config_dir.clone();
            let user_cookie = rt.user_cookie.clone();
            return run_gated_community_write(rt, flags, spec, |gate| async move {
                if is_local_draft {
                    comment_cli::execute_draft_local(&args, &config_dir).map_err(AgentError::from)
                } else {
                    Box::pin(comment_cli::run_with_config_dir(
                        args,
                        user_cookie,
                        proxy,
                        gate,
                        &config_dir,
                    ))
                    .await
                    .map_err(AgentError::from)
                }
            })
            .await;
        }
        let (data, human) = if matches!(
            args.action,
            CommentAction::Draft {
                action: DraftAction::List
            }
        ) {
            comment_cli::execute_draft_local(&args, &rt.config_dir).map_err(AgentError::from)?
        } else {
            Box::pin(comment_cli::run_with_config_dir(
                args,
                rt.user_cookie.clone(),
                proxy,
                WriteGate::default(),
                &rt.config_dir,
            ))
            .await
            .map_err(AgentError::from)?
        };
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_community_danmaku<'a>(
    args: crate::agent_domains_community::DanmakuArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if let Some(spec) = danmaku_write_spec(&args.action) {
            let user_cookie = rt.user_cookie.clone();
            return run_gated_community_write(rt, flags, spec, |gate| async move {
                Box::pin(danmaku_cli::run(args, user_cookie, proxy, gate))
                    .await
                    .map_err(AgentError::from)
            })
            .await;
        }
        let (data, human) = Box::pin(danmaku_cli::run(
            args,
            rt.user_cookie.clone(),
            proxy,
            WriteGate::default(),
        ))
        .await
        .map_err(AgentError::from)?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_community_dynamic<'a>(
    args: crate::agent_domains_community::DynamicArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if let Some(spec) = dynamic_write_spec(&args.action) {
            let user_cookie = rt.user_cookie.clone();
            return run_gated_community_write(rt, flags, spec, |gate| async move {
                Box::pin(dynamic_cli::run(args, user_cookie, proxy, gate))
                    .await
                    .map_err(AgentError::from)
            })
            .await;
        }
        let (data, human) = Box::pin(dynamic_cli::run(
            args,
            rt.user_cookie.clone(),
            proxy,
            WriteGate::default(),
        ))
        .await
        .map_err(AgentError::from)?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_community_message<'a>(
    args: crate::agent_domains_community::MessageArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if let Some(spec) = message_write_spec(&args.action) {
            let user_cookie = rt.user_cookie.clone();
            return run_gated_community_write(rt, flags, spec, |gate| async move {
                Box::pin(message_cli::run(args, user_cookie, proxy, gate))
                    .await
                    .map_err(AgentError::from)
            })
            .await;
        }
        let (data, human) = Box::pin(message_cli::run(
            args,
            rt.user_cookie.clone(),
            proxy,
            WriteGate::default(),
        ))
        .await
        .map_err(AgentError::from)?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_community_analytics<'a>(
    args: crate::agent_domains_community::AnalyticsArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if let Some(spec) = analytics_write_spec(&args.action) {
            let config_dir = rt.config_dir.clone();
            let user_cookie = rt.user_cookie.clone();
            return run_gated_community_write(rt, flags, spec, |_gate| async move {
                Box::pin(analytics_cli::run_with_config_dir(
                    args,
                    user_cookie,
                    proxy,
                    &config_dir,
                ))
                .await
                .map_err(AgentError::from)
            })
            .await;
        }
        let (data, human) = if matches!(
            args.action,
            AnalyticsAction::Snapshot {
                action: SnapshotAction::List | SnapshotAction::Diff { .. }
            }
        ) {
            analytics_cli::execute_local(&args, &rt.config_dir).map_err(AgentError::from)?
        } else {
            Box::pin(analytics_cli::run_with_config_dir(
                args,
                rt.user_cookie.clone(),
                proxy,
                &rt.config_dir,
            ))
            .await
            .map_err(AgentError::from)?
        };
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_creator<'a>(
    cmd: Commands,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    match cmd {
        Commands::Template(args) => dispatch_creator_template(args, rt, flags),
        Commands::Live(args) => dispatch_creator_live(args, rt, flags),
        Commands::Record(args) => dispatch_creator_record(args, rt, flags),
        Commands::Media(args) => dispatch_creator_media(args, rt, flags),
        Commands::Task(args) => dispatch_creator_task(args, rt, flags),
        Commands::Config(args) => dispatch_creator_config(args, rt, flags),
        _ => unreachable!("non-creator command routed to dispatch_creator"),
    }
}

fn dispatch_creator_template<'a>(
    args: template_cli::TemplateArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let audit_meta = match &args.action {
            TemplateAction::Create { template_name, .. } => {
                Some(("template.create", template_name.clone()))
            }
            TemplateAction::Update { id_or_name, .. } => {
                Some(("template.update", id_or_name.clone()))
            }
            TemplateAction::Delete { id_or_name } => Some(("template.delete", id_or_name.clone())),
            TemplateAction::Export {
                id_or_name,
                output: Some(_),
                ..
            } => Some(("template.export", id_or_name.clone())),
            _ => None,
        };
        let res = Box::pin(template_cli::run(args, &rt.creator_ctx))
            .await
            .map_err(AgentError::from);
        if let Some((act, target)) = audit_meta {
            rt.log_audit(flags, act, &target, None, &res, flags.dry_run);
        }
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_creator_live<'a>(
    args: live_cli::LiveArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let audit_meta = match &args.action {
            LiveAction::UpdateRoom { room_id, .. } => Some((
                "live.update-room",
                room_id.map_or_else(|| "my-room".into(), |r| r.to_string()),
            )),
            LiveAction::Start { room_id, .. } => Some((
                "live.start",
                room_id.map_or_else(|| "my-room".into(), |r| r.to_string()),
            )),
            LiveAction::Stop { room_id, .. } => Some((
                "live.stop",
                room_id.map_or_else(|| "my-room".into(), |r| r.to_string()),
            )),
            _ => None,
        };
        let res = Box::pin(live_cli::run(args, &rt.creator_ctx))
            .await
            .map_err(AgentError::from);
        if let Some((act, target)) = audit_meta {
            rt.log_audit(flags, act, &target, None, &res, flags.dry_run);
        }
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_creator_record<'a>(
    args: record_cli::RecordArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let audit_meta = match &args.action {
            RecordAction::Add { url, .. } => Some(("record.add", url.clone())),
            RecordAction::Update { id_or_url, .. } => Some(("record.update", id_or_url.clone())),
            RecordAction::Remove { id_or_url } => Some(("record.remove", id_or_url.clone())),
            RecordAction::Pause { id_or_url } => Some(("record.pause", id_or_url.clone())),
            RecordAction::Resume { id_or_url } => Some(("record.resume", id_or_url.clone())),
            RecordAction::StartOnce { url, .. } => Some(("record.start-once", url.clone())),
            RecordAction::Cleanup { older_than, .. } => {
                Some(("record.cleanup", older_than.clone()))
            }
            _ => None,
        };
        let res = Box::pin(record_cli::run(args, &rt.creator_ctx))
            .await
            .map_err(AgentError::from);
        if let Some((act, target)) = audit_meta {
            rt.log_audit(flags, act, &target, None, &res, flags.dry_run);
        }
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_creator_media<'a>(
    args: media_cli::MediaArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let audit_meta = media_audit_meta(&args.action);
        let res = Box::pin(media_cli::run(args, &rt.creator_ctx))
            .await
            .map_err(AgentError::from);
        if let Some((act, target)) = audit_meta {
            rt.log_audit(flags, act, &target, None, &res, flags.dry_run);
        }
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_creator_task<'a>(
    args: task_cli::TaskArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let audit_meta = match &args.action {
            TaskAction::Cancel { id, .. } => Some(("task.cancel", id.clone())),
            TaskAction::Retry { id, .. } => Some(("task.retry", id.clone())),
            _ => None,
        };
        let res = Box::pin(task_cli::run(args, &rt.creator_ctx))
            .await
            .map_err(AgentError::from);
        if let Some((act, target)) = audit_meta {
            rt.log_audit(flags, act, &target, None, &res, flags.dry_run);
        }
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_creator_config<'a>(
    args: config_cli::ConfigArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let audit_meta = match &args.action {
            ConfigAction::Set { key, .. } => Some(("config.set", key.clone())),
            ConfigAction::Init { output, .. } => Some((
                "config.init",
                output
                    .as_ref()
                    .map_or_else(|| "config.toml".into(), |p| p.display().to_string()),
            )),
            _ => None,
        };
        let res = Box::pin(config_cli::run_config(args, &rt.creator_ctx))
            .await
            .map_err(AgentError::from);
        if let Some((act, target)) = audit_meta {
            rt.log_audit(flags, act, &target, None, &res, flags.dry_run);
        }
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_ext<'a>(
    cmd: Commands,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
    log_handle: LogHandle,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    match cmd {
        Commands::Events(args) => dispatch_ext_events(args, rt, flags),
        Commands::Workflow(args) => dispatch_ext_workflow(args, rt, flags),
        Commands::Agent(args) => dispatch_ext_assistant(args, rt, flags),
        Commands::Plugin(args) => dispatch_ext_plugin(args, rt, flags),
        Commands::Skill(args) => dispatch_ext_skill(args, rt, flags),
        Commands::Mcp(args) => dispatch_ext_mcp(args, rt, log_handle),
        Commands::External(raw_args) => dispatch_ext_external(raw_args, rt, flags),
        _ => unreachable!("non-ext command routed to dispatch_ext"),
    }
}

fn dispatch_ext_events<'a>(
    args: events::EventsArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let is_listen = matches!(args.action, EventsSubcommand::Listen { .. });
        let audit_meta = match &args.action {
            EventsSubcommand::Emit { event_type, .. } => {
                Some(("events.emit", event_type.clone()))
            }
            _ => None,
        };
        let res = Box::pin(events::run(args, &rt.ext_ctx))
            .await
            .map_err(AgentError::from);
        if let Some((act, target)) = audit_meta {
            rt.log_audit(flags, act, &target, None, &res, flags.dry_run);
        }
        let (data, human) = res?;
        if is_listen {
            Ok(CommandDispatchOutcome::AlreadyEmitted)
        } else {
            Ok(CommandDispatchOutcome::Structured { data, human })
        }
    })
}

fn dispatch_ext_workflow<'a>(
    args: workflow::WorkflowArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let audit_meta = match &args.action {
            WorkflowSubcommand::Run { target, .. } => Some(("workflow.run", target.clone())),
            WorkflowSubcommand::Resume { run_id } => Some(("workflow.resume", run_id.clone())),
            WorkflowSubcommand::Init { target, .. } => Some(("workflow.init", target.clone())),
            _ => None,
        };
        let res = Box::pin(workflow::run(args, &rt.ext_ctx))
            .await
            .map_err(AgentError::from);
        if let Some((act, target)) = audit_meta {
            rt.log_audit(flags, act, &target, None, &res, flags.dry_run);
        }
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_ext_assistant<'a>(
    args: assistant::AgentArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let audit_meta = match &args.action {
            AgentSubcommand::Profile { action } => match action {
                ProfileSubcommand::Set { account, .. } => {
                    Some(("agent.profile.set", account.clone()))
                }
                ProfileSubcommand::Delete { account } => {
                    Some(("agent.profile.delete", account.clone()))
                }
                _ => None,
            },
            AgentSubcommand::Kb { action } => match action {
                KbSubcommand::Add { title, .. } => Some(("agent.kb.add", title.clone())),
                KbSubcommand::Remove { id } => Some(("agent.kb.remove", id.clone())),
                _ => None,
            },
            AgentSubcommand::Approvals { action } => match action {
                ApprovalsSubcommand::Approve { id, .. } => {
                    Some(("agent.approvals.approve", id.clone()))
                }
                ApprovalsSubcommand::Reject { id, .. } => {
                    Some(("agent.approvals.reject", id.clone()))
                }
                _ => None,
            },
            AgentSubcommand::ContextPack { .. } => None,
        };
        let res = Box::pin(assistant::run(args, &rt.ext_ctx))
            .await
            .map_err(AgentError::from);
        if let Some((act, target)) = audit_meta {
            rt.log_audit(flags, act, &target, None, &res, flags.dry_run);
        }
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_ext_plugin<'a>(
    args: plugin::PluginArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let audit_meta = match &args.action {
            PluginSubcommand::Install { source, .. } => Some(("plugin.install", source.clone())),
            PluginSubcommand::Upgrade { name, .. } => Some(("plugin.upgrade", name.clone())),
            PluginSubcommand::Remove { name } => Some(("plugin.remove", name.clone())),
            PluginSubcommand::Enable { name } => Some(("plugin.enable", name.clone())),
            PluginSubcommand::Disable { name } => Some(("plugin.disable", name.clone())),
            PluginSubcommand::Run { name, .. } => Some(("plugin.run", name.clone())),
            PluginSubcommand::Init { dir, .. } => Some(("plugin.init", dir.display().to_string())),
            _ => None,
        };
        let res = Box::pin(plugin::run(args, &rt.ext_ctx))
            .await
            .map_err(AgentError::from);
        if let Some((act, target)) = audit_meta {
            rt.log_audit(flags, act, &target, None, &res, flags.dry_run);
        }
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_ext_skill<'a>(
    args: agent_skill_cli::SkillArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let skill_spec = skill_write_spec(&args.action);
        if let Some(ref spec) = skill_spec {
            if flags.read_only {
                let err = AgentError::read_only_mode(&spec.action);
                let res: AgentResult<(Value, String)> = Err(err.clone());
                rt.log_audit(
                    flags,
                    &spec.action,
                    &spec.target,
                    Some(spec.params.clone()),
                    &res,
                    false,
                );
                return Err(err);
            }
            if !flags.dry_run && spec.high_risk {
                // Enforce non-interactive confirmation for destructive skill removals
                if let Err(err) = check_write_gate(flags, spec) {
                    let res: AgentResult<(Value, String)> = Err(err.clone());
                    rt.log_audit(
                        flags,
                        &spec.action,
                        &spec.target,
                        Some(spec.params.clone()),
                        &res,
                        false,
                    );
                    return Err(err);
                }
            }
        }
        let root = Cli::command();
        let res = agent_skill_cli::execute_with_options(
            args,
            Some(&rt.config_dir),
            Some(&root),
            flags.dry_run,
        )
        .map_err(AgentError::from);
        if let Some(spec) = skill_spec {
            rt.log_audit(
                flags,
                &spec.action,
                &spec.target,
                Some(spec.params),
                &res,
                flags.dry_run,
            );
        }
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_ext_mcp<'a>(
    args: mcp::McpArgs,
    rt: &'a ResolvedRuntime,
    log_handle: LogHandle,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let is_serve = matches!(args.action, McpSubcommand::Serve(_));
        let executor: Arc<dyn McpCommandExecutor> = Arc::new(InProcessMcpExecutor {
            account: rt.account_name.clone(),
            context: Some(rt.context_name.clone()),
            explicit_cookie: rt.explicit_cookie.clone(),
            proxy: rt.proxy.clone(),
            config_dir: rt.config_dir.clone(),
            log_handle,
        });
        let (data, human) = Box::pin(mcp::run_with_executor(args, &rt.ext_ctx, executor))
            .await
            .map_err(AgentError::from)?;
        if is_serve {
            Ok(CommandDispatchOutcome::AlreadyEmitted)
        } else {
            Ok(CommandDispatchOutcome::Structured { data, human })
        }
    })
}

fn dispatch_ext_external<'a>(
    raw_args: Vec<OsString>,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let Some(first_os) = raw_args.first() else {
            return Err(AgentError::invalid_argument("No subcommand specified"));
        };
        let cmd_name = first_os.to_string_lossy().into_owned();
        let rest: Vec<String> = raw_args[1..]
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();

        let mgr = PluginManager::new(&rt.config_dir);
        let installed = mgr.list_installed().map_err(AgentError::from)?;

        let mut matched: Option<(String, Vec<String>, bool)> = None;
        for (manifest, state) in installed {
            let enabled = state.as_ref().is_none_or(|s| s.enabled);
            if !enabled || manifest.kind != PluginKind::Command {
                continue;
            }
            if manifest.name == cmd_name {
                let is_mutating = manifest.commands.iter().any(|c| c.mutating);
                matched = Some((manifest.name, rest.clone(), is_mutating));
                break;
            }
            if let Some(cmd_spec) = manifest.commands.iter().find(|c| c.name == cmd_name) {
                let mut forwarded = Vec::with_capacity(rest.len() + 1);
                forwarded.push(cmd_name.clone());
                forwarded.extend(rest.clone());
                matched = Some((manifest.name, forwarded, cmd_spec.mutating));
                break;
            }
        }

        let Some((plugin_name, forwarded_args, is_mutating)) = matched else {
            return Err(AgentError::invalid_argument(format!(
                "Unknown command '{cmd_name}'"
            ))
            .with_hint(
                "Run `biliup commands` or `biliup --help` to list available built-in and plugin commands.",
            ));
        };

        if is_mutating && flags.read_only {
            let err = AgentError::read_only_mode(format!("plugin:{plugin_name}"));
            rt.log_audit(
                flags,
                "plugin.external",
                &plugin_name,
                None,
                &Err(err.clone()),
                false,
            );
            return Err(err);
        }

        let res = Box::pin(mgr.run_plugin(&plugin_name, &forwarded_args, &rt.ext_ctx))
            .await
            .map(|val| {
                let human = val
                    .get("stdout")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| serde_json::to_string_pretty(&val).unwrap_or_default());
                (val, human)
            })
            .map_err(AgentError::from);
        rt.log_audit(
            flags,
            "plugin.external",
            &plugin_name,
            Some(json!({ "args": forwarded_args })),
            &res,
            flags.dry_run,
        );
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_infra<'a>(
    cmd: Commands,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
    log_handle: LogHandle,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    match cmd {
        Commands::Server {
            action: Some(ServerAction::Status(status_args)),
            ..
        } => dispatch_infra_server_status(status_args, rt),
        Commands::Server {
            action: None,
            bind,
            port,
            auth,
            secure_session_cookie,
            config,
            controller,
            relay_listen,
            relay_url,
        } => dispatch_infra_server_start(
            ServeOptions {
                bind,
                port,
                auth,
                secure_session_cookie,
                config,
                user_cookie: rt.user_cookie.clone(),
                work_dir: rt.configured_work_dir.clone(),
                log_handle,
                listener: None,
                shutdown: None,
                ffmpeg: None,
                render_tools_dir: None,
                fleet: FleetOptions {
                    controller,
                    relay_listen,
                    relay_urls: relay_url,
                },
            },
        ),
        Commands::Node { action } => dispatch_infra_node(action, rt, flags),
        Commands::Season(args) => dispatch_infra_season(args, rt, flags),
        _ => unreachable!("non-infra command routed to dispatch_infra"),
    }
}

fn dispatch_infra_server_status<'a>(
    status_args: config_cli::ServerStatusArgs,
    rt: &'a ResolvedRuntime,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let (data, human) = Box::pin(config_cli::run_server_status(status_args, &rt.creator_ctx))
            .await
            .map_err(AgentError::from)?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_infra_server_start<'a>(
    opts: ServeOptions,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        Box::pin(serve(opts)).await.map_err(AgentError::from)?;
        Ok(CommandDispatchOutcome::AlreadyEmitted)
    })
}

fn dispatch_infra_node<'a>(
    action: NodeAction,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let audit_meta = match &action {
            NodeAction::Join { .. } => Some(("node.join", "data/node.json".to_string())),
            NodeAction::Leave => Some(("node.leave", "data/node.json".to_string())),
            NodeAction::Status => None,
        };
        let res = Box::pin(crate::node_cli::run_structured(action, &rt.work_dir, flags)).await;
        if let Some((act, target)) = audit_meta {
            rt.log_audit(flags, act, &target, None, &res, flags.dry_run);
        }
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_infra_season<'a>(
    args: season_cli::SeasonArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if let Some(spec) = season_write_spec(&args.action) {
            match check_write_gate(flags, &spec) {
                Ok(WriteGateOutcome::DryRun(preview)) => {
                    let pair = (preview.to_value(), preview.render_human());
                    let res = Ok(pair.clone());
                    rt.log_audit(
                        flags,
                        &spec.action,
                        &spec.target,
                        Some(spec.params),
                        &res,
                        true,
                    );
                    return Ok(CommandDispatchOutcome::Structured {
                        data: pair.0,
                        human: pair.1,
                    });
                }
                Ok(WriteGateOutcome::Proceed) => {
                    let res = Box::pin(season_cli::run_structured(
                        args,
                        rt.user_cookie.clone(),
                        proxy,
                    ))
                    .await
                    .map_err(AgentError::from);
                    rt.log_audit(
                        flags,
                        &spec.action,
                        &spec.target,
                        Some(spec.params),
                        &res,
                        false,
                    );
                    let (data, human) = res?;
                    return Ok(CommandDispatchOutcome::Structured { data, human });
                }
                Err(err) => {
                    let res: AgentResult<(Value, String)> = Err(err.clone());
                    rt.log_audit(
                        flags,
                        &spec.action,
                        &spec.target,
                        Some(spec.params),
                        &res,
                        false,
                    );
                    return Err(err);
                }
            }
        }
        let (data, human) = Box::pin(season_cli::run_structured(
            args,
            rt.user_cookie.clone(),
            proxy,
        ))
        .await
        .map_err(AgentError::from)?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_legacy<'a>(
    cmd: Commands,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    match cmd {
        Commands::Login => dispatch_legacy_login(rt, flags),
        Commands::Renew => dispatch_legacy_renew(rt, flags),
        Commands::Upload {
            video_path,
            config,
            line,
            limit,
            chunk_size,
            studio,
            submit,
        } => dispatch_legacy_upload(
            video_path,
            config,
            line,
            limit,
            chunk_size,
            studio,
            submit,
            rt,
            flags,
        ),
        Commands::Append {
            video_path,
            vid,
            line,
            limit,
            chunk_size,
            studio: _,
            submit,
        } => dispatch_legacy_append(video_path, vid, line, limit, chunk_size, submit, rt, flags),
        Commands::Show { vid } => dispatch_legacy_show(vid, rt, flags),
        Commands::Edit {
            vid,
            changes,
            to_end,
        } => dispatch_legacy_edit(vid, changes, to_end, rt, flags),
        Commands::Comments { vid, sort, pn, ps } => {
            dispatch_legacy_comments(vid, sort, pn, ps, rt, flags)
        }
        Commands::Reply {
            vid,
            rpid,
            message,
            execute,
        } => dispatch_legacy_reply(vid, rpid, message, execute, rt, flags),
        Commands::DumpFlv { file_name } => dispatch_legacy_dump_flv(file_name, rt, flags),
        Commands::Download {
            url,
            output,
            split_size,
            split_time,
            quality,
            list_formats,
            page,
            vod,
            live,
            extra,
        } => dispatch_legacy_download(
            url,
            output,
            split_size,
            split_time,
            quality,
            list_formats,
            page,
            vod,
            live,
            extra,
            rt,
            flags,
        ),
        Commands::List {
            is_pubing,
            pubed,
            not_pubed,
            from_page,
            max_pages,
        } => dispatch_legacy_list(is_pubing, pubed, not_pubed, from_page, max_pages, rt, flags),
        _ => unreachable!("non-legacy command routed to dispatch_legacy"),
    }
}

fn dispatch_legacy_login<'a>(
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        let target = redact_credential_path(&rt.user_cookie);
        let spec = WriteActionSpec::new("login", target.clone())
            .with_effect(format!("Authenticates interactively and writes {target}"));
        match check_write_gate(flags, &spec)? {
            WriteGateOutcome::DryRun(preview) => {
                let pair = (preview.to_value(), preview.render_human());
                rt.log_audit(flags, "login", &target, None, &Ok(pair.clone()), true);
                return Ok(CommandDispatchOutcome::Structured {
                    data: pair.0,
                    human: pair.1,
                });
            }
            WriteGateOutcome::Proceed => {}
        }
        if flags.is_non_interactive() {
            return Err(AgentError::interaction_required(
                "Interactive `biliup login` requires a terminal; use `biliup auth import` in non-interactive mode",
            ));
        }
        let res = Box::pin(login(rt.user_cookie.clone(), proxy))
            .await
            .map(|()| {
                (
                    json!({ "logged_in": true, "credential_file": target }),
                    format!("登录成功，凭据已保存到 {target}"),
                )
            })
            .map_err(AgentError::from);
        rt.log_audit(flags, "login", &target, None, &res, false);
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_legacy_renew<'a>(
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        let target = redact_credential_path(&rt.user_cookie);
        let spec = WriteActionSpec::new("renew", target.clone())
            .with_effect(format!("Refreshes Bilibili login credentials in {target}"));
        match check_write_gate(flags, &spec)? {
            WriteGateOutcome::DryRun(preview) => {
                let pair = (preview.to_value(), preview.render_human());
                rt.log_audit(flags, "renew", &target, None, &Ok(pair.clone()), true);
                return Ok(CommandDispatchOutcome::Structured {
                    data: pair.0,
                    human: pair.1,
                });
            }
            WriteGateOutcome::Proceed => {}
        }
        let res = if flags.is_machine_output() {
            Box::pin(credential::renew_login_info_file(&rt.user_cookie, proxy))
                .await
                .map(|_| {
                    (
                        json!({ "refreshed": true, "credential_file": target }),
                        "登录凭据刷新成功".to_string(),
                    )
                })
                .map_err(AgentError::from)
        } else {
            Box::pin(renew(rt.user_cookie.clone(), proxy))
                .await
                .map(|()| {
                    (
                        json!({ "refreshed": true, "credential_file": target }),
                        "登录凭据刷新成功".to_string(),
                    )
                })
                .map_err(AgentError::from)
        };
        rt.log_audit(flags, "renew", &target, None, &res, false);
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

#[allow(clippy::too_many_arguments)]
fn dispatch_legacy_upload<'a>(
    video_path: Vec<PathBuf>,
    config: Option<PathBuf>,
    line: Option<crate::UploadLine>,
    limit: usize,
    chunk_size: Option<usize>,
    studio: biliup::uploader::bilibili::Studio,
    submit: Option<SubmitOption>,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        let target = config
            .as_ref()
            .map(|c| c.display().to_string())
            .unwrap_or_else(|| {
                video_path
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            });
        let spec = WriteActionSpec::new("upload", target.clone())
            .with_params(json!({
                "title": studio.title,
                "tid": studio.tid,
                "config": config.as_ref().map(|p| p.display().to_string()),
                "files": video_path.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            }))
            .with_effect("Uploads video files and submits a new Bilibili archive")
            .high_risk(true);
        match check_write_gate(flags, &spec) {
            Ok(WriteGateOutcome::DryRun(preview)) => {
                let pair = (preview.to_value(), preview.render_human());
                rt.log_audit(
                    flags,
                    "upload",
                    &target,
                    Some(spec.params),
                    &Ok(pair.clone()),
                    true,
                );
                return Ok(CommandDispatchOutcome::Structured {
                    data: pair.0,
                    human: pair.1,
                });
            }
            Ok(WriteGateOutcome::Proceed) => {}
            Err(err) => {
                rt.log_audit(
                    flags,
                    "upload",
                    &target,
                    Some(spec.params),
                    &Err(err.clone()),
                    false,
                );
                return Err(err);
            }
        }
        let res = match config {
            None => {
                let video_path: Vec<_> = video_path.into_iter().map(expand_path).collect();
                Box::pin(upload_by_command(
                    studio,
                    rt.user_cookie.clone(),
                    video_path,
                    line,
                    limit,
                    chunk_size,
                    submit.unwrap_or(SubmitOption::App),
                    proxy,
                ))
                .await
                .map(|()| (json!({ "uploaded": true, "target": target }), String::new()))
                .map_err(AgentError::from)
            }
            Some(cfg) => Box::pin(upload_by_config(
                expand_path(cfg),
                rt.user_cookie.clone(),
                chunk_size,
                submit,
                proxy,
            ))
            .await
            .map(|()| (json!({ "uploaded": true, "target": target }), String::new()))
            .map_err(AgentError::from),
        };
        rt.log_audit(flags, "upload", &target, Some(spec.params), &res, false);
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

#[allow(clippy::too_many_arguments)]
fn dispatch_legacy_append<'a>(
    video_path: Vec<PathBuf>,
    vid: biliup::uploader::bilibili::Vid,
    line: Option<crate::UploadLine>,
    limit: usize,
    chunk_size: Option<usize>,
    submit: Option<SubmitOption>,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        let target = vid.to_string();
        let spec = WriteActionSpec::new("append", target.clone())
            .with_params(json!({
                "vid": target,
                "files": video_path.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            }))
            .with_effect(format!("Uploads and appends video parts to archive {vid}"))
            .high_risk(true);
        match check_write_gate(flags, &spec) {
            Ok(WriteGateOutcome::DryRun(preview)) => {
                let pair = (preview.to_value(), preview.render_human());
                rt.log_audit(
                    flags,
                    "append",
                    &target,
                    Some(spec.params),
                    &Ok(pair.clone()),
                    true,
                );
                return Ok(CommandDispatchOutcome::Structured {
                    data: pair.0,
                    human: pair.1,
                });
            }
            Ok(WriteGateOutcome::Proceed) => {}
            Err(err) => {
                rt.log_audit(
                    flags,
                    "append",
                    &target,
                    Some(spec.params),
                    &Err(err.clone()),
                    false,
                );
                return Err(err);
            }
        }
        let video_path: Vec<_> = video_path.into_iter().map(expand_path).collect();
        let res = Box::pin(append(
            rt.user_cookie.clone(),
            vid,
            video_path,
            line,
            limit,
            chunk_size,
            submit.unwrap_or(SubmitOption::App),
            proxy,
        ))
        .await
        .map(|()| (json!({ "appended": true, "vid": target }), String::new()))
        .map_err(AgentError::from);
        rt.log_audit(flags, "append", &target, Some(spec.params), &res, false);
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_legacy_show<'a>(
    vid: biliup::uploader::bilibili::Vid,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if flags.is_machine_output() {
            let bili = Box::pin(login_by_cookies(rt.user_cookie.clone(), proxy))
                .await
                .map_err(AgentError::from)?;
            let info = Box::pin(bili.video_data(&vid, proxy))
                .await
                .map_err(AgentError::from)?;
            let data = serde_json::to_value(&info).map_err(AgentError::from)?;
            let human = serde_json::to_string_pretty(&info).unwrap_or_default();
            Ok(CommandDispatchOutcome::Structured { data, human })
        } else {
            Box::pin(show(rt.user_cookie.clone(), vid, proxy))
                .await
                .map_err(AgentError::from)?;
            Ok(CommandDispatchOutcome::AlreadyEmitted)
        }
    })
}

fn dispatch_legacy_edit<'a>(
    vid: biliup::uploader::bilibili::Vid,
    changes: biliup::uploader::bilibili::ArchiveEdit,
    to_end: bool,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        let target = vid.to_string();
        let spec = WriteActionSpec::new("edit", target.clone())
            .with_params(json!({ "vid": target, "to_end": to_end }))
            .with_effect(format!("Updates metadata of Bilibili archive {vid}"));
        match check_write_gate(flags, &spec) {
            Ok(WriteGateOutcome::DryRun(preview)) => {
                let pair = (preview.to_value(), preview.render_human());
                rt.log_audit(
                    flags,
                    "edit",
                    &target,
                    Some(spec.params),
                    &Ok(pair.clone()),
                    true,
                );
                return Ok(CommandDispatchOutcome::Structured {
                    data: pair.0,
                    human: pair.1,
                });
            }
            Ok(WriteGateOutcome::Proceed) => {}
            Err(err) => {
                rt.log_audit(
                    flags,
                    "edit",
                    &target,
                    Some(spec.params),
                    &Err(err.clone()),
                    false,
                );
                return Err(err);
            }
        }
        let res = Box::pin(edit(rt.user_cookie.clone(), vid, changes, to_end, proxy))
            .await
            .map(|()| {
                (
                    json!({ "edited": true, "vid": target }),
                    format!("已更新稿件 {target}"),
                )
            })
            .map_err(AgentError::from);
        rt.log_audit(flags, "edit", &target, Some(spec.params), &res, false);
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_legacy_comments<'a>(
    vid: biliup::uploader::bilibili::Vid,
    sort: u8,
    pn: u32,
    ps: u32,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if flags.is_machine_output() {
            let bili = Box::pin(login_by_cookies(rt.user_cookie.clone(), proxy))
                .await
                .map_err(AgentError::from)?;
            let reply_list = Box::pin(bili.comments(&vid, sort, pn, ps, proxy))
                .await
                .map_err(AgentError::from)?;
            let replies = reply_list.replies.unwrap_or_default();
            let items: Vec<Value> = replies
                .iter()
                .map(|r| {
                    json!({
                        "rpid": r.rpid,
                        "uname": r.member.uname,
                        "message": r.content.message,
                    })
                })
                .collect();
            let data = json!({
                "vid": vid.to_string(),
                "sort": sort,
                "page": pn,
                "page_size": ps,
                "total": items.len(),
                "items": items,
            });
            Ok(CommandDispatchOutcome::Structured {
                data,
                human: String::new(),
            })
        } else {
            Box::pin(comments(rt.user_cookie.clone(), vid, sort, pn, ps, proxy))
                .await
                .map_err(AgentError::from)?;
            Ok(CommandDispatchOutcome::AlreadyEmitted)
        }
    })
}

fn dispatch_legacy_reply<'a>(
    vid: biliup::uploader::bilibili::Vid,
    rpid: u64,
    message: String,
    execute: bool,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        let target = format!("{vid}#rpid={rpid}");
        let is_dry = !execute || flags.dry_run;
        if execute && flags.read_only {
            let err = AgentError::read_only_mode("reply");
            rt.log_audit(flags, "reply", &target, None, &Err(err.clone()), false);
            return Err(err);
        }
        if is_dry {
            let preview = agent::DryRunPreview::new(
                "reply",
                target.clone(),
                json!({ "vid": vid.to_string(), "rpid": rpid, "message": message }),
                vec![format!("Posts reply to comment {rpid} on {vid}")],
            );
            let human = format!(
                "dry-run: reply to {vid} rpid={rpid}\n{message}\nuse --execute to send"
            );
            let pair = (preview.to_value(), human);
            rt.log_audit(flags, "reply", &target, None, &Ok(pair.clone()), true);
            return Ok(CommandDispatchOutcome::Structured {
                data: pair.0,
                human: pair.1,
            });
        }
        let spec = WriteActionSpec::new("reply", target.clone())
            .with_params(json!({ "vid": vid.to_string(), "rpid": rpid, "message": message }))
            .with_effect(format!("Posts public reply to comment {rpid} on {vid}"))
            .high_risk(true);
        // Legacy `--execute` already expresses explicit intent in human mode, while
        // `--json` / `--no-interactive` still enforces `--yes` unless confirmed.
        if flags.is_machine_output() || flags.no_interactive {
            if let Err(err) = check_write_gate(flags, &spec) {
                rt.log_audit(
                    flags,
                    "reply",
                    &target,
                    Some(spec.params),
                    &Err(err.clone()),
                    false,
                );
                return Err(err);
            }
        }
        if flags.is_machine_output() {
            let res = async {
                let bili = Box::pin(login_by_cookies(rt.user_cookie.clone(), proxy))
                    .await
                    .map_err(AgentError::from)?;
                let ret = Box::pin(bili.reply_comment(&vid, rpid, &message, proxy))
                    .await
                    .map_err(AgentError::from)?;
                Ok((ret, format!("已回复 {vid} rpid={rpid}")))
            }
            .await;
            rt.log_audit(flags, "reply", &target, Some(spec.params), &res, false);
            let (data, human) = res?;
            Ok(CommandDispatchOutcome::Structured { data, human })
        } else {
            let res = Box::pin(reply(
                rt.user_cookie.clone(),
                vid,
                rpid,
                message,
                true,
                proxy,
            ))
            .await
            .map(|()| (json!({ "replied": true }), String::new()))
            .map_err(AgentError::from);
            rt.log_audit(flags, "reply", &target, Some(spec.params), &res, false);
            res?;
            Ok(CommandDispatchOutcome::AlreadyEmitted)
        }
    })
}

fn dispatch_legacy_dump_flv<'a>(
    file_name: PathBuf,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let expanded = expand_path(file_name);
        let target = expanded.display().to_string();
        let spec = WriteActionSpec::new("dump-flv", target.clone())
            .with_effect(format!("Writes FLV metadata JSON next to {target}"));
        match check_write_gate(flags, &spec)? {
            WriteGateOutcome::DryRun(preview) => {
                let pair = (preview.to_value(), preview.render_human());
                rt.log_audit(flags, "dump-flv", &target, None, &Ok(pair.clone()), true);
                return Ok(CommandDispatchOutcome::Structured {
                    data: pair.0,
                    human: pair.1,
                });
            }
            WriteGateOutcome::Proceed => {}
        }
        let res = generate_json(expanded.clone())
            .map(|()| {
                let out_path = expanded.with_extension("json");
                (
                    json!({
                        "input": target,
                        "output": out_path.display().to_string(),
                    }),
                    format!("FLV metadata written to {}", out_path.display()),
                )
            })
            .map_err(AgentError::from);
        rt.log_audit(flags, "dump-flv", &target, None, &res, false);
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

#[allow(clippy::too_many_arguments)]
fn dispatch_legacy_download<'a>(
    url: String,
    output: String,
    split_size: Option<u64>,
    split_time: Option<humantime::Duration>,
    quality: Option<String>,
    list_formats: bool,
    page: Option<usize>,
    vod: bool,
    live: bool,
    extra: crate::downloader::DownloadExtraArgs,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if list_formats {
            let (data, human) = Box::pin(probe_vod_formats_structured(
                &url,
                Some(rt.user_cookie.as_path()),
                proxy,
                page,
            ))
            .await
            .map_err(AgentError::from)?;
            return Ok(CommandDispatchOutcome::Structured { data, human });
        }

        let spec = WriteActionSpec::new("download", url.clone())
            .with_params(json!({
                "url": url,
                "output": output,
                "quality": quality,
                "page": page,
                "vod": vod,
                "live": live,
                "audio_only": extra.audio_only,
                "cover_only": extra.cover_only,
                "subtitle_only": extra.subtitle_only,
                "all_pages": extra.all_pages,
                "pages": extra.pages,
                "subtitle_lang": extra.subtitle_lang,
            }))
            .with_effect(format!("Downloads media from {url} to '{output}'"));

        match check_write_gate(flags, &spec) {
            Ok(WriteGateOutcome::DryRun(preview)) => {
                let pair = (preview.to_value(), preview.render_human());
                rt.log_audit(
                    flags,
                    "download",
                    &url,
                    Some(spec.params),
                    &Ok(pair.clone()),
                    true,
                );
                return Ok(CommandDispatchOutcome::Structured {
                    data: pair.0,
                    human: pair.1,
                });
            }
            Ok(WriteGateOutcome::Proceed) => {}
            Err(err) => {
                rt.log_audit(
                    flags,
                    "download",
                    &url,
                    Some(spec.params),
                    &Err(err.clone()),
                    false,
                );
                return Err(err);
            }
        }

        let opts = DownloadCliOptions {
            quality,
            list_formats: false,
            page,
            force_vod: vod,
            force_live: live,
        }
        .with_extra(extra);
        let res = Box::pin(download_with_extended_options(
            &url,
            output.clone(),
            split_size,
            split_time,
            Some(rt.user_cookie.as_path()),
            proxy,
            opts,
        ))
        .await
        .map(|()| {
            (
                json!({ "downloaded": true, "url": url, "output": output }),
                String::new(),
            )
        })
        .map_err(AgentError::from);
        rt.log_audit(flags, "download", &url, Some(spec.params), &res, false);
        let (data, human) = res?;
        Ok(CommandDispatchOutcome::Structured { data, human })
    })
}

fn dispatch_legacy_list<'a>(
    is_pubing: bool,
    pubed: bool,
    not_pubed: bool,
    from_page: u32,
    max_pages: Option<u32>,
    rt: &'a ResolvedRuntime,
    flags: &'a GlobalAgentFlags,
) -> BoxFuture<'a, AgentResult<CommandDispatchOutcome>> {
    Box::pin(async move {
        let proxy = rt.proxy.as_deref();
        if flags.is_machine_output() {
            let status = match (is_pubing, pubed, not_pubed) {
                (true, false, false) => "is_pubing",
                (false, true, false) => "pubed",
                (false, false, true) => "not_pubed",
                _ => "is_pubing,pubed,not_pubed",
            };
            let bili = Box::pin(login_by_cookies(rt.user_cookie.clone(), proxy))
                .await
                .map_err(AgentError::from)?;
            let archives = Box::pin(bili.recent_archives(status, from_page, max_pages))
                .await
                .map_err(AgentError::from)?;
            let items: Vec<Value> = archives
                .iter()
                .map(|arc| {
                    json!({
                        "aid": arc.aid,
                        "bvid": arc.bvid,
                        "title": arc.title,
                        "state": arc.state,
                        "state_desc": arc.state_desc,
                        "dtime": arc.dtime,
                    })
                })
                .collect();
            let data = json!({
                "status": status,
                "from_page": from_page,
                "total": items.len(),
                "items": items,
            });
            Ok(CommandDispatchOutcome::Structured {
                data,
                human: String::new(),
            })
        } else {
            Box::pin(list(
                rt.user_cookie.clone(),
                is_pubing,
                pubed,
                not_pubed,
                proxy,
                from_page,
                max_pages,
            ))
            .await
            .map_err(AgentError::from)?;
            Ok(CommandDispatchOutcome::AlreadyEmitted)
        }
    })
}

/// Applies validated `--stdin-json` object fields to matching CLI command parameters.
fn apply_stdin_json_overrides(command: &mut Commands, overrides: &Map<String, Value>) {
    let get_str = |k: &str| overrides.get(k).and_then(Value::as_str).map(str::to_string);
    match command {
        Commands::Config(cfg) => {
            if let ConfigAction::Set { key, value, .. } = &mut cfg.action {
                if let Some(k) = get_str("key") {
                    *key = k;
                }
                if let Some(v) = overrides.get("value") {
                    *value = match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                }
            }
        }
        Commands::Comment(c) => match &mut c.action {
            CommentAction::Add { message, .. } | CommentAction::Reply { message, .. } => {
                if let Some(m) = get_str("message") {
                    *message = m;
                }
            }
            _ => {}
        },
        Commands::Dynamic(d) => match &mut d.action {
            DynamicAction::Post { text, .. } | DynamicAction::Repost { text, .. } => {
                if let Some(t) = get_str("text") {
                    *text = t;
                }
            }
            _ => {}
        },
        Commands::Message(m) => {
            if let MessageAction::Send { text, .. } = &mut m.action
                && let Some(t) = get_str("text")
            {
                *text = t;
            }
        }
        Commands::Reply { message, .. } => {
            if let Some(m) = get_str("message") {
                *message = m;
            }
        }
        Commands::Edit { changes, .. } => {
            if let Some(t) = get_str("title") {
                changes.title = Some(t);
            }
            if let Some(d) = get_str("desc") {
                changes.desc = Some(d);
            }
            if let Some(tag) = get_str("tag") {
                changes.tag = Some(tag);
            }
        }
        Commands::Video(v) => {
            if let UnifiedVideoSubcommand::Write(VideoWriteAction::Edit { changes, .. }) =
                &mut v.action
            {
                if let Some(t) = get_str("title") {
                    changes.title = Some(t);
                }
                if let Some(d) = get_str("desc") {
                    changes.desc = Some(d);
                }
                if let Some(tag) = get_str("tag") {
                    changes.tag = Some(tag);
                }
            }
        }
        Commands::Workflow(w) => {
            if let WorkflowSubcommand::Run { inputs, .. } = &mut w.action
                && let Some(Value::Object(input_map)) = overrides.get("inputs")
            {
                for (k, v) in input_map {
                    let v_str = match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    inputs.push(format!("{k}={v_str}"));
                }
            }
        }
        _ => {}
    }
}

async fn run_gated_community_write<F, Fut>(
    rt: &ResolvedRuntime,
    flags: &GlobalAgentFlags,
    spec: WriteActionSpec,
    exec: F,
) -> AgentResult<CommandDispatchOutcome>
where
    F: FnOnce(WriteGate) -> Fut,
    Fut: std::future::Future<Output = AgentResult<(Value, String)>>,
{
    match check_write_gate(flags, &spec) {
        Ok(WriteGateOutcome::DryRun(preview)) => {
            let pair = (preview.to_value(), preview.render_human());
            rt.log_audit(
                flags,
                &spec.action,
                &spec.target,
                Some(spec.params),
                &Ok(pair.clone()),
                true,
            );
            Ok(CommandDispatchOutcome::Structured {
                data: pair.0,
                human: pair.1,
            })
        }
        Ok(WriteGateOutcome::Proceed) => {
            let res = exec(WriteGate::confirmed()).await;
            rt.log_audit(
                flags,
                &spec.action,
                &spec.target,
                Some(spec.params),
                &res,
                false,
            );
            let (data, human) = res?;
            Ok(CommandDispatchOutcome::Structured { data, human })
        }
        Err(err) => {
            rt.log_audit(
                flags,
                &spec.action,
                &spec.target,
                Some(spec.params),
                &Err(err.clone()),
                false,
            );
            Err(err)
        }
    }
}

fn user_bili_allows_guest(action: &UserSubcommand) -> bool {
    match action {
        UserSubcommand::Me | UserSubcommand::Mutuals { .. } => false,
        UserSubcommand::Following { uid, .. }
        | UserSubcommand::Followers { uid, .. }
        | UserSubcommand::Likes { uid }
        | UserSubcommand::Coins { uid } => uid.is_some(),
        _ => true,
    }
}

fn video_write_audit_meta(action: &VideoWriteAction) -> Option<(&'static str, String)> {
    match action {
        VideoWriteAction::UploadFile { video_paths, .. } => Some((
            "video.upload-file",
            video_paths
                .first()
                .map_or_else(|| "files".into(), |p| p.display().to_string()),
        )),
        VideoWriteAction::UploadCover { image_path } => {
            Some(("video.upload-cover", image_path.display().to_string()))
        }
        VideoWriteAction::Publish { draft, config, .. } => Some((
            "video.publish",
            draft
                .clone()
                .or_else(|| config.as_ref().map(|p| p.display().to_string()))
                .unwrap_or_else(|| "studio".into()),
        )),
        VideoWriteAction::Upload {
            video_paths,
            config,
            ..
        } => Some((
            "video.upload",
            config
                .as_ref()
                .map(|p| p.display().to_string())
                .or_else(|| video_paths.first().map(|p| p.display().to_string()))
                .unwrap_or_else(|| "upload".into()),
        )),
        VideoWriteAction::Draft(d) => match &d.action {
            video_write_cli::DraftAction::Save { name, .. } => {
                Some(("video.draft.save", name.clone()))
            }
            video_write_cli::DraftAction::Delete { name } => {
                Some(("video.draft.delete", name.clone()))
            }
            video_write_cli::DraftAction::Publish { name, .. } => {
                Some(("video.draft.publish", name.clone()))
            }
            _ => None,
        },
        VideoWriteAction::Edit { vid, .. } => Some(("video.edit", vid.to_string())),
        VideoWriteAction::Visibility { vid, .. } => Some(("video.visibility", vid.to_string())),
        VideoWriteAction::Append { vid, .. } => Some(("video.append", vid.to_string())),
        VideoWriteAction::Delete { vid } => Some(("video.delete", vid.to_string())),
        VideoWriteAction::List { .. }
        | VideoWriteAction::Status { .. }
        | VideoWriteAction::Precheck { .. }
        | VideoWriteAction::Categories
        | VideoWriteAction::RecommendTags { .. } => None,
    }
}

fn media_audit_meta(action: &MediaAction) -> Option<(&'static str, String)> {
    match action {
        MediaAction::Repair { input, .. } => Some(("media.repair", input.display().to_string())),
        MediaAction::Remux { input, .. } => Some(("media.remux", input.display().to_string())),
        MediaAction::Clip { input, .. } => Some(("media.clip", input.display().to_string())),
        MediaAction::Split { input, .. } => Some(("media.split", input.display().to_string())),
        MediaAction::Concat { inputs, .. } => Some((
            "media.concat",
            inputs
                .first()
                .map_or_else(|| "inputs".into(), |p| p.display().to_string()),
        )),
        MediaAction::ExtractAudio { input, .. } => {
            Some(("media.extract-audio", input.display().to_string()))
        }
        MediaAction::Mux { output, .. } => Some(("media.mux", output.display().to_string())),
        MediaAction::Thumbnail { input, .. } => {
            Some(("media.thumbnail", input.display().to_string()))
        }
        MediaAction::RenderDanmaku { output, .. } => {
            Some(("media.render-danmaku", output.display().to_string()))
        }
        MediaAction::Transcribe {
            input,
            output: Some(_),
            ..
        } => Some(("media.transcribe", input.display().to_string())),
        MediaAction::Info { .. }
        | MediaAction::Keyframes { .. }
        | MediaAction::Highlights { .. }
        | MediaAction::Transcribe { output: None, .. } => None,
    }
}

fn season_write_spec(action: &SeasonAction) -> Option<WriteActionSpec> {
    match action {
        SeasonAction::Add { section_id, vids } => Some(
            WriteActionSpec::new("season.add", format!("section:{section_id}"))
                .with_params(json!({
                    "section_id": section_id,
                    "vids": vids.iter().map(ToString::to_string).collect::<Vec<_>>(),
                }))
                .with_effect(format!(
                    "Adds {} video(s) to collection section {section_id}",
                    vids.len()
                )),
        ),
        SeasonAction::Remove { episode_id } => Some(
            WriteActionSpec::new("season.remove", format!("episode:{episode_id}"))
                .with_params(json!({ "episode_id": episode_id }))
                .with_effect(format!("Removes episode {episode_id} from collection"))
                .high_risk(true),
        ),
        SeasonAction::Sort {
            section_id,
            episode_ids,
            reverse,
            season_id,
        } => Some(
            WriteActionSpec::new("season.sort", format!("section:{section_id}"))
                .with_params(json!({
                    "section_id": section_id,
                    "season_id": season_id,
                    "episode_ids": episode_ids,
                    "reverse": reverse,
                }))
                .with_effect(format!("Reorders episodes in collection section {section_id}")),
        ),
        SeasonAction::List | SeasonAction::Sections { .. } => None,
    }
}

fn history_write_spec(action: &HistoryAction) -> Option<WriteActionSpec> {
    match action {
        HistoryAction::SyncIndex { days, max_items } => Some(
            WriteActionSpec::new("history.sync-index", "library/history.jsonl")
                .with_params(json!({ "days": days, "max_items": max_items }))
                .with_effect("Syncs recent watch history into local private JSONL index"),
        ),
        HistoryAction::Export {
            output: Some(path),
            days,
            max_items,
            format,
        } => Some(
            WriteActionSpec::new("history.export", path.display().to_string())
                .with_params(json!({
                    "days": days,
                    "max_items": max_items,
                    "format": format.as_str(),
                    "output": path.display().to_string(),
                }))
                .with_effect(format!("Exports watch history to {}", path.display())),
        ),
        _ => None,
    }
}

fn watchlater_write_spec(action: &WatchlaterAction) -> Option<WriteActionSpec> {
    match action {
        WatchlaterAction::Add { vid } => Some(
            WriteActionSpec::new("watchlater.add", vid.clone())
                .with_params(json!({ "vid": vid }))
                .with_effect(format!("Adds {vid} to Bilibili Watch-Later queue")),
        ),
        WatchlaterAction::Remove { vid } => Some(
            WriteActionSpec::new("watchlater.remove", vid.clone())
                .with_params(json!({ "vid": vid }))
                .with_effect(format!("Removes {vid} from Bilibili Watch-Later queue")),
        ),
        WatchlaterAction::ClearViewed => Some(
            WriteActionSpec::new("watchlater.clear-viewed", "watchlater")
                .with_effect("Clears all viewed videos from Watch-Later queue")
                .high_risk(true),
        ),
        WatchlaterAction::List => None,
    }
}

fn favorite_write_spec(action: &FavoriteAction) -> Option<WriteActionSpec> {
    match action {
        FavoriteAction::Create {
            title,
            intro,
            private,
        } => Some(
            WriteActionSpec::new("favorite.create", title.clone())
                .with_params(json!({ "title": title, "intro": intro, "private": private }))
                .with_effect(format!("Creates Bilibili favorite folder '{title}'")),
        ),
        FavoriteAction::Edit {
            media_id,
            title,
            intro,
            private,
        } => Some(
            WriteActionSpec::new("favorite.edit", media_id.to_string())
                .with_params(json!({
                    "media_id": media_id,
                    "title": title,
                    "intro": intro,
                    "private": private,
                }))
                .with_effect(format!("Edits favorite folder {media_id}")),
        ),
        FavoriteAction::Delete { media_id } => Some(
            WriteActionSpec::new("favorite.delete", media_id.to_string())
                .with_params(json!({ "media_id": media_id }))
                .with_effect(format!("Permanently deletes favorite folder {media_id}"))
                .high_risk(true),
        ),
        FavoriteAction::Add { media_id, vid } => Some(
            WriteActionSpec::new("favorite.add", format!("{media_id}:{vid}"))
                .with_params(json!({ "media_id": media_id, "vid": vid }))
                .with_effect(format!("Adds {vid} to favorite folder {media_id}")),
        ),
        FavoriteAction::Remove { media_id, vid } => Some(
            WriteActionSpec::new("favorite.remove", format!("{media_id}:{vid}"))
                .with_params(json!({ "media_id": media_id, "vid": vid }))
                .with_effect(format!("Removes {vid} from favorite folder {media_id}")),
        ),
        FavoriteAction::Move {
            src_media_id,
            tar_media_id,
            vids,
        } => Some(
            WriteActionSpec::new("favorite.move", format!("{src_media_id}->{tar_media_id}"))
                .with_params(json!({
                    "src_media_id": src_media_id,
                    "tar_media_id": tar_media_id,
                    "vids": vids,
                }))
                .with_effect(format!(
                    "Moves {} video(s) from folder {src_media_id} to {tar_media_id}",
                    vids.len()
                )),
        ),
        FavoriteAction::Clean { media_id } => Some(
            WriteActionSpec::new("favorite.clean", media_id.to_string())
                .with_params(json!({ "media_id": media_id }))
                .with_effect(format!("Removes invalid videos from favorite folder {media_id}"))
                .high_risk(true),
        ),
        FavoriteAction::List { .. } | FavoriteAction::Items { .. } => None,
    }
}

fn comment_write_spec(action: &CommentAction) -> Option<WriteActionSpec> {
    match action {
        CommentAction::Add { vid, message } => Some(
            WriteActionSpec::new("comment.add", vid.clone())
                .with_params(json!({ "vid": vid, "message": message }))
                .with_effect(format!("Posts public comment on {vid}"))
                .high_risk(true),
        ),
        CommentAction::Reply {
            vid,
            rpid,
            message,
            root,
        } => Some(
            WriteActionSpec::new("comment.reply", format!("{vid}#{rpid}"))
                .with_params(json!({
                    "vid": vid,
                    "rpid": rpid,
                    "root": root,
                    "message": message,
                }))
                .with_effect(format!("Posts public reply to comment {rpid} on {vid}"))
                .high_risk(true),
        ),
        CommentAction::Delete { vid, rpid } => Some(
            WriteActionSpec::new("comment.delete", format!("{vid}#{rpid}"))
                .with_params(json!({ "vid": vid, "rpid": rpid }))
                .with_effect(format!("Deletes comment {rpid} on {vid}"))
                .high_risk(true),
        ),
        CommentAction::Top { vid, rpid, unpin } => Some(
            WriteActionSpec::new("comment.top", format!("{vid}#{rpid}"))
                .with_params(json!({ "vid": vid, "rpid": rpid, "unpin": unpin }))
                .with_effect(if *unpin {
                    format!("Unpins comment {rpid} on {vid}")
                } else {
                    format!("Pins comment {rpid} on {vid}")
                })
                .high_risk(true),
        ),
        CommentAction::Export {
            vid,
            output: Some(path),
            ..
        } => Some(
            WriteActionSpec::new("comment.export", path.display().to_string())
                .with_params(json!({ "vid": vid, "output": path.display().to_string() }))
                .with_effect(format!("Exports comments of {vid} to {}", path.display())),
        ),
        CommentAction::Draft { action } => match action {
            DraftAction::Create {
                vid,
                message,
                rpid,
                target_user,
            } => Some(
                WriteActionSpec::new("comment.draft.create", vid.clone())
                    .with_params(json!({
                        "vid": vid,
                        "rpid": rpid,
                        "target_user": target_user,
                        "message": message,
                    }))
                    .with_effect("Saves comment reply draft locally"),
            ),
            DraftAction::Send { draft_id } => Some(
                WriteActionSpec::new("comment.draft.send", draft_id.clone())
                    .with_params(json!({ "draft_id": draft_id }))
                    .with_effect(format!("Publishes local comment draft '{draft_id}' to Bilibili"))
                    .high_risk(true),
            ),
            DraftAction::Delete { draft_id } => Some(
                WriteActionSpec::new("comment.draft.delete", draft_id.clone())
                    .with_params(json!({ "draft_id": draft_id }))
                    .with_effect(format!("Deletes local comment draft '{draft_id}'"))
                    .high_risk(true),
            ),
            DraftAction::List => None,
        },
        _ => None,
    }
}

fn danmaku_write_spec(action: &DanmakuAction) -> Option<WriteActionSpec> {
    match action {
        DanmakuAction::Send {
            vid,
            text,
            at,
            page,
            color,
            ..
        } => Some(
            WriteActionSpec::new("danmaku.send", vid.clone())
                .with_params(json!({
                    "vid": vid,
                    "text": text,
                    "at": at,
                    "page": page,
                    "color": color,
                }))
                .with_effect(format!("Sends public danmaku on {vid} at {at}s"))
                .high_risk(true),
        ),
        DanmakuAction::Export {
            vid,
            output: Some(path),
            ..
        } => Some(
            WriteActionSpec::new("danmaku.export", path.display().to_string())
                .with_params(json!({ "vid": vid, "output": path.display().to_string() }))
                .with_effect(format!("Exports danmaku of {vid} to {}", path.display())),
        ),
        _ => None,
    }
}

fn dynamic_write_spec(action: &DynamicAction) -> Option<WriteActionSpec> {
    match action {
        DynamicAction::Post { text, images } => Some(
            WriteActionSpec::new("dynamic.post", "dynamic")
                .with_params(json!({
                    "text": text,
                    "images": images.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                }))
                .with_effect("Publishes a public Bilibili dynamic post")
                .high_risk(true),
        ),
        DynamicAction::Repost { target, text } => Some(
            WriteActionSpec::new("dynamic.repost", target.clone())
                .with_params(json!({ "target": target, "text": text }))
                .with_effect(format!("Publicly reposts '{target}'"))
                .high_risk(true),
        ),
        DynamicAction::Delete { dynamic_id } => Some(
            WriteActionSpec::new("dynamic.delete", dynamic_id.clone())
                .with_params(json!({ "dynamic_id": dynamic_id }))
                .with_effect(format!("Permanently deletes dynamic {dynamic_id}"))
                .high_risk(true),
        ),
        _ => None,
    }
}

fn message_write_spec(action: &MessageAction) -> Option<WriteActionSpec> {
    match action {
        MessageAction::Send { talker_id, text } => Some(
            WriteActionSpec::new("message.send", talker_id.to_string())
                .with_params(json!({ "talker_id": talker_id, "text": text }))
                .with_effect(format!("Sends private direct message to uid {talker_id}"))
                .high_risk(true),
        ),
        MessageAction::Ack {
            talker_id,
            ack_seqno,
        } => Some(
            WriteActionSpec::new("message.ack", talker_id.to_string())
                .with_params(json!({ "talker_id": talker_id, "ack_seqno": ack_seqno }))
                .with_effect(format!(
                    "Marks private message session with user {talker_id} as read up to seqno {ack_seqno}"
                )),
        ),
        _ => None,
    }
}

fn analytics_write_spec(action: &AnalyticsAction) -> Option<WriteActionSpec> {
    match action {
        AnalyticsAction::Snapshot {
            action: SnapshotAction::Save { days },
        } => Some(
            WriteActionSpec::new("analytics.snapshot.save", "analytics/snapshots")
                .with_params(json!({ "days": days }))
                .with_effect("Saves creator analytics snapshot to local config directory"),
        ),
        AnalyticsAction::Export {
            output: Some(path),
            days,
            ..
        } => Some(
            WriteActionSpec::new("analytics.export", path.display().to_string())
                .with_params(json!({ "days": days, "output": path.display().to_string() }))
                .with_effect(format!("Exports creator analytics report to {}", path.display())),
        ),
        _ => None,
    }
}

fn skill_write_spec(action: &SkillAction) -> Option<WriteActionSpec> {
    match action {
        SkillAction::Install {
            name,
            all,
            agent,
            target_dir,
            force,
        } => Some(
            WriteActionSpec::new(
                "skill.install",
                name.clone().unwrap_or_else(|| "all".to_string()),
            )
            .with_params(json!({
                "name": name,
                "all": all,
                "agent": agent,
                "target_dir": target_dir.as_ref().map(|p| p.display().to_string()),
                "force": force,
            }))
            .with_effect("Installs Agent SKILL.md files to target skills directory"),
        ),
        SkillAction::Update {
            name,
            all,
            agent,
            target_dir,
        } => Some(
            WriteActionSpec::new(
                "skill.update",
                name.clone().unwrap_or_else(|| "all".to_string()),
            )
            .with_params(json!({
                "name": name,
                "all": all,
                "agent": agent,
                "target_dir": target_dir.as_ref().map(|p| p.display().to_string()),
            }))
            .with_effect("Updates managed Agent SKILL.md files"),
        ),
        SkillAction::Remove {
            name,
            all,
            agent,
            target_dir,
            force,
        } => Some(
            WriteActionSpec::new(
                "skill.remove",
                name.clone().unwrap_or_else(|| "all".to_string()),
            )
            .with_params(json!({
                "name": name,
                "all": all,
                "agent": agent,
                "target_dir": target_dir.as_ref().map(|p| p.display().to_string()),
                "force": force,
            }))
            .with_effect("Removes installed Agent skill directories")
            .high_risk(true),
        ),
        SkillAction::List | SkillAction::Show { .. } | SkillAction::Verify => None,
    }
}

/// Options for [`serve`]; the fields mirror `biliup server`.
pub struct ServeOptions {
    pub bind: String,
    pub port: u16,
    pub auth: bool,
    pub secure_session_cookie: bool,
    pub config: Option<PathBuf>,
    pub user_cookie: PathBuf,
    /// The server keeps `data/`, `ds_update.log` and recordings relative to the
    /// working directory. When set, the directory is created and the whole
    /// process switches to it before the server starts.
    pub work_dir: Option<PathBuf>,
    pub log_handle: LogHandle,
    /// Serve on this already-bound socket instead of binding `bind`:`port`, so
    /// the host knows the actual port (e.g. after falling back to port 0).
    pub listener: Option<std::net::TcpListener>,
    /// Stop the server when this future completes. When set, the server does
    /// not install its own Ctrl+C / SIGTERM handlers; the host owns signals.
    pub shutdown: Option<BoxFuture<'static, ()>>,
    /// An ffmpeg shipped with the host (the desktop app passes the one in its
    /// installer). Used when the `ffmpeg_path` setting is empty, before `PATH`.
    pub ffmpeg: Option<PathBuf>,
    /// Render tools directory shipped with the host: the `fonts/` shared by
    /// the danmaku preview and FFmpeg. (Danmaku conversion is built in.)
    pub render_tools_dir: Option<PathBuf>,
    /// Fleet controller options (`--controller`, `--relay-listen`, `--relay-url`).
    /// By default the controller is ready while local recording stays unmanaged;
    /// existing `data/node.json` or a join ticket selects the node role instead.
    pub fleet: FleetOptions,
}

/// Generates a 256-bit cryptographically random hex token for bootstrapping a
/// local desktop WebView session via [`serve_with_desktop_token`].
pub fn generate_desktop_session_token() -> String {
    crate::server::api::desktop_session::generate_token()
}

/// Runs the Web server until shutdown. It only needs a tokio runtime, so an
/// embedding host (e.g. the desktop app) can spawn it on its own runtime after
/// calling [`init_tracing_with`].
pub async fn serve(opts: ServeOptions) -> AppResult<()> {
    serve_with_desktop_token(opts, None).await
}

/// Like [`serve`], with an optional per-launch desktop session token. When
/// `desktop_session_token` is `Some`, `/__desktop_session?token=<token>` issues
/// an `HttpOnly; SameSite=Strict` cookie and all `/v1/*` API & WebSocket routes
/// reject requests without that cookie (`401 Unauthorized`).
pub async fn serve_with_desktop_token(
    opts: ServeOptions,
    desktop_session_token: Option<String>,
) -> AppResult<()> {
    if let Some(dir) = &opts.work_dir {
        std::fs::create_dir_all(dir)
            .and_then(|()| std::env::set_current_dir(dir))
            .change_context(AppError::Unknown)
            .attach_with(|| format!("could not switch to work dir {}", dir.display()))?;
    }
    crate::tools::set_bundled_ffmpeg(opts.ffmpeg);
    crate::tools::set_bundled_render_tools(opts.render_tools_dir);
    let listener = match opts.listener {
        Some(listener) => listener
            .set_nonblocking(true)
            .and_then(|()| tokio::net::TcpListener::from_std(listener))
            .change_context(AppError::Unknown)?,
        None => crate::bind((&opts.bind, opts.port), opts.auth).await?,
    };
    crate::serve_on_with_desktop_token(
        listener,
        opts.auth,
        opts.secure_session_cookie,
        opts.log_handle,
        opts.config,
        opts.user_cookie,
        opts.fleet,
        opts.shutdown,
        desktop_session_token,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::ErrorCode;
    use crate::agent_ext::mcp::{McpPolicy, McpServer};

    fn normalized(args: &[&str]) -> Vec<String> {
        with_default_command(args.iter().copied())
            .into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect()
    }

    #[test]
    fn default_command_is_server() {
        assert_eq!(normalized(&[]), ["biliup", "server"]);
        assert_eq!(normalized(&["biliup"]), ["biliup", "server"]);
        assert_eq!(
            normalized(&["biliup", "start", "--port", "1"]),
            ["biliup", "server", "--port", "1"]
        );
        assert_eq!(normalized(&["biliup", "renew"]), ["biliup", "renew"]);
        assert_eq!(normalized(&["biliup", "--help"]), ["biliup", "--help"]);
        assert_eq!(
            normalized(&["biliup", "-u", "start"]),
            ["biliup", "-u", "start"]
        );
        assert_eq!(
            normalized(&["biliup", "--user-cookie", "foo.json", "start"]),
            ["biliup", "--user-cookie", "foo.json", "server"]
        );
        assert_eq!(
            normalized(&["biliup", "--user-cookie=foo.json", "start", "--port", "8080"]),
            ["biliup", "--user-cookie=foo.json", "server", "--port", "8080"]
        );
        assert_eq!(
            normalized(&["biliup", "--account", "work"]),
            ["biliup", "--account", "work", "server"]
        );
        assert_eq!(
            normalized(&["biliup", "--context", "local", "--json"]),
            ["biliup", "--context", "local", "--json", "server"]
        );
        assert_eq!(
            normalized(&["biliup", "--json", "doctor"]),
            ["biliup", "--json", "doctor"]
        );
    }

    #[test]
    fn parse_without_arguments_starts_server() {
        let cli = parse(["biliup"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Server {
                action: None,
                port: 19159,
                ..
            }
        ));
        assert!(cli.rust_log.is_none());
        let cli = parse(["biliup", "start", "--port", "0"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Server {
                action: None,
                port: 0,
                ..
            }
        ));
    }

    #[test]
    fn help_and_version_are_errors_with_zero_exit_code() {
        for flag in ["--help", "--version"] {
            let err = parse(["biliup", flag]).err().unwrap();
            assert_eq!(err.exit_code(), 0, "{flag}");
        }
        let err = parse(["biliup", "--bad-flag"]).err().unwrap();
        assert_ne!(err.exit_code(), 0);
    }

    #[test]
    fn explicit_rust_log_overrides_env() {
        let cli = parse(["biliup", "--rust-log", "debug", "server"]).unwrap();
        assert_eq!(cli.rust_log.as_deref(), Some("debug"));
        assert_eq!(
            log_filter_directives(cli.rust_log.as_deref(), Some("warn")),
            "debug"
        );
    }

    #[test]
    fn env_rust_log_applies_without_flag() {
        assert_eq!(log_filter_directives(None, Some("warn")), "warn");
        assert_eq!(log_filter_directives(None, Some(" ")), DEFAULT_LOG_FILTER);
        assert_eq!(log_filter_directives(None, None), DEFAULT_LOG_FILTER);
    }

    #[test]
    fn log_file_is_written_only_by_the_server_command() {
        let server = parse(["biliup"]).unwrap();
        let server_status = parse(["biliup", "server", "status"]).unwrap();
        let renew = parse(["biliup", "renew"]).unwrap();
        let list = parse(["biliup", "list"]).unwrap();

        assert!(writes_log_file(&server.command));
        assert!(!writes_log_file(&server_status.command));
        assert!(!writes_log_file(&renew.command));
        assert!(!writes_log_file(&list.command));
    }

    #[test]
    fn stderr_logging_and_quiet_filter_protect_stdout_purity() {
        let json_doc = parse(["biliup", "--json", "doctor"]).unwrap();
        assert!(uses_stderr_logging(&json_doc));

        let jsonl_cmd = parse(["biliup", "--jsonl", "commands"]).unwrap();
        assert!(uses_stderr_logging(&jsonl_cmd));

        let quiet_cmd = parse(["biliup", "--quiet", "doctor"]).unwrap();
        assert!(uses_stderr_logging(&quiet_cmd));
        assert_eq!(effective_log_filter(&quiet_cmd, None), QUIET_LOG_FILTER);

        let mcp_cmd = parse(["biliup", "mcp", "serve", "--read-only"]).unwrap();
        assert!(uses_stderr_logging(&mcp_cmd));
        assert_eq!(effective_log_filter(&mcp_cmd, None), QUIET_LOG_FILTER);

        let human_cmd = parse(["biliup", "doctor"]).unwrap();
        assert!(!uses_stderr_logging(&human_cmd));
        assert_eq!(effective_log_filter(&human_cmd, None), DEFAULT_LOG_FILTER);

        assert!(raw_args_request_machine_output([
            "biliup", "--json", "bogus"
        ]));
        assert!(raw_args_request_machine_output([
            "biliup", "doctor", "--jsonl"
        ]));
        assert!(!raw_args_request_machine_output([
            "biliup", "doctor", "--", "--json"
        ]));
    }

    #[tokio::test]
    async fn end_to_end_dispatch_enforces_safety_gates_audit_and_unknown_external() {
        let tmp = tempfile::tempdir().unwrap();
        let logging = init_tracing_with("warn", false);

        // 1. Unknown external subcommand returns INVALID_ARGUMENT (exit 2)
        let unknown = parse(["biliup", "--json", "no-such-plugin-cmd"]).unwrap();
        let err = execute_command(unknown, logging.handle(), Some(tmp.path().to_path_buf()), None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument);
        assert_eq!(err.exit_code(), 2);

        // 2. --read-only blocks mutating community & legacy commands with READ_ONLY_MODE (exit 4)
        let ro_cmd =
            parse(["biliup", "--json", "--read-only", "watchlater", "add", "BV1xx411c7mD"]).unwrap();
        let err = execute_command(ro_cmd, logging.handle(), Some(tmp.path().to_path_buf()), None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ReadOnlyMode);
        assert_eq!(err.exit_code(), 4);

        let ro_upload =
            parse(["biliup", "--json", "--read-only", "upload", "demo.mp4"]).unwrap();
        let err = execute_command(
            ro_upload,
            logging.handle(),
            Some(tmp.path().to_path_buf()),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::ReadOnlyMode);
        assert_eq!(err.exit_code(), 4);

        // 3. --dry-run on high-risk community command returns DryRunPreview without network/cookies and writes audit.jsonl
        let dry_cmd = parse([
            "biliup",
            "--json",
            "--dry-run",
            "comment",
            "reply",
            "BV1xx411c7mD",
            "999",
            "感谢支持",
        ])
        .unwrap();
        let CommandDispatchOutcome::Structured { data, .. } =
            execute_command(dry_cmd, logging.handle(), Some(tmp.path().to_path_buf()), None)
                .await
                .unwrap()
        else {
            panic!("expected structured dry-run output");
        };
        assert_eq!(data["dry_run"], true);
        assert_eq!(data["action"], "comment.reply");

        // 4. High-risk command without --yes under --json returns CONFIRMATION_REQUIRED (exit 4)
        let unconfirmed = parse([
            "biliup",
            "--json",
            "--no-interactive",
            "comment",
            "delete",
            "BV1xx411c7mD",
            "999",
        ])
        .unwrap();
        let err = execute_command(
            unconfirmed,
            logging.handle(),
            Some(tmp.path().to_path_buf()),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::ConfirmationRequired);
        assert_eq!(err.exit_code(), 4);

        // 5. Audit log recorded all mutating attempts in <config_dir>/audit.jsonl
        let audit_entries = AuditLogger::new(tmp.path()).read_recent(20).unwrap();
        assert!(
            audit_entries.len() >= 4,
            "expected >=4 audit entries, got {}",
            audit_entries.len()
        );
        assert!(
            audit_entries
                .iter()
                .any(|e| e.action == "comment.reply" && e.dry_run && e.result_code == "DRY_RUN")
        );
        assert!(
            audit_entries
                .iter()
                .any(|e| e.action == "comment.delete" && e.result_code == "CONFIRMATION_REQUIRED")
        );

        // 6. `biliup --json commands` and `biliup --json schema video publish` work end-to-end
        let cmds_cli = parse(["biliup", "--json", "commands", "--flat"]).unwrap();
        let CommandDispatchOutcome::Structured { data, .. } =
            execute_command(cmds_cli, logging.handle(), Some(tmp.path().to_path_buf()), None)
                .await
                .unwrap()
        else {
            panic!("expected structured commands output");
        };
        assert!(data["total"].as_u64().unwrap_or(0) >= 60);

        let schema_cli = parse(["biliup", "--json", "schema", "video", "publish"]).unwrap();
        let CommandDispatchOutcome::Structured { data, .. } = execute_command(
            schema_cli,
            logging.handle(),
            Some(tmp.path().to_path_buf()),
            None,
        )
        .await
        .unwrap()
        else {
            panic!("expected structured schema output");
        };
        assert_eq!(data["high_risk"], true);
        assert_eq!(data["mutating"], true);

        // 7. `biliup --json skill verify` validates all 9 embedded skills against real Cli::command()
        let verify_cli = parse(["biliup", "--json", "skill", "verify"]).unwrap();
        let CommandDispatchOutcome::Structured { data, .. } = execute_command(
            verify_cli,
            logging.handle(),
            Some(tmp.path().to_path_buf()),
            None,
        )
        .await
        .unwrap()
        else {
            panic!("expected structured skill verify output");
        };
        assert_eq!(data["ok"], true);
        assert_eq!(data["skills_checked"], 9);
    }

    #[tokio::test]
    async fn in_process_mcp_executor_serves_tools_call_without_subprocess() {
        let tmp = tempfile::tempdir().unwrap();
        let xml_path = tmp.path().join("sample.xml");
        std::fs::write(
            &xml_path,
            r#"<?xml version="1.0" encoding="UTF-8"?><i><d p="10.0,1,25,16777215,1700000000,0,a,1">前方高能</d><d p="12.0,1,25,16777215,1700000001,0,b,2">哈哈哈</d></i>"#,
        )
        .unwrap();

        let logging = init_tracing_with("warn", false);
        let executor: Arc<dyn McpCommandExecutor> = Arc::new(InProcessMcpExecutor {
            account: None,
            context: Some("local".into()),
            explicit_cookie: None,
            proxy: None,
            config_dir: tmp.path().to_path_buf(),
            log_handle: logging.handle(),
        });

        let ext_ctx = ExtRuntimeContext::with_dirs(tmp.path(), tmp.path());
        let policy = McpPolicy::new(true, false, vec![]);
        let server = McpServer::new(policy, ext_ctx, executor);

        // Call `biliup_danmaku_density` with local_xml strictly in-process
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "biliup_danmaku_density",
                "arguments": {
                    "local_xml": xml_path.display().to_string(),
                    "bucket_secs": 30,
                    "top": 5
                }
            }
        });
        let resp = server
            .handle_json_line(&req.to_string())
            .await
            .expect("response");
        assert!(resp.get("error").is_none(), "unexpected error: {resp}");
        assert_eq!(resp["result"]["isError"], false);
        let content_text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(content_text).unwrap();
        assert_eq!(parsed["total_danmaku"], 2);

        // Call `biliup_doctor` in-process (verifies non-empty diagnostic checks)
        let doc_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "biliup_doctor",
                "arguments": {}
            }
        });
        let doc_resp = server
            .handle_json_line(&doc_req.to_string())
            .await
            .expect("doctor response");
        assert!(doc_resp.get("error").is_none(), "unexpected error: {doc_resp}");
        assert_eq!(doc_resp["result"]["isError"], false);
        let doc_text = doc_resp["result"]["content"][0]["text"].as_str().unwrap();
        let doc_val: Value = serde_json::from_str(doc_text).unwrap();
        assert!(doc_val["checks"].as_array().is_some_and(|c| c.len() >= 8));
    }

    #[tokio::test]
    async fn video_subtitle_output_is_gated_by_read_only_and_dry_run_and_audit_logs_active_account() {
        let tmp = tempfile::tempdir().unwrap();
        let logging = init_tracing_with("warn", false);

        // Configure a default active account in `<config_dir>` so we can verify AuditLogger
        // records `rt.account_name` even when `--account` is omitted.
        let store = crate::agent::AccountStore::new(tmp.path());
        let raw_cookie = serde_json::to_vec(&json!({
            "cookie_info": {
                "cookies": [
                    {"name": "SESSDATA", "value": "secret_active_sess"},
                    {"name": "bili_jct", "value": "secret_jct"},
                    {"name": "DedeUserID", "value": "12345"}
                ]
            },
            "sso": ["https://passport.bilibili.com"],
            "token_info": { "mid": 12345, "access_token": "tok_active", "refresh_token": "ref", "expires_in": 86400 },
            "platform": "BiliTV"
        }))
        .unwrap();
        store
            .save_account_bytes("active-acct", &raw_cookie, Some("Tester".to_string()), true)
            .unwrap();

        // 1. `video subtitle --output` under `--read-only` MUST fail with READ_ONLY_MODE
        let ro_sub = parse([
            "biliup",
            "--json",
            "--read-only",
            "video",
            "subtitle",
            "BV1xx411c7mD",
            "--output",
            "sub.srt",
        ])
        .unwrap();
        let err = execute_command(
            ro_sub,
            logging.handle(),
            Some(tmp.path().to_path_buf()),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::ReadOnlyMode);
        assert_eq!(err.exit_code(), 4);

        // 2. `video subtitle --output` under `--dry-run` MUST return DryRunPreview without network
        let dry_sub = parse([
            "biliup",
            "--json",
            "--dry-run",
            "video",
            "subtitle",
            "BV1xx411c7mD",
            "--output",
            "sub.srt",
        ])
        .unwrap();
        let CommandDispatchOutcome::Structured { data, .. } = execute_command(
            dry_sub,
            logging.handle(),
            Some(tmp.path().to_path_buf()),
            None,
        )
        .await
        .unwrap()
        else {
            panic!("expected structured dry-run output");
        };
        assert_eq!(data["dry_run"], true);
        assert_eq!(data["action"], "video.subtitle");

        // 3. Audit log MUST record effective `rt.account_name` ("active-acct") even without `--account`!
        let records = AuditLogger::new(tmp.path()).read_recent(10).unwrap();
        let sub_dry = records
            .iter()
            .find(|r| r.action == "video.subtitle" && r.dry_run)
            .expect("video.subtitle dry-run audit record");
        assert_eq!(sub_dry.account.as_deref(), Some("active-acct"));
        assert!(
            records
                .iter()
                .any(|r| r.action == "video.subtitle" && r.result_code == "READ_ONLY_MODE")
        );
    }

    #[tokio::test]
    async fn mcp_allow_write_executes_high_risk_tool_in_process_without_confirmation_error() {
        let tmp = tempfile::tempdir().unwrap();
        let logging = init_tracing_with("warn", false);
        let executor: Arc<dyn McpCommandExecutor> = Arc::new(InProcessMcpExecutor {
            account: None,
            context: Some("local".into()),
            explicit_cookie: None,
            proxy: None,
            config_dir: tmp.path().to_path_buf(),
            log_handle: logging.handle(),
        });
        let ext_ctx = ExtRuntimeContext::with_dirs(tmp.path(), tmp.path());
        // allow_write = true -> calling high-risk `biliup_comment_reply` without `confirm: true`
        // auto-injects `--yes`, so downstream write gate proceeds past CONFIRMATION_REQUIRED
        // (failing at AUTH_REQUIRED because no cookie file exists in tmp, NOT CONFIRMATION_REQUIRED!).
        let server = McpServer::new(McpPolicy::new(false, true, vec![]), ext_ctx, executor);
        let resp = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"biliup_comment_reply","arguments":{"vid":"BV1xx411c7mD","rpid":10,"message":"hello"}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], true);
        let code = resp["result"]["structuredContent"]["code"].as_str().unwrap_or("");
        assert_ne!(
            code, "CONFIRMATION_REQUIRED",
            "allow_write=true must pass --yes and not fail with CONFIRMATION_REQUIRED: {resp}"
        );
    }

    #[test]
    fn execute_command_future_is_small_to_prevent_debug_stack_overflow() {
        let logging = init_tracing_with("warn", false);
        let cli = parse(["biliup", "--json", "commands", "--flat"]).unwrap();
        let fut = execute_command(cli, logging.handle(), None, None);
        let fut_size = std::mem::size_of_val(&fut);
        assert!(
            fut_size <= 512,
            "execute_command returned Future is too large ({fut_size} bytes > 512); keep top-level dispatch boxed"
        );

        let cli_inner = parse(["biliup", "--json", "commands", "--flat"]).unwrap();
        let inner_fut = execute_command_inner(cli_inner, logging.handle(), None, None);
        let inner_size = std::mem::size_of_val(&inner_fut);
        assert!(
            inner_size <= 8192,
            "execute_command_inner Future is too large ({inner_size} bytes > 8192); keep domain dispatchers boxed"
        );
    }
}
