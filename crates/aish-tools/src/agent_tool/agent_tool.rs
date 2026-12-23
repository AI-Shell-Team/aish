//! `Agent` tool — synchronous sub-agent spawn entry point for the main LLM.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use aish_llm::{
    spawn_builtin, AgentRegistry, ChatMessage, LlmSession, LoopStatus, SpawnResult, Tool,
    ToolResult, MAX_TOOL_RESULT_BYTES,
};

use super::prompt;

const MAX_INCOMPLETE_FINAL_TEXT_BYTES: usize = 1024;
const MAX_INCOMPLETE_OUTPUT_BYTES: usize = MAX_TOOL_RESULT_BYTES;
const MAX_INCOMPLETE_TOOL_OUTPUT_BYTES: usize = 1024;

/// Injectable spawn backend for tests.
pub type SpawnFn = Arc<
    dyn for<'a> Fn(
            &'a LlmSession,
            &'a str,
            &'a str,
        )
            -> Pin<Box<dyn Future<Output = Result<SpawnResult, String>> + Send + 'a>>
        + Send
        + Sync,
>;

/// Tool that spawns built-in sub-agents (`explore`, `plan`, `general-purpose`).
pub struct AgentTool {
    registry: AgentRegistry,
    description: String,
    spawn_fn: Option<SpawnFn>,
}

impl AgentTool {
    pub fn new() -> Self {
        let registry = AgentRegistry::builtin();
        let description = format!(
            "{}\n{}\n\nAvailable subagent types:\n{}\n\n{}\n\n{}",
            prompt::DESCRIPTION,
            prompt::ROUTING_SECTION,
            registry.list_for_tool_description(),
            prompt::WHEN_NOT_SECTION,
            prompt::USAGE_SECTION,
        );
        Self {
            registry,
            description,
            spawn_fn: None,
        }
    }

    /// Test-only constructor that injects a custom spawn backend.
    pub fn with_spawn_fn(spawn_fn: SpawnFn) -> Self {
        let mut tool = Self::new();
        tool.spawn_fn = Some(spawn_fn);
        tool
    }

