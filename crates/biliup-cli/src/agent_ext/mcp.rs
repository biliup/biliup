//! 1.9 Standard MCP Server (`biliup mcp serve`).
//!
//! Features:
//! - Stdio line-delimited JSON-RPC 2.0 server compatible with MCP `2024-11-05` & `2025-03-26`
//! - Strict stdout isolation (only JSON-RPC 2.0 frames on stdout; diagnostics via `tracing` to stderr)
//! - Full method coverage: `initialize`, `notifications/initialized`, `ping`, `tools/list`,
//!   `tools/call`, `resources/list`, `resources/read`, `prompts/list`, `prompts/get`,
//!   `notifications/cancelled`
//! - Security controls: `--read-only`, `--domains <csv>`, and two-phase write confirmation
//!   (`"confirm": true` required for mutating tools unless `--allow-write` is enabled)
//! - Zero-coupling CLI reuse via `McpCommandExecutor` trait
//! - Built-in async background task registry (`mcp_task_start`, `mcp_task_status`, `mcp_task_cancel`)
//!   with `CancellationToken` cancellation.

use crate::agent_ext::assistant::{AgentProfileStore, ApprovalQueue, ApprovalStatusFilter};
use crate::agent_ext::events::EventBus;
use crate::agent_ext::plugin::PluginManager;
use crate::agent_ext::workflow::WorkflowEngine;
use crate::agent_ext::{
    AgentExtError, CommandOutput, ExtResult, ExtRuntimeContext, error_codes, generate_id,
    now_rfc3339, redact_json,
};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub const MCP_PROTOCOL_2024_11_05: &str = "2024-11-05";
pub const MCP_PROTOCOL_2025_03_26: &str = "2025-03-26";
pub const SUPPORTED_MCP_PROTOCOLS: &[&str] = &[MCP_PROTOCOL_2025_03_26, MCP_PROTOCOL_2024_11_05];

// JSON-RPC 2.0 standard error codes
const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_PERMISSION: i64 = -32001;
const ERR_RESOURCE_NOT_FOUND: i64 = -32002;
const ERR_CANCELLED: i64 = -32800;

// ---------------------------------------------------------------------------
// CLI definitions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Args)]
pub struct McpArgs {
    #[command(subcommand)]
    pub action: McpSubcommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum McpSubcommand {
    /// Start the MCP server on stdio (line-delimited JSON-RPC 2.0)
    Serve(McpServeArgs),
    /// Print the resolved MCP tool catalog for inspection
    Tools(McpServeArgs),
}

#[derive(Debug, Clone, Args, Default)]
pub struct McpServeArgs {
    /// Restrict exposed & callable tools to a comma-separated list of domains
    /// (e.g. search,video,user,library,comment,danmaku,dynamic,analytics,live,record,download,media,task,system).
    /// Note: `--read-only` is inherited from global CLI flags via `ExtRuntimeContext.read_only`.
    #[arg(long, value_delimiter = ',')]
    pub domains: Vec<String>,
    /// Allow mutating tools to execute without two-phase `"confirm": true`
    #[arg(long)]
    pub allow_write: bool,
}

// ---------------------------------------------------------------------------
// Zero-coupling CLI Executor Trait
// ---------------------------------------------------------------------------

/// Callback interface decoupling MCP tool execution from CLI argument parsing / dispatch.
/// Wave 2 injects the in-process unified CLI dispatcher; standalone invocations can use
/// [`SubprocessMcpExecutor`].
#[async_trait::async_trait]
pub trait McpCommandExecutor: Send + Sync {
    async fn run_cli_json(&self, args: Vec<String>) -> Result<Value, Value>;
}

/// Default executor that invokes the current `biliup` executable with `--json --no-interactive`.
pub struct SubprocessMcpExecutor {
    pub account: Option<String>,
    pub user_cookie: Option<PathBuf>,
}

impl Default for SubprocessMcpExecutor {
    fn default() -> Self {
        Self {
            account: None,
            user_cookie: None,
        }
    }
}

#[async_trait::async_trait]
impl McpCommandExecutor for SubprocessMcpExecutor {
    async fn run_cli_json(&self, args: Vec<String>) -> Result<Value, Value> {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("biliup"));
        let mut cmd = Command::new(exe);
        cmd.arg("--json").arg("--no-interactive").kill_on_drop(true);
        if let Some(ref acct) = self.account {
            cmd.arg("--account").arg(acct);
        }
        if let Some(ref cookie) = self.user_cookie {
            cmd.arg("--user-cookie").arg(cookie);
        }
        cmd.args(&args);

        let output = cmd.output().await.map_err(|e| {
            json!({
                "code": error_codes::INTERNAL_ERROR,
                "message": format!("failed to spawn biliup subprocess: {e}"),
                "retryable": false,
            })
        })?;

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

        if let Ok(parsed) = serde_json::from_str::<Value>(&stdout) {
            if output.status.success() {
                if parsed.get("success") == Some(&Value::Bool(false)) {
                    return Err(parsed.get("error").cloned().unwrap_or(parsed));
                }
                return Ok(parsed.get("data").cloned().unwrap_or(parsed));
            }
            return Err(parsed.get("error").cloned().unwrap_or(parsed));
        }

        if output.status.success() {
            Ok(json!({ "output": stdout }))
        } else {
            Err(json!({
                "code": error_codes::UPSTREAM_ERROR,
                "message": if stderr.is_empty() { stdout } else { stderr },
                "exit_code": output.status.code(),
                "retryable": false,
            }))
        }
    }
}

// ---------------------------------------------------------------------------
// Policy & Tool Catalog
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct McpPolicy {
    pub read_only: bool,
    pub allow_write: bool,
    /// Empty means all domains are allowed.
    pub allowed_domains: BTreeSet<String>,
}

impl McpPolicy {
    pub fn new(read_only: bool, allow_write: bool, domains: Vec<String>) -> Self {
        let allowed_domains = domains
            .into_iter()
            .map(|d| d.trim().to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .collect();
        Self {
            read_only,
            allow_write: allow_write && !read_only,
            allowed_domains,
        }
    }

    pub fn from_args(args: &McpServeArgs, global_read_only: bool) -> Self {
        Self::new(global_read_only, args.allow_write, args.domains.clone())
    }

    pub fn is_domain_allowed(&self, domain: &str) -> bool {
        self.allowed_domains.is_empty()
            || self.allowed_domains.contains(&domain.to_ascii_lowercase())
    }

    pub fn is_tool_visible(&self, spec: &McpToolSpec) -> bool {
        if !self.is_domain_allowed(spec.domain) {
            return false;
        }
        if self.read_only && spec.mutating {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone)]
pub struct McpToolSpec {
    pub name: &'static str,
    pub domain: &'static str,
    pub description: &'static str,
    pub mutating: bool,
    pub destructive: bool,
    pub input_schema: Value,
}

impl McpToolSpec {
    pub fn to_mcp_json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
            "annotations": {
                "readOnlyHint": !self.mutating,
                "destructiveHint": self.destructive,
                "idempotentHint": !self.mutating,
                "openWorldHint": true
            }
        })
    }
}

