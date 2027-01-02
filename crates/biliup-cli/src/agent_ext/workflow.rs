//! 2.12 Multi-step Automation Workflows (`biliup workflow ...`).
//!
//! Features:
//! - YAML and TOML workflow definitions (`name`, `description`, `trigger`, `inputs`, `steps`)
//! - Strict argv-array variable interpolation (`${inputs.x}`, `${steps.<id>.data.x}`, `${event.x}`)
//!   with ZERO shell invocation (never passes commands through `sh -c` or `cmd /C`)
//! - Declarative `if` condition evaluation, `continue_on_error`, and per-step `timeout_secs`
//! - `--dry-run` topological execution plan preview with inferred step dependencies
//! - Human-in-the-loop `approval_required: true` pause & resume backed by `ApprovalQueue`.

use crate::agent_ext::assistant::{ApprovalKind, ApprovalQueue, ApprovalStatus, NewApprovalRequest};
use crate::agent_ext::{
    AgentExtError, CommandOutput, ExtResult, ExtRuntimeContext, ensure_dir, generate_id,
    now_rfc3339, parse_key_value_pairs, redact_json, validate_safe_slug, write_file_atomic,
};
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

// ---------------------------------------------------------------------------
// CLI definitions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Args)]
pub struct WorkflowArgs {
    #[command(subcommand)]
    pub action: WorkflowSubcommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WorkflowFormat {
    Yaml,
    Toml,
}

#[derive(Debug, Clone, Subcommand)]
pub enum WorkflowSubcommand {
    /// List workflow definitions in <config_dir>/workflows
    List,
    /// Show a parsed workflow definition
    Show {
        /// Workflow name (in <config_dir>/workflows) or explicit file path
        target: String,
    },
    /// Validate workflow syntax, step IDs, and variable references
    Validate {
        /// Workflow name or explicit file path
        target: String,
    },
    /// Execute (or global --dry-run preview) a workflow
    Run {
        /// Workflow name or explicit file path
        target: String,
        /// Input overrides as key=value (repeatable)
        #[arg(long = "input")]
        inputs: Vec<String>,
        /// Optional triggering event JSON payload
        #[arg(long)]
        event_json: Option<String>,
    },
    /// Resume a paused workflow run after human approval (respects global --dry-run / --yes)
    Resume {
        /// Paused workflow run ID
        run_id: String,
    },
    /// Generate an example multi-step workflow file
    Init {
        /// Workflow name or output file path
        target: String,
        /// Output serialization format
        #[arg(long, value_enum, default_value = "yaml")]
        format: WorkflowFormat,
    },
}

// ---------------------------------------------------------------------------
// Workflow Definition Models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct WorkflowTrigger {
    #[serde(default)]
    pub event_types: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum WorkflowInputDef {
    DefaultValue(String),
    Detailed {
        #[serde(default)]
        description: String,
        #[serde(default)]
        default: Option<String>,
        #[serde(default)]
        required: bool,
    },
}

impl WorkflowInputDef {
    pub fn default_value(&self) -> Option<&str> {
        match self {
            Self::DefaultValue(v) => Some(v.as_str()),
            Self::Detailed { default, .. } => default.as_deref(),
        }
    }

