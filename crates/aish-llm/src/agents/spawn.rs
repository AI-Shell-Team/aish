//! Sub-agent spawn with parent cancel cascade.

use std::sync::Arc;

use aish_core::{AishError, LlmEvent};
use uuid::Uuid;

use crate::prompt::PromptContext;
use crate::session::LlmSession;
use crate::types::{ChatMessage, LlmCallbackResult, ToolSpec};

use super::event_metadata::forward_sub_agent_event_with_skill;
use super::registry::AgentRegistry;
use super::tool_loop::{run_tool_loop_until_done, LoopStatus, ToolLoopConfig};
use super::tools::{parent_has_skill_tool, resolve_tools_for_agent};

/// Global ceiling on sub-agent turns (applied via [`effective_max_turns`]).
pub const GLOBAL_MAX_TURNS: u32 = 30;

/// Apply the global turn ceiling to a built-in's configured limit.
pub fn effective_max_turns(def_max_turns: u32) -> u32 {
    def_max_turns.min(GLOBAL_MAX_TURNS)
}

/// Configuration for [`spawn`].
#[derive(Debug, Clone)]
pub struct SpawnConfig {
    pub max_turns: u32,
    pub system_message: Option<String>,
    pub prompt_context: PromptContext,
    pub context_messages: Vec<ChatMessage>,
    /// Consume the provider's SSE stream so a caller can show text and
    /// reasoning as they arrive.
    ///
    /// Off by default: a skill or sub-agent that nobody watches has nothing to
    /// stream to, and the one-shot JSON request is the cheapest shape. A
    /// dispatch supervisor turns it on for its workers, whose panel renders the
    /// deltas; the loop falls back to one non-streaming request if the stream
    /// dies, so this is a rendering choice, never a reliability one.
    pub stream: bool,
}

impl Default for SpawnConfig {
    fn default() -> Self {
        Self {
            max_turns: 20,
            system_message: None,
            prompt_context: PromptContext::MainChat,
            context_messages: Vec::new(),
            stream: false,
        }
    }
}

/// Result of a synchronous sub-agent spawn.
#[derive(Debug, Clone, Default)]
pub struct SpawnResult {
    pub text: String,
    pub status: LoopStatus,
    /// Structured fatal-error category (only present when `status == Fatal`).
    /// Stable, machine-readable string (e.g. `"llm"`, `"parse"`) so the parent
    /// can distinguish network/protocol/parse failures without inspecting the
    /// raw error text.
    pub error_category: Option<String>,
    /// Messages accumulated before the terminal condition: assistant tool calls
    /// and tool results produced before a fatal error or cancel. Lets the
    /// parent session and persistence retain evidence of already-completed work
    /// instead of dropping it at the `spawn()` boundary.
    pub partial_messages: Vec<ChatMessage>,
}

#[derive(Debug, Clone, Default)]
pub struct SpawnLabels {
    pub skill_name: Option<String>,
}

pub struct SpawnRequest<'a> {
    pub definition: &'a super::registry::AgentDefinition,
    pub prompt: &'a str,
    pub context_messages: Vec<ChatMessage>,
    pub labels: SpawnLabels,
}

impl<'a> SpawnRequest<'a> {
    pub fn new(definition: &'a super::registry::AgentDefinition, prompt: &'a str) -> Self {
        Self {
            definition,
            prompt,
            context_messages: Vec::new(),
            labels: SpawnLabels::default(),
        }
    }
}

/// Create an isolated sub-session from `parent`, apply `configure`, then run the tool loop
/// with parent→child cancellation cascade.
pub async fn spawn<F>(
    parent: &LlmSession,
    prompt: &str,
    config: SpawnConfig,
    configure: F,
) -> SpawnResult
where
    F: FnOnce(&mut LlmSession),
{
    let mut sub = parent.create_subsession();
    configure(&mut sub);

    let parent_cancel = parent.cancellation_token_arc();
    let sub_cancel = sub.cancellation_token_arc();

    let loop_config = ToolLoopConfig {
        max_turns: config.max_turns,
        system_message: config.system_message,
        prompt_context: config.prompt_context,
        stream: config.stream,
        ..ToolLoopConfig::default()
    };
    let user_msg = ChatMessage::user(prompt);
    let mut run = Box::pin(run_tool_loop_until_done(
        &sub,
        &user_msg,
        &config.context_messages,
        &loop_config,
    ));

    let outcome = tokio::select! {
        outcome = run.as_mut() => outcome,
        () = forward_cancellation(parent_cancel, sub_cancel) => {
            // The forwarded cancel has reached the sub-session. Give the loop
            // a bounded window to return its accumulated loop_messages, then
            // fall back to the snapshot maintained after every completed tool
            // result so cancellation never drops collected evidence.
            let fallback = tokio::time::sleep(std::time::Duration::from_secs(2));
            tokio::pin!(fallback);
            tokio::select! {
                outcome = run.as_mut() => outcome,
                _ = &mut fallback => {
                    super::tool_loop::LoopOutcome::cancelled_with_messages(
                        sub.take_last_partial_turn(),
                    )
                }
            }
        }
    };
    // Propagate the sub-session's cumulative usage into the parent so the
    // shell footer shows the real token consumption (sub-agent turns are
    // billed exactly like main-session turns). Totals only — see
    // TokenStats::merge_totals for why last_prompt_tokens is skipped.
    parent.merge_token_stats(&sub.token_stats());

    SpawnResult {
        text: outcome.text,
        status: outcome.status,
        // Invariant: `error_category` is only meaningful for fatal outcomes.
        // Cancelled outcomes carry `Some(AishError::Cancelled)` internally,
        // but that is control flow, not a failure to classify.
        error_category: if outcome.status == LoopStatus::Fatal {
            outcome.error.as_ref().map(error_category)
        } else {
            None
        },
        partial_messages: outcome.new_messages,
    }
}

