use std::path::Path;

use crate::decision::{RiskLevel, SandboxOffAction, SandboxStatus, SecurityAnalysis};
use crate::fallback::{FallbackRuleAssessment, FallbackRuleEngine};
use crate::policy::SecurityPolicy;
use crate::sandbox::error::SandboxReason;
use crate::sudo::command_contains_sudo;
use crate::types::{FsChange, MatchedRuleSummary};

#[derive(Debug, Clone, Default)]
pub(crate) struct SandboxDegradedDetails {
    pub(crate) error: Option<String>,
    pub(crate) exit_code: Option<i32>,
    pub(crate) cwd: Option<String>,
    pub(crate) repo_root: Option<String>,
}

impl SandboxDegradedDetails {
    pub(crate) fn with_error(mut self, error: impl Into<String>) -> Self {
        self.error = Some(error.into());
        self
    }

    pub(crate) fn with_exit_code(mut self, exit_code: i32) -> Self {
        self.exit_code = Some(exit_code);
        self
    }

    pub(crate) fn with_cwd(mut self, cwd: &Path) -> Self {
        self.cwd = Some(cwd.display().to_string());
        self
    }

    pub(crate) fn with_repo_root(mut self, repo_root: &Path) -> Self {
        self.repo_root = Some(repo_root.display().to_string());
        self
    }
}

pub(crate) fn analyze_sandbox_degraded(
    policy: &SecurityPolicy,
    fallback_engine: &FallbackRuleEngine,
    command: &str,
    reason: SandboxReason,
    details: SandboxDegradedDetails,
) -> SecurityAnalysis {
    match reason {
        SandboxReason::IdentityValidationFailed | SandboxReason::PrivilegeDropFailed => {
            analyze_hard_security_failure(reason, details)
        }

        SandboxReason::PrivilegedPreviewUnavailable => analyze_privileged_preview_unavailable(
            policy,
            fallback_engine,
            command,
            reason,
            details,
        ),

        SandboxReason::SandboxDisabled
        | SandboxReason::SandboxDisabledByPolicy
        | SandboxReason::SandboxIpcUnavailable => {
            if command_contains_sudo(command) {
                analyze_privileged_preview_unavailable(
                    policy,
                    fallback_engine,
                    command,
                    SandboxReason::PrivilegedPreviewUnavailable,
                    details,
                )
            } else {
                analyze_with_optional_fallback(policy, fallback_engine, command, reason, details)
            }
        }

        SandboxReason::BadRequest
        | SandboxReason::RequestTooLarge
        | SandboxReason::SandboxIpcTimeout
        | SandboxReason::SandboxIpcProtocolError
        | SandboxReason::SandboxIpcFailed
        | SandboxReason::SandboxTimeout
        | SandboxReason::SandboxExecuteFailed
        | SandboxReason::SandboxCleanupFailed
        | SandboxReason::SandboxException
        | SandboxReason::SandboxFailed
        | SandboxReason::CommandNotFound => {
            if command_contains_sudo(command) {
                analyze_privileged_preview_unavailable(
                    policy,
                    fallback_engine,
                    command,
                    SandboxReason::PrivilegedPreviewUnavailable,
                    details,
                )
            } else {
                analyze_with_action(SandboxOffAction::Confirm, reason, details)
            }
        }

        SandboxReason::SandboxUnavailable
        | SandboxReason::CwdOutsideRepoRoot
        | SandboxReason::OverlayMountFailed
        | SandboxReason::OverlayPermFailed
        | SandboxReason::BindMountFailed
        | SandboxReason::RemountRoFailed => {
            if command_contains_sudo(command) {
                analyze_privileged_preview_unavailable(
                    policy,
                    fallback_engine,
                    command,
                    SandboxReason::PrivilegedPreviewUnavailable,
                    details,
                )
            } else {
                analyze_with_action(policy.sandbox_off_action, reason, details)
            }
        }
    }
}

