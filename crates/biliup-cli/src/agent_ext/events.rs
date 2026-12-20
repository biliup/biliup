//! 2.12 Event Subscription & Local Event Bus (`biliup events ...`).
//!
//! Features:
//! - 17 canonical Bilibili / biliup lifecycle event types + custom event extensibility
//! - Standard JSON Lines event envelope: `{"id","type","timestamp","source","payload"}`
//! - Multi-source event collection: local `<config_dir>/events.jsonl`, SQLite derived activity
//!   events (`stream_sessions`, `segments`, `render_jobs`, `upload_observation_tasks`) and
//!   `vod_downloads`
//! - Real-time `events listen` with disk-space (`storage.low`), credential expiry (`auth.expired`),
//!   optional remote node polling (`node.offline`), and concurrent webhook POST delivery with
//!   strict SSRF private-network protection (`--allow-private-webhook` to opt in).

use crate::agent_ext::{
    AgentExtError, CommandOutput, ExtResult, ExtRuntimeContext, append_jsonl_line,
    build_safe_http_client_for_url, generate_id, glob_match, now_rfc3339, redact_json,
    validate_outbound_url,
};
use chrono::{DateTime, TimeZone, Utc};
use clap::{Args, Subcommand};
use futures::future::join_all;
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Canonical Event Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StandardEventType {
    #[serde(rename = "record.live_started")]
    RecordLiveStarted,
    #[serde(rename = "record.live_ended")]
    RecordLiveEnded,
    #[serde(rename = "record.started")]
    RecordStarted,
    #[serde(rename = "record.completed")]
    RecordCompleted,
    #[serde(rename = "record.failed")]
    RecordFailed,
    #[serde(rename = "download.completed")]
    DownloadCompleted,
    #[serde(rename = "download.failed")]
    DownloadFailed,
    #[serde(rename = "media.completed")]
    MediaCompleted,
    #[serde(rename = "video.submitted")]
    VideoSubmitted,
    #[serde(rename = "video.approved")]
    VideoApproved,
    #[serde(rename = "video.rejected")]
    VideoRejected,
    #[serde(rename = "comment.created")]
    CommentCreated,
    #[serde(rename = "reply.created")]
    ReplyCreated,
    #[serde(rename = "following.new_video")]
    FollowingNewVideo,
    #[serde(rename = "auth.expired")]
    AuthExpired,
    #[serde(rename = "node.offline")]
    NodeOffline,
    #[serde(rename = "storage.low")]
    StorageLow,
}

impl StandardEventType {
    pub const ALL: &'static [StandardEventType] = &[
        Self::RecordLiveStarted,
        Self::RecordLiveEnded,
        Self::RecordStarted,
        Self::RecordCompleted,
        Self::RecordFailed,
        Self::DownloadCompleted,
        Self::DownloadFailed,
        Self::MediaCompleted,
        Self::VideoSubmitted,
        Self::VideoApproved,
        Self::VideoRejected,
        Self::CommentCreated,
        Self::ReplyCreated,
        Self::FollowingNewVideo,
        Self::AuthExpired,
        Self::NodeOffline,
        Self::StorageLow,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RecordLiveStarted => "record.live_started",
            Self::RecordLiveEnded => "record.live_ended",
            Self::RecordStarted => "record.started",
            Self::RecordCompleted => "record.completed",
            Self::RecordFailed => "record.failed",
            Self::DownloadCompleted => "download.completed",
            Self::DownloadFailed => "download.failed",
            Self::MediaCompleted => "media.completed",
            Self::VideoSubmitted => "video.submitted",
            Self::VideoApproved => "video.approved",
            Self::VideoRejected => "video.rejected",
            Self::CommentCreated => "comment.created",
            Self::ReplyCreated => "reply.created",
            Self::FollowingNewVideo => "following.new_video",
            Self::AuthExpired => "auth.expired",
            Self::NodeOffline => "node.offline",
            Self::StorageLow => "storage.low",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::RecordLiveStarted => "Monitored streamer went live",
            Self::RecordLiveEnded => "Monitored streamer ended livestream",
            Self::RecordStarted => "Recording session started",
            Self::RecordCompleted => "Recording session or segment completed",
            Self::RecordFailed => "Recording or post-render task failed",
            Self::DownloadCompleted => "VOD download completed",
            Self::DownloadFailed => "VOD download failed",
            Self::MediaCompleted => "Media render/processing task completed",
            Self::VideoSubmitted => "Video submission recorded or succeeded",
            Self::VideoApproved => "Submitted video passed review",
            Self::VideoRejected => "Submitted video rejected or upload failed",
            Self::CommentCreated => "New comment received on a video",
            Self::ReplyCreated => "New reply received in comment inbox",
            Self::FollowingNewVideo => "Followed creator published a new video",
            Self::AuthExpired => "Bilibili account cookie or token expired",
            Self::NodeOffline => "Remote biliup server or Fleet node unreachable",
            Self::StorageLow => "Available recording disk space dropped below threshold",
        }
    }
}

