use std::sync::{Arc, Mutex};

use aish_config::MemoryConfig;
use aish_context::ContextMessage;
use aish_context::{ContextBudgetPolicy, ContextManager};
use aish_core::{LlmEvent, MemoryType, PlanModeState, PlanPhase};
use aish_llm::{LlmCallbackResult, LlmSession, Tool};
/// Shared handle for the memory manager, accessible from both AiHandler and tools.
pub use aish_memory::SharedMemoryManager;
use aish_prompts::project_instructions::{ProjectInstructionsLimits, ProjectInstructionsState};
use aish_prompts::PromptManager;
use aish_session::SessionContextMessage;
use aish_skills::SharedSkillManager;

use crate::turn_checkpoint::{DurableTurnCheckpoint, SecretRedactor};

mod compaction;
mod context;
mod diagnose;
mod env;
mod memory;
mod turn;

#[cfg(test)]
#[path = "ai_handler_tests.rs"]
mod tests;

#[allow(unused_imports)]
pub(crate) use self::compaction::CompactionScope;
pub(crate) use self::diagnose::{
    effective_verify_exit_code, extract_json_object_from_text, format_failure_diagnose_error,
    parse_error_correction_response, print_failure_diagnose_report, should_offer_confirm_execute,
    summarize_verification_conclusion, verify_outcome_from_execution,
};
#[allow(unused_imports)]
pub(crate) use self::diagnose::{is_auto_executable_suggested_fix, parse_diagnose_report_response};
pub use self::diagnose::{
    DiagnoseConfidence, DiagnoseParseOutcome, ErrorCorrectionResult, FailureDiagnoseConclusion,
    FailureDiagnoseParseResult, FailureDiagnoseReport, VerifyOutcome, VerifyStepResult,
};
pub(crate) use self::env::{
    basic_env_info, os_info, output_language, set_output_language_override, uname_info, whoami,
};

#[cfg(test)]
use std::sync::LazyLock;

#[cfg(test)]
use aish_core::MemoryCategory;

#[cfg(test)]
use aish_llm::ChatMessage;

#[cfg(test)]
use self::env::temporal_context_at;
#[cfg(test)]
use self::memory::{categorize_fact, extract_keywords, extract_retainable_facts};
#[cfg(test)]
use self::turn::PartialTurnStop;

/// Prefix shared by every synthetic turn note.
///
/// [`AiHandler::commit_partial_messages`] appends one of these as an
/// `assistant` message when a turn stops without producing a final answer.
/// They are instructions for the next model call, not answers, so anything
/// that presents the user's last answer to a human must skip them.
pub const TURN_NOTE_PREFIX: &str = "[turn ";

/// Whether an assistant message is a synthetic turn note rather than an answer.
pub fn is_turn_note(content: &str) -> bool {
    content.trim_start().starts_with(TURN_NOTE_PREFIX)
}

/// Synthetic note appended after a cancelled turn's completed tool evidence.
pub const TURN_NOTE_CANCELLED: &str =
    "[turn interrupted by user cancellation; the tool results above are completed evidence — do not re-run completed side effects]";

/// Synthetic note appended after a provider-error turn's completed tool evidence.
pub const TURN_NOTE_PROVIDER_ERROR: &str =
    "[turn interrupted by a provider error before completion; the tool results above are partial evidence — do not re-run completed side effects]";

/// Synthetic note appended when a resumed session's last durable snapshot
/// ends on a completed tool round without a final answer: the shell process
/// terminated mid-turn (issue #748, e.g. SIGHUP/SIGKILL).
pub const TURN_NOTE_INTERRUPTED: &str =
    "[turn interrupted before completion because the shell process ended; the tool results above are completed evidence — do not re-run completed side effects; verify any unrecorded steps before retrying]";