/// A non-root peer asked for sudo dynamic preflight, which is intentionally
/// refused in P0. Keep static high-risk policy blocks, otherwise require an
/// explicit one-shot user confirmation that discloses the missing preflight.
fn analyze_privileged_preview_unavailable(
    policy: &SecurityPolicy,
    fallback_engine: &FallbackRuleEngine,
    command: &str,
    reason: SandboxReason,
    details: SandboxDegradedDetails,
) -> SecurityAnalysis {
    let assessment = fallback_engine.assess_disabled_command_deep(command);
    let note = aish_i18n::t("security.risk_reason.privileged_preview_unavailable");
    let prompt = aish_i18n::t("shell.security.fallback.privileged_preview_unavailable_confirm");

    if let Some(assessment) = assessment.as_ref() {
        if assessment.level == RiskLevel::High {
            let mut analysis = analysis_from_fallback(policy, assessment, reason, details);
            push_note(&mut analysis.reasons, &note);
            analysis.fail_open = false;
            analysis.requires_explicit_confirmation = false;
            return analysis;
        }
    }

    if policy.sandbox_off_action == SandboxOffAction::Block
        || (assessment.is_none() && policy.default_risk_level == RiskLevel::High)
    {
        let mut analysis = analyze_with_action(SandboxOffAction::Block, reason, details);
        push_note(&mut analysis.reasons, &note);
        analysis.fail_open = false;
        analysis.requires_explicit_confirmation = false;
        return analysis;
    }

    let mut analysis = match assessment.as_ref() {
        Some(assessment) => analysis_from_fallback(policy, assessment, reason, details),
        None => analyze_with_action(SandboxOffAction::Confirm, reason, details),
    };
    analysis.risk_level = RiskLevel::Medium;
    analysis.fail_open = false;
    analysis.requires_explicit_confirmation = true;
    analysis.sandbox_off_action = Some(SandboxOffAction::Confirm);
    analysis.confirm_message = Some(prompt);
    push_note(&mut analysis.reasons, &note);
    analysis
}

fn analyze_hard_security_failure(
    reason: SandboxReason,
    details: SandboxDegradedDetails,
) -> SecurityAnalysis {
    let note_key = match reason {
        SandboxReason::IdentityValidationFailed => {
            "security.risk_reason.identity_validation_failed"
        }
        SandboxReason::PrivilegeDropFailed => "security.risk_reason.privilege_drop_failed",
        _ => "security.risk_reason.identity_validation_failed",
    };
    let note = aish_i18n::t(note_key);
    let mut analysis = analyze_with_action(SandboxOffAction::Block, reason, details);
    analysis.risk_level = RiskLevel::High;
    analysis.fail_open = false;
    analysis.requires_explicit_confirmation = false;
    analysis.confirm_message = None;
    analysis.reasons = vec![note];
    analysis
}

fn push_note(reasons: &mut Vec<String>, note: &str) {
    let note = note.trim();
    if !note.is_empty() && !reasons.iter().any(|reason| reason == note) {
        reasons.push(note.to_string());
    }
}

fn analyze_with_optional_fallback(
    policy: &SecurityPolicy,
    fallback_engine: &FallbackRuleEngine,
    command: &str,
    reason: SandboxReason,
    details: SandboxDegradedDetails,
) -> SecurityAnalysis {
    match fallback_engine.assess_disabled_command(command) {
        Some(assessment) => analysis_from_fallback(policy, &assessment, reason, details),
        None => analyze_with_action(policy.sandbox_off_action, reason, details),
    }
}

fn analyze_with_action(
    effective_action: SandboxOffAction,
    reason: SandboxReason,
    details: SandboxDegradedDetails,
) -> SecurityAnalysis {
    let risk_level = risk_for_action(effective_action);
    let mut reasons = vec![format!(
        "sandbox degraded because {}; using {}",
        reason.as_str(),
        effective_action.as_str()
    )];
    if let Some(exit_code) = details.exit_code {
        reasons.push(format!("sandbox exit_code: {}", exit_code));
    }
    if let (Some(cwd), Some(repo_root)) = (&details.cwd, &details.repo_root) {
        reasons.push(format!("cwd={}, repo_root={}", cwd, repo_root));
    }

    SecurityAnalysis {
        risk_level,
        reasons,
        fail_open: effective_action == SandboxOffAction::Allow,
        sandbox_off_action: Some(effective_action),
        sandbox: sandbox_status(reason, details),
        ..SecurityAnalysis::default()
    }
}

