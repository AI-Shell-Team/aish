use std::sync::Arc;

use aish_core::{AuditEvent, PlanApprovalStatus, PlanModeState, PlanPhase};

use crate::approval_memory::{ApprovalChoice, ApprovalMemory};
use crate::types::*;

use super::audit::audit_security_info;
use super::LlmSession;

pub(super) fn is_short_circuit_result(result: &ToolResult) -> bool {
    result
        .meta
        .as_ref()
        .and_then(|meta| meta.get("dispatch_status"))
        .and_then(|value| value.as_str())
        .is_some_and(|status| status.eq_ignore_ascii_case("short_circuit"))
}

pub(super) fn resolve_plan_artifact_path(
    path: &str,
    working_directory: &std::path::Path,
) -> Option<std::path::PathBuf> {
    use std::path::Component;

    let path = std::path::Path::new(path);
    if path.is_absolute() || path.extension().and_then(|ext| ext.to_str()) != Some("md") {
        return None;
    }

    let components: Vec<_> = path.components().collect();
    if components.len() != 3
        || components[0].as_os_str().to_str() != Some(".aish")
        || components[1].as_os_str().to_str() != Some("plans")
        || !matches!(components[0], Component::Normal(_))
        || !matches!(components[1], Component::Normal(_))
        || !matches!(components[2], Component::Normal(_))
    {
        return None;
    }

    let file_name = components[2].as_os_str().to_str()?;
    if !file_name.starts_with("plan-") || !file_name.ends_with(".md") {
        return None;
    }

    let working_directory = std::fs::canonicalize(working_directory).ok()?;
    let mut resolved = working_directory.clone();
    for (index, component) in components.iter().enumerate() {
        resolved.push(component.as_os_str());
        match std::fs::symlink_metadata(&resolved) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink()
                    || (index < 2 && !metadata.is_dir())
                    || (index == 2 && !metadata.is_file())
                {
                    return None;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }

    Some(resolved)
}

fn expected_plan_artifact_path(
    state: &PlanModeState,
    working_directory: &std::path::Path,
) -> Option<std::path::PathBuf> {
    let plan_id = state.plan_id.as_deref()?;
    let expected_path = format!(".aish/plans/plan-{plan_id}.md");
    if state
        .artifact_path
        .as_deref()
        .is_some_and(|artifact_path| artifact_path != expected_path)
    {
        return None;
    }
    resolve_plan_artifact_path(&expected_path, working_directory)
}

pub(super) fn plan_mode_block_reason(
    state: &PlanModeState,
    tool_name: &str,
    args: &serde_json::Value,
    working_directory: Option<&std::path::Path>,
) -> Option<String> {
    if state.approval_status == PlanApprovalStatus::AwaitingUser {
        if !aish_core::AWAITING_APPROVAL_VISIBLE_TOOLS.contains(&tool_name) {
            return Some(format!(
                "Plan approval is pending; tool '{tool_name}' is unavailable until the user decides."
            ));
        }
        return None;
    }

    if state.phase != PlanPhase::Planning {
        if tool_name == "exit_plan_mode" {
            return Some("There is no active plan waiting to exit.".to_string());
        }
        return None;
    }

    if !aish_core::PLANNING_VISIBLE_TOOLS.contains(&tool_name) {
        return Some(format!(
            "Tool '{tool_name}' is not available while plan mode is active."
        ));
    }

    if tool_name == "memory"
        && !matches!(
            args.get("action").and_then(|action| action.as_str()),
            Some("search" | "list")
        )
    {
        return Some("Plan mode allows only read-only memory search and list actions.".to_string());
    }

    if matches!(tool_name, "write_file" | "edit_file") {
        let requested_path = args.get("path").and_then(|path| path.as_str());
        let Some(working_directory) = working_directory else {
            return Some(
                "Could not resolve the working directory for the plan artifact.".to_string(),
            );
        };
        let expected_path = expected_plan_artifact_path(state, working_directory);
        let requested_path =
            requested_path.and_then(|path| resolve_plan_artifact_path(path, working_directory));
        if expected_path.is_none() || requested_path.is_none() || expected_path != requested_path {
            let expected = state
                .plan_id
                .as_ref()
                .map(|plan_id| format!(".aish/plans/plan-{plan_id}.md"));
            return Some(format!(
                "Plan mode only permits writing the active plan artifact at {}.",
                expected.as_deref().unwrap_or("the active plan artifact")
            ));
        }
    }

    if tool_name == "exit_plan_mode" {
        let Some(working_directory) = working_directory else {
            return Some(
                "Could not resolve the working directory for the plan artifact.".to_string(),
            );
        };
        let Some(artifact_path) = expected_plan_artifact_path(state, working_directory) else {
            return Some("Plan mode has no valid active plan artifact path.".to_string());
        };
        if !artifact_path.is_file() {
            return Some(format!(
                "Create the active plan artifact at {} before exiting plan mode.",
                state
                    .plan_id
                    .as_deref()
                    .map(|plan_id| format!(".aish/plans/plan-{plan_id}.md"))
                    .as_deref()
                    .unwrap_or(".aish/plans/<plan-id>.md")
            ));
        }
    }

    None
}

pub(super) fn apply_plan_tool_result(
    state: &mut PlanModeState,
    tool_name: &str,
    args: &serde_json::Value,
    result: &ToolResult,
    working_directory: Option<&std::path::Path>,
) {
    if result.ok {
        if let Some(action) = result
            .meta
            .as_ref()
            .and_then(|meta| meta.get("action"))
            .and_then(|action| action.as_str())
        {
            match (tool_name, action) {
                ("enter_plan_mode", "enter_plan_mode") => {
                    state.phase = PlanPhase::Planning;
                    state.plan_id = result
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("plan_id"))
                        .and_then(|plan_id| plan_id.as_str())
                        .map(str::to_string);
                    state.artifact_path = result
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("artifact_suggestion"))
                        .and_then(|path| path.as_str())
                        .map(str::to_string);
                    state.summary = result
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("summary"))
                        .and_then(|summary| summary.as_str())
                        .map(str::to_string);
                    state.approval_status = PlanApprovalStatus::Draft;
                    state.approved_artifact_path = None;
                    state.approved_revision = None;
                    state.approved_artifact_hash = None;
                }
                ("exit_plan_mode", "exit_plan_mode")
                    if state.phase == PlanPhase::Planning && state.plan_id.is_some() =>
                {
                    state.phase = PlanPhase::Normal;
                    state.approval_status = PlanApprovalStatus::AwaitingUser;
                }
                _ => {}
            }
        }
    }

    if result.ok
        && state.phase == PlanPhase::Planning
        && state.artifact_path.is_none()
        && matches!(tool_name, "write_file" | "edit_file")
    {
        if let (Some(path), Some(working_directory)) = (
            args.get("path").and_then(|path| path.as_str()),
            working_directory,
        ) {
            if resolve_plan_artifact_path(path, working_directory).is_some() {
                state.artifact_path = Some(path.to_string());
            }
        }
    }
}