/// Builds the complete standard MCP tool catalog (25 CLI tools + 3 async task tools).
pub fn standard_tool_catalog() -> Vec<McpToolSpec> {
    vec![
        // --- Search domain ---
        McpToolSpec {
            name: "biliup_search_video",
            domain: "search",
            description: "Search Bilibili videos by keyword with optional sorting, time range, duration, category, and pagination.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["keyword"],
                "properties": {
                    "keyword": { "type": "string", "description": "Search query" },
                    "order": { "type": "string", "enum": ["totalrank", "plays", "pubdate", "dm", "stow"] },
                    "days": { "type": "integer", "minimum": 1 },
                    "duration": { "type": "string" },
                    "category": { "type": "string" },
                    "page": { "type": "integer", "minimum": 1 },
                    "page_size": { "type": "integer", "minimum": 1, "maximum": 50 }
                }
            }),
        },
        McpToolSpec {
            name: "biliup_trending",
            domain: "search",
            description: "Fetch Bilibili trending content: hot videos, category ranking, weekly must-watch, or precious list.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["hot", "rank", "weekly", "precious"], "default": "hot" },
                    "category": { "type": "string", "description": "Category name or tid (for kind=rank)" },
                    "number": { "type": "integer", "description": "Issue number (for kind=weekly)" }
                }
            }),
        },
        // --- Video domain ---
        McpToolSpec {
            name: "biliup_video_get",
            domain: "video",
            description: "Retrieve detailed metadata, pages, tags, staff, and season info for a Bilibili video (BV/av/URL).",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["target"],
                "properties": {
                    "target": { "type": "string", "description": "BV ID, av ID, bilibili URL, or b23.tv short link" }
                }
            }),
        },
        McpToolSpec {
            name: "biliup_video_text",
            domain: "video",
            description: "Extract video subtitle transcript (with fallback to description/tags/chapters) for AI summarization.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["target"],
                "properties": {
                    "target": { "type": "string" },
                    "page": { "type": "integer", "minimum": 1 },
                    "timestamps": { "type": "boolean" }
                }
            }),
        },
        McpToolSpec {
            name: "biliup_video_upload",
            domain: "video",
            description: "Upload and submit video files to Bilibili. Mutating operation requiring confirmation unless --allow-write is set.",
            mutating: true,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["files"],
                "properties": {
                    "files": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "title": { "type": "string", "maxLength": 80 },
                    "desc": { "type": "string" },
                    "tid": { "type": "integer" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "cover": { "type": "string" },
                    "template": { "type": "string" },
                    "dtime": { "type": "integer" },
                    "dry_run": { "type": "boolean" },
                    "confirm": { "type": "boolean", "description": "Set true after human approval when --allow-write is off" }
                }
            }),
        },
        McpToolSpec {
            name: "biliup_video_status",
            domain: "video",
            description: "Check review/audit status and rejection details of an uploaded Bilibili video.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["vid"],
                "properties": {
                    "vid": { "type": "string" }
                }
            }),
        },
        // --- User domain ---
        McpToolSpec {
            name: "biliup_user_info",
            domain: "user",
            description: "Query public profile and stats of a Bilibili UID, or the currently authenticated user if uid is omitted.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "uid": { "type": "string", "description": "Target Bilibili UID (omit for current logged-in user)" }
                }
            }),
        },
        // --- Library domain ---
        McpToolSpec {
            name: "biliup_history_list",
            domain: "library",
            description: "List Bilibili watch history with optional type, day window, keyword, and max item filters.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["all", "video", "live", "article"], "default": "all" },
                    "days": { "type": "integer", "minimum": 1 },
                    "keyword": { "type": "string" },
                    "max_items": { "type": "integer", "minimum": 1 }
                }
            }),
        },
        McpToolSpec {
            name: "biliup_favorite_get",
            domain: "library",
            description: "Inspect Bilibili favorite folders or list items inside a favorite folder (read-only).",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "items"], "default": "list" },
                    "uid": { "type": "string", "description": "Optional target Bilibili UID (for action=list)" },
                    "folder_id": { "type": "string", "description": "Favorite folder media_id (required for action=items)" },
                    "keyword": { "type": "string" },
                    "page": { "type": "integer", "minimum": 1 },
                    "page_size": { "type": "integer", "minimum": 1, "maximum": 20 }
                }
            }),
        },
        McpToolSpec {
            name: "biliup_favorite_manage",
            domain: "library",
            description: "Manage Bilibili favorite folders and items (list, items, create, edit, delete, add, remove, move, clean).",
            mutating: true,
            destructive: true,
            input_schema: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["list", "items", "create", "edit", "delete", "add", "remove", "move", "clean"] },
                    "uid": { "type": "string", "description": "Optional target Bilibili UID (for action=list)" },
                    "folder_id": { "type": "string" },
                    "target_folder_id": { "type": "string" },
                    "vid": { "type": "string" },
                    "title": { "type": "string" },
                    "intro": { "type": "string" },
                    "private": { "type": "boolean" },
                    "keyword": { "type": "string" },
                    "page": { "type": "integer", "minimum": 1 },
                    "page_size": { "type": "integer", "minimum": 1, "maximum": 20 },
                    "dry_run": { "type": "boolean" },
                    "confirm": { "type": "boolean" }
                }
            }),
        },
        // --- Comment domain ---
        McpToolSpec {
            name: "biliup_comment_list",
            domain: "comment",
            description: "List comments on a Bilibili video with hot/time sorting and pagination.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["vid"],
                "properties": {
                    "vid": { "type": "string" },
                    "sort": { "type": "string", "enum": ["hot", "time"], "default": "hot" },
                    "page": { "type": "integer", "minimum": 1 },
                    "page_size": { "type": "integer", "minimum": 1, "maximum": 50 }
                }
            }),
        },
        McpToolSpec {
            name: "biliup_comment_reply",
            domain: "comment",
            description: "Reply to a Bilibili video comment. High-risk mutating action requiring human confirmation unless --allow-write is set.",
            mutating: true,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["vid", "rpid", "message"],
                "properties": {
                    "vid": { "type": "string" },
                    "rpid": { "type": "integer" },
                    "message": { "type": "string" },
                    "dry_run": { "type": "boolean" },
                    "confirm": { "type": "boolean" }
                }
            }),
        },
        // --- Danmaku domain ---
        McpToolSpec {
            name: "biliup_danmaku_export",
            domain: "danmaku",
            description: "Export Bilibili video danmaku in json, xml, or ass format.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["vid"],
                "properties": {
                    "vid": { "type": "string" },
                    "format": { "type": "string", "enum": ["json", "xml", "ass"], "default": "json" },
                    "page": { "type": "integer", "minimum": 1 },
                    "output": { "type": "string", "description": "Optional output file path (disallowed in --read-only mode)" }
                }
            }),
        },
        McpToolSpec {
            name: "biliup_danmaku_density",
            domain: "danmaku",
            description: "Analyze danmaku density curve and high-energy peaks for a Bilibili video or local XML file.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "vid": { "type": "string" },
                    "local_xml": { "type": "string" },
                    "bucket_secs": { "type": "integer", "minimum": 1 },
                    "top": { "type": "integer", "minimum": 1 }
                }
            }),
        },
        // --- Dynamic domain ---
        McpToolSpec {
            name: "biliup_dynamic_list",
            domain: "dynamic",
            description: "List public dynamics for a UID or the authenticated user's following dynamic feed.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "uid": { "type": "string" },
                    "type": { "type": "string", "enum": ["all", "video", "article", "draw"] }
                }
            }),
        },
        // --- Analytics domain ---
        McpToolSpec {
            name: "biliup_analytics_overview",
            domain: "analytics",
            description: "Retrieve creator analytics overview metrics (followers, views, likes, coins, favorites, recent videos).",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "days": { "type": "integer", "enum": [7, 30, 90], "default": 7 }
                }
            }),
        },
        // --- Live domain ---
        McpToolSpec {
            name: "biliup_live_following",
            domain: "live",
            description: "List followed Bilibili streamers and their live status.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "online": { "type": "boolean", "default": true }
                }
            }),
        },
        // --- Record domain ---
        McpToolSpec {
            name: "biliup_record_get",
            domain: "record",
            description: "Inspect livestream recording rooms, history sessions, and local recorded files (read-only).",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "get", "history", "files"], "default": "list" },
                    "id": { "type": "string", "description": "Room ID/URL/remark (for get) or streamer filter (for history)" },
                    "dir": { "type": "string", "description": "Optional directory path (for files)" },
                    "limit": { "type": "integer", "minimum": 1 }
                }
            }),
        },
        McpToolSpec {
            name: "biliup_record_manage",
            domain: "record",
            description: "Manage livestream recording tasks (list, get, add, update, remove, pause, resume, history, files, cleanup).",
            mutating: true,
            destructive: true,
            input_schema: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["list", "get", "add", "update", "remove", "pause", "resume", "history", "files", "cleanup"] },
                    "id": { "type": "string" },
                    "url": { "type": "string" },
                    "remark": { "type": "string" },
                    "template": { "type": "string" },
                    "dir": { "type": "string" },
                    "older_than": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1 },
                    "dry_run": { "type": "boolean" },
                    "confirm": { "type": "boolean" }
                }
            }),
        },
        // --- Download domain ---
        McpToolSpec {
            name: "biliup_download",
            domain: "download",
            description: "Download video/audio/livestream media across supported platforms.",
            mutating: true,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["url"],
                "properties": {
                    "url": { "type": "string" },
                    "output": { "type": "string" },
                    "quality": { "type": "string" },
                    "page": { "type": "integer", "minimum": 1 },
                    "audio_only": { "type": "boolean" },
                    "all_pages": { "type": "boolean" },
                    "vod": { "type": "boolean" },
                    "live": { "type": "boolean" },
                    "dry_run": { "type": "boolean" },
                    "confirm": { "type": "boolean" }
                }
            }),
        },
        // --- Media domain ---
        McpToolSpec {
            name: "biliup_media_info",
            domain: "media",
            description: "Inspect local media file duration, container, codecs, resolution, and streams.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["file"],
                "properties": {
                    "file": { "type": "string" }
                }
            }),
        },
        McpToolSpec {
            name: "biliup_media_highlights",
            domain: "media",
            description: "Compute highlight candidate clip intervals from danmaku density peaks and optional subtitles.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["target"],
                "properties": {
                    "target": { "type": "string", "description": "Local video or danmaku XML path" },
                    "subtitle": { "type": "string" },
                    "top": { "type": "integer", "minimum": 1 }
                }
            }),
        },
        // --- Task domain ---
        McpToolSpec {
            name: "biliup_task_get",
            domain: "task",
            description: "Inspect biliup background VOD, render, auto-clip, and upload tasks or task logs (read-only).",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "get", "logs"], "default": "list" },
                    "task_id": { "type": "string", "description": "Task ID (required for get and logs)" },
                    "kind": { "type": "string", "enum": ["vod", "render", "autoclip", "upload"] },
                    "status": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1 },
                    "lines": { "type": "integer", "minimum": 1 }
                }
            }),
        },
        McpToolSpec {
            name: "biliup_task_manage",
            domain: "task",
            description: "Inspect or control biliup background VOD, render, auto-clip, and upload tasks.",
            mutating: true,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["list", "get", "cancel", "retry", "logs"] },
                    "task_id": { "type": "string" },
                    "kind": { "type": "string", "enum": ["vod", "render", "autoclip", "upload"] },
                    "status": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1 },
                    "lines": { "type": "integer", "minimum": 1 },
                    "dry_run": { "type": "boolean" },
                    "confirm": { "type": "boolean" }
                }
            }),
        },
        // --- System domain ---
        McpToolSpec {
            name: "biliup_doctor",
            domain: "system",
            description: "Diagnose biliup CLI environment: FFmpeg, database, credentials, plugins, and disk availability.",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "properties": {}
            }),
        },
        // --- Built-in MCP Async Background Task Table ---
        McpToolSpec {
            name: "mcp_task_start",
            domain: "task",
            description: "Start a long-running biliup MCP tool asynchronously in the background and return a task_id immediately.",
            mutating: true,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["tool"],
                "properties": {
                    "tool": { "type": "string", "description": "Name of any authorized biliup_* tool" },
                    "arguments": { "type": "object", "default": {} },
                    "confirm": { "type": "boolean", "description": "Confirmation passed through for mutating target tools" }
                }
            }),
        },
        McpToolSpec {
            name: "mcp_task_status",
            domain: "task",
            description: "Query progress, status, and result of an async MCP background task (or list all tasks when task_id is omitted).",
            mutating: false,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string" }
                }
            }),
        },
        McpToolSpec {
            name: "mcp_task_cancel",
            domain: "task",
            description: "Cancel a running async MCP background task via its CancellationToken.",
            mutating: true,
            destructive: false,
            input_schema: json!({
                "type": "object",
                "required": ["task_id"],
                "properties": {
                    "task_id": { "type": "string" },
                    "confirm": { "type": "boolean" }
                }
            }),
        },
    ]
}

/// Returns whether a concrete MCP tool invocation is mutating (distinguishing read-only
/// actions inside composite `*_manage` tools).
fn is_tool_call_mutating(spec: &McpToolSpec, arguments: &Value) -> bool {
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim);
    match spec.name {
        "biliup_favorite_manage" => !matches!(action, Some("list" | "items")),
        "biliup_record_manage" => !matches!(action, Some("list" | "get" | "history" | "files")),
        "biliup_task_manage" => !matches!(action, Some("list" | "get" | "logs")),
        _ => spec.mutating,
    }
}

fn is_tool_call_destructive(spec: &McpToolSpec, arguments: &Value) -> bool {
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim);
    match spec.name {
        "biliup_favorite_manage" => matches!(action, Some("delete" | "clean")),
        "biliup_record_manage" => matches!(action, Some("remove" | "cleanup")),
        "biliup_task_manage" => false,
        _ => spec.destructive,
    }
}

/// Inserts a boolean CLI flag (e.g. `--yes`, `--dry-run`) before any `--` separator
/// without duplicating it if already present before `--`.
fn ensure_cli_flag(cli: &mut Vec<String>, flag: &str) {
    let dd_pos = cli.iter().position(|a| a == "--");
    let check_slice = match dd_pos {
        Some(idx) => &cli[..idx],
        None => cli.as_slice(),
    };
    if check_slice.iter().any(|a| a == flag) {
        return;
    }
    match dd_pos {
        Some(idx) => cli.insert(idx, flag.to_string()),
        None => cli.push(flag.to_string()),
    }
}

fn push_opt_flag_value(cli: &mut Vec<String>, flag: &str, value: String) {
    if value.starts_with('-') {
        cli.push(format!("{flag}={value}"));
    } else {
        cli.push(flag.to_string());
        cli.push(value);
    }
}

fn validate_no_nul(val: &str, field: &str, tool_name: &str) -> ExtResult<()> {
    if val.contains('\0') {
        return Err(AgentExtError::invalid_argument(format!(
            "argument '{field}' for tool '{tool_name}' must not contain NUL bytes"
        )));
    }
    Ok(())
}

fn validate_no_leading_dash(val: &str, field: &str, tool_name: &str) -> ExtResult<()> {
    validate_no_nul(val, field, tool_name)?;
    if val.starts_with('-') {
        return Err(AgentExtError::invalid_argument(format!(
            "argument '{field}' for tool '{tool_name}' must not start with '-'"
        )));
    }
    Ok(())
}

fn parse_u64_field(obj: &serde_json::Map<String, Value>, key: &str, tool_name: &str) -> ExtResult<Option<String>> {
    let Some(raw_val) = obj.get(key) else {
        return Ok(None);
    };
    if raw_val.is_null() {
        return Ok(None);
    }
    if let Some(n) = raw_val.as_u64() {
        return Ok(Some(n.to_string()));
    }
    if let Some(s) = raw_val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        validate_no_leading_dash(trimmed, key, tool_name)?;
        if trimmed.parse::<u64>().is_ok() {
            return Ok(Some(trimmed.to_string()));
        }
    }
    Err(AgentExtError::invalid_argument(format!(
        "argument '{key}' for tool '{tool_name}' must be an unsigned integer"
    )))
}

fn validate_task_kind(raw: &str, tool_name: &str) -> ExtResult<&'static str> {
    match raw {
        "vod" => Ok("vod"),
        "render" => Ok("render"),
        "autoclip" => Ok("autoclip"),
        "upload" => Ok("upload"),
        other => Err(AgentExtError::invalid_argument(format!(
            "invalid 'kind' '{other}' for tool '{tool_name}': expected one of vod, render, autoclip, upload"
        ))),
    }
}