impl fmt::Display for StandardEventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// CLI definitions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Args)]
pub struct EventsArgs {
    #[command(subcommand)]
    pub action: EventsSubcommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum EventsSubcommand {
    /// List recent events from local SQLite activity, VOD downloads, and events.jsonl
    List {
        /// Filter event types by exact name, prefix, or glob (e.g. record.*, *.failed)
        #[arg(long = "type", value_delimiter = ',')]
        event_types: Vec<String>,
        /// Maximum number of events to return
        #[arg(long, default_value = "50")]
        limit: usize,
        /// Only include events at or after this RFC3339 timestamp
        #[arg(long)]
        since: Option<String>,
    },
    /// Continuously monitor state changes, disk threshold, and credential expiry, emitting JSONL
    Listen {
        /// Filter event types (exact, prefix, or glob)
        #[arg(long = "type", value_delimiter = ',')]
        event_types: Vec<String>,
        /// Optional webhook URL(s) to receive concurrent HTTP POST pushes
        #[arg(long = "webhook")]
        webhooks: Vec<String>,
        /// Allow private/loopback webhook destinations (disabled by default for SSRF safety)
        #[arg(long)]
        allow_private_webhook: bool,
        /// Optional shared secret for X-Biliup-Signature-256 HMAC-SHA256 webhook header
        #[arg(long)]
        webhook_secret: Option<String>,
        /// Poll interval (e.g. 5s, 1m)
        #[arg(long, default_value = "5s")]
        interval: humantime::Duration,
        /// Minimum free disk space in MiB before emitting `storage.low` (0 disables check)
        #[arg(long, default_value = "1024")]
        min_free_mb: u64,
        /// Optional remote biliup server base URL to poll for status/activity
        #[arg(long)]
        remote_url: Option<String>,
        /// Run a single poll cycle and exit
        #[arg(long)]
        once: bool,
    },
    /// Emit a structured event into the local event bus (events.jsonl)
    Emit {
        /// Event type (e.g. record.completed or custom.my_event)
        event_type: String,
        /// Event source tag
        #[arg(long, default_value = "cli")]
        source: String,
        /// Optional JSON object payload
        #[arg(long, default_value = "{}")]
        payload: String,
    },
    /// List all canonical standard event types
    Types,
}

// ---------------------------------------------------------------------------
// Event Envelope & Filtering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventEnvelope {
    pub id: String,
    #[serde(rename = "type")]
    pub event_type: String,
    pub timestamp: String,
    pub source: String,
    pub payload: Value,
}

impl EventEnvelope {
    pub fn new(
        event_type: impl Into<String>,
        source: impl Into<String>,
        payload: Value,
    ) -> Self {
        Self {
            id: generate_id("evt"),
            event_type: event_type.into(),
            timestamp: now_rfc3339(),
            source: source.into(),
            payload: redact_json(&payload),
        }
    }

    pub fn with_id_and_ts(
        id: impl Into<String>,
        event_type: impl Into<String>,
        timestamp: impl Into<String>,
        source: impl Into<String>,
        payload: Value,
    ) -> Self {
        Self {
            id: id.into(),
            event_type: event_type.into(),
            timestamp: timestamp.into(),
            source: source.into(),
            payload: redact_json(&payload),
        }
    }

    /// Serializes this event as a single-line JSONL record (guaranteed no embedded newlines).
    pub fn to_jsonl_line(&self) -> ExtResult<String> {
        let line = serde_json::to_string(self)
            .map_err(|e| AgentExtError::internal(format!("failed to serialize event: {e}")))?;
        Ok(line.replace(['\r', '\n'], " "))
    }
}

/// Filter supporting exact names, domain prefixes (`record` / `record.`), and globs (`record.*`, `*.failed`).
#[derive(Debug, Clone, Default)]
pub struct EventFilter {
    patterns: Vec<String>,
}

impl EventFilter {
    pub fn new(patterns: Vec<String>) -> Self {
        let cleaned = patterns
            .into_iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        Self { patterns: cleaned }
    }