/// Handles AI question interaction, including sending prompts to the LLM,
/// managing context, memory recall/retain, and skill injection.
pub struct AiHandler {
    llm_session: LlmSession,
    context_manager: ContextManager,
    memory_manager: SharedMemoryManager,
    /// Shared with the background hot-reloader and the skill tool.
    skill_manager: SharedSkillManager,
    memory_config: MemoryConfig,
    prompt_manager: PromptManager,
    token_store: crate::token_store::TokenUsageStore,
    auto_search: bool,
    /// Optional secret redactor applied to tool outputs before they enter
    /// the persistent context (memory + session snapshot).
    secret_redactor: Option<SecretRedactor>,
    /// Tool-message count committed by the most recent `commit_partial_turn`
    /// (0 when the last turn succeeded or failed before any tool ran).
    last_partial_turn_steps: usize,
    /// Whether the most recent partial turn was stopped at the iteration
    /// limit (as opposed to a provider failure); selects the user hint.
    /// Project-level instruction loading state: last discovery cwd plus the
    /// discovered files. Reconciled at the start of every AI turn; unchanged
    /// cwd short-circuits with zero filesystem IO.
    project_instructions: ProjectInstructionsState,
    /// Last filesystem probe signature (path/mtime/size of every candidate
    /// file). Compared each AI turn so files created, edited, or deleted
    /// under the SAME cwd trigger re-discovery without a cwd round-trip.
    project_instructions_probe: String,
    project_instructions_limits: ProjectInstructionsLimits,
    project_instructions_redactor: Option<Arc<dyn Fn(&str) -> String + Send + Sync>>,
    last_partial_turn_limit: bool,
    /// Whether the most recent partial turn was stopped by user
    /// cancellation; selects the matching user hint.
    last_partial_turn_cancelled: bool,
    /// The supervisor's durable memory, injected into a worker's system prompt
    /// as standing rules (preferences and environment facts only). `None`
    /// leaves the prompt exactly as it was before this existed.
    supervisor_memory: Option<aish_supervisor::memory::SharedSupervisorMemory>,
    /// Optional shared-agent mirror; `None` when the shell is not opted in.
    agent_bridge: Option<Arc<crate::agent_bridge::AgentBridge>>,
    /// Durable completed-tool-round checkpoints for the active turn (#748).
    turn_checkpoint: Option<Arc<DurableTurnCheckpoint>>,
}

impl AiHandler {
    pub fn new(
        llm_session: LlmSession,
        memory_manager: SharedMemoryManager,
        skill_manager: SharedSkillManager,
        memory_config: MemoryConfig,
        max_llm_messages: usize,
        max_shell_messages: usize,
        token_budget: Option<usize>,
        context_budget_policy: ContextBudgetPolicy,
        auto_search: bool,
    ) -> Self {
        let mut context_manager = ContextManager::with_limits(
            max_llm_messages,
            max_shell_messages,
            10, // max_knowledge_messages
        );
        context_manager.set_token_budget(token_budget);
        context_manager.set_budget_policy(context_budget_policy);
        Self {
            llm_session,
            context_manager,
            memory_manager,
            skill_manager,
            memory_config,
            prompt_manager: PromptManager::default_dir(),
            token_store: crate::token_store::TokenUsageStore::open(
                crate::token_store::TokenUsageStore::default_path(),
            ),
            auto_search,
            secret_redactor: None,
            project_instructions: ProjectInstructionsState::default(),
            project_instructions_probe: String::new(),
            project_instructions_limits: ProjectInstructionsLimits::default(),
            project_instructions_redactor: None,
            last_partial_turn_steps: 0,
            last_partial_turn_limit: false,
            last_partial_turn_cancelled: false,
            supervisor_memory: None,
            agent_bridge: None,
            turn_checkpoint: None,
        }
    }

    pub fn set_agent_bridge(&mut self, bridge: Arc<crate::agent_bridge::AgentBridge>) {
        self.agent_bridge = Some(bridge);
    }

    /// Install the supervisor's durable memory for worker turns.
    ///
    /// Only the stable half reaches a worker (see
    /// [`aish_supervisor::memory::MemoryKind::is_work_rule`]); the block is
    /// built when the prompt is assembled, so a store updated between turns is
    /// reflected without a restart.
    pub fn set_supervisor_memory(
        &mut self,
        memory: Option<aish_supervisor::memory::SharedSupervisorMemory>,
    ) {
        self.supervisor_memory = memory;
    }