/// Translates an MCP tool invocation `(tool_name, arguments)` into canonical `biliup` CLI argv.
pub fn map_tool_to_cli_args(tool_name: &str, args: &Value) -> ExtResult<Vec<String>> {
    let obj = args
        .as_object()
        .ok_or_else(|| AgentExtError::invalid_argument("tool arguments must be a JSON object"))?;

    let req_str = |key: &str| -> ExtResult<String> {
        let s = obj
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                AgentExtError::invalid_argument(format!(
                    "missing required string argument '{key}' for tool '{tool_name}'"
                ))
            })?;
        validate_no_nul(&s, key, tool_name)?;
        Ok(s)
    };
    let opt_str = |key: &str| -> ExtResult<Option<String>> {
        match obj.get(key).and_then(Value::as_str).map(str::trim) {
            Some(s) if !s.is_empty() => {
                validate_no_nul(s, key, tool_name)?;
                Ok(Some(s.to_string()))
            }
            _ => Ok(None),
        }
    };
    let req_safe_str = |key: &str| -> ExtResult<String> {
        let s = req_str(key)?;
        validate_no_leading_dash(&s, key, tool_name)?;
        Ok(s)
    };
    let opt_safe_str = |key: &str| -> ExtResult<Option<String>> {
        match opt_str(key)? {
            Some(s) => {
                validate_no_leading_dash(&s, key, tool_name)?;
                Ok(Some(s))
            }
            None => Ok(None),
        }
    };
    let req_u64_id = |key: &str| -> ExtResult<String> {
        parse_u64_field(obj, key, tool_name)?.ok_or_else(|| {
            AgentExtError::invalid_argument(format!(
                "missing required integer argument '{key}' for tool '{tool_name}'"
            ))
        })
    };
    let opt_u64 = |key: &str| -> Option<u64> { obj.get(key).and_then(Value::as_u64) };
    let opt_bool = |key: &str| -> bool { obj.get(key).and_then(Value::as_bool).unwrap_or(false) };

    let mut cli: Vec<String> = match tool_name {
        "biliup_search_video" => {
            let keyword = req_str("keyword")?;
            let mut v = vec!["search".into(), "video".into()];
            if let Some(s) = opt_str("order")? {
                let valid = match s.as_str() {
                    "totalrank" => "totalrank",
                    "plays" => "plays",
                    "pubdate" => "pubdate",
                    "dm" => "dm",
                    "stow" => "stow",
                    other => {
                        return Err(AgentExtError::invalid_argument(format!(
                            "invalid 'order' '{other}' for tool '{tool_name}': expected one of totalrank, plays, pubdate, dm, stow"
                        )));
                    }
                };
                v.extend(["--order".into(), valid.into()]);
            }
            if let Some(n) = opt_u64("days") {
                v.extend(["--days".into(), n.to_string()]);
            }
            if let Some(s) = opt_safe_str("duration")? {
                v.extend(["--duration".into(), s]);
            }
            if let Some(s) = opt_safe_str("category")? {
                v.extend(["--category".into(), s]);
            }
            if let Some(n) = opt_u64("page") {
                v.extend(["--page".into(), n.to_string()]);
            }
            if let Some(n) = opt_u64("page_size") {
                v.extend(["--page-size".into(), n.to_string()]);
            }
            v.push("--".into());
            v.push(keyword);
            v
        }
        "biliup_trending" => {
            let kind = opt_str("kind")?.unwrap_or_else(|| "hot".to_string());
            match kind.as_str() {
                "hot" => vec!["trending".into(), "hot".into()],
                "rank" => {
                    let mut v = vec!["trending".into(), "rank".into()];
                    if let Some(s) = opt_safe_str("category")? {
                        v.extend(["--category".into(), s]);
                    }
                    v
                }
                "weekly" => {
                    let mut v = vec!["trending".into(), "weekly".into()];
                    if let Some(n) = opt_u64("number") {
                        v.extend(["--number".into(), n.to_string()]);
                    }
                    v
                }
                "precious" => vec!["trending".into(), "precious".into()],
                other => {
                    return Err(AgentExtError::invalid_argument(format!(
                        "invalid 'kind' '{other}' for tool '{tool_name}': expected one of hot, rank, weekly, precious"
                    )));
                }
            }
        }
        "biliup_video_get" => vec!["video".into(), "get".into(), req_safe_str("target")?],
        "biliup_video_text" => {
            let mut v = vec!["video".into(), "text".into(), req_safe_str("target")?];
            if let Some(n) = opt_u64("page") {
                v.extend(["--page".into(), n.to_string()]);
            }
            if opt_bool("timestamps") {
                v.push("--timestamps".into());
            }
            v
        }
        "biliup_video_upload" => {
            let files = obj
                .get("files")
                .and_then(Value::as_array)
                .filter(|arr| !arr.is_empty())
                .ok_or_else(|| {
                    AgentExtError::invalid_argument(
                        "biliup_video_upload requires non-empty 'files' array",
                    )
                })?;
            let mut validated_files = Vec::with_capacity(files.len());
            for f in files {
                let s = f
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AgentExtError::invalid_argument(
                            "each entry in 'files' must be a non-empty string path",
                        )
                    })?;
                validate_no_nul(s, "files", tool_name)?;
                validated_files.push(s.to_string());
            }
            let mut v = vec!["video".into(), "upload".into()];
            if let Some(s) = opt_str("title")? {
                push_opt_flag_value(&mut v, "--title", s);
            }
            if let Some(s) = opt_str("desc")? {
                push_opt_flag_value(&mut v, "--desc", s);
            }
            if let Some(n) = opt_u64("tid") {
                v.extend(["--tid".into(), n.to_string()]);
            }
            if let Some(tags) = obj.get("tags").and_then(Value::as_array) {
                let mut joined = Vec::with_capacity(tags.len());
                for t in tags {
                    let ts = t.as_str().ok_or_else(|| {
                        AgentExtError::invalid_argument("each entry in 'tags' must be a string")
                    })?;
                    validate_no_nul(ts, "tags", tool_name)?;
                    if !ts.trim().is_empty() {
                        joined.push(ts.trim());
                    }
                }
                if !joined.is_empty() {
                    push_opt_flag_value(&mut v, "--tag", joined.join(","));
                }
            }
            if let Some(s) = opt_safe_str("cover")? {
                v.extend(["--cover".into(), s]);
            }
            if let Some(s) = opt_safe_str("template")? {
                v.extend(["--template".into(), s]);
            }
            if let Some(n) = opt_u64("dtime") {
                v.extend(["--dtime".into(), n.to_string()]);
            }
            // Place `--` before positional file paths so filenames can NEVER inject CLI flags!
            v.push("--".into());
            v.extend(validated_files);
            v
        }
        "biliup_video_status" => vec!["video".into(), "status".into(), req_safe_str("vid")?],
        "biliup_user_info" => match parse_u64_field(obj, "uid", tool_name)? {
            Some(uid) => vec!["user".into(), "get".into(), uid],
            None => vec!["user".into(), "me".into()],
        },
        "biliup_history_list" => {
            let kind = opt_str("kind")?.unwrap_or_else(|| "all".to_string());
            let valid_kind = match kind.as_str() {
                "all" => "all",
                "video" => "video",
                "live" => "live",
                "article" => "article",
                other => {
                    return Err(AgentExtError::invalid_argument(format!(
                        "invalid 'kind' '{other}' for tool '{tool_name}': expected one of all, video, live, article"
                    )));
                }
            };
            let mut v = vec!["history".into(), valid_kind.into()];
            if let Some(n) = opt_u64("days") {
                v.extend(["--days".into(), n.to_string()]);
            }
            if let Some(s) = opt_str("keyword")? {
                push_opt_flag_value(&mut v, "--keyword", s);
            }
            if let Some(n) = opt_u64("max_items") {
                v.extend(["--max-items".into(), n.to_string()]);
            }
            v
        }
        "biliup_favorite_get" => {
            let action = opt_str("action")?.unwrap_or_else(|| "list".to_string());
            match action.as_str() {
                "list" => {
                    let mut v = vec!["favorite".into(), "list".into()];
                    if let Some(uid) = parse_u64_field(obj, "uid", tool_name)? {
                        v.extend(["--uid".into(), uid]);
                    }
                    v
                }
                "items" => {
                    let folder_id = req_u64_id("folder_id")?;
                    let mut v = vec!["favorite".into(), "items".into(), folder_id];
                    if let Some(s) = opt_str("keyword")? {
                        push_opt_flag_value(&mut v, "--keyword", s);
                    }
                    if let Some(n) = opt_u64("page") {
                        v.extend(["--page".into(), n.to_string()]);
                    }
                    if let Some(n) = opt_u64("page_size") {
                        v.extend(["--page-size".into(), n.to_string()]);
                    }
                    v
                }
                other => {
                    return Err(AgentExtError::invalid_argument(format!(
                        "invalid 'action' '{other}' for tool '{tool_name}': expected list or items"
                    )));
                }
            }
        }
        "biliup_favorite_manage" => {
            let action = req_str("action")?;
            match action.as_str() {
                "list" => {
                    let mut v = vec!["favorite".into(), "list".into()];
                    if let Some(uid) = parse_u64_field(obj, "uid", tool_name)? {
                        v.extend(["--uid".into(), uid]);
                    }
                    v
                }
                "items" => {
                    let folder_id = req_u64_id("folder_id")?;
                    let mut v = vec!["favorite".into(), "items".into(), folder_id];
                    if let Some(s) = opt_str("keyword")? {
                        push_opt_flag_value(&mut v, "--keyword", s);
                    }
                    if let Some(n) = opt_u64("page") {
                        v.extend(["--page".into(), n.to_string()]);
                    }
                    if let Some(n) = opt_u64("page_size") {
                        v.extend(["--page-size".into(), n.to_string()]);
                    }
                    v
                }
                "create" => {
                    let title = req_str("title")?;
                    let mut v = vec!["favorite".into(), "create".into()];
                    if let Some(intro) = opt_str("intro")? {
                        push_opt_flag_value(&mut v, "--intro", intro);
                    }
                    if opt_bool("private") {
                        v.push("--private".into());
                    }
                    v.push("--".into());
                    v.push(title);
                    v
                }
                "edit" => {
                    let folder_id = req_u64_id("folder_id")?;
                    let title = req_str("title")?;
                    let mut v = vec!["favorite".into(), "edit".into()];
                    if let Some(intro) = opt_str("intro")? {
                        push_opt_flag_value(&mut v, "--intro", intro);
                    }
                    if opt_bool("private") {
                        v.push("--private".into());
                    }
                    v.push("--".into());
                    v.push(folder_id);
                    v.push(title);
                    v
                }
                "delete" => vec!["favorite".into(), "delete".into(), req_u64_id("folder_id")?],
                "add" => vec![
                    "favorite".into(),
                    "add".into(),
                    req_u64_id("folder_id")?,
                    req_safe_str("vid")?,
                ],
                "remove" => vec![
                    "favorite".into(),
                    "remove".into(),
                    req_u64_id("folder_id")?,
                    req_safe_str("vid")?,
                ],
                "move" => vec![
                    "favorite".into(),
                    "move".into(),
                    req_u64_id("folder_id")?,
                    req_u64_id("target_folder_id")?,
                    req_safe_str("vid")?,
                ],
                "clean" => vec!["favorite".into(), "clean".into(), req_u64_id("folder_id")?],
                other => {
                    return Err(AgentExtError::invalid_argument(format!(
                        "invalid 'action' '{other}' for tool '{tool_name}': expected one of list, items, create, edit, delete, add, remove, move, clean"
                    )));
                }
            }
        }
        "biliup_comment_list" => {
            let mut v = vec!["comment".into(), "list".into(), req_safe_str("vid")?];
            if let Some(s) = opt_str("sort")? {
                let valid = match s.as_str() {
                    "hot" => "hot",
                    "time" => "time",
                    other => {
                        return Err(AgentExtError::invalid_argument(format!(
                            "invalid 'sort' '{other}' for tool '{tool_name}': expected hot or time"
                        )));
                    }
                };
                v.extend(["--sort".into(), valid.into()]);
            }
            if let Some(n) = opt_u64("page") {
                v.extend(["--page".into(), n.to_string()]);
            }
            if let Some(n) = opt_u64("page_size") {
                v.extend(["--page-size".into(), n.to_string()]);
            }
            v
        }
        "biliup_comment_reply" => {
            let vid = req_safe_str("vid")?;
            let rpid = opt_u64("rpid").ok_or_else(|| {
                AgentExtError::invalid_argument("biliup_comment_reply requires integer 'rpid'")
            })?;
            let message = req_str("message")?;
            vec![
                "comment".into(),
                "reply".into(),
                "--".into(),
                vid,
                rpid.to_string(),
                message,
            ]
        }
        "biliup_danmaku_export" => {
            let mut v = vec!["danmaku".into(), "export".into(), req_safe_str("vid")?];
            let fmt = opt_str("format")?.unwrap_or_else(|| "json".to_string());
            let valid_fmt = match fmt.as_str() {
                "json" => "json",
                "xml" => "xml",
                "ass" => "ass",
                other => {
                    return Err(AgentExtError::invalid_argument(format!(
                        "invalid 'format' '{other}' for tool '{tool_name}': expected json, xml, or ass"
                    )));
                }
            };
            v.extend(["--format".into(), valid_fmt.into()]);
            if let Some(n) = opt_u64("page") {
                v.extend(["--page".into(), n.to_string()]);
            }
            if let Some(s) = opt_safe_str("output")? {
                v.extend(["--output".into(), s]);
            }
            v
        }
        "biliup_danmaku_density" => {
            let vid = opt_safe_str("vid")?;
            let xml = opt_safe_str("local_xml")?;
            if vid.is_none() && xml.is_none() {
                return Err(AgentExtError::invalid_argument(
                    "biliup_danmaku_density requires either 'vid' or 'local_xml'",
                ));
            }
            let mut v = vec!["danmaku".into(), "density".into()];
            if let Some(vid) = vid {
                v.push(vid);
            }
            if let Some(xml) = xml {
                v.extend(["--local-xml".into(), xml]);
            }
            if let Some(n) = opt_u64("bucket_secs") {
                v.extend(["--bucket-secs".into(), n.to_string()]);
            }
            if let Some(n) = opt_u64("top") {
                v.extend(["--top".into(), n.to_string()]);
            }
            v
        }
        "biliup_dynamic_list" => match parse_u64_field(obj, "uid", tool_name)? {
            Some(uid) => vec!["dynamic".into(), "list".into(), uid],
            None => {
                let mut v = vec!["dynamic".into(), "feed".into()];
                if let Some(t) = opt_str("type")? {
                    let valid = match t.as_str() {
                        "all" => "all",
                        "video" => "video",
                        "article" => "article",
                        "draw" => "draw",
                        other => {
                            return Err(AgentExtError::invalid_argument(format!(
                                "invalid 'type' '{other}' for tool '{tool_name}': expected all, video, article, or draw"
                            )));
                        }
                    };
                    v.extend(["--type".into(), valid.into()]);
                }
                v
            }
        },
        "biliup_analytics_overview" => {
            let mut v = vec!["analytics".into(), "overview".into()];
            if let Some(n) = opt_u64("days") {
                v.extend(["--days".into(), n.to_string()]);
            }
            v
        }
        "biliup_live_following" => {
            let mut v = vec!["live".into(), "following".into()];
            if opt_bool("online") {
                v.push("--online".into());
            }
            v
        }
        "biliup_record_get" => {
            let action = opt_str("action")?.unwrap_or_else(|| "list".to_string());
            match action.as_str() {
                "list" => vec!["record".into(), "list".into()],
                "get" => vec!["record".into(), "get".into(), req_safe_str("id")?],
                "history" => {
                    let mut v = vec!["record".into(), "history".into()];
                    if let Some(s) = opt_str("id")? {
                        push_opt_flag_value(&mut v, "--streamer", s);
                    }
                    if let Some(n) = opt_u64("limit") {
                        v.extend(["--limit".into(), n.to_string()]);
                    }
                    v
                }
                "files" => {
                    let mut v = vec!["record".into(), "files".into()];
                    if let Some(d) = opt_safe_str("dir")? {
                        v.extend(["--dir".into(), d]);
                    }
                    if let Some(n) = opt_u64("limit") {
                        v.extend(["--limit".into(), n.to_string()]);
                    }
                    v
                }
                other => {
                    return Err(AgentExtError::invalid_argument(format!(
                        "invalid 'action' '{other}' for tool '{tool_name}': expected one of list, get, history, files"
                    )));
                }
            }
        }
        "biliup_record_manage" => {
            let action = req_str("action")?;
            match action.as_str() {
                "list" => vec!["record".into(), "list".into()],
                "get" => vec!["record".into(), "get".into(), req_safe_str("id")?],
                "add" => {
                    let url = req_safe_str("url")?;
                    let remark = req_str("remark")?;
                    let mut v = vec!["record".into(), "add".into(), url];
                    push_opt_flag_value(&mut v, "--remark", remark);
                    if let Some(s) = opt_safe_str("template")? {
                        v.extend(["--template".into(), s]);
                    }
                    v
                }
                "update" => {
                    let id = req_safe_str("id")?;
                    let mut v = vec!["record".into(), "update".into(), id];
                    if let Some(url) = opt_safe_str("url")? {
                        v.extend(["--url".into(), url]);
                    }
                    if let Some(remark) = opt_str("remark")? {
                        push_opt_flag_value(&mut v, "--remark", remark);
                    }
                    if let Some(s) = opt_safe_str("template")? {
                        v.extend(["--template".into(), s]);
                    }
                    v
                }
                "remove" => vec!["record".into(), "remove".into(), req_safe_str("id")?],
                "pause" => vec!["record".into(), "pause".into(), req_safe_str("id")?],
                "resume" => vec!["record".into(), "resume".into(), req_safe_str("id")?],
                "history" => {
                    let mut v = vec!["record".into(), "history".into()];
                    if let Some(s) = opt_str("id")? {
                        push_opt_flag_value(&mut v, "--streamer", s);
                    }
                    if let Some(n) = opt_u64("limit") {
                        v.extend(["--limit".into(), n.to_string()]);
                    }
                    v
                }
                "files" => {
                    let mut v = vec!["record".into(), "files".into()];
                    if let Some(d) = opt_safe_str("dir")? {
                        v.extend(["--dir".into(), d]);
                    }
                    if let Some(n) = opt_u64("limit") {
                        v.extend(["--limit".into(), n.to_string()]);
                    }
                    v
                }
                "cleanup" => {
                    let mut v = vec!["record".into(), "cleanup".into()];
                    if let Some(d) = opt_safe_str("dir")? {
                        v.extend(["--dir".into(), d]);
                    }
                    if let Some(s) = opt_safe_str("older_than")? {
                        v.extend(["--older-than".into(), s]);
                    }
                    v
                }
                other => {
                    return Err(AgentExtError::invalid_argument(format!(
                        "invalid 'action' '{other}' for tool '{tool_name}': expected one of list, get, add, update, remove, pause, resume, history, files, cleanup"
                    )));
                }
            }
        }
        "biliup_download" => {
            let mut v = vec!["download".into(), req_safe_str("url")?];
            if let Some(s) = opt_safe_str("output")? {
                v.extend(["--output".into(), s]);
            }
            if let Some(s) = opt_safe_str("quality")? {
                v.extend(["--quality".into(), s]);
            }
            if let Some(n) = opt_u64("page") {
                v.extend(["--page".into(), n.to_string()]);
            }
            if opt_bool("audio_only") {
                v.push("--audio-only".into());
            }
            if opt_bool("all_pages") {
                v.push("--all-pages".into());
            }
            if opt_bool("vod") {
                v.push("--vod".into());
            }
            if opt_bool("live") {
                v.push("--live".into());
            }
            v
        }
        "biliup_media_info" => vec!["media".into(), "info".into(), req_safe_str("file")?],
        "biliup_media_highlights" => {
            let mut v = vec!["media".into(), "highlights".into(), req_safe_str("target")?];
            if let Some(s) = opt_safe_str("subtitle")? {
                v.extend(["--subtitle".into(), s]);
            }
            if let Some(n) = opt_u64("top") {
                v.extend(["--top".into(), n.to_string()]);
            }
            v
        }
        "biliup_task_get" => {
            let action = opt_str("action")?.unwrap_or_else(|| "list".to_string());
            match action.as_str() {
                "list" => {
                    let mut v = vec!["task".into(), "list".into()];
                    if let Some(k) = opt_str("kind")? {
                        v.extend(["--kind".into(), validate_task_kind(&k, tool_name)?.into()]);
                    }
                    if let Some(s) = opt_safe_str("status")? {
                        v.extend(["--status".into(), s]);
                    }
                    if let Some(n) = opt_u64("limit") {
                        v.extend(["--limit".into(), n.to_string()]);
                    }
                    v
                }
                "get" => {
                    let mut v = vec!["task".into(), "get".into(), req_safe_str("task_id")?];
                    if let Some(k) = opt_str("kind")? {
                        v.extend(["--kind".into(), validate_task_kind(&k, tool_name)?.into()]);
                    }
                    v
                }
                "logs" => {
                    let mut v = vec!["task".into(), "logs".into(), req_safe_str("task_id")?];
                    if let Some(k) = opt_str("kind")? {
                        v.extend(["--kind".into(), validate_task_kind(&k, tool_name)?.into()]);
                    }
                    if let Some(n) = opt_u64("lines") {
                        v.extend(["--lines".into(), n.to_string()]);
                    }
                    v
                }
                other => {
                    return Err(AgentExtError::invalid_argument(format!(
                        "invalid 'action' '{other}' for tool '{tool_name}': expected one of list, get, logs"
                    )));
                }
            }
        }
        "biliup_task_manage" => {
            let action = req_str("action")?;
            match action.as_str() {
                "list" => {
                    let mut v = vec!["task".into(), "list".into()];
                    if let Some(k) = opt_str("kind")? {
                        v.extend(["--kind".into(), validate_task_kind(&k, tool_name)?.into()]);
                    }
                    if let Some(s) = opt_safe_str("status")? {
                        v.extend(["--status".into(), s]);
                    }
                    if let Some(n) = opt_u64("limit") {
                        v.extend(["--limit".into(), n.to_string()]);
                    }
                    v
                }
                "get" => {
                    let mut v = vec!["task".into(), "get".into(), req_safe_str("task_id")?];
                    if let Some(k) = opt_str("kind")? {
                        v.extend(["--kind".into(), validate_task_kind(&k, tool_name)?.into()]);
                    }
                    v
                }
                "cancel" => {
                    let mut v = vec!["task".into(), "cancel".into(), req_safe_str("task_id")?];
                    if let Some(k) = opt_str("kind")? {
                        v.extend(["--kind".into(), validate_task_kind(&k, tool_name)?.into()]);
                    }
                    v
                }
                "retry" => {
                    let mut v = vec!["task".into(), "retry".into(), req_safe_str("task_id")?];
                    if let Some(k) = opt_str("kind")? {
                        v.extend(["--kind".into(), validate_task_kind(&k, tool_name)?.into()]);
                    }
                    v
                }
                "logs" => {
                    let mut v = vec!["task".into(), "logs".into(), req_safe_str("task_id")?];
                    if let Some(k) = opt_str("kind")? {
                        v.extend(["--kind".into(), validate_task_kind(&k, tool_name)?.into()]);
                    }
                    if let Some(n) = opt_u64("lines") {
                        v.extend(["--lines".into(), n.to_string()]);
                    }
                    v
                }
                other => {
                    return Err(AgentExtError::invalid_argument(format!(
                        "invalid 'action' '{other}' for tool '{tool_name}': expected one of list, get, cancel, retry, logs"
                    )));
                }
            }
        }
        "biliup_doctor" => vec!["doctor".into()],
        other => {
            return Err(AgentExtError::not_found(format!(
                "unknown CLI-backed MCP tool '{other}'"
            )));
        }
    };

    if opt_bool("dry_run") {
        ensure_cli_flag(&mut cli, "--dry-run");
    }
    if opt_bool("confirm") {
        ensure_cli_flag(&mut cli, "--yes");
    }
    Ok(cli)
}

