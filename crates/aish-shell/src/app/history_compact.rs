use super::*;

pub(super) const SSH_CONTEXT_CAP: usize = 40;
pub(super) const SSH_CONTEXT_CHAR_BUDGET: usize = 200_000;

pub(super) fn msg_text_len(m: &ChatMessage) -> usize {
    m.content
        .as_ref()
        .and_then(|c| c.to_text())
        .map(|t| t.len())
        .unwrap_or(0)
}

pub(super) fn ssh_history_over_budget(h: &[ChatMessage]) -> bool {
    h.len() > SSH_CONTEXT_CAP || h.iter().map(msg_text_len).sum::<usize>() > SSH_CONTEXT_CHAR_BUDGET
}

/// End of the first message unit: a tool-call assistant message with its
/// following tool results, or a single non-tool message.
pub(super) fn ssh_unit_end(h: &[ChatMessage], start: usize) -> usize {
    let is_tool_round = h.get(start).is_some_and(|m| {
        m.role == "assistant" && m.tool_calls.as_ref().is_some_and(|calls| !calls.is_empty())
    });
    if is_tool_round {
        let mut end = start + 1;
        while end < h.len() && h[end].role == "tool" {
            end += 1;
        }
        end
    } else {
        (start + 1).min(h.len())
    }
}

/// Compact a tool-call round to fit the message cap while keeping assistant
/// tool_calls and tool results paired. Keeps the earliest calls (which carry
/// the initial diagnostic evidence such as hostname).
pub(super) fn ssh_compact_tool_round(h: &mut Vec<ChatMessage>, assistant_idx: usize) {
    let tool_start = assistant_idx + 1;
    let tool_end = ssh_unit_end(h, assistant_idx);
    let calls = h
        .get(assistant_idx)
        .and_then(|m| m.tool_calls.clone())
        .unwrap_or_default();
    let trailing = h.len() - tool_end;
    let capacity = SSH_CONTEXT_CAP.saturating_sub(assistant_idx + 1 + trailing);
    if calls.len() <= capacity && tool_end - tool_start <= capacity {
        return;
    }
    let keep = capacity.max(1);
    let kept_calls: Vec<ToolCall> = calls.into_iter().take(keep).collect();
    let kept_ids: Vec<String> = kept_calls.iter().map(|call| call.id.clone()).collect();
    h[assistant_idx].tool_calls = Some(kept_calls);
    let kept_results: Vec<ChatMessage> = h[tool_start..tool_end]
        .iter()
        .filter(|message| {
            message
                .tool_call_id
                .as_ref()
                .is_some_and(|id| kept_ids.contains(id))
        })
        .cloned()
        .collect();
    h.splice(tool_start..tool_end, kept_results);
}

pub(super) fn truncate_ssh_text_bytes(text: &str, max_bytes: usize) -> String {
    const MARKER: &str = "...(truncated)";
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= MARKER.len() {
        return MARKER[..max_bytes].to_string();
    }
    let mut end = (max_bytes - MARKER.len()).min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &text[..end], MARKER)
}

pub(super) fn ssh_truncate_tool_texts(h: &mut [ChatMessage], start: usize) {
    let total: usize = h.iter().map(msg_text_len).sum();
    if total <= SSH_CONTEXT_CHAR_BUDGET {
        return;
    }
    let tool_indices: Vec<usize> = (start..h.len())
        .filter(|&index| h[index].role == "tool")
        .collect();
    if tool_indices.is_empty() {
        return;
    }
    let tool_chars: usize = tool_indices.iter().map(|&i| msg_text_len(&h[i])).sum();
    let other_chars = total.saturating_sub(tool_chars);
    let available = SSH_CONTEXT_CHAR_BUDGET.saturating_sub(other_chars);
    let per = (available / tool_indices.len()).max(64);
    for index in tool_indices {
        let len = msg_text_len(&h[index]);
        if len <= per {
            continue;
        }
        if let Some(aish_llm::MessageContent::Text(text)) = h[index].content.take() {
            let truncated = truncate_ssh_text_bytes(&text, per);
            if truncated.len() < text.len() {
                h[index].content = Some(aish_llm::MessageContent::Text(truncated));
            } else {
                h[index].content = Some(aish_llm::MessageContent::Text(text));
            }
        }
    }
}

pub(super) fn truncate_ssh_history(h: &mut Vec<ChatMessage>) {
    while ssh_history_over_budget(h) {
        // Remove complete older turns first.
        let next_user = h
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, message)| message.role == "user")
            .map(|(index, _)| index);
        if let Some(next_user) = next_user {
            h.drain(..next_user);
            continue;
        }

        // Single turn: keep the leading user question and drop oldest complete
        // assistant/tool rounds. Stop at one huge round and compact its pairs.
        let keep_start = usize::from(h.first().is_some_and(|message| message.role == "user"));
        if h.len() <= keep_start + 1 {
            break;
        }
        let unit_end = ssh_unit_end(h, keep_start);
        let would_leave_only_question = h.len() - (unit_end - keep_start) <= keep_start + 1;
        let is_tool_round = h.get(keep_start).is_some_and(|message| {
            message.role == "assistant"
                && message
                    .tool_calls
                    .as_ref()
                    .is_some_and(|calls| !calls.is_empty())
        });
        let has_later_tool_round = h[unit_end..].iter().any(|message| {
            message.role == "assistant"
                && message
                    .tool_calls
                    .as_ref()
                    .is_some_and(|calls| !calls.is_empty())
        });
        if is_tool_round && !has_later_tool_round {
            ssh_compact_tool_round(h, keep_start);
            ssh_truncate_tool_texts(h, keep_start);
            break;
        }
        if would_leave_only_question {
            break;
        }
        h.drain(keep_start..unit_end);
    }
}