/// Stable, machine-readable category for a sub-agent fatal error.
fn error_category(error: &AishError) -> String {
    error.category().to_string()
}

/// Spawn a sub-agent from an [`AgentDefinition`] (built-in or shell-only).
///
/// Filtered parent tools are inherited by shared handle (`Arc`) so the sub-session
/// tool set matches [`resolve_tools_for_agent`] — no per-type re-registration.
/// `configure` may still adjust the sub-session (e.g. mock LLM responses in tests).
pub async fn spawn_definition<F>(
    parent: &LlmSession,
    def: &super::registry::AgentDefinition,
    prompt: &str,
    configure: F,
) -> SpawnResult
where
    F: FnOnce(&mut LlmSession, &[ToolSpec]),
{
    spawn_request(parent, SpawnRequest::new(def, prompt), configure).await
}

/// Spawn from an [`AgentDefinition`] with additional untrusted context messages.
///
/// The messages are inserted after the agent system prompt and before the task prompt.
/// Agent tool filtering, cancellation, and event forwarding remain unchanged.
pub async fn spawn_request<F>(
    parent: &LlmSession,
    request: SpawnRequest<'_>,
    configure: F,
) -> SpawnResult
where
    F: FnOnce(&mut LlmSession, &[ToolSpec]),
{
    let def = request.definition;
    let parent_tools = parent.tool_specs();
    let parent_has_skill = parent_has_skill_tool(&parent_tools);
    let allowed_specs = resolve_tools_for_agent(def, &parent_tools, parent_has_skill);
    let inherited_tools =
        parent.shared_tools_by_names(allowed_specs.iter().map(|spec| spec.function.name.as_str()));
    let mut tool_execution_policy = def.tool_execution_policy;
    tool_execution_policy.write_policy =
        parent.child_write_policy(tool_execution_policy.write_policy);
    let max_turns = effective_max_turns(def.max_turns);
    let spawn_id = Uuid::new_v4().to_string();
    let agent_type = def.subagent_type.clone();
    let mut system_prompt = def.system_prompt.clone();
    if tool_execution_policy.write_policy == crate::WritePolicy::ReadOnly {
        system_prompt.push_str("\n\n");
        system_prompt.push_str(crate::READ_ONLY_MODE_REMINDER);
    }
    let skill_name = request.labels.skill_name;

    spawn(
        parent,
        request.prompt,
        SpawnConfig {
            max_turns,
            system_message: Some(system_prompt),
            prompt_context: PromptContext::SubAgent {
                subagent_type: agent_type.clone(),
            },
            context_messages: request.context_messages,
            // A sub-agent's caller reads a result, not a stream.
            stream: false,
        },
        |sub| {
            sub.set_tool_execution_policy(tool_execution_policy);
            install_sub_agent_event_proxy(sub, &agent_type, &spawn_id, skill_name.as_deref());
            for tool in &inherited_tools {
                let registered = tool
                    .for_sub_session(sub)
                    .unwrap_or_else(|| Arc::clone(tool));
                sub.register_shared_tool(registered);
            }
            configure(sub, &allowed_specs);
        },
    )
    .await
}

/// Spawn a built-in sub-agent from `parent`.
pub async fn spawn_builtin<F>(
    parent: &LlmSession,
    registry: &AgentRegistry,
    subagent_type: &str,
    prompt: &str,
    configure: F,
) -> Result<SpawnResult, String>
where
    F: FnOnce(&mut LlmSession, &[ToolSpec]),
{
    let def = registry.resolve(subagent_type)?;
    Ok(spawn_definition(parent, def, prompt, configure).await)
}

fn install_sub_agent_event_proxy(
    sub: &mut LlmSession,
    agent_type: &str,
    spawn_id: &str,
    skill_name: Option<&str>,
) {
    let Some(parent_cb) = sub.event_callback_arc() else {
        return;
    };
    let agent_type = agent_type.to_string();
    let spawn_id = spawn_id.to_string();
    let skill_name = skill_name.map(str::to_string);

    let proxy: Arc<dyn Fn(LlmEvent) -> Option<LlmCallbackResult> + Send + Sync> =
        Arc::new(move |event: LlmEvent| {
            forward_sub_agent_event_with_skill(
                parent_cb.as_ref(),
                event,
                &agent_type,
                &spawn_id,
                skill_name.as_deref(),
            )
        });
    sub.set_event_callback(proxy);
}

