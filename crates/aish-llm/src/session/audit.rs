use std::sync::{Arc, Mutex};

use aish_core::{AuditEvent, AuditSink};
use aish_security::secret::{redact_secrets, SecretScanner};

use crate::types::*;

use super::LlmSession;

pub(super) fn audit_security_info(
    security: &PreflightSecurityContext,
) -> (Option<String>, Option<String>) {
    let Some(ref decision) = security.decision else {
        return (None, None);
    };
    let rule = decision
        .analysis
        .matched_rule
        .as_ref()
        .and_then(|r| r.id.clone().or(r.name.clone()));
    let level = match decision.level {
        aish_security::RiskLevel::Low => "LOW",
        aish_security::RiskLevel::Medium => "MEDIUM",
        aish_security::RiskLevel::High => "HIGH",
    };
    (rule, Some(level.to_string()))
}

impl LlmSession {
    /// Install the secret scanner applied to every tool result before it is
    /// placed in the conversation, emitted to observers, or audited.
    pub fn set_tool_output_scanner(&mut self, scanner: SecretScanner) {
        self.tool_output_scanner = Some(scanner);
    }

    /// Redact secret values using the session's installed tool-output scanner.
    pub fn redact_sensitive_text(&self, text: &str) -> String {
        match &self.tool_output_scanner {
            Some(scanner) => redact_secrets(text, scanner),
            None => text.to_string(),
        }
    }

    pub(super) fn redact_tool_output(&self, result: &mut ToolResult) {
        result.output = self.redact_sensitive_text(&result.output);
    }

    /// Redact historical outbound messages so a session loaded from pre-fix
    /// storage cannot replay raw tool results to the model.
    pub(super) fn redact_outbound_message(&self, message: &mut ChatMessage) {
        if self.tool_output_scanner.is_none()
            || !matches!(message.role.as_str(), "tool" | "assistant")
        {
            return;
        }
        if let Some(content) = &mut message.content {
            match content {
                MessageContent::Text(text) => *text = self.redact_sensitive_text(text),
                MessageContent::Blocks(blocks) => {
                    for block in blocks {
                        if let ContentBlock::Text { text } = block {
                            *text = self.redact_sensitive_text(text);
                        }
                    }
                }
            }
        }
        if let Some(reasoning) = &mut message.reasoning_content {
            *reasoning = self.redact_sensitive_text(reasoning);
        }
    }

    /// Wire up the audit sink and identity context for tool-call / security
    /// audit instrumentation.  When `sink` is set, [`execute_tool`] and
    /// [`run_tool_preflight`] emit audit events.
    ///
    /// `host` is a shared mutex so nested SSH host changes (detected by the
    /// PTY forwarding loop) are reflected in every audit event without
    /// requiring a new `set_audit_context` call.
    pub fn set_audit_context(
        &mut self,
        sink: Arc<dyn AuditSink>,
        redactor: Option<Arc<dyn Fn(&str) -> String + Send + Sync>>,
        session_uuid: String,
        user: Option<String>,
        host: Option<Arc<Mutex<Option<String>>>>,
    ) {
        self.audit_sink = Some(sink);
        self.audit_redactor = redactor;
        self.audit_session_uuid = Some(session_uuid);
        self.audit_user = user;
        self.audit_host = host;
    }

    /// Update only the session UUID recorded in audit events. Called when
    /// the shell switches sessions (/resume, /sessions, /fork) so subsequent
    /// ai_tool / security_decision events attribute to the new session.
    pub fn set_audit_session_uuid(&mut self, session_uuid: String) {
        self.audit_session_uuid = Some(session_uuid);
    }

    pub(super) fn redact(&self, text: &str) -> String {
        match self.audit_redactor {
            Some(ref r) => r(text),
            None => text.to_string(),
        }
    }

    /// Resolve the current (user, host) pair from the shared host mutex.
    /// The mutex value uses `user@host` format (from SSH command parsing);
    /// we split it into separate fields.  Falls back to `audit_user` when
    /// the mutex is absent or has no user@ prefix.
    fn current_audit_identity(&self) -> (Option<String>, Option<String>) {
        let raw = self
            .audit_host
            .as_ref()
            .and_then(|h| h.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .filter(|s| !s.is_empty());

        match &raw {
            Some(val) => {
                let (user, host) = val
                    .split_once('@')
                    .map(|(u, h)| (Some(u.to_string()), h.to_string()))
                    .unwrap_or((None, val.clone()));
                (user.or_else(|| self.audit_user.clone()), Some(host))
            }
            None => (self.audit_user.clone(), None),
        }
    }

    pub(super) fn emit_audit(&self, mut event: AuditEvent) {
        if let Some(ref sink) = self.audit_sink {
            let (user, host) = self.current_audit_identity();
            if user.is_some() {
                event.user = user;
            }
            if host.is_some() {
                event.host = host;
            }
            sink.record(event);
        }
    }
}
