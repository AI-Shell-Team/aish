use serde_json::{json, Value};

use aish_llm::{PreflightResult, PreflightSecurityContext, SecurityPanelMode, ToolContext};
use aish_security::{MatchedRuleSummary, RiskLevel, SecurityAnalysis, SecurityDecision};

use crate::config::ServerSettings;
use crate::trust::{self, TrustDecision};
use crate::types::{args_summary, SideEffects, TrustLevel};

use super::render::strings;
use super::CONFIRM_ARGS_SUMMARY_LEN;

/// Shared trust decision for one concrete `tools/call`.
///
/// Both exposure modes end here, so the policy cannot drift: a call is
/// auto-approved only when the user trusted that tool and its effective side
/// effects are `read`, otherwise it asks, and a blocked tool never runs.
pub(super) fn trust_preflight(
    registry_name: &str,
    settings: &ServerSettings,
    tool: &str,
    reported: Option<SideEffects>,
    arguments: &Value,
    ctx: &ToolContext<'_>,
) -> PreflightResult {
    let server = settings.name.clone();
    let effective = trust::combine_side_effects(settings.side_effects, reported);
    let trust_level = if ctx.policy.write_policy == aish_llm::WritePolicy::ReadOnly
        && effective != SideEffects::Read
    {
        TrustLevel::Block
    } else {
        settings.effective_trust(tool)
    };
    let summary = args_summary(arguments, CONFIRM_ARGS_SUMMARY_LEN);

    match trust::evaluate_call_trust(trust_level, effective) {
        TrustDecision::Allow => PreflightResult::Allow,
        TrustDecision::Block => {
            let analysis = build_analysis(
                RiskLevel::High,
                &server,
                tool,
                trust_level,
                settings.side_effects,
                reported,
                &summary,
            );
            let message = aish_i18n::t_with_args(
                "shell.mcp.blocked_message",
                &strings(&[("server", server.as_str()), ("tool", tool)]),
            );
            PreflightResult::Block {
                message: message.clone(),
                security: Some(PreflightSecurityContext {
                    tool_name: registry_name.to_string(),
                    target: Some(format!("{server}/{tool}")),
                    message,
                    mode: SecurityPanelMode::Blocked,
                    decision: Some(SecurityDecision::block(RiskLevel::High, analysis)),
                    rememberable: false,
                }),
            }
        }
        TrustDecision::Confirm => {
            // A remembered approval for this exact call relaxes the
            // confirmation. This is checked here, after the block arm, because
            // `trust: block` is the strongest statement a user can make and
            // always wins — which is also why the session-level shortcut in
            // `run_tool_preflight` is skipped for MCP tools.
            if ctx
                .session
                .is_approval_remembered(registry_name, &call_memory_key(&server, tool, arguments))
            {
                return PreflightResult::Allow;
            }
            // The confirm path never escalates to High: read-only calls are
            // Low, anything that might write or reach the network is Medium.
            let risk = if effective == SideEffects::Read {
                RiskLevel::Low
            } else {
                RiskLevel::Medium
            };
            let analysis = build_analysis(
                risk,
                &server,
                tool,
                trust_level,
                settings.side_effects,
                reported,
                &summary,
            );
            let message = aish_i18n::t_with_args(
                "shell.mcp.confirm_message",
                &strings(&[
                    ("server", server.as_str()),
                    ("tool", tool),
                    ("side_effects", effective.as_str()),
                    ("args", summary.as_str()),
                ]),
            );
            PreflightResult::Confirm {
                message: message.clone(),
                reason: message.clone(),
                security: Some(PreflightSecurityContext {
                    tool_name: registry_name.to_string(),
                    target: Some(format!("{server}/{tool}")),
                    message,
                    mode: SecurityPanelMode::Confirm,
                    decision: Some(SecurityDecision::confirm(risk, analysis)),
                    rememberable: false,
                }),
            }
        }
    }
}

/// Build the security analysis shown in the approval/block panel for a `call`.
///
/// The reasons entry is a single multi-line string: the panel surfaces only the
/// first non-internal reason, so packing every detail line into it keeps them
/// all visible (the panel wraps the string line by line).
fn build_analysis(
    risk: RiskLevel,
    server: &str,
    tool: &str,
    trust_level: crate::types::TrustLevel,
    declared: SideEffects,
    reported: Option<SideEffects>,
    summary: &str,
) -> SecurityAnalysis {
    let identity = format!("mcp:{server}:{tool}");
    let reported_label = reported.map(SideEffects::as_str).unwrap_or("none");
    let reasons = vec![format!(
        "{}\n{}\n{}\n{}",
        aish_i18n::t_with_args(
            "shell.mcp.reason_server",
            &strings(&[("server", server), ("tool", tool)]),
        ),
        aish_i18n::t_with_args(
            "shell.mcp.reason_side_effects",
            &strings(&[
                ("declared", declared.as_str()),
                ("reported", reported_label)
            ]),
        ),
        aish_i18n::t_with_args("shell.mcp.reason_arguments", &strings(&[("args", summary)]),),
        aish_i18n::t_with_args(
            "shell.mcp.reason_trust",
            &strings(&[("trust", trust_level.as_str())]),
        ),
    )];

    let mut analysis = SecurityAnalysis::default();
    analysis.risk_level = risk;
    analysis.reasons = reasons;
    analysis.matched_rule = Some(MatchedRuleSummary {
        id: Some(identity.clone()),
        name: Some(tool.to_string()),
        pattern: identity,
    });
    analysis.suggested_alternatives = vec![aish_i18n::t_with_args(
        "shell.mcp.alternative_hint",
        &strings(&[("server", server), ("tool", tool)]),
    )];
    analysis
}

/// The call's `arguments` value as it will be sent to the server.
pub(super) fn call_arguments(args: &Value) -> Value {
    match args.get("arguments") {
        Some(value) if !value.is_null() => value.clone(),
        _ => json!({}),
    }
}

/// Approval-memory key of one exact remote call: server, tool, argument digest.
///
/// One helper for both exposure modes and for the trust preflight, so the key a
/// confirmed call remembers is exactly the key a later identical call looks up,
/// and the digest is always taken over the arguments that reach the server.
pub(super) fn call_memory_key(server: &str, tool: &str, arguments: &Value) -> String {
    format!("mcp:{server}:{tool}#{}", trust::args_digest(arguments))
}