    /// The memory block a worker's system prompt carries, or `""`.
    fn supervisor_memory_block(&self) -> String {
        let Some(memory) = &self.supervisor_memory else {
            return String::new();
        };
        memory
            .lock()
            .worker_block(aish_supervisor::memory::WORKER_BLOCK_BYTES)
    }

    /// Configure project instruction loading from config.
    pub fn set_project_instructions_config(&mut self, limits: ProjectInstructionsLimits) {
        self.project_instructions_limits = limits;
    }

    /// Set a redactor applied to project instruction content before it
    /// enters the AI context.
    pub fn set_project_instructions_redactor(
        &mut self,
        redactor: Arc<dyn Fn(&str) -> String + Send + Sync>,
    ) {
        self.project_instructions_redactor = Some(redactor);
    }

    /// Read-only access to the current project instruction state for
    /// `/status` display.
    pub fn project_instructions_state(&self) -> &ProjectInstructionsState {
        &self.project_instructions
    }

    /// Session-level on/off switch for project instruction loading
    /// (issue #562, for troubleshooting). Independent of the config file:
    /// disabling here clears the discovered state AND removes every
    /// project-instruction block from the persistent context, so no stale
    /// rules stay active. Re-enabling re-discovers on the next turn.
    /// Returns the new enabled state.
    pub fn set_project_instructions_session_enabled(&mut self, enabled: bool) -> bool {
        self.project_instructions_limits.enabled = enabled;
        if !enabled {
            self.project_instructions = ProjectInstructionsState::default();
            self.project_instructions_probe.clear();
            self.context_manager
                .clear_system_blocks("<project-instructions>");
        }
        enabled
    }

    /// Whether project instruction loading is currently enabled (config
    /// AND session switch).
    pub fn project_instructions_enabled(&self) -> bool {
        self.project_instructions_limits.enabled
    }

    /// Set the secret redactor used before persisting tool outputs.
    pub fn set_secret_redactor(&mut self, redactor: SecretRedactor) {
        self.secret_redactor = Some(redactor);
    }

    /// Install durable tool-round checkpoints for this handler's LLM session
    /// (issue #748).
    pub fn set_turn_checkpoint(&mut self, checkpoint: Arc<DurableTurnCheckpoint>) {
        let for_callback = Arc::clone(&checkpoint);
        self.llm_session
            .set_turn_checkpoint_callback(Arc::new(move |round| {
                for_callback.checkpoint_round(round)
            }));
        self.turn_checkpoint = Some(checkpoint);
    }

    /// Set the event callback for real-time LLM streaming display.
    pub fn set_event_callback(
        &mut self,
        cb: Arc<dyn Fn(LlmEvent) -> Option<LlmCallbackResult> + Send + Sync>,
    ) {
        self.llm_session.set_event_callback(cb);
    }

    /// Trigger cancellation of the current LLM operation.
    pub fn cancel(&self) {
        self.llm_session.cancellation_token().cancel();
    }

    /// Get a reference to the LLM session's cancellation token.
    pub fn cancellation_token(&self) -> &aish_llm::CancellationToken {
        self.llm_session.cancellation_token()
    }

    /// Get a shared reference to the cancellation token for use in tools.
    pub fn cancellation_token_arc(&self) -> std::sync::Arc<aish_llm::CancellationToken> {
        self.llm_session.cancellation_token_arc()
    }

    /// Add a shell command result to the LLM context so the AI can reference
    /// previous command output in follow-up questions.
    pub fn add_shell_context(&mut self, entry: &str) {
        self.context_manager
            .add_message("user", entry, MemoryType::Shell);
        self.context_manager.trim();
    }

    pub fn context_messages_snapshot(&self) -> Vec<ContextMessage> {
        self.context_manager.messages_snapshot()
    }

    /// Mutable access to the persistent context manager (transcript
    /// recorder installation, issue #530).
    pub fn context_manager_mut(&mut self) -> &mut ContextManager {
        &mut self.context_manager
    }

    /// Failed transcript append count from the installed recorder, if it
    /// exposes one (`None` when no recorder is installed).
    pub fn transcript_failed_appends(&self) -> Option<usize> {
        self.context_manager.transcript_failed_appends()
    }

