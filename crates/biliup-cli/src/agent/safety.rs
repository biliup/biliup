//! Non-interactive safety gates (`--read-only`, `--dry-run`, `--yes`, `--no-interactive`),
//! command timeout wrapper, and anti-duplicate submission idempotency ledger
//! (Issue #1963, Part 1.5).

use crate::agent::context::{GlobalAgentFlags, atomic_write_private_file};
use crate::agent::error::{AgentError, AgentResult};
use crate::agent::protocol::{redact_str, redact_value};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::future::Future;
use std::io::{IsTerminal, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Idempotency ledger filename inside `<config_home>`.
pub const IDEMPOTENCY_LEDGER_FILENAME: &str = "idempotency.json";

/// Default retention window for anti-duplicate submission records (7 days).
pub const DEFAULT_IDEMPOTENCY_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Files up to 16 MiB are fully SHA-256 hashed; larger media files use a fast
/// head+middle+tail+size cryptographic fingerprint so multi-GB videos remain instant.
const FULL_HASH_MAX_BYTES: u64 = 16 * 1024 * 1024;
const SAMPLE_WINDOW_BYTES: usize = 1024 * 1024;

/// Standardized preview payload returned when `--dry-run` is active.
/// Strictly matches `{"dry_run":true,"action":...,"target":...,"params":...,"effects":...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DryRunPreview {
    pub dry_run: bool,
    pub action: String,
    pub target: String,
    pub params: Value,
    pub effects: Vec<String>,
}

impl DryRunPreview {
    pub fn new(
        action: impl Into<String>,
        target: impl Into<String>,
        params: Value,
        effects: Vec<String>,
    ) -> Self {
        Self {
            dry_run: true,
            action: redact_str(&action.into()),
            target: redact_str(&target.into()),
            params: redact_value(params),
            effects: effects.into_iter().map(|e| redact_str(&e)).collect(),
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| {
            json!({
                "dry_run": true,
                "action": self.action,
                "target": self.target,
                "params": self.params,
                "effects": self.effects,
            })
        })
    }

    pub fn render_human(&self) -> String {
        let mut lines = vec![
            format!("[DRY-RUN] Action: {}", self.action),
            format!("Target: {}", self.target),
        ];
        if !self.effects.is_empty() {
            lines.push("Planned effects:".to_string());
            for effect in &self.effects {
                lines.push(format!("  - {effect}"));
            }
        }
        lines.push("No changes were made. Re-run without --dry-run to apply.".to_string());
        lines.join("\n")
    }
}

/// Description of a mutating operation evaluated by [`check_write_gate`].
#[derive(Debug, Clone)]
pub struct WriteActionSpec {
    pub action: String,
    pub target: String,
    pub params: Value,
    pub effects: Vec<String>,
    pub high_risk: bool,
}

impl WriteActionSpec {
    pub fn new(action: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            action: action.into(),
            target: target.into(),
            params: json!({}),
            effects: Vec::new(),
            high_risk: false,
        }
    }

    pub fn with_params(mut self, params: Value) -> Self {
        self.params = params;
        self
    }

    pub fn with_effect(mut self, effect: impl Into<String>) -> Self {
        self.effects.push(effect.into());
        self
    }

    pub fn with_effects(mut self, effects: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.effects.extend(effects.into_iter().map(Into::into));
        self
    }

    pub fn high_risk(mut self, high_risk: bool) -> Self {
        self.high_risk = high_risk;
        self
    }
}

/// Result of passing through [`check_write_gate`].
#[derive(Debug, Clone, PartialEq)]
pub enum WriteGateOutcome {
    /// Caller may proceed with the real mutating operation.
    Proceed,
    /// `--dry-run` is active; caller must return the preview without performing side effects.
    DryRun(DryRunPreview),
}

