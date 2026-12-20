//! 2.11 AI Creator & Operations Assistant data and orchestration support layer (`biliup agent ...`).
//!
//! Strictly adheres to Design Principle 5:
//! - Never couples core CLI functionality to any specific LLM or Agent vendor.
//! - Provides structured per-account creator profiles, local FAQ/KB retrieval,
//!   deterministic JSON context packs, unified human-in-the-loop approval queues,
//!   and strictly opt-in OpenAI-compatible draft generation.

use crate::agent_ext::{
    AgentExtError, CommandOutput, ExtResult, ExtRuntimeContext, append_jsonl_line,
    build_safe_http_client_for_url, generate_id, now_rfc3339, redact_json, validate_outbound_url,
    validate_safe_slug, write_file_atomic,
};
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

// ---------------------------------------------------------------------------
// CLI definitions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Args)]
pub struct AgentArgs {
    #[command(subcommand)]
    pub action: AgentSubcommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum AgentSubcommand {
    /// Manage per-account creator personas, tone, forbidden words, and style preferences
    Profile {
        #[command(subcommand)]
        action: ProfileSubcommand,
    },
    /// Manage local knowledge base & FAQ entries for replies and script generation
    Kb {
        #[command(subcommand)]
        action: KbSubcommand,
    },
    /// Build structured JSON prompt context packs (with optional OpenAI-compatible draft call)
    ContextPack {
        #[command(subcommand)]
        action: ContextPackSubcommand,
    },
    /// Unified human-in-the-loop approval queue for drafts and workflow gates
    Approvals {
        #[command(subcommand)]
        action: ApprovalsSubcommand,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum ProfileSubcommand {
    /// List configured account profiles
    List,
    /// Show a single account profile
    Get {
        /// Account name (defaults to active --account or "default")
        account: Option<String>,
    },
    /// Create or update an account profile
    Set {
        /// Account name (e.g. "default", "tech-main")
        account: String,
        /// Channel positioning / niche
        #[arg(long)]
        positioning: Option<String>,
        /// Target audience description
        #[arg(long)]
        audience: Option<String>,
        /// Persona tone / speaking style
        #[arg(long)]
        tone: Option<String>,
        /// Comma-separated forbidden words or phrases
        #[arg(long, value_delimiter = ',')]
        forbidden_words: Option<Vec<String>>,
        /// Comma-separated preferred video tags
        #[arg(long, value_delimiter = ',')]
        preferred_tags: Option<Vec<String>>,
        /// Cover visual style preference
        #[arg(long)]
        cover_style: Option<String>,
        /// Additional editorial guidelines (repeatable)
        #[arg(long = "guideline")]
        guidelines: Option<Vec<String>>,
    },
    /// Delete an account profile
    Delete {
        /// Account name
        account: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum KbEntryKind {
    Faq,
    Fact,
    StyleExample,
    ReplyTemplate,
    Note,
}

impl std::fmt::Display for KbEntryKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Faq => f.write_str("faq"),
            Self::Fact => f.write_str("fact"),
            Self::StyleExample => f.write_str("style_example"),
            Self::ReplyTemplate => f.write_str("reply_template"),
            Self::Note => f.write_str("note"),
        }
    }
}

#[derive(Debug, Clone, Subcommand)]
pub enum KbSubcommand {
    /// List knowledge base entries (uses global --account to scope if provided)
    List {
        /// Filter by entry kind
        #[arg(long, value_enum)]
        kind: Option<KbEntryKind>,
    },
    /// Add a knowledge base or FAQ entry
    Add {
        /// Entry title / question
        #[arg(long)]
        title: String,
        /// Entry content / answer
        #[arg(long)]
        content: String,
        /// Entry kind
        #[arg(long, value_enum, default_value = "faq")]
        kind: KbEntryKind,
        /// Store as a global entry even when --account is set
        #[arg(long)]
        global: bool,
        /// Comma-separated tags
        #[arg(long, value_delimiter = ',')]
        tags: Vec<String>,
    },
    /// Search knowledge base entries by keyword
    Search {
        /// Search query (Chinese or English keywords)
        query: String,
        /// Optional kind filter
        #[arg(long, value_enum)]
        kind: Option<KbEntryKind>,
        /// Maximum entries to return
        #[arg(long, default_value = "5")]
        limit: usize,
    },
    /// Remove a knowledge base entry by ID
    Remove {
        /// Entry ID
        id: String,
    },
}

#[derive(Debug, Clone, Args, Default)]
pub struct OptionalProviderArgs {
    /// Optional OpenAI-compatible base URL (e.g. https://api.openai.com/v1)
    #[arg(long)]
    pub provider_url: Option<String>,
    /// Model name when --provider-url is set
    #[arg(long)]
    pub model: Option<String>,
    /// Environment variable holding API key (default: OPENAI_API_KEY)
    #[arg(long, default_value = "OPENAI_API_KEY")]
    pub api_key_env: String,
    /// Allow private/loopback --provider-url (e.g. local Ollama / vLLM)
    #[arg(long)]
    pub allow_private_provider: bool,
    /// Save the resulting draft into the human approval queue
    #[arg(long)]
    pub save_approval: bool,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ContextPackSubcommand {
    /// Build a topic planning context pack
    Topic {
        /// Optional seed topic or theme
        #[arg(long)]
        topic: Option<String>,
        /// Target Bilibili category
        #[arg(long)]
        category: Option<String>,
        /// Optional JSON file containing trending videos / hot search items
        #[arg(long)]
        trending_json: Option<PathBuf>,
        /// Optional JSON file containing past video performance
        #[arg(long)]
        history_json: Option<PathBuf>,
        #[command(flatten)]
        provider: OptionalProviderArgs,
    },
    /// Build a publish metadata (title/tags/description/cover) context pack
    Publish {
        /// Target video file path (optional metadata reference)
        #[arg(long)]
        video: Option<PathBuf>,
        /// Path to subtitle / transcript file (.txt, .srt, .vtt, .json)
        #[arg(long)]
        transcript: Option<PathBuf>,
        /// Additional creator notes
        #[arg(long)]
        notes: Option<String>,
        #[command(flatten)]
        provider: OptionalProviderArgs,
    },
    /// Build a comment reply drafting context pack
    Reply {
        /// Video BV/AV identifier
        #[arg(long)]
        vid: Option<String>,
        /// Target comment rpid
        #[arg(long)]
        rpid: Option<u64>,
        /// Target commenter username
        #[arg(long)]
        target_user: Option<String>,
        /// Single comment text to reply to
        #[arg(long)]
        comment: Option<String>,
        /// Optional JSON file containing batch comments
        #[arg(long)]
        comments_json: Option<PathBuf>,
        #[command(flatten)]
        provider: OptionalProviderArgs,
    },
    /// Build a creator analytics operations report context pack
    Report {
        /// Reporting window in days
        #[arg(long, default_value = "7")]
        days: u32,
        /// Optional analytics overview JSON file
        #[arg(long)]
        analytics_json: Option<PathBuf>,
        #[command(flatten)]
        provider: OptionalProviderArgs,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatusFilter {
    Pending,
    Approved,
    Rejected,
    All,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ApprovalsSubcommand {
    /// List approval queue items
    List {
        /// Filter by status
        #[arg(long, value_enum, default_value = "pending")]
        status: ApprovalStatusFilter,
        /// Filter by approval kind
        #[arg(long, value_enum)]
        kind: Option<ApprovalKind>,
    },
    /// Show detailed information for a single approval item
    Show {
        /// Approval ID
        id: String,
    },
    /// Approve a pending item and record audit log
    Approve {
        /// Approval ID
        id: String,
        /// Optional reviewer identity
        #[arg(long)]
        reviewer: Option<String>,
        /// Optional decision note
        #[arg(long)]
        note: Option<String>,
    },
    /// Reject a pending item and record audit log
    Reject {
        /// Approval ID
        id: String,
        /// Optional reviewer identity
        #[arg(long)]
        reviewer: Option<String>,
        /// Optional rejection reason
        #[arg(long)]
        note: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// Domain models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentProfile {
    pub account: String,
    #[serde(default)]
    pub positioning: String,
    #[serde(default)]
    pub target_audience: String,
    #[serde(default)]
    pub tone: String,
    #[serde(default)]
    pub forbidden_words: Vec<String>,
    #[serde(default)]
    pub preferred_tags: Vec<String>,
    #[serde(default)]
    pub cover_style: String,
    #[serde(default)]
    pub extra_guidelines: Vec<String>,
    pub updated_at: String,
}

impl AgentProfile {
    pub fn empty(account: impl Into<String>) -> Self {
        Self {
            account: account.into(),
            positioning: String::new(),
            target_audience: String::new(),
            tone: String::new(),
            forbidden_words: Vec::new(),
            preferred_tags: Vec::new(),
            cover_style: String::new(),
            extra_guidelines: Vec::new(),
            updated_at: now_rfc3339(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KbEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub kind: KbEntryKind,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KbSearchHit {
    pub score: u32,
    pub entry: KbEntry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalKind {
    CommentReply,
    WorkflowStep,
    VideoPublish,
    DynamicPost,
    Custom,
}

impl std::fmt::Display for ApprovalKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CommentReply => f.write_str("comment_reply"),
            Self::WorkflowStep => f.write_str("workflow_step"),
            Self::VideoPublish => f.write_str("video_publish"),
            Self::DynamicPost => f.write_str("dynamic_post"),
            Self::Custom => f.write_str("custom"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Rejected,
}

impl std::fmt::Display for ApprovalStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => f.write_str("pending"),
            Self::Approved => f.write_str("approved"),
            Self::Rejected => f.write_str("rejected"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApprovalItem {
    pub id: String,
    pub kind: ApprovalKind,
    pub status: ApprovalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub title: String,
    pub action: String,
    pub target: String,
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run_id: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewApprovalRequest {
    pub kind: ApprovalKind,
    pub account: Option<String>,
    pub title: String,
    pub action: String,
    pub target: String,
    pub payload: Value,
    pub workflow_run_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalAuditRecord {
    pub timestamp: String,
    pub approval_id: String,
    pub event: String,
    pub kind: ApprovalKind,
    pub status: ApprovalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub action: String,
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPack {
    pub protocol_version: String,
    pub pack_type: String,
    pub generated_at: String,
    pub account: String,
    pub profile: Option<AgentProfile>,
    pub knowledge_base: Vec<KbEntry>,
    pub input_data: Value,
    pub constraints: Value,
    pub recommended_prompt: RecommendedPrompt,
    pub expected_output_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_suggestion: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecommendedPrompt {
    pub system: String,
    pub user: String,
}

// ---------------------------------------------------------------------------
// Stores
// ---------------------------------------------------------------------------

pub struct AgentProfileStore {
    profiles_dir: PathBuf,
}

impl AgentProfileStore {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            profiles_dir: config_dir.join("agent_profiles"),
        }
    }

    fn profile_path(&self, account: &str) -> ExtResult<PathBuf> {
        validate_safe_slug(account, "account")?;
        Ok(self.profiles_dir.join(format!("{account}.json")))
    }

    pub fn list(&self) -> ExtResult<Vec<AgentProfile>> {
        if !self.profiles_dir.exists() {
            return Ok(Vec::new());
        }
        let mut profiles = Vec::new();
        let entries = std::fs::read_dir(&self.profiles_dir).map_err(|e| {
            AgentExtError::internal(format!(
                "failed to read profiles directory '{}': {e}",
                self.profiles_dir.display()
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|e| AgentExtError::internal(e.to_string()))?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let raw = std::fs::read_to_string(&path).map_err(|e| {
                AgentExtError::internal(format!("failed to read '{}': {e}", path.display()))
            })?;
            let profile: AgentProfile = serde_json::from_str(&raw).map_err(|e| {
                AgentExtError::internal(format!("invalid profile JSON '{}': {e}", path.display()))
            })?;
            profiles.push(profile);
        }
        profiles.sort_by(|a, b| a.account.cmp(&b.account));
        Ok(profiles)
    }

    pub fn get(&self, account: &str) -> ExtResult<Option<AgentProfile>> {
        let path = self.profile_path(account)?;
        if !path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(&path).map_err(|e| {
            AgentExtError::internal(format!("failed to read profile '{}': {e}", path.display()))
        })?;
        let profile = serde_json::from_str(&raw).map_err(|e| {
            AgentExtError::internal(format!("corrupt profile '{}': {e}", path.display()))
        })?;
        Ok(Some(profile))
    }

    pub fn save(&self, mut profile: AgentProfile) -> ExtResult<AgentProfile> {
        let path = self.profile_path(&profile.account)?;
        profile.updated_at = now_rfc3339();
        let bytes = serde_json::to_vec_pretty(&profile)
            .map_err(|e| AgentExtError::internal(format!("failed to serialize profile: {e}")))?;
        write_file_atomic(&path, &bytes, true)?;
        Ok(profile)
    }

    pub fn delete(&self, account: &str) -> ExtResult<bool> {
        let path = self.profile_path(account)?;
        if !path.exists() {
            return Ok(false);
        }
        std::fs::remove_file(&path).map_err(|e| {
            AgentExtError::internal(format!("failed to delete profile '{}': {e}", path.display()))
        })?;
        Ok(true)
    }
}

pub struct KbStore {
    store_path: PathBuf,
}

impl KbStore {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            store_path: config_dir.join("agent_kb").join("entries.json"),
        }
    }

    fn load_all(&self) -> ExtResult<Vec<KbEntry>> {
        if !self.store_path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(&self.store_path).map_err(|e| {
            AgentExtError::internal(format!(
                "failed to read KB store '{}': {e}",
                self.store_path.display()
            ))
        })?;
        if raw.trim().is_empty() {
            return Ok(Vec::new());
        }
        serde_json::from_str(&raw).map_err(|e| {
            AgentExtError::internal(format!(
                "invalid KB store JSON '{}': {e}",
                self.store_path.display()
            ))
        })
    }

    fn save_all(&self, entries: &[KbEntry]) -> ExtResult<()> {
        let bytes = serde_json::to_vec_pretty(entries)
            .map_err(|e| AgentExtError::internal(format!("failed to serialize KB entries: {e}")))?;
        write_file_atomic(&self.store_path, &bytes, true)
    }

    pub fn list(
        &self,
        account: Option<&str>,
        kind: Option<KbEntryKind>,
    ) -> ExtResult<Vec<KbEntry>> {
        let entries = self.load_all()?;
        Ok(entries
            .into_iter()
            .filter(|e| {
                if let Some(acct) = account
                    && let Some(entry_acct) = e.account.as_deref()
                    && entry_acct != acct
                {
                    return false;
                }
                if let Some(k) = kind
                    && e.kind != k
                {
                    return false;
                }
                true
            })
            .collect())
    }

    pub fn add(
        &self,
        title: String,
        content: String,
        kind: KbEntryKind,
        account: Option<String>,
        tags: Vec<String>,
    ) -> ExtResult<KbEntry> {
        if title.trim().is_empty() {
            return Err(AgentExtError::invalid_argument("KB entry title cannot be empty"));
        }
        if content.trim().is_empty() {
            return Err(AgentExtError::invalid_argument("KB entry content cannot be empty"));
        }
        if let Some(acct) = account.as_deref() {
            validate_safe_slug(acct, "account")?;
        }
        let mut entries = self.load_all()?;
        let now = now_rfc3339();
        let clean_tags: Vec<String> = tags
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        let entry = KbEntry {
            id: generate_id("kb"),
            account,
            kind,
            title: title.trim().to_string(),
            content: content.trim().to_string(),
            tags: clean_tags,
            created_at: now.clone(),
            updated_at: now,
        };
        entries.push(entry.clone());
        self.save_all(&entries)?;
        Ok(entry)
    }

    pub fn remove(&self, id: &str) -> ExtResult<Option<KbEntry>> {
        let mut entries = self.load_all()?;
        let Some(pos) = entries.iter().position(|e| e.id == id) else {
            return Ok(None);
        };
        let removed = entries.remove(pos);
        self.save_all(&entries)?;
        Ok(Some(removed))
    }

    pub fn search(
        &self,
        query: &str,
        account: Option<&str>,
        kind: Option<KbEntryKind>,
        limit: usize,
    ) -> ExtResult<Vec<KbSearchHit>> {
        let candidates = self.list(account, kind)?;
        let q = query.trim();
        if q.is_empty() {
            return Ok(candidates
                .into_iter()
                .take(limit)
                .map(|entry| KbSearchHit { score: 1, entry })
                .collect());
        }
        let tokens = tokenize_search_query(q);
        let q_lower = q.to_lowercase();
        let mut hits: Vec<KbSearchHit> = candidates
            .into_iter()
            .filter_map(|entry| {
                let score = score_kb_entry(&entry, &q_lower, &tokens);
                (score > 0).then_some(KbSearchHit { score, entry })
            })
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.entry.title.cmp(&b.entry.title))
        });
        hits.truncate(limit.max(1));
        Ok(hits)
    }
}

fn tokenize_search_query(query: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    let lower = query.to_lowercase();
    for part in lower.split(|c: char| !c.is_alphanumeric()) {
        if part.is_empty() {
            continue;
        }
        set.insert(part.to_string());
        // Add CJK bigrams so Chinese queries match partial phrases naturally.
        let chars: Vec<char> = part.chars().collect();
        if chars.len() >= 2 && chars.iter().any(|c| !c.is_ascii()) {
            for win in chars.windows(2) {
                let bigram: String = win.iter().collect();
                set.insert(bigram);
            }
        }
    }
    set.into_iter().collect()
}

fn score_kb_entry(entry: &KbEntry, raw_query_lower: &str, tokens: &[String]) -> u32 {
    let title = entry.title.to_lowercase();
    let content = entry.content.to_lowercase();
    let tags: Vec<String> = entry.tags.iter().map(|t| t.to_lowercase()).collect();

    let mut score = 0u32;
    if title.contains(raw_query_lower) {
        score += 20;
    }
    if tags.iter().any(|t| t.contains(raw_query_lower)) {
        score += 15;
    }
    if content.contains(raw_query_lower) {
        score += 10;
    }
    for tok in tokens {
        if tok.chars().count() < 2 && tok.is_ascii() {
            continue;
        }
        if title.contains(tok) {
            score += 6;
        }
        if tags.iter().any(|t| t.contains(tok)) {
            score += 5;
        }
        if content.contains(tok) {
            score += 2;
        }
    }
    score
}

pub struct ApprovalQueue {
    queue_path: PathBuf,
    audit_path: PathBuf,
}

impl ApprovalQueue {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            queue_path: config_dir.join("approvals.json"),
            audit_path: config_dir.join("approvals_audit.jsonl"),
        }
    }

    pub fn audit_log_path(&self) -> &Path {
        &self.audit_path
    }

    fn load_all(&self) -> ExtResult<Vec<ApprovalItem>> {
        if !self.queue_path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(&self.queue_path).map_err(|e| {
            AgentExtError::internal(format!(
                "failed to read approval queue '{}': {e}",
                self.queue_path.display()
            ))
        })?;
        if raw.trim().is_empty() {
            return Ok(Vec::new());
        }
        serde_json::from_str(&raw).map_err(|e| {
            AgentExtError::internal(format!(
                "corrupt approval queue '{}': {e}",
                self.queue_path.display()
            ))
        })
    }

    fn save_all(&self, items: &[ApprovalItem]) -> ExtResult<()> {
        let bytes = serde_json::to_vec_pretty(items)
            .map_err(|e| AgentExtError::internal(format!("failed to serialize approvals: {e}")))?;
        write_file_atomic(&self.queue_path, &bytes, true)
    }

    fn write_audit(
        &self,
        item: &ApprovalItem,
        event: &str,
        reviewer: Option<String>,
        note: Option<String>,
    ) -> ExtResult<()> {
        let rec = ApprovalAuditRecord {
            timestamp: now_rfc3339(),
            approval_id: item.id.clone(),
            event: event.to_string(),
            kind: item.kind,
            status: item.status,
            reviewer,
            note,
            action: item.action.clone(),
            target: item.target.clone(),
        };
        let line = serde_json::to_string(&rec)
            .map_err(|e| AgentExtError::internal(format!("failed to serialize audit record: {e}")))?;
        append_jsonl_line(&self.audit_path, &line, true)
    }

    pub fn enqueue(&self, req: NewApprovalRequest) -> ExtResult<ApprovalItem> {
        let mut items = self.load_all()?;
        let item = ApprovalItem {
            id: generate_id("apr"),
            kind: req.kind,
            status: ApprovalStatus::Pending,
            account: req.account,
            title: req.title,
            action: req.action,
            target: req.target,
            payload: redact_json(&req.payload),
            workflow_run_id: req.workflow_run_id,
            created_at: now_rfc3339(),
            decided_at: None,
            decided_by: None,
            decision_note: None,
        };
        items.push(item.clone());
        self.save_all(&items)?;
        self.write_audit(&item, "enqueued", None, None)?;
        Ok(item)
    }

    pub fn list(
        &self,
        status: ApprovalStatusFilter,
        kind: Option<ApprovalKind>,
    ) -> ExtResult<Vec<ApprovalItem>> {
        let items = self.load_all()?;
        Ok(items
            .into_iter()
            .filter(|item| {
                let status_ok = match status {
                    ApprovalStatusFilter::All => true,
                    ApprovalStatusFilter::Pending => item.status == ApprovalStatus::Pending,
                    ApprovalStatusFilter::Approved => item.status == ApprovalStatus::Approved,
                    ApprovalStatusFilter::Rejected => item.status == ApprovalStatus::Rejected,
                };
                let kind_ok = kind.is_none_or(|k| item.kind == k);
                status_ok && kind_ok
            })
            .collect())
    }

    pub fn get(&self, id: &str) -> ExtResult<ApprovalItem> {
        self.load_all()?
            .into_iter()
            .find(|item| item.id == id)
            .ok_or_else(|| AgentExtError::not_found(format!("approval item '{id}' not found")))
    }

    pub fn approve(
        &self,
        id: &str,
        reviewer: Option<String>,
        note: Option<String>,
    ) -> ExtResult<ApprovalItem> {
        self.decide(id, ApprovalStatus::Approved, reviewer, note)
    }

    pub fn reject(
        &self,
        id: &str,
        reviewer: Option<String>,
        note: Option<String>,
    ) -> ExtResult<ApprovalItem> {
        self.decide(id, ApprovalStatus::Rejected, reviewer, note)
    }

    fn decide(
        &self,
        id: &str,
        decision: ApprovalStatus,
        reviewer: Option<String>,
        note: Option<String>,
    ) -> ExtResult<ApprovalItem> {
        let mut items = self.load_all()?;
        let Some(item) = items.iter_mut().find(|i| i.id == id) else {
            return Err(AgentExtError::not_found(format!(
                "approval item '{id}' not found"
            )));
        };
        if item.status != ApprovalStatus::Pending {
            return Err(AgentExtError::conflict(format!(
                "approval item '{id}' is already {}",
                item.status
            )));
        }
        item.status = decision;
        item.decided_at = Some(now_rfc3339());
        item.decided_by = reviewer.clone().or_else(|| Some("human".to_string()));
        item.decision_note = note.clone();
        let updated = item.clone();
        self.save_all(&items)?;
        let event_name = match decision {
            ApprovalStatus::Approved => "approved",
            ApprovalStatus::Rejected => "rejected",
            ApprovalStatus::Pending => "pending",
        };
        self.write_audit(&updated, event_name, updated.decided_by.clone(), note)?;
        Ok(updated)
    }

    pub fn read_audit_log(&self) -> ExtResult<Vec<ApprovalAuditRecord>> {
        if !self.audit_path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(&self.audit_path).map_err(|e| {
            AgentExtError::internal(format!(
                "failed to read approval audit log '{}': {e}",
                self.audit_path.display()
            ))
        })?;
        let mut records = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(rec) = serde_json::from_str::<ApprovalAuditRecord>(trimmed) {
                records.push(rec);
            }
        }
        Ok(records)
    }
}

// ---------------------------------------------------------------------------
// Command dispatcher
// ---------------------------------------------------------------------------

pub async fn run(args: AgentArgs, ctx: &ExtRuntimeContext) -> ExtResult<CommandOutput> {
    match args.action {
        AgentSubcommand::Profile { action } => run_profile(action, ctx),
        AgentSubcommand::Kb { action } => run_kb(action, ctx),
        AgentSubcommand::ContextPack { action } => run_context_pack(action, ctx).await,
        AgentSubcommand::Approvals { action } => run_approvals(action, ctx),
    }
}

fn run_profile(action: ProfileSubcommand, ctx: &ExtRuntimeContext) -> ExtResult<CommandOutput> {
    let store = AgentProfileStore::new(&ctx.config_dir);
    match action {
        ProfileSubcommand::List => {
            let profiles = store.list()?;
            let human = if profiles.is_empty() {
                "No agent profiles configured.".to_string()
            } else {
                profiles
                    .iter()
                    .map(|p| {
                        format!(
                            "- {} | positioning: {} | tone: {} | tags: {}",
                            p.account,
                            non_empty_or(&p.positioning, "-"),
                            non_empty_or(&p.tone, "-"),
                            p.preferred_tags.join(",")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok((
                json!({ "profiles": profiles, "total": profiles.len() }),
                human,
            ))
        }
        ProfileSubcommand::Get { account } => {
            let acct = account
                .or_else(|| ctx.account.clone())
                .unwrap_or_else(|| "default".to_string());
            let Some(profile) = store.get(&acct)? else {
                return Err(AgentExtError::not_found(format!(
                    "agent profile for account '{acct}' not found"
                ))
                .with_hint(format!(
                    "Create one with: biliup agent profile set {acct} --positioning \"...\" --tone \"...\""
                )));
            };
            let human = format!(
                "Account: {}\nPositioning: {}\nAudience: {}\nTone: {}\nForbidden Words: {}\nPreferred Tags: {}\nCover Style: {}",
                profile.account,
                profile.positioning,
                profile.target_audience,
                profile.tone,
                profile.forbidden_words.join(", "),
                profile.preferred_tags.join(", "),
                profile.cover_style
            );
            Ok((serde_json::to_value(&profile).unwrap_or(Value::Null), human))
        }
        ProfileSubcommand::Set {
            account,
            positioning,
            audience,
            tone,
            forbidden_words,
            preferred_tags,
            cover_style,
            guidelines,
        } => {
            ctx.check_write_allowed("agent profile set")?;
            validate_safe_slug(&account, "account")?;
            let mut profile = store
                .get(&account)?
                .unwrap_or_else(|| AgentProfile::empty(account.clone()));
            if let Some(v) = positioning {
                profile.positioning = v;
            }
            if let Some(v) = audience {
                profile.target_audience = v;
            }
            if let Some(v) = tone {
                profile.tone = v;
            }
            if let Some(v) = forbidden_words {
                profile.forbidden_words = clean_list(v);
            }
            if let Some(v) = preferred_tags {
                profile.preferred_tags = clean_list(v);
            }
            if let Some(v) = cover_style {
                profile.cover_style = v;
            }
            if let Some(v) = guidelines {
                profile.extra_guidelines = clean_list(v);
            }
            if ctx.dry_run {
                return Ok((
                    json!({
                        "dry_run": true,
                        "action": "agent.profile.set",
                        "target": account,
                        "profile": profile,
                    }),
                    format!("[dry-run] Would save profile for account '{}'", profile.account),
                ));
            }
            let saved = store.save(profile)?;
            Ok((
                serde_json::to_value(&saved).unwrap_or(Value::Null),
                format!("Saved agent profile for account '{}'.", saved.account),
            ))
        }
        ProfileSubcommand::Delete { account } => {
            ctx.check_write_allowed("agent profile delete")?;
            validate_safe_slug(&account, "account")?;
            if ctx.dry_run {
                return Ok((
                    json!({
                        "dry_run": true,
                        "action": "agent.profile.delete",
                        "target": account,
                    }),
                    format!("[dry-run] Would delete agent profile '{account}'."),
                ));
            }
            ctx.check_high_risk_confirmation("agent.profile.delete", &account)?;
            if !store.delete(&account)? {
                return Err(AgentExtError::not_found(format!(
                    "agent profile '{account}' not found"
                )));
            }
            Ok((
                json!({ "deleted": true, "account": account }),
                format!("Deleted agent profile '{account}'."),
            ))
        }
    }
}

fn run_kb(action: KbSubcommand, ctx: &ExtRuntimeContext) -> ExtResult<CommandOutput> {
    let store = KbStore::new(&ctx.config_dir);
    match action {
        KbSubcommand::List { kind } => {
            let entries = store.list(ctx.account.as_deref(), kind)?;
            let human = if entries.is_empty() {
                "No knowledge base entries found.".to_string()
            } else {
                entries
                    .iter()
                    .map(|e| format!("- [{}] ({}) {} [{}]", e.id, e.kind, e.title, e.tags.join(",")))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok((
                json!({ "entries": entries, "total": entries.len() }),
                human,
            ))
        }
        KbSubcommand::Add {
            title,
            content,
            kind,
            global,
            tags,
        } => {
            ctx.check_write_allowed("agent kb add")?;
            let scoped_account = if global { None } else { ctx.account.clone() };
            if ctx.dry_run {
                return Ok((
                    json!({
                        "dry_run": true,
                        "action": "agent.kb.add",
                        "title": title,
                        "kind": kind,
                        "account": scoped_account,
                        "tags": tags,
                    }),
                    format!("[dry-run] Would add KB entry '{title}'."),
                ));
            }
            let entry = store.add(title, content, kind, scoped_account, tags)?;
            Ok((
                serde_json::to_value(&entry).unwrap_or(Value::Null),
                format!("Added KB entry '{}' ({}).", entry.title, entry.id),
            ))
        }
        KbSubcommand::Search { query, kind, limit } => {
            let hits = store.search(&query, ctx.account.as_deref(), kind, limit)?;
            let human = if hits.is_empty() {
                format!("No KB entries matched '{query}'.")
            } else {
                hits.iter()
                    .map(|h| format!("- (score {}) [{}] {}: {}", h.score, h.entry.id, h.entry.title, h.entry.content))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok((
                json!({ "query": query, "hits": hits, "total": hits.len() }),
                human,
            ))
        }
        KbSubcommand::Remove { id } => {
            ctx.check_write_allowed("agent kb remove")?;
            if ctx.dry_run {
                return Ok((
                    json!({
                        "dry_run": true,
                        "action": "agent.kb.remove",
                        "target": id,
                    }),
                    format!("[dry-run] Would remove KB entry '{id}'."),
                ));
            }
            ctx.check_high_risk_confirmation("agent.kb.remove", &id)?;
            let Some(removed) = store.remove(&id)? else {
                return Err(AgentExtError::not_found(format!(
                    "KB entry '{id}' not found"
                )));
            };
            Ok((
                json!({ "removed": true, "entry": removed }),
                format!("Removed KB entry '{}'.", removed.id),
            ))
        }
    }
}

async fn run_context_pack(
    action: ContextPackSubcommand,
    ctx: &ExtRuntimeContext,
) -> ExtResult<CommandOutput> {
    let account = ctx
        .account
        .clone()
        .unwrap_or_else(|| "default".to_string());
    let profile_store = AgentProfileStore::new(&ctx.config_dir);
    let profile = profile_store.get(&account).ok().flatten();
    let kb_store = KbStore::new(&ctx.config_dir);

    let (pack_type, kb_query, input_data, prompt, output_schema, provider, approval_meta) =
        match action {
            ContextPackSubcommand::Topic {
                topic,
                category,
                trending_json,
                history_json,
                provider,
            } => {
                let trending = load_optional_json_file(trending_json.as_deref())?;
                let history = load_optional_json_file(history_json.as_deref())?;
                let query = [topic.as_deref(), category.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" ");
                let input_data = json!({
                    "seed_topic": topic,
                    "category": category,
                    "trending": trending,
                    "history": history,
                });
                let prompt = build_prompt(
                    "topic",
                    profile.as_ref(),
                    "Propose 5 concrete Bilibili video topic ideas with hook angles, target titles (<=80 chars), tags (<=12), and outline bullets.",
                    &input_data,
                );
                let schema = json!({
                    "type": "object",
                    "required": ["topics"],
                    "properties": {
                        "topics": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["title", "angle", "tags", "outline"],
                                "properties": {
                                    "title": { "type": "string", "maxLength": 80 },
                                    "angle": { "type": "string" },
                                    "tags": { "type": "array", "items": { "type": "string" }, "maxItems": 12 },
                                    "outline": { "type": "array", "items": { "type": "string" } }
                                }
                            }
                        }
                    }
                });
                (
                    "topic",
                    query,
                    input_data,
                    prompt,
                    schema,
                    provider,
                    (ApprovalKind::Custom, "agent.context_pack.topic", "topic_plan".to_string()),
                )
            }
            ContextPackSubcommand::Publish {
                video,
                transcript,
                notes,
                provider,
            } => {
                let transcript_text = match transcript.as_deref() {
                    Some(p) => Some(std::fs::read_to_string(p).map_err(|e| {
                        AgentExtError::invalid_argument(format!(
                            "failed to read transcript '{}': {e}",
                            p.display()
                        ))
                    })?),
                    None => None,
                };
                let query = notes
                    .clone()
                    .or_else(|| {
                        transcript_text
                            .as_deref()
                            .map(|s| s.chars().take(120).collect())
                    })
                    .unwrap_or_default();
                let input_data = json!({
                    "video_path": video.as_ref().map(|p| p.display().to_string()),
                    "transcript": transcript_text,
                    "notes": notes,
                });
                let prompt = build_prompt(
                    "publish",
                    profile.as_ref(),
                    "Draft Bilibili publish metadata: 3 candidate titles (<=80 chars), description, <=12 tags, cover copy, and chapter markers. Strictly avoid forbidden words.",
                    &input_data,
                );
                let schema = json!({
                    "type": "object",
                    "required": ["titles", "description", "tags"],
                    "properties": {
                        "titles": { "type": "array", "items": { "type": "string", "maxLength": 80 } },
                        "description": { "type": "string" },
                        "tags": { "type": "array", "items": { "type": "string" }, "maxItems": 12 },
                        "cover_copy": { "type": "string" },
                        "chapters": { "type": "array", "items": { "type": "object" } }
                    }
                });
                (
                    "publish",
                    query,
                    input_data,
                    prompt,
                    schema,
                    provider,
                    (
                        ApprovalKind::VideoPublish,
                        "video.publish.draft",
                        video
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| "publish_draft".to_string()),
                    ),
                )
            }
            ContextPackSubcommand::Reply {
                vid,
                rpid,
                target_user,
                comment,
                comments_json,
                provider,
            } => {
                let comments = load_optional_json_file(comments_json.as_deref())?;
                let query = comment.clone().unwrap_or_default();
                let input_data = json!({
                    "vid": vid,
                    "rpid": rpid,
                    "target_user": target_user,
                    "comment": comment,
                    "comments": comments,
                });
                let prompt = build_prompt(
                    "reply",
                    profile.as_ref(),
                    "Draft concise, helpful, persona-consistent Bilibili comment replies referencing KB facts where applicable. Do NOT send automatically; output draft proposals for human review.",
                    &input_data,
                );
                let schema = json!({
                    "type": "object",
                    "required": ["replies"],
                    "properties": {
                        "replies": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["reply_text", "confidence"],
                                "properties": {
                                    "rpid": { "type": "integer" },
                                    "reply_text": { "type": "string" },
                                    "confidence": { "type": "number" },
                                    "kb_refs": { "type": "array", "items": { "type": "string" } }
                                }
                            }
                        }
                    }
                });
                (
                    "reply",
                    query,
                    input_data,
                    prompt,
                    schema,
                    provider,
                    (
                        ApprovalKind::CommentReply,
                        "comment.reply",
                        vid.clone().unwrap_or_else(|| "comment_reply".to_string()),
                    ),
                )
            }
            ContextPackSubcommand::Report {
                days,
                analytics_json,
                provider,
            } => {
                let analytics = load_optional_json_file(analytics_json.as_deref())?;
                let local_snapshots = load_recent_analytics_snapshots(&ctx.config_dir, 5);
                let input_data = json!({
                    "window_days": days,
                    "analytics": analytics,
                    "local_snapshots": local_snapshots,
                });
                let prompt = build_prompt(
                    "report",
                    profile.as_ref(),
                    "Produce a structured Bilibili creator operations review: top performers, retention/engagement anomalies, audience growth trend, and 3 actionable next-week experiments.",
                    &input_data,
                );
                let schema = json!({
                    "type": "object",
                    "required": ["summary", "highlights", "action_items"],
                    "properties": {
                        "summary": { "type": "string" },
                        "highlights": { "type": "array", "items": { "type": "string" } },
                        "anomalies": { "type": "array", "items": { "type": "string" } },
                        "action_items": { "type": "array", "items": { "type": "string" } }
                    }
                });
                (
                    "report",
                    "report analytics".to_string(),
                    input_data,
                    prompt,
                    schema,
                    provider,
                    (
                        ApprovalKind::Custom,
                        "agent.context_pack.report",
                        format!("report_{days}d"),
                    ),
                )
            }
        };

    let kb_hits = kb_store.search(&kb_query, Some(&account), None, 6)?;
    let knowledge_base: Vec<KbEntry> = kb_hits.into_iter().map(|h| h.entry).collect();

    let constraints = json!({
        "forbidden_words": profile.as_ref().map(|p| p.forbidden_words.clone()).unwrap_or_default(),
        "preferred_tags": profile.as_ref().map(|p| p.preferred_tags.clone()).unwrap_or_default(),
        "cover_style": profile.as_ref().map(|p| p.cover_style.clone()).unwrap_or_default(),
        "tone": profile.as_ref().map(|p| p.tone.clone()).unwrap_or_default(),
        "require_human_approval": true,
    });

    // Attach matched KB facts to the user prompt so downstream agents/providers see them directly.
    let mut final_prompt = prompt;
    if !knowledge_base.is_empty() {
        let kb_text = knowledge_base
            .iter()
            .map(|e| format!("- [{}] {}: {}", e.kind, e.title, e.content))
            .collect::<Vec<_>>()
            .join("\n");
        final_prompt
            .user
            .push_str(&format!("\n\nRelevant Knowledge Base:\n{kb_text}"));
    }

    let draft_suggestion = if let Some(provider_url) = provider.provider_url.as_deref() {
        let model = provider.model.as_deref().ok_or_else(|| {
            AgentExtError::invalid_argument("--model is required when --provider-url is specified")
        })?;
        let api_key = std::env::var(&provider.api_key_env)
            .ok()
            .filter(|v| !v.trim().is_empty());
        Some(
            call_openai_compatible_draft(
                provider_url,
                model,
                api_key.as_deref(),
                &final_prompt,
                provider.allow_private_provider,
                Duration::from_secs(ctx.timeout_secs.unwrap_or(45)),
            )
            .await?,
        )
    } else {
        None
    };

    let approval_id = if provider.save_approval {
        ctx.check_write_allowed("agent context-pack --save-approval")?;
        if !ctx.dry_run {
            let queue = ApprovalQueue::new(&ctx.config_dir);
            let item = queue.enqueue(NewApprovalRequest {
                kind: approval_meta.0,
                account: Some(account.clone()),
                title: format!("AI {pack_type} draft for account '{account}'"),
                action: approval_meta.1.to_string(),
                target: approval_meta.2,
                payload: json!({
                    "pack_type": pack_type,
                    "input_data": input_data,
                    "draft_suggestion": draft_suggestion,
                }),
                workflow_run_id: None,
            })?;
            Some(item.id)
        } else {
            None
        }
    } else {
        None
    };

    let pack = ContextPack {
        protocol_version: "1.0".to_string(),
        pack_type: pack_type.to_string(),
        generated_at: now_rfc3339(),
        account,
        profile,
        knowledge_base,
        input_data,
        constraints,
        recommended_prompt: final_prompt,
        expected_output_schema: output_schema,
        draft_suggestion,
        approval_id,
    };

    let val = serde_json::to_value(&pack)
        .map_err(|e| AgentExtError::internal(format!("failed to serialize context pack: {e}")))?;
    let human = format!(
        "Generated '{}' context pack for account '{}' (profile: {}, kb_items: {}, draft: {}, approval_id: {}).",
        pack.pack_type,
        pack.account,
        if pack.profile.is_some() { "loaded" } else { "none" },
        pack.knowledge_base.len(),
        if pack.draft_suggestion.is_some() { "generated" } else { "external-agent" },
        pack.approval_id.as_deref().unwrap_or("-")
    );
    Ok((val, human))
}

fn run_approvals(
    action: ApprovalsSubcommand,
    ctx: &ExtRuntimeContext,
) -> ExtResult<CommandOutput> {
    let queue = ApprovalQueue::new(&ctx.config_dir);
    match action {
        ApprovalsSubcommand::List { status, kind } => {
            let items = queue.list(status, kind)?;
            let human = if items.is_empty() {
                "No matching approval items.".to_string()
            } else {
                items
                    .iter()
                    .map(|i| {
                        format!(
                            "- [{}] ({}/{}) {} -> {} [{}]",
                            i.id, i.status, i.kind, i.action, i.target, i.title
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok((json!({ "items": items, "total": items.len() }), human))
        }
        ApprovalsSubcommand::Show { id } => {
            let item = queue.get(&id)?;
            let human = format!(
                "ID: {}\nStatus: {}\nKind: {}\nTitle: {}\nAction: {}\nTarget: {}\nWorkflow Run: {}\nPayload: {}",
                item.id,
                item.status,
                item.kind,
                item.title,
                item.action,
                item.target,
                item.workflow_run_id.as_deref().unwrap_or("-"),
                serde_json::to_string_pretty(&item.payload).unwrap_or_default()
            );
            Ok((serde_json::to_value(&item).unwrap_or(Value::Null), human))
        }
        ApprovalsSubcommand::Approve { id, reviewer, note } => {
            ctx.check_write_allowed("agent approvals approve")?;
            if ctx.dry_run {
                let item = queue.get(&id)?;
                return Ok((
                    json!({
                        "dry_run": true,
                        "action": "agent.approvals.approve",
                        "target": id,
                        "item": item,
                    }),
                    format!("[dry-run] Would approve item '{id}'."),
                ));
            }
            ctx.check_high_risk_confirmation("agent.approvals.approve", &id)?;
            let updated = queue.approve(&id, reviewer, note)?;
            let hint = updated
                .workflow_run_id
                .as_deref()
                .map(|r| format!(" Resume workflow with: biliup workflow resume {r}"))
                .unwrap_or_default();
            Ok((
                serde_json::to_value(&updated).unwrap_or(Value::Null),
                format!("Approved '{}'.{hint}", updated.id),
            ))
        }
        ApprovalsSubcommand::Reject { id, reviewer, note } => {
            ctx.check_write_allowed("agent approvals reject")?;
            if ctx.dry_run {
                let item = queue.get(&id)?;
                return Ok((
                    json!({
                        "dry_run": true,
                        "action": "agent.approvals.reject",
                        "target": id,
                        "item": item,
                    }),
                    format!("[dry-run] Would reject item '{id}'."),
                ));
            }
            let updated = queue.reject(&id, reviewer, note)?;
            Ok((
                serde_json::to_value(&updated).unwrap_or(Value::Null),
                format!("Rejected '{}'.", updated.id),
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn clean_list(items: Vec<String>) -> Vec<String> {
    items
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn non_empty_or<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    if value.trim().is_empty() {
        fallback
    } else {
        value
    }
}

fn load_optional_json_file(path: Option<&Path>) -> ExtResult<Option<Value>> {
    let Some(path) = path else {
        return Ok(None);
    };
    let raw = std::fs::read_to_string(path).map_err(|e| {
        AgentExtError::invalid_argument(format!("failed to read JSON file '{}': {e}", path.display()))
    })?;
    let val: Value = serde_json::from_str(&raw).map_err(|e| {
        AgentExtError::invalid_argument(format!("invalid JSON in '{}': {e}", path.display()))
    })?;
    Ok(Some(val))
}

fn load_recent_analytics_snapshots(config_dir: &Path, limit: usize) -> Vec<Value> {
    let dir = config_dir.join("analytics").join("snapshots");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    paths.sort();
    paths.reverse();
    paths
        .into_iter()
        .take(limit)
        .filter_map(|p| {
            std::fs::read_to_string(&p)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        })
        .collect()
}

fn build_prompt(
    pack_type: &str,
    profile: Option<&AgentProfile>,
    instruction: &str,
    input_data: &Value,
) -> RecommendedPrompt {
    let mut system = format!(
        "You are a Bilibili creator operations assistant preparing a '{pack_type}' draft. Follow all creator constraints and return strictly structured JSON."
    );
    if let Some(p) = profile {
        if !p.positioning.is_empty() {
            system.push_str(&format!("\nPositioning: {}", p.positioning));
        }
        if !p.target_audience.is_empty() {
            system.push_str(&format!("\nTarget audience: {}", p.target_audience));
        }
        if !p.tone.is_empty() {
            system.push_str(&format!("\nTone: {}", p.tone));
        }
        if !p.forbidden_words.is_empty() {
            system.push_str(&format!(
                "\nForbidden words (NEVER use): {}",
                p.forbidden_words.join(", ")
            ));
        }
        if !p.preferred_tags.is_empty() {
            system.push_str(&format!("\nPreferred tags: {}", p.preferred_tags.join(", ")));
        }
        if !p.cover_style.is_empty() {
            system.push_str(&format!("\nCover style: {}", p.cover_style));
        }
        for g in &p.extra_guidelines {
            system.push_str(&format!("\nGuideline: {g}"));
        }
    }
    let user = format!(
        "{instruction}\n\nInput Data (JSON):\n{}",
        serde_json::to_string_pretty(&redact_json(input_data)).unwrap_or_else(|_| "{}".to_string())
    );
    RecommendedPrompt { system, user }
}

/// Calls an opt-in OpenAI-compatible `/chat/completions` endpoint to produce a draft suggestion.
pub async fn call_openai_compatible_draft(
    base_url: &str,
    model: &str,
    api_key: Option<&str>,
    prompt: &RecommendedPrompt,
    allow_private: bool,
    timeout: Duration,
) -> ExtResult<Value> {
    let normalized = base_url.trim_end_matches('/');
    let endpoint = if normalized.ends_with("/chat/completions") {
        normalized.to_string()
    } else {
        format!("{normalized}/chat/completions")
    };
    let (validated_url, addrs) = validate_outbound_url(&endpoint, allow_private).await?;

    let client = build_safe_http_client_for_url(&validated_url, &addrs, timeout)?;
    let mut req = client.post(validated_url).json(&json!({
        "model": model,
        "messages": [
            { "role": "system", "content": prompt.system },
            { "role": "user", "content": prompt.user }
        ],
        "temperature": 0.4
    }));
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }

    let resp = req.send().await.map_err(|e| {
        AgentExtError::network(format!("provider request failed: {}", e.without_url()))
    })?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| {
        AgentExtError::network(format!(
            "failed to read provider response: {}",
            e.without_url()
        ))
    })?;
    if !status.is_success() {
        let snippet: String = body.chars().take(300).collect();
        return Err(AgentExtError::new(
            crate::agent_ext::error_codes::UPSTREAM_ERROR,
            format!("provider returned HTTP {}: {}", status.as_u16(), snippet),
        )
        .retryable(status.as_u16() == 429 || status.is_server_error()));
    }
    let parsed: Value = serde_json::from_str(&body).map_err(|e| {
        AgentExtError::new(
            crate::agent_ext::error_codes::UPSTREAM_ERROR,
            format!("provider returned non-JSON response: {e}"),
        )
    })?;
    let content = parsed
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let structured = serde_json::from_str::<Value>(&content).ok();
    Ok(json!({
        "model": model,
        "content": content,
        "parsed": structured,
    }))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn profile_crud_and_slug_validation() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentProfileStore::new(dir.path());

        assert!(store.list().unwrap().is_empty());
        assert!(store.get("tech-main").unwrap().is_none());

        let mut p = AgentProfile::empty("tech-main");
        p.positioning = "Rust & DevTools".into();
        p.target_audience = "Developers".into();
        p.tone = "concise and technical".into();
        p.forbidden_words = vec!["震惊".into(), "标题党".into()];
        p.preferred_tags = vec!["Rust".into(), "开源".into()];
        p.cover_style = "minimal dark".into();
        let saved = store.save(p).unwrap();
        assert_eq!(saved.account, "tech-main");

        let loaded = store.get("tech-main").unwrap().expect("profile exists");
        assert_eq!(loaded.positioning, "Rust & DevTools");
        assert_eq!(loaded.forbidden_words, vec!["震惊", "标题党"]);
        assert_eq!(store.list().unwrap().len(), 1);

        // Path traversal must be rejected.
        assert!(store.get("../escape").is_err());
        assert!(store.delete("a/b").is_err());

        assert!(store.delete("tech-main").unwrap());
        assert!(!store.delete("tech-main").unwrap());
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn kb_add_search_and_remove_supports_chinese_and_english() {
        let dir = tempfile::tempdir().unwrap();
        let store = KbStore::new(dir.path());

        let e1 = store
            .add(
                "源码仓库在哪里？".into(),
                "项目源码开源在 GitHub biliup/biliup-rs，欢迎 Star。".into(),
                KbEntryKind::Faq,
                None,
                vec!["开源".into(), "github".into()],
            )
            .unwrap();
        let _e2 = store
            .add(
                "直播时间表".into(),
                "每周五晚上 8 点准时开播讲解 Rust。".into(),
                KbEntryKind::Fact,
                Some("tech-main".into()),
                vec!["直播".into()],
            )
            .unwrap();

        let hits_cn = store.search("源码开源", Some("tech-main"), None, 5).unwrap();
        assert_eq!(hits_cn.len(), 1);
        assert_eq!(hits_cn[0].entry.id, e1.id);

        // Account scoping excludes entries owned by another account, keeps global entries.
        let other_hits = store.search("直播时间", Some("other-acct"), None, 5).unwrap();
        assert!(other_hits.is_empty());

        let removed = store.remove(&e1.id).unwrap();
        assert!(removed.is_some());
        assert_eq!(store.list(None, None).unwrap().len(), 1);
    }

    #[test]
    fn approval_queue_lifecycle_and_audit_log() {
        let dir = tempfile::tempdir().unwrap();
        let queue = ApprovalQueue::new(dir.path());

        let item = queue
            .enqueue(NewApprovalRequest {
                kind: ApprovalKind::CommentReply,
                account: Some("default".into()),
                title: "Reply to viewer FAQ".into(),
                action: "comment.reply".into(),
                target: "BV1xx411c7mD#12345".into(),
                payload: json!({
                    "message": "Thanks!",
                    "SESSDATA": "top-secret-cookie"
                }),
                workflow_run_id: None,
            })
            .unwrap();
        assert_eq!(item.status, ApprovalStatus::Pending);
        // Secret field in payload must be redacted.
        assert_eq!(
            item.payload["SESSDATA"],
            crate::agent::protocol::REDACTED_VALUE
        );

        let pending = queue.list(ApprovalStatusFilter::Pending, None).unwrap();
        assert_eq!(pending.len(), 1);

        let approved = queue
            .approve(&item.id, Some("alice".into()), Some("LGTM".into()))
            .unwrap();
        assert_eq!(approved.status, ApprovalStatus::Approved);
        assert_eq!(approved.decided_by.as_deref(), Some("alice"));

        // Second decision must fail with CONFLICT.
        let err = queue.reject(&item.id, None, None).unwrap_err();
        assert_eq!(err.code, crate::agent_ext::error_codes::CONFLICT);

        let audit = queue.read_audit_log().unwrap();
        assert_eq!(audit.len(), 2);
        assert_eq!(audit[0].event, "enqueued");
        assert_eq!(audit[1].event, "approved");
        assert_eq!(audit[1].note.as_deref(), Some("LGTM"));
    }

    #[tokio::test]
    async fn context_pack_builds_without_llm_and_supports_optional_provider() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        ctx.account = Some("creator1".into());

        // Seed profile + KB
        let p_store = AgentProfileStore::new(dir.path());
        let mut p = AgentProfile::empty("creator1");
        p.tone = "warm and clear".into();
        p.forbidden_words = vec!["必看".into()];
        p_store.save(p).unwrap();

        let kb = KbStore::new(dir.path());
        kb.add(
            "软件下载地址".into(),
            "可以在 GitHub Release 页面下载最新版。".into(),
            KbEntryKind::Faq,
            None,
            vec!["下载".into()],
        )
        .unwrap();

        // 1. Offline context pack (no LLM)
        let (val, _) = run(
            AgentArgs {
                action: AgentSubcommand::ContextPack {
                    action: ContextPackSubcommand::Reply {
                        vid: Some("BV1test".into()),
                        rpid: Some(42),
                        target_user: Some("viewer".into()),
                        comment: Some("请问软件下载地址在哪里？".into()),
                        comments_json: None,
                        provider: OptionalProviderArgs::default(),
                    },
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(val["pack_type"], "reply");
        assert_eq!(val["profile"]["tone"], "warm and clear");
        assert_eq!(val["knowledge_base"].as_array().unwrap().len(), 1);
        assert!(val.get("draft_suggestion").is_none());

        // 2. Opt-in local mock OpenAI-compatible provider + save_approval
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"choices":[{"message":{"content":"{\"replies\":[{\"rpid\":42,\"reply_text\":\"在 GitHub Release 页面下载哦！\",\"confidence\":0.95}]}"}}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let (val2, _) = run(
            AgentArgs {
                action: AgentSubcommand::ContextPack {
                    action: ContextPackSubcommand::Reply {
                        vid: Some("BV1test".into()),
                        rpid: Some(42),
                        target_user: Some("viewer".into()),
                        comment: Some("请问软件下载地址在哪里？".into()),
                        comments_json: None,
                        provider: OptionalProviderArgs {
                            provider_url: Some(format!("http://{addr}/v1")),
                            model: Some("mock-model".into()),
                            api_key_env: "OPENAI_API_KEY".into(),
                            allow_private_provider: true,
                            save_approval: true,
                        },
                    },
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        server.await.unwrap();
        assert_eq!(
            val2["draft_suggestion"]["parsed"]["replies"][0]["rpid"],
            42
        );
        let apr_id = val2["approval_id"].as_str().expect("approval created");
        let queue = ApprovalQueue::new(dir.path());
        let saved = queue.get(apr_id).unwrap();
        assert_eq!(saved.kind, ApprovalKind::CommentReply);
        assert_eq!(saved.status, ApprovalStatus::Pending);
    }

    #[tokio::test]
    async fn context_pack_report_loads_local_snapshots_and_blocks_ssrf_provider() {
        let dir = tempfile::tempdir().unwrap();
        let snap_dir = dir.path().join("analytics").join("snapshots");
        std::fs::create_dir_all(&snap_dir).unwrap();
        std::fs::write(
            snap_dir.join("2026-12-20.json"),
            r#"{"followers": 12345, "views": 98765}"#,
        )
        .unwrap();

        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        let (val, _) = run(
            AgentArgs {
                action: AgentSubcommand::ContextPack {
                    action: ContextPackSubcommand::Report {
                        days: 30,
                        analytics_json: None,
                        provider: OptionalProviderArgs::default(),
                    },
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(val["pack_type"], "report");
        assert_eq!(val["input_data"]["window_days"], 30);
        assert_eq!(val["input_data"]["local_snapshots"][0]["followers"], 12345);

        // Private provider URL without --allow-private-provider must be blocked by SSRF check.
        let err = run(
            AgentArgs {
                action: AgentSubcommand::ContextPack {
                    action: ContextPackSubcommand::Topic {
                        topic: Some("Rust CLI".into()),
                        category: Some("technology".into()),
                        trending_json: None,
                        history_json: None,
                        provider: OptionalProviderArgs {
                            provider_url: Some("http://127.0.0.1:11434/v1".into()),
                            model: Some("llama3".into()),
                            api_key_env: "OPENAI_API_KEY".into(),
                            allow_private_provider: false,
                            save_approval: false,
                        },
                    },
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, crate::agent_ext::error_codes::PERMISSION_DENIED);
    }

    #[tokio::test]
    async fn agent_cli_read_only_and_confirmation_gates() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        ctx.read_only = true;

        let err = run(
            AgentArgs {
                action: AgentSubcommand::Profile {
                    action: ProfileSubcommand::Set {
                        account: "main".into(),
                        positioning: Some("Tech".into()),
                        audience: None,
                        tone: None,
                        forbidden_words: None,
                        preferred_tags: None,
                        cover_style: None,
                        guidelines: None,
                    },
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, crate::agent_ext::error_codes::READ_ONLY_MODE);

        ctx.read_only = false;
        run(
            AgentArgs {
                action: AgentSubcommand::Profile {
                    action: ProfileSubcommand::Set {
                        account: "main".into(),
                        positioning: Some("Tech".into()),
                        audience: None,
                        tone: Some("friendly".into()),
                        forbidden_words: None,
                        preferred_tags: None,
                        cover_style: None,
                        guidelines: None,
                    },
                },
            },
            &ctx,
        )
        .await
        .unwrap();

        // Non-interactive delete without --yes requires confirmation.
        ctx.no_interactive = true;
        ctx.yes = false;
        let del_err = run(
            AgentArgs {
                action: AgentSubcommand::Profile {
                    action: ProfileSubcommand::Delete {
                        account: "main".into(),
                    },
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert_eq!(
            del_err.code,
            crate::agent_ext::error_codes::CONFIRMATION_REQUIRED
        );

        ctx.yes = true;
        let (del_ok, _) = run(
            AgentArgs {
                action: AgentSubcommand::Profile {
                    action: ProfileSubcommand::Delete {
                        account: "main".into(),
                    },
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(del_ok["deleted"], true);

        // KB remove and approvals approve also enforce confirmation under --json without --yes!
        let kb = KbStore::new(dir.path());
        let entry = kb
            .add("FAQ".into(), "answer".into(), KbEntryKind::Faq, None, vec![])
            .unwrap();
        let queue = ApprovalQueue::new(dir.path());
        let apr = queue
            .enqueue(NewApprovalRequest {
                kind: ApprovalKind::CommentReply,
                account: None,
                title: "Reply".into(),
                action: "comment.reply".into(),
                target: "BV1xx#1".into(),
                payload: json!({}),
                workflow_run_id: None,
            })
            .unwrap();

        ctx.no_interactive = false;
        ctx.json = true;
        ctx.yes = false;

        let kb_err = run(
            AgentArgs {
                action: AgentSubcommand::Kb {
                    action: KbSubcommand::Remove {
                        id: entry.id.clone(),
                    },
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert_eq!(
            kb_err.code,
            crate::agent_ext::error_codes::CONFIRMATION_REQUIRED
        );

        let apr_err = run(
            AgentArgs {
                action: AgentSubcommand::Approvals {
                    action: ApprovalsSubcommand::Approve {
                        id: apr.id.clone(),
                        reviewer: None,
                        note: None,
                    },
                },
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert_eq!(
            apr_err.code,
            crate::agent_ext::error_codes::CONFIRMATION_REQUIRED
        );

        ctx.yes = true;
        let (kb_ok, _) = run(
            AgentArgs {
                action: AgentSubcommand::Kb {
                    action: KbSubcommand::Remove { id: entry.id },
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(kb_ok["removed"], true);

        let (apr_ok, _) = run(
            AgentArgs {
                action: AgentSubcommand::Approvals {
                    action: ApprovalsSubcommand::Approve {
                        id: apr.id,
                        reviewer: Some("tester".into()),
                        note: None,
                    },
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(apr_ok["status"], "approved");
    }
}