    /// Forward a legacy snapshot to the transcript recorder for one-time
    /// seeding (issue #530). A no-op when no recorder is installed.
    pub fn seed_transcript_from_snapshot(&self, snapshot: &[ContextMessage]) {
        self.context_manager.seed_transcript_from_snapshot(snapshot);
    }

    pub fn restore_context_messages(&mut self, messages: Vec<ContextMessage>) {
        self.context_manager.replace_messages(messages);
        self.context_manager.trim();
    }

    /// Recover a durable snapshot that ended on a completed tool round
    /// because the previous shell process terminated mid-turn (issue #748).
    /// Appends an explicit interruption note so the next model call knows the
    /// evidence is real but the turn did not finish.
    pub fn recover_interrupted_turn(&mut self) {
        let needs_note = self
            .context_manager
            .messages_snapshot()
            .last()
            .is_some_and(|message| {
                message.role == "tool"
                    || (message.role == "assistant"
                        && message
                            .tool_calls
                            .as_ref()
                            .is_some_and(|calls| !calls.is_empty()))
            });
        if !needs_note {
            return;
        }
        self.context_manager
            .add_message("assistant", TURN_NOTE_INTERRUPTED, MemoryType::Llm);
        self.context_manager.trim();
    }

    pub fn export_session_context_snapshot(&self) -> Vec<SessionContextMessage> {
        self.context_manager
            .messages_snapshot()
            .into_iter()
            .map(|message| SessionContextMessage {
                role: message.role,
                content: message.content,
                memory_type: message.memory_type,
                name: message.name,
                tool_call_id: message.tool_call_id,
                tool_calls: message.tool_calls,
                reasoning_content: message.reasoning_content,
            })
            .collect()
    }

    pub fn restore_session_context_snapshot(&mut self, messages: Vec<SessionContextMessage>) {
        let restored = messages
            .into_iter()
            .map(|message| ContextMessage {
                role: message.role,
                content: message.content,
                memory_type: message.memory_type,
                name: message.name,
                tool_call_id: message.tool_call_id,
                tool_calls: message.tool_calls,
                reasoning_content: message.reasoning_content,
            })
            .collect();
        self.restore_context_messages(restored);
    }

    /// Get the current plan phase from the LLM session.
    pub fn plan_phase(&self) -> PlanPhase {
        self.llm_session.plan_state().lock().unwrap().phase.clone()
    }

    /// Current tool write policy (used by the prompt badge and tests).
    pub fn write_policy(&self) -> aish_llm::WritePolicy {
        self.llm_session.tool_execution_policy().write_policy
    }

    /// Set a session-level tool write policy.
    pub fn set_write_policy(&mut self, policy: aish_llm::WritePolicy) {
        let mut tool_policy = self.llm_session.tool_execution_policy();
        tool_policy.write_policy = policy;
        self.llm_session.set_tool_execution_policy(tool_policy);
    }

    /// Append the current write-mode reminder as a deduped system context
    /// block. Bash/python_exec are constrained by this prompt rather than by
    /// command-text classification. When `/readonly` is exited, an INACTIVE
    /// block supersedes the still-present ACTIVE block in append-only history.
    fn sync_write_mode_notice(&mut self) {
        if self.write_policy() == aish_llm::WritePolicy::ReadOnly {
            self.context_manager
                .append_dedupe_system("**Mode Update:**", aish_llm::READ_ONLY_MODE_REMINDER);
            return;
        }
        let had_active = self.context_manager.messages_snapshot().iter().any(|m| {
            m.role == "system"
                && m.content.contains("**Mode Update:**")
                && m.content.contains("Read-only mode is ACTIVE")
        });
        if had_active {
            self.context_manager
                .append_dedupe_system("**Mode Update:**", aish_llm::WRITABLE_MODE_REMINDER);
        }
    }