// ---------------------------------------------------------------------------
// Async Background Task Registry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTaskStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpTaskSnapshot {
    pub task_id: String,
    pub tool: String,
    pub cli_args: Vec<String>,
    pub status: McpTaskStatus,
    pub progress: String,
    pub started_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
}

struct McpTaskEntry {
    snapshot: McpTaskSnapshot,
    cancel: CancellationToken,
    handle: Option<JoinHandle<()>>,
}

#[derive(Default)]
pub struct McpTaskRegistry {
    tasks: Mutex<BTreeMap<String, McpTaskEntry>>,
}

impl McpTaskRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub async fn start(
        self: &Arc<Self>,
        tool: String,
        cli_args: Vec<String>,
        executor: Arc<dyn McpCommandExecutor>,
    ) -> McpTaskSnapshot {
        let task_id = generate_id("mcptask");
        let cancel = CancellationToken::new();
        let snapshot = McpTaskSnapshot {
            task_id: task_id.clone(),
            tool: tool.clone(),
            cli_args: cli_args.clone(),
            status: McpTaskStatus::Running,
            progress: "running".to_string(),
            started_at: now_rfc3339(),
            finished_at: None,
            result: None,
            error: None,
        };

        let reg = Arc::clone(self);
        let id_clone = task_id.clone();
        let token_clone = cancel.clone();
        let handle = tokio::spawn(async move {
            let outcome = tokio::select! {
                _ = token_clone.cancelled() => None,
                res = executor.run_cli_json(cli_args) => Some(res),
            };
            let mut guard = reg.tasks.lock().await;
            if let Some(entry) = guard.get_mut(&id_clone) {
                if entry.snapshot.status == McpTaskStatus::Cancelled {
                    return;
                }
                entry.snapshot.finished_at = Some(now_rfc3339());
                match outcome {
                    None => {
                        entry.snapshot.status = McpTaskStatus::Cancelled;
                        entry.snapshot.progress = "cancelled".into();
                    }
                    Some(Ok(val)) => {
                        entry.snapshot.status = McpTaskStatus::Completed;
                        entry.snapshot.progress = "100%".into();
                        entry.snapshot.result = Some(redact_json(&val));
                    }
                    Some(Err(err)) => {
                        entry.snapshot.status = McpTaskStatus::Failed;
                        entry.snapshot.progress = "failed".into();
                        entry.snapshot.error = Some(redact_json(&err));
                    }
                }
            }
        });

        let mut guard = self.tasks.lock().await;
        guard.insert(
            task_id,
            McpTaskEntry {
                snapshot: snapshot.clone(),
                cancel,
                handle: Some(handle),
            },
        );
        snapshot
    }

    pub async fn status(&self, task_id: Option<&str>) -> ExtResult<Value> {
        let guard = self.tasks.lock().await;
        if let Some(id) = task_id {
            let entry = guard
                .get(id)
                .ok_or_else(|| AgentExtError::not_found(format!("MCP task '{id}' not found")))?;
            Ok(serde_json::to_value(&entry.snapshot).unwrap_or(Value::Null))
        } else {
            let list: Vec<&McpTaskSnapshot> = guard.values().map(|e| &e.snapshot).collect();
            Ok(json!({ "tasks": list, "total": list.len() }))
        }
    }

    pub async fn cancel(&self, task_id: &str) -> ExtResult<McpTaskSnapshot> {
        let mut guard = self.tasks.lock().await;
        let entry = guard
            .get_mut(task_id)
            .ok_or_else(|| AgentExtError::not_found(format!("MCP task '{task_id}' not found")))?;
        if entry.snapshot.status == McpTaskStatus::Running {
            entry.cancel.cancel();
            if let Some(handle) = entry.handle.take() {
                handle.abort();
            }
            entry.snapshot.status = McpTaskStatus::Cancelled;
            entry.snapshot.progress = "cancelled".into();
            entry.snapshot.finished_at = Some(now_rfc3339());
        }
        Ok(entry.snapshot.clone())
    }
}

