use crate::output::{args_summary, ctx_percent, summarize};

/// The arguments line for one tool call, from its start event.
///
/// The event carries the call's raw argument object. Only the shell tool's
/// command and a file tool's path mean anything to a reader; everything else
/// becomes the JSON summary, which is still one truncated line and still the
/// truth about what was asked for.
pub(crate) fn tool_target(args: Option<&serde_json::Value>) -> String {
    use serde_json::Value;
    let Some(args) = args else {
        return String::new();
    };
    match args {
        Value::Object(map) => {
            if let Some(command) = map.get("command").and_then(|v| v.as_str()) {
                return summarize(command);
            }
            if let Some(path) = map.get("path").and_then(|v| v.as_str()) {
                return summarize(path);
            }
            if let Some(pattern) = map.get("pattern").and_then(|v| v.as_str()) {
                return summarize(pattern);
            }
            args_summary(args)
        }
        other => summarize(&other.to_string()),
    }
}

/// Keep a ticket's session row current from the worker's event stream.
///
/// Tool starts and ends are the only per-call signal a turn gives, so they are
/// what the SESSIONS column's tool line is built from; `GenerationStart` carries
/// the prompt depth, which is the context meter.
pub(crate) fn track_session_event(
    turn: &aish_supervisor::session::TurnToken,
    event: &aish_core::LlmEvent,
    window: usize,
) {
    use aish_core::LlmEventType;

    let at = event.timestamp as u64;
    match event.event_type {
        LlmEventType::ToolExecutionStart => {
            let name = event
                .data
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let target = tool_target(event.data.get("tool_args"));
            turn.edit("", |row| {
                row.record_tool(name, target, None, at);
            });
        }
        LlmEventType::ToolExecutionEnd => {
            let name = event
                .data
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let ok = event
                .data
                .get("ok")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            turn.edit("", |row| {
                row.finish_tool(name, ok);
            });
        }
        LlmEventType::GenerationStart => {
            if let Some(estimate) = event.data.get("prompt_estimate").and_then(|v| v.as_u64()) {
                let percent = ctx_percent(estimate, window);
                turn.edit("", |row| {
                    row.ctx_percent = percent;
                });
            }
        }
        _ => {}
    }
}

/// The one-line window entry a worker event becomes, `None` when the event
/// is not worth a line (reasoning and content deltas are too chatty for a
/// 60-line tail; their bodies travel as blocks instead).
///
/// This is the seam that keeps a worker's turn visible while it runs: tool
/// starts and ends land in the ticket's ring the moment they happen, instead
/// of the OUTPUT pane freezing until the turn returns. A tool line names the
/// target as well as the tool — `→ bash …` alone cannot be told apart from the
/// previous `→ bash …` in the same turn.
pub fn worker_event_line(event: &aish_core::LlmEvent) -> Option<String> {
    use aish_core::LlmEventType;
    match event.event_type {
        // Reasoning is streamed as deltas; the line ring is not the place for
        // it (one entry per token would evict the whole turn's history).
        LlmEventType::ReasoningDelta => None,
        // Assistant prose is likewise a block-channel concern; the ring only
        // carries one structural line per event.
        LlmEventType::ContentDelta => None,
        LlmEventType::ToolExecutionStart => {
            let name = event
                .data
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let target = tool_target(event.data.get("tool_args"));
            if target.is_empty() {
                Some(format!("→ {name} …"))
            } else {
                Some(format!("→ {name} · {target} …"))
            }
        }
        LlmEventType::ToolExecutionEnd => {
            let name = event
                .data
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let ok = event
                .data
                .get("ok")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let target = tool_target(event.data.get("tool_args"));
            let preview = event
                .data
                .get("output_preview")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let mark = if ok { "✓" } else { "✗" };
            let first = preview.lines().next().unwrap_or("");
            let mut line = String::new();
            line.push_str(mark);
            line.push(' ');
            line.push_str(name);
            if !target.is_empty() {
                line.push_str(" · ");
                line.push_str(&target);
            }
            if !first.is_empty() {
                line.push(' ');
                line.push_str(first);
            }
            Some(line)
        }
        LlmEventType::GenerationStart => Some("[thinking]".to_string()),
        _ => None,
    }
}