    /// Transition to plan mode: set phase to Planning and initialize plan state.
    pub fn enter_plan_mode(&mut self, session_uuid: &str) {
        use aish_core::plan;
        let mut new_state = plan::create_new_plan_state(session_uuid);
        new_state.artifact_path = new_state
            .plan_id
            .as_ref()
            .map(|plan_id| format!(".aish/plans/plan-{plan_id}.md"));
        let plan_state = self.llm_session.plan_state();
        let mut state = plan_state.lock().unwrap();
        *state = new_state;
    }

    /// Transition out of plan mode: set phase back to Normal.
    pub fn exit_plan_mode(&mut self) {
        let plan_state = self.llm_session.plan_state();
        let mut state = plan_state.lock().unwrap();
        state.phase = PlanPhase::Normal;
    }

    /// Toggle between plan mode and normal mode.
    /// Returns the new phase after toggling.
    pub fn toggle_plan_mode(&mut self, session_uuid: &str) -> PlanPhase {
        let current = self.plan_phase();
        match current {
            PlanPhase::Planning => {
                self.exit_plan_mode();
                PlanPhase::Normal
            }
            PlanPhase::Normal => {
                self.enter_plan_mode(session_uuid);
                PlanPhase::Planning
            }
        }
    }

    /// Get a snapshot of the current plan state.
    pub fn plan_state(&self) -> PlanModeState {
        self.llm_session.plan_state().lock().unwrap().clone()
    }

    /// Get a handle to the underlying plan state mutex for direct mutation.
    pub fn plan_state_ptr(&self) -> Arc<Mutex<PlanModeState>> {
        self.llm_session.plan_state()
    }

    /// Update the model in the underlying LLM session.
    pub fn update_model(&mut self, model: &str, api_base: Option<&str>, api_key: Option<&str>) {
        self.llm_session.update_model(model, api_base, api_key);
    }

    /// Update the explicit protocol selection on the live session.
    pub fn update_api(&mut self, api: aish_core::ApiProtocol) {
        self.llm_session.update_api(api);
    }

    /// Update the output-token budget of the underlying LLM session.
    ///
    /// `None` means "no cap": the request omits the field and the provider
    /// applies the model's own output limit. Applied to the next request;
    /// already running tool iterations keep the budget they started with.
    pub fn set_max_tokens(&mut self, max_tokens: Option<u32>) {
        self.llm_session.set_max_tokens(max_tokens);
    }

    /// Update the reasoning-effort level of the underlying LLM session.
    ///
    /// `Auto` sends no provider-specific field, preserving the model's own
    /// default. Applied to the next request.
    pub fn set_reasoning_effort(&mut self, effort: aish_config::ReasoningEffort) {
        self.llm_session.set_reasoning_effort(effort);
    }

    /// Reasoning-effort level the live session will use for its next request.
    /// This can differ from `config.reasoning_effort` after
    /// `/effort --session`.
    pub fn reasoning_effort(&self) -> aish_config::ReasoningEffort {
        self.llm_session.reasoning_effort()
    }

    /// Model name currently used by the live session.
    pub fn model_name(&self) -> &str {
        self.llm_session.model_name()
    }

    /// Update the session UUID recorded in audit events after a session
    /// switch (/resume, /sessions, /fork).
    pub fn set_audit_session_uuid(&mut self, session_uuid: String) {
        self.llm_session.set_audit_session_uuid(session_uuid);
    }

    /// Rebind the OpenCode Go routing id after a session switch so requests
    /// follow the newly active shell session.
    pub fn set_opencode_session_id(&mut self, session_id: String) {
        self.llm_session.set_opencode_session_id(session_id);
    }

    /// Run one detached sub-agent turn for the supervisor.
    ///
    /// The supervisor's workers are not part of the interactive turn, so they
    /// need their own entry point: this clones a sub-session (own context, own
    /// cancellation token) and runs the tool loop on it, returning the text.
    /// A snapshot of the main session's tool set, for detached workers.
    ///
    /// `create_subsession` starts with an empty tool registry, so a worker that
    /// only cloned one would have no abilities at all. The tools are `Arc`s, so
    /// handing them to another thread costs nothing and shares the same
    /// implementations the interactive session uses.
    pub fn worker_tools(&self) -> Vec<Arc<dyn Tool>> {
        let names: Vec<String> = self
            .llm_session
            .tool_specs()
            .into_iter()
            .map(|spec| spec.function.name)
            .collect();
        self.llm_session
            .shared_tools_by_names(names.iter().map(String::as_str))
    }