async fn forward_cancellation(
    parent: std::sync::Arc<crate::types::CancellationToken>,
    sub: std::sync::Arc<crate::types::CancellationToken>,
) {
    while !parent.is_cancelled() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    sub.cancel();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{
        mock_text_response, mock_text_response_with_usage, mock_tool_call_response,
        mock_tool_call_response_with_usage, AgentDefinition, AgentRegistry, ToolStrategy,
    };
    use crate::client::LlmResponse;
    use crate::types::Tool;
    use aish_context::ContextBudgetPolicy;
    use aish_core::AishError;

    fn disable_context_budget(session: &mut LlmSession) {
        session.set_context_budget_policy(ContextBudgetPolicy {
            enabled: false,
            ..Default::default()
        });
    }

    struct MockTool {
        name: String,
    }

    impl MockTool {
        fn new(name: &str) -> Self {
            Self {
                name: name.to_string(),
            }
        }
    }

    impl Tool for MockTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "mock"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        fn execute(&self, _args: serde_json::Value) -> crate::types::ToolResult {
            crate::types::ToolResult::success("ok")
        }
    }

    fn configure_spawn_test(sub: &mut LlmSession, responses: Vec<Result<LlmResponse, AishError>>) {
        disable_context_budget(sub);
        sub.set_test_chat_responses(responses);
    }

    fn sub_tool_names(sub: &LlmSession) -> Vec<String> {
        let mut names: Vec<_> = sub
            .tool_specs()
            .into_iter()
            .map(|s| s.function.name)
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn test_spawn_builtin_explore_mock_sequence() {
        let mut parent = LlmSession::new("http://localhost", "key", "model", None, None);
        parent.register_tool(Box::new(MockTool::new("grep")));
        parent.register_tool(Box::new(MockTool::new("read_file")));
        parent.register_tool(Box::new(MockTool::new("write_file")));

        let registry = AgentRegistry::builtin();
        let result = spawn_builtin(&parent, &registry, "explore", "find nginx", |sub, specs| {
            configure_spawn_test(
                sub,
                vec![
                    Ok(mock_tool_call_response(&[("c1", "grep", "{}")])),
                    Ok(mock_tool_call_response(&[("c2", "read_file", "{}")])),
                    Ok(mock_text_response("nginx at /etc/nginx")),
                ],
            );
            assert!(specs
                .iter()
                .any(|spec| spec.function.name.as_str() == "read_file"));
            assert!(!specs
                .iter()
                .any(|spec| spec.function.name.as_str() == "write_file"));
            let names = sub_tool_names(sub);
            assert!(names.contains(&"grep".to_string()));
            assert!(names.contains(&"read_file".to_string()));
            assert!(!names.contains(&"write_file".to_string()));
        })
        .await
        .expect("spawn_builtin should succeed");

        assert_eq!(result.status, LoopStatus::Complete);
        assert_eq!(result.text, "nginx at /etc/nginx");
    }

    #[tokio::test]
    async fn test_spawn_builtin_does_not_modify_parent_session() {
        // Seam G: LlmSession does not persist op-loop messages; verify parent state
        // (tool registry) is unchanged after spawn. Sub-session messages are discarded.
        let mut parent = LlmSession::new("http://localhost", "key", "model", None, None);
        parent.register_tool(Box::new(MockTool::new("grep")));
        parent.register_tool(Box::new(MockTool::new("write_file")));
        let specs_before = parent.tool_specs();

        let registry = AgentRegistry::builtin();
        let _ = spawn_builtin(&parent, &registry, "explore", "task", |sub, _specs| {
            configure_spawn_test(sub, vec![Ok(mock_text_response("done"))]);
        })
        .await
        .expect("spawn_builtin should succeed");

        assert_eq!(parent.tool_specs().len(), specs_before.len());
        assert!(parent
            .tool_specs()
            .iter()
            .any(|s| s.function.name == "write_file"));
        assert!(!parent
            .tool_specs()
            .iter()
            .any(|s| s.function.name == "read_file"));
    }

    #[tokio::test]
    async fn test_spawn_merges_subsession_usage_into_parent() {
        // The sub-agent's billed usage must land in the parent's cumulative
        // totals so the shell footer shows real consumption. Totals only:
        // the sub-session's last prompt depth must NOT leak into the
        // parent's context-window bar.
        let mut parent = LlmSession::new("http://localhost", "key", "model", None, None);
        parent.register_tool(Box::new(MockTool::new("grep")));
        let before = parent.token_stats();

        let registry = AgentRegistry::builtin();
        let _ = spawn_builtin(&parent, &registry, "explore", "task", |sub, _specs| {
            configure_spawn_test(
                sub,
                vec![
                    // Turn 1 must carry a tool call, or the loop stops after
                    // one request and the second scripted response is unused.
                    Ok(mock_tool_call_response_with_usage(
                        &[("c1", "grep", "{}")],
                        500,
                        40,
                    )),
                    Ok(mock_text_response_with_usage("done", 700, 60)),
                ],
            );
        })
        .await
        .expect("spawn_builtin should succeed");

        let after = parent.token_stats();
        assert_eq!(after.total_input, before.total_input + 1200);
        assert_eq!(after.total_output, before.total_output + 100);
        assert_eq!(after.request_count, before.request_count + 2);
        assert_eq!(
            after.last_prompt_tokens, before.last_prompt_tokens,
            "sub-session prompt depth must not overwrite parent's"
        );
    }

    #[tokio::test]
    async fn test_spawn_builtin_plan_mock_sequence() {
        let mut parent = LlmSession::new("http://localhost", "key", "model", None, None);
        parent.register_tool(Box::new(MockTool::new("grep")));
        parent.register_tool(Box::new(MockTool::new("write_file")));
        parent.register_tool(Box::new(MockTool::new("enter_plan_mode")));

        let registry = AgentRegistry::builtin();
        let result = spawn_builtin(
            &parent,
            &registry,
            "plan",
            "design rollout",
            |sub, specs| {
                configure_spawn_test(sub, vec![Ok(mock_text_response("rollout plan"))]);
                let names: Vec<_> = specs.iter().map(|s| s.function.name.as_str()).collect();
                assert!(names.contains(&"grep"));
                assert!(!names.contains(&"write_file"));
                assert!(!names.contains(&"enter_plan_mode"));
                assert_eq!(sub_tool_names(sub), vec!["grep".to_string()]);
            },
        )
        .await
        .expect("spawn_builtin plan should succeed");

        assert_eq!(result.status, LoopStatus::Complete);
        assert_eq!(result.text, "rollout plan");
    }

    #[tokio::test]
    async fn test_spawn_builtin_general_purpose_inherits_parent_pool_minus_agent() {
        let mut parent = LlmSession::new("http://localhost", "key", "model", None, None);
        parent.register_tool(Box::new(MockTool::new("bash")));
        parent.register_tool(Box::new(MockTool::new("read_file")));
        parent.register_tool(Box::new(MockTool::new("WebFetch")));
        parent.register_tool(Box::new(MockTool::new("skill")));
        parent.register_tool(Box::new(MockTool::new("Agent")));

        let registry = AgentRegistry::builtin();
        let result = spawn_builtin(
            &parent,
            &registry,
            "general-purpose",
            "run sub task",
            |sub, specs| {
                configure_spawn_test(sub, vec![Ok(mock_text_response("sub task done"))]);
                let names: Vec<_> = specs.iter().map(|s| s.function.name.as_str()).collect();
                assert!(names.contains(&"bash"));
                assert!(names.contains(&"read_file"));
                assert!(names.contains(&"WebFetch"));
                assert!(names.contains(&"skill"));
                assert!(!names.contains(&"Agent"));
                assert_eq!(
                    sub_tool_names(sub),
                    vec![
                        "WebFetch".to_string(),
                        "bash".to_string(),
                        "read_file".to_string(),
                        "skill".to_string(),
                    ]
                );
            },
        )
        .await
        .expect("spawn_builtin general-purpose should succeed");

        assert_eq!(result.status, LoopStatus::Complete);
        assert_eq!(result.text, "sub task done");
    }

    #[tokio::test]
    async fn test_spawn_builtin_allowlist_inherits_skill_when_in_specs() {
        // Future built-ins (e.g. troubleshoot) may allowlist skill; inheritance
        // must not depend on the general-purpose registration branch.
        let mut parent = LlmSession::new("http://localhost", "key", "model", None, None);
        parent.register_tool(Box::new(MockTool::new("bash")));
        parent.register_tool(Box::new(MockTool::new("read_file")));
        parent.register_tool(Box::new(MockTool::new("skill")));
        parent.register_tool(Box::new(MockTool::new("write_file")));

        let mut registry = AgentRegistry::builtin();
        registry.insert_for_test(AgentDefinition {
            subagent_type: "skill-readonly".to_string(),
            when_to_use: "test".to_string(),
            system_prompt: "test".to_string(),
            max_turns: 5,
            tool_strategy: ToolStrategy::Allowlist(vec![
                "bash".to_string(),
                "read_file".to_string(),
                "skill".to_string(),
            ]),
            tool_execution_policy: crate::tool_context::ToolExecutionPolicy::read_only(),
        });

        let result = spawn_builtin(
            &parent,
            &registry,
            "skill-readonly",
            "use skill",
            |sub, specs| {
                configure_spawn_test(sub, vec![Ok(mock_text_response("ok"))]);
                let names: Vec<_> = specs.iter().map(|s| s.function.name.as_str()).collect();
                assert!(names.contains(&"skill"));
                assert!(!names.contains(&"write_file"));
                assert_eq!(
                    sub_tool_names(sub),
                    vec![
                        "bash".to_string(),
                        "read_file".to_string(),
                        "skill".to_string(),
                    ]
                );
            },
        )
        .await
        .expect("allowlist+skill spawn should succeed");

        assert_eq!(result.status, LoopStatus::Complete);
    }

    #[tokio::test]
    async fn test_spawn_builtin_invokes_for_sub_session_adapter() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct AdaptingTool {
            adapted: Arc<AtomicBool>,
        }

        impl Tool for AdaptingTool {
            fn name(&self) -> &str {
                "grep"
            }

            fn description(&self) -> &str {
                "mock"
            }

            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type": "object", "properties": {}})
            }

            fn execute(&self, _args: serde_json::Value) -> crate::types::ToolResult {
                crate::types::ToolResult::success("ok")
            }

            fn for_sub_session(&self, _sub: &LlmSession) -> Option<Arc<dyn Tool>> {
                self.adapted.store(true, Ordering::SeqCst);
                Some(Arc::new(MockTool::new("grep")))
            }
        }

        let adapted = Arc::new(AtomicBool::new(false));
        let mut parent = LlmSession::new("http://localhost", "key", "model", None, None);
        parent.register_tool(Box::new(AdaptingTool {
            adapted: Arc::clone(&adapted),
        }));

        let registry = AgentRegistry::builtin();
        let _ = spawn_builtin(&parent, &registry, "explore", "task", |sub, _specs| {
            configure_spawn_test(sub, vec![Ok(mock_text_response("done"))]);
        })
        .await
        .expect("spawn_builtin should succeed");

        assert!(
            adapted.load(Ordering::SeqCst),
            "spawn_builtin must call Tool::for_sub_session when inheriting tools"
        );
    }

    #[tokio::test]
    async fn test_spawn_builtin_unknown_type_errors() {
        let parent = LlmSession::new("http://localhost", "key", "model", None, None);
        let registry = AgentRegistry::builtin();
        let err = spawn_builtin(
            &parent,
            &registry,
            "not-a-real-agent",
            "task",
            |_sub, _specs| {},
        )
        .await
        .unwrap_err();
        assert!(err.contains("Unknown subagent_type"));
    }

    #[tokio::test]
    async fn test_spawn_mock_llm_tool_sequence() {
        let parent = LlmSession::new("http://localhost", "key", "model", None, None);

        let result = spawn(
            &parent,
            "find nginx",
            SpawnConfig {
                max_turns: 5,
                ..Default::default()
            },
            |sub| {
                disable_context_budget(sub);
                sub.set_test_chat_responses(vec![
                    Ok(mock_tool_call_response(&[("c1", "grep", "{}")])),
                    Ok(mock_text_response("nginx at /etc/nginx")),
                ]);
                sub.register_tool(Box::new(MockTool::new("grep")));
            },
        )
        .await;

        assert_eq!(result.status, LoopStatus::Complete);
        assert_eq!(result.text, "nginx at /etc/nginx");
    }

    #[tokio::test]
    async fn test_spawn_cascades_parent_cancel() {
        let parent = LlmSession::new("http://localhost", "key", "model", None, None);
        parent.cancellation_token().cancel();

        let result = spawn(
            &parent,
            "long task",
            SpawnConfig {
                max_turns: 10,
                ..Default::default()
            },
            |sub| {
                disable_context_budget(sub);
                sub.set_test_chat_responses(vec![Ok(mock_tool_call_response(&[(
                    "c1", "grep", "{}",
                )]))]);
                sub.register_tool(Box::new(MockTool::new("grep")));
            },
        )
        .await;

        assert_eq!(result.status, LoopStatus::Cancelled);
        // Documented invariant: error_category must stay None for
        // cancellations even though the outcome carries AishError::Cancelled.
        assert_eq!(result.error_category, None);
    }

    struct SlowMockTool {
        name: String,
    }

    impl Tool for SlowMockTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "mock"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        fn execute(&self, _args: serde_json::Value) -> crate::types::ToolResult {
            crate::types::ToolResult::success("ok")
        }

        fn execute_async<'a>(
            &'a self,
            _args: serde_json::Value,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = crate::types::ToolResult> + Send + 'a>,
        > {
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                crate::types::ToolResult::success("ok")
            })
        }
    }

    #[tokio::test]
    async fn test_spawn_cascades_parent_cancel_while_running() {
        let parent = LlmSession::new("http://localhost", "key", "model", None, None);
        let parent_cancel = parent.cancellation_token_arc();

        let run = spawn(
            &parent,
            "long task",
            SpawnConfig {
                max_turns: 10,
                ..Default::default()
            },
            |sub| {
                disable_context_budget(sub);
                sub.set_test_chat_responses(vec![Ok(mock_tool_call_response(&[(
                    "c1", "grep", "{}",
                )]))]);
                sub.register_tool(Box::new(SlowMockTool {
                    name: "grep".to_string(),
                }));
            },
        );

        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            parent_cancel.cancel();
        });

        let result = run.await;
        assert_eq!(result.status, LoopStatus::Cancelled);
        assert_eq!(result.error_category, None);
    }

    /// Issue #779: cancelling a sub-agent after one completed tool round
    /// must return that round in `partial_messages` so the parent can show
    /// the already-collected evidence.
    #[tokio::test]
    async fn test_spawn_cancelled_after_tool_round_keeps_partial_messages() {
        let parent = LlmSession::new("http://localhost", "key", "model", None, None);
        let parent_cancel = parent.cancellation_token_arc();
        let first_done = std::sync::Arc::new(tokio::sync::Notify::new());
        let first_done_tool = first_done.clone();

        struct NotifyTool {
            done: std::sync::Arc<tokio::sync::Notify>,
        }
        impl Tool for NotifyTool {
            fn name(&self) -> &str {
                "grep"
            }
            fn description(&self) -> &str {
                "notify tool"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type": "object", "properties": {}})
            }
            fn execute(&self, _args: serde_json::Value) -> crate::types::ToolResult {
                self.done.notify_one();
                crate::types::ToolResult::success("FIRST_EVIDENCE")
            }
        }

        let run = spawn(
            &parent,
            "diagnose host",
            SpawnConfig {
                max_turns: 10,
                ..Default::default()
            },
            |sub| {
                disable_context_budget(sub);
                sub.set_test_chat_responses(vec![
                    Ok(mock_tool_call_response(&[("c1", "grep", "{}")])),
                    Ok(mock_tool_call_response(&[("c2", "bash", "{}")])),
                    Ok(mock_text_response("must not be requested")),
                ]);
                sub.register_tool(Box::new(NotifyTool {
                    done: first_done_tool,
                }));
                sub.register_tool(Box::new(SlowMockTool {
                    name: "bash".to_string(),
                }));
            },
        );
        tokio::spawn(async move {
            first_done.notified().await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            parent_cancel.cancel();
        });

        let result = run.await;
        assert_eq!(result.status, LoopStatus::Cancelled);
        let tool_outputs: Vec<&str> = result
            .partial_messages
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.text_content())
            .collect();
        assert!(
            tool_outputs
                .iter()
                .any(|out| out.contains("FIRST_EVIDENCE")),
            "completed first tool result must survive cancellation: {tool_outputs:?}"
        );
        assert!(
            result
                .partial_messages
                .iter()
                .all(|m| m.role == "assistant" || m.role == "tool"),
            "partial slice only carries tool-loop messages"
        );
    }

    #[tokio::test]
    async fn test_spawn_max_turns_returns_incomplete_with_last_text() {
        let parent = LlmSession::new("http://localhost", "key", "model", None, None);

        let result = spawn(
            &parent,
            "keep searching",
            SpawnConfig {
                max_turns: 1,
                ..Default::default()
            },
            |sub| {
                disable_context_budget(sub);
                // The single request a one-turn budget allows is the closing
                // one: no tools, and the model's words are the turn's text.
                sub.set_test_chat_responses(vec![Ok(mock_text_response(
                    "checked 3 of 5 shards; not done: shards 4-5",
                ))]);
                sub.register_tool(Box::new(MockTool::new("grep")));
            },
        )
        .await;

        assert_eq!(result.status, LoopStatus::Incomplete);
        assert_eq!(
            result.text,
            "[incomplete: max turns reached]\nchecked 3 of 5 shards; not done: shards 4-5"
        );
        assert!(
            result.partial_messages.is_empty(),
            "the closing request runs no tools, so there is no tool evidence"
        );
    }

    #[tokio::test]
    async fn a_streaming_spawn_paints_content_while_it_arrives() {
        use crate::llm_stream::LlmStream;
        use futures::stream;
        use parking_lot::Mutex;
        use std::sync::Arc;

        let parent = LlmSession::new("http://localhost", "key", "model", None, None);
        let deltas: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&deltas);
        let frames: Vec<Result<bytes::Bytes, AishError>> = [
            r#"{"choices":[{"delta":{"content":"he"}}]}"#,
            r#"{"choices":[{"delta":{"content":"llo"}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ]
        .iter()
        .map(|frame| Ok(bytes::Bytes::from(format!("data: {frame}\n\n"))))
        .collect();

        let result = spawn(
            &parent,
            "say hi",
            SpawnConfig {
                // One step may be the closing step of a budget, and then the
                // turn is Incomplete; two keeps this a plain answered turn.
                max_turns: 2,
                stream: true,
                ..Default::default()
            },
            |sub| {
                disable_context_budget(sub);
                sub.set_test_chat_responses(vec![Ok(LlmResponse::Stream(
                    LlmStream::from_translated(Box::pin(stream::iter(frames))),
                ))]);
                sub.set_event_callback(Arc::new(move |event| {
                    if event.event_type == aish_core::LlmEventType::ContentDelta {
                        if let Some(delta) = event.data.get("delta").and_then(|v| v.as_str()) {
                            sink.lock().push(delta.to_string());
                        }
                    }
                    None
                }));
            },
        )
        .await;

        assert_eq!(result.status, LoopStatus::Complete);
        assert_eq!(result.text, "hello");
        assert_eq!(
            deltas.lock().as_slice(),
            ["he", "llo"],
            "each fragment reaches the renderer before the turn ends"
        );
    }

    #[tokio::test]
    async fn test_spawn_max_turns_includes_last_assistant_text() {
        let parent = LlmSession::new("http://localhost", "key", "model", None, None);

        struct TextThenToolMockTool {
            name: String,
        }

        impl Tool for TextThenToolMockTool {
            fn name(&self) -> &str {
                &self.name
            }

            fn description(&self) -> &str {
                "mock"
            }

            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type": "object", "properties": {}})
            }

            fn execute(&self, _args: serde_json::Value) -> crate::types::ToolResult {
                crate::types::ToolResult::success("ok")
            }
        }

        fn mock_tool_call_with_content(text: &str) -> LlmResponse {
            LlmResponse::Json(serde_json::json!({
                "choices": [{
                    "message": {
                        "content": text,
                        "tool_calls": [{
                            "id": "c1",
                            "type": "function",
                            "function": {
                                "name": "grep",
                                "arguments": "{}",
                            }
                        }],
                    }
                }]
            }))
        }

        let result = spawn(
            &parent,
            "investigate",
            SpawnConfig {
                max_turns: 1,
                ..Default::default()
            },
            |sub| {
                disable_context_budget(sub);
                sub.set_test_chat_responses(vec![Ok(mock_tool_call_with_content(
                    "partial findings",
                ))]);
                sub.register_tool(Box::new(TextThenToolMockTool {
                    name: "grep".to_string(),
                }));
            },
        )
        .await;

        assert_eq!(result.status, LoopStatus::Incomplete);
        assert_eq!(
            result.text,
            "[incomplete: max turns reached]\npartial findings"
        );
    }

    #[tokio::test]
    async fn test_spawn_fatal_llm_error() {
        use aish_core::AishError;

        let parent = LlmSession::new("http://localhost", "key", "model", None, None);

        let result = spawn(&parent, "task", SpawnConfig::default(), |sub| {
            disable_context_budget(sub);
            sub.set_test_chat_responses(vec![Err(AishError::Llm("upstream failure".into()))]);
        })
        .await;

        assert_eq!(result.status, LoopStatus::Fatal);
        assert!(result.text.is_empty());
    }

    #[tokio::test]
    async fn test_spawn_builtin_plan_max_turns_is_twenty() {
        let registry = AgentRegistry::builtin();
        assert_eq!(registry.resolve("plan").expect("plan").max_turns, 20);
    }

    #[test]
    fn test_effective_max_turns_applies_global_cap() {
        use super::effective_max_turns;

        assert_eq!(effective_max_turns(15), 15);
        assert_eq!(effective_max_turns(20), 20);
        assert_eq!(effective_max_turns(25), 25);
        assert_eq!(effective_max_turns(35), GLOBAL_MAX_TURNS);
    }

    #[tokio::test]
    async fn test_spawn_respects_global_max_turns_at_runtime() {
        let parent = LlmSession::new("http://localhost", "key", "model", None, None);

        let responses: Vec<_> = (0..GLOBAL_MAX_TURNS + 3)
            .map(|i| Ok(mock_tool_call_response(&[(&format!("c{i}"), "grep", "{}")])))
            .collect();

        let result = spawn(
            &parent,
            "deep task",
            SpawnConfig {
                max_turns: effective_max_turns(100),
                ..Default::default()
            },
            |sub| {
                disable_context_budget(sub);
                sub.set_test_chat_responses(responses);
                sub.register_tool(Box::new(MockTool::new("grep")));
            },
        )
        .await;

        assert_eq!(result.status, LoopStatus::Incomplete);
        assert!(result.text.starts_with("[incomplete: max turns reached]"));
    }

    #[tokio::test]
    async fn test_spawn_builtin_max_turns_exhaustion() {
        let mut parent = LlmSession::new("http://localhost", "key", "model", None, None);
        parent.register_tool(Box::new(MockTool::new("grep")));

        let registry = AgentRegistry::builtin();
        let explore_turns = registry.resolve("explore").expect("explore").max_turns;

        let responses: Vec<_> = (0..explore_turns + 2)
            .map(|i| Ok(mock_tool_call_response(&[(&format!("c{i}"), "grep", "{}")])))
            .collect();

        let result = spawn_builtin(
            &parent,
            &registry,
            "explore",
            "deep search",
            |sub, _specs| {
                configure_spawn_test(sub, responses);
            },
        )
        .await
        .expect("spawn should succeed");

        assert_eq!(result.status, LoopStatus::Incomplete);
        assert!(result.text.starts_with("[incomplete: max turns reached]"));
    }

    #[tokio::test]
    async fn test_spawn_builtin_forwards_sub_agent_metadata_on_events() {
        use aish_core::LlmEventType;
        use std::collections::HashSet;
        use std::sync::{Arc, Mutex};
        use uuid::Uuid;

        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_cb = captured.clone();

        let mut parent = LlmSession::new("http://localhost", "key", "model", None, None);
        parent.register_tool(Box::new(MockTool::new("grep")));
        parent.set_event_callback(Arc::new(move |event| {
            captured_cb.lock().unwrap().push(event);
            None
        }));

        let registry = AgentRegistry::builtin();
        let _ = spawn_builtin(
            &parent,
            &registry,
            "explore",
            "find nginx",
            |sub, _specs| {
                configure_spawn_test(
                    sub,
                    vec![
                        Ok(mock_tool_call_response(&[("c1", "grep", "{}")])),
                        Ok(mock_text_response("done")),
                    ],
                );
            },
        )
        .await
        .expect("spawn_builtin should succeed");

        let events = captured.lock().unwrap();
        let sub_events: Vec<_> = events
            .iter()
            .filter(|event| {
                event.data.get("source").and_then(|value| value.as_str()) == Some("sub_agent")
            })
            .collect();

        assert!(!sub_events.is_empty());
        for event in &sub_events {
            assert_eq!(
                event
                    .data
                    .get("agent_type")
                    .and_then(|value| value.as_str()),
                Some("explore")
            );
            assert_eq!(
                event.data.get("depth").and_then(|value| value.as_u64()),
                Some(super::super::event_metadata::SUB_AGENT_DEPTH as u64)
            );
            let spawn_id = event
                .data
                .get("spawn_id")
                .and_then(|value| value.as_str())
                .expect("spawn_id");
            assert!(Uuid::parse_str(spawn_id).is_ok(), "spawn_id must be a UUID");
        }

        let spawn_ids: HashSet<_> = sub_events
            .iter()
            .filter_map(|event| event.data.get("spawn_id").and_then(|value| value.as_str()))
            .collect();
        assert_eq!(spawn_ids.len(), 1);

        assert!(sub_events
            .iter()
            .any(|event| event.event_type == LlmEventType::GenerationStart));
        assert!(sub_events
            .iter()
            .any(|event| event.event_type == LlmEventType::ToolExecutionStart));
    }

    #[tokio::test]
    async fn test_spawn_definition_command_diagnose_without_registry() {
        let mut parent = LlmSession::new("http://localhost", "key", "model", None, None);
        parent.register_tool(Box::new(MockTool::new("grep")));
        parent.register_tool(Box::new(MockTool::new("glob")));
        parent.register_tool(Box::new(MockTool::new("read_file")));
        parent.register_tool(Box::new(MockTool::new("bash")));
        parent.register_tool(Box::new(MockTool::new("skill")));
        parent.register_tool(Box::new(MockTool::new("Agent")));

        let def = AgentDefinition::command_diagnose("diagnose prompt".into());
        let result = spawn_definition(&parent, &def, "why failed", |sub, specs| {
            configure_spawn_test(
                sub,
                vec![Ok(mock_text_response(
                    r#"{"type":"diagnose_report","root_cause":"x","evidence":["e"],"suggested_fix":null,"verify_commands":[],"risk_notes":null,"confidence":"high"}"#,
                ))],
            );
            let names: Vec<_> = specs.iter().map(|s| s.function.name.as_str()).collect();
            for expected in ["grep", "glob", "read_file", "bash"] {
                assert!(names.contains(&expected), "missing {expected}");
            }
            assert_eq!(names.len(), 4);
            assert!(!names.contains(&"skill"));
            assert!(!names.contains(&"Agent"));
        })
        .await;

        assert_eq!(result.status, LoopStatus::Complete);
        assert!(result.text.contains("diagnose_report"));
    }

    #[tokio::test]
    async fn test_spawn_builtin_troubleshoot_inherits_skill() {
        let mut parent = LlmSession::new("http://localhost", "key", "model", None, None);
        parent.register_tool(Box::new(MockTool::new("grep")));
        parent.register_tool(Box::new(MockTool::new("bash")));
        parent.register_tool(Box::new(MockTool::new("read_file")));
        parent.register_tool(Box::new(MockTool::new("skill")));
        parent.register_tool(Box::new(MockTool::new("write_file")));

        let registry = AgentRegistry::builtin();
        let result = spawn_builtin(
            &parent,
            &registry,
            "troubleshoot",
            "system slow",
            |sub, specs| {
                configure_spawn_test(sub, vec![Ok(mock_text_response("cpu contended"))]);
                let names: Vec<_> = specs.iter().map(|s| s.function.name.as_str()).collect();
                assert!(names.contains(&"skill"));
                assert!(names.contains(&"bash"));
                assert!(!names.contains(&"write_file"));
            },
        )
        .await
        .expect("troubleshoot spawn");

        assert_eq!(result.status, LoopStatus::Complete);
        assert_eq!(result.text, "cpu contended");
    }

    #[tokio::test]
    async fn test_spawn_fatal_preserves_partial_messages() {
        // First turn: assistant calls `grep`, MockTool returns "ok".
        // Second turn: LLM request fails. The parent must receive the
        // completed tool result (issue #489).
        let parent = LlmSession::new("http://localhost", "key", "model", None, None);

        let result = spawn(&parent, "task", SpawnConfig::default(), |sub| {
            disable_context_budget(sub);
            sub.set_test_chat_responses(vec![
                Ok(mock_tool_call_response(&[(
                    "c1",
                    "grep",
                    r#"{"pattern":"x"}"#,
                )])),
                Err(AishError::Llm("upstream failure".into())),
            ]);
            sub.register_tool(Box::new(MockTool::new("grep")));
        })
        .await;

        assert_eq!(result.status, LoopStatus::Fatal);
        assert_eq!(result.error_category, Some("llm".to_string()));
        assert!(
            !result.partial_messages.is_empty(),
            "partial messages must propagate"
        );
        let has_ok = result
            .partial_messages
            .iter()
            .any(|m| m.role == "tool" && m.text_content() == Some("ok"));
        assert!(has_ok, "tool result must be retained in partial_messages");
    }

    #[tokio::test]
    async fn test_spawn_fatal_preserves_multiple_tool_results() {
        // Two tools succeed, then LLM fails. All tool results must survive.
        let parent = LlmSession::new("http://localhost", "key", "model", None, None);

        let result = spawn(&parent, "task", SpawnConfig::default(), |sub| {
            disable_context_budget(sub);
            sub.set_test_chat_responses(vec![
                Ok(mock_tool_call_response(&[(
                    "c1",
                    "grep",
                    r#"{"pattern":"a"}"#,
                )])),
                Ok(mock_tool_call_response(&[(
                    "c2",
                    "read_file",
                    r#"{"path":"x"}"#,
                )])),
                Err(AishError::Llm("connection reset".into())),
            ]);
            sub.register_tool(Box::new(MockTool::new("grep")));
            sub.register_tool(Box::new(MockTool::new("read_file")));
        })
        .await;

        assert_eq!(result.status, LoopStatus::Fatal);
        assert_eq!(result.error_category, Some("llm".to_string()));
        // 2 assistant tool-call messages + 2 tool-result messages = 4.
        assert_eq!(
            result.partial_messages.len(),
            4,
            "all partial messages must be preserved: got {:?}",
            result.partial_messages
        );
        let outputs: Vec<_> = result
            .partial_messages
            .iter()
            .filter(|m| m.role == "tool")
            .map(|m| m.text_content().unwrap_or_default())
            .collect();
        assert!(outputs.contains(&"ok"), "tool result must survive");
    }
}
