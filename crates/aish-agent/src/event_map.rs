//! Shared conversion from shell/LLM events into daemon wire events.

use std::path::Path;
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

fn redact_text(text: &str) -> String {
    redact_secrets(text, &SECRET_SCANNER)
}

fn redact_tool_args(data: &Value) -> Value {
    let raw = data.get("tool_args").unwrap_or(&Value::Null);
    let text = redact_text(&raw.to_string());
    serde_json::from_str(&text).unwrap_or(Value::String(text))
}

fn optional_string(data: &Value, key: &str) -> Option<String> {
    data.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn optional_u64(data: &Value, key: &str) -> Option<u64> {
    data.get(key).and_then(Value::as_u64)
}

/// Typed mirror of the LLM events clients render. Previews are redacted and
/// truncated in one place; canonical tool arguments/results stay available in
/// structured fields for third-party clients.
#[derive(Debug, Clone)]
pub enum MappedLlmEvent {
    Delta {
        delta: String,
        accumulated: String,
    },
    ReasoningStart,
    ReasoningDelta {
        delta: String,
    },
    ReasoningEnd,
    ToolStarted {
        tool_call_id: Option<String>,
        tool: String,
        args_preview: String,
        args: Value,
    },
    ToolCompleted {
        tool_call_id: Option<String>,
        tool: String,
        ok: bool,
        args: Value,
        output_preview: String,
        output_full: Option<String>,
        output_total_lines: Option<u64>,
        output_preview_truncated: bool,
        output_offload_paths: Vec<String>,
        duration_ms: Option<u64>,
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
            LlmEventType::ReasoningStart => Some(Self::ReasoningStart),
            LlmEventType::ReasoningDelta => Some(Self::ReasoningDelta {
                delta: event
                    .data
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            }),
            LlmEventType::ReasoningEnd => Some(Self::ReasoningEnd),
            LlmEventType::ToolExecutionStart => {
                let tool = event
                    .data
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let args = redact_tool_args(&event.data);
                let args_preview = truncate(&args.to_string(), 512);
                Some(Self::ToolStarted {
                    tool_call_id: optional_string(&event.data, "tool_call_id"),
                    tool,
                    args_preview,
                    args,
                })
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
                let args = redact_tool_args(&event.data);
                let raw_output = event
                    .data
                    .get("output_preview")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let output_preview = truncate(&redact_text(raw_output), 1024);
                let output_full = event
                    .data
                    .get("output_full")
                    .and_then(Value::as_str)
                    .map(redact_text);
                let output_offload_paths = event
                    .data
                    .get("output_offload_paths")
                    .and_then(Value::as_array)
                    .map(|paths| {
                        paths
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                Some(Self::ToolCompleted {
                    tool_call_id: optional_string(&event.data, "tool_call_id"),
                    tool,
                    ok,
                    args,
                    output_preview,
                    output_full,
                    output_total_lines: optional_u64(&event.data, "output_total_lines"),
                    output_preview_truncated: event
                        .data
                        .get("output_preview_truncated")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    output_offload_paths,
                    duration_ms: optional_u64(&event.data, "duration_ms"),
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
            Self::ReasoningStart => (AgentEventKind::ReasoningStart, json!({"turn_id": turn_id})),
            Self::ReasoningDelta { delta } => (
                AgentEventKind::ReasoningDelta,
                json!({"turn_id": turn_id, "delta": delta}),
            ),
            Self::ReasoningEnd => (AgentEventKind::ReasoningEnd, json!({"turn_id": turn_id})),
            Self::ToolStarted {
                tool_call_id,
                tool,
                args_preview,
                args,
            } => (
                AgentEventKind::ToolStarted,
                json!({
                    "turn_id": turn_id,
                    "tool_call_id": tool_call_id,
                    "tool": tool,
                    "args": args,
                    "args_preview": args_preview,
                }),
            ),
            Self::ToolCompleted {
                tool_call_id,
                tool,
                ok,
                args,
                output_preview,
                output_full,
                output_total_lines,
                output_preview_truncated,
                output_offload_paths,
                duration_ms,
            } => {
                let mut data = json!({
                    "turn_id": turn_id,
                    "tool_call_id": tool_call_id,
                    "tool": tool,
                    "ok": ok,
                    "args": args,
                    "output_preview": output_preview,
                    "output_preview_truncated": output_preview_truncated,
                });
                if let Some(full) = output_full {
                    data["output_full"] = Value::String(full);
                }
                if let Some(lines) = output_total_lines {
                    data["output_total_lines"] = json!(lines);
                }
                if !output_offload_paths.is_empty() {
                    data["output_offload_paths"] = json!(output_offload_paths);
                }
                if let Some(duration) = duration_ms {
                    data["duration_ms"] = json!(duration);
                }
                (AgentEventKind::ToolCompleted, data)
            }
        }
    }
}

/// Wire payload attached to an approval request; shared by shell mirroring and
/// daemon turns. Includes the full security decision/analysis when available.
pub fn approval_request_payload(preflight: &PreflightSecurityContext, cwd: Option<&Path>) -> Value {
    let mut payload = json!({
        "tool": preflight.tool_name,
        "target": preflight.target,
        "message": preflight.message,
        "mode": preflight.mode,
        "rememberable": preflight.rememberable,
        "cwd": cwd.map(|path| path.to_string_lossy().into_owned()),
    });
    if let Some(decision) = &preflight.decision {
        payload["risk_level"] = json!(decision.level.as_str());
        payload["allow"] = json!(decision.allow);
        payload["require_confirmation"] = json!(decision.require_confirmation);
        payload["analysis"] = serde_json::to_value(&decision.analysis).unwrap_or(Value::Null);
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use aish_core::LlmEventType;
    use aish_llm::SecurityPanelMode;

    #[test]
    fn tool_previews_redact_secrets_and_keep_structured_args() {
        let secret = format!("sk-{}", "a".repeat(48));
        let event = LlmEvent {
            event_type: LlmEventType::ToolExecutionStart,
            data: json!({
                "tool_name": "bash",
                "tool_call_id": "call-1",
                "tool_args": {"command": format!("echo {} {}", secret, "x".repeat(600))},
            }),
            timestamp: 0.0,
            metadata: None,
        };
        let mapped = MappedLlmEvent::from_llm_event(&event).expect("mapped tool start");
        let MappedLlmEvent::ToolStarted {
            tool_call_id,
            args_preview,
            args,
            ..
        } = mapped
        else {
            panic!("expected tool started");
        };
        assert_eq!(tool_call_id.as_deref(), Some("call-1"));
        assert!(!args_preview.contains("sk-aaaa"), "{args_preview}");
        assert!(args_preview.ends_with("...(truncated)"));
        assert!(!args.to_string().contains("sk-aaaa"), "{args}");
    }

    #[test]
    fn reasoning_events_are_mapped() {
        let start = LlmEvent {
            event_type: LlmEventType::ReasoningStart,
            data: json!({}),
            timestamp: 0.0,
            metadata: None,
        };
        let (kind, data) = MappedLlmEvent::from_llm_event(&start)
            .expect("reasoning start")
            .into_wire("turn-1");
        assert_eq!(kind, AgentEventKind::ReasoningStart);
        assert_eq!(data["turn_id"], "turn-1");
    }

    #[test]
    fn approval_payload_uses_stable_lowercase_mode() {
        let preflight = PreflightSecurityContext::fallback(
            "bash",
            Some("echo hi".to_string()),
            "confirm",
            SecurityPanelMode::Confirm,
        );
        let payload = approval_request_payload(&preflight, Some(Path::new("/work")));
        assert_eq!(payload["mode"], "confirm");
        assert_eq!(payload["rememberable"], false);
        assert_eq!(payload["cwd"], "/work");

        let rememberable = preflight.with_rememberable(true);
        let payload = approval_request_payload(&rememberable, None);
        assert_eq!(payload["rememberable"], true);
    }
}