/// Maximum consecutive tool failures before pausing for user confirmation.
pub(super) const MAX_CONSECUTIVE_FAILURES: usize = 3;

/// Registry name of the shell tool that owns the `command` argument.
///
/// The remembered-command approval shortcut keys on `args["command"]`, which is
/// a shell command for this tool only.
pub(super) const SHELL_COMMAND_TOOL: &str = "bash";

/// Registry-name prefix of MCP tools (`mcp__<server>` for the gateway tool,
/// `mcp__<server>_<tool>` for a directly exposed one — see
/// `aish_mcp::GATEWAY_TOOL_PREFIX`).
///
/// MCP tools resolve remembered approvals in their own preflight, ordered after
/// their block arm, so a remembered "yes" can never outvote `trust: block`.
pub(super) const MCP_TOOL_PREFIX: &str = "mcp__";

/// Dedicated tools that mutate files or persistent state without a shell
/// command. ReadOnly blocks these structurally; bash/python_exec are instead
/// constrained by the read-only prompt reminder.
pub(super) const DEDICATED_WRITE_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "undo_edit",
    "skill_install",
    "skill_trust",
];

pub(super) fn is_memory_mutation(tool_name: &str, args: &serde_json::Value) -> bool {
    tool_name == "memory"
        && matches!(
            args.get("action").and_then(|value| value.as_str()),
            Some("store") | Some("forget")
        )
}