/// Enforces global write safety rules (`--read-only`, `--dry-run`, `--no-interactive`, `--yes`).
///
/// Order of evaluation:
/// 1. `--read-only` always rejects with `ErrorCode::ReadOnlyMode`.
/// 2. `--dry-run` short-circuits and returns a redacted `DryRunPreview` without mutating state.
/// 3. High-risk operations without `--yes`:
///    - If `--no-interactive`, stdin is not a TTY, or machine output (`--json`/`--jsonl`) is active,
///      immediately returns `ErrorCode::ConfirmationRequired` without blocking on stdin.
///    - Otherwise prompts the user interactively on the terminal.
pub fn check_write_gate(
    flags: &GlobalAgentFlags,
    spec: &WriteActionSpec,
) -> AgentResult<WriteGateOutcome> {
    let stdin_is_tty = std::io::stdin().is_terminal();
    check_write_gate_with_confirm(flags, spec, stdin_is_tty, |prompt| {
        dialoguer::Confirm::new()
            .with_prompt(prompt)
            .default(false)
            .interact()
            .unwrap_or(false)
    })
}

/// Testable variant of [`check_write_gate`] with an explicit TTY flag (never blocks on stdin).
pub fn check_write_gate_with_tty(
    flags: &GlobalAgentFlags,
    spec: &WriteActionSpec,
    stdin_is_tty: bool,
) -> AgentResult<WriteGateOutcome> {
    check_write_gate_with_confirm(flags, spec, stdin_is_tty, |_| false)
}

/// Testable variant of [`check_write_gate`] accepting a custom interactive confirmation callback.
pub fn check_write_gate_with_confirm<F>(
    flags: &GlobalAgentFlags,
    spec: &WriteActionSpec,
    stdin_is_tty: bool,
    confirm_fn: F,
) -> AgentResult<WriteGateOutcome>
where
    F: FnOnce(&str) -> bool,
{
    if flags.read_only {
        return Err(AgentError::read_only_mode(&spec.action));
    }

    if flags.dry_run {
        let preview = DryRunPreview::new(
            &spec.action,
            &spec.target,
            spec.params.clone(),
            spec.effects.clone(),
        );
        return Ok(WriteGateOutcome::DryRun(preview));
    }

    if spec.high_risk && !flags.yes {
        if flags.no_interactive || !stdin_is_tty || flags.is_machine_output() {
            return Err(AgentError::confirmation_required(&spec.action));
        }
        let prompt = format!(
            "Confirm high-risk action '{}' on '{}'?",
            redact_str(&spec.action),
            redact_str(&spec.target)
        );
        if !confirm_fn(&prompt) {
            return Err(AgentError::confirmation_required(&spec.action)
                .with_hint("Operation cancelled by user."));
        }
    }

    Ok(WriteGateOutcome::Proceed)
}

/// Wraps an async agent operation with an optional `--timeout` deadline.
/// On expiration returns `ErrorCode::Timeout` (`retryable: true`).
pub async fn with_timeout<F, T>(timeout: Option<Duration>, fut: F) -> AgentResult<T>
where
    F: Future<Output = AgentResult<T>>,
{
    let Some(dur) = timeout else {
        return fut.await;
    };
    match tokio::time::timeout(dur, fut).await {
        Ok(result) => result,
        Err(_) => Err(AgentError::timeout(format!(
            "Command timed out after {}ms",
            dur.as_millis()
        ))),
    }
}

/// Per-file cryptographic identity used in [`SubmissionFingerprint`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFingerprint {
    pub file_name: String,
    pub size: u64,
    pub sha256: String,
}

/// Deterministic identity of a video submission `(account_uid, files, title)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmissionFingerprint {
    pub key: String,
    pub account_uid: u64,
    pub title: String,
    pub files: Vec<FileFingerprint>,
    pub total_bytes: u64,
}

/// Persisted record of a recently completed submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdempotencyEntry {
    pub key: String,
    pub account_uid: u64,
    pub title: String,
    pub file_count: usize,
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bvid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aid: Option<u64>,
    pub submitted_at: i64,
    pub submitted_at_iso: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct IdempotencyStoreData {
    entries: BTreeMap<String, IdempotencyEntry>,
}

/// Anti-duplicate submission ledger persisted atomically at `<config_home>/idempotency.json`.
///
/// Keyed by `(account_uid, canonical_file_hashes_and_sizes, normalized_title)` so network
/// retries do not accidentally publish duplicate archives to Bilibili unless `--force` is given.
#[derive(Debug, Clone)]
pub struct IdempotencyLedger {
    path: PathBuf,
    ttl: Duration,
}