    pub fn is_required(&self) -> bool {
        match self {
            Self::DefaultValue(_) => false,
            Self::Detailed {
                required, default, ..
            } => *required && default.is_none(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowStep {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Explicit argv array. Element 0 is the binary (`biliup` or executable), remaining elements are arguments.
    /// NEVER concatenated into a shell string (`sh -c`).
    pub command: Vec<String>,
    #[serde(rename = "if", default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(default)]
    pub continue_on_error: bool,
    #[serde(default)]
    pub approval_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowDef {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<WorkflowTrigger>,
    #[serde(default)]
    pub inputs: BTreeMap<String, WorkflowInputDef>,
    pub steps: Vec<WorkflowStep>,
}

impl WorkflowDef {
    pub fn parse_str(raw: &str, ext_hint: Option<&str>) -> ExtResult<Self> {
        let is_toml = ext_hint.is_some_and(|e| e.eq_ignore_ascii_case("toml"));
        let is_yaml = ext_hint
            .is_some_and(|e| e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml"));

        if is_toml {
            toml::from_str(raw).map_err(|e| {
                AgentExtError::invalid_argument(format!("invalid TOML workflow: {e}"))
            })
        } else if is_yaml {
            serde_yaml::from_str(raw).map_err(|e| {
                AgentExtError::invalid_argument(format!("invalid YAML workflow: {e}"))
            })
        } else {
            serde_yaml::from_str(raw)
                .or_else(|_| toml::from_str(raw))
                .map_err(|e| {
                    AgentExtError::invalid_argument(format!(
                        "failed to parse workflow as YAML or TOML: {e}"
                    ))
                })
        }
    }

    pub fn load_from_path(path: &Path) -> ExtResult<Self> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            AgentExtError::not_found(format!(
                "failed to read workflow file '{}': {e}",
                path.display()
            ))
        })?;
        let ext = path.extension().and_then(|s| s.to_str());
        Self::parse_str(&raw, ext)
    }

    /// Validates workflow structure, unique step IDs, non-empty argv commands,
    /// and strict backwards-only `${steps.<id>...}` references.
    pub fn validate(&self) -> ExtResult<WorkflowValidationReport> {
        validate_safe_slug(&self.name, "workflow name")?;
        if self.steps.is_empty() {
            return Err(AgentExtError::invalid_argument(
                "workflow must define at least one step",
            ));
        }

        let mut seen_steps = BTreeSet::new();
        let mut step_deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut warnings = Vec::new();

        for step in &self.steps {
            validate_safe_slug(&step.id, "step id")?;
            if !seen_steps.insert(step.id.clone()) {
                return Err(AgentExtError::invalid_argument(format!(
                    "duplicate workflow step id '{}'",
                    step.id
                )));
            }
            if step.command.is_empty() || step.command[0].trim().is_empty() {
                return Err(AgentExtError::invalid_argument(format!(
                    "step '{}' must have a non-empty command argv array",
                    step.id
                )));
            }
            if matches!(step.command[0].as_str(), "sh" | "bash" | "cmd" | "cmd.exe")
                && step
                    .command
                    .iter()
                    .any(|a| a == "-c" || a.eq_ignore_ascii_case("/c"))
            {
                warnings.push(format!(
                    "step '{}' invokes a shell wrapper; prefer direct argv commands to eliminate injection risks",
                    step.id
                ));
            }

            let mut refs = Vec::new();
            for arg in &step.command {
                refs.extend(extract_placeholders(arg)?);
            }
            if let Some(cond) = &step.condition {
                refs.extend(extract_placeholders(cond)?);
            }

            let mut deps = BTreeSet::new();
            for expr in refs {
                if let Some(rest) = expr.strip_prefix("inputs.") {
                    if rest.is_empty() {
                        return Err(AgentExtError::invalid_argument(format!(
                            "empty input reference in step '{}'",
                            step.id
                        )));
                    }
                    if !self.inputs.contains_key(rest) {
                        warnings.push(format!(
                            "step '{}' references undeclared input '{rest}'",
                            step.id
                        ));
                    }
                } else if let Some(rest) = expr.strip_prefix("steps.") {
                    let target_id = rest.split('.').next().unwrap_or("");
                    if target_id.is_empty() {
                        return Err(AgentExtError::invalid_argument(format!(
                            "malformed step reference '${{{expr}}}' in step '{}'",
                            step.id
                        )));
                    }
                    if target_id == step.id {
                        return Err(AgentExtError::invalid_argument(format!(
                            "step '{}' cannot reference its own output '${{{expr}}}'",
                            step.id
                        )));
                    }
                    if !seen_steps.contains(target_id) {
                        return Err(AgentExtError::invalid_argument(format!(
                            "step '{}' references unknown or later step '{}' via '${{{expr}}}'",
                            step.id, target_id
                        )));
                    }
                    deps.insert(target_id.to_string());
                } else if expr == "event" || expr.starts_with("event.") {
                    // Valid event context reference.
                } else {
                    return Err(AgentExtError::invalid_argument(format!(
                        "unsupported variable namespace '${{{expr}}}' in step '{}' (expected inputs.*, steps.<id>.*, or event.*)",
                        step.id
                    )));
                }
            }
            step_deps.insert(step.id.clone(), deps.into_iter().collect());
        }

        Ok(WorkflowValidationReport {
            valid: true,
            name: self.name.clone(),
            step_count: self.steps.len(),
            dependencies: step_deps,
            warnings,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowValidationReport {
    pub valid: bool,
    pub name: String,
    pub step_count: usize,
    pub dependencies: BTreeMap<String, Vec<String>>,
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// Safe Variable Interpolation & Declarative Condition Evaluator
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StepExecutionRecord {
    pub step_id: String,
    pub status: String, // "ok" | "skipped" | "failed" | "awaiting_approval"
    pub argv: Vec<String>,
    pub data: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct InterpolationContext {
    pub inputs: BTreeMap<String, String>,
    pub steps: BTreeMap<String, StepExecutionRecord>,
    pub event: Value,
}

/// Extracts all `${...}` expression keys from a template string.
pub fn extract_placeholders(template: &str) -> ExtResult<Vec<String>> {
    let mut out = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Err(AgentExtError::invalid_argument(format!(
                "unclosed variable placeholder in '{template}'"
            )));
        };
        let key = after[..end].trim();
        if key.is_empty() {
            return Err(AgentExtError::invalid_argument(format!(
                "empty variable placeholder '${{}}' in '{template}'"
            )));
        }
        out.push(key.to_string());
        rest = &after[end + 1..];
    }
    Ok(out)
}

/// Resolves a variable path (`inputs.x`, `steps.<id>.data.a.0.b`, `steps.<id>.status`, `event.payload.x`).
pub fn resolve_variable(expr: &str, ctx: &InterpolationContext) -> Option<Value> {
    if let Some(key) = expr.strip_prefix("inputs.") {
        return ctx.inputs.get(key).map(|v| Value::String(v.clone()));
    }
    if let Some(rest) = expr.strip_prefix("steps.") {
        let mut parts = rest.split('.');
        let step_id = parts.next()?;
        let rec = ctx.steps.get(step_id)?;
        let field = parts.next()?;
        return match field {
            "status" => Some(Value::String(rec.status.clone())),
            "data" => {
                let path_parts: Vec<&str> = parts.collect();
                resolve_json_path(&rec.data, &path_parts).cloned()
            }
            _ => None,
        };
    }
    if expr == "event" {
        return Some(ctx.event.clone());
    }
    if let Some(rest) = expr.strip_prefix("event.") {
        let path_parts: Vec<&str> = rest.split('.').collect();
        return resolve_json_path(&ctx.event, &path_parts).cloned();
    }
    None
}

fn resolve_json_path<'a>(mut current: &'a Value, parts: &[&str]) -> Option<&'a Value> {
    for part in parts {
        if part.is_empty() {
            continue;
        }
        match current {
            Value::Object(map) => {
                current = map.get(*part)?;
            }
            Value::Array(arr) => {
                let idx = part.parse::<usize>().ok()?;
                current = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

fn value_to_arg_string(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Safely interpolates a single argv element, rejecting NUL bytes and never performing shell splitting.
pub fn interpolate_arg(
    template: &str,
    ctx: &InterpolationContext,
    strict: bool,
) -> ExtResult<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Err(AgentExtError::invalid_argument(format!(
                "unclosed placeholder in '{template}'"
            )));
        };
        let key = after[..end].trim();
        match resolve_variable(key, ctx) {
            Some(val) => {
                let s = value_to_arg_string(&val);
                if s.contains('\0') {
                    return Err(AgentExtError::invalid_argument(format!(
                        "variable '${{{key}}}' contains disallowed NUL byte"
                    )));
                }
                out.push_str(&s);
            }
            None if !strict => {
                out.push_str(&format!("${{{key}}}"));
            }
            None => {
                return Err(AgentExtError::invalid_argument(format!(
                    "unresolved workflow variable '${{{key}}}'"
                )));
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    if out.contains('\0') {
        return Err(AgentExtError::invalid_argument(
            "command argument contains disallowed NUL byte",
        ));
    }
    Ok(out)
}

/// Safely interpolates an entire argv command array element-by-element.
///
/// Security guarantee: Each element remains a single OS argument; shell metacharacters
/// (`;`, `|`, `&&`, `$(...)`, backticks, quotes) inside variable values are NEVER interpreted.
pub fn interpolate_argv(
    template_argv: &[String],
    ctx: &InterpolationContext,
    strict: bool,
) -> ExtResult<Vec<String>> {
    let mut out = Vec::with_capacity(template_argv.len());
    for arg in template_argv {
        out.push(interpolate_arg(arg, ctx, strict)?);
    }
    Ok(out)
}

/// Evaluates a declarative step `if` condition without any shell or eval.
pub fn evaluate_condition(expr: &str, ctx: &InterpolationContext) -> ExtResult<bool> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Ok(true);
    }
    // Split on || outside quotes first (lowest precedence).
    let or_parts = split_logical_outside_quotes(trimmed, "||");
    if or_parts.len() > 1 {
        for part in or_parts {
            if evaluate_condition(part, ctx)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    // Split on && outside quotes.
    let and_parts = split_logical_outside_quotes(trimmed, "&&");
    if and_parts.len() > 1 {
        for part in and_parts {
            if !evaluate_condition(part, ctx)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }

    if let Some(inner) = trimmed.strip_prefix('!') {
        return Ok(!evaluate_condition(inner, ctx)?);
    }

    // Binary comparison operators.
    for op in ["==", "!=", ">=", "<=", ">", "<", " contains "] {
        if let Some((lhs_raw, rhs_raw)) = split_once_outside_quotes(trimmed, op) {
            let lhs = resolve_operand(lhs_raw.trim(), ctx)?;
            let rhs = resolve_operand(rhs_raw.trim(), ctx)?;
            return Ok(match op {
                "==" => lhs == rhs,
                "!=" => lhs != rhs,
                " contains " => lhs.contains(&rhs),
                ">" | ">=" | "<" | "<=" => {
                    let lnum = lhs.parse::<f64>().unwrap_or(f64::NAN);
                    let rnum = rhs.parse::<f64>().unwrap_or(f64::NAN);
                    match op {
                        ">" => lnum > rnum,
                        ">=" => lnum >= rnum,
                        "<" => lnum < rnum,
                        "<=" => lnum <= rnum,
                        _ => false,
                    }
                }
                _ => false,
            });
        }
    }

    // Single operand truthiness.
    let val = resolve_operand(trimmed, ctx)?;
    let lower = val.trim().to_ascii_lowercase();
    Ok(!lower.is_empty() && lower != "false" && lower != "0" && lower != "null")
}

fn resolve_operand(raw: &str, ctx: &InterpolationContext) -> ExtResult<String> {
    if (raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2)
        || (raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2)
    {
        return Ok(raw[1..raw.len() - 1].to_string());
    }
    if raw.contains("${") {
        // Non-strict in conditions so missing optional fields evaluate to empty/falsy cleanly.
        let mut out = String::new();
        let mut rest = raw;
        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find('}') else {
                return Err(AgentExtError::invalid_argument(format!(
                    "unclosed placeholder in condition '{raw}'"
                )));
            };
            let key = after[..end].trim();
            if let Some(v) = resolve_variable(key, ctx) {
                out.push_str(&value_to_arg_string(&v));
            }
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        return Ok(out);
    }
    Ok(raw.to_string())
}

fn split_logical_outside_quotes<'a>(input: &'a str, sep: &str) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let bytes = input.as_bytes();
    let sep_bytes = sep.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' {
            in_quote = Some(b);
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(sep_bytes) {
            parts.push(&input[start..i]);
            i += sep_bytes.len();
            start = i;
            continue;
        }
        i += 1;
    }
    parts.push(&input[start..]);
    parts
}

fn split_once_outside_quotes<'a>(input: &'a str, op: &str) -> Option<(&'a str, &'a str)> {
    let bytes = input.as_bytes();
    let op_bytes = op.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' {
            in_quote = Some(b);
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(op_bytes) {
            return Some((&input[..i], &input[i + op_bytes.len()..]));
        }
        i += 1;
    }
    None
}

// ---------------------------------------------------------------------------
// Step Executor Trait & Persistent Run State
// ---------------------------------------------------------------------------

#[async_trait::async_trait]
pub trait WorkflowStepExecutor: Send + Sync {
    async fn execute_step(&self, argv: &[String], timeout_secs: Option<u64>) -> Result<Value, String>;
}

/// Default process executor: invokes `current_exe()` for `biliup` steps (propagating parent
/// `--account`, `--context`, explicit `--user-cookie`, `--proxy`, `BILIUP_CONFIG_DIR`, and
/// `work_dir`) and executes any other binary directly via OS `exec` (NEVER via `sh -c` or `cmd /C`).
#[derive(Debug, Clone, Default)]
pub struct DirectProcessStepExecutor {
    pub config_dir: Option<PathBuf>,
    pub work_dir: Option<PathBuf>,
    pub account: Option<String>,
    pub context: Option<String>,
    pub explicit_cookie: Option<PathBuf>,
    pub proxy: Option<String>,
}

impl DirectProcessStepExecutor {
    pub fn from_ctx(ctx: &ExtRuntimeContext) -> Self {
        Self {
            config_dir: Some(ctx.config_dir.clone()),
            work_dir: Some(ctx.work_dir.clone()),
            account: ctx.account.clone(),
            context: ctx.context.clone(),
            explicit_cookie: ctx.explicit_cookie.clone(),
            proxy: ctx.proxy.clone(),
        }
    }

    pub fn build_biliup_args(&self, step_args: &[String]) -> Vec<String> {
        let has_flag = |names: &[&str]| -> bool {
            step_args.iter().any(|arg| {
                names
                    .iter()
                    .any(|n| arg == n || arg.starts_with(&format!("{n}=")))
            })
        };
        let mut out = vec!["--json".to_string(), "--no-interactive".to_string()];
        if let Some(ref acct) = self.account
            && !acct.trim().is_empty()
            && !has_flag(&["--account"])
        {
            out.push("--account".to_string());
            out.push(acct.clone());
        }
        if let Some(ref ctx_name) = self.context
            && !ctx_name.trim().is_empty()
            && !has_flag(&["--context"])
        {
            out.push("--context".to_string());
            out.push(ctx_name.clone());
        }
        if let Some(ref cookie) = self.explicit_cookie
            && !cookie.as_os_str().is_empty()
            && !has_flag(&["--user-cookie", "-u"])
        {
            out.push("--user-cookie".to_string());
            out.push(cookie.to_string_lossy().into_owned());
        }
        if let Some(ref proxy) = self.proxy
            && !proxy.trim().is_empty()
            && !has_flag(&["--proxy", "-p"])
        {
            out.push("--proxy".to_string());
            out.push(proxy.clone());
        }
        out.extend(step_args.iter().cloned());
        out
    }
}

#[async_trait::async_trait]
impl WorkflowStepExecutor for DirectProcessStepExecutor {
    async fn execute_step(&self, argv: &[String], timeout_secs: Option<u64>) -> Result<Value, String> {
        if argv.is_empty() {
            return Err("empty step command".to_string());
        }
        if !crate::tools::can_spawn_subprocesses() {
            return Err(
                "external workflow subprocess execution is not supported in this runtime"
                    .to_string(),
            );
        }
        let mut cmd = if argv[0] == "biliup" {
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("biliup"));
            let mut c = Command::new(exe);
            c.args(self.build_biliup_args(&argv[1..]));
            c
        } else {
            let mut c = Command::new(&argv[0]);
            c.args(&argv[1..]);
            c
        };
        if let Some(ref cfg) = self.config_dir {
            cmd.env("BILIUP_CONFIG_DIR", cfg);
        }
        if let Some(ref wd) = self.work_dir {
            cmd.current_dir(wd);
        }
        cmd.kill_on_drop(true);
        let timeout = Duration::from_secs(timeout_secs.unwrap_or(300));
        let out = tokio::time::timeout(timeout, cmd.output())
            .await
            .map_err(|_| format!("step timed out after {}s", timeout.as_secs()))?
            .map_err(|e| format!("failed to spawn '{}': {e}", argv[0]))?;

        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !out.status.success() {
            return Err(format!(
                "command exited with {:?}: {}",
                out.status.code(),
                if stderr.is_empty() { stdout } else { stderr }
            ));
        }

        // If stdout is a CLI envelope `{"success":true,"data":...}`, unwrap `.data` for ergonomic `${steps.x.data.*}`.
        if let Ok(parsed) = serde_json::from_str::<Value>(&stdout) {
            if parsed.get("success") == Some(&Value::Bool(true))
                && let Some(data) = parsed.get("data")
            {
                return Ok(data.clone());
            }
            return Ok(parsed);
        }
        Ok(json!({ "stdout": stdout, "stderr": stderr }))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowRunStatus {
    Running,
    AwaitingApproval,
    Completed,
    Failed,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRunState {
    pub run_id: String,
    pub workflow_name: String,
    pub workflow_def: WorkflowDef,
    pub status: WorkflowRunStatus,
    pub next_step_index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_step_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    pub inputs: BTreeMap<String, String>,
    pub event: Value,
    pub steps: Vec<StepExecutionRecord>,
    pub created_at: String,
    pub updated_at: String,
}

pub struct WorkflowEngine {
    workflows_dir: PathBuf,
    runs_dir: PathBuf,
    config_dir: PathBuf,
}

impl WorkflowEngine {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            workflows_dir: config_dir.join("workflows"),
            runs_dir: config_dir.join("workflow_runs"),
            config_dir: config_dir.to_path_buf(),
        }
    }

    pub fn workflows_dir(&self) -> &Path {
        &self.workflows_dir
    }

    pub fn resolve_workflow_path(&self, target: &str) -> ExtResult<PathBuf> {
        let direct = Path::new(target);
        if direct.is_file() {
            return Ok(direct.to_path_buf());
        }
        validate_safe_slug(target, "workflow name")?;
        for ext in ["yaml", "yml", "toml"] {
            let candidate = self.workflows_dir.join(format!("{target}.{ext}"));
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        Err(AgentExtError::not_found(format!(
            "workflow '{target}' not found as file or in '{}'",
            self.workflows_dir.display()
        )))
    }

    pub fn list_workflows(&self) -> ExtResult<Vec<(PathBuf, WorkflowDef)>> {
        if !self.workflows_dir.exists() {
            return Ok(Vec::new());
        }
        let mut results = Vec::new();
        let entries = std::fs::read_dir(&self.workflows_dir).map_err(|e| {
            AgentExtError::internal_error(format!(
                "failed to read workflows dir '{}': {e}",
                self.workflows_dir.display()
            ))
        })?;
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
            if !matches!(ext, "yaml" | "yml" | "toml") {
                continue;
            }
            if let Ok(def) = WorkflowDef::load_from_path(&path) {
                results.push((path, def));
            }
        }
        results.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        Ok(results)
    }

    fn run_state_path(&self, run_id: &str) -> ExtResult<PathBuf> {
        validate_safe_slug(run_id, "run_id")?;
        Ok(self.runs_dir.join(format!("{run_id}.json")))
    }

    pub fn save_run_state(&self, state: &WorkflowRunState) -> ExtResult<()> {
        let path = self.run_state_path(&state.run_id)?;
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|e| AgentExtError::internal_error(format!("failed to serialize run state: {e}")))?;
        write_file_atomic(&path, &bytes, true)
    }

    pub fn load_run_state(&self, run_id: &str) -> ExtResult<WorkflowRunState> {
        let path = self.run_state_path(run_id)?;
        if !path.exists() {
            return Err(AgentExtError::not_found(format!(
                "workflow run '{run_id}' not found"
            )));
        }
        let raw = std::fs::read_to_string(&path).map_err(|e| {
            AgentExtError::internal_error(format!("failed to read run state '{}': {e}", path.display()))
        })?;
        serde_json::from_str(&raw).map_err(|e| {
            AgentExtError::internal_error(format!("corrupt run state '{}': {e}", path.display()))
        })
    }

    /// Merges default inputs with runtime overrides and checks required inputs.
    pub fn resolve_inputs(
        def: &WorkflowDef,
        overrides: &BTreeMap<String, String>,
    ) -> ExtResult<BTreeMap<String, String>> {
        let mut resolved = BTreeMap::new();
        for (k, spec) in &def.inputs {
            if let Some(v) = overrides.get(k) {
                resolved.insert(k.clone(), v.clone());
            } else if let Some(default) = spec.default_value() {
                resolved.insert(k.clone(), default.to_string());
            } else if spec.is_required() {
                return Err(AgentExtError::invalid_argument(format!(
                    "missing required workflow input '{k}'"
                ))
                .with_hint(format!("Pass --input {k}=<value>")));
            }
        }
        for (k, v) in overrides {
            resolved.entry(k.clone()).or_insert_with(|| v.clone());
        }
        Ok(resolved)
    }

    /// Builds a `--dry-run` topological execution preview without running any commands.
    pub fn build_dry_run_plan(
        &self,
        def: &WorkflowDef,
        inputs: &BTreeMap<String, String>,
        event: &Value,
        start_index: usize,
        prior_steps: &[StepExecutionRecord],
    ) -> ExtResult<Value> {
        let report = def.validate()?;
        let mut interp = InterpolationContext {
            inputs: inputs.clone(),
            steps: prior_steps
                .iter()
                .map(|r| (r.step_id.clone(), r.clone()))
                .collect(),
            event: event.clone(),
        };
        let mut plan_steps = Vec::new();
        for (idx, step) in def.steps.iter().enumerate() {
            if idx < start_index {
                continue;
            }
            let preview_argv = interpolate_argv(&step.command, &interp, false)?;
            let cond_eval = match &step.condition {
                Some(c) if !c.contains("${steps.") => evaluate_condition(c, &interp).ok(),
                _ => None,
            };
            plan_steps.push(json!({
                "index": idx,
                "id": step.id,
                "name": step.name,
                "command_preview": preview_argv,
                "depends_on": report.dependencies.get(&step.id).cloned().unwrap_or_default(),
                "condition": step.condition,
                "condition_static_result": cond_eval,
                "approval_required": step.approval_required,
                "continue_on_error": step.continue_on_error,
                "timeout_secs": step.timeout_secs,
            }));
            interp.steps.entry(step.id.clone()).or_insert_with(|| {
                StepExecutionRecord {
                    step_id: step.id.clone(),
                    status: "planned".into(),
                    argv: preview_argv,
                    data: Value::Null,
                    error: None,
                }
            });
        }

        Ok(json!({
            "dry_run": true,
            "workflow": def.name,
            "description": def.description,
            "inputs": inputs,
            "warnings": report.warnings,
            "steps": plan_steps,
        }))
    }

    /// Runs a workflow from step 0, pausing into `ApprovalQueue` when a step requires approval.
    pub async fn execute(
        &self,
        def: WorkflowDef,
        overrides: &BTreeMap<String, String>,
        event: Value,
        auto_approve: bool,
        account: Option<String>,
        executor: &dyn WorkflowStepExecutor,
    ) -> ExtResult<WorkflowRunState> {
        def.validate()?;
        let inputs = Self::resolve_inputs(&def, overrides)?;
        let now = now_rfc3339();
        let state = WorkflowRunState {
            run_id: generate_id("wfr"),
            workflow_name: def.name.clone(),
            workflow_def: def,
            status: WorkflowRunStatus::Running,
            next_step_index: 0,
            pending_step_id: None,
            approval_id: None,
            inputs,
            event,
            steps: Vec::new(),
            created_at: now.clone(),
            updated_at: now,
        };
        self.continue_run(state, auto_approve, account, executor, false)
            .await
    }

    /// Resumes a paused workflow run after its approval item has been approved (or with `--yes`).
    pub async fn resume(
        &self,
        run_id: &str,
        auto_approve: bool,
        account: Option<String>,
        executor: &dyn WorkflowStepExecutor,
    ) -> ExtResult<WorkflowRunState> {
        let mut state = self.load_run_state(run_id)?;
        if state.status != WorkflowRunStatus::AwaitingApproval {
            return Err(AgentExtError::conflict(format!(
                "workflow run '{}' is not awaiting approval (current status: {:?})",
                run_id, state.status
            )));
        }

        if let Some(ref apr_id) = state.approval_id {
            let queue = ApprovalQueue::new(&self.config_dir);
            let item = queue.get(apr_id)?;
            match item.status {
                ApprovalStatus::Approved => {}
                ApprovalStatus::Pending if auto_approve => {
                    let _ = queue.approve(
                        apr_id,
                        Some("cli:--yes".into()),
                        Some("Approved via workflow resume --yes".into()),
                    );
                }
                ApprovalStatus::Pending => {
                    return Err(AgentExtError::new(
                        crate::agent_ext::error_codes::CONFIRMATION_REQUIRED,
                        format!(
                            "workflow run '{run_id}' is still awaiting human approval '{apr_id}'"
                        ),
                    )
                    .with_hint(format!(
                        "Approve it first with: biliup agent approvals approve {apr_id}"
                    )));
                }
                ApprovalStatus::Rejected => {
                    state.status = WorkflowRunStatus::Rejected;
                    state.updated_at = now_rfc3339();
                    self.save_run_state(&state)?;
                    return Err(AgentExtError::permission_denied(format!(
                        "workflow run '{run_id}' cannot resume because approval '{apr_id}' was rejected"
                    )));
                }
            }
        }

        state.status = WorkflowRunStatus::Running;
        state.pending_step_id = None;
        state.approval_id = None;
        self.continue_run(state, auto_approve, account, executor, true)
            .await
    }

    async fn continue_run(
        &self,
        mut state: WorkflowRunState,
        auto_approve: bool,
        account: Option<String>,
        executor: &dyn WorkflowStepExecutor,
        skip_approval_on_first_step: bool,
    ) -> ExtResult<WorkflowRunState> {
        let mut interp = InterpolationContext {
            inputs: state.inputs.clone(),
            steps: state
                .steps
                .iter()
                .map(|r| (r.step_id.clone(), r.clone()))
                .collect(),
            event: state.event.clone(),
        };

        let start_idx = state.next_step_index;
        for idx in start_idx..state.workflow_def.steps.len() {
            let step = state.workflow_def.steps[idx].clone();

            // 1. Evaluate optional `if` condition.
            if let Some(ref cond) = step.condition
                && !evaluate_condition(cond, &interp)?
            {
                let rec = StepExecutionRecord {
                    step_id: step.id.clone(),
                    status: "skipped".into(),
                    argv: Vec::new(),
                    data: Value::Null,
                    error: None,
                };
                interp.steps.insert(step.id.clone(), rec.clone());
                state.steps.push(rec);
                state.next_step_index = idx + 1;
                continue;
            }

            // 2. Safely interpolate argv array element-by-element.
            let argv = interpolate_argv(&step.command, &interp, true)?;

            // 3. Check `approval_required` gate.
            let already_approved = skip_approval_on_first_step && idx == start_idx;
            if step.approval_required && !auto_approve && !already_approved {
                let queue = ApprovalQueue::new(&self.config_dir);
                let apr = queue.enqueue(NewApprovalRequest {
                    kind: ApprovalKind::WorkflowStep,
                    account: account.clone(),
                    title: format!(
                        "Workflow '{}' step '{}'",
                        state.workflow_name,
                        step.name.as_deref().unwrap_or(&step.id)
                    ),
                    action: format!("workflow.{}.{}", state.workflow_name, step.id),
                    target: argv.join(" "),
                    payload: json!({
                        "workflow": state.workflow_name,
                        "run_id": state.run_id,
                        "step_id": step.id,
                        "argv": argv,
                    }),
                    workflow_run_id: Some(state.run_id.clone()),
                })?;

                state.status = WorkflowRunStatus::AwaitingApproval;
                state.next_step_index = idx;
                state.pending_step_id = Some(step.id.clone());
                state.approval_id = Some(apr.id);
                state.updated_at = now_rfc3339();
                self.save_run_state(&state)?;
                return Ok(state);
            }

            // 4. Execute step directly without any shell.
            match executor.execute_step(&argv, step.timeout_secs).await {
                Ok(data) => {
                    let rec = StepExecutionRecord {
                        step_id: step.id.clone(),
                        status: "ok".into(),
                        argv,
                        data: redact_json(&data),
                        error: None,
                    };
                    interp.steps.insert(step.id.clone(), rec.clone());
                    state.steps.push(rec);
                    state.next_step_index = idx + 1;
                }
                Err(err_msg) => {
                    let rec = StepExecutionRecord {
                        step_id: step.id.clone(),
                        status: "failed".into(),
                        argv,
                        data: Value::Null,
                        error: Some(err_msg),
                    };
                    interp.steps.insert(step.id.clone(), rec.clone());
                    state.steps.push(rec);
                    state.next_step_index = idx + 1;
                    if !step.continue_on_error {
                        state.status = WorkflowRunStatus::Failed;
                        state.updated_at = now_rfc3339();
                        self.save_run_state(&state)?;
                        return Ok(state);
                    }
                }
            }
        }

        state.status = WorkflowRunStatus::Completed;
        state.pending_step_id = None;
        state.approval_id = None;
        state.updated_at = now_rfc3339();
        self.save_run_state(&state)?;
        Ok(state)
    }
}

/// Generates a sample workflow definition in YAML or TOML.
pub fn render_sample_workflow(name: &str, format: WorkflowFormat) -> ExtResult<String> {
    validate_safe_slug(name, "workflow name")?;
    let def = WorkflowDef {
        name: name.to_string(),
        description: "Example highlight clipping and human-approved Bilibili upload workflow".into(),
        trigger: Some(WorkflowTrigger {
            event_types: vec!["record.completed".into()],
        }),
        inputs: BTreeMap::from([
            (
                "video_file".into(),
                WorkflowInputDef::Detailed {
                    description: "Path to recorded video file".into(),
                    default: Some("./recording.mp4".into()),
                    required: true,
                },
            ),
            (
                "title".into(),
                WorkflowInputDef::DefaultValue("Live Highlight Clip".into()),
            ),
        ]),
        steps: vec![
            WorkflowStep {
                id: "inspect".into(),
                name: Some("Inspect media file".into()),
                command: vec![
                    "biliup".into(),
                    "media".into(),
                    "info".into(),
                    "${inputs.video_file}".into(),
                ],
                condition: None,
                continue_on_error: false,
                approval_required: false,
                timeout_secs: Some(30),
            },
            WorkflowStep {
                id: "highlights".into(),
                name: Some("Extract highlight candidates".into()),
                command: vec![
                    "biliup".into(),
                    "media".into(),
                    "highlights".into(),
                    "${inputs.video_file}".into(),
                    "--top".into(),
                    "3".into(),
                ],
                condition: Some("${steps.inspect.status} == 'ok'".into()),
                continue_on_error: false,
                approval_required: false,
                timeout_secs: Some(60),
            },
            WorkflowStep {
                id: "upload".into(),
                name: Some("Upload highlight (requires human approval)".into()),
                command: vec![
                    "biliup".into(),
                    "video".into(),
                    "upload".into(),
                    "${inputs.video_file}".into(),
                    "--title".into(),
                    "${inputs.title}".into(),
                ],
                condition: Some("${steps.highlights.status} == 'ok'".into()),
                continue_on_error: false,
                approval_required: true,
                timeout_secs: Some(600),
            },
        ],
    };

    match format {
        WorkflowFormat::Yaml => serde_yaml::to_string(&def)
            .map_err(|e| AgentExtError::internal_error(format!("failed to render YAML workflow: {e}"))),
        WorkflowFormat::Toml => toml::to_string_pretty(&def)
            .map_err(|e| AgentExtError::internal_error(format!("failed to render TOML workflow: {e}"))),
    }
}

// ---------------------------------------------------------------------------
// Command dispatcher
// ---------------------------------------------------------------------------

pub async fn run(args: WorkflowArgs, ctx: &ExtRuntimeContext) -> ExtResult<CommandOutput> {
    let executor = DirectProcessStepExecutor::from_ctx(ctx);
    run_with_executor(args, ctx, &executor).await
}

pub async fn run_with_executor(
    args: WorkflowArgs,
    ctx: &ExtRuntimeContext,
    executor: &dyn WorkflowStepExecutor,
) -> ExtResult<CommandOutput> {
    let engine = WorkflowEngine::new(&ctx.config_dir);
    match args.action {
        WorkflowSubcommand::List => {
            let workflows = engine.list_workflows()?;
            let items: Vec<Value> = workflows
                .iter()
                .map(|(p, d)| {
                    json!({
                        "name": d.name,
                        "description": d.description,
                        "steps": d.steps.len(),
                        "trigger": d.trigger,
                        "path": p.display().to_string(),
                    })
                })
                .collect();
            let human = if workflows.is_empty() {
                "No workflows found.".to_string()
            } else {
                workflows
                    .iter()
                    .map(|(_, d)| {
                        format!("- {} ({} steps): {}", d.name, d.steps.len(), d.description)
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok((json!({ "workflows": items, "total": items.len() }), human))
        }
        WorkflowSubcommand::Show { target } => {
            let path = engine.resolve_workflow_path(&target)?;
            let def = WorkflowDef::load_from_path(&path)?;
            let human = format!(
                "Workflow: {}\nDescription: {}\nSteps: {}\nPath: {}",
                def.name,
                def.description,
                def.steps.len(),
                path.display()
            );
            Ok((
                json!({ "path": path.display().to_string(), "workflow": def }),
                human,
            ))
        }
        WorkflowSubcommand::Validate { target } => {
            let path = engine.resolve_workflow_path(&target)?;
            let def = WorkflowDef::load_from_path(&path)?;
            let report = def.validate()?;
            let human = format!(
                "Workflow '{}' is valid ({} steps, {} warnings).",
                report.name,
                report.step_count,
                report.warnings.len()
            );
            Ok((serde_json::to_value(&report).unwrap_or(Value::Null), human))
        }
        WorkflowSubcommand::Run {
            target,
            inputs,
            event_json,
        } => {
            ctx.check_write_allowed("workflow run")?;
            let path = engine.resolve_workflow_path(&target)?;
            let def = WorkflowDef::load_from_path(&path)?;
            let overrides = parse_key_value_pairs(&inputs)?;
            let event_val = match event_json.as_deref() {
                Some(raw) => serde_json::from_str::<Value>(raw).map_err(|e| {
                    AgentExtError::invalid_argument(format!("invalid --event-json: {e}"))
                })?,
                None => Value::Null,
            };

            if ctx.dry_run {
                let resolved_inputs = WorkflowEngine::resolve_inputs(&def, &overrides)?;
                let plan = engine.build_dry_run_plan(&def, &resolved_inputs, &event_val, 0, &[])?;
                return Ok((
                    plan,
                    format!("[dry-run] Planned {} step(s) for workflow '{}'.", def.steps.len(), def.name),
                ));
            }

            let state = engine
                .execute(
                    def,
                    &overrides,
                    event_val,
                    ctx.yes,
                    ctx.account.clone(),
                    executor,
                )
                .await?;
            if state.status == WorkflowRunStatus::Failed {
                return Err(workflow_failed_error(&state));
            }
            let human = match state.status {
                WorkflowRunStatus::AwaitingApproval => format!(
                    "Workflow '{}' paused at step '{}' awaiting approval '{}' (run_id: {}).\nApprove with: biliup agent approvals approve {}\nThen resume: biliup workflow resume {}",
                    state.workflow_name,
                    state.pending_step_id.as_deref().unwrap_or("-"),
                    state.approval_id.as_deref().unwrap_or("-"),
                    state.run_id,
                    state.approval_id.as_deref().unwrap_or("<id>"),
                    state.run_id
                ),
                WorkflowRunStatus::Completed => format!(
                    "Workflow '{}' completed ({} steps, run_id: {}).",
                    state.workflow_name,
                    state.steps.len(),
                    state.run_id
                ),
                _ => format!("Workflow '{}' status: {:?}.", state.workflow_name, state.status),
            };
            Ok((serde_json::to_value(&state).unwrap_or(Value::Null), human))
        }
        WorkflowSubcommand::Resume { run_id } => {
            ctx.check_write_allowed("workflow resume")?;
            if ctx.dry_run {
                let state = engine.load_run_state(&run_id)?;
                let plan = engine.build_dry_run_plan(
                    &state.workflow_def,
                    &state.inputs,
                    &state.event,
                    state.next_step_index,
                    &state.steps,
                )?;
                return Ok((
                    plan,
                    format!("[dry-run] Would resume workflow run '{run_id}' from step index {}.", state.next_step_index),
                ));
            }
            let state = engine
                .resume(&run_id, ctx.yes, ctx.account.clone(), executor)
                .await?;
            if state.status == WorkflowRunStatus::Failed {
                return Err(workflow_failed_error(&state));
            }
            Ok((
                serde_json::to_value(&state).unwrap_or(Value::Null),
                format!(
                    "Resumed workflow run '{}' -> {:?}.",
                    state.run_id, state.status
                ),
            ))
        }
        WorkflowSubcommand::Init { target, format } => {
            ctx.check_write_allowed("workflow init")?;
            let ext = match format {
                WorkflowFormat::Yaml => "yaml",
                WorkflowFormat::Toml => "toml",
            };
            let (wf_name, out_path) = if target.contains('/')
                || target.contains('\\')
                || target.ends_with(".yaml")
                || target.ends_with(".yml")
                || target.ends_with(".toml")
            {
                let p = PathBuf::from(&target);
                let stem = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("sample-workflow")
                    .to_string();
                (stem, p)
            } else {
                validate_safe_slug(&target, "workflow name")?;
                ensure_dir(&engine.workflows_dir, false)?;
                (
                    target.clone(),
                    engine.workflows_dir.join(format!("{target}.{ext}")),
                )
            };
            let rendered = render_sample_workflow(&wf_name, format)?;
            if ctx.dry_run {
                return Ok((
                    json!({
                        "dry_run": true,
                        "path": out_path.display().to_string(),
                        "content": rendered,
                    }),
                    format!("[dry-run] Would create workflow '{}'.", out_path.display()),
                ));
            }
            write_file_atomic(&out_path, rendered.as_bytes(), false)?;
            Ok((
                json!({
                    "name": wf_name,
                    "path": out_path.display().to_string(),
                    "format": ext,
                }),
                format!("Created sample workflow at '{}'.", out_path.display()),
            ))
        }
    }
}

fn workflow_failed_error(state: &WorkflowRunState) -> AgentExtError {
    let failed_step = state.steps.iter().rev().find(|s| s.status == "failed");
    let detail = match failed_step {
        Some(s) => format!(
            "workflow '{}' failed at step '{}' (run_id: {}): {}",
            state.workflow_name,
            s.step_id,
            state.run_id,
            s.error.as_deref().unwrap_or("unknown step error")
        ),
        None => format!(
            "workflow '{}' failed (run_id: {})",
            state.workflow_name, state.run_id
        ),
    };
    AgentExtError::new(crate::agent_ext::error_codes::UPSTREAM_ERROR, detail).with_hint(format!(
        "Inspect saved run state for run_id '{}' under <config_dir>/workflow_runs/{}.json.",
        state.run_id, state.run_id
    ))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct MockExecutor {
        recorded: Arc<Mutex<Vec<Vec<String>>>>,
        responses: Arc<Mutex<BTreeMap<String, Result<Value, String>>>>,
    }

    impl MockExecutor {
        fn new() -> Self {
            Self {
                recorded: Arc::new(Mutex::new(Vec::new())),
                responses: Arc::new(Mutex::new(BTreeMap::new())),
            }
        }

        fn set_response(&self, key: &str, res: Result<Value, String>) {
            self.responses.lock().unwrap().insert(key.to_string(), res);
        }
    }

    #[async_trait::async_trait]
    impl WorkflowStepExecutor for MockExecutor {
        async fn execute_step(
            &self,
            argv: &[String],
            _timeout_secs: Option<u64>,
        ) -> Result<Value, String> {
            self.recorded.lock().unwrap().push(argv.to_vec());
            let key = argv.get(1).cloned().unwrap_or_default();
            if let Some(res) = self.responses.lock().unwrap().get(&key) {
                return res.clone();
            }
            Ok(json!({ "echo_argv": argv }))
        }
    }

    #[test]
    fn yaml_and_toml_workflow_parsing_and_validation() {
        let yaml_src = render_sample_workflow("clip-publish", WorkflowFormat::Yaml).unwrap();
        let def_yaml = WorkflowDef::parse_str(&yaml_src, Some("yaml")).unwrap();
        let report_yaml = def_yaml.validate().unwrap();
        assert!(report_yaml.valid);
        assert_eq!(report_yaml.dependencies["highlights"], vec!["inspect"]);

        let toml_src = render_sample_workflow("clip-publish-toml", WorkflowFormat::Toml).unwrap();
        let def_toml = WorkflowDef::parse_str(&toml_src, Some("toml")).unwrap();
        assert!(def_toml.validate().unwrap().valid);

        // Forward reference must fail validation.
        let bad = WorkflowDef {
            name: "bad-order".into(),
            description: String::new(),
            trigger: None,
            inputs: BTreeMap::new(),
            steps: vec![
                WorkflowStep {
                    id: "first".into(),
                    name: None,
                    command: vec!["biliup".into(), "${steps.second.data.id}".into()],
                    condition: None,
                    continue_on_error: false,
                    approval_required: false,
                    timeout_secs: None,
                },
                WorkflowStep {
                    id: "second".into(),
                    name: None,
                    command: vec!["biliup".into(), "doctor".into()],
                    condition: None,
                    continue_on_error: false,
                    approval_required: false,
                    timeout_secs: None,
                },
            ],
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn safe_argv_interpolation_prevents_command_injection() {
        let mut ctx = InterpolationContext::default();
        let malicious = "video.mp4; rm -rf / && $(whoami) | `cat /etc/passwd`";
        ctx.inputs.insert("title".into(), malicious.into());
        ctx.steps.insert(
            "clip".into(),
            StepExecutionRecord {
                step_id: "clip".into(),
                status: "ok".into(),
                argv: vec![],
                data: json!({
                    "outputs": [{ "path": "/tmp/out $(evil).mp4" }]
                }),
                error: None,
            },
        );

        let template = vec![
            "biliup".into(),
            "video".into(),
            "upload".into(),
            "${steps.clip.data.outputs.0.path}".into(),
            "--title".into(),
            "${inputs.title}".into(),
        ];
        let argv = interpolate_argv(&template, &ctx, true).unwrap();
        // Exact argv arity preserved — NO shell splitting!
        assert_eq!(argv.len(), 6);
        assert_eq!(argv[3], "/tmp/out $(evil).mp4");
        assert_eq!(argv[5], malicious);

        // NUL byte injection is explicitly rejected.
        ctx.inputs.insert("nul".into(), "bad\0arg".into());
        assert!(interpolate_argv(&["${inputs.nul}".into()], &ctx, true).is_err());
    }

    #[test]
    fn condition_evaluator_supports_comparisons_and_logic() {
        let mut ctx = InterpolationContext::default();
        ctx.inputs.insert("mode".into(), "prod".into());
        ctx.steps.insert(
            "analyze".into(),
            StepExecutionRecord {
                step_id: "analyze".into(),
                status: "ok".into(),
                argv: vec![],
                data: json!({ "count": 5, "summary": "Rust 高光时刻" }),
                error: None,
            },
        );

        assert!(
            evaluate_condition(
                "${steps.analyze.data.count} > 2 && ${inputs.mode} == 'prod'",
                &ctx
            )
            .unwrap()
        );
        assert!(
            evaluate_condition("${steps.analyze.data.summary} contains '高光'", &ctx).unwrap()
        );
        assert!(
            !evaluate_condition("${steps.analyze.data.count} < 2 || ${inputs.mode} != 'prod'", &ctx)
                .unwrap()
        );
    }

    #[tokio::test]
    async fn approval_required_pauses_and_resumes_after_human_approval() {
        let dir = tempfile::tempdir().unwrap();
        let engine = WorkflowEngine::new(dir.path());
        let exec = MockExecutor::new();
        exec.set_response(
            "step1",
            Ok(json!({ "output_file": "clip_001.mp4", "score": 95 })),
        );
        exec.set_response("step2", Ok(json!({ "bvid": "BV1approved123" })));

        let def = WorkflowDef {
            name: "clip-and-upload".into(),
            description: "Test pause and resume".into(),
            trigger: None,
            inputs: BTreeMap::from([("src".into(), WorkflowInputDef::DefaultValue("raw.mp4".into()))]),
            steps: vec![
                WorkflowStep {
                    id: "prepare".into(),
                    name: Some("Prepare clip".into()),
                    command: vec!["biliup".into(), "step1".into(), "${inputs.src}".into()],
                    condition: None,
                    continue_on_error: false,
                    approval_required: false,
                    timeout_secs: None,
                },
                WorkflowStep {
                    id: "publish".into(),
                    name: Some("Publish clip".into()),
                    command: vec![
                        "biliup".into(),
                        "step2".into(),
                        "${steps.prepare.data.output_file}".into(),
                    ],
                    condition: Some("${steps.prepare.data.score} >= 80".into()),
                    continue_on_error: false,
                    approval_required: true,
                    timeout_secs: None,
                },
            ],
        };

        // Run without --yes: executes step 1, pauses BEFORE step 2 and enqueues approval!
        let paused = engine
            .execute(def, &BTreeMap::new(), Value::Null, false, Some("acct1".into()), &exec)
            .await
            .unwrap();
        assert_eq!(paused.status, WorkflowRunStatus::AwaitingApproval);
        assert_eq!(paused.pending_step_id.as_deref(), Some("publish"));
        assert_eq!(exec.recorded.lock().unwrap().len(), 1);
        let apr_id = paused.approval_id.clone().expect("approval queued");

        // Trying to resume before approval must fail with CONFIRMATION_REQUIRED.
        let err = engine
            .resume(&paused.run_id, false, Some("acct1".into()), &exec)
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            crate::agent_ext::error_codes::CONFIRMATION_REQUIRED
        );

        // Human approves via ApprovalQueue.
        let queue = ApprovalQueue::new(dir.path());
        queue
            .approve(&apr_id, Some("reviewer".into()), Some("Looks good".into()))
            .unwrap();

        // Resume now executes step 2 with preserved step 1 output interpolation!
        let finished = engine
            .resume(&paused.run_id, false, Some("acct1".into()), &exec)
            .await
            .unwrap();
        assert_eq!(finished.status, WorkflowRunStatus::Completed);
        assert_eq!(finished.steps.len(), 2);
        assert_eq!(finished.steps[1].argv, vec!["biliup", "step2", "clip_001.mp4"]);
        assert_eq!(finished.steps[1].data["bvid"], "BV1approved123");
    }

    #[tokio::test]
    async fn rejected_approval_blocks_workflow_resume() {
        let dir = tempfile::tempdir().unwrap();
        let engine = WorkflowEngine::new(dir.path());
        let exec = MockExecutor::new();
        let def = WorkflowDef {
            name: "gated".into(),
            description: String::new(),
            trigger: None,
            inputs: BTreeMap::new(),
            steps: vec![WorkflowStep {
                id: "danger".into(),
                name: None,
                command: vec!["biliup".into(), "delete".into()],
                condition: None,
                continue_on_error: false,
                approval_required: true,
                timeout_secs: None,
            }],
        };
        let paused = engine
            .execute(def, &BTreeMap::new(), Value::Null, false, None, &exec)
            .await
            .unwrap();
        let apr_id = paused.approval_id.unwrap();
        ApprovalQueue::new(dir.path())
            .reject(&apr_id, Some("reviewer".into()), Some("No".into()))
            .unwrap();

        let err = engine.resume(&paused.run_id, false, None, &exec).await.unwrap_err();
        assert_eq!(err.code, crate::agent_ext::error_codes::PERMISSION_DENIED);
        assert_eq!(
            engine.load_run_state(&paused.run_id).unwrap().status,
            WorkflowRunStatus::Rejected
        );
    }

    #[tokio::test]
    async fn workflow_dry_run_plan_and_continue_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());

        // 1. Init -> List -> Validate -> Dry-run via CLI handler
        let (init_val, _) = run(
            WorkflowArgs {
                action: WorkflowSubcommand::Init {
                    target: "auto-highlight".into(),
                    format: WorkflowFormat::Yaml,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(init_val["name"], "auto-highlight");

        let (list_val, _) = run(
            WorkflowArgs {
                action: WorkflowSubcommand::List,
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(list_val["total"], 1);

        ctx.dry_run = true;
        let exec = MockExecutor::new();
        let (plan, _) = run_with_executor(
            WorkflowArgs {
                action: WorkflowSubcommand::Run {
                    target: "auto-highlight".into(),
                    inputs: vec!["video_file=stream.mp4".into()],
                    event_json: None,
                },
            },
            &ctx,
            &exec,
        )
        .await
        .unwrap();
        assert_eq!(plan["dry_run"], true);
        assert_eq!(plan["steps"].as_array().unwrap().len(), 3);
        assert_eq!(plan["steps"][0]["command_preview"][3], "stream.mp4");
        assert_eq!(plan["steps"][1]["depends_on"], json!(["inspect"]));
        assert!(exec.recorded.lock().unwrap().is_empty());

        // 2. continue_on_error allows workflow to proceed after a failing step
        let engine = WorkflowEngine::new(dir.path());
        exec.set_response("fail-step", Err("transient error".into()));
        exec.set_response("next-step", Ok(json!({ "recovered": true })));
        let def = WorkflowDef {
            name: "resilient".into(),
            description: String::new(),
            trigger: None,
            inputs: BTreeMap::new(),
            steps: vec![
                WorkflowStep {
                    id: "s1".into(),
                    name: None,
                    command: vec!["biliup".into(), "fail-step".into()],
                    condition: None,
                    continue_on_error: true,
                    approval_required: false,
                    timeout_secs: None,
                },
                WorkflowStep {
                    id: "s2".into(),
                    name: None,
                    command: vec!["biliup".into(), "next-step".into()],
                    condition: Some("${steps.s1.status} == 'failed'".into()),
                    continue_on_error: false,
                    approval_required: false,
                    timeout_secs: None,
                },
            ],
        };
        let state = engine
            .execute(def, &BTreeMap::new(), Value::Null, true, None, &exec)
            .await
            .unwrap();
        assert_eq!(state.status, WorkflowRunStatus::Completed);
        assert_eq!(state.steps[0].status, "failed");
        assert_eq!(state.steps[1].status, "ok");
        assert_eq!(state.steps[1].data["recovered"], true);
    }

    #[tokio::test]
    async fn workflow_failed_step_returns_err_and_read_only_precedes_dry_run() {
        let dir = tempfile::tempdir().unwrap();
        let wf_path = dir.path().join("fail-demo.yaml");
        std::fs::write(
            &wf_path,
            r#"
name: fail-demo
steps:
  - id: boom
    command: ["biliup", "boom-step"]
"#,
        )
        .unwrap();

        let mut ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        ctx.read_only = true;
        ctx.dry_run = true;
        let exec = MockExecutor::new();
        // --read-only MUST reject even when --dry-run is also set
        let ro_err = run_with_executor(
            WorkflowArgs {
                action: WorkflowSubcommand::Run {
                    target: wf_path.to_str().unwrap().into(),
                    inputs: vec![],
                    event_json: None,
                },
            },
            &ctx,
            &exec,
        )
        .await
        .unwrap_err();
        assert_eq!(ro_err.code, crate::agent_ext::error_codes::READ_ONLY_MODE);

        // Failing step MUST cause `run_with_executor` to return Err with run_id and step_id
        ctx.read_only = false;
        ctx.dry_run = false;
        exec.set_response("boom-step", Err("upstream rejected".into()));
        let fail_err = run_with_executor(
            WorkflowArgs {
                action: WorkflowSubcommand::Run {
                    target: wf_path.to_str().unwrap().into(),
                    inputs: vec![],
                    event_json: None,
                },
            },
            &ctx,
            &exec,
        )
        .await
        .unwrap_err();
        assert!(fail_err.message.contains("boom"));
        assert!(fail_err.message.contains("wfr_"));
        assert!(fail_err.message.contains("upstream rejected"));
    }

    #[test]
    fn direct_process_executor_propagates_parent_context_flags() {
        let mut ctx = ExtRuntimeContext::with_dirs("/tmp/cfg", "/tmp/work");
        ctx.account = Some("work".into());
        ctx.context = Some("prod".into());
        ctx.explicit_cookie = Some(PathBuf::from("/tmp/explicit.json"));
        ctx.proxy = Some("http://127.0.0.1:7890".into());

        let exec = DirectProcessStepExecutor::from_ctx(&ctx);
        let args = exec.build_biliup_args(&["doctor".into(), "--offline".into()]);
        assert_eq!(
            args,
            vec![
                "--json",
                "--no-interactive",
                "--account",
                "work",
                "--context",
                "prod",
                "--user-cookie",
                "/tmp/explicit.json",
                "--proxy",
                "http://127.0.0.1:7890",
                "doctor",
                "--offline",
            ]
        );

        // Without explicit_cookie, --user-cookie is NOT injected (so --account takes effect!)
        ctx.explicit_cookie = None;
        let exec_no_cookie = DirectProcessStepExecutor::from_ctx(&ctx);
        let args2 = exec_no_cookie.build_biliup_args(&["doctor".into()]);
        assert!(!args2.contains(&"--user-cookie".to_string()));
        assert!(args2.contains(&"--account".to_string()));
    }
}