    pub fn matches(&self, event_type: &str) -> bool {
        if self.patterns.is_empty() {
            return true;
        }
        self.patterns.iter().any(|pat| {
            if pat.contains('*') || pat.contains('?') {
                glob_match(pat, event_type)
            } else if pat.ends_with('.') {
                event_type.starts_with(pat)
            } else if !pat.contains('.') {
                event_type == pat || event_type.starts_with(&format!("{pat}."))
            } else {
                event_type == pat
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Local Event Bus (`<config_dir>/events.jsonl`)
// ---------------------------------------------------------------------------

pub struct EventBus {
    jsonl_path: PathBuf,
}

impl EventBus {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            jsonl_path: config_dir.join("events.jsonl"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.jsonl_path
    }

    pub fn append(&self, event: &EventEnvelope) -> ExtResult<()> {
        let line = event.to_jsonl_line()?;
        append_jsonl_line(&self.jsonl_path, &line, true)
    }

    pub fn read_all(&self) -> ExtResult<Vec<EventEnvelope>> {
        if !self.jsonl_path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(&self.jsonl_path).map_err(|e| {
            AgentExtError::internal(format!(
                "failed to read event bus '{}': {e}",
                self.jsonl_path.display()
            ))
        })?;
        let mut events = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(evt) = serde_json::from_str::<EventEnvelope>(trimmed) {
                events.push(evt);
            }
        }
        Ok(events)
    }
}

// ---------------------------------------------------------------------------
// SQLite & System Event Collectors
// ---------------------------------------------------------------------------

fn ms_to_rfc3339(ts_ms: i64) -> String {
    Utc.timestamp_millis_opt(ts_ms)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Collects derived activity events and VOD download events from an existing SQLite DB
/// without creating or modifying the database file.
pub async fn collect_sqlite_events(db_path: &Path, limit: usize) -> Vec<EventEnvelope> {
    if !db_path.is_file() {
        return Vec::new();
    }
    let opts = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(false)
        .read_only(true);
    let Ok(pool) = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
    else {
        return Vec::new();
    };

    let lim = (limit.max(1) as i64).min(500);
    let mut events = Vec::new();

    // 1. stream_sessions -> record.started / record.completed
    if let Ok(rows) = sqlx::query(
        "SELECT id, name, url, title, started_at, ended_at FROM stream_sessions \
         WHERE kind = 'source' ORDER BY COALESCE(ended_at, started_at, id) DESC LIMIT ?",
    )
    .bind(lim)
    .fetch_all(&pool)
    .await
    {
        for row in rows {
            let id: i64 = row.try_get("id").unwrap_or_default();
            let name: String = row.try_get("name").unwrap_or_default();
            let url: String = row.try_get("url").unwrap_or_default();
            let title: String = row.try_get("title").unwrap_or_default();
            let started_at: Option<i64> = row.try_get("started_at").ok().flatten();
            let ended_at: Option<i64> = row.try_get("ended_at").ok().flatten();

            if let Some(ts) = started_at
                && ts > 0
            {
                events.push(EventEnvelope::with_id_and_ts(
                    format!("sqlite:session_start:{id}"),
                    StandardEventType::RecordStarted.as_str(),
                    ms_to_rfc3339(ts),
                    "sqlite:stream_sessions",
                    json!({ "session_id": id, "name": name, "url": url, "title": title }),
                ));
            }
            if let Some(ts) = ended_at
                && ts > 0
            {
                events.push(EventEnvelope::with_id_and_ts(
                    format!("sqlite:session_end:{id}"),
                    StandardEventType::RecordCompleted.as_str(),
                    ms_to_rfc3339(ts),
                    "sqlite:stream_sessions",
                    json!({ "session_id": id, "name": name, "url": url, "title": title }),
                ));
            }
        }
    }

    // 2. render_jobs -> media.completed / record.failed
    if let Ok(rows) = sqlx::query(
        "SELECT id, session_id, state, output_path, error, COALESCE(finished_at, updated_at) AS ts \
         FROM render_jobs WHERE state IN ('ready', 'failed') ORDER BY ts DESC LIMIT ?",
    )
    .bind(lim)
    .fetch_all(&pool)
    .await
    {
        for row in rows {
            let id: i64 = row.try_get("id").unwrap_or_default();
            let session_id: i64 = row.try_get("session_id").unwrap_or_default();
            let state: String = row.try_get("state").unwrap_or_default();
            let output_path: Option<String> = row.try_get("output_path").ok().flatten();
            let error: Option<String> = row.try_get("error").ok().flatten();
            let ts: i64 = row.try_get("ts").unwrap_or_default();
            let etype = if state == "ready" {
                StandardEventType::MediaCompleted.as_str()
            } else {
                StandardEventType::RecordFailed.as_str()
            };
            events.push(EventEnvelope::with_id_and_ts(
                format!("sqlite:render:{id}:{state}"),
                etype,
                ms_to_rfc3339(ts),
                "sqlite:render_jobs",
                json!({
                    "job_id": id,
                    "session_id": session_id,
                    "state": state,
                    "output_path": output_path,
                    "error": error,
                }),
            ));
        }
    }

    // 3. upload_observation_tasks -> video.submitted / video.rejected
    if let Ok(rows) = sqlx::query(
        "SELECT id, state, updated_at, snapshot FROM upload_observation_tasks \
         WHERE state IN ('succeeded', 'partial', 'failed') ORDER BY updated_at DESC LIMIT ?",
    )
    .bind(lim)
    .fetch_all(&pool)
    .await
    {
        for row in rows {
            let id: String = row.try_get("id").unwrap_or_default();
            let state: String = row.try_get("state").unwrap_or_default();
            let ts: i64 = row.try_get("updated_at").unwrap_or_default();
            let snap_raw: String = row.try_get("snapshot").unwrap_or_default();
            let snap: Value = serde_json::from_str(&snap_raw).unwrap_or(Value::Null);
            let etype = if state == "failed" {
                StandardEventType::VideoRejected.as_str()
            } else {
                StandardEventType::VideoSubmitted.as_str()
            };
            events.push(EventEnvelope::with_id_and_ts(
                format!("sqlite:upload:{id}:{state}"),
                etype,
                ms_to_rfc3339(ts),
                "sqlite:upload_observation_tasks",
                json!({
                    "task_id": id,
                    "state": state,
                    "title": snap.get("title"),
                    "session_id": snap.get("session_id"),
                }),
            ));
        }
    }

    // 4. vod_downloads -> download.completed / download.failed
    if let Ok(rows) = sqlx::query(
        "SELECT id, url, platform, title, status, output_path, error, COALESCE(completed_at, updated_at) AS ts \
         FROM vod_downloads WHERE status IN ('completed', 'failed') ORDER BY id DESC LIMIT ?",
    )
    .bind(lim)
    .fetch_all(&pool)
    .await
    {
        for row in rows {
            let id: i64 = row.try_get("id").unwrap_or_default();
            let url: String = row.try_get("url").unwrap_or_default();
            let platform: String = row.try_get("platform").unwrap_or_default();
            let title: String = row.try_get("title").unwrap_or_default();
            let status: String = row.try_get("status").unwrap_or_default();
            let output_path: Option<String> = row.try_get("output_path").ok().flatten();
            let error: Option<String> = row.try_get("error").ok().flatten();
            let ts: String = row
                .try_get("ts")
                .unwrap_or_else(|_| now_rfc3339());
            let etype = if status == "completed" {
                StandardEventType::DownloadCompleted.as_str()
            } else {
                StandardEventType::DownloadFailed.as_str()
            };
            events.push(EventEnvelope::with_id_and_ts(
                format!("sqlite:vod:{id}:{status}"),
                etype,
                ts,
                "sqlite:vod_downloads",
                json!({
                    "download_id": id,
                    "platform": platform,
                    "title": title,
                    "url": url,
                    "status": status,
                    "output_path": output_path,
                    "error": error,
                }),
            ));
        }
    }

    pool.close().await;
    events
}

/// Inspects a cookie file (`cookies.json` or `accounts/<name>.json`) and emits `auth.expired`
/// if key auth cookies (`SESSDATA` / `bili_jct`) have passed `now_unix_secs`.
pub fn check_cookie_file_expiry(
    cookie_path: &Path,
    now_unix_secs: i64,
) -> Option<EventEnvelope> {
    if !cookie_path.is_file() {
        return None;
    }
    let raw = std::fs::read_to_string(cookie_path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let cookies = val.pointer("/cookie_info/cookies")?.as_array()?;
    let mut expired_names = Vec::new();
    let mut earliest_expiry: Option<i64> = None;

    for cookie in cookies {
        let name = cookie.get("name").and_then(Value::as_str).unwrap_or("");
        if !matches!(name, "SESSDATA" | "bili_jct" | "DedeUserID") {
            continue;
        }
        if let Some(exp) = cookie.get("expires").and_then(Value::as_i64)
            && exp > 0
            && exp <= now_unix_secs
        {
            expired_names.push(name.to_string());
            earliest_expiry = Some(earliest_expiry.map_or(exp, |e| e.min(exp)));
        }
    }

    if expired_names.is_empty() {
        return None;
    }
    let label = cookie_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("cookies.json");
    let exp_ts = earliest_expiry.unwrap_or(now_unix_secs);
    Some(EventEnvelope::with_id_and_ts(
        format!("monitor:auth_expired:{label}:{exp_ts}"),
        StandardEventType::AuthExpired.as_str(),
        now_rfc3339(),
        "monitor:credentials",
        json!({
            "credential_file": label,
            "expired_fields": expired_names,
            "expired_at_unix": exp_ts,
        }),
    ))
}

/// Checks available disk space at `dir` against `min_free_bytes` and emits `storage.low` if under threshold.
pub fn check_storage_threshold(
    dir: &Path,
    min_free_bytes: u64,
    available_bytes_override: Option<u64>,
) -> Option<EventEnvelope> {
    if min_free_bytes == 0 {
        return None;
    }
    let available = available_bytes_override.or_else(|| disk_available_bytes(dir).ok())?;
    if available >= min_free_bytes {
        return None;
    }
    // Bucket ID per minute to avoid spamming identical alerts every second.
    let minute_bucket = Utc::now().timestamp() / 60;
    Some(EventEnvelope::with_id_and_ts(
        format!("monitor:storage_low:{minute_bucket}"),
        StandardEventType::StorageLow.as_str(),
        now_rfc3339(),
        "monitor:storage",
        json!({
            "path": dir.display().to_string(),
            "available_bytes": available,
            "threshold_bytes": min_free_bytes,
            "available_mb": available / (1024 * 1024),
            "threshold_mb": min_free_bytes / (1024 * 1024),
        }),
    ))
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
pub fn disk_available_bytes(path: &Path) -> std::io::Result<u64> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let stat = unsafe { stat.assume_init() };
    let block = if stat.f_frsize != 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    Ok(block.saturating_mul(stat.f_bavail as u64))
}

#[cfg(windows)]
pub fn disk_available_bytes(path: &Path) -> std::io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if !matches!(wide.last(), Some(&c) if c == u16::from(b'\\') || c == u16::from(b'/')) {
        wide.push(u16::from(b'\\'));
    }
    wide.push(0);
    let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(not(any(unix, windows)))]
pub fn disk_available_bytes(_path: &Path) -> std::io::Result<u64> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// Computes `sha256=<hex>` HMAC signature for webhook payloads.
pub fn compute_webhook_signature(secret: &str, body: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, body);
    let mut hex = String::with_capacity(tag.as_ref().len() * 2 + 7);
    hex.push_str("sha256=");
    for b in tag.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookDeliveryResult {
    pub url: String,
    pub event_id: String,
    pub ok: bool,
    pub status_code: Option<u16>,
    pub error: Option<String>,
}

/// Concurrently dispatches an event to all validated webhook URLs.
pub async fn dispatch_webhooks(
    webhooks: &[String],
    allow_private: bool,
    secret: Option<&str>,
    event: &EventEnvelope,
) -> Vec<WebhookDeliveryResult> {
    if webhooks.is_empty() {
        return Vec::new();
    }
    let body = match serde_json::to_vec(event) {
        Ok(b) => b,
        Err(e) => {
            return webhooks
                .iter()
                .map(|u| WebhookDeliveryResult {
                    url: u.clone(),
                    event_id: event.id.clone(),
                    ok: false,
                    status_code: None,
                    error: Some(format!("serialization error: {e}")),
                })
                .collect();
        }
    };
    let sig = secret.map(|s| compute_webhook_signature(s, &body));

    let futs = webhooks.iter().map(|url| {
        let body = body.clone();
        let sig = sig.clone();
        let url = url.clone();
        let event_id = event.id.clone();
        let event_type = event.event_type.clone();
        async move {
            let (validated_url, addrs) = match validate_outbound_url(&url, allow_private).await {
                Ok(v) => v,
                Err(err) => {
                    return WebhookDeliveryResult {
                        url,
                        event_id,
                        ok: false,
                        status_code: None,
                        error: Some(err.message),
                    };
                }
            };
            let client = match build_safe_http_client_for_url(
                &validated_url,
                &addrs,
                Duration::from_secs(10),
            ) {
                Ok(c) => c,
                Err(err) => {
                    return WebhookDeliveryResult {
                        url,
                        event_id,
                        ok: false,
                        status_code: None,
                        error: Some(err.message),
                    };
                }
            };
            let mut req = client
                .post(validated_url)
                .header("Content-Type", "application/json")
                .header("X-Biliup-Event-Id", &event_id)
                .header("X-Biliup-Event-Type", &event_type)
                .body(body);
            if let Some(s) = sig {
                req = req.header("X-Biliup-Signature-256", s);
            }
            match req.send().await {
                Ok(resp) => {
                    let code = resp.status().as_u16();
                    let ok = resp.status().is_success();
                    WebhookDeliveryResult {
                        url,
                        event_id,
                        ok,
                        status_code: Some(code),
                        error: (!ok).then(|| format!("HTTP {code}")),
                    }
                }
                Err(e) => WebhookDeliveryResult {
                    url,
                    event_id,
                    ok: false,
                    status_code: None,
                    error: Some(e.without_url().to_string()),
                },
            }
        }
    });

    join_all(futs).await
}

/// Polls all sources once, merges and deduplicates events.
pub async fn poll_all_events(
    ctx: &ExtRuntimeContext,
    min_free_mb: u64,
    remote_url: Option<&str>,
    allow_private_remote: bool,
    limit: usize,
) -> Vec<EventEnvelope> {
    let mut collected = Vec::new();

    // 1. Local JSONL bus
    let bus = EventBus::new(&ctx.config_dir);
    if let Ok(bus_events) = bus.read_all() {
        collected.extend(bus_events);
    }

    // 2. Local SQLite derived activity + VOD downloads
    collected.extend(collect_sqlite_events(&ctx.sqlite_db_path(), limit).await);

    // 3. Disk threshold monitor
    if let Some(evt) = check_storage_threshold(
        &ctx.work_dir,
        min_free_mb.saturating_mul(1024 * 1024),
        None,
    ) {
        collected.push(evt);
    }

    // 4. Credential expiry monitor
    let now_unix = Utc::now().timestamp();
    if let Some(evt) = check_cookie_file_expiry(&ctx.user_cookie, now_unix) {
        collected.push(evt);
    }
    let accounts_dir = ctx.config_dir.join("accounts");
    if let Ok(entries) = std::fs::read_dir(&accounts_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) == Some("json")
                && let Some(evt) = check_cookie_file_expiry(&p, now_unix)
            {
                collected.push(evt);
            }
        }
    }

    // 5. Optional remote biliup server poll (detects node.offline)
    if let Some(base) = remote_url
        && let Ok((validated_base, addrs)) = validate_outbound_url(base, allow_private_remote).await
        && let Ok(client) =
            build_safe_http_client_for_url(&validated_base, &addrs, Duration::from_secs(5))
    {
        let status_url = format!("{}/v1/status", base.trim_end_matches('/'));
        match client.get(&status_url).send().await {
            Ok(resp) if resp.status().is_success() => {}
            other => {
                let minute_bucket = Utc::now().timestamp() / 60;
                let detail = match other {
                    Ok(r) => format!("HTTP {}", r.status().as_u16()),
                    Err(e) => e.without_url().to_string(),
                };
                collected.push(EventEnvelope::with_id_and_ts(
                    format!("monitor:node_offline:{base}:{minute_bucket}"),
                    StandardEventType::NodeOffline.as_str(),
                    now_rfc3339(),
                    "monitor:remote",
                    json!({ "remote_url": base, "reason": detail }),
                ));
            }
        }
    }

    // Deduplicate by ID while keeping newest timestamp first.
    let mut seen = HashSet::new();
    collected.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| b.id.cmp(&a.id)));
    collected.retain(|e| seen.insert(e.id.clone()));
    collected
}

#[derive(Debug, Clone)]
pub struct ListenOptions {
    pub event_types: Vec<String>,
    pub webhooks: Vec<String>,
    pub allow_private_webhook: bool,
    pub webhook_secret: Option<String>,
    pub interval: Duration,
    pub min_free_mb: u64,
    pub remote_url: Option<String>,
    pub once: bool,
}

/// Runs the event listener writing JSON Lines to `writer`, returning all emitted events.
pub async fn listen_to_writer<W: AsyncWrite + Unpin>(
    ctx: &ExtRuntimeContext,
    opts: &ListenOptions,
    mut writer: W,
    cancel: CancellationToken,
) -> ExtResult<Vec<EventEnvelope>> {
    // Upfront SSRF check on every configured webhook URL!
    for url in &opts.webhooks {
        validate_outbound_url(url, opts.allow_private_webhook).await?;
    }

    let filter = EventFilter::new(opts.event_types.clone());
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut emitted = Vec::new();
    let mut ticker = tokio::time::interval(opts.interval.max(Duration::from_millis(50)));

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => {
                let mut batch = poll_all_events(
                    ctx,
                    opts.min_free_mb,
                    opts.remote_url.as_deref(),
                    opts.allow_private_webhook,
                    200,
                )
                .await;
                // Emit chronologically oldest-to-newest within a poll batch.
                batch.reverse();
                for event in batch {
                    if !filter.matches(&event.event_type) {
                        continue;
                    }
                    if !seen_ids.insert(event.id.clone()) {
                        continue;
                    }
                    let line = event.to_jsonl_line()?;
                    writer
                        .write_all(format!("{line}\n").as_bytes())
                        .await
                        .map_err(|e| AgentExtError::internal(format!("failed to write JSONL event: {e}")))?;
                    writer
                        .flush()
                        .await
                        .map_err(|e| AgentExtError::internal(format!("failed to flush JSONL output: {e}")))?;

                    if !opts.webhooks.is_empty() {
                        let results = dispatch_webhooks(
                            &opts.webhooks,
                            opts.allow_private_webhook,
                            opts.webhook_secret.as_deref(),
                            &event,
                        )
                        .await;
                        for r in results {
                            if !r.ok {
                                tracing::warn!(
                                    webhook = %r.url,
                                    event_id = %r.event_id,
                                    error = ?r.error,
                                    "webhook delivery failed"
                                );
                            }
                        }
                    }
                    emitted.push(event);
                }
                if opts.once {
                    break;
                }
            }
        }
    }

    Ok(emitted)
}