// ---------------------------------------------------------------------------
// MCP Server Core
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

pub struct McpServer {
    policy: McpPolicy,
    ctx: ExtRuntimeContext,
    executor: Arc<dyn McpCommandExecutor>,
    catalog: Vec<McpToolSpec>,
    tasks: Arc<McpTaskRegistry>,
    in_flight: Mutex<HashMap<String, CancellationToken>>,
    initialized: Mutex<bool>,
}

impl McpServer {
    pub fn new(
        policy: McpPolicy,
        ctx: ExtRuntimeContext,
        executor: Arc<dyn McpCommandExecutor>,
    ) -> Arc<Self> {
        Arc::new(Self {
            policy,
            ctx,
            executor,
            catalog: standard_tool_catalog(),
            tasks: McpTaskRegistry::new(),
            in_flight: Mutex::new(HashMap::new()),
            initialized: Mutex::new(false),
        })
    }

    pub fn visible_tools(&self) -> Vec<&McpToolSpec> {
        self.catalog
            .iter()
            .filter(|t| self.policy.is_tool_visible(t))
            .collect()
    }

    fn find_tool(&self, name: &str) -> Option<&McpToolSpec> {
        self.catalog.iter().find(|t| t.name == name)
    }

    /// Processes a single JSON-RPC 2.0 line and returns `Some(response)` for requests,
    /// or `None` for notifications.
    pub async fn handle_json_line(self: &Arc<Self>, line: &str) -> Option<Value> {
        let req: JsonRpcRequest = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(e) => {
                return Some(jsonrpc_error(
                    Value::Null,
                    ERR_PARSE,
                    format!("Parse error: {e}"),
                    None,
                ));
            }
        };

        if req.jsonrpc.as_deref() != Some("2.0") {
            return Some(jsonrpc_error(
                req.id.unwrap_or(Value::Null),
                ERR_INVALID_REQUEST,
                "Invalid Request: jsonrpc must be '2.0'",
                None,
            ));
        }

        // Notifications have no `id` and MUST NOT emit a response.
        let Some(id) = req.id else {
            self.handle_notification(&req.method, &req.params).await;
            return None;
        };