impl IdempotencyLedger {
    pub fn new(config_dir: impl AsRef<Path>) -> Self {
        Self {
            path: config_dir.as_ref().join(IDEMPOTENCY_LEDGER_FILENAME),
            ttl: DEFAULT_IDEMPOTENCY_TTL,
        }
    }

    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Computes a deterministic submission fingerprint from account UID, title, and source files.
    pub fn compute_fingerprint(
        account_uid: u64,
        title: &str,
        files: &[PathBuf],
    ) -> AgentResult<SubmissionFingerprint> {
        if files.is_empty() {
            return Err(AgentError::missing_input(
                "At least one source file is required to compute a submission fingerprint",
            ));
        }
        let normalized_title = title.trim().to_string();
        let mut fingerprints = Vec::with_capacity(files.len());
        let mut total_bytes = 0u64;

        for path in files {
            let canonical = path.canonicalize().map_err(|e| {
                AgentError::not_found(format!(
                    "Cannot access video file '{}': {e}",
                    redact_str(&path.display().to_string())
                ))
            })?;
            let meta = std::fs::metadata(&canonical)?;
            if !meta.is_file() {
                return Err(AgentError::invalid_argument(format!(
                    "Submission input '{}' is not a regular file",
                    redact_str(&canonical.display().to_string())
                )));
            }
            let size = meta.len();
            total_bytes = total_bytes.saturating_add(size);
            let sha256 = hash_file_identity(&canonical, size)?;
            let file_name = canonical
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string();
            fingerprints.push(FileFingerprint {
                file_name,
                size,
                sha256,
            });
        }

        let mut hasher = Sha256::new();
        hasher.update(account_uid.to_le_bytes());
        hasher.update(b"\0");
        hasher.update(normalized_title.as_bytes());
        hasher.update(b"\0");
        for fp in &fingerprints {
            hasher.update(fp.size.to_le_bytes());
            hasher.update(b":");
            hasher.update(fp.sha256.as_bytes());
            hasher.update(b"\n");
        }
        let key = format!("{:x}", hasher.finalize());

        Ok(SubmissionFingerprint {
            key,
            account_uid,
            title: normalized_title,
            files: fingerprints,
            total_bytes,
        })
    }

    fn load_store(&self) -> AgentResult<IdempotencyStoreData> {
        if !self.path.exists() {
            return Ok(IdempotencyStoreData::default());
        }
        let raw = std::fs::read_to_string(&self.path)?;
        if raw.trim().is_empty() {
            return Ok(IdempotencyStoreData::default());
        }
        serde_json::from_str(&raw).map_err(|e| {
            AgentError::internal_error(format!("Corrupted idempotency ledger: {e}"))
        })
    }

    fn save_store(&self, store: &IdempotencyStoreData) -> AgentResult<()> {
        let mut bytes = serde_json::to_vec_pretty(store)?;
        bytes.push(b'\n');
        atomic_write_private_file(&self.path, &bytes)
    }