// ---------------------------------------------------------------------------
// Command dispatcher
// ---------------------------------------------------------------------------

pub async fn run(args: EventsArgs, ctx: &ExtRuntimeContext) -> ExtResult<CommandOutput> {
    match args.action {
        EventsSubcommand::List {
            event_types,
            limit,
            since,
        } => {
            let since_dt = match since.as_deref() {
                Some(raw) => Some(DateTime::parse_from_rfc3339(raw).map_err(|e| {
                    AgentExtError::invalid_argument(format!(
                        "invalid --since RFC3339 timestamp '{raw}': {e}"
                    ))
                })?),
                None => None,
            };
            let filter = EventFilter::new(event_types);
            let mut events = poll_all_events(ctx, 0, None, false, limit.saturating_mul(2).max(50)).await;
            events.retain(|e| {
                if !filter.matches(&e.event_type) {
                    return false;
                }
                if let Some(ref threshold) = since_dt {
                    match DateTime::parse_from_rfc3339(&e.timestamp) {
                        Ok(ts) if ts >= *threshold => {}
                        _ => return false,
                    }
                }
                true
            });
            events.truncate(limit);

            let human = if events.is_empty() {
                "No matching events found.".to_string()
            } else {
                events
                    .iter()
                    .map(|e| format!("{} [{}] ({}) {}", e.timestamp, e.event_type, e.source, e.id))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok((
                json!({ "events": events, "total": events.len() }),
                human,
            ))
        }
        EventsSubcommand::Listen {
            event_types,
            webhooks,
            allow_private_webhook,
            webhook_secret,
            interval,
            min_free_mb,
            remote_url,
            once,
        } => {
            let opts = ListenOptions {
                event_types,
                webhooks,
                allow_private_webhook,
                webhook_secret,
                interval: interval.into(),
                min_free_mb,
                remote_url,
                once,
            };
            let cancel = CancellationToken::new();
            let cancel_sig = cancel.clone();
            let sig_task = tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                cancel_sig.cancel();
            });
            let stdout = tokio::io::stdout();
            let emitted = listen_to_writer(ctx, &opts, stdout, cancel).await?;
            sig_task.abort();
            Ok((
                json!({ "emitted": emitted.len(), "events": emitted }),
                format!("Emitted {} event(s).", emitted.len()),
            ))
        }
        EventsSubcommand::Emit {
            event_type,
            source,
            payload,
        } => {
            ctx.check_write_allowed("events emit")?;
            if event_type.trim().is_empty() {
                return Err(AgentExtError::invalid_argument("event_type cannot be empty"));
            }
            let payload_val: Value = serde_json::from_str(&payload).map_err(|e| {
                AgentExtError::invalid_argument(format!("invalid --payload JSON: {e}"))
            })?;
            let event = EventEnvelope::new(event_type.trim(), source, payload_val);
            if ctx.dry_run {
                return Ok((
                    json!({ "dry_run": true, "event": event }),
                    format!("[dry-run] Would emit event '{}' ({}).", event.event_type, event.id),
                ));
            }
            let bus = EventBus::new(&ctx.config_dir);
            bus.append(&event)?;
            Ok((
                serde_json::to_value(&event).unwrap_or(Value::Null),
                format!("Emitted event '{}' ({}).", event.event_type, event.id),
            ))
        }
        EventsSubcommand::Types => {
            let types: Vec<Value> = StandardEventType::ALL
                .iter()
                .map(|t| {
                    json!({
                        "type": t.as_str(),
                        "description": t.description(),
                    })
                })
                .collect();
            let human = StandardEventType::ALL
                .iter()
                .map(|t| format!("- {:<24} {}", t.as_str(), t.description()))
                .collect::<Vec<_>>()
                .join("\n");
            Ok((json!({ "types": types, "total": types.len() }), human))
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn event_filter_supports_exact_prefix_and_glob() {
        let f_all = EventFilter::new(vec![]);
        assert!(f_all.matches("record.completed"));

        let f_glob = EventFilter::new(vec!["record.*".into(), "*.failed".into()]);
        assert!(f_glob.matches("record.live_started"));
        assert!(f_glob.matches("download.failed"));
        assert!(!f_glob.matches("download.completed"));

        let f_prefix = EventFilter::new(vec!["video".into()]);
        assert!(f_prefix.matches("video.submitted"));
        assert!(f_prefix.matches("video.rejected"));
        assert!(!f_prefix.matches("media.completed"));
    }

    #[test]
    fn event_envelope_serializes_single_line_jsonl_with_redaction() {
        let evt = EventEnvelope::new(
            StandardEventType::VideoSubmitted.as_str(),
            "test",
            json!({
                "bvid": "BV1xx",
                "note": "line1\nline2",
                "SESSDATA": "secret-token"
            }),
        );
        let line = evt.to_jsonl_line().unwrap();
        assert!(!line.contains('\n'));
        assert!(!line.contains("secret-token"));
        let parsed: EventEnvelope = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed.event_type, "video.submitted");
        assert_eq!(
            parsed.payload["SESSDATA"],
            crate::agent::protocol::REDACTED_VALUE
        );
        assert_eq!(parsed.payload["bvid"], "BV1xx");
    }

    #[test]
    fn monitors_detect_expired_cookies_and_low_storage() {
        let dir = tempfile::tempdir().unwrap();
        let cookie_path = dir.path().join("cookies.json");
        std::fs::write(
            &cookie_path,
            r#"{
              "cookie_info": {
                "cookies": [
                  {"name": "SESSDATA", "value": "abc", "expires": 1700000000},
                  {"name": "bili_jct", "value": "def", "expires": 1900000000}
                ]
              }
            }"#,
        )
        .unwrap();

        assert!(check_cookie_file_expiry(&cookie_path, 1699999999).is_none());
        let expired = check_cookie_file_expiry(&cookie_path, 1700000001).expect("should emit auth.expired");
        assert_eq!(expired.event_type, "auth.expired");
        assert_eq!(expired.payload["expired_fields"], json!(["SESSDATA"]));

        // Storage threshold check
        assert!(check_storage_threshold(dir.path(), 1024, Some(2048)).is_none());
        let low = check_storage_threshold(dir.path(), 1024 * 1024 * 1024, Some(100 * 1024 * 1024))
            .expect("should emit storage.low");
        assert_eq!(low.event_type, "storage.low");
    }

    #[tokio::test]
    async fn sqlite_collector_reads_sessions_and_vod_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("data.sqlite3");
        let pool = ConnectionManager::new_pool(db_path.to_str().unwrap())
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO stream_sessions(name, url, title, date, live_cover_path, started_at, ended_at, kind) \
             VALUES('streamerA', 'https://live.bilibili.com/1', 'Live Show', '2026-12-20', '', 1766200000000, 1766203600000, 'source')",
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO vod_downloads(url, platform, title, format_id, format_label, status, created_at, updated_at, completed_at) \
             VALUES('https://www.bilibili.com/video/BV1test', 'bilibili', 'Demo VOD', '80', '1080P', 'completed', '2026-12-20T00:00:00Z', '2026-12-20T00:01:00Z', '2026-12-20T00:01:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let events = collect_sqlite_events(&db_path, 20).await;
        let types: HashSet<&str> = events.iter().map(|e| e.event_type.as_str()).collect();
        assert!(types.contains("record.started"));
        assert!(types.contains("record.completed"));
        assert!(types.contains("download.completed"));
    }

    #[tokio::test]
    async fn listen_blocks_ssrf_webhook_by_default_and_delivers_when_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());
        let bus = EventBus::new(dir.path());
        bus.append(&EventEnvelope::new(
            StandardEventType::DownloadCompleted.as_str(),
            "test",
            json!({ "title": "clip.mp4" }),
        ))
        .unwrap();

        // 1. Loopback webhook MUST be rejected when allow_private_webhook = false.
        let blocked_opts = ListenOptions {
            event_types: vec!["download.*".into()],
            webhooks: vec!["http://127.0.0.1:9999/hook".into()],
            allow_private_webhook: false,
            webhook_secret: None,
            interval: Duration::from_millis(50),
            min_free_mb: 0,
            remote_url: None,
            once: true,
        };
        let err = listen_to_writer(&ctx, &blocked_opts, Vec::<u8>::new(), CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err.code, crate::agent_ext::error_codes::PERMISSION_DENIED);

        // 2. With allow_private_webhook = true, delivers concurrently with HMAC signature.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
            req_text
        });

        let allowed_opts = ListenOptions {
            event_types: vec!["download.*".into()],
            webhooks: vec![format!("http://{addr}/hook")],
            allow_private_webhook: true,
            webhook_secret: Some("my-secret".into()),
            interval: Duration::from_millis(50),
            min_free_mb: 0,
            remote_url: None,
            once: true,
        };
        let mut out_buf = Vec::<u8>::new();
        let emitted = listen_to_writer(&ctx, &allowed_opts, &mut out_buf, CancellationToken::new())
            .await
            .unwrap();
        let received_req = srv.await.unwrap();

        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].event_type, "download.completed");
        let jsonl_str = String::from_utf8(out_buf).unwrap();
        assert_eq!(jsonl_str.lines().count(), 1);
        let lower_req = received_req.to_ascii_lowercase();
        assert!(lower_req.contains("x-biliup-event-type: download.completed"));
        assert!(lower_req.contains("x-biliup-signature-256: sha256="));
    }

    #[tokio::test]
    async fn events_cli_types_emit_and_list_with_filters() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExtRuntimeContext::with_dirs(dir.path(), dir.path());

        let (types_val, _) = run(
            EventsArgs {
                action: EventsSubcommand::Types,
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(types_val["total"], 17);

        run(
            EventsArgs {
                action: EventsSubcommand::Emit {
                    event_type: "comment.created".into(),
                    source: "unit-test".into(),
                    payload: r#"{"vid":"BV1abc","rpid":100}"#.into(),
                },
            },
            &ctx,
        )
        .await
        .unwrap();

        let (list_val, _) = run(
            EventsArgs {
                action: EventsSubcommand::List {
                    event_types: vec!["comment.*".into()],
                    limit: 10,
                    since: None,
                },
            },
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(list_val["total"], 1);
        assert_eq!(list_val["events"][0]["type"], "comment.created");
        assert_eq!(list_val["events"][0]["payload"]["vid"], "BV1abc");
    }
}
