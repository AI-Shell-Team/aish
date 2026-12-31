use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use aish_context::{ContextBudgetPolicy, ContextMessage};
use aish_core::{
    AishError, AuditEvent, AuditSink, LlmEvent, LlmEventType, PlanModeState, ReasoningEffort,
};
use aish_security::secret::SecretScanner;

use crate::api::{stream_simple, ApiDialect, StreamContext};
use crate::approval_memory::{ApprovalChoice, ApprovalMemory};
use crate::client::LlmResponse;
use crate::langfuse::LangfuseClient;
use crate::rotation::{FailureKind, RotationState};
use crate::streaming::{extract_message_text, SseEvent, StreamParser};
use crate::types::*;

mod audit;
mod policy;
mod trim;

use policy::*;
use trim::*;

pub(crate) struct NormalizedToolCallBatch {
    pub(crate) calls: Vec<ToolCall>,
    pub(crate) conflicting_ids: HashSet<String>,
    pub(crate) duplicate_count: usize,
}

/// Remove same-ID replays before they can reach tools or provider history.
/// Reusing an ID with different parameters is ambiguous, so every call with
/// that ID is rejected instead of executing the first one speculatively.
pub(crate) fn normalize_tool_call_batch(tool_calls: &[ToolCall]) -> NormalizedToolCallBatch {
    let mut calls = Vec::with_capacity(tool_calls.len());
    let mut first_by_id = HashMap::<String, usize>::with_capacity(tool_calls.len());
    let mut duplicate_counts = HashMap::<String, usize>::new();
    let mut conflicting_ids = HashSet::new();

    for call in tool_calls {
        if call.id.is_empty() {
            calls.push(call.clone());
            continue;
        }
        if conflicting_ids.contains(&call.id) {
            continue;
        }
        let Some(&first_index) = first_by_id.get(&call.id) else {
            first_by_id.insert(call.id.clone(), calls.len());
            calls.push(call.clone());
            continue;
        };

        let first = &calls[first_index];
        let first_args = serde_json::from_str::<serde_json::Value>(&first.arguments)
            .unwrap_or_else(|_| serde_json::Value::String(first.arguments.clone()));
        let call_args = serde_json::from_str::<serde_json::Value>(&call.arguments)
            .unwrap_or_else(|_| serde_json::Value::String(call.arguments.clone()));
        if first.name == call.name && first_args == call_args {
            *duplicate_counts.entry(call.id.clone()).or_default() += 1;
        } else {
            conflicting_ids.insert(call.id.clone());
            duplicate_counts.remove(&call.id);
        }
    }

    NormalizedToolCallBatch {
        calls,
        duplicate_count: duplicate_counts.values().sum(),
        conflicting_ids,
    }
}

/// One request as the model received it, for tests.
#[cfg(test)]
#[derive(Debug, Clone)]
pub struct SentRequest {
    pub messages: Vec<ChatMessage>,
    /// Tool names offered with this request; `None` means no tools were sent.
    pub tools: Option<Vec<String>>,
}

/// Main LLM session that orchestrates the chat loop with tool calling.
pub struct LlmSession {
    stream_ctx: StreamContext,
    api_dialect: ApiDialect,
    tools: HashMap<String, Arc<dyn Tool>>,
    cancellation_token: Arc<CancellationToken>,
    event_callback: Option<Arc<dyn Fn(LlmEvent) -> Option<LlmCallbackResult> + Send + Sync>>,
    /// Durable checkpoint invoked after each complete tool batch (issue #748).
    /// Runs synchronously before the next provider await so SIGHUP/SIGKILL
    /// cannot lose completed tool evidence.
    turn_checkpoint_callback: Option<Arc<dyn Fn(&[ChatMessage]) + Send + Sync>>,
    confirmation_callback:
        Option<Arc<dyn Fn(&PreflightSecurityContext) -> ApprovalChoice + Send + Sync>>,
    security_notice_callback: Option<Arc<dyn Fn(&PreflightSecurityContext) + Send + Sync>>,
    /// Session-scoped approval memory. When set, commands the user approved
    /// with "remember" skip confirmation (and the sandbox preflight) for the
    /// rest of the session on the same host.
    approval_memory: Option<Arc<parking_lot::Mutex<ApprovalMemory>>>,
    /// Callback invoked when the tool-call iteration limit is reached.
    /// Receives the current iteration count and returns true to reset and continue.
    iteration_limit_callback: Option<Arc<dyn Fn(u32) -> bool + Send + Sync>>,
    audit_sink: Option<Arc<dyn AuditSink>>,
    audit_redactor: Option<Arc<dyn Fn(&str) -> String + Send + Sync>>,
    /// Redacts secret values from every tool output before it enters the
    /// session's messages, events, or audit trail.
    tool_output_scanner: Option<SecretScanner>,
    audit_session_uuid: Option<String>,
    audit_user: Option<String>,
    /// Dynamic host reference — updated by the PTY forwarding loop when the
    /// user enters or exits nested SSH sessions.  Stored as a shared mutex so
    /// that audit events always reflect the *current* remote host, not a
    /// snapshot taken at session creation time.
    audit_host: Option<Arc<Mutex<Option<String>>>>,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    /// How much reasoning effort to ask the model for. `Auto` sends no
    /// provider-specific field (backward-compatible default).
    reasoning_effort: ReasoningEffort,
    langfuse: Option<LangfuseClient>,
    /// Stable Langfuse trace ID for the entire session (created once, reused across turns).
    langfuse_session_id: std::sync::Mutex<Option<String>>,
    /// Monotonic turn counter for naming spans within the session trace.
    langfuse_turn_counter: std::sync::atomic::AtomicU32,
    /// Monotonic turn sequence (always incremented, unlike the Langfuse
    /// counter) used to make synthetic tool-call ids unique across turns —
    /// persisted history replays ids from previous turns alongside new ones.
    turn_seq: std::sync::atomic::AtomicU32,
    /// Maximum context token budget. Messages are trimmed when exceeded.
    max_context_tokens: usize,
    context_budget_policy: ContextBudgetPolicy,
    /// Plan mode state for dynamic tool filtering.
    plan_state: Arc<Mutex<PlanModeState>>,
    /// Cumulative token usage statistics for this session.
    token_stats: std::sync::Mutex<crate::usage::TokenStats>,
    /// Locally estimated prompt tokens from the last API call's message list.
    /// Updated every iteration — reflects actual context window consumption
    /// regardless of whether the API reports prompt_tokens in streaming mode.
    last_prompt_estimate: std::sync::atomic::AtomicU64,
    /// Compaction mode applied during the current turn
    /// ("microcompact" | "full_compact"). Reset at the start of each
    /// `process_input` call; surfaced via the response footer so a shrinking
    /// ctx bar can be attributed to compaction rather than a miscount.
    last_turn_compaction: std::sync::Mutex<Option<&'static str>>,
    /// Per-session tool execution policy (read-only bash enforcement, etc.).
    tool_execution_policy: crate::tool_context::ToolExecutionPolicy,
    /// True for sessions created via [`Self::create_subsession`].
    is_sub_agent: bool,
    /// Multi-account rotation + model fallback state. `None` when disabled.
    rotation: Option<std::sync::Mutex<RotationState>>,
    /// Tool-loop messages (assistant tool_calls + tool results) completed
    /// before a mid-turn provider failure. Populated by `process_input`
    /// when the loop dies on an API error; drained by
    /// `take_last_partial_turn` so the shell layer can persist the
    /// evidence. Empty unless the previous turn failed mid-loop.
    last_partial_turn: parking_lot::Mutex<Vec<ChatMessage>>,
    /// Notices a producer queued for the next model step.
    ///
    /// Drained by the tool loop at a step boundary and sent as the current
    /// turn's tail only — never replayed, never persisted. See
    /// [`crate::notice`] for why this is a queue beside the conversation rather
    /// than a message in it.
    notice_queue: crate::notice::NoticeQueue,
    /// A producer polled once per step, for notices it owns rather than queues.
    ///
    /// `None` for every session that has no such producer (the main chat, a
    /// plain sub-agent), which leaves the wire bytes exactly as before.
    step_notice_source: Option<Arc<dyn crate::notice::StepNoticeSource>>,
    /// Scripted chat completion responses for unit/integration tests (pop in order).
    #[cfg(test)]
    test_chat_responses: Option<Arc<std::sync::Mutex<Vec<Result<LlmResponse, AishError>>>>>,
    /// Every request sent to the model, for tests that assert what the model
    /// was shown. `None` unless a test installs it.
    #[cfg(test)]
    test_sent_messages: Option<Arc<std::sync::Mutex<Vec<SentRequest>>>>,
}

impl LlmSession {
    pub fn new(
        api_base: &str,
        api_key: &str,
        model: &str,
        temperature: Option<f64>,
        max_tokens: Option<u32>,
    ) -> Self {
        Self::with_context(
            StreamContext::new(api_base, api_key, model, None),
            temperature,
            max_tokens,
        )
    }

    pub fn with_context(
        stream_ctx: StreamContext,
        temperature: Option<f64>,
        max_tokens: Option<u32>,
    ) -> Self {
        let api_dialect = stream_ctx.resolve_dialect();
        Self {
            stream_ctx,
            api_dialect,
            tools: HashMap::with_capacity(16),
            cancellation_token: Arc::new(CancellationToken::new()),
            event_callback: None,
            turn_checkpoint_callback: None,
            confirmation_callback: None,
            approval_memory: None,
            security_notice_callback: None,
            iteration_limit_callback: None,
            audit_sink: None,
            audit_redactor: None,
            tool_output_scanner: None,
            audit_session_uuid: None,
            audit_user: None,
            audit_host: None,
            temperature,
            max_tokens,
            reasoning_effort: ReasoningEffort::Auto,
            langfuse: None,
            langfuse_session_id: std::sync::Mutex::new(None),
            langfuse_turn_counter: std::sync::atomic::AtomicU32::new(0),
            turn_seq: std::sync::atomic::AtomicU32::new(0),
            max_context_tokens: 100_000,
            context_budget_policy: ContextBudgetPolicy::default(),
            plan_state: Arc::new(Mutex::new(PlanModeState::default())),
            token_stats: std::sync::Mutex::new(crate::usage::TokenStats::default()),
            last_prompt_estimate: std::sync::atomic::AtomicU64::new(0),
            last_partial_turn: parking_lot::Mutex::new(Vec::new()),
            last_turn_compaction: std::sync::Mutex::new(None),
            tool_execution_policy: crate::tool_context::ToolExecutionPolicy::default(),
            is_sub_agent: false,
            notice_queue: crate::notice::NoticeQueue::new(),
            step_notice_source: None,
            rotation: None,
            #[cfg(test)]
            test_chat_responses: None,
            #[cfg(test)]
            test_sent_messages: None,
        }
    }