    fn validate_args(args: &serde_json::Value) -> Result<(&str, &str, &str), ToolResult> {
        let description = args
            .get("description")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolResult::error("Missing required parameter: description"))?;
        let prompt = args
            .get("prompt")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolResult::error("Missing required parameter: prompt"))?;
        let subagent_type = args
            .get("subagent_type")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolResult::error("Missing required parameter: subagent_type"))?;
        Ok((description, prompt, subagent_type))
    }

    pub(crate) fn spawn_result_to_tool_result(result: SpawnResult) -> ToolResult {
        let partial_messages = result.partial_messages;
        let error_category = result.error_category;
        match result.status {
            LoopStatus::Complete => ToolResult::success(result.text),
            LoopStatus::Incomplete => Self::incomplete_tool_result(result.text, partial_messages),
            LoopStatus::Cancelled => Self::cancelled_tool_result(partial_messages),
            LoopStatus::Fatal => {
                let category = error_category.unwrap_or_else(|| "unknown".to_string());
                Self::fatal_tool_result(result.text, category, partial_messages)
            }
        }
    }

    /// Format the completed tool-call/tool-result pairs from a sub-agent's
    /// partial messages. Returns the rendered section, the completed tool
    /// names, and the structured per-result summaries.
    ///
    /// Protocol placeholders (`[skipped: ...]`) are excluded from the
    /// "completed" list, and output budget is allocated across results so a
    /// large early output cannot hide later completed tools.
    fn completed_tool_evidence(
        partial_messages: &[ChatMessage],
        header: &str,
    ) -> (String, Vec<String>, Vec<serde_json::Value>) {
        let mut names_by_id: HashMap<String, VecDeque<String>> = HashMap::new();
        for message in partial_messages {
            if let Some(calls) = &message.tool_calls {
                for call in calls {
                    names_by_id
                        .entry(call.id.clone())
                        .or_default()
                        .push_back(call.name.clone());
                }
            }
        }

        let tool_messages: Vec<&ChatMessage> = partial_messages
            .iter()
            .filter(|message| {
                message.role == "tool"
                    && !message
                        .text_content()
                        .is_some_and(|text| text.trim_start().starts_with("[skipped:"))
            })
            .collect();
        let header_prefix = format!("\n\n{header}");
        let budget = MAX_INCOMPLETE_OUTPUT_BYTES
            .saturating_sub(header_prefix.len())
            .saturating_sub(256);
        let per_call_budget = if tool_messages.is_empty() {
            0
        } else {
            budget / tool_messages.len()
        };

        let mut completed_tools = Vec::new();
        let mut partial_summaries = Vec::new();
        let mut lines = String::new();
        let mut omitted = 0usize;
        for (index, message) in tool_messages.iter().enumerate() {
            let id = message.tool_call_id.clone().unwrap_or_default();
            let name = names_by_id
                .get_mut(&id)
                .and_then(|queue| queue.pop_front())
                .or_else(|| message.name.clone())
                .unwrap_or_else(|| "tool".to_string());
            let raw = message.text_content().unwrap_or_default();
            completed_tools.push(name.clone());
            partial_summaries.push(serde_json::json!({
                "tool_call_id": id.clone(),
                "name": name.clone(),
                "output": raw,
            }));
            let prefix = format!("\n  {}. {} [{}]: ", index + 1, name, id);
            if prefix.len() >= per_call_budget {
                omitted += 1;
                continue;
            }
            let summary = truncate_with_marker(
                raw,
                (per_call_budget - prefix.len()).min(MAX_INCOMPLETE_TOOL_OUTPUT_BYTES),
                "...(truncated)",
            );
            lines.push_str(&prefix);
            lines.push_str(&summary);
        }
        if omitted > 0 {
            lines.push_str(&format!(
                "\n...({omitted} completed tool summaries omitted)"
            ));
        }
        let evidence = if lines.is_empty() {
            String::new()
        } else {
            format!("{header_prefix}{lines}")
        };
        (evidence, completed_tools, partial_summaries)
    }

    /// Build a short-circuit result for a cancelled sub-agent that still
    /// carries the completed tool-call evidence to the parent model. The
    /// parent suppresses the result body as the streamed answer, but the
    /// tool message itself stays in the replayable context so the next turn
    /// can answer from what already ran (issue #779).
    fn cancelled_tool_result(partial_messages: Vec<ChatMessage>) -> ToolResult {
        if partial_messages.is_empty() {
            // User-facing copy matches shell Ctrl+C (`shell.interrupted`);
            // meta.reason stays machine-readable for short-circuit handling.
            return Self::short_circuit_error(
                aish_i18n::t("shell.interrupted"),
                "sub_agent_cancelled",
            );
        }

        let (evidence, completed_tools, partial_summaries) =
            Self::completed_tool_evidence(&partial_messages, "Completed before cancellation:");
        let output = format!("{}{}", aish_i18n::t("shell.interrupted"), evidence);
        let output = truncate_with_marker(
            &output,
            MAX_INCOMPLETE_OUTPUT_BYTES,
            "\n...(completed tool summaries truncated)",
        );
        ToolResult {
            ok: false,
            output,
            meta: Some(serde_json::json!({
                "dispatch_status": "short_circuit",
                "reason": "sub_agent_cancelled",
                "completed_tool_count": completed_tools.len(),
                "completed_tools": completed_tools,
                "partial_messages": partial_summaries,
            })),
        }
    }

    /// Keep the sub-agent's completed tool evidence visible to the parent when
    /// it reaches its turn limit. The text is bounded because this output is
    /// sent back through the parent model's context.
    fn incomplete_tool_result(
        final_text: String,
        partial_messages: Vec<ChatMessage>,
    ) -> ToolResult {
        let mut calls = Vec::new();
        let mut results: HashMap<&str, VecDeque<&str>> = HashMap::new();
        for message in &partial_messages {
            if message.role == "assistant" {
                if let Some(tool_calls) = &message.tool_calls {
                    calls.extend(
                        tool_calls
                            .iter()
                            .map(|call| (call.id.clone(), call.name.clone())),
                    );
                }
            } else if message.role == "tool" {
                if let (Some(id), Some(output)) =
                    (message.tool_call_id.as_deref(), message.text_content())
                {
                    results.entry(id).or_default().push_back(output);
                }
            }
        }

        let mut remaining_results = results.clone();
        let completed_tool_count = calls
            .iter()
            .filter(|(id, _)| {
                remaining_results
                    .get_mut(id.as_str())
                    .and_then(VecDeque::pop_front)
                    .is_some()
            })
            .count();

        let final_text_budget = if calls.is_empty() {
            MAX_INCOMPLETE_OUTPUT_BYTES
        } else {
            MAX_INCOMPLETE_FINAL_TEXT_BYTES
        };
        let mut output = truncate_with_marker(
            &final_text,
            final_text_budget,
            "\n...(final text truncated)",
        );
        let mut omitted_tool_summary_count = 0;
        if !calls.is_empty() {
            const HEADER: &str = "\n\nCompleted before turn limit:";
            output.push_str(HEADER);
            // Reserve space for a count if some summaries cannot fit. Divide
            // the remaining budget across every call so early results cannot
            // silently crowd out later ones.
            let omitted_marker = format!(
                "\n...({} tool call summaries omitted; see omitted_tool_summary_count metadata)",
                calls.len()
            );
            let remaining_budget =
                MAX_INCOMPLETE_OUTPUT_BYTES.saturating_sub(output.len() + omitted_marker.len());
            let per_call_budget = remaining_budget / calls.len();
            for (index, (id, name)) in calls.iter().enumerate() {
                let result = results
                    .get_mut(id.as_str())
                    .and_then(VecDeque::pop_front)
                    .unwrap_or("(result unavailable)");
                let line_prefix = format!("\n  {}. {} [{}]: ", index + 1, name, id);
                if line_prefix.len() >= per_call_budget {
                    omitted_tool_summary_count += 1;
                    continue;
                }
                let result = truncate_with_marker(
                    result,
                    (per_call_budget - line_prefix.len()).min(MAX_INCOMPLETE_TOOL_OUTPUT_BYTES),
                    "...(truncated)",
                );
                output.push_str(&line_prefix);
                output.push_str(&result);
            }
            if omitted_tool_summary_count > 0 {
                output.push_str(&format!(
                    "\n...({omitted_tool_summary_count} tool call summaries omitted; see omitted_tool_summary_count metadata)"
                ));
            }
        }
        debug_assert!(output.len() <= MAX_INCOMPLETE_OUTPUT_BYTES);

        ToolResult {
            ok: true,
            output,
            meta: Some(serde_json::json!({
                "command_status": "incomplete",
                "reason": "sub_agent_max_turns_reached",
                "completed_tool_count": completed_tool_count,
                "omitted_tool_summary_count": omitted_tool_summary_count,
                "partial_message_count": partial_messages.len(),
            })),
        }
    }

    /// Build a structured fatal `ToolResult` that preserves the sub-agent's
    /// completed work (tool calls + results) and the stable error category.
    /// The parent session can then persist partial evidence so a retry does
    /// not re-execute already-completed tools.
    fn fatal_tool_result(
        final_text: String,
        category: String,
        partial_messages: Vec<ChatMessage>,
    ) -> ToolResult {
        let (evidence, completed_tools, partial_summaries) =
            Self::completed_tool_evidence(&partial_messages, "Completed before failure:");
        // Build a human/LLM-readable summary of completed work so the parent
        // agent can see which tools already ran and their results — not just
        // a bare "Sub-agent failed". This prevents the parent from blindly
        // retrying the same steps. The structured `meta` remains available for
        // programmatic consumers (persistence, retry logic).
        let mut output = format!("Sub-agent failed ({category})");
        if !final_text.is_empty() {
            output.push_str(&format!(": {final_text}"));
        }
        output.push_str(&evidence);
        ToolResult {
            ok: false,
            output,
            meta: Some(serde_json::json!({
                "dispatch_status": "short_circuit",
                "reason": "sub_agent_fatal",
                "error_category": category,
                "completed_tools": completed_tools,
                "partial_messages": partial_summaries,
            })),
        }
    }

    fn short_circuit_error(output: impl Into<String>, reason: &str) -> ToolResult {
        ToolResult {
            ok: false,
            output: output.into(),
            meta: Some(serde_json::json!({
                "dispatch_status": "short_circuit",
                "reason": reason,
            })),
        }
    }
}