pub(super) fn is_host_note_mutation(tool_name: &str, args: &serde_json::Value) -> bool {
    tool_name == "host_note"
        && matches!(
            args.get("action").and_then(|value| value.as_str()),
            Some("store") | Some("forget")
        )
}

pub(super) fn is_policy_guarded_mutation(tool_name: &str, args: &serde_json::Value) -> bool {
    DEDICATED_WRITE_TOOLS.contains(&tool_name)
        || is_memory_mutation(tool_name, args)
        || is_host_note_mutation(tool_name, args)
}

impl LlmSession {
    pub(super) fn approval_memory_disabled(&self) -> bool {
        self.is_sub_agent || self.tool_execution_policy.write_policy == crate::WritePolicy::ReadOnly
    }

    pub(super) fn update_plan_state_after_tool(
        &self,
        tool_name: &str,
        args: &serde_json::Value,
        result: &ToolResult,
    ) {
        let working_directory = std::env::current_dir().ok();
        let mut state = self.plan_state.lock().unwrap();
        apply_plan_tool_result(
            &mut state,
            tool_name,
            args,
            result,
            working_directory.as_deref(),
        );
    }

    /// If the installed security policy changed since the last approval was
    /// remembered, clear the approval memory. The epoch marker is the policy
    /// file's mtime; a missing file means "no policy installed" and never
    /// invalidates anything.
    fn maybe_invalidate_approvals_on_policy_change(
        memory: &Option<Arc<parking_lot::Mutex<ApprovalMemory>>>,
    ) {
        use aish_security::policy_epoch_fingerprint;
        let Some(memory) = memory else { return };
        let fingerprint = policy_epoch_fingerprint();
        {
            let guard = memory.lock();
            if guard.policy_fingerprint.as_deref() == Some(fingerprint.as_str()) {
                return;
            }
        }
        let mut guard = memory.lock();
        // Re-check under the lock: another thread may have already reset it.
        if guard.policy_fingerprint.as_deref() != Some(fingerprint.as_str()) {
            guard.clear();
            guard.policy_fingerprint = Some(fingerprint);
        }
    }