fn analysis_from_fallback(
    policy: &SecurityPolicy,
    assessment: &FallbackRuleAssessment,
    reason: SandboxReason,
    details: SandboxDegradedDetails,
) -> SecurityAnalysis {
    let primary_rule = &assessment.primary_rule;
    let reasons = if let Some(rule_reason) = primary_rule.reason.as_ref() {
        vec![rule_reason.clone()]
    } else {
        assessment.reasons.iter().take(1).cloned().collect()
    };

    SecurityAnalysis {
        risk_level: assessment.level,
        reasons,
        changes: assessment
            .matched_paths
            .iter()
            .map(|path| FsChange {
                path: path.clone(),
                kind: "fallback_deleted".to_string(),
                detail: None,
            })
            .collect(),
        impact_description: primary_rule.description.clone().unwrap_or_default(),
        suggested_alternatives: parse_suggestions(primary_rule.suggestion.as_deref()),
        confirm_message: primary_rule.confirm_message.clone(),
        fail_open: false,
        requires_explicit_confirmation: false,
        fallback_rule_matched: true,
        matched_rule: Some(MatchedRuleSummary {
            id: primary_rule.rule_id.clone(),
            name: primary_rule.name.clone(),
            pattern: primary_rule.pattern.clone(),
        }),
        matched_paths: assessment.matched_paths.clone(),
        sandbox_off_action: Some(policy.sandbox_off_action),
        sandbox: sandbox_status(reason, details),
        detected_secrets: None,
    }
}

fn sandbox_status(reason: SandboxReason, details: SandboxDegradedDetails) -> SandboxStatus {
    SandboxStatus {
        enabled: false,
        reason: Some(reason.as_str().to_string()),
        error: details.error,
        exit_code: details.exit_code,
        cwd: details.cwd,
        repo_root: details.repo_root,
    }
}

