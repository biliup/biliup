//! Non-interactive safety gates (`--read-only`, `--dry-run`, `--yes`, `--no-interactive`)
//! and command timeout wrapper (Issue #1963, Part 1.5).

use crate::agent::context::GlobalAgentFlags;
use crate::agent::error::{AgentError, AgentResult};
use crate::agent::protocol::{redact_str, redact_value};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::future::Future;
use std::io::IsTerminal;
use std::time::Duration;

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
#[cfg(test)]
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
}
