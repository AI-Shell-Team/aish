use std::fmt;

use serde::{Deserialize, Serialize};

use crate::types::{FsChange, MatchedRuleSummary};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "UPPERCASE")]
pub enum RiskLevel {
    #[default]
    Low,
    Medium,
    High,
}

impl RiskLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "LOW",
            Self::Medium => "MEDIUM",
            Self::High => "HIGH",
        }
    }
}

impl fmt::Display for RiskLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "UPPERCASE")]
pub enum SandboxOffAction {
    #[default]
    Allow,
    Confirm,
    Block,
}

impl SandboxOffAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "ALLOW",
            Self::Confirm => "CONFIRM",
            Self::Block => "BLOCK",
        }
    }
}

impl fmt::Display for SandboxOffAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SandboxStatus {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityAnalysis {
    #[serde(default)]
    pub risk_level: RiskLevel,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default)]
    pub changes: Vec<FsChange>,
    #[serde(default)]
    pub impact_description: String,
    #[serde(default)]
    pub suggested_alternatives: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm_message: Option<String>,
    #[serde(default)]
    pub fail_open: bool,
    /// True when execution must not be auto-approved without a real user
    /// decision (for example, a sudo command that could not be preflighted).
    #[serde(default)]
    pub requires_explicit_confirmation: bool,
    #[serde(default)]
    pub fallback_rule_matched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_rule: Option<MatchedRuleSummary>,
    #[serde(default)]
    pub matched_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_off_action: Option<SandboxOffAction>,
    #[serde(default)]
    pub sandbox: SandboxStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_secrets: Option<Vec<crate::secret::SecretMatch>>,
}

impl Default for SecurityAnalysis {
    fn default() -> Self {
        Self {
            risk_level: RiskLevel::Low,
            reasons: Vec::new(),
            changes: Vec::new(),
            impact_description: String::new(),
            suggested_alternatives: Vec::new(),
            confirm_message: None,
            fail_open: false,
            requires_explicit_confirmation: false,
            fallback_rule_matched: false,
            matched_rule: None,
            matched_paths: Vec::new(),
            sandbox_off_action: None,
            sandbox: SandboxStatus::default(),
            detected_secrets: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityDecision {
    pub level: RiskLevel,
    pub allow: bool,
    pub require_confirmation: bool,
    pub analysis: SecurityAnalysis,
}

impl SecurityDecision {
    pub fn allow(level: RiskLevel, analysis: SecurityAnalysis) -> Self {
        Self {
            level,
            allow: true,
            require_confirmation: false,
            analysis,
        }
    }

    pub fn confirm(level: RiskLevel, analysis: SecurityAnalysis) -> Self {
        Self {
            level,
            allow: true,
            require_confirmation: true,
            analysis,
        }
    }

    pub fn block(level: RiskLevel, analysis: SecurityAnalysis) -> Self {
        Self {
            level,
            allow: false,
            require_confirmation: false,
            analysis,
        }
    }

    /// Return a short declarative reason for why confirmation was requested.
    ///
    /// This is the model-facing counterpart of the panel question
    /// (`analysis.confirm_message`), which may end with "Continue?" and is
    /// meaningless once the user has already denied the call. The result is
    /// never a question, so denial results can quote it safely.
    pub fn confirmation_reason(&self) -> String {
        let analysis = &self.analysis;
        if analysis.sandbox.reason.as_deref() == Some("privileged_preview_unavailable") {
            let note = aish_i18n::t("security.risk_reason.privileged_preview_unavailable");
            if !note.trim().is_empty()
                && note != "security.risk_reason.privileged_preview_unavailable"
            {
                return note;
            }
        }
        let impact = analysis.impact_description.trim();
        if !impact.is_empty() {
            return impact.to_string();
        }
        if let Some(reason) = analysis
            .reasons
            .iter()
            .find(|reason| !is_internal_security_reason(reason))
        {
            let reason = reason.trim();
            if !reason.is_empty() {
                return reason.to_string();
            }
        }
        if let Some(name) = analysis
            .matched_rule
            .as_ref()
            .and_then(|rule| rule.name.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            return name.to_string();
        }
        "This tool call requires confirmation before execution.".to_string()
    }
}

/// Whether a security-analysis reason is internal sandbox bookkeeping
/// rather than something a person or model should read as the reason for a
/// confirmation.
pub fn is_internal_security_reason(reason: &str) -> bool {
    [
        "sandbox degraded because ",
        "sandbox exit_code:",
        "policy fallback rule matched for command ",
        "matched paths: ",
        "sandbox matched ",
        "sandbox observed no filesystem changes;",
        "sandbox changes matched no policy rule;",
        "unmatched paths: ",
        "sandbox change list was truncated;",
        "sandbox execution returned non-zero exit code ",
    ]
    .iter()
    .any(|prefix| reason.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::{RiskLevel, SandboxOffAction, SandboxStatus, SecurityAnalysis, SecurityDecision};

    #[test]
    fn risk_level_display_uses_python_compatible_values() {
        assert_eq!(RiskLevel::Low.to_string(), "LOW");
        assert_eq!(RiskLevel::Medium.to_string(), "MEDIUM");
        assert_eq!(RiskLevel::High.to_string(), "HIGH");
    }

    #[test]
    fn sandbox_off_action_display_uses_python_compatible_values() {
        assert_eq!(SandboxOffAction::Allow.to_string(), "ALLOW");
        assert_eq!(SandboxOffAction::Confirm.to_string(), "CONFIRM");
        assert_eq!(SandboxOffAction::Block.to_string(), "BLOCK");
    }

    #[test]
    fn decision_constructors_set_expected_flags() {
        let analysis = SecurityAnalysis::default();

        let allow = SecurityDecision::allow(RiskLevel::Low, analysis.clone());
        assert!(allow.allow);
        assert!(!allow.require_confirmation);

        let confirm = SecurityDecision::confirm(RiskLevel::Medium, analysis.clone());
        assert!(confirm.allow);
        assert!(confirm.require_confirmation);

        let block = SecurityDecision::block(RiskLevel::High, analysis);
        assert!(!block.allow);
        assert!(!block.require_confirmation);
    }

    #[test]
    fn sandbox_status_defaults_to_disabled_without_details() {
        assert!(!SandboxStatus::default().enabled);
        assert_eq!(SandboxStatus::default().reason, None);
        assert_eq!(SandboxStatus::default().error, None);
        assert_eq!(SandboxStatus::default().exit_code, None);
    }

    #[test]
    fn security_analysis_default_has_no_detected_secrets() {
        let analysis = SecurityAnalysis::default();
        assert!(analysis.detected_secrets.is_none());
    }

    #[test]
    fn security_analysis_serializes_detected_secrets_roundtrip() {
        let analysis = SecurityAnalysis {
            detected_secrets: Some(vec![crate::secret::SecretMatch {
                pattern_name: "Test Key".to_string(),
                start: 5,
                end: 20,
                secret_type: crate::secret::SecretType::ApiKey,
            }]),
            ..Default::default()
        };
        let json = serde_json::to_string(&analysis).unwrap();
        let deserialized: SecurityAnalysis = serde_json::from_str(&json).unwrap();
        assert!(deserialized.detected_secrets.is_some());
        assert_eq!(deserialized.detected_secrets.unwrap().len(), 1);
    }
}