        let resp = match req.method.as_str() {
            "initialize" => self.handle_initialize(id, &req.params).await,
            "ping" => jsonrpc_ok(id, json!({})),
            "tools/list" => self.handle_tools_list(id),
            "tools/call" => self.handle_tools_call(id, &req.params).await,
            "resources/list" => self.handle_resources_list(id),
            "resources/read" => self.handle_resources_read(id, &req.params),
            "prompts/list" => self.handle_prompts_list(id),
            "prompts/get" => self.handle_prompts_get(id, &req.params),
            other => jsonrpc_error(
                id,
                ERR_METHOD_NOT_FOUND,
                format!("Method not found: {other}"),
                None,
            ),
        };
        Some(resp)
    }

    async fn handle_notification(&self, method: &str, params: &Value) {
        match method {
            "notifications/initialized" => {
                *self.initialized.lock().await = true;
            }
            "notifications/cancelled" => {
                if let Some(req_id) = params.get("requestId") {
                    let key = request_id_key(req_id);
                    if let Some(tok) = self.in_flight.lock().await.get(&key) {
                        tok.cancel();
                    }
                }
            }
            other => {
                tracing::debug!(method = other, "ignored unknown MCP notification");
            }
        }
    }

    async fn handle_initialize(&self, id: Value, params: &Value) -> Value {
        let client_proto = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(MCP_PROTOCOL_2025_03_26);
        let negotiated = if SUPPORTED_MCP_PROTOCOLS.contains(&client_proto) {
            client_proto
        } else {
            MCP_PROTOCOL_2025_03_26
        };
        jsonrpc_ok(
            id,
            json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false },
                    "prompts": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "biliup",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": format!(
                    "biliup MCP server (read_only={}, allow_write={}, domains={}). For mutating tools when allow_write=false, first preview without confirm and then re-call with confirm=true after explicit user approval.",
                    self.policy.read_only,
                    self.policy.allow_write,
                    if self.policy.allowed_domains.is_empty() {
                        "all".to_string()
                    } else {
                        self.policy.allowed_domains.iter().cloned().collect::<Vec<_>>().join(",")
                    }
                )
            }),
        )
    }

    fn handle_tools_list(&self, id: Value) -> Value {
        let tools: Vec<Value> = self.visible_tools().into_iter().map(McpToolSpec::to_mcp_json).collect();
        jsonrpc_ok(id, json!({ "tools": tools }))
    }

    /// Evaluates read-only, domain authorization, and two-phase confirmation for a tool call.
    /// Returns `Ok(None)` when authorized to execute, `Ok(Some(preview))` when two-phase confirmation
    /// is needed, or `Err(jsonrpc_error_value)` when blocked by policy.
    fn check_tool_policy(
        &self,
        id: &Value,
        spec: &McpToolSpec,
        arguments: &Value,
        cli_args_preview: Option<&[String]>,
    ) -> Result<Option<Value>, Value> {
        if !self.policy.is_domain_allowed(spec.domain) {
            return Err(jsonrpc_error(
                id.clone(),
                ERR_PERMISSION,
                format!(
                    "Tool '{}' in domain '{}' is not authorized by --domains",
                    spec.name, spec.domain
                ),
                Some(json!({
                    "code": error_codes::PERMISSION_DENIED,
                    "tool": spec.name,
                    "domain": spec.domain,
                })),
            ));
        }

        // Special guard for danmaku_export writing a file while --read-only is active.
        let effective_mutating = is_tool_call_mutating(spec, arguments);
        let effective_destructive = is_tool_call_destructive(spec, arguments);
        let writes_file_output = spec.name == "biliup_danmaku_export"
            && arguments
                .get("output")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());

        if self.policy.read_only && (effective_mutating || writes_file_output) {
            return Err(jsonrpc_error(
                id.clone(),
                ERR_PERMISSION,
                format!(
                    "Tool '{}' is blocked because MCP server is running in --read-only mode",
                    spec.name
                ),
                Some(json!({
                    "code": error_codes::READ_ONLY_MODE,
                    "tool": spec.name,
                })),
            ));
        }

        // Two-phase safety confirmation when --allow-write is OFF.
        let dry_run = arguments
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let confirmed = arguments
            .get("confirm")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if effective_mutating && !self.policy.allow_write && !dry_run && !confirmed {
            let preview = json!({
                "status": "confirmation_required",
                "code": error_codes::CONFIRMATION_REQUIRED,
                "requires_confirmation": true,
                "tool": spec.name,
                "domain": spec.domain,
                "destructive": effective_destructive,
                "cli_args": cli_args_preview,
                "arguments": redact_json(arguments),
                "message": format!(
                    "Mutating tool '{}' requires explicit human confirmation because --allow-write is disabled.",
                    spec.name
                ),
                "hint": "Review the preview with the user, then re-invoke this tool with \"confirm\": true."
            });
            return Ok(Some(preview));
        }

        Ok(None)
    }

    async fn handle_tools_call(self: &Arc<Self>, id: Value, params: &Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return jsonrpc_error(id, ERR_INVALID_PARAMS, "tools/call requires string 'name'", None);
        };
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let Some(spec) = self.find_tool(name) else {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                format!("Unknown tool: {name}"),
                Some(json!({ "code": error_codes::NOT_FOUND, "tool": name })),
            );
        };

        // Handle built-in async background task tools.
        match name {
            "mcp_task_start" => return self.handle_mcp_task_start(id, spec, &arguments).await,
            "mcp_task_status" => return self.handle_mcp_task_status(id, spec, &arguments).await,
            "mcp_task_cancel" => return self.handle_mcp_task_cancel(id, spec, &arguments).await,
            _ => {}
        }

        // First enforce domain/read-only policy before mapping args.
        let effective_mutating = is_tool_call_mutating(spec, &arguments);
        if !self.policy.is_domain_allowed(spec.domain)
            || (self.policy.read_only && effective_mutating)
        {
            if let Err(err_resp) = self.check_tool_policy(&id, spec, &arguments, None) {
                return err_resp;
            }
        }

        let mut cli_args = match map_tool_to_cli_args(name, &arguments) {
            Ok(v) => v,
            Err(e) => {
                return jsonrpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    e.message,
                    Some(json!({ "code": e.code, "hint": e.hint })),
                );
            }
        };

        match self.check_tool_policy(&id, spec, &arguments, Some(&cli_args)) {
            Err(err_resp) => return err_resp,
            Ok(Some(preview)) => return mcp_tool_result(id, preview, false),
            Ok(None) => {}
        }

        // When `--allow-write` authorizes a mutating call (not dry-run), pass `--yes`
        // so downstream non-interactive write gates do not fail with CONFIRMATION_REQUIRED.
        let dry_run = arguments
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if effective_mutating && self.policy.allow_write && !dry_run {
            ensure_cli_flag(&mut cli_args, "--yes");
        }

        // Register CancellationToken for notifications/cancelled.
        let req_key = request_id_key(&id);
        let cancel = CancellationToken::new();
        self.in_flight
            .lock()
            .await
            .insert(req_key.clone(), cancel.clone());

        let outcome = tokio::select! {
            _ = cancel.cancelled() => None,
            res = self.executor.run_cli_json(cli_args) => Some(res),
        };
        self.in_flight.lock().await.remove(&req_key);

        match outcome {
            None => jsonrpc_error(
                id,
                ERR_CANCELLED,
                "Request cancelled by client notification",
                Some(json!({ "code": "CANCELLED" })),
            ),
            Some(Ok(val)) => mcp_tool_result(id, redact_json(&val), false),
            Some(Err(err_val)) => mcp_tool_result(id, redact_json(&err_val), true),
        }
    }

    async fn handle_mcp_task_start(
        self: &Arc<Self>,
        id: Value,
        start_spec: &McpToolSpec,
        arguments: &Value,
    ) -> Value {
        if !self.policy.is_domain_allowed(start_spec.domain) {
            return jsonrpc_error(
                id,
                ERR_PERMISSION,
                "Tool 'mcp_task_start' is not authorized by --domains",
                Some(json!({ "code": error_codes::PERMISSION_DENIED })),
            );
        }
        if self.policy.read_only {
            return jsonrpc_error(
                id,
                ERR_PERMISSION,
                "Tool 'mcp_task_start' is blocked in --read-only mode",
                Some(json!({ "code": error_codes::READ_ONLY_MODE })),
            );
        }

        let Some(target_name) = arguments.get("tool").and_then(Value::as_str) else {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "mcp_task_start requires string 'tool'",
                None,
            );
        };
        if target_name.starts_with("mcp_task_") {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "mcp_task_start cannot wrap another mcp_task_* tool",
                None,
            );
        }
        let Some(target_spec) = self.find_tool(target_name) else {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                format!("Unknown target tool '{target_name}'"),
                None,
            );
        };

        let mut target_args = arguments
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        // Forward top-level `confirm: true` into target_args if present.
        if arguments.get("confirm").and_then(Value::as_bool) == Some(true)
            && let Some(obj) = target_args.as_object_mut()
        {
            obj.entry("confirm".to_string())
                .or_insert(Value::Bool(true));
        }

        let target_mutating = is_tool_call_mutating(target_spec, &target_args);
        if !self.policy.is_domain_allowed(target_spec.domain)
            || (self.policy.read_only && target_mutating)
        {
            if let Err(err_resp) = self.check_tool_policy(&id, target_spec, &target_args, None) {
                return err_resp;
            }
        }

        let mut cli_args = match map_tool_to_cli_args(target_name, &target_args) {
            Ok(v) => v,
            Err(e) => {
                return jsonrpc_error(id, ERR_INVALID_PARAMS, e.message, None);
            }
        };

        // Enforce target tool's read-only / domain / two-phase confirm policy strictly!
        match self.check_tool_policy(&id, target_spec, &target_args, Some(&cli_args)) {
            Err(err_resp) => return err_resp,
            Ok(Some(preview)) => return mcp_tool_result(id, preview, false),
            Ok(None) => {}
        }

        let dry_run = target_args
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if target_mutating && self.policy.allow_write && !dry_run {
            ensure_cli_flag(&mut cli_args, "--yes");
        }

        let snap = self
            .tasks
            .start(
                target_name.to_string(),
                cli_args,
                Arc::clone(&self.executor),
            )
            .await;
        mcp_tool_result(id, serde_json::to_value(&snap).unwrap_or(Value::Null), false)
    }

    async fn handle_mcp_task_status(
        &self,
        id: Value,
        spec: &McpToolSpec,
        arguments: &Value,
    ) -> Value {
        if !self.policy.is_domain_allowed(spec.domain) {
            return jsonrpc_error(
                id,
                ERR_PERMISSION,
                "Tool 'mcp_task_status' is not authorized by --domains",
                Some(json!({ "code": error_codes::PERMISSION_DENIED })),
            );
        }
        let task_id = arguments.get("task_id").and_then(Value::as_str);
        match self.tasks.status(task_id).await {
            Ok(val) => mcp_tool_result(id, val, false),
            Err(e) => mcp_tool_result(id, serde_json::to_value(&e).unwrap_or(Value::Null), true),
        }
    }

    async fn handle_mcp_task_cancel(
        &self,
        id: Value,
        spec: &McpToolSpec,
        arguments: &Value,
    ) -> Value {
        if !self.policy.is_domain_allowed(spec.domain) || self.policy.read_only {
            if let Err(err_resp) = self.check_tool_policy(&id, spec, arguments, None) {
                return err_resp;
            }
        }
        let Some(task_id) = arguments.get("task_id").and_then(Value::as_str) else {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "mcp_task_cancel requires string 'task_id'",
                None,
            );
        };
        match self.check_tool_policy(&id, spec, arguments, None) {
            Err(err_resp) => return err_resp,
            Ok(Some(preview)) => return mcp_tool_result(id, preview, false),
            Ok(None) => {}
        }
        match self.tasks.cancel(task_id).await {
            Ok(snap) => mcp_tool_result(id, serde_json::to_value(&snap).unwrap_or(Value::Null), false),
            Err(e) => mcp_tool_result(id, serde_json::to_value(&e).unwrap_or(Value::Null), true),
        }
    }

    fn handle_resources_list(&self, id: Value) -> Value {
        let resources = json!([
            {
                "uri": "biliup://server/info",
                "name": "Biliup MCP Server Info",
                "description": "Server version, active security policy, and allowed domains",
                "mimeType": "application/json"
            },
            {
                "uri": "biliup://tools/catalog",
                "name": "Exposed MCP Tool Catalog",
                "description": "Filtered list of currently authorized tools",
                "mimeType": "application/json"
            },
            {
                "uri": "biliup://agent/profiles",
                "name": "Creator Agent Profiles",
                "description": "Per-account persona, tone, forbidden words, and tag preferences",
                "mimeType": "application/json"
            },
            {
                "uri": "biliup://agent/approvals",
                "name": "Pending Human Approvals",
                "description": "Unified approval queue items awaiting human review",
                "mimeType": "application/json"
            },
            {
                "uri": "biliup://plugins/installed",
                "name": "Installed Plugins",
                "description": "Installed biliup plugins, versions, and granted permissions",
                "mimeType": "application/json"
            },
            {
                "uri": "biliup://events/recent",
                "name": "Recent Local Bus Events",
                "description": "Latest structured events from local events.jsonl",
                "mimeType": "application/json"
            },
            {
                "uri": "biliup://workflows/list",
                "name": "Configured Workflows",
                "description": "Available YAML/TOML automation workflows",
                "mimeType": "application/json"
            }
        ]);
        jsonrpc_ok(id, json!({ "resources": resources }))
    }

    fn handle_resources_read(&self, id: Value, params: &Value) -> Value {
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return jsonrpc_error(id, ERR_INVALID_PARAMS, "resources/read requires string 'uri'", None);
        };
        let payload = match uri {
            "biliup://server/info" => json!({
                "name": "biliup",
                "version": env!("CARGO_PKG_VERSION"),
                "protocols": SUPPORTED_MCP_PROTOCOLS,
                "read_only": self.policy.read_only,
                "allow_write": self.policy.allow_write,
                "allowed_domains": self.policy.allowed_domains,
            }),
            "biliup://tools/catalog" => {
                let tools: Vec<Value> = self
                    .visible_tools()
                    .into_iter()
                    .map(|t| {
                        json!({
                            "name": t.name,
                            "domain": t.domain,
                            "mutating": t.mutating,
                            "description": t.description,
                        })
                    })
                    .collect();
                json!({ "tools": tools, "total": tools.len() })
            }
            "biliup://agent/profiles" => {
                let profiles = AgentProfileStore::new(&self.ctx.config_dir)
                    .list()
                    .unwrap_or_default();
                json!({ "profiles": profiles })
            }
            "biliup://agent/approvals" => {
                let items = ApprovalQueue::new(&self.ctx.config_dir)
                    .list(ApprovalStatusFilter::Pending, None)
                    .unwrap_or_default();
                json!({ "items": items })
            }
            "biliup://plugins/installed" => {
                let list = PluginManager::new(&self.ctx.config_dir)
                    .list_installed()
                    .unwrap_or_default();
                let items: Vec<Value> = list
                    .into_iter()
                    .map(|(m, st)| json!({ "manifest": m, "state": st }))
                    .collect();
                json!({ "plugins": items })
            }
            "biliup://events/recent" => {
                let mut events = EventBus::new(&self.ctx.config_dir)
                    .read_all()
                    .unwrap_or_default();
                if events.len() > 50 {
                    let start = events.len() - 50;
                    events = events.split_off(start);
                }
                json!({ "events": events })
            }
            "biliup://workflows/list" => {
                let wfs = WorkflowEngine::new(&self.ctx.config_dir)
                    .list_workflows()
                    .unwrap_or_default();
                let items: Vec<Value> = wfs
                    .into_iter()
                    .map(|(p, d)| {
                        json!({
                            "name": d.name,
                            "description": d.description,
                            "steps": d.steps.len(),
                            "path": p.display().to_string(),
                        })
                    })
                    .collect();
                json!({ "workflows": items })
            }
            _ => {
                return jsonrpc_error(
                    id,
                    ERR_RESOURCE_NOT_FOUND,
                    format!("Resource not found: {uri}"),
                    Some(json!({ "uri": uri })),
                );
            }
        };

        let text = serde_json::to_string_pretty(&redact_json(&payload)).unwrap_or_default();
        jsonrpc_ok(
            id,
            json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": text
                }]
            }),
        )
    }

    fn handle_prompts_list(&self, id: Value) -> Value {
        let prompts = json!([
            {
                "name": "biliup_video_summary",
                "description": "Summarize a Bilibili video using its metadata and extracted transcript.",
                "arguments": [
                    { "name": "vid", "description": "BV/av ID or video URL", "required": true },
                    { "name": "focus", "description": "Optional summary angle", "required": false }
                ]
            },
            {
                "name": "biliup_topic_planning",
                "description": "Brainstorm Bilibili video topics from trending lists and channel profile.",
                "arguments": [
                    { "name": "category", "description": "Bilibili category", "required": false },
                    { "name": "account", "description": "Creator account profile name", "required": false }
                ]
            },
            {
                "name": "biliup_comment_reply_drafts",
                "description": "Draft persona-consistent replies to unanswered viewer comments for human review.",
                "arguments": [
                    { "name": "vid", "description": "Video BV/av ID", "required": true },
                    { "name": "account", "description": "Creator account profile name", "required": false }
                ]
            },
            {
                "name": "biliup_publish_prep",
                "description": "Prepare Bilibili title, tags, description, and dry-run upload checklist.",
                "arguments": [
                    { "name": "video_path", "description": "Local video path", "required": true },
                    { "name": "account", "description": "Creator account profile name", "required": false }
                ]
            },
            {
                "name": "biliup_channel_weekly_report",
                "description": "Generate an actionable weekly creator analytics review.",
                "arguments": [
                    { "name": "days", "description": "Lookback window (7/30/90)", "required": false }
                ]
            }
        ]);
        jsonrpc_ok(id, json!({ "prompts": prompts }))
    }

    fn handle_prompts_get(&self, id: Value, params: &Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return jsonrpc_error(id, ERR_INVALID_PARAMS, "prompts/get requires string 'name'", None);
        };
        let args = params.get("arguments").and_then(Value::as_object);
        let arg = |k: &str, default: &str| -> String {
            args.and_then(|m| m.get(k))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(default)
                .to_string()
        };

        let (desc, text) = match name {
            "biliup_video_summary" => {
                let vid = arg("vid", "<BV_ID>");
                let focus = arg("focus", "key takeaways and chapter timeline");
                (
                    "Summarize a Bilibili video",
                    format!(
                        "Call `biliup_video_get` and `biliup_video_text` for '{vid}', then produce a structured Chinese/English summary focusing on: {focus}."
                    ),
                )
            }
            "biliup_topic_planning" => {
                let cat = arg("category", "technology");
                let acct = arg("account", "default");
                (
                    "Plan Bilibili video topics",
                    format!(
                        "Read resource `biliup://agent/profiles` (account '{acct}') and call `biliup_trending` for category '{cat}'. Propose 5 concrete video topics aligned with the creator profile."
                    ),
                )
            }
            "biliup_comment_reply_drafts" => {
                let vid = arg("vid", "<BV_ID>");
                let acct = arg("account", "default");
                (
                    "Draft viewer comment replies",
                    format!(
                        "Call `biliup_comment_list` on '{vid}' and read `biliup://agent/profiles` for account '{acct}'. Draft helpful replies and NEVER invoke `biliup_comment_reply` with confirm=true until the user approves each reply."
                    ),
                )
            }
            "biliup_publish_prep" => {
                let path = arg("video_path", "<VIDEO_PATH>");
                let acct = arg("account", "default");
                (
                    "Prepare video publication",
                    format!(
                        "Inspect '{path}' with `biliup_media_info`, align metadata with profile '{acct}', and preview `biliup_video_upload` with dry_run=true before requesting explicit human confirmation."
                    ),
                )
            }
            "biliup_channel_weekly_report" => {
                let days = arg("days", "7");
                (
                    "Creator weekly report",
                    format!(
                        "Call `biliup_analytics_overview` with days={days}, summarize growth/engagement metrics, highlight anomalies, and propose 3 next-week content experiments."
                    ),
                )
            }
            _ => {
                return jsonrpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    format!("Unknown prompt: {name}"),
                    None,
                );
            }
        };

        jsonrpc_ok(
            id,
            json!({
                "description": desc,
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": text
                    }
                }]
            }),
        )
    }

    /// Runs the stdio JSON-RPC 2.0 loop over arbitrary async reader/writer streams.
    ///
    /// - Spawns `tools/call` concurrently so `notifications/cancelled` can cancel in-flight calls.
    /// - Awaits all spawned requests before returning on EOF.
    /// - Writes strictly one JSON-RPC response per line to `writer`.
    pub async fn serve_io<R, W>(self: &Arc<Self>, reader: R, writer: W) -> ExtResult<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let writer = Arc::new(Mutex::new(writer));
        let mut lines = reader.lines();
        let mut handles: Vec<JoinHandle<()>> = Vec::new();

        while let Some(line) = lines
            .next_line()
            .await
            .map_err(|e| AgentExtError::internal(format!("MCP stdio read error: {e}")))?
        {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            // Detect `tools/call` so long-running executions run concurrently while the main loop
            // continues reading `notifications/cancelled` or `ping` frames!
            let is_tool_call = serde_json::from_str::<Value>(trimmed)
                .ok()
                .and_then(|v| v.get("method").and_then(Value::as_str).map(|m| m == "tools/call"))
                .unwrap_or(false);

            if is_tool_call {
                let srv = Arc::clone(self);
                let out = Arc::clone(&writer);
                let owned_line = trimmed.to_string();
                handles.push(tokio::spawn(async move {
                    if let Some(resp) = srv.handle_json_line(&owned_line).await {
                        let _ = write_jsonrpc_line(&out, &resp).await;
                    }
                }));
            } else if let Some(resp) = self.handle_json_line(trimmed).await {
                write_jsonrpc_line(&writer, &resp).await?;
            }
        }

        for h in handles {
            let _ = h.await;
        }
        Ok(())
    }
}