    fn now_unix_secs() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
    }

    fn prune_expired(&self, store: &mut IdempotencyStoreData, now: i64) -> bool {
        let ttl_secs = self.ttl.as_secs() as i64;
        let before = store.entries.len();
        store
            .entries
            .retain(|_, entry| now.saturating_sub(entry.submitted_at) <= ttl_secs);
        store.entries.len() != before
    }

    /// Checks if the same submission key was already submitted within the retention window.
    ///
    /// - If found and `force == false`, returns `Err(ErrorCode::DuplicateSubmission)` mentioning
    ///   the previously submitted `bvid` / `aid`.
    /// - If found and `force == true`, returns `Ok(Some(existing_entry))` so the caller may proceed.
    /// - Otherwise returns `Ok(None)`.
    pub fn check_duplicate(
        &self,
        key: &str,
        force: bool,
    ) -> AgentResult<Option<IdempotencyEntry>> {
        let mut store = self.load_store()?;
        let now = Self::now_unix_secs();
        let pruned = self.prune_expired(&mut store, now);
        if pruned && self.path.exists() {
            let _ = self.save_store(&store);
        }

        if let Some(existing) = store.entries.get(key).cloned() {
            if !force {
                let id_desc = match (&existing.bvid, existing.aid) {
                    (Some(bvid), Some(aid)) => format!("{bvid} (av{aid})"),
                    (Some(bvid), None) => bvid.clone(),
                    (None, Some(aid)) => format!("av{aid}"),
                    (None, None) => "previous submission".to_string(),
                };
                return Err(AgentError::duplicate_submission(format!(
                    "Duplicate submission detected for '{}' (uid={}): already submitted as {} at {}",
                    existing.title, existing.account_uid, id_desc, existing.submitted_at_iso
                )));
            }
            return Ok(Some(existing));
        }
        Ok(None)
    }

    /// Records a newly succeeded submission atomically in `idempotency.json`.
    pub fn record_success(
        &self,
        fp: &SubmissionFingerprint,
        bvid: Option<String>,
        aid: Option<u64>,
    ) -> AgentResult<IdempotencyEntry> {
        let mut store = self.load_store()?;
        let now = Self::now_unix_secs();
        self.prune_expired(&mut store, now);

        let entry = IdempotencyEntry {
            key: fp.key.clone(),
            account_uid: fp.account_uid,
            title: fp.title.clone(),
            file_count: fp.files.len(),
            total_bytes: fp.total_bytes,
            bvid,
            aid,
            submitted_at: now,
            submitted_at_iso: Utc::now().to_rfc3339(),
        };
        store.entries.insert(fp.key.clone(), entry.clone());
        self.save_store(&store)?;
        Ok(entry)
    }

    /// Lists all active (non-expired) recorded submissions ordered newest-first.
    pub fn list_recent(&self) -> AgentResult<Vec<IdempotencyEntry>> {
        let mut store = self.load_store()?;
        let now = Self::now_unix_secs();
        self.prune_expired(&mut store, now);
        let mut items: Vec<_> = store.entries.into_values().collect();
        items.sort_by(|a, b| b.submitted_at.cmp(&a.submitted_at));
        Ok(items)
    }

    /// Deletes a specific key from the ledger.
    pub fn remove(&self, key: &str) -> AgentResult<bool> {
        let mut store = self.load_store()?;
        let existed = store.entries.remove(key).is_some();
        if existed {
            self.save_store(&store)?;
        }
        Ok(existed)
    }
}

fn hash_file_identity(path: &Path, size: u64) -> AgentResult<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    hasher.update(size.to_le_bytes());

    if size <= FULL_HASH_MAX_BYTES {
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    } else {
        // Sample head, middle, and tail windows for large media files.
        let mut buf = vec![0u8; SAMPLE_WINDOW_BYTES];
        let head = read_up_to(&mut file, &mut buf)?;
        hasher.update(&buf[..head]);

        let mid_offset = (size / 2).saturating_sub((SAMPLE_WINDOW_BYTES / 2) as u64);
        file.seek(SeekFrom::Start(mid_offset))?;
        let mid = read_up_to(&mut file, &mut buf)?;
        hasher.update(&buf[..mid]);

        let tail_offset = size.saturating_sub(SAMPLE_WINDOW_BYTES as u64);
        file.seek(SeekFrom::Start(tail_offset))?;
        let tail = read_up_to(&mut file, &mut buf)?;
        hasher.update(&buf[..tail]);
    }

    Ok(format!("{:x}", hasher.finalize()))
}

fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::error::ErrorCode;

    #[test]
    fn write_gate_enforces_read_only_dry_run_and_high_risk_confirmation() {
        let spec = WriteActionSpec::new("auth.logout", "account:work")
            .with_params(json!({"account": "work", "SESSDATA": "secret"}))
            .with_effect("Deletes local credential file")
            .high_risk(true);

        // 1. --read-only blocks everything (even with --dry-run or --yes)
        let ro_flags = GlobalAgentFlags {
            read_only: true,
            yes: true,
            dry_run: true,
            ..Default::default()
        };
        let err = check_write_gate_with_tty(&ro_flags, &spec, true).unwrap_err();
        assert_eq!(err.code, ErrorCode::ReadOnlyMode);
        assert_eq!(err.exit_code(), 4);

        // 2. --dry-run returns redacted preview without requiring --yes
        let dr_flags = GlobalAgentFlags {
            dry_run: true,
            no_interactive: true,
            ..Default::default()
        };
        let outcome = check_write_gate_with_tty(&dr_flags, &spec, false).unwrap();
        let WriteGateOutcome::DryRun(preview) = outcome else {
            panic!("expected DryRun outcome");
        };
        assert!(preview.dry_run);
        assert_eq!(preview.action, "auth.logout");
        assert_eq!(preview.params["SESSDATA"], json!("[REDACTED]"));
        assert_eq!(preview.effects, vec!["Deletes local credential file"]);

        // 3. High-risk without --yes in non-interactive mode fails with CONFIRMATION_REQUIRED
        let ni_flags = GlobalAgentFlags {
            no_interactive: true,
            ..Default::default()
        };
        let err = check_write_gate_with_tty(&ni_flags, &spec, true).unwrap_err();
        assert_eq!(err.code, ErrorCode::ConfirmationRequired);
        assert_eq!(err.exit_code(), 4);

        // 4. High-risk without --yes on non-TTY fails with CONFIRMATION_REQUIRED
        let default_flags = GlobalAgentFlags::default();
        let err = check_write_gate_with_tty(&default_flags, &spec, false).unwrap_err();
        assert_eq!(err.code, ErrorCode::ConfirmationRequired);

        // 5. High-risk with --json and no --yes never prompts and fails with CONFIRMATION_REQUIRED
        let json_flags = GlobalAgentFlags {
            json: true,
            ..Default::default()
        };
        let err = check_write_gate_with_tty(&json_flags, &spec, true).unwrap_err();
        assert_eq!(err.code, ErrorCode::ConfirmationRequired);

        // 6. High-risk with --yes proceeds
        let yes_flags = GlobalAgentFlags {
            yes: true,
            no_interactive: true,
            ..Default::default()
        };
        assert_eq!(
            check_write_gate_with_tty(&yes_flags, &spec, false).unwrap(),
            WriteGateOutcome::Proceed
        );

        // 7. Interactive TTY confirmation callback works
        assert_eq!(
            check_write_gate_with_confirm(&default_flags, &spec, true, |_| true).unwrap(),
            WriteGateOutcome::Proceed
        );
    }

    #[tokio::test]
    async fn with_timeout_returns_retryable_timeout_error() {
        let ok = with_timeout(Some(Duration::from_secs(2)), async { Ok::<_, AgentError>(42) })
            .await
            .unwrap();
        assert_eq!(ok, 42);

        let err = with_timeout(Some(Duration::from_millis(25)), async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok::<_, AgentError>(())
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Timeout);
        assert!(err.retryable);
        assert_eq!(err.exit_code(), 6);
    }

    #[test]
    fn idempotency_ledger_blocks_duplicate_submissions_unless_forced() {
        let dir = tempfile::tempdir().unwrap();
        let video_path = dir.path().join("clip.mp4");
        std::fs::write(&video_path, b"fake-video-content-bytes-123456").unwrap();

        let ledger = IdempotencyLedger::new(dir.path());
        let fp = IdempotencyLedger::compute_fingerprint(
            12345,
            "  My Rust Video  ",
            std::slice::from_ref(&video_path),
        )
        .unwrap();

        // Not yet recorded
        assert!(ledger.check_duplicate(&fp.key, false).unwrap().is_none());

        // Record submission
        ledger
            .record_success(&fp, Some("BV1xx411c7mD".into()), Some(170001))
            .unwrap();

        // Retrying same submission without --force fails with DUPLICATE_SUBMISSION
        let err = ledger.check_duplicate(&fp.key, false).unwrap_err();
        assert_eq!(err.code, ErrorCode::DuplicateSubmission);
        assert_eq!(err.exit_code(), 7);
        assert!(err.message.contains("BV1xx411c7mD"));

        // With --force it returns the existing entry and allows proceeding
        let forced = ledger.check_duplicate(&fp.key, true).unwrap().unwrap();
        assert_eq!(forced.bvid.as_deref(), Some("BV1xx411c7mD"));

        // Different account UID produces a distinct fingerprint
        let fp_other_uid = IdempotencyLedger::compute_fingerprint(
            99999,
            "My Rust Video",
            std::slice::from_ref(&video_path),
        )
        .unwrap();
        assert_ne!(fp.key, fp_other_uid.key);
        assert!(ledger.check_duplicate(&fp_other_uid.key, false).unwrap().is_none());

        // Recent listing and removal
        assert_eq!(ledger.list_recent().unwrap().len(), 1);
        assert!(ledger.remove(&fp.key).unwrap());
        assert!(ledger.list_recent().unwrap().is_empty());
    }
}
