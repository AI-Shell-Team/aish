use super::types::{CancelToken, Delivery, Executor};
use crate::domain::{Report, ReportState};
use crate::engine::QueuedEffect;
use crate::Supervisor;

/// Run one turn through either the direct command runner or the worker.
pub(super) fn dispatch_turn(
    supervisor: &Supervisor,
    ticket_id: &str,
    prompt: &str,
    executor: &dyn Executor,
    direct_command: Option<String>,
    cancel: &CancelToken,
) -> Delivery {
    if let Some(command) = direct_command {
        let mut delivery = run_direct_command(
            &command,
            supervisor.ticket_workdir(ticket_id).as_deref(),
            supervisor.direct_command_approved(ticket_id),
            cancel,
        );
        delivery.direct_command = true;
        return delivery;
    }
    executor
        .run(ticket_id, prompt, cancel)
        .unwrap_or_else(|error| Delivery {
            report: Report {
                state: ReportState::Failed,
                summary: error,
                question: None,
                reviewed: false,
            },
            // Nothing ran, so there is no worker to name; the summary lists who
            // was tried.
            worker: String::new(),
            relay: None,
            result_body: None,
            conversing: false,
            direct_command: false,
        })
}

/// Longest a literal command timer may run before it is killed.
const DIRECT_COMMAND_TIMEOUT_SECS: u64 = 60;
/// Retained stdout/stderr bytes per stream.
const DIRECT_COMMAND_OUTPUT_BYTES: usize = 8192;

fn run_direct_command(
    command: &str,
    cwd: Option<&std::path::Path>,
    approved: bool,
    cancel: &CancelToken,
) -> Delivery {
    use std::time::Duration;

    fn failure(summary: String) -> Delivery {
        Delivery {
            report: Report {
                state: ReportState::Failed,
                summary: summary.clone(),
                question: None,
                reviewed: false,
            },
            worker: "shell".to_string(),
            relay: None,
            result_body: Some(summary),
            conversing: false,
            direct_command: true,
        }
    }
    fn clip(text: &str, max: usize) -> String {
        if text.chars().count() <= max {
            return text.to_string();
        }
        let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }

    let actual_cwd = cwd
        .filter(|dir| dir.is_dir())
        .map(std::path::Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("/"));
    // Fail closed: a policy file that cannot be read or parsed must never
    // silently fall back to the permissive default policy for an unattended
    // command. The watch probe path already loads with try_load_policy.
    let Ok(policy) = aish_security::try_load_policy(None) else {
        return failure("command blocked: security policy unavailable".to_string());
    };
    let request = aish_security::SecurityRequest::ai_command()
        .with_cwd(actual_cwd.clone())
        .with_repo_root(actual_cwd.clone());
    let manager = aish_security::SecurityManager::new(policy);
    let decision = manager.decide_with_request(command, &request);
    if !decision.allow || matches!(decision.level, aish_security::RiskLevel::High) {
        return failure("command blocked by security policy".to_string());
    }
    if decision.require_confirmation && !approved {
        return failure("command requires confirmation; not run unattended".to_string());
    }

    let run = match crate::process::run_shell_command(
        command,
        &actual_cwd,
        Duration::from_secs(DIRECT_COMMAND_TIMEOUT_SECS),
        DIRECT_COMMAND_OUTPUT_BYTES,
        true,
        || cancel.is_cancelled(),
    ) {
        Ok(run) => run,
        Err(error) => return failure(format!("command failed: {error}")),
    };
    let mut combined = run.stdout;
    if !run.stderr.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&run.stderr);
    }
    // A direct command's output reaches cards, CHAT and the durable store, so
    // screen secrets before any summary or result body is built.
    let combined = aish_security::secret::redact_secrets(combined.trim(), manager.secret_scanner());
    let Some(status) = run.status else {
        let reason = match run.aborted {
            Some(crate::process::ShellAbort::Cancelled) => "command cancelled",
            Some(crate::process::ShellAbort::TimedOut) => "command timed out",
            None => "command did not finish",
        };
        return failure(if combined.is_empty() {
            reason.to_string()
        } else {
            let first = combined
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("");
            format!("{reason}: {}", clip(first.trim(), 160))
        });
    };
    let exit = status.code().unwrap_or(-1);
    let output = combined;
    let first = output
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let summary = if exit == 0 {
        if first.is_empty() {
            "exit 0".to_string()
        } else {
            clip(first.trim(), 180)
        }
    } else if first.is_empty() {
        format!("exit {exit}")
    } else {
        format!("exit {exit}: {}", clip(first.trim(), 160))
    };
    let body = if output.is_empty() {
        format!("exit {exit}")
    } else if exit == 0 {
        output
    } else {
        format!("exit {exit}\n{output}")
    };
    Delivery {
        report: Report {
            state: if exit == 0 {
                ReportState::Ready
            } else {
                ReportState::Failed
            },
            summary,
            question: None,
            reviewed: false,
        },
        worker: "shell".to_string(),
        relay: None,
        result_body: Some(body),
        conversing: false,
        direct_command: true,
    }
}

pub(super) enum Dispatch {
    Done {
        took_slot: bool,
    },
    /// The effect was dropped without running.
    ///
    /// It named work that no longer exists — the input it was queued for was
    /// already taken by an earlier turn — so there is no turn to start, no
    /// slot to take and nothing to report. Counting it as `dispatched` would
    /// claim a worker ran, and re-queueing it would make the pass loop spin on
    /// work that can never run.
    Settled,
    Deferred(QueuedEffect),
}