async fn write_jsonrpc_line<W: AsyncWrite + Unpin>(
    writer: &Arc<Mutex<W>>,
    payload: &Value,
) -> ExtResult<()> {
    let encoded = serde_json::to_string(payload)
        .map_err(|e| AgentExtError::internal(format!("failed to encode JSON-RPC response: {e}")))?;
    let mut guard = writer.lock().await;
    guard
        .write_all(encoded.as_bytes())
        .await
        .map_err(|e| AgentExtError::internal(format!("MCP stdio write error: {e}")))?;
    guard
        .write_all(b"\n")
        .await
        .map_err(|e| AgentExtError::internal(format!("MCP stdio write newline error: {e}")))?;
    guard
        .flush()
        .await
        .map_err(|e| AgentExtError::internal(format!("MCP stdio flush error: {e}")))?;
    Ok(())
}

fn request_id_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => format!("n:{n}"),
        other => other.to_string(),
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>, data: Option<Value>) -> Value {
    let mut err = json!({
        "code": code,
        "message": message.into(),
    });
    if let Some(d) = data {
        err["data"] = d;
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": err
    })
}

fn mcp_tool_result(id: Value, payload: Value, is_error: bool) -> Value {
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
    jsonrpc_ok(
        id,
        json!({
            "content": [{
                "type": "text",
                "text": text
            }],
            "structuredContent": payload,
            "isError": is_error
        }),
    )
}

// ---------------------------------------------------------------------------
// Command dispatcher
// ---------------------------------------------------------------------------

pub async fn run(args: McpArgs, ctx: &ExtRuntimeContext) -> ExtResult<CommandOutput> {
    let executor: Arc<dyn McpCommandExecutor> = Arc::new(SubprocessMcpExecutor {
        account: ctx.account.clone(),
        user_cookie: ctx.explicit_cookie.clone(),
    });
    run_with_executor(args, ctx, executor).await
}