    pub(super) fn run_tool_preflight(
        &self,
        tool_name: &str,
        tool: &dyn Tool,
        args: &serde_json::Value,
    ) -> Option<ToolResult> {
        // Policy epoch: when a remote policy install bumps the epoch marker,
        // remembered approvals must not outlive the new (possibly stricter)
        // policy. Cheap mtime check once per preflight.
        Self::maybe_invalidate_approvals_on_policy_change(&self.approval_memory);

        if self.is_sub_agent && crate::prompt::SUBAGENT_GLOBAL_DENY.contains(&tool_name) {
            return Some(ToolResult::error(format!(
                "Tool '{tool_name}' is not available in sub-agent sessions"
            )));
        }

        // Read-only sessions must not mutate through dedicated write tools.
        // Bash/ChannelBash enforce the same policy inside their command
        // classification; these tools have no shell command to classify.
        let policy_guarded_mutation = is_policy_guarded_mutation(tool_name, args);
        if self.tool_execution_policy.write_policy == crate::WritePolicy::ReadOnly
            && policy_guarded_mutation
        {
            return Some(ToolResult::error(aish_i18n::t_with_args(
                "tools.read_only_blocked",
                &std::collections::HashMap::from([("tool".to_string(), tool_name.to_string())]),
            )));
        }

        let plan_state = self.plan_state.lock().unwrap().clone();
        let working_directory = std::env::current_dir().ok();
        let plan_mode_block =
            plan_mode_block_reason(&plan_state, tool_name, args, working_directory.as_deref());
        if let Some(message) = plan_mode_block {
            return Some(ToolResult::error(format!("Plan mode: {message}")));
        }

        // Approval memory: a remembered "yes" for this session lets an
        // identical call skip its preflight (and, for the shell tool, the
        // sandbox pre-run). Three rules keep it from widening trust:
        //   * `args["command"]` is a shell command only for the shell tool, so
        //     that shortcut is consulted for the shell tool alone. A tool whose
        //     arguments happen to carry an unrelated `command` key (an MCP
        //     server's, for example) must not inherit a bash approval and skip
        //     its whole preflight — including a refusal.
        //   * Shell commands are remembered by host + normalized command text
        //     and never when `sudo` is present, so a non-root approval cannot
        //     auto-authorize an elevated variant. MCP tools decide their own
        //     remembered approvals inside their preflight, in an arm ordered
        //     after the block arm, so a remembered "yes" can relax a
        //     confirmation but never a `trust: block`; the shortcut here is
        //     therefore skipped for them.
        //   * Sub-agents never consult memory at all: a remembered "yes" from
        //     the main chat must not bypass the sub-agent's read-only bash
        //     enforcement (issue #545 — the correction agent re-ran a
        //     user-approved sudo command with no prompt).
        let memory_command = args.get("command").and_then(|value| value.as_str());
        let memory_target = tool.approval_memory_key(args);
        let is_shell_command = tool_name == SHELL_COMMAND_TOOL;
        let is_sudo_shell_command = is_shell_command
            && memory_command.is_some_and(aish_security::sudo::command_contains_sudo);
        let memory_allowed = !self.approval_memory_disabled()
            && !tool_name.starts_with(MCP_TOOL_PREFIX)
            && !is_sudo_shell_command
            && ((is_shell_command
                && memory_command.is_some_and(|command| {
                    self.approval_memory
                        .as_ref()
                        .is_some_and(|memory| memory.lock().is_allowed(command))
                }))
                || memory_target.as_deref().is_some_and(|target| {
                    self.approval_memory
                        .as_ref()
                        .is_some_and(|memory| memory.lock().is_target_allowed(tool_name, target))
                }));
        if memory_allowed {
            self.emit_audit(AuditEvent::security_decision(
                chrono::Utc::now(),
                self.audit_session_uuid.clone(),
                None,
                None,
                memory_command.map(|c| self.redact(c)),
                "allow".to_string(),
                Some("remembered".to_string()),
                None,
                Some("LOW".to_string()),
            ));
            return None;
        }
        let ctx = crate::tool_context::ToolContext::for_session(self);
        let preflight = tool.preflight_with_context(args, &ctx);
        match preflight {
            PreflightResult::Allow => {
                self.emit_audit(AuditEvent::security_decision(
                    chrono::Utc::now(),
                    self.audit_session_uuid.clone(),
                    None,
                    None,
                    None,
                    "allow".to_string(),
                    None,
                    None,
                    Some("LOW".to_string()),
                ));
                None
            }
            PreflightResult::Confirm {
                message,
                reason,
                security,
            } => {
                let mut security = security.unwrap_or_else(|| {
                    PreflightSecurityContext::fallback(
                        tool_name.to_string(),
                        None,
                        message.clone(),
                        SecurityPanelMode::Confirm,
                    )
                });
                let reason = if reason.trim().is_empty() {
                    "Confirmation was required before execution."
                } else {
                    reason.trim()
                };
                let requires_explicit = security
                    .decision
                    .as_ref()
                    .is_some_and(|decision| decision.analysis.requires_explicit_confirmation);
                let command_rememberable = is_shell_command
                    && memory_command.is_some_and(|command| {
                        !aish_security::sudo::command_contains_sudo(command)
                            && !crate::approval_memory::normalize_command(command).is_empty()
                    });
                // Authoritative: derived from the live tool's stable target or a
                // rememberable shell command, overriding any tool context value.
                security.rememberable = !requires_explicit
                    && !self.approval_memory_disabled()
                    && (memory_target.is_some() || command_rememberable);
                let mut choice = if let Some(ref cb) = self.confirmation_callback {
                    cb(&security)
                } else if requires_explicit {
                    // Unattended / no approval UI: never auto-approve a
                    // confirmation that explicitly requires a human decision.
                    ApprovalChoice::Deny
                } else {
                    // No callback = allow once (backward compatible).
                    ApprovalChoice::Once
                };
                if requires_explicit && matches!(choice, ApprovalChoice::RememberSession) {
                    // Privileged-preview confirmations are one-shot.
                    choice = ApprovalChoice::Once;
                }
                if security.rememberable && matches!(choice, ApprovalChoice::RememberSession) {
                    if let Some(memory) = &self.approval_memory {
                        // Only the shell tool's confirmation speaks for a shell
                        // command: a panel raised for another tool (an MCP
                        // server's, say) must not teach the bash memory a
                        // command that was never run as a shell command.
                        if is_shell_command {
                            if let Some(command) = memory_command {
                                if !aish_security::sudo::command_contains_sudo(command) {
                                    memory.lock().remember(command);
                                }
                            }
                        }
                        if let Some(target) = memory_target.as_deref() {
                            memory.lock().remember_target(tool_name, target);
                        }
                    }
                }
                let (matched_rule, risk_level) = audit_security_info(&security);
                let audit_response = match choice {
                    ApprovalChoice::Once | ApprovalChoice::RememberSession => "yes",
                    ApprovalChoice::ReplyToAi => "reply",
                    ApprovalChoice::Deny => "no",
                };
                self.emit_audit(AuditEvent::security_decision(
                    chrono::Utc::now(),
                    self.audit_session_uuid.clone(),
                    None,
                    None,
                    security.target.as_ref().map(|t| self.redact(t)),
                    "confirm".to_string(),
                    Some(audit_response.to_string()),
                    matched_rule,
                    risk_level,
                ));
                match choice {
                    ApprovalChoice::Once | ApprovalChoice::RememberSession => None,
                    ApprovalChoice::ReplyToAi => Some(ToolResult::error(format!(
                        "User declined this tool call and asked for a different approach; it was NOT executed. \
                         Reason confirmation was requested: {reason}"
                    ))),
                    ApprovalChoice::Deny => Some(ToolResult::error(format!(
                        "User denied this tool call; it was NOT executed. This is a one-time user \
                         confirmation decision, not a security policy block. Do not retry it \
                         automatically and do not describe it as forbidden by policy or a sandbox \
                         restriction. Reason confirmation was requested: {reason}"
                    ))),
                }
            }
            PreflightResult::Block { message, security } => {
                let security = security.unwrap_or_else(|| {
                    PreflightSecurityContext::fallback(
                        tool_name.to_string(),
                        None,
                        message.clone(),
                        SecurityPanelMode::Blocked,
                    )
                });
                let (matched_rule, risk_level) = audit_security_info(&security);
                self.emit_audit(AuditEvent::security_decision(
                    chrono::Utc::now(),
                    self.audit_session_uuid.clone(),
                    None,
                    None,
                    security.target.as_ref().map(|t| self.redact(t)),
                    "block".to_string(),
                    None,
                    matched_rule,
                    risk_level,
                ));
                if let Some(ref cb) = self.security_notice_callback {
                    cb(&security);
                }
                Some(ToolResult {
                    ok: false,
                    output: format!("Blocked by security policy: {}", message),
                    meta: Some(serde_json::json!({
                        "dispatch_status": "short_circuit",
                        "reason": "security_blocked"
                    })),
                })
            }
        }
    }
}