    /// The main session's tools, for a caller that builds its own sub-session.
    pub fn worker_tools_for_ui(&self) -> Vec<Arc<dyn Tool>> {
        self.worker_tools()
    }

    /// The tools a check may use: the ones that only look.
    ///
    /// A check exists to find out whether the work happened; if it could edit,
    /// run commands or write files it would repair the gap instead, and a
    /// repaired gap is not evidence that the worker did anything. Membership is
    /// by tool name because that is the only thing a registry exposes, and the
    /// list is deliberately short: `read_file`, `glob` and `grep` cover
    /// "look at the directory and say what is there".
    pub fn read_only_tools(&self) -> Vec<Arc<dyn Tool>> {
        const ALLOWED: [&str; 3] = ["read_file", "glob", "grep"];
        self.llm_session
            .shared_tools_by_names(ALLOWED.iter().copied())
    }

    /// A sub-session seeded with [`Self::worker_tools`].
    /// A tool-free session for planning board conversations.
    pub fn supervisor_session(&self) -> aish_llm::LlmSession {
        let mut session = self.llm_session.create_subsession();
        for tool in session.tool_specs() {
            session.unregister_tool(&tool.function.name);
        }
        session
    }
    pub fn worker_session(&self) -> aish_llm::LlmSession {
        let mut sub = self.llm_session.create_subsession();
        for tool in self.worker_tools() {
            let registered = tool.for_sub_session(&sub).unwrap_or(tool);
            sub.register_shared_tool(registered);
        }
        sub
    }

    pub async fn run_worker_turn(
        &self,
        prompt: &str,
        max_turns: u32,
        work_dir: Option<&std::path::Path>,
    ) -> Result<String, String> {
        use aish_llm::{PromptContext, ToolLoopConfig};

        // A sub-session has its own context and cancellation token, which is
        // what lets several workers run without sharing conversation state.
        let mut sub = self.llm_session.create_subsession();
        // `create_subsession` yields an *empty* tool registry. Without this the
        // model is offered no tools, and a headless run answers "I can't
        // execute bash in this environment" — which is true, and useless.
        for tool in self.worker_tools() {
            let registered = tool.for_sub_session(&sub).unwrap_or(tool);
            sub.register_shared_tool(registered);
        }
        let mut system_message =
            aish_supervisor::card::worker_system_message(&self.supervisor_memory_block());
        if sub.tool_execution_policy().write_policy == aish_llm::WritePolicy::ReadOnly {
            system_message.push_str("\n\n");
            system_message.push_str(aish_llm::READ_ONLY_MODE_REMINDER);
        }
        let config = ToolLoopConfig {
            max_turns,
            // An empty *present* system message, not `None`: the prompt
            // assembly only emits the system turn when `system_message` is
            // `Some`, and that turn is what carries the tool appendix. With
            // `None` the tools are still offered to the model but nothing tells
            // it how to call them, and it invents an envelope of its own
            // (`<｜｜​DSML｜｜…>`) that never executes. The worker contract —
            // one dispatched ticket, no follow-up questions, the final reply is
            // the bounded result card — is the base, with the board's standing
            // rules appended when any exist.
            system_message: Some(system_message),
            prompt_context: PromptContext::MainChat,
            // `aish --exec` may be watched (the supervisor's panel reads its
            // blocks and lines), so its turn streams like every other worker.
            stream: true,
            ..ToolLoopConfig::default()
        };
        // The directory is stated in the prompt rather than set on the session:
        // a session has no notion of a working directory (the shell tool does),
        // so the agent must be told where it is expected to work.
        let message = aish_supervisor_exec::worker_user_message(prompt, work_dir);
        let outcome = aish_llm::run_tool_loop_until_done(&sub, &message, &[], &config).await;
        // An exhausted turn budget is not an answer. `run_worker_turn` is the
        // standalone `aish --exec` path and the in-process worker's turn, and
        // both used to return the loop's text whatever its status — so a run
        // that stopped mid-task at the budget printed a progress line as its
        // result and exited 0. The caller cannot tell the difference from
        // success, which is the reported defect: a half-done run reported as
        // completed work.
        if outcome.status == aish_llm::LoopStatus::Incomplete {
            return Err(aish_llm::incomplete_summary(max_turns, &outcome.text));
        }
        match outcome.text {
            text if text.is_empty() => Err(format!("worker ended with {:?}", outcome.status)),
            text => Ok(text),
        }
    }