fn truncate_with_marker(text: &str, max_bytes: usize, marker: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }

    let mut marker_end = marker.len().min(max_bytes);
    while marker_end > 0 && !marker.is_char_boundary(marker_end) {
        marker_end -= 1;
    }
    let marker = &marker[..marker_end];
    let content_limit = max_bytes - marker.len();
    let mut end = content_limit.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &text[..end], marker)
}

impl Default for AgentTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for AgentTool {
    fn name(&self) -> &str {
        "Agent"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> serde_json::Value {
        prompt::parameters(&self.registry.subagent_types())
    }

    fn execute(&self, _args: serde_json::Value) -> ToolResult {
        ToolResult::error("Agent requires async execution; use execute_async_in_session")
    }

    fn execute_async_in_session<'a>(
        &'a self,
        args: serde_json::Value,
        session: &'a LlmSession,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        use futures::FutureExt;
        // Wrap the sub-agent run in `catch_unwind` so a panicking sub-session
        // degrades to a `ToolResult::error` instead of unwinding through the
        // caller. This matches the framework's `Tool::execute_async` contract
        // (types.rs) and is essential under parallel `join_all` execution,
        // where an uncontained panic would abort every concurrent sibling and
        // the whole turn (e.g. a poisoned `Arc<Mutex>` shared via the parent
        // session cascades a `.lock().unwrap()` panic to all siblings).
        let inner = std::panic::AssertUnwindSafe(async move {
            let (_description, prompt, subagent_type) = match Self::validate_args(&args) {
                Ok(v) => v,
                Err(err) => return err,
            };

            if let Err(err) = self.registry.resolve(subagent_type) {
                return ToolResult::error(err);
            }

            if let Some(spawn_fn) = &self.spawn_fn {
                let result = match spawn_fn(session, subagent_type, prompt).await {
                    Ok(result) => result,
                    Err(err) => return ToolResult::error(err),
                };
                if result.status == LoopStatus::Cancelled {
                    session.cancellation_token().cancel();
                }
                return Self::spawn_result_to_tool_result(result);
            }

            let registry = self.registry.clone();
            let result =
                match spawn_builtin(session, &registry, subagent_type, prompt, |_sub, _specs| {})
                    .await
                {
                    Ok(result) => result,
                    Err(err) => return ToolResult::error(err),
                };

            if result.status == LoopStatus::Cancelled {
                // Ensure the parent session is marked cancelled so the shell
                // prints a single `已中断` even when Ctrl+C arrived as PTY 0x03.
                session.cancellation_token().cancel();
            }

            Self::spawn_result_to_tool_result(result)
        });
        Box::pin(async move {
            match inner.catch_unwind().await {
                Ok(result) => result,
                Err(payload) => {
                    let message = if let Some(s) = payload.downcast_ref::<&str>() {
                        s.to_string()
                    } else if let Some(s) = payload.downcast_ref::<String>() {
                        s.clone()
                    } else {
                        "Agent sub-agent execution panicked".to_string()
                    };
                    ToolResult::error(format!("Error: {}", message))
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_name_is_agent() {
        let tool = AgentTool::new();
        assert_eq!(tool.name(), "Agent");
    }

    #[test]
    fn description_includes_all_builtins() {
        let tool = AgentTool::new();
        assert!(tool.description().contains("explore"));
        assert!(tool.description().contains("plan"));
        assert!(tool.description().contains("general-purpose"));
        assert!(tool.description().contains("troubleshoot"));
        assert!(tool.description().contains("read-only"));
        assert!(!tool.description().contains("command-diagnose"));
    }

    #[test]
    fn description_includes_planning_routing_table() {
        let tool = AgentTool::new();
        assert!(tool
            .description()
            .contains("## Routing: planning vs plan mode vs sub-agents"));
        assert!(tool.description().contains("Do NOT use enter_plan_mode"));
        assert!(tool
            .description()
            .contains("## When NOT to use the Agent tool"));
    }

    #[test]
    fn parameters_enum_lists_all_builtins() {
        let tool = AgentTool::new();
        let params = tool.parameters();
        let enum_values = params["properties"]["subagent_type"]["enum"]
            .as_array()
            .expect("subagent_type enum");
        let names: Vec<_> = enum_values.iter().filter_map(|v| v.as_str()).collect();
        assert!(names.contains(&"explore"));
        assert!(names.contains(&"plan"));
        assert!(names.contains(&"general-purpose"));
        assert!(names.contains(&"troubleshoot"));
        assert!(!names.contains(&"command-diagnose"));
        assert!(!names.contains(&"diagnose"));
    }

    #[test]
    fn cancelled_tool_result_keeps_completed_evidence() {
        let partial_messages = vec![
            ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![
                    aish_llm::ToolCall {
                        id: "call-host".to_string(),
                        name: "bash".to_string(),
                        arguments: r#"{"command":"hostname"}"#.to_string(),
                        provider_metadata: None,
                    },
                    aish_llm::ToolCall {
                        id: "call-skipped".to_string(),
                        name: "bash".to_string(),
                        arguments: r#"{"command":"uptime"}"#.to_string(),
                        provider_metadata: None,
                    },
                ]),
                tool_call_id: None,
                name: None,
                reasoning_content: None,
                cache_control: None,
            },
            ChatMessage::tool_result("call-host", "xzxserver"),
            ChatMessage::tool_result(
                "call-skipped",
                "[skipped: turn interrupted by cancellation]",
            ),
        ];

        let result = AgentTool::spawn_result_to_tool_result(SpawnResult {
            text: String::new(),
            status: LoopStatus::Cancelled,
            partial_messages,
            ..Default::default()
        });

        assert!(!result.ok);
        assert!(result
            .output
            .starts_with(&aish_i18n::t("shell.interrupted")));
        assert!(result.output.contains("Completed before cancellation:"));
        assert!(result.output.contains("bash [call-host]: xzxserver"));
        assert!(!result.output.contains("call-skipped"));
        let meta = result.meta.as_ref().expect("meta");
        assert_eq!(meta["dispatch_status"], "short_circuit");
        assert_eq!(meta["reason"], "sub_agent_cancelled");
        assert_eq!(meta["completed_tool_count"], 1);
        assert_eq!(meta["partial_messages"][0]["output"], "xzxserver");
    }

    #[test]
    fn incomplete_tool_result_caps_partial_evidence() {
        let tool_calls = (0..12)
            .map(|index| aish_llm::ToolCall {
                id: format!("call-{index}"),
                name: "read_file".to_string(),
                arguments: "{}".to_string(),
                provider_metadata: None,
            })
            .collect();
        let mut partial_messages = vec![ChatMessage {
            role: "assistant".to_string(),
            content: None,
            tool_calls: Some(tool_calls),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
            cache_control: None,
        }];
        for index in (0..12).rev() {
            partial_messages.push(ChatMessage::tool_result(
                format!("call-{index}"),
                "界".repeat(600),
            ));
        }

        let result = AgentTool::spawn_result_to_tool_result(SpawnResult {
            text: "[incomplete: max turns reached]\n".to_string(),
            status: LoopStatus::Incomplete,
            partial_messages,
            ..Default::default()
        });

        assert!(result.output.starts_with("[incomplete: max turns reached]"));
        assert!(result.output.len() <= MAX_TOOL_RESULT_BYTES);
        assert!(!result.output.contains("...(partial results truncated)"));
        for index in 0..12 {
            assert!(result.output.contains(&format!("call-{index}")));
        }
        assert_eq!(
            result
                .meta
                .as_ref()
                .and_then(|meta| meta.get("omitted_tool_summary_count"))
                .and_then(serde_json::Value::as_u64),
            Some(0)
        );
        assert_eq!(
            result
                .meta
                .as_ref()
                .and_then(|meta| meta.get("completed_tool_count"))
                .and_then(serde_json::Value::as_u64),
            Some(12)
        );
    }

    #[test]
    fn incomplete_tool_result_reserves_room_for_evidence_after_long_final_text() {
        let partial_messages = vec![
            ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![aish_llm::ToolCall {
                    id: "evidence-call".to_string(),
                    name: "grep".to_string(),
                    arguments: "{}".to_string(),
                    provider_metadata: None,
                }]),
                tool_call_id: None,
                name: None,
                reasoning_content: None,
                cache_control: None,
            },
            ChatMessage::tool_result("evidence-call", "KEEP_THIS_EVIDENCE"),
        ];

        let result = AgentTool::spawn_result_to_tool_result(SpawnResult {
            text: "final text ".repeat(1000),
            status: LoopStatus::Incomplete,
            partial_messages,
            ..Default::default()
        });

        assert!(result.output.len() <= MAX_TOOL_RESULT_BYTES);
        assert!(result.output.contains("...(final text truncated)"));
        assert!(result
            .output
            .contains("grep [evidence-call]: KEEP_THIS_EVIDENCE"));
    }

    #[test]
    fn incomplete_tool_result_keeps_distinct_results_for_reused_call_ids() {
        let partial_messages = vec![
            ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![aish_llm::ToolCall {
                    id: "reused-id".to_string(),
                    name: "first_tool".to_string(),
                    arguments: "{}".to_string(),
                    provider_metadata: None,
                }]),
                tool_call_id: None,
                name: None,
                reasoning_content: None,
                cache_control: None,
            },
            ChatMessage::tool_result("reused-id", "first result"),
            ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![aish_llm::ToolCall {
                    id: "reused-id".to_string(),
                    name: "second_tool".to_string(),
                    arguments: "{}".to_string(),
                    provider_metadata: None,
                }]),
                tool_call_id: None,
                name: None,
                reasoning_content: None,
                cache_control: None,
            },
            ChatMessage::tool_result("reused-id", "second result"),
        ];

        let result = AgentTool::spawn_result_to_tool_result(SpawnResult {
            text: "partial work".to_string(),
            status: LoopStatus::Incomplete,
            partial_messages,
            ..Default::default()
        });

        assert!(result
            .output
            .contains("first_tool [reused-id]: first result"));
        assert!(result
            .output
            .contains("second_tool [reused-id]: second result"));
        assert_eq!(
            result
                .meta
                .as_ref()
                .and_then(|meta| meta.get("completed_tool_count"))
                .and_then(serde_json::Value::as_u64),
            Some(2)
        );
    }

    #[test]
    fn incomplete_tool_result_reports_summaries_that_do_not_fit() {
        let tool_calls = (0..100)
            .map(|index| aish_llm::ToolCall {
                id: format!("call-{index}-{}", "x".repeat(80)),
                name: "long_tool_name".repeat(5),
                arguments: "{}".to_string(),
                provider_metadata: None,
            })
            .collect();
        let partial_messages = vec![ChatMessage {
            role: "assistant".to_string(),
            content: None,
            tool_calls: Some(tool_calls),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
            cache_control: None,
        }];

        let result = AgentTool::spawn_result_to_tool_result(SpawnResult {
            text: "[incomplete: max turns reached]".to_string(),
            status: LoopStatus::Incomplete,
            partial_messages,
            ..Default::default()
        });

        assert!(result.output.len() <= MAX_TOOL_RESULT_BYTES);
        assert!(result.output.contains("100 tool call summaries omitted"));
        assert_eq!(
            result
                .meta
                .as_ref()
                .and_then(|meta| meta.get("omitted_tool_summary_count"))
                .and_then(serde_json::Value::as_u64),
            Some(100)
        );
    }

    #[test]
    fn truncation_marker_never_exceeds_a_small_budget() {
        assert_eq!(
            truncate_with_marker("too long", 5, "...(truncated)").len(),
            5
        );
    }

    #[test]
    fn description_encourages_parallel_independent_agents() {
        let tool = AgentTool::new();
        // The tool prompt must steer the model toward emitting multiple Agent
        // calls in one response — that is what unlocks concurrent execution.
        let desc = tool.description();
        assert!(desc.contains("Parallelize"), "missing parallel guidance");
        assert!(
            desc.contains("this single response"),
            "must tell the model to emit calls in one response"
        );
        assert!(
            desc.contains("concurrently"),
            "must state the calls run concurrently"
        );
        assert!(
            desc.contains("I/O-bound"),
            "must explain why read-only tasks parallelize well"
        );
    }
}