fn parse_suggestions(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn risk_for_action(action: SandboxOffAction) -> RiskLevel {
    match action {
        SandboxOffAction::Allow => RiskLevel::Low,
        SandboxOffAction::Confirm => RiskLevel::Medium,
        SandboxOffAction::Block => RiskLevel::High,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use super::{analyze_sandbox_degraded, SandboxDegradedDetails};
    use crate::decision::{RiskLevel, SandboxOffAction};
    use crate::fallback::FallbackRuleEngine;
    use crate::policy::{PolicyRule, SecurityPolicy};
    use crate::sandbox::error::SandboxReason;

    fn policy_with_rule_and_action(
        rule: Option<PolicyRule>,
        action: SandboxOffAction,
    ) -> SecurityPolicy {
        SecurityPolicy {
            enable_sandbox: true,
            sandbox_off_action: action,
            rules: rule.into_iter().collect(),
            ..SecurityPolicy::default()
        }
    }

    #[test]
    fn disabled_reason_uses_fallback_rule_when_available() {
        let policy = policy_with_rule_and_action(
            Some(PolicyRule {
                pattern: "/etc/**".to_string(),
                risk: RiskLevel::High,
                description: Some("etc protected".to_string()),
                operations: Some(BTreeSet::from(["DELETE".to_string()])),
                command_list: Some(BTreeSet::from(["rm".to_string()])),
                exclude: None,
                rule_id: Some("H-001".to_string()),
                name: Some("protect etc".to_string()),
                reason: Some("system config is protected".to_string()),
                confirm_message: None,
                suggestion: Some("edit manually".to_string()),
            }),
            SandboxOffAction::Allow,
        );
        let engine = FallbackRuleEngine::new(policy.clone());

        let analysis = analyze_sandbox_degraded(
            &policy,
            &engine,
            "rm -rf /etc/aish",
            SandboxReason::SandboxDisabled,
            SandboxDegradedDetails::default(),
        );

        assert_eq!(analysis.risk_level, RiskLevel::High);
        assert!(analysis.fallback_rule_matched);
        assert_eq!(analysis.matched_paths, vec!["/etc/aish"]);
        assert_eq!(analysis.sandbox.reason.as_deref(), Some("sandbox_disabled"));
        assert_eq!(analysis.suggested_alternatives, vec!["edit manually"]);
    }

    #[test]
    fn ipc_timeout_forces_confirm_without_fallback() {
        let policy = policy_with_rule_and_action(None, SandboxOffAction::Allow);
        let engine = FallbackRuleEngine::new(policy.clone());

        let analysis = analyze_sandbox_degraded(
            &policy,
            &engine,
            "echo hi",
            SandboxReason::SandboxIpcTimeout,
            SandboxDegradedDetails::default().with_error("timed out"),
        );

        assert_eq!(analysis.risk_level, RiskLevel::Medium);
        assert!(!analysis.fallback_rule_matched);
        assert!(!analysis.fail_open);
        assert_eq!(analysis.sandbox_off_action, Some(SandboxOffAction::Confirm));
        assert_eq!(analysis.sandbox.error.as_deref(), Some("timed out"));
    }

    #[test]
    fn cwd_outside_repo_root_uses_policy_action_without_fallback() {
        let policy = policy_with_rule_and_action(None, SandboxOffAction::Block);
        let engine = FallbackRuleEngine::new(policy.clone());

        let analysis = analyze_sandbox_degraded(
            &policy,
            &engine,
            "echo hi",
            SandboxReason::CwdOutsideRepoRoot,
            SandboxDegradedDetails::default()
                .with_cwd(Path::new("/tmp/outside"))
                .with_repo_root(Path::new("/repo")),
        );

        assert_eq!(analysis.risk_level, RiskLevel::High);
        assert!(!analysis.fallback_rule_matched);
        assert_eq!(analysis.sandbox_off_action, Some(SandboxOffAction::Block));
        assert_eq!(analysis.sandbox.cwd.as_deref(), Some("/tmp/outside"));
        assert_eq!(analysis.sandbox.repo_root.as_deref(), Some("/repo"));
    }

    #[test]
    fn ipc_unavailable_without_fallback_uses_policy_allow_and_fail_open() {
        let policy = policy_with_rule_and_action(None, SandboxOffAction::Allow);
        let engine = FallbackRuleEngine::new(policy.clone());

        let analysis = analyze_sandbox_degraded(
            &policy,
            &engine,
            "echo hi",
            SandboxReason::SandboxIpcUnavailable,
            SandboxDegradedDetails::default(),
        );

        assert_eq!(analysis.risk_level, RiskLevel::Low);
        assert!(analysis.fail_open);
        assert_eq!(analysis.sandbox_off_action, Some(SandboxOffAction::Allow));
    }

    #[test]
    fn execute_failed_with_exit_code_records_reason_and_confirms() {
        let policy = policy_with_rule_and_action(None, SandboxOffAction::Block);
        let engine = FallbackRuleEngine::new(policy.clone());

        let analysis = analyze_sandbox_degraded(
            &policy,
            &engine,
            "rm -rf /etc/aish",
            SandboxReason::SandboxExecuteFailed,
            SandboxDegradedDetails::default().with_exit_code(7),
        );

        assert_eq!(analysis.risk_level, RiskLevel::Medium);
        assert_eq!(
            analysis.sandbox.reason.as_deref(),
            Some("sandbox_execute_failed")
        );
        assert_eq!(analysis.sandbox.exit_code, Some(7));
        assert_eq!(analysis.sandbox_off_action, Some(SandboxOffAction::Confirm));
        assert!(analysis
            .reasons
            .iter()
            .any(|reason| reason.contains("exit_code: 7")));
    }

    #[test]
    fn privileged_preview_unavailable_requires_explicit_confirmation() {
        let policy = policy_with_rule_and_action(None, SandboxOffAction::Allow);
        let engine = FallbackRuleEngine::new(policy.clone());

        let analysis = analyze_sandbox_degraded(
            &policy,
            &engine,
            "sudo echo hi",
            SandboxReason::PrivilegedPreviewUnavailable,
            SandboxDegradedDetails::default(),
        );

        assert_eq!(analysis.risk_level, RiskLevel::Medium);
        assert!(!analysis.fail_open);
        assert!(analysis.requires_explicit_confirmation);
        assert_eq!(analysis.sandbox_off_action, Some(SandboxOffAction::Confirm));
        assert_eq!(
            analysis.sandbox.reason.as_deref(),
            Some("privileged_preview_unavailable")
        );
        assert!(analysis
            .confirm_message
            .as_deref()
            .is_some_and(|message| message.contains("sudo")));
    }

    #[test]
    fn privileged_preview_unavailable_high_static_rule_blocks() {
        let policy = policy_with_rule_and_action(
            Some(PolicyRule {
                pattern: "/etc/**".to_string(),
                risk: RiskLevel::High,
                description: Some("etc protected".to_string()),
                operations: Some(BTreeSet::from(["DELETE".to_string()])),
                command_list: None,
                exclude: None,
                rule_id: Some("H-SEC-001".to_string()),
                name: Some("protect etc".to_string()),
                reason: Some("system config is protected".to_string()),
                confirm_message: None,
                suggestion: None,
            }),
            SandboxOffAction::Allow,
        );
        let engine = FallbackRuleEngine::new(policy.clone());

        let analysis = analyze_sandbox_degraded(
            &policy,
            &engine,
            "sudo rm -f /etc/aish/security_policy.yaml && ls -l /etc/aish/",
            SandboxReason::PrivilegedPreviewUnavailable,
            SandboxDegradedDetails::default(),
        );

        assert_eq!(analysis.risk_level, RiskLevel::High);
        assert!(!analysis.fail_open);
        assert!(!analysis.requires_explicit_confirmation);
        assert!(analysis.fallback_rule_matched);
        assert_eq!(
            analysis.matched_rule.as_ref().and_then(|r| r.id.as_deref()),
            Some("H-SEC-001")
        );
    }

    #[test]
    fn privileged_preview_unavailable_policy_block_blocks() {
        let policy = policy_with_rule_and_action(None, SandboxOffAction::Block);
        let engine = FallbackRuleEngine::new(policy.clone());

        let analysis = analyze_sandbox_degraded(
            &policy,
            &engine,
            "sudo echo hi",
            SandboxReason::PrivilegedPreviewUnavailable,
            SandboxDegradedDetails::default(),
        );

        assert_eq!(analysis.risk_level, RiskLevel::High);
        assert!(!analysis.fail_open);
        assert!(!analysis.requires_explicit_confirmation);
        assert_eq!(analysis.sandbox_off_action, Some(SandboxOffAction::Block));
    }

    #[test]
    fn identity_validation_failed_and_privilege_drop_failed_hard_block() {
        let policy = policy_with_rule_and_action(None, SandboxOffAction::Allow);
        let engine = FallbackRuleEngine::new(policy.clone());

        for (reason, expected) in [
            (
                SandboxReason::IdentityValidationFailed,
                "identity_validation_failed",
            ),
            (SandboxReason::PrivilegeDropFailed, "privilege_drop_failed"),
        ] {
            let analysis = analyze_sandbox_degraded(
                &policy,
                &engine,
                "echo hi",
                reason,
                SandboxDegradedDetails::default().with_error("stage"),
            );

            assert_eq!(analysis.risk_level, RiskLevel::High);
            assert!(!analysis.fail_open);
            assert!(!analysis.requires_explicit_confirmation);
            assert_eq!(analysis.sandbox_off_action, Some(SandboxOffAction::Block));
            assert_eq!(analysis.sandbox.reason.as_deref(), Some(expected));
        }
    }

    #[test]
    fn sudo_command_with_sandbox_unavailable_requires_explicit_confirmation() {
        let policy = policy_with_rule_and_action(None, SandboxOffAction::Allow);
        let engine = FallbackRuleEngine::new(policy.clone());

        let ordinary = analyze_sandbox_degraded(
            &policy,
            &engine,
            "echo hi",
            SandboxReason::SandboxIpcUnavailable,
            SandboxDegradedDetails::default(),
        );
        assert_eq!(ordinary.risk_level, RiskLevel::Low);
        assert!(ordinary.fail_open);

        let sudo = analyze_sandbox_degraded(
            &policy,
            &engine,
            "echo hi && sudo id",
            SandboxReason::SandboxIpcUnavailable,
            SandboxDegradedDetails::default(),
        );
        assert_eq!(sudo.risk_level, RiskLevel::Medium);
        assert!(!sudo.fail_open);
        assert!(sudo.requires_explicit_confirmation);
        assert_eq!(
            sudo.sandbox.reason.as_deref(),
            Some("privileged_preview_unavailable")
        );
    }

    #[test]
    fn sudo_command_with_sandbox_unavailable_still_blocks_high_static_rule() {
        let policy = policy_with_rule_and_action(
            Some(PolicyRule {
                pattern: "/etc/**".to_string(),
                risk: RiskLevel::High,
                description: None,
                operations: Some(BTreeSet::from(["DELETE".to_string()])),
                command_list: Some(BTreeSet::from(["rm".to_string()])),
                exclude: None,
                rule_id: Some("H-001".to_string()),
                name: Some("protect etc".to_string()),
                reason: Some("etc protected".to_string()),
                confirm_message: None,
                suggestion: None,
            }),
            SandboxOffAction::Allow,
        );
        let engine = FallbackRuleEngine::new(policy.clone());

        let analysis = analyze_sandbox_degraded(
            &policy,
            &engine,
            "echo hi && sudo rm -rf /etc/aish",
            SandboxReason::SandboxIpcUnavailable,
            SandboxDegradedDetails::default(),
        );

        assert_eq!(analysis.risk_level, RiskLevel::High);
        assert!(!analysis.fail_open);
        assert!(!analysis.requires_explicit_confirmation);
    }
}