    /// Borrow the wrapped LLM session.
    ///
    /// Test-only: lets audit-propagation tests drive real tool executions
    /// without exposing the field to production code.
    #[cfg(test)]
    pub fn llm_session_for_test(&self) -> &aish_llm::LlmSession {
        &self.llm_session
    }

    pub fn apply_rotation_state(&mut self, state: Option<aish_llm::RotationState>) {
        match state {
            Some(s) => self.llm_session.set_rotation(s),
            None => self.llm_session.clear_rotation(),
        }
    }

    /// Manually switch the active rotation account by name (`/accounts use`).
    pub fn use_rotation_account(&self, name: &str) -> bool {
        self.llm_session.use_rotation_account(name)
    }

    /// Name of the account currently in use, for restoring across rebuilds.
    pub fn current_rotation_account(&self) -> Option<String> {
        self.llm_session.current_rotation_account()
    }

    pub fn register_tool(&mut self, tool: Box<dyn Tool>) {
        self.llm_session.register_tool(tool);
    }

    /// Remove a registered tool and hand it back, or `None` when no tool owns
    /// `name`. Used to drop an MCP gateway tool whose server was disabled or
    /// deleted so the model stops seeing it.
    pub fn unregister_tool(&mut self, name: &str) -> Option<Arc<dyn Tool>> {
        self.llm_session.unregister_tool(name)
    }

    /// Whether a tool named `name` is currently registered.
    ///
    /// Checked while rebuilding the MCP gateway tools so a gateway tool never
    /// shadows a builtin that already owns its name.
    pub fn has_tool(&self, name: &str) -> bool {
        !self
            .llm_session
            .shared_tools_by_names(std::iter::once(name))
            .is_empty()
    }

    /// Return a snapshot of token usage statistics for the last 7 days.
    pub fn token_stats(&self) -> aish_llm::TokenStats {
        self.token_store.stats()
    }

    /// Return cumulative token usage for the current session (not persisted store).
    pub fn session_token_stats(&self) -> aish_llm::TokenStats {
        self.llm_session.token_stats()
    }

    /// Merge cumulative usage from an auxiliary (SSH followup / remote query)
    /// or sub-agent session into the main session so the footer shows real
    /// consumption. Totals only — `last_prompt_tokens` is not merged.
    pub fn merge_session_token_stats(&self, other: &aish_llm::TokenStats) {
        self.llm_session.merge_token_stats(other);
    }

    /// Full context window (e.g. 256k) — the oh-my-pi style display base for
    /// the footer context-usage rate. Compaction thresholds still use the
    /// effective window (full window minus reserved output).
    pub fn context_window_tokens(&self) -> usize {
        self.context_manager.budget_policy().context_window_tokens
    }

    /// Return locally estimated prompt tokens from the last API call.
    pub fn last_prompt_estimate(&self) -> u64 {
        self.llm_session.last_prompt_estimate()
    }

    /// Return the compaction mode applied during the current turn, if any.
    pub fn last_turn_compaction(&self) -> Option<&'static str> {
        self.llm_session.last_turn_compaction()
    }

    /// Return current context budget state (estimated tokens, pressure, %).
    pub fn context_budget_state(&self) -> aish_context::ContextBudgetState {
        self.context_manager.budget_state()
    }

    /// Persist token usage delta from the current session to disk.
    pub fn persist_token_usage(&mut self) {
        let stats = self.llm_session.token_stats();
        self.token_store.record_session_delta(
            stats.total_input,
            stats.total_output,
            stats.request_count,
        );
    }
}
