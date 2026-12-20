//! Persistent redacted audit log for all mutating CLI operations (Issue #1963, Part 1.5).

use crate::agent::context::{GlobalAgentFlags, ensure_private_dir, resolve_config_dir};
use crate::agent::error::{AgentError, AgentResult, EXIT_SUCCESS};
use crate::agent::protocol::{redact_str, redact_value};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// Audit log filename inside `<config_home>`.
pub const AUDIT_LOG_FILENAME: &str = "audit.jsonl";

/// Single redacted audit log entry written as one JSON line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditRecord {
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub context: String,
    pub action: String,
    pub target: String,
    pub dry_run: bool,
    pub result_code: String,
    pub exit_code: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl AuditRecord {
    /// Creates an `AuditRecord` stamped with current UTC time and automatically redacted.
    pub fn new(
        account: Option<String>,
        context: impl Into<String>,
        action: impl Into<String>,
        target: impl Into<String>,
        dry_run: bool,
        result_code: impl Into<String>,
        exit_code: i32,
    ) -> Self {
        Self {
            timestamp: Utc::now().to_rfc3339(),
            account: account.map(|a| redact_str(&a)),
            context: redact_str(&context.into()),
            action: redact_str(&action.into()),
            target: redact_str(&target.into()),
            dry_run,
            result_code: result_code.into(),
            exit_code,
            summary: None,
            params: None,
        }
    }

    pub fn with_summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = Some(redact_str(&summary.into()));
        self
    }

    pub fn with_params(mut self, params: Value) -> Self {
        self.params = Some(redact_value(params));
        self
    }

    fn redacted(self) -> Self {
        Self {
            timestamp: self.timestamp,
            account: self.account.map(|a| redact_str(&a)),
            context: redact_str(&self.context),
            action: redact_str(&self.action),
            target: redact_str(&self.target),
            dry_run: self.dry_run,
            result_code: self.result_code,
            exit_code: self.exit_code,
            summary: self.summary.map(|s| redact_str(&s)),
            params: self.params.map(redact_value),
        }
    }
}

/// Append-only audit logger writing to `<config_home>/audit.jsonl` (mode `0600` on Unix).
#[derive(Debug, Clone)]
pub struct AuditLogger {
    path: PathBuf,
}

impl AuditLogger {
    pub fn new(config_dir: impl AsRef<Path>) -> Self {
        Self {
            path: config_dir.as_ref().join(AUDIT_LOG_FILENAME),
        }
    }

    pub fn default_logger() -> Self {
        Self::new(resolve_config_dir())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends one redacted record as a single JSON line.
    pub fn log(&self, record: AuditRecord) -> AgentResult<()> {
        if let Some(parent) = self.path.parent() {
            ensure_private_dir(parent)?;
        }
        let safe = record.redacted();
        let line = serde_json::to_string(&safe)?;

        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&self.path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
        writeln!(file, "{line}")?;
        file.flush()?;
        Ok(())
    }

    /// Convenience helper recording the outcome of a write operation using `flags.account`.
    pub fn log_write_outcome(
        &self,
        flags: &GlobalAgentFlags,
        context_name: &str,
        action: &str,
        target: &str,
        params: Option<Value>,
        outcome: &Result<String, AgentError>,
        dry_run: bool,
    ) -> AgentResult<()> {
        self.log_write_outcome_with_account(
            flags.account.as_deref(),
            context_name,
            action,
            target,
            params,
            outcome,
            dry_run,
        )
    }

    /// Records the outcome of a write operation with the effective resolved account name.
    #[allow(clippy::too_many_arguments)]
    pub fn log_write_outcome_with_account(
        &self,
        account: Option<&str>,
        context_name: &str,
        action: &str,
        target: &str,
        params: Option<Value>,
        outcome: &Result<String, AgentError>,
        dry_run: bool,
    ) -> AgentResult<()> {
        let (result_code, exit_code, summary) = match outcome {
            Ok(msg) => (
                if dry_run { "DRY_RUN" } else { "OK" }.to_string(),
                EXIT_SUCCESS,
                Some(msg.clone()),
            ),
            Err(err) => (
                err.code.as_str().to_string(),
                err.exit_code(),
                Some(err.message.clone()),
            ),
        };
        let mut record = AuditRecord::new(
            account.map(ToOwned::to_owned),
            context_name,
            action,
            target,
            dry_run,
            result_code,
            exit_code,
        );
        if let Some(s) = summary {
            record = record.with_summary(s);
        }
        if let Some(p) = params {
            record = record.with_params(p);
        }
        self.log(record)
    }

    /// Reads up to `limit` most recent audit entries (oldest-to-newest within the tail).
    pub fn read_recent(&self, limit: usize) -> AgentResult<Vec<AuditRecord>> {
        if !self.path.exists() || limit == 0 {
            return Ok(Vec::new());
        }
        let file = std::fs::File::open(&self.path)?;
        let reader = BufReader::new(file);
        let mut records = Vec::new();
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(rec) = serde_json::from_str::<AuditRecord>(trimmed) {
                records.push(rec);
            }
        }
        if records.len() > limit {
            records.drain(0..records.len() - limit);
        }
        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn audit_logger_appends_redacted_jsonl_records() {
        let dir = tempfile::tempdir().unwrap();
        let logger = AuditLogger::new(dir.path());

        let record = AuditRecord::new(
            Some("work".into()),
            "remote-prod",
            "auth.import",
            "/home/alice/.config/biliup/cookies.json",
            false,
            "OK",
            0,
        )
        .with_params(json!({
            "SESSDATA": "top-secret-cookie",
            "account": "work"
        }))
        .with_summary("imported with access_token=tok_secret_99");

        logger.log(record).unwrap();

        let raw = std::fs::read_to_string(logger.path()).unwrap();
        assert!(!raw.contains("top-secret-cookie"));
        assert!(!raw.contains("tok_secret_99"));
        assert!(!raw.contains("/home/alice"));

        let entries = logger.read_recent(10).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].action, "auth.import");
        assert_eq!(entries[0].account.as_deref(), Some("work"));
        assert_eq!(entries[0].exit_code, 0);
        assert_eq!(
            entries[0].params.as_ref().unwrap()["SESSDATA"],
            json!("[REDACTED]")
        );

        // Tail truncation in read_recent
        let flags = GlobalAgentFlags {
            account: Some("work".into()),
            ..Default::default()
        };
        logger
            .log_write_outcome(
                &flags,
                "local",
                "auth.logout",
                "account:work",
                None,
                &Err(AgentError::confirmation_required("auth.logout")),
                false,
            )
            .unwrap();
        logger
            .log_write_outcome(
                &flags,
                "local",
                "context.set",
                "context:prod",
                None,
                &Ok("dry-run".into()),
                true,
            )
            .unwrap();

        let last_two = logger.read_recent(2).unwrap();
        assert_eq!(last_two.len(), 2);
        assert_eq!(last_two[0].result_code, "CONFIRMATION_REQUIRED");
        assert_eq!(last_two[0].exit_code, 4);
        assert_eq!(last_two[1].result_code, "DRY_RUN");
        assert!(last_two[1].dry_run);
    }
}
