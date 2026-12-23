//! Shared conversion from shell/LLM events into daemon wire events.

use std::sync::LazyLock;

use aish_core::{LlmEvent, LlmEventType};
use aish_llm::PreflightSecurityContext;
use aish_security::secret::{redact_secrets, SecretScanner};
use serde_json::{json, Value};

use crate::protocol::AgentEventKind;

static SECRET_SCANNER: LazyLock<SecretScanner> = LazyLock::new(|| SecretScanner::new(&[]));

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("...(truncated)");
    out
}

/// Typed mirror of the LLM events clients render; tool previews are redacted
/// and truncated in one place so shell and daemon sessions never diverge.
#[derive(Debug, Clone)]
pub enum MappedLlmEvent {
    Delta {
        delta: String,
        accumulated: String,
    },
    ToolStarted {
        tool: String,
        args_preview: String,
    },
    ToolCompleted {
        tool: String,
        ok: bool,
        output_preview: String,
    },
}

impl MappedLlmEvent {
    pub fn from_llm_event(event: &LlmEvent) -> Option<Self> {
        match event.event_type {
            LlmEventType::ContentDelta => Some(Self::Delta {
                delta: event
                    .data
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                accumulated: event
                    .data
                    .get("accumulated")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            }),
            LlmEventType::ToolExecutionStart => {
                let tool = event
                    .data
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let raw_args = event
                    .data
                    .get("tool_args")
                    .map(|args| args.to_string())
                    .unwrap_or_default();
                let args_preview = truncate(&redact_secrets(&raw_args, &SECRET_SCANNER), 512);
                Some(Self::ToolStarted { tool, args_preview })
            }
            LlmEventType::ToolExecutionEnd => {
                let tool = event
                    .data
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let ok = event
                    .data
                    .get("ok")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let raw_output = event
                    .data
                    .get("output_preview")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let output_preview = truncate(&redact_secrets(raw_output, &SECRET_SCANNER), 1024);
                Some(Self::ToolCompleted {
                    tool,
                    ok,
                    output_preview,
                })
            }
            _ => None,
        }
    }

    pub fn into_wire(self, turn_id: &str) -> (AgentEventKind, Value) {
        match self {
            Self::Delta { delta, accumulated } => (
                AgentEventKind::AssistantDelta,
                json!({
                    "turn_id": turn_id,
                    "delta": delta,
                    "accumulated": accumulated,
                }),
            ),
            Self::ToolStarted { tool, args_preview } => (
                AgentEventKind::ToolStarted,
                json!({
                    "turn_id": turn_id,
                    "tool": tool,
                    "args_preview": args_preview,
                }),
            ),
            Self::ToolCompleted {
                tool,
                ok,
                output_preview,
            } => (
                AgentEventKind::ToolCompleted,
                json!({
                    "turn_id": turn_id,
                    "tool": tool,
                    "ok": ok,
                    "output_preview": output_preview,
                }),
            ),
        }
    }
}

/// Wire payload attached to an approval request; shared by shell mirroring and
/// daemon turns. `mode` serializes as the stable lowercase enum value.
pub fn approval_request_payload(preflight: &PreflightSecurityContext) -> Value {
    json!({
        "tool": preflight.tool_name,
        "target": preflight.target,
        "message": preflight.message,
        "mode": preflight.mode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aish_core::LlmEventType;
    use aish_llm::SecurityPanelMode;

    #[test]
    fn tool_previews_redact_secrets_and_truncate() {
        let secret = format!("sk-{}", "a".repeat(48));
        let event = LlmEvent {
            event_type: LlmEventType::ToolExecutionStart,
            data: json!({
                "tool_name": "bash",
                "tool_args": {"command": format!("echo {} {}", secret, "x".repeat(600))},
            }),
            timestamp: 0.0,
            metadata: None,
        };
        let mapped = MappedLlmEvent::from_llm_event(&event).expect("mapped tool start");
        let MappedLlmEvent::ToolStarted { args_preview, .. } = mapped else {
            panic!("expected tool started");
        };
        assert!(!args_preview.contains("sk-aaaa"), "{args_preview}");
        assert!(args_preview.ends_with("...(truncated)"));
    }

    #[test]
    fn approval_payload_uses_stable_lowercase_mode() {
        let preflight = PreflightSecurityContext::fallback(
            "bash",
            Some("echo hi".to_string()),
            "confirm",
            SecurityPanelMode::Confirm,
        );
        let payload = approval_request_payload(&preflight);
        assert_eq!(payload["mode"], "confirm");
    }
}