pub async fn run_with_executor(
    args: McpArgs,
    ctx: &ExtRuntimeContext,
    executor: Arc<dyn McpCommandExecutor>,
) -> ExtResult<CommandOutput> {
    match args.action {
        McpSubcommand::Serve(serve_args) => {
            let policy = McpPolicy::from_args(&serve_args, ctx.read_only);
            let server = McpServer::new(policy, ctx.clone(), executor);
            let stdin = BufReader::new(tokio::io::stdin());
            let stdout = tokio::io::stdout();
            server.serve_io(stdin, stdout).await?;
            Ok((json!({ "stopped": true }), String::new()))
        }
        McpSubcommand::Tools(serve_args) => {
            let policy = McpPolicy::from_args(&serve_args, ctx.read_only);
            let server = McpServer::new(policy, ctx.clone(), executor);
            let tools: Vec<Value> = server
                .visible_tools()
                .into_iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "domain": t.domain,
                        "mutating": t.mutating,
                        "description": t.description,
                    })
                })
                .collect();
            let human = tools
                .iter()
                .map(|t| {
                    format!(
                        "- {:<26} [{}] ({}) {}",
                        t["name"].as_str().unwrap_or(""),
                        t["domain"].as_str().unwrap_or(""),
                        if t["mutating"].as_bool().unwrap_or(false) {
                            "write"
                        } else {
                            "read"
                        },
                        t["description"].as_str().unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            Ok((json!({ "tools": tools, "total": tools.len() }), human))
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct FakeCliExecutor {
        calls: Mutex<Vec<Vec<String>>>,
        delay_ms: u64,
        call_count: AtomicUsize,
    }

    impl FakeCliExecutor {
        fn new(delay_ms: u64) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                delay_ms,
                call_count: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait::async_trait]
    impl McpCommandExecutor for FakeCliExecutor {
        async fn run_cli_json(&self, args: Vec<String>) -> Result<Value, Value> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            self.calls.lock().await.push(args.clone());
            if self.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            }
            Ok(json!({ "received_args": args }))
        }
    }

    #[tokio::test]
    async fn mcp_stdio_handshake_ping_tools_resources_and_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        let exec = FakeCliExecutor::new(0);
        let policy = McpPolicy::from_args(&McpServeArgs::default(), false);
        let server = McpServer::new(policy, ctx, exec);

        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"resources/list"}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"resources/read","params":{"uri":"biliup://server/info"}}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"prompts/list"}"#,
            r#"{"jsonrpc":"2.0","id":7,"method":"prompts/get","params":{"name":"biliup_video_summary","arguments":{"vid":"BV1test"}}}"#,
        ]
        .join("\n")
            + "\n";

        let (client_read, server_write) = tokio::io::duplex(64 * 1024);
        let srv_handle = tokio::spawn({
            let server = Arc::clone(&server);
            async move {
                server
                    .serve_io(BufReader::new(Cursor::new(input.into_bytes())), server_write)
                    .await
                    .unwrap();
            }
        });
        srv_handle.await.unwrap();

        let mut reader = BufReader::new(client_read).lines();
        let mut responses = Vec::new();
        while let Some(line) = reader.next_line().await.unwrap() {
            responses.push(serde_json::from_str::<Value>(&line).unwrap());
        }

        // Notification produced NO response: 7 requests -> 7 responses.
        assert_eq!(responses.len(), 7);
        assert_eq!(responses[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(responses[0]["result"]["serverInfo"]["name"], "biliup");
        assert_eq!(responses[1]["id"], 2);
        assert_eq!(responses[1]["result"], json!({}));

        let tools = responses[2]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 28);
        assert!(tools.iter().any(|t| t["name"] == "biliup_search_video"));
        assert!(tools.iter().any(|t| t["name"] == "biliup_favorite_get"));
        assert!(tools.iter().any(|t| t["name"] == "biliup_record_get"));
        assert!(tools.iter().any(|t| t["name"] == "biliup_task_get"));
        assert!(tools.iter().any(|t| t["name"] == "mcp_task_start"));

        let resources = responses[3]["result"]["resources"].as_array().unwrap();
        assert!(resources.iter().any(|r| r["uri"] == "biliup://server/info"));
        let info_text = responses[4]["result"]["contents"][0]["text"]
            .as_str()
            .unwrap();
        assert!(info_text.contains("\"biliup\""));

        let prompts = responses[5]["result"]["prompts"].as_array().unwrap();
        assert!(prompts.len() >= 5);
        assert!(
            responses[6]["result"]["messages"][0]["content"]["text"]
                .as_str()
                .unwrap()
                .contains("BV1test")
        );
    }

    #[tokio::test]
    async fn mcp_read_only_mode_hides_and_blocks_all_write_tools() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        let exec = FakeCliExecutor::new(0);
        let policy = McpPolicy::new(true, true, vec![]); // read_only MUST take precedence!
        let server = McpServer::new(policy, ctx, exec.clone());

        let list_resp = server
            .handle_json_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .await
            .unwrap();
        let tools = list_resp["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().all(|t| t["annotations"]["readOnlyHint"] == true));
        assert!(tools.iter().any(|t| t["name"] == "biliup_favorite_get"));
        assert!(tools.iter().any(|t| t["name"] == "biliup_record_get"));
        assert!(tools.iter().any(|t| t["name"] == "biliup_task_get"));
        assert!(!tools.iter().any(|t| t["name"] == "biliup_video_upload"));
        assert!(!tools.iter().any(|t| t["name"] == "biliup_comment_reply"));

        // Direct call to mutating tool MUST be rejected with READ_ONLY_MODE and 0 executor calls.
        let call_resp = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"biliup_comment_reply","arguments":{"vid":"BV1xx","rpid":1,"message":"hi","confirm":true}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(call_resp["error"]["data"]["code"], "READ_ONLY_MODE");
        assert_eq!(exec.call_count.load(Ordering::SeqCst), 0);

        // Read-only tool works normally.
        let ok_resp = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"biliup_search_video","arguments":{"keyword":"rust"}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(ok_resp["result"]["isError"], false);
        assert_eq!(
            ok_resp["result"]["structuredContent"]["received_args"],
            json!(["search", "video", "--", "rust"])
        );
    }

    #[tokio::test]
    async fn mcp_domains_filter_restricts_listing_and_execution() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        let exec = FakeCliExecutor::new(0);
        let policy = McpPolicy::new(false, false, vec!["search".into(), "analytics".into()]);
        let server = McpServer::new(policy, ctx, exec.clone());

        let list_resp = server
            .handle_json_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .await
            .unwrap();
        let names: Vec<&str> = list_resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "biliup_search_video",
                "biliup_trending",
                "biliup_analytics_overview"
            ]
        );

        // Calling tool outside authorized domains must fail with PERMISSION_DENIED.
        let denied = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"biliup_video_get","arguments":{"target":"BV1xx"}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(denied["error"]["data"]["code"], "PERMISSION_DENIED");
        assert_eq!(exec.call_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn mcp_two_phase_write_confirmation_requires_confirm_true_without_allow_write() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        let exec = FakeCliExecutor::new(0);
        let policy = McpPolicy::new(false, false, vec![]);
        let server = McpServer::new(policy, ctx, exec.clone());

        // Phase 1: without confirm=true -> returns confirmation preview, DOES NOT execute!
        let preview = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"biliup_comment_reply","arguments":{"vid":"BV1xx","rpid":99,"message":"thanks"}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(
            preview["result"]["structuredContent"]["code"],
            "CONFIRMATION_REQUIRED"
        );
        assert_eq!(
            preview["result"]["structuredContent"]["requires_confirmation"],
            true
        );
        assert_eq!(exec.call_count.load(Ordering::SeqCst), 0);

        // Phase 2: with confirm=true -> executes and passes --yes!
        let executed = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"biliup_comment_reply","arguments":{"vid":"BV1xx","rpid":99,"message":"thanks","confirm":true}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(executed["result"]["isError"], false);
        assert_eq!(exec.call_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            executed["result"]["structuredContent"]["received_args"],
            json!(["comment", "reply", "--yes", "--", "BV1xx", "99", "thanks"])
        );
    }

    #[tokio::test]
    async fn mcp_async_background_task_start_status_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        // Slow executor so task stays running while we cancel it.
        let exec = FakeCliExecutor::new(5000);
        let policy = McpPolicy::new(false, true, vec![]);
        let server = McpServer::new(policy, ctx, exec);

        let start = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"mcp_task_start","arguments":{"tool":"biliup_download","arguments":{"url":"https://www.bilibili.com/video/BV1test"}}}}"#,
            )
            .await
            .unwrap();
        let task_id = start["result"]["structuredContent"]["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(start["result"]["structuredContent"]["status"], "running");

        let status = server
            .handle_json_line(&format!(
                r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"mcp_task_status","arguments":{{"task_id":"{task_id}"}}}}}}"#
            ))
            .await
            .unwrap();
        assert_eq!(status["result"]["structuredContent"]["status"], "running");

        let cancelled = server
            .handle_json_line(&format!(
                r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"mcp_task_cancel","arguments":{{"task_id":"{task_id}"}}}}}}"#
            ))
            .await
            .unwrap();
        assert_eq!(
            cancelled["result"]["structuredContent"]["status"],
            "cancelled"
        );
    }

    #[tokio::test]
    async fn mcp_notifications_cancelled_aborts_in_flight_tool_call() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        let exec = FakeCliExecutor::new(5000);
        let policy = McpPolicy::from_args(&McpServeArgs::default(), false);
        let server = McpServer::new(policy, ctx, exec);

        let (mut client_write, server_read) = tokio::io::duplex(16 * 1024);
        let (client_read, server_write) = tokio::io::duplex(16 * 1024);

        let srv_task = tokio::spawn({
            let server = Arc::clone(&server);
            async move {
                server
                    .serve_io(BufReader::new(server_read), server_write)
                    .await
                    .unwrap();
            }
        });

        client_write
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":\"req-42\",\"method\":\"tools/call\",\"params\":{\"name\":\"biliup_doctor\",\"arguments\":{}}}\n",
            )
            .await
            .unwrap();
        // Give the spawned handler a brief moment to register its CancellationToken.
        tokio::time::sleep(Duration::from_millis(50)).await;
        client_write
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":\"req-42\",\"reason\":\"user aborted\"}}\n",
            )
            .await
            .unwrap();
        drop(client_write);

        tokio::time::timeout(Duration::from_secs(2), srv_task)
            .await
            .expect("cancelled call must finish quickly without waiting 5s")
            .unwrap();

        let mut lines = BufReader::new(client_read).lines();
        let line = lines.next_line().await.unwrap().expect("cancelled response");
        let resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], "req-42");
        assert_eq!(resp["error"]["code"], ERR_CANCELLED);
    }

    #[tokio::test]
    async fn mcp_protocol_2025_03_26_and_error_handling() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        let exec = FakeCliExecutor::new(0);
        let server = McpServer::new(McpPolicy::new(false, false, vec![]), ctx, exec);

        let init = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
            )
            .await
            .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

        let parse_err = server.handle_json_line("{not-json").await.unwrap();
        assert_eq!(parse_err["error"]["code"], ERR_PARSE);

        let bad_ver = server
            .handle_json_line(r#"{"jsonrpc":"1.0","id":2,"method":"ping"}"#)
            .await
            .unwrap();
        assert_eq!(bad_ver["error"]["code"], ERR_INVALID_REQUEST);

        let unknown = server
            .handle_json_line(r#"{"jsonrpc":"2.0","id":3,"method":"does/not/exist"}"#)
            .await
            .unwrap();
        assert_eq!(unknown["error"]["code"], ERR_METHOD_NOT_FOUND);

        let missing_res = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"biliup://nope"}}"#,
            )
            .await
            .unwrap();
        assert_eq!(missing_res["error"]["code"], ERR_RESOURCE_NOT_FOUND);
    }

    #[tokio::test]
    async fn mcp_task_start_cannot_bypass_two_phase_confirmation_or_domains() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        let exec = FakeCliExecutor::new(0);
        // allow_write = false, domains = [task, video]
        let policy = McpPolicy::new(false, false, vec!["task".into(), "video".into()]);
        let server = McpServer::new(policy, ctx, exec.clone());

        // 1. Mutating target tool without confirm=true -> returns CONFIRMATION_REQUIRED preview!
        let preview = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"mcp_task_start","arguments":{"tool":"biliup_video_upload","arguments":{"files":["a.mp4"],"title":"demo"}}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(
            preview["result"]["structuredContent"]["code"],
            "CONFIRMATION_REQUIRED"
        );
        assert_eq!(exec.call_count.load(Ordering::SeqCst), 0);

        // 2. Unauthorized target domain (`download`) via mcp_task_start -> PERMISSION_DENIED!
        let denied = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"mcp_task_start","arguments":{"tool":"biliup_download","arguments":{"url":"https://example.com/v"},"confirm":true}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(denied["error"]["data"]["code"], "PERMISSION_DENIED");
        assert_eq!(exec.call_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn mcp_danmaku_export_blocks_disk_output_in_read_only_mode() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        let exec = FakeCliExecutor::new(0);
        let server = McpServer::new(McpPolicy::new(true, false, vec![]), ctx, exec.clone());

        // Inline export without --output is allowed in read-only mode.
        let inline_ok = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"biliup_danmaku_export","arguments":{"vid":"BV1xx","format":"json"}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(inline_ok["result"]["isError"], false);

        // File export with --output is blocked in read-only mode.
        let file_blocked = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"biliup_danmaku_export","arguments":{"vid":"BV1xx","format":"ass","output":"out.ass"}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(file_blocked["error"]["data"]["code"], "READ_ONLY_MODE");
    }

    #[test]
    fn mcp_all_standard_cli_tool_mappings_work() {
        assert_eq!(
            map_tool_to_cli_args("biliup_trending", &json!({"kind": "rank", "category": "technology"})).unwrap(),
            vec!["trending", "rank", "--category", "technology"]
        );
        assert_eq!(
            map_tool_to_cli_args("biliup_video_text", &json!({"target": "BV1xx", "page": 2, "timestamps": true})).unwrap(),
            vec!["video", "text", "BV1xx", "--page", "2", "--timestamps"]
        );
        assert_eq!(
            map_tool_to_cli_args("biliup_user_info", &json!({})).unwrap(),
            vec!["user", "me"]
        );
        assert_eq!(
            map_tool_to_cli_args("biliup_user_info", &json!({"uid": "12345"})).unwrap(),
            vec!["user", "get", "12345"]
        );
        assert_eq!(
            map_tool_to_cli_args("biliup_media_highlights", &json!({"target": "clip.xml", "top": 5})).unwrap(),
            vec!["media", "highlights", "clip.xml", "--top", "5"]
        );
        assert_eq!(
            map_tool_to_cli_args("biliup_live_following", &json!({"online": true})).unwrap(),
            vec!["live", "following", "--online"]
        );
        assert_eq!(
            map_tool_to_cli_args("biliup_record_manage", &json!({"action": "add", "url": "https://live.bilibili.com/1", "remark": "r1"})).unwrap(),
            vec!["record", "add", "https://live.bilibili.com/1", "--remark", "r1"]
        );
        assert_eq!(
            map_tool_to_cli_args("biliup_task_manage", &json!({"action": "cancel", "task_id": "t1", "confirm": true})).unwrap(),
            vec!["task", "cancel", "t1", "--yes"]
        );
        // Fixed mappings for record update/history, favorite list, and trending filtering
        assert_eq!(
            map_tool_to_cli_args("biliup_record_manage", &json!({"action": "update", "id": "42", "url": "https://live.bilibili.com/2", "remark": "new"})).unwrap(),
            vec!["record", "update", "42", "--url", "https://live.bilibili.com/2", "--remark", "new"]
        );
        assert_eq!(
            map_tool_to_cli_args("biliup_record_manage", &json!({"action": "history", "id": "streamerA", "limit": 10})).unwrap(),
            vec!["record", "history", "--streamer", "streamerA", "--limit", "10"]
        );
        assert_eq!(
            map_tool_to_cli_args("biliup_favorite_manage", &json!({"action": "list", "uid": "12345"})).unwrap(),
            vec!["favorite", "list", "--uid", "12345"]
        );
        assert_eq!(
            map_tool_to_cli_args("biliup_trending", &json!({"kind": "hot", "category": "tech", "number": 5})).unwrap(),
            vec!["trending", "hot"]
        );
        assert_eq!(
            map_tool_to_cli_args("biliup_trending", &json!({"kind": "weekly", "category": "ignored", "number": 12})).unwrap(),
            vec!["trending", "weekly", "--number", "12"]
        );
        // Split read-only tools
        assert_eq!(
            map_tool_to_cli_args("biliup_favorite_get", &json!({"action": "items", "folder_id": "999"})).unwrap(),
            vec!["favorite", "items", "999"]
        );
        assert_eq!(
            map_tool_to_cli_args("biliup_record_get", &json!({"action": "history", "id": "alice"})).unwrap(),
            vec!["record", "history", "--streamer", "alice"]
        );
        assert_eq!(
            map_tool_to_cli_args("biliup_task_get", &json!({"action": "logs", "task_id": "vod:1", "lines": 20})).unwrap(),
            vec!["task", "logs", "vod:1", "--lines", "20"]
        );
    }

    #[test]
    fn mcp_blocks_subcommand_and_cli_flag_injection() {
        // Invalid enum / subcommand injection MUST return INVALID_ARGUMENT
        for (tool, args) in [
            ("biliup_trending", json!({"kind": "hot --yes"})),
            ("biliup_history_list", json!({"kind": "sync-index"})),
            ("biliup_favorite_manage", json!({"action": "evil"})),
            ("biliup_record_manage", json!({"action": "start-once"})),
            ("biliup_task_manage", json!({"action": "delete-all"})),
            ("biliup_video_get", json!({"target": "--account"})),
            ("biliup_video_status", json!({"vid": "--yes"})),
            ("biliup_download", json!({"url": "--account"})),
            ("biliup_record_manage", json!({"action": "add", "url": "https://live.bilibili.com/1"})), // missing remark
            ("biliup_record_manage", json!({"action": "get", "id": "--yes"})),
        ] {
            let err = map_tool_to_cli_args(tool, &args).unwrap_err();
            assert_eq!(
                err.code,
                crate::agent_ext::error_codes::INVALID_ARGUMENT,
                "expected INVALID_ARGUMENT for {tool} with {args}"
            );
        }

        // Files array with flag-like values MUST be separated by `--` so Clap never parses global flags!
        let upload_args = map_tool_to_cli_args(
            "biliup_video_upload",
            &json!({"files": ["--account", "other", "--yes", "a.mp4"], "title": "-demo"}),
        )
        .unwrap();
        let mut full_argv = vec!["biliup".to_string(), "--json".to_string()];
        full_argv.extend(upload_args);
        let parsed = crate::cli::Cli::try_parse_from(&full_argv).unwrap();
        assert!(parsed.agent.account.is_none());
        assert!(!parsed.agent.yes);

        // Search keyword & comment message starting with `-` parse safely after `--`
        let search_args = map_tool_to_cli_args(
            "biliup_search_video",
            &json!({"keyword": "--account other"}),
        )
        .unwrap();
        let mut search_argv = vec!["biliup".to_string()];
        search_argv.extend(search_args);
        let parsed_search = crate::cli::Cli::try_parse_from(&search_argv).unwrap();
        assert!(parsed_search.agent.account.is_none());

        let reply_args = map_tool_to_cli_args(
            "biliup_comment_reply",
            &json!({"vid": "BV1xx411c7mD", "rpid": 42, "message": "--yes", "confirm": false}),
        )
        .unwrap();
        let mut reply_argv = vec!["biliup".to_string()];
        reply_argv.extend(reply_args);
        let parsed_reply = crate::cli::Cli::try_parse_from(&reply_argv).unwrap();
        assert!(!parsed_reply.agent.yes);
    }

    #[tokio::test]
    async fn mcp_allow_write_auto_appends_yes_and_task_cancel_enforces_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());

        // 1. With allow_write=true and no confirm:true, mutating call auto-appends --yes before `--`
        let exec = FakeCliExecutor::new(0);
        let server_allow = McpServer::new(McpPolicy::new(false, true, vec![]), ctx.clone(), exec.clone());
        let resp = server_allow
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"biliup_video_upload","arguments":{"files":["a.mp4"],"title":"demo"}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(
            resp["result"]["structuredContent"]["received_args"],
            json!(["video", "upload", "--title", "demo", "--yes", "--", "a.mp4"])
        );

        // dry_run=true with allow_write=true MUST NOT append --yes
        let dry_resp = server_allow
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"biliup_video_upload","arguments":{"files":["a.mp4"],"dry_run":true}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(
            dry_resp["result"]["structuredContent"]["received_args"],
            json!(["video", "upload", "--dry-run", "--", "a.mp4"])
        );

        // 2. With allow_write=false, mcp_task_cancel without confirm:true MUST return CONFIRMATION_REQUIRED preview!
        let slow_exec = FakeCliExecutor::new(5000);
        let server_gated = McpServer::new(McpPolicy::new(false, false, vec![]), ctx.clone(), slow_exec);
        let started = server_gated
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"mcp_task_start","arguments":{"tool":"biliup_doctor","arguments":{}}}}"#,
            )
            .await
            .unwrap();
        let task_id = started["result"]["structuredContent"]["task_id"]
            .as_str()
            .unwrap()
            .to_string();

        let cancel_preview = server_gated
            .handle_json_line(&format!(
                r#"{{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{{"name":"mcp_task_cancel","arguments":{{"task_id":"{task_id}"}}}}}}"#
            ))
            .await
            .unwrap();
        assert_eq!(
            cancel_preview["result"]["structuredContent"]["code"],
            "CONFIRMATION_REQUIRED"
        );
        // Task must still be running!
        let status = server_gated
            .handle_json_line(&format!(
                r#"{{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{{"name":"mcp_task_status","arguments":{{"task_id":"{task_id}"}}}}}}"#
            ))
            .await
            .unwrap();
        assert_eq!(status["result"]["structuredContent"]["status"], "running");

        // Re-invoking mcp_task_cancel with confirm:true cancels it!
        let cancelled = server_gated
            .handle_json_line(&format!(
                r#"{{"jsonrpc":"2.0","id":13,"method":"tools/call","params":{{"name":"mcp_task_cancel","arguments":{{"task_id":"{task_id}","confirm":true}}}}}}"#
            ))
            .await
            .unwrap();
        assert_eq!(
            cancelled["result"]["structuredContent"]["status"],
            "cancelled"
        );

        // 3. Read-only actions on composite manage tools do NOT trigger CONFIRMATION_REQUIRED
        let read_exec = FakeCliExecutor::new(0);
        let server_ro_action = McpServer::new(McpPolicy::new(false, false, vec![]), ctx, read_exec.clone());
        let task_list = server_ro_action
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":"biliup_task_manage","arguments":{"action":"list"}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(task_list["result"]["isError"], false);
        assert_eq!(
            task_list["result"]["structuredContent"]["received_args"],
            json!(["task", "list"])
        );
        assert_eq!(read_exec.call_count.load(Ordering::SeqCst), 1);
    }
}