    /// A handle on this session's notice queue.
    ///
    /// Cloning shares it, so a producer on another thread (a worker's control
    /// channel reader) can queue a notice for the running turn.
    pub fn notices(&self) -> crate::notice::NoticeQueue {
        self.notice_queue.clone()
    }

    /// Install the producer polled at each step boundary.
    ///
    /// Set on a worker's sub-session before its turn starts; the loop calls
    /// [`crate::notice::StepNoticeSource::drain`] once per step and sends what
    /// comes back as the turn's tail.
    pub fn set_step_notice_source(&mut self, source: Arc<dyn crate::notice::StepNoticeSource>) {
        self.step_notice_source = Some(source);
    }

    /// Everything waiting for the next model step: queued first, then polled.
    ///
    /// Both are drained at the same point so ordering between the two is fixed
    /// (queued notices are older), and a notice is sent exactly once.
    pub fn drain_step_notices(&self) -> Vec<crate::notice::StepNotice> {
        let mut notices = self.notice_queue.drain();
        if let Some(source) = &self.step_notice_source {
            notices.extend(source.drain());
        }
        notices
    }

    /// Hand person notices back when the request they rode never completed.
    ///
    /// Only the source can put a message back: the queue's producers have no
    /// way to make it unread, and the loop notices are derived from the turn
    /// itself. A failed request therefore restores exactly the notices whose
    /// delivery the producer can still take back.
    pub fn restore_step_notices(&self, notices: Vec<crate::notice::StepNotice>) {
        let person: Vec<_> = notices
            .into_iter()
            .filter(|notice| notice.source == crate::notice::NoticeSource::Person)
            .collect();
        if person.is_empty() {
            return;
        }
        if let Some(source) = &self.step_notice_source {
            source.restore(person);
        }
    }

    /// Bind a stable conversation id for OpenCode Go routing / prompt cache.
    pub fn set_opencode_session_id(&mut self, session_id: impl Into<String>) {
        self.stream_ctx.set_opencode_session_id(session_id);
    }

    /// Drain the tool-loop messages completed before the last mid-turn
    /// failure. Returns an empty vec when the previous turn succeeded (or
    /// failed before any tool ran). The caller is expected to persist these
    /// (assistant tool_calls + tool results) so partial-turn evidence
    /// survives the failure (issue #452).
    pub fn take_last_partial_turn(&self) -> Vec<ChatMessage> {
        std::mem::take(&mut self.last_partial_turn.lock())
    }

    /// Replace the partial-turn snapshot. Used by the sub-agent tool loop so
    /// a parent cancellation can retrieve the completed tool rounds even when
    /// the loop future is dropped mid-await (issue #779).
    pub(crate) fn replace_partial_turn(&self, messages: Vec<ChatMessage>) {
        *self.last_partial_turn.lock() = messages;
    }

    pub fn tool_execution_policy(&self) -> crate::tool_context::ToolExecutionPolicy {
        self.tool_execution_policy
    }

    /// Narrow a child's requested write policy so it never widens the parent.
    pub fn child_write_policy(&self, requested: crate::WritePolicy) -> crate::WritePolicy {
        self.tool_execution_policy.write_policy.stricter(requested)
    }

    pub fn set_tool_execution_policy(&mut self, policy: crate::tool_context::ToolExecutionPolicy) {
        self.tool_execution_policy = policy;
    }

    /// Whether this session is an isolated sub-agent loop (not the main shell chat).
    pub fn is_sub_agent(&self) -> bool {
        self.is_sub_agent
    }

    pub fn register_tool(&mut self, tool: Box<dyn Tool>) {
        self.register_shared_tool(Arc::from(tool));
    }

    /// Register a shared tool handle (used when inheriting parent tools into a sub-session).
    pub fn register_shared_tool(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), tool);
    }

    /// Remove a registered tool and return its handle, or `None` when the name is
    /// not registered. Used by the shell to drop a tool whose backing resource
    /// (an MCP server) went away or was disabled, so the model stops seeing it.
    pub fn unregister_tool(&mut self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.remove(name)
    }

    /// Return shared handles for tools whose names appear in `names` (order preserved).
    pub fn shared_tools_by_names<'a, I>(&self, names: I) -> Vec<Arc<dyn Tool>>
    where
        I: IntoIterator<Item = &'a str>,
    {
        names
            .into_iter()
            .filter_map(|name| self.tools.get(name).cloned())
            .collect()
    }

    pub fn set_event_callback(
        &mut self,
        cb: Arc<dyn Fn(LlmEvent) -> Option<LlmCallbackResult> + Send + Sync>,
    ) {
        self.event_callback = Some(cb);
    }

    /// Install the durable turn checkpoint callback (issue #748). It receives
    /// the just-completed tool batch
    /// (`[assistant(tool_calls), tool(result)...]`) exactly once after every
    /// call in the batch has a paired result.
    pub fn set_turn_checkpoint_callback(&mut self, cb: Arc<dyn Fn(&[ChatMessage]) + Send + Sync>) {
        self.turn_checkpoint_callback = Some(cb);
    }

    /// Clone the current event callback, if any.
    pub fn event_callback_arc(
        &self,
    ) -> Option<Arc<dyn Fn(LlmEvent) -> Option<LlmCallbackResult> + Send + Sync>> {
        self.event_callback.clone()
    }

    /// Set the confirmation callback invoked when a tool's preflight returns
    /// Confirm. The callback receives the security context and returns the
    /// user's approval choice (allow once, allow + remember, reply to AI, deny).
    pub fn set_confirmation_callback(
        &mut self,
        cb: Arc<dyn Fn(&PreflightSecurityContext) -> ApprovalChoice + Send + Sync>,
    ) {
        self.confirmation_callback = Some(cb);
    }

    /// Show a confirmation panel to the user via the installed callback and
    /// return their choice. Lets a tool raise an interactive yes/no gate
    /// mid-flight (e.g. a post-install "review this skill?" prompt) without
    /// going through preflight. If no callback is set, returns
    /// [`ApprovalChoice::Once`] (backward-compatible default allow).
    pub fn confirm(&self, ctx: &PreflightSecurityContext) -> ApprovalChoice {
        if let Some(cb) = &self.confirmation_callback {
            cb(ctx)
        } else {
            ApprovalChoice::Once
        }
    }

    /// Install session-scoped approval memory. When present, commands approved
    /// with "remember" (same host + normalized text, never sudo) skip
    /// confirmation for the rest of the session, as do tools with a stable
    /// target key (for example a WebFetch Host or an exact MCP call).
    pub fn set_approval_memory(&mut self, memory: Arc<parking_lot::Mutex<ApprovalMemory>>) {
        self.approval_memory = Some(memory);
    }

    /// True when this exact tool target was approved with "remember" earlier in
    /// the session.
    ///
    /// A tool consults this from its own preflight, after its block arm, so a
    /// remembered "yes" can relax a confirmation but never outvote a refusal
    /// (see `run_tool_preflight` for why MCP tools use this instead of the
    /// session-level shortcut). Sub-agent sessions always report `false`: a
    /// remembered "yes" from the main chat must not bypass the sub-agent's
    /// read-only bash enforcement (issue #545).
    pub fn is_approval_remembered(&self, tool_name: &str, target: &str) -> bool {
        if self.approval_memory_disabled() {
            return false;
        }
        self.approval_memory
            .as_ref()
            .is_some_and(|memory| memory.lock().is_target_allowed(tool_name, target))
    }

    /// Set the callback invoked when a tool's preflight returns a display-only security notice.
    pub fn set_security_notice_callback(
        &mut self,
        cb: Arc<dyn Fn(&PreflightSecurityContext) + Send + Sync>,
    ) {
        self.security_notice_callback = Some(cb);
    }

    /// Set the callback invoked when the tool-call iteration limit is reached.
    /// The callback receives the current iteration count and returns true to
    /// reset the counter and continue, or false to stop.
    pub fn set_iteration_limit_callback(&mut self, cb: Arc<dyn Fn(u32) -> bool + Send + Sync>) {
        self.iteration_limit_callback = Some(cb);
    }

    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    /// Return a shared reference to the cancellation token, allowing tools
    /// and other components to monitor cancellation without borrowing self.
    pub fn cancellation_token_arc(&self) -> Arc<CancellationToken> {
        Arc::clone(&self.cancellation_token)
    }

    /// Install scripted LLM responses for tests (consumed in FIFO order).
    #[cfg(test)]
    pub fn set_test_chat_responses(&mut self, responses: Vec<Result<LlmResponse, AishError>>) {
        self.test_chat_responses = Some(Arc::new(std::sync::Mutex::new(responses)));
    }

    /// Record every request sent to the model, for tests that assert what the
    /// model was shown rather than only what it answered.
    ///
    /// Returns the shared sink. `None` in production: the field does not exist
    /// outside `cfg(test)`.
    #[cfg(test)]
    pub fn capture_sent_messages(&mut self) -> Arc<std::sync::Mutex<Vec<SentRequest>>> {
        let sink = Arc::new(std::sync::Mutex::new(Vec::new()));
        self.test_sent_messages = Some(Arc::clone(&sink));
        sink
    }

    /// Set the maximum context token budget for message trimming.
    pub fn set_max_context_tokens(&mut self, max: usize) {
        self.max_context_tokens = max;
    }

    pub fn set_context_budget_policy(&mut self, policy: ContextBudgetPolicy) {
        self.max_context_tokens = policy.effective_context_window();
        self.context_budget_policy = policy;
    }

    /// Set an optional Langfuse client for observability tracing.
    pub fn set_langfuse(&mut self, client: LangfuseClient) {
        self.langfuse = Some(client);
    }

    /// Return tool specs for all registered tools.
    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|t| t.to_spec()).collect()
    }

    /// Iterate registered tools (for prompt assembly appendix).
    pub(crate) fn registered_tools(&self) -> impl Iterator<Item = &dyn Tool> {
        self.tools.values().map(|tool| tool.as_ref())
    }

    /// Get a reference to the plan state (for external coordination).
    pub fn plan_state(&self) -> Arc<Mutex<PlanModeState>> {
        Arc::clone(&self.plan_state)
    }

    /// Return the locally estimated prompt token count from the last API call.
    pub fn last_prompt_estimate(&self) -> u64 {
        self.last_prompt_estimate
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Record `messages`' token estimate as the current prompt depth.
    ///
    /// The native tool loop (the path supervisor workers take) has to report it
    /// too: without this, a worker's `last_prompt_estimate` stayed at zero for
    /// the whole turn and any context meter built on it read 0%.
    pub(crate) fn note_prompt_estimate(&self, messages: &[ChatMessage]) -> u64 {
        let estimate = estimate_chat_tokens(messages, &self.context_budget_policy) as u64;
        self.last_prompt_estimate
            .store(estimate, std::sync::atomic::Ordering::Relaxed);
        estimate
    }

    /// The full context window this session was configured with, in tokens.
    ///
    /// Callers that only hold a snapshot (a worker's context meter) need the
    /// denominator, and re-deriving it from config would give a different answer
    /// whenever the window came from a model table or a legacy budget key.
    pub fn context_window_tokens(&self) -> usize {
        self.context_budget_policy.context_window_tokens
    }

    /// Return the compaction mode applied during the current turn, if any.
    /// `Some("full_compact")` — history was summarized down;
    /// `Some("microcompact")` — only stale tool output was cleared.
    pub fn last_turn_compaction(&self) -> Option<&'static str> {
        *self.last_turn_compaction.lock().unwrap()
    }

    /// Report the compaction mode applied by the persistent context layer
    /// for the current turn, so the UI flag keeps working now that the
    /// send path no longer compacts outgoing copies.
    pub fn set_last_turn_compaction(&self, mode: Option<&'static str>) {
        *self.last_turn_compaction.lock().unwrap() = mode;
    }

    /// Return a snapshot of cumulative token usage statistics.
    pub fn token_stats(&self) -> crate::usage::TokenStats {
        self.token_stats.lock().unwrap().clone()
    }

    /// Merge cumulative usage totals from another session (sub-agent or
    /// auxiliary session) into this one. Only totals propagate — see
    /// [`crate::usage::TokenStats::merge_totals`].
    pub fn merge_token_stats(&self, other: &crate::usage::TokenStats) {
        self.token_stats.lock().unwrap().merge_totals(other);
    }

    /// Record token usage from a one-shot control-plane round.
    pub fn record_usage_public(&self, usage: crate::usage::TokenUsage) {
        self.record_usage(usage);
    }

    pub(crate) fn loop_temperature(&self) -> Option<f64> {
        self.temperature
    }

    pub(crate) fn loop_max_tokens(&self) -> Option<u32> {
        self.max_tokens
    }

    fn record_usage(&self, usage: crate::usage::TokenUsage) {
        self.token_stats.lock().unwrap().record(usage);
    }

    /// Update the model, optionally also updating API base and key.
    pub fn update_model(&mut self, model: &str, api_base: Option<&str>, api_key: Option<&str>) {
        self.stream_ctx.refresh_dialect(model, api_base, api_key);
        self.api_dialect = self.stream_ctx.resolve_dialect();
    }

    /// Update the explicit protocol selection and recompute the dialect.
    pub fn update_api(&mut self, api: aish_core::ApiProtocol) {
        self.stream_ctx.set_api(api);
        self.api_dialect = self.stream_ctx.resolve_dialect();
    }

    /// Update the output-token budget of the running session.
    ///
    /// `None` (and `Some(0)`) mean "no cap": the request omits the field
    /// and the provider applies the model's own output limit. Applied to
    /// the next request; already running tool iterations keep the budget
    /// they started with.
    pub fn set_max_tokens(&mut self, max_tokens: Option<u32>) {
        self.max_tokens = max_tokens;
    }

    /// Current output-token budget; `None` means the provider's own limit.
    pub fn max_tokens(&self) -> Option<u32> {
        self.max_tokens
    }

    /// Update the reasoning-effort level of the running session.
    ///
    /// Applied to the next request; already running tool iterations keep the
    /// level they started with. `Auto` sends nothing, preserving the model's
    /// own default.
    pub fn set_reasoning_effort(&mut self, effort: ReasoningEffort) {
        self.reasoning_effort = effort;
    }

    /// Current reasoning-effort level used for the next request.
    pub fn reasoning_effort(&self) -> ReasoningEffort {
        self.reasoning_effort
    }

    /// Install a multi-account rotation + fallback state. When set, every
    /// chat completion routes through the rotation loop, advancing to the next
    /// API account or fallback model on recoverable failures.
    pub fn set_rotation(&mut self, state: RotationState) {
        self.rotation = Some(std::sync::Mutex::new(state));
    }

    /// Snapshot of the rotation state for UI display (`/token`), if active.
    pub fn rotation_snapshot(&self) -> Option<crate::rotation::RotationSnapshot> {
        self.rotation.as_ref().map(|m| m.lock().unwrap().snapshot())
    }

    /// Disable rotation (e.g. after the user removes all extra accounts).
    pub fn clear_rotation(&mut self) {
        self.rotation = None;
    }

    /// Manually switch the active rotation account by name (the `/accounts use`
    /// path). Returns `false` when rotation is disabled or no account matches.
    pub fn use_rotation_account(&self, name: &str) -> bool {
        self.rotation
            .as_ref()
            .map(|m| m.lock().unwrap().use_account(name))
            .unwrap_or(false)
    }

    /// Name of the account currently in use, for restoring the selection
    /// across a rotation rebuild.
    pub fn current_rotation_account(&self) -> Option<String> {
        self.rotation
            .as_ref()
            .and_then(|m| m.lock().unwrap().current_account_name().map(String::from))
    }

    /// Return the current model name.
    pub fn model_name(&self) -> &str {
        &self.stream_ctx.model
    }

    /// Resolved model name sent to the API (prefixes stripped when applicable).
    pub fn resolved_model_name(&self) -> String {
        self.stream_ctx.resolved_model()
    }

    pub fn api_dialect(&self) -> ApiDialect {
        self.api_dialect
    }

    async fn chat_completion(
        &self,
        messages: &[ChatMessage],
        tools: Option<&[ToolSpec]>,
        stream: bool,
        temperature: Option<f64>,
        max_tokens: Option<u32>,
        reasoning: ReasoningEffort,
    ) -> Result<LlmResponse, AishError> {
        #[cfg(test)]
        if let Some(sink) = &self.test_sent_messages {
            sink.lock()
                .expect("sent-message sink poisoned")
                .push(SentRequest {
                    messages: messages.to_vec(),
                    tools: tools.map(|specs| {
                        specs
                            .iter()
                            .map(|spec| spec.function.name.clone())
                            .collect()
                    }),
                });
        }

        #[cfg(test)]
        if let Some(ref queue) = self.test_chat_responses {
            let mut q = queue.lock().expect("test chat response queue poisoned");
            if !q.is_empty() {
                return q.remove(0);
            }
        }

        // Fast path: no rotation configured — issue the request directly.
        let Some(rotation) = &self.rotation else {
            return stream_simple(
                self.api_dialect,
                &self.stream_ctx,
                messages,
                tools,
                stream,
                temperature,
                max_tokens,
                reasoning,
            )
            .await;
        };

        // Rotation path: try the current credential/model, and on a recoverable
        // failure (429 / usage-limit / 5xx / network / model error) advance to
        // the next account or fallback model until recovery is exhausted.
        loop {
            let cred = {
                let guard = rotation.lock().unwrap();
                guard.current(&self.stream_ctx.api_base)
            };
            let mut ctx = self.stream_ctx.clone();
            ctx.refresh_dialect(&cred.model, Some(&cred.api_base), Some(&cred.api_key));
            let dialect = ctx.resolve_dialect();

            match stream_simple(
                dialect,
                &ctx,
                messages,
                tools,
                stream,
                temperature,
                max_tokens,
                reasoning,
            )
            .await
            {
                Ok(resp) => {
                    rotation.lock().unwrap().on_success();
                    return Ok(resp);
                }
                Err(err) => {
                    let Some(kind) = FailureKind::from_error(&err) else {
                        return Err(err);
                    };
                    tracing::warn!(
                        error = %err,
                        kind = ?kind,
                        credential = %cred.label,
                        "LLM request failed; attempting credential/model rotation"
                    );
                    let advanced = rotation.lock().unwrap().advance_on_error(kind);
                    if !advanced {
                        if kind == FailureKind::ModelError {
                            let msg = rotation.lock().unwrap().model_exhaustion_error();
                            return Err(AishError::Llm(msg));
                        }
                        return Err(err);
                    }
                    let next = rotation.lock().unwrap().current(&self.stream_ctx.api_base);
                    tracing::info!(credential = %next.label, "rotated to next credential/model");
                }
            }
        }
    }

    /// Low-level chat completion returning the raw API response.
    pub async fn chat_completion_raw(
        &self,
        messages: &[ChatMessage],
        tools: Option<&[ToolSpec]>,
        stream: bool,
        temperature: Option<f64>,
        max_tokens: Option<u32>,
    ) -> Result<LlmResponse, AishError> {
        self.chat_completion(
            messages,
            tools,
            stream,
            temperature,
            max_tokens,
            self.reasoning_effort,
        )
        .await
    }

    pub async fn summarize_context_messages(
        &self,
        messages: &[ContextMessage],
        plan_state: Option<&PlanModeState>,
        summary_max_tokens: usize,
        focus: Option<&str>,
    ) -> Result<String, AishError> {
        let redacted;
        let messages = if self.tool_output_scanner.is_some() {
            redacted = messages
                .iter()
                .map(|message| {
                    let mut message = message.clone();
                    message.content = self.redact_sensitive_text(&message.content);
                    message
                })
                .collect::<Vec<_>>();
            redacted.as_slice()
        } else {
            messages
        };
        let prompt = build_context_summary_prompt(messages, plan_state, summary_max_tokens, focus);
        self.generate_compact_summary(prompt, summary_max_tokens)
            .await
    }

    /// Execute a tool call by its [`ToolCall`] descriptor (public wrapper).
    pub async fn execute_tool_external(&self, tool_call: &ToolCall) -> ToolResult {
        self.execute_tool(tool_call).await
    }

    /// Execute a tool by name with given arguments (async path).
    pub async fn execute_tool_by_name(
        &self,
        name: &str,
        args: serde_json::Value,
    ) -> Result<ToolResult, String> {
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| format!("Unknown tool: {}", name))?;
        if let Some(mut result) = self.run_tool_preflight(name, tool.as_ref(), &args) {
            self.redact_tool_output(&mut result);
            return Ok(result);
        }
        let mut result = tool
            .as_ref()
            .execute_async_in_session(args.clone(), self)
            .await;
        self.update_plan_state_after_tool(name, &args, &result);
        self.redact_tool_output(&mut result);
        Ok(result)
    }

    /// Emit an event through the callback (public for agent use).
    pub fn emit_event(&self, event: LlmEvent) {
        if let Some(cb) = &self.event_callback {
            let _ = cb(event);
        }
    }

    fn emit_inconclusive_response(&self, error_type: &str, message: String) {
        self.emit_event(LlmEvent {
            event_type: LlmEventType::Error,
            data: serde_json::json!({
                "error_type": error_type,
                "error_message": message,
            }),
            timestamp: now_timestamp(),
            metadata: None,
        });
        self.emit_event(LlmEvent {
            event_type: LlmEventType::OpEnd,
            data: serde_json::json!({
                "reason": "inconclusive",
                "error_type": error_type,
            }),
            timestamp: now_timestamp(),
            metadata: None,
        });
    }

    fn preserve_partial_tool_messages(
        &self,
        user_msg: &ChatMessage,
        messages: &[ChatMessage],
        initial_len: usize,
    ) {
        self.preserve_partial_tool_messages_with_skipped(user_msg, messages, initial_len, &[]);
    }

    /// Preserve the completed tail and append skipped tool results for any
    /// remaining calls in the same batch, keeping every tool_call_id paired
    /// when the outer future is dropped mid-batch (issue #779).
    fn preserve_partial_tool_messages_with_skipped(
        &self,
        user_msg: &ChatMessage,
        messages: &[ChatMessage],
        initial_len: usize,
        remaining: &[ToolCall],
    ) {
        let tail = slice_from_initial_len(messages, initial_len);
        if tail.is_empty() && remaining.is_empty() {
            return;
        }
        let mut partial = Vec::with_capacity(tail.len() + remaining.len() + 1);
        partial.push(user_msg.clone());
        partial.extend_from_slice(tail);
        for rest in remaining {
            partial.push(ChatMessage::tool_result(
                &rest.id,
                SKIPPED_CANCELLED_TOOL_RESULT,
            ));
        }
        *self.last_partial_turn.lock() = partial;
    }

    /// Emit the cancellation events, preserve completed evidence, and return
    /// the error every cancelled provider/tool wait must surface.
    fn finish_cancelled_turn(
        &self,
        user_msg: &ChatMessage,
        messages: &[ChatMessage],
        initial_len: usize,
    ) -> AishError {
        self.preserve_partial_tool_messages(user_msg, messages, initial_len);
        self.emit_event(LlmEvent {
            event_type: LlmEventType::Cancelled,
            data: serde_json::json!({}),
            timestamp: now_timestamp(),
            metadata: None,
        });
        self.emit_event(LlmEvent {
            event_type: LlmEventType::OpEnd,
            data: serde_json::json!({"reason": "cancelled"}),
            timestamp: now_timestamp(),
            metadata: None,
        });
        AishError::Cancelled
    }

    fn clear_partial_turn(&self) {
        self.last_partial_turn.lock().clear();
    }

    /// Process user input: send to LLM, handle tool calls in a loop, return final response.
    pub async fn process_input(
        &self,
        user_msg: &ChatMessage,
        context_messages: &[ChatMessage],
        system_message: Option<&str>,
        stream: bool,
    ) -> Result<crate::types::ProcessResult, AishError> {
        self.last_turn_compaction.lock().unwrap().take();
        // No partial evidence from an earlier turn may leak into this one.
        self.clear_partial_turn();
        let turn_seq = self
            .turn_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        // Emit operation start event
        self.emit_event(LlmEvent {
            event_type: LlmEventType::OpStart,
            data: serde_json::json!({"prompt_length": user_msg.text_byte_len()}),
            timestamp: now_timestamp(),
            metadata: None,
        });

        // Start or reuse Langfuse session trace.
        // The first call creates a session-level trace; subsequent turns
        // reuse the same trace so all generations/spans are grouped together.
        let trace_id = if let Some(ref langfuse) = self.langfuse {
            let existing_trace_id = self.langfuse_session_id.lock().unwrap().clone();
            let trace_id = if let Some(id) = existing_trace_id {
                Some(id)
            } else {
                let id = langfuse
                    .trace_session("session", &serde_json::json!({"session_start": true}))
                    .await;
                let mut session_id_guard = self.langfuse_session_id.lock().unwrap();
                Some(session_id_guard.get_or_insert_with(|| id.clone()).clone())
            };
            self.langfuse_turn_counter
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            trace_id
        } else {
            None
        };

        // Build initial message list
        let mut messages: Vec<ChatMessage> = Vec::new();
        let prompt_bundle = crate::prompt::PromptAssembly::build(
            self,
            crate::prompt::PromptContext::MainChat,
            system_message.unwrap_or(""),
        );
        if system_message.is_some() {
            messages.push(ChatMessage::system(prompt_bundle.system_message));
        }
        messages.extend_from_slice(context_messages);
        messages.push(user_msg.clone());

        messages = self.prepare_messages_for_send(messages).await;

        // OpenAI-compat prompt cache hint for Claude models on proxy endpoints only.
        let is_openai_compat_claude = self.api_dialect == ApiDialect::OpenAiCompletions
            && self.stream_ctx.model.to_lowercase().contains("claude");
        if is_openai_compat_claude {
            if let Some(msg) = messages.first_mut() {
                if msg.role == "system" {
                    msg.cache_control = Some(CacheControl::ephemeral());
                }
            }
        }

        let mut initial_len = rebase_initial_len(&messages, messages.len());

        let tool_specs = prompt_bundle.tool_specs;
        let has_tools = !tool_specs.is_empty();
        let cancel_token = self.cancellation_token_arc();

        // Tool calling loop (max iterations to prevent infinite loops)
        let mut iterations = 0u32;
        let max_iterations = 20u32;
        let mut consecutive_failures = 0usize;

        loop {
            if self.cancellation_token.is_cancelled() {
                return Err(self.finish_cancelled_turn(&user_msg, &messages, initial_len));
            }
            if iterations >= max_iterations {
                // Ask user whether to continue instead of hard-erroring
                let should_continue = if let Some(ref cb) = self.iteration_limit_callback {
                    cb(iterations)
                } else {
                    false
                };
                if should_continue {
                    tracing::info!(
                        iterations,
                        "User approved continuing past iteration limit, resetting counter"
                    );
                    iterations = 0;
                } else {
                    // Preserve completed tool-call evidence before stopping
                    // (issue #572). Same slice contract as the API-error
                    // path (#452): user message prefix + the post-initial
                    // loop messages with call/result pairing intact, so the
                    // shell layer can persist them and later turns see the
                    // completed work instead of re-running tools.
                    self.preserve_partial_tool_messages(&user_msg, &messages, initial_len);
                    self.emit_event(LlmEvent {
                        event_type: LlmEventType::Error,
                        data: serde_json::json!({"error": "Max tool call iterations reached"}),
                        timestamp: now_timestamp(),
                        metadata: None,
                    });
                    self.emit_event(LlmEvent {
                        event_type: LlmEventType::OpEnd,
                        data: serde_json::json!({"reason": "max_iterations"}),
                        timestamp: now_timestamp(),
                        metadata: None,
                    });
                    return Err(AishError::IterationLimit);
                }
            }
            iterations += 1;

            messages = self.prepare_messages_for_send(messages).await;
            initial_len = rebase_initial_len(&messages, initial_len);
            // Snapshot every completed tool round before awaiting the provider
            // (issue #779). The shell's Ctrl+C select drops this future at its
            // next await point, so an error-branch-only save is never reached;
            // this snapshot is the evidence the shell commits on cancellation.
            self.preserve_partial_tool_messages(&user_msg, &messages, initial_len);

            // Estimate prompt tokens locally for the context bar.
            // This works even when the streaming API doesn't report prompt_tokens.
            let estimate = estimate_chat_tokens(&messages, &self.context_budget_policy);
            self.last_prompt_estimate
                .store(estimate as u64, std::sync::atomic::Ordering::Relaxed);

            // Emit generation start BEFORE the API call so the display layer
            // can show a thinking animation while the request is in flight.
            // This matches the Python implementation where generation_start
            // fires before _create_completion_response.
            self.emit_event(LlmEvent {
                event_type: LlmEventType::GenerationStart,
                data: serde_json::json!({
                    "iteration": iterations,
                    "has_tools": has_tools,
                }),
                timestamp: now_timestamp(),
                metadata: None,
            });

            let response_result = tokio::select! {
                biased;
                _ = wait_for_cancellation(&cancel_token) => {
                    return Err(self.finish_cancelled_turn(&user_msg, &messages, initial_len));
                }
                r = self.chat_completion(
                    &messages,
                    if has_tools { Some(&tool_specs) } else { None },
                    stream,
                    self.temperature,
                    self.max_tokens,
                    self.reasoning_effort,
                ) => r,
            };
            let response = match response_result {
                Ok(r) => r,
                Err(e) => {
                    // Preserve the tool-loop messages (assistant tool_calls
                    // + tool results) completed before this failure so the
                    // shell layer can persist partial-turn evidence and let
                    // the user resume from the saved point (issue #452).
                    // The user message is prepended so the persisted slice
                    // is a self-contained, replayable turn prefix. When no
                    // tool message exists yet (first request failed) there
                    // is no evidence to preserve — keep the buffer empty.
                    self.preserve_partial_tool_messages(&user_msg, &messages, initial_len);
                    self.emit_event(LlmEvent {
                        event_type: LlmEventType::Error,
                        data: serde_json::json!({"error": e.to_string()}),
                        timestamp: now_timestamp(),
                        metadata: None,
                    });
                    self.emit_event(LlmEvent {
                        event_type: LlmEventType::OpEnd,
                        data: serde_json::json!({"reason": "api_error"}),
                        timestamp: now_timestamp(),
                        metadata: None,
                    });
                    return Err(e);
                }
            };

            match response {
                LlmResponse::Json(json) => {
                    let (content, reasoning_content, tool_calls, usage) =
                        StreamParser::parse_response(&json);
                    let finish_reason = json
                        .pointer("/choices/0/finish_reason")
                        .and_then(serde_json::Value::as_str);
                    let (pt, ct) = usage
                        .as_ref()
                        .map(|u| (u.prompt_tokens, u.completion_tokens))
                        .unwrap_or((0, 0));
                    if let Some(u) = usage {
                        self.record_usage(u);
                    }

                    // Log generation span to Langfuse for every LLM call
                    if let (Some(ref langfuse), Some(ref tid)) = (&self.langfuse, &trace_id) {
                        let span_name = format!(
                            "turn-{}-iter-{}",
                            self.langfuse_turn_counter
                                .load(std::sync::atomic::Ordering::Relaxed),
                            iterations
                        );
                        let resolved_model = self.stream_ctx.resolved_model();
                        langfuse
                            .span_generation(
                                tid,
                                &span_name,
                                &resolved_model,
                                serde_json::json!(messages),
                                content.as_deref().unwrap_or(""),
                                pt,
                                ct,
                            )
                            .await;
                    }

                    if finish_reason == Some("length") {
                        self.preserve_partial_tool_messages(&user_msg, &messages, initial_len);
                        self.emit_inconclusive_response(
                            "incomplete_response",
                            aish_i18n::t("shell.error.incomplete_response"),
                        );
                        return Err(AishError::IncompleteResponse);
                    }

                    if tool_calls.is_empty()
                        && content.as_deref().is_none_or(|text| text.trim().is_empty())
                    {
                        self.preserve_partial_tool_messages(&user_msg, &messages, initial_len);
                        self.emit_inconclusive_response(
                            "empty_response",
                            aish_i18n::t("shell.error.empty_response"),
                        );
                        return Err(AishError::EmptyResponse);
                    }

                    if tool_calls.is_empty() {
                        // Flush Langfuse buffer
                        if let Some(ref langfuse) = self.langfuse {
                            langfuse.flush().await;
                        }
                        // Emit generation end for final content response
                        self.emit_event(LlmEvent {
                            event_type: LlmEventType::GenerationEnd,
                            data: serde_json::json!({}),
                            timestamp: now_timestamp(),
                            metadata: None,
                        });
                        self.emit_event(LlmEvent {
                            event_type: LlmEventType::OpEnd,
                            data: serde_json::json!({"reason": "complete"}),
                            timestamp: now_timestamp(),
                            metadata: None,
                        });
                        let new_messages = slice_from_initial_len(&messages, initial_len).to_vec();
                        self.clear_partial_turn();
                        return Ok(crate::types::ProcessResult {
                            text: content.unwrap_or_default(),
                            new_messages,
                        });
                    }

                    // The provider generation is complete even when it carries
                    // tool calls. Close the generation span before executing
                    // tools so streaming UI spinners/reasoning overlays stop
                    // instead of overwriting confirmation prompts and output.
                    self.emit_event(LlmEvent {
                        event_type: LlmEventType::GenerationEnd,
                        data: serde_json::json!({}),
                        timestamp: now_timestamp(),
                        metadata: None,
                    });
                    if self.cancellation_token.is_cancelled() {
                        return Err(self.finish_cancelled_turn(&user_msg, &messages, initial_len));
                    }

                    // Add assistant message with tool calls
                    let assistant_msg = json
                        .get("choices")
                        .and_then(|c| c.as_array())
                        .and_then(|a| a.first())
                        .and_then(|c| c.get("message"));

                    if let Some(msg) = assistant_msg {
                        let mut chat_msg = ChatMessage::assistant("");
                        chat_msg.content =
                            extract_message_text(msg.get("content")).map(MessageContent::Text);
                        chat_msg.tool_calls = Some(tool_calls.clone());
                        chat_msg.reasoning_content = reasoning_content;
                        messages.push(chat_msg);
                    }

                    if let Some(pr) = self
                        .run_tool_calls(
                            &user_msg,
                            &tool_calls,
                            &mut messages,
                            &mut consecutive_failures,
                            &trace_id,
                            initial_len,
                        )
                        .await
                    {
                        self.clear_partial_turn();
                        return Ok(pr);
                    }

                    // Trim old tool-call rounds to prevent unbounded growth
                    smart_trim_tool_loop(&mut messages, initial_len);
                }

                LlmResponse::Stream(resp) => {
                    let mut accumulated = String::with_capacity(4096);
                    let mut reasoning_accumulated = String::with_capacity(1024);
                    let mut tool_calls_accum: HashMap<
                        usize,
                        (String, String, String, Option<serde_json::Value>),
                    > = HashMap::with_capacity(8); // index -> (id, name, args, provider_metadata)

                    let mut stream_done = false;
                    let mut stream_eof = false;
                    let mut stream_completed = false;
                    let mut finish_reason: Option<String> = None;
                    let mut text_buffer = String::with_capacity(4096);
                    let mut stream = resp;
                    let mut reasoning_started = false;
                    // Track whether tool calls have been seen in this stream,
                    // used to emit content preview (matching Python's
                    // content_preview_started / tool_calls_seen logic).
                    let mut tool_calls_seen = false;
                    let mut content_preview_started = false;
                    // Accumulate token usage from SSE chunks
                    let mut stream_prompt_tokens: u64 = 0;
                    let mut stream_completion_tokens: u64 = 0;
                    let mut stream_cached_tokens: u64 = 0;

                    while !stream_done {
                        if self.cancellation_token.is_cancelled() {
                            return Err(self.finish_cancelled_turn(
                                &user_msg,
                                &messages,
                                initial_len,
                            ));
                        }

                        let chunk_result = tokio::select! {
                            biased;
                            _ = wait_for_cancellation(&cancel_token) => {
                                return Err(self.finish_cancelled_turn(
                                    &user_msg,
                                    &messages,
                                    initial_len,
                                ));
                            }
                            r = stream.chunk() => r,
                        };
                        match chunk_result {
                            Ok(Some(chunk)) => {
                                text_buffer.push_str(&String::from_utf8_lossy(&chunk));
                            }
                            Ok(None) => {
                                stream_eof = true;
                                if !text_buffer.is_empty() {
                                    // SSE dispatches a pending final event at EOF, even
                                    // when its data line ended with only one newline.
                                    text_buffer.push_str("\n\n");
                                }
                            }
                            Err(e) => {
                                // Preserve partial-turn evidence the same way
                                // as the non-streaming API-error path (issue
                                // #452). Stream errors happen mid-request, so
                                // everything before `initial_len` in this
                                // iteration is already-completed tool work.
                                let mut partial: Vec<ChatMessage> = vec![user_msg.clone()];
                                partial.extend(
                                    slice_from_initial_len(&messages, initial_len)
                                        .iter()
                                        .cloned(),
                                );
                                *self.last_partial_turn.lock() = partial;
                                // Emit error event (matching Python's streaming error
                                // pattern: emit error and break, don't panic).
                                self.emit_event(LlmEvent {
                                    event_type: LlmEventType::Error,
                                    data: serde_json::json!({
                                        "error_type": "streaming_error",
                                        "error_message": format!("Stream error: {}", e),
                                    }),
                                    timestamp: now_timestamp(),
                                    metadata: None,
                                });
                                // End reasoning if active before returning error
                                if reasoning_started {
                                    self.emit_event(LlmEvent {
                                        event_type: LlmEventType::ReasoningEnd,
                                        data: serde_json::json!({}),
                                        timestamp: now_timestamp(),
                                        metadata: None,
                                    });
                                }
                                return Err(AishError::Llm(format!("Stream error: {}", e)));
                            }
                        }
                        // Process complete SSE blocks (delimited by double newline).
                        // A pending final data line is delimited above at EOF so its
                        // content and finish reason are handled before completeness is
                        // checked.
                        while let Some(pos) = text_buffer.find("\n\n") {
                            let block = text_buffer[..pos].to_string();
                            text_buffer = text_buffer[pos + 2..].to_string();

                            for line in block.lines() {
                                let (events, chunk_usage) = StreamParser::parse_sse_chunk(line);
                                if let Some(u) = chunk_usage {
                                    stream_prompt_tokens = u.prompt_tokens;
                                    stream_completion_tokens = u.completion_tokens;
                                    stream_cached_tokens = u.cached_tokens;
                                }
                                // Content is emitted before ToolCallDelta in
                                // the same parse batch, so look ahead: a
                                // same-frame tool call must still preview
                                // the assistant text.
                                let frame_has_tool_call = events
                                    .iter()
                                    .any(|event| matches!(event, SseEvent::ToolCallDelta { .. }));
                                for event in events {
                                    match event {
                                        SseEvent::ContentDelta(delta) => {
                                            accumulated.push_str(&delta);
                                            // Python pattern: only emit content
                                            // delta during streaming when tool
                                            // calls are present. For plain
                                            // conversations the response is
                                            // rendered by the caller after the
                                            // operation completes.
                                            if tool_calls_seen || frame_has_tool_call {
                                                if !content_preview_started {
                                                    content_preview_started = true;
                                                    self.emit_content_delta(
                                                        &accumulated,
                                                        &accumulated,
                                                    );
                                                } else {
                                                    self.emit_content_delta(&delta, &accumulated);
                                                }
                                            }
                                        }
                                        SseEvent::ReasoningDelta(delta) => {
                                            reasoning_accumulated.push_str(&delta);
                                            if !reasoning_started {
                                                reasoning_started = true;
                                                self.emit_event(LlmEvent {
                                                    event_type: LlmEventType::ReasoningStart,
                                                    data: serde_json::json!({}),
                                                    timestamp: now_timestamp(),
                                                    metadata: None,
                                                });
                                            }
                                            self.emit_event(LlmEvent {
                                                event_type: LlmEventType::ReasoningDelta,
                                                data: serde_json::json!({
                                                    "delta": delta
                                                }),
                                                timestamp: now_timestamp(),
                                                metadata: None,
                                            });
                                        }
                                        SseEvent::ToolCallDelta {
                                            index,
                                            id,
                                            name,
                                            arguments,
                                            provider_metadata,
                                        } => {
                                            tool_calls_seen = true;
                                            let entry = tool_calls_accum
                                                .entry(index)
                                                .or_insert_with(|| {
                                                    (
                                                        String::new(),
                                                        String::new(),
                                                        String::new(),
                                                        None,
                                                    )
                                                });
                                            if let Some(i) = id {
                                                if !i.is_empty() {
                                                    entry.0 = i;
                                                }
                                            }
                                            if let Some(n) = name {
                                                if !n.is_empty() {
                                                    entry.1 = n;
                                                }
                                            }
                                            if let Some(a) = arguments {
                                                entry.2.push_str(&a);
                                            }
                                            if let Some(metadata) = provider_metadata {
                                                entry.3 = Some(metadata);
                                            }
                                        }
                                        SseEvent::Finish(reason) => {
                                            finish_reason = Some(reason);
                                        }
                                        SseEvent::Done => {
                                            stream_done = true;
                                            stream_completed = true;
                                        }
                                    }
                                }
                            }
                        }
                        if stream_eof {
                            break;
                        }
                    }

                    // Record usage once after the stream completes. The final
                    // chunk carries cumulative totals — assigning (not +=)
                    // avoids double-counting if a non-compliant server sends
                    // usage in multiple chunks.
                    if stream_prompt_tokens > 0 || stream_completion_tokens > 0 {
                        self.record_usage(crate::usage::TokenUsage {
                            prompt_tokens: stream_prompt_tokens,
                            completion_tokens: stream_completion_tokens,
                            cached_tokens: stream_cached_tokens,
                        });
                    }

                    // End reasoning if it was started
                    if reasoning_started {
                        self.emit_event(LlmEvent {
                            event_type: LlmEventType::ReasoningEnd,
                            data: serde_json::json!({}),
                            timestamp: now_timestamp(),
                            metadata: None,
                        });
                    }

                    // Log generation span to Langfuse for every LLM call
                    if let (Some(ref langfuse), Some(ref tid)) = (&self.langfuse, &trace_id) {
                        let span_name = format!(
                            "turn-{}-iter-{}",
                            self.langfuse_turn_counter
                                .load(std::sync::atomic::Ordering::Relaxed),
                            iterations
                        );
                        let resolved_model = self.stream_ctx.resolved_model();
                        langfuse
                            .span_generation(
                                tid,
                                &span_name,
                                &resolved_model,
                                serde_json::json!(messages),
                                &accumulated,
                                stream_prompt_tokens,
                                stream_completion_tokens,
                            )
                            .await;
                    }

                    if finish_reason.as_deref() == Some("length")
                        || (!stream_completed && finish_reason.is_none())
                    {
                        if let Some(ref langfuse) = self.langfuse {
                            langfuse.flush().await;
                        }
                        self.preserve_partial_tool_messages(&user_msg, &messages, initial_len);
                        self.emit_inconclusive_response(
                            "incomplete_response",
                            aish_i18n::t("shell.error.incomplete_response"),
                        );
                        return Err(AishError::IncompleteResponse);
                    }

                    // No tool calls — return accumulated content
                    if tool_calls_accum.is_empty() {
                        if accumulated.trim().is_empty() {
                            if let Some(ref langfuse) = self.langfuse {
                                langfuse.flush().await;
                            }
                            self.preserve_partial_tool_messages(&user_msg, &messages, initial_len);
                            self.emit_inconclusive_response(
                                "empty_response",
                                aish_i18n::t("shell.error.empty_response"),
                            );
                            return Err(AishError::EmptyResponse);
                        }
                        // Flush Langfuse buffer
                        if let Some(ref langfuse) = self.langfuse {
                            langfuse.flush().await;
                        }
                        // Emit generation end for streamed content response
                        self.emit_event(LlmEvent {
                            event_type: LlmEventType::GenerationEnd,
                            data: serde_json::json!({}),
                            timestamp: now_timestamp(),
                            metadata: None,
                        });
                        self.emit_event(LlmEvent {
                            event_type: LlmEventType::OpEnd,
                            data: serde_json::json!({"reason": "stream_complete"}),
                            timestamp: now_timestamp(),
                            metadata: None,
                        });
                        let new_messages = slice_from_initial_len(&messages, initial_len).to_vec();
                        self.clear_partial_turn();
                        return Ok(crate::types::ProcessResult {
                            text: accumulated,
                            new_messages,
                        });
                    }

                    // Close the generation span before executing tools so UI
                    // spinners and reasoning overlays stop before the command
                    // confirmation prompt and command output are printed.
                    self.emit_event(LlmEvent {
                        event_type: LlmEventType::GenerationEnd,
                        data: serde_json::json!({}),
                        timestamp: now_timestamp(),
                        metadata: None,
                    });
                    if self.cancellation_token.is_cancelled() {
                        return Err(self.finish_cancelled_turn(&user_msg, &messages, initial_len));
                    }

                    // Build sorted tool calls from accumulated deltas.
                    // Validate that all accumulated tool calls have non-empty
                    // id and name (matching Python's missing_ids check).
                    let mut sorted_calls: Vec<(
                        usize,
                        (String, String, String, Option<serde_json::Value>),
                    )> = tool_calls_accum.into_iter().collect();
                    sorted_calls.sort_by_key(|(i, _)| *i);

                    let mut missing_ids = Vec::new();
                    let tool_calls: Vec<ToolCall> = sorted_calls
                        .into_iter()
                        .enumerate()
                        .filter_map(
                            |(seq_idx, (orig_idx, (id, name, args, provider_metadata)))| {
                                // Some providers omit the id in streaming deltas.
                                // Fall back to a synthetic id so the tool call can still execute.
                                // The turn sequence keeps ids unique across turns
                                // now that tool-call history persists in context.
                                let id = if id.is_empty() {
                                    format!("tc_{turn_seq}_{orig_idx}")
                                } else {
                                    id
                                };
                                if name.is_empty() {
                                    missing_ids.push(seq_idx);
                                    None
                                } else {
                                    Some(ToolCall {
                                        id,
                                        name,
                                        arguments: args,
                                        provider_metadata,
                                    })
                                }
                            },
                        )
                        .collect();

                    if !missing_ids.is_empty() {
                        tracing::warn!(
                            "Dropping tool calls with missing name at indexes: {:?}",
                            missing_ids
                        );
                        // Emit error event for malformed tool calls
                        self.emit_event(LlmEvent {
                            event_type: LlmEventType::Error,
                            data: serde_json::json!({
                                "error_type": "stream_chunk_builder_error",
                                "error_message": format!(
                                    "tool_calls missing name at indexes: {:?}",
                                    missing_ids
                                ),
                            }),
                            timestamp: now_timestamp(),
                            metadata: None,
                        });
                    }

                    // If all tool calls were malformed, fail the turn. Returning
                    // Ok(ProcessResult) lets the shell persist a completed turn
                    // even though no tool ran.
                    if tool_calls.is_empty() {
                        self.emit_event(LlmEvent {
                            event_type: LlmEventType::OpEnd,
                            data: serde_json::json!({"reason": "malformed_tool_calls"}),
                            timestamp: now_timestamp(),
                            metadata: None,
                        });
                        return Err(AishError::Llm(format!(
                            "tool_calls missing name at indexes: {:?}",
                            missing_ids
                        )));
                    }

                    // Add assistant message
                    let mut assistant_msg = ChatMessage::assistant("");
                    assistant_msg.content = if accumulated.is_empty() {
                        None
                    } else {
                        Some(MessageContent::Text(accumulated))
                    };
                    assistant_msg.tool_calls = Some(tool_calls.clone());
                    if !reasoning_accumulated.is_empty() {
                        assistant_msg.reasoning_content = Some(reasoning_accumulated);
                    }
                    messages.push(assistant_msg);

                    if let Some(pr) = self
                        .run_tool_calls(
                            &user_msg,
                            &tool_calls,
                            &mut messages,
                            &mut consecutive_failures,
                            &trace_id,
                            initial_len,
                        )
                        .await
                    {
                        self.clear_partial_turn();
                        return Ok(pr);
                    }

                    // Smart-trim old tool outputs to prevent unbounded growth
                    smart_trim_tool_loop(&mut messages, initial_len);
                }
            }
        }
    }

    /// Simple completion without tool calling or context.
    pub async fn completion(
        &self,
        prompt: &str,
        system_message: Option<&str>,
        stream: bool,
    ) -> Result<String, AishError> {
        self.cancellation_token.reset();
        let mut messages = Vec::new();
        if let Some(sys) = system_message {
            messages.push(ChatMessage::system(sys));
        }
        messages.push(ChatMessage::user(prompt));

        let response = self
            .chat_completion(
                &messages,
                None,
                stream,
                self.temperature,
                self.max_tokens,
                self.reasoning_effort,
            )
            .await?;

        match response {
            LlmResponse::Json(json) => {
                let (content, _reasoning, _tool_calls, usage) = StreamParser::parse_response(&json);
                if let Some(u) = usage {
                    self.record_usage(u);
                }
                Ok(content.unwrap_or_default())
            }
            LlmResponse::Stream(_) => {
                // Delegate to process_input for streaming handling
                let user_msg = ChatMessage::user(prompt);
                let result = self
                    .process_input(&user_msg, &[], system_message, true)
                    .await?;
                Ok(result.text)
            }
        }
    }

    /// Execute a single tool call, emitting start/end events.
    ///
    /// Follows the Python `execute_tool` pattern:
    /// - Normalizes tool results (wraps panics/errors gracefully).
    /// - Retries once on execution failure (matching Python's robustness).
    /// - Emits structured TOOL_EXECUTION_START / TOOL_EXECUTION_END events.
    async fn execute_tool(&self, tool_call: &ToolCall) -> ToolResult {
        let args: serde_json::Value =
            serde_json::from_str(&tool_call.arguments).unwrap_or(serde_json::Value::Null);

        if let Some(tool) = self.tools.get(&tool_call.name) {
            if let Some(mut result) = self.run_tool_preflight(&tool_call.name, tool.as_ref(), &args)
            {
                self.redact_tool_output(&mut result);
                return result;
            }

            // Wall-clock duration of the call, recorded in the audit event so
            // slow tools (MCP calls, network tools) are visible after the fact.
            let started = std::time::Instant::now();

            self.emit_event(LlmEvent {
                event_type: LlmEventType::ToolExecutionStart,
                data: serde_json::json!({
                    "tool_name": tool_call.name,
                    "tool_call_id": tool_call.id,
                    "tool_args": args
                }),
                timestamp: now_timestamp(),
                metadata: None,
            });

            // Execute once. ToolResult::error is always deterministic in the
            // current toolset (file-not-found, bad args, policy block, HTTP 4xx),
            // so a blind retry would just duplicate the call and the error.
            let mut result = tool
                .as_ref()
                .execute_async_in_session(args.clone(), self)
                .await;

            self.update_plan_state_after_tool(&tool_call.name, &args, &result);
            self.redact_tool_output(&mut result);

            // One preview shape for every tool: the supervisor's worker card
            // shows the first line of what a call returned, and a file read is
            // as worth showing as a shell command's output. Offloaded output
            // stays truncated at the tool's own preview, so a 100 MB read does
            // not become an event.
            let (output_preview, total_lines, preview_truncated) = {
                let s = &result.output;
                // Use the raw line count the bash tool stored in meta: the
                // tagged output here may already be truncated by offload.
                let total = result
                    .meta
                    .as_ref()
                    .and_then(|m| m.get("raw_line_count"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or_else(|| s.lines().count() as u64)
                    as usize;
                let limit = 512.min(s.len());
                // Find safe UTF-8 boundary
                let mut end = limit;
                while end > 0 && end < s.len() && !s.is_char_boundary(end) {
                    end -= 1;
                }
                // A card that shows this preview must know the preview itself
                // dropped content: a long one- or two-line result has no extra
                // line to count, so the line count alone cannot signal that
                // the tail is missing.
                (Some(s[..end].to_string()), total, end < s.len())
            };

            let mut event_data = serde_json::json!({
                "tool_name": tool_call.name,
                "tool_call_id": tool_call.id,
                "ok": result.ok,
                "tool_args": args,
                "duration_ms": started.elapsed().as_millis() as u64,
            });
            if let Some(preview) = output_preview.filter(|p| !p.is_empty()) {
                event_data["output_preview"] = serde_json::Value::String(preview);
            }
            if total_lines > 0 {
                event_data["output_total_lines"] =
                    serde_json::Value::Number(serde_json::Number::from(total_lines));
            }
            if preview_truncated {
                event_data["output_preview_truncated"] = serde_json::Value::Bool(true);
            }
            if tool_call.name == "bash" {
                // Pass full output for Ctrl+O expand panel display.
                // When output was offloaded, read full content from disk
                // (result.output only contains a 1 KB preview in that case).
                // Cap at 256 KB to avoid passing huge data through events.
                const MAX_FULL_OUTPUT: usize = 256 * 1024;
                // Offloaded output keeps the complete stdout and stderr on
                // disk. Read both (a stderr-only result would otherwise look
                // empty) and pass the paths so the Ctrl+O panel can point at
                // the full output when the event cap truncates this copy.
                let mut offload_paths = Vec::new();
                let mut offloaded = String::new();
                let mut read_failed = false;
                if let Some(offload) = result.meta.as_ref().and_then(|m| m.get("offload")) {
                    for key in ["stdout_path", "stderr_path"] {
                        let Some(path) = offload.get(key).and_then(|v| v.as_str()) else {
                            continue;
                        };
                        if path.is_empty() {
                            continue;
                        }
                        offload_paths.push(path.to_string());
                        match std::fs::read_to_string(path) {
                            Ok(text) => {
                                let safe = self.redact_sensitive_text(&text);
                                if !offloaded.is_empty()
                                    && !safe.is_empty()
                                    && !offloaded.ends_with('\n')
                                {
                                    offloaded.push('\n');
                                }
                                offloaded.push_str(&safe);
                            }
                            Err(_) => read_failed = true,
                        }
                    }
                }
                if !offload_paths.is_empty() {
                    event_data["output_offload_paths"] = serde_json::json!(offload_paths);
                }
                // A failed read must not silently drop the other stream: fall
                // back to the preview (which carries both) and say why the
                // full copy is missing.
                let mut full = if read_failed || offloaded.is_empty() {
                    result.output.clone()
                } else {
                    offloaded
                };
                if read_failed {
                    full.push_str("\n... (full offload output could not be read)");
                }
                let full = if full.len() > MAX_FULL_OUTPUT {
                    let mut end = MAX_FULL_OUTPUT;
                    while end > 0 && !full.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("{}...(truncated)", &full[..end])
                } else {
                    full
                };
                event_data["output_full"] = serde_json::Value::String(full);
            }

            self.emit_event(LlmEvent {
                event_type: LlmEventType::ToolExecutionEnd,
                data: event_data,
                timestamp: now_timestamp(),
                metadata: None,
            });

            // Audit: record the AI tool invocation.
            let audited_args = self.redact(&tool_call.arguments);
            let result_summary = {
                let full = self.redact(&result.output);
                const MAX_AUDIT_RESULT: usize = 1024;
                if full.len() > MAX_AUDIT_RESULT {
                    let mut end = MAX_AUDIT_RESULT;
                    while end > 0 && !full.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("{}...(truncated)", &full[..end])
                } else {
                    full
                }
            };
            // Structured result state for audit consumers: prefer the outcome
            // vocabulary a tool published in `meta["command_status"]`, otherwise
            // map the boolean `ok`.
            let outcome = result
                .meta
                .as_ref()
                .and_then(|meta| meta.get("command_status"))
                .and_then(|value| value.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if result.ok {
                        "ok".to_string()
                    } else {
                        "error".to_string()
                    }
                });
            self.emit_audit(
                AuditEvent::ai_tool(
                    chrono::Utc::now(),
                    self.audit_session_uuid.clone(),
                    None,
                    None,
                    tool_call.name.clone(),
                    audited_args,
                    result_summary,
                )
                .with_duration_ms(started.elapsed().as_millis() as u64)
                .with_outcome(outcome),
            );

            result
        } else {
            ToolResult::error(format!("Unknown tool: {}", tool_call.name))
        }
    }
    /// Post-process one tool result inside the tool-calling loop: log the
    /// Langfuse span, honor short-circuit (security block / cancel), track
    /// consecutive failures, and append the `tool_result` message.
    ///
    /// Returns `Some(ProcessResult)` when the caller must return immediately
    /// (short-circuit or failure threshold reached); `None` to keep looping.
    async fn process_tool_call_result(
        &self,
        tc: &ToolCall,
        result: ToolResult,
        messages: &mut Vec<ChatMessage>,
        consecutive_failures: &mut usize,
        trace_id: &Option<String>,
        initial_len: usize,
    ) -> Option<crate::types::ProcessResult> {
        let short_circuit = is_short_circuit_result(&result);
        let output = result.output.clone();

        // Log tool call span to Langfuse
        if let (Some(ref langfuse), Some(ref tid)) = (&self.langfuse, trace_id) {
            langfuse
                .span_tool_call(tid, &tc.name, &tc.arguments, &output, 0)
                .await;
        }
        if short_circuit {
            self.emit_event(LlmEvent {
                event_type: LlmEventType::GenerationEnd,
                data: serde_json::json!({}),
                timestamp: now_timestamp(),
                metadata: None,
            });
            self.emit_event(LlmEvent {
                event_type: LlmEventType::OpEnd,
                data: serde_json::json!({"reason": "short_circuit"}),
                timestamp: now_timestamp(),
                metadata: None,
            });
            // Record this call's tool_result before returning so the assistant
            // message never carries a dangling tool_call_id — providers reject
            // an assistant tool_call with no following tool_result. Remaining
            // calls in the batch are backfilled by `run_tool_calls`.
            messages.push(ChatMessage::tool_result(&tc.id, output.clone()));
            // Sub-agent cancel is shown by the shell as `shell.interrupted`
            // (same as Ctrl+C); do not return the tool string as AI body.
            // Sub-agent fatal, however, carries a user-facing failure summary
            // (error category + completed tool steps) that MUST be surfaced —
            // suppressing it leaves the terminal silent (#579). Only cancel /
            // user-cancel reasons suppress the body; `security_notice_callback`
            // being set must not blanket-suppress fatal summaries.
            let reason = result
                .meta
                .as_ref()
                .and_then(|m| m.get("reason"))
                .and_then(|v| v.as_str());
            let suppress_body = matches!(reason, Some("sub_agent_cancelled" | "user_cancelled"));
            let text = if suppress_body { String::new() } else { output };
            let new_messages = slice_from_initial_len(messages, initial_len).to_vec();
            return Some(crate::types::ProcessResult { text, new_messages });
        }

        // Track consecutive failures for early termination.
        // short_circuit results (security blocked) are excluded.
        if result.ok {
            *consecutive_failures = 0;
        } else {
            *consecutive_failures += 1;
        }
        if *consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
            tracing::warn!(
                consecutive_failures = *consecutive_failures,
                "Too many consecutive tool failures, stopping loop"
            );
            self.emit_event(LlmEvent {
                event_type: LlmEventType::Error,
                data: serde_json::json!({
                    "error": format!(
                        "Stopped: {} consecutive tool failures",
                        *consecutive_failures
                    ),
                    "consecutive_failures": *consecutive_failures,
                }),
                timestamp: now_timestamp(),
                metadata: None,
            });
            self.emit_event(LlmEvent {
                event_type: LlmEventType::OpEnd,
                data: serde_json::json!({"reason": "consecutive_failures"}),
                timestamp: now_timestamp(),
                metadata: None,
            });
            messages.push(ChatMessage::tool_result(&tc.id, output));
            let text = format!(
                "Stopped after {} consecutive tool execution failures. \
                 Please check your connection and retry.",
                *consecutive_failures
            );
            let new_messages = slice_from_initial_len(messages, initial_len).to_vec();
            return Some(crate::types::ProcessResult { text, new_messages });
        }

        messages.push(ChatMessage::tool_result(&tc.id, output));
        None
    }

    /// Invoke the durable turn checkpoint for the round that started at
    /// `round_start`. Called on every exit path of `run_tool_calls` where the
    /// assistant tool_calls message has fully paired results (actual results
    /// plus explicit skipped placeholders), so the final commit can reuse the
    /// checkpointed rows without missing or duplicating any round.
    fn notify_turn_checkpoint(&self, messages: &[ChatMessage], round_start: usize) {
        if let Some(cb) = &self.turn_checkpoint_callback {
            if let Some(round) = messages.get(round_start..) {
                if !round.is_empty() {
                    cb(round);
                }
            }
        }
    }

    /// Execute a batch of tool calls and post-process every result.
    ///
    /// When every call targets the `Agent` sub-agent tool and there is more
    /// than one, the calls run **concurrently** — each `Agent` spawns an
    /// isolated `SubSession` (independent tool registry, cancellation, and
    /// event handling), so there are no shared mutable side effects between
    /// them. All other batches execute **sequentially**, preserving the
    /// original "stop on first short-circuit" semantics.
    async fn run_tool_calls(
        &self,
        user_msg: &ChatMessage,
        tool_calls: &[ToolCall],
        messages: &mut Vec<ChatMessage>,
        consecutive_failures: &mut usize,
        trace_id: &Option<String>,
        initial_len: usize,
    ) -> Option<crate::types::ProcessResult> {
        let normalized = normalize_tool_call_batch(tool_calls);
        let tool_calls = normalized.calls;
        let conflicting_ids = normalized.conflicting_ids;
        // The caller just appended the assistant message for this batch, so
        // its completed round starts at the last assistant tool_calls message.
        let round_start = messages
            .iter()
            .rposition(|m| m.role == "assistant" && m.tool_calls.is_some())
            .unwrap_or(messages.len());

        // Keep the assistant history aligned with what is actually dispatched.
        // Providers require one result per call ID, and duplicate IDs must not
        // reach the tool loop more than once.
        if let Some(last) = messages.last_mut() {
            if last.role == "assistant" && last.tool_calls.is_some() {
                last.tool_calls = Some(tool_calls.clone());
            }
        }

        if normalized.duplicate_count > 0 || !conflicting_ids.is_empty() {
            let mut notices = Vec::new();
            if normalized.duplicate_count > 0 {
                notices.push(format!(
                    "duplicate tool call ID suppressed: {} identical replay(s)",
                    normalized.duplicate_count
                ));
            }
            if !conflicting_ids.is_empty() {
                notices.push(format!(
                    "conflicting duplicate tool call ID rejected: {} conflicting ID(s)",
                    conflicting_ids.len()
                ));
            }
            self.emit_event(LlmEvent {
                event_type: LlmEventType::Error,
                data: serde_json::json!({
                    "error_type": "duplicate_tool_call_id",
                    "error": notices.join("; "),
                }),
                timestamp: now_timestamp(),
                metadata: None,
            });
        }

        if self.cancellation_token.is_cancelled() {
            for rest in &tool_calls {
                messages.push(ChatMessage::tool_result(
                    &rest.id,
                    SKIPPED_CANCELLED_TOOL_RESULT,
                ));
            }
            self.notify_turn_checkpoint(messages, round_start);
            return None;
        }

        let parallel = tool_calls.len() > 1 && tool_calls.iter().all(|tc| tc.name == "Agent");

        if parallel {
            tracing::info!(
                count = tool_calls.len(),
                "executing sub-agent tool calls in parallel"
            );
            let conflicting = &conflicting_ids;
            let results: Vec<ToolResult> =
                futures::future::join_all(tool_calls.iter().map(|tc| async move {
                    if conflicting.contains(&tc.id) {
                        ToolResult::error(format!(
                        "conflicting duplicate tool call ID rejected: {}; no call was dispatched",
                        tc.id
                    ))
                    } else {
                        self.execute_tool(tc).await
                    }
                }))
                .await;
            for idx in 0..tool_calls.len() {
                if let Some(pr) = self
                    .process_tool_call_result(
                        &tool_calls[idx],
                        results[idx].clone(),
                        messages,
                        consecutive_failures,
                        trace_id,
                        initial_len,
                    )
                    .await
                {
                    // A short-circuit / failure threshold stops the loop
                    // here, but the assistant message already lists every
                    // tool_call. Append the remaining (already-computed)
                    // results so no tool_call_id is left without a
                    // tool_result — providers reject an assistant tool_call
                    // that has no matching tool_result.
                    for (rest_tc, rest_result) in
                        tool_calls[idx + 1..].iter().zip(&results[idx + 1..])
                    {
                        messages.push(ChatMessage::tool_result(
                            &rest_tc.id,
                            rest_result.output.clone(),
                        ));
                    }
                    self.notify_turn_checkpoint(messages, round_start);
                    return Some(crate::types::ProcessResult {
                        text: pr.text,
                        new_messages: slice_from_initial_len(messages, initial_len).to_vec(),
                    });
                }
                self.preserve_partial_tool_messages_with_skipped(
                    user_msg,
                    messages,
                    initial_len,
                    &tool_calls[idx + 1..],
                );
            }
        } else {
            for idx in 0..tool_calls.len() {
                let tool_call = &tool_calls[idx];
                if self.cancellation_token.is_cancelled() {
                    for rest in &tool_calls[idx..] {
                        messages.push(ChatMessage::tool_result(
                            &rest.id,
                            SKIPPED_CANCELLED_TOOL_RESULT,
                        ));
                    }
                    self.notify_turn_checkpoint(messages, round_start);
                    return None;
                }
                let result = if conflicting_ids.contains(&tool_call.id) {
                    ToolResult::error(format!(
                        "conflicting duplicate tool call ID rejected: {}; no call was dispatched",
                        tool_call.id
                    ))
                } else {
                    self.execute_tool(tool_call).await
                };
                if let Some(pr) = self
                    .process_tool_call_result(
                        tool_call,
                        result,
                        messages,
                        consecutive_failures,
                        trace_id,
                        initial_len,
                    )
                    .await
                {
                    // Backfill the remaining (never-executed) tool calls with
                    // a synthetic tool_result so the assistant message carries
                    // no dangling tool_call_id (provider API invariant).
                    for rest_tc in &tool_calls[idx + 1..] {
                        messages.push(ChatMessage::tool_result(
                            &rest_tc.id,
                            SKIPPED_BLOCKED_TOOL_RESULT,
                        ));
                    }
                    self.notify_turn_checkpoint(messages, round_start);
                    return Some(crate::types::ProcessResult {
                        text: pr.text,
                        new_messages: slice_from_initial_len(messages, initial_len).to_vec(),
                    });
                }
                self.preserve_partial_tool_messages_with_skipped(
                    user_msg,
                    messages,
                    initial_len,
                    &tool_calls[idx + 1..],
                );
            }
        }
        // Every call in the batch now has its real result. Persist this
        // completed round synchronously before the next provider await so a
        // SIGHUP/SIGKILL still leaves paired evidence on disk (issue #748).
        self.notify_turn_checkpoint(messages, round_start);
        None
    }

    /// Create an isolated subsession that shares the LLM client credentials
    /// and confirmation callback but has independent event handling, cancellation,
    /// and an empty tool registry.
    ///
    /// The caller is responsible for registering tools in the subsession.
    pub fn create_subsession(&self) -> Self {
        Self {
            stream_ctx: self.stream_ctx.clone(),
            api_dialect: self.api_dialect,
            tools: HashMap::with_capacity(16),
            cancellation_token: Arc::new(CancellationToken::new()),
            event_callback: self.event_callback.clone(),
            turn_checkpoint_callback: None,
            confirmation_callback: self.confirmation_callback.clone(),
            approval_memory: self.approval_memory.clone(),
            security_notice_callback: self.security_notice_callback.clone(),
            iteration_limit_callback: self.iteration_limit_callback.clone(),
            audit_sink: self.audit_sink.clone(),
            audit_redactor: self.audit_redactor.clone(),
            tool_output_scanner: self.tool_output_scanner.clone(),
            audit_session_uuid: self.audit_session_uuid.clone(),
            audit_user: self.audit_user.clone(),
            audit_host: self.audit_host.clone(),
            temperature: self.temperature,
            max_tokens: self.max_tokens,
            reasoning_effort: self.reasoning_effort,
            langfuse: self.langfuse.clone(),
            langfuse_session_id: std::sync::Mutex::new(
                self.langfuse_session_id.lock().unwrap().clone(),
            ),
            langfuse_turn_counter: std::sync::atomic::AtomicU32::new(0),
            max_context_tokens: self.max_context_tokens,
            context_budget_policy: self.context_budget_policy.clone(),
            rotation: None,
            last_partial_turn: parking_lot::Mutex::new(Vec::new()),
            turn_seq: std::sync::atomic::AtomicU32::new(0),
            plan_state: Arc::new(Mutex::new(PlanModeState::default())),
            token_stats: std::sync::Mutex::new(crate::usage::TokenStats::default()),
            last_prompt_estimate: std::sync::atomic::AtomicU64::new(0),
            last_turn_compaction: std::sync::Mutex::new(None),
            tool_execution_policy: self.tool_execution_policy,
            is_sub_agent: true,
            // A sub-session starts with an empty queue and no producer: a
            // turn's notices belong to that turn, and the caller installs its
            // own source when it has one.
            notice_queue: crate::notice::NoticeQueue::new(),
            step_notice_source: None,
            #[cfg(test)]
            test_chat_responses: None,
            #[cfg(test)]
            test_sent_messages: None,
        }
    }

    /// One content-delta event, in the shape every front end already parses.
    ///
    /// Crate-visible so the sub-agent tool loop streams with the same event
    /// vocabulary as the main chat path instead of inventing a second one.
    pub(crate) fn emit_content_delta(&self, delta: &str, accumulated: &str) {
        self.emit_event(LlmEvent {
            event_type: LlmEventType::ContentDelta,
            data: serde_json::json!({
                "delta": delta,
                "accumulated": accumulated
            }),
            timestamp: now_timestamp(),
            metadata: None,
        });
    }

    pub fn emit_context_compaction_start(&self, scope: &str, mode: &str) {
        self.emit_event(LlmEvent {
            event_type: LlmEventType::ContextCompactionStart,
            data: serde_json::json!({
                "scope": scope,
                "mode": mode,
            }),
            timestamp: now_timestamp(),
            metadata: None,
        });
    }

    pub fn emit_context_compaction_end(
        &self,
        scope: &str,
        mode: &str,
        before_tokens: usize,
        after_tokens: usize,
        changed: bool,
    ) {
        self.emit_event(LlmEvent {
            event_type: LlmEventType::ContextCompactionEnd,
            data: serde_json::json!({
                "scope": scope,
                "mode": mode,
                "changed": changed,
                "before_tokens": before_tokens,
                "after_tokens": after_tokens,
                "reclaimed_tokens": before_tokens.saturating_sub(after_tokens),
            }),
            timestamp: now_timestamp(),
            metadata: None,
        });
    }

    pub(crate) async fn prepare_messages_for_send(
        &self,
        mut messages: Vec<ChatMessage>,
    ) -> Vec<ChatMessage> {
        // No copy-level compaction here. The persistent context layer
        // (ContextManager via compact_context_before_send) is the single
        // compaction authority: rewriting an outgoing COPY per request
        // makes the wire bytes a moving function of token pressure, so the
        // replayed history diverges between turns and busts the provider
        // prefix cache. This path only enforces the hard budget with a
        // head-preserving trim (equivalent to a compaction boundary) and
        // repairs tool-call pairing.

        // Strip reasoning_content from replayed assistant messages before
        // they go on the wire — EXCEPT for DeepSeek: its thinking mode
        // requires replaying reasoning_content on tool-call follow-ups and
        // errors without it (api-docs.deepseek.com, thinking_mode guide).
        // Generic OpenAI-compat providers reject or ignore the field, so
        // the default stays stripped.
        let is_deepseek = {
            let model = self.stream_ctx.model.to_lowercase();
            model.starts_with("deepseek")
                || model.contains("deepseek")
                || self.stream_ctx.api_base.to_lowercase().contains("deepseek")
        };
        if !is_deepseek {
            for msg in &mut messages {
                if msg.role == "assistant" {
                    msg.reasoning_content = None;
                }
            }
        }
        let policy = &self.context_budget_policy;
        let mut prepared = sanitize_tool_pairs(trim_messages(
            messages,
            self.max_context_tokens,
            policy.micro_keep_recent_messages.max(5),
        ));
        for message in &mut prepared {
            self.redact_outbound_message(message);
        }
        prepared
    }

    async fn generate_compact_summary(
        &self,
        user_prompt: String,
        summary_max_tokens: usize,
    ) -> Result<String, AishError> {
        let messages = vec![
            ChatMessage::system(COMPACT_SUMMARY_SYSTEM_PROMPT),
            ChatMessage::user(user_prompt),
        ];
        let max_tokens = summary_max_tokens.min(u32::MAX as usize) as u32;
        let response = self
            .chat_completion(
                &messages,
                None,
                false,
                Some(0.1),
                Some(max_tokens),
                ReasoningEffort::Auto,
            )
            .await?;
        match response {
            LlmResponse::Json(json) => {
                let (content, _reasoning, _tool_calls, usage) = StreamParser::parse_response(&json);
                if let Some(u) = usage {
                    self.record_usage(u);
                }
                let summary = format_compact_summary(content.unwrap_or_default());
                if summary.trim().is_empty() {
                    return Err(AishError::Llm("compact summary is empty".to_string()));
                }
                Ok(summary)
            }
            LlmResponse::Stream(_) => Err(AishError::Llm(
                "compact summary unexpectedly returned a stream".to_string(),
            )),
        }
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
