use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use aish_config::ConfigModel;
use aish_core::{AuditEventType, AuditSink, LlmEvent, LlmEventType, MemoryScope};
use aish_i18n::{t, t_with_args};
use aish_llm::{
    context_budget_policy_from_config,
    langfuse::{LangfuseClient, LangfuseConfig},
    CancellationToken, ChatMessage, LlmCallbackResult, LlmSession, StreamContext, ToolCall,
};
use aish_memory::MemoryManager;
use aish_security::{load_policy, SecurityManager};
use aish_session::{SessionContextMessage, SessionRecord, SessionStateSnapshot, SessionStore};
use aish_skills::hotreload::SkillHotReloader;
use aish_skills::{SharedSkillManager, SkillManager};
use aish_supervisor::daemon::DaemonClient as IpcClient;
use aish_tools::ToolRegistry;
use aish_tui::app::Submission;
use std::path::{Path, PathBuf};

use crate::ai_handler::{AiHandler, SharedMemoryManager};
use crate::animation::{SharedAnimation, SubAgentThinkingAnimation};
use crate::environment;
use crate::esc_watcher::CrosstermEscWatcher;
use crate::input;
use crate::prompt;
use crate::readline::ShellReadline;
use crate::renderer::ShellRenderer;
use crate::resume_selector::{select_resume_session, ResumeSessionItem};
use crate::security_panel::{build_security_panel, security_panel_rows, security_panel_title};
use crate::theme;

/// The console's lifecycle for one durable session.
///
/// A pure mapping, kept apart from the panel's row builder so the one decision
/// that matters — a `ready` report is a *review*, not an approval wait — is
/// testable without a snapshot, a socket or a terminal.
///
/// `Waiting` alone cannot say what the person has to do: a session parked on a
/// question is answered, and one holding a `ready` report is accepted. The hub
/// names which (`SessionWait`), and that is what selects the row's label and the
/// action its key offers.
fn session_row_state(
    lifecycle: aish_supervisor::hub::SessionLifecycle,
    wait: Option<aish_supervisor::SessionWait>,
) -> aish_tui::SessionState {
    use aish_supervisor::hub::SessionLifecycle as Lifecycle;
    match lifecycle {
        Lifecycle::Running => aish_tui::SessionState::Running,
        Lifecycle::Waiting => match wait {
            Some(aish_supervisor::SessionWait::Review) => aish_tui::SessionState::Review,
            Some(aish_supervisor::SessionWait::Answer) => aish_tui::SessionState::Answer,
            // No wait recorded (an older daemon): the generic approval word is
            // the conservative label, because it does not promise that typing a
            // line resumes the session.
            None => aish_tui::SessionState::Waiting,
        },
        Lifecycle::Conversing => aish_tui::SessionState::Listening,
        Lifecycle::Idle => aish_tui::SessionState::Idle,
        Lifecycle::Done => aish_tui::SessionState::Done,
        Lifecycle::Failed => aish_tui::SessionState::Failed,
    }
}

use crate::types::ShellState;

// The detached worker executor moved to `aish-supervisor-exec` so the
// resident daemon and the in-process supervisor share one implementation.
pub use aish_supervisor_exec::{
    first_line_of, looks_like_unescaped_tool_call, needs_own_pty, record_output, sanitize_ticket,
    truncate_for_report, DetachedExecutor, WorkerOutput,
};

mod accounts;
mod ai_callback_session;
mod ai_callbacks;
mod audit;
mod audit_render;
mod bootstrap;
mod delivery;
mod fullscreen;
mod fullscreen_detail;
mod fullscreen_hooks;
mod history_compact;
mod input_gate;
mod mcp_commands;
mod mcp_menu;
mod model_settings;
mod output_render;
mod plan_exec;
mod repl;
mod schedule;
mod sessions;
mod settings_helpers;
mod signals;
mod skills;
mod special_commands;
mod store_guard;
mod supervisor_store;

use self::accounts::*;
use self::audit_render::*;
use self::delivery::*;
use self::fullscreen_detail::*;
use self::fullscreen_hooks::*;
use self::history_compact::*;
use self::input_gate::*;
use self::mcp_menu::*;
use self::output_render::*;
use self::schedule::*;
use self::settings_helpers::*;
use self::signals::*;
use self::store_guard::*;

#[allow(unused_imports)]
pub(crate) use self::audit_render::{
    build_redacted_export_sections, export_redaction_banner, parse_export_args, ExportOptions,
    RedactedExportContent,
};
pub use self::delivery::{
    deliverable_on_exhaustion, delivered_line, delivered_summary_line, review_lines,
    DELIVERED_LINE_MAX_BYTES,
};
#[allow(unused_imports)]
pub(crate) use self::input_gate::{interpret_confirm_byte, ConfirmResponse};
pub use self::output_render::{collapse_output, reload_policy_slot};
pub(crate) use self::store_guard::{StoreGuard, StoreNotice, StoreWriteFault};
pub(crate) use crate::supervisor_client::SessionLabels;

#[cfg(test)]
mod session_row_state_tests {
    use super::session_row_state;
    use aish_supervisor::hub::SessionLifecycle;
    use aish_supervisor::SessionWait;

    /// The one label a finished card must never get is the approval one: a
    /// `ready` report asks to be accepted, not granted.
    #[test]
    fn a_review_wait_is_not_an_approval_wait() {
        assert_eq!(
            session_row_state(SessionLifecycle::Waiting, Some(SessionWait::Review)),
            aish_tui::SessionState::Review
        );
        assert_eq!(
            session_row_state(SessionLifecycle::Waiting, Some(SessionWait::Answer)),
            aish_tui::SessionState::Answer
        );
        // An older daemon sends no `wait`; the generic word is the safe one
        // because it does not promise that typing resumes the session.
        assert_eq!(
            session_row_state(SessionLifecycle::Waiting, None),
            aish_tui::SessionState::Waiting
        );
    }

    #[test]
    fn the_other_lifecycles_map_one_to_one() {
        for (lifecycle, expected) in [
            (SessionLifecycle::Running, aish_tui::SessionState::Running),
            (SessionLifecycle::Idle, aish_tui::SessionState::Idle),
            (SessionLifecycle::Done, aish_tui::SessionState::Done),
            (SessionLifecycle::Failed, aish_tui::SessionState::Failed),
        ] {
            assert_eq!(session_row_state(lifecycle, None), expected);
            // A stray wait on a non-waiting lifecycle cannot change the state:
            // the wire defaults it, and a daemon bug must not relabel a running
            // worker as parked.
            assert_eq!(
                session_row_state(lifecycle, Some(SessionWait::Review)),
                expected
            );
        }
    }
}

/// Shell lifecycle phases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellPhase {
    /// Shell is initializing (loading config, skills, etc.)
    Booting,
    /// Shell is ready and waiting for user input
    Editing,
    /// A command has been submitted and is executing
    Running,
    /// Shell is shutting down
    Exiting,
}

impl std::fmt::Display for ShellPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShellPhase::Booting => write!(f, "booting"),
            ShellPhase::Editing => write!(f, "editing"),
            ShellPhase::Running => write!(f, "running"),
            ShellPhase::Exiting => write!(f, "exiting"),
        }
    }
}

/// State of user interruption handling.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InterruptionState {
    /// Normal operation
    #[default]
    Normal,
    /// User is providing input
    Inputting,
    /// A clear/exit is pending (Ctrl+C was pressed once)
    ClearPending,
    /// Exit has been confirmed (Ctrl+C pressed twice)
    ExitPending,
}

/// Result of automatic natural-language routing for a command-intent line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AutoNlRoute {
    /// Keep the pre-existing path (Y/n confirmation when NL-looking).
    Legacy,
    /// Send the line directly to AI.
    Ai,
    /// Input is shell-shaped or resolves to a shell command; skip confirmation.
    Shell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadOnlyCommandAction {
    Enable,
    Disable,
    Help,
    Invalid,
}

/// Parse `/readonly [exit|quit|off|--help]`. Bare `/readonly` enters read-only
/// mode; explicit exit/quit/off leaves it.
fn parse_readonly_command(parts: &[&str]) -> ReadOnlyCommandAction {
    match parts.get(1).map(|arg| arg.to_ascii_lowercase()) {
        None => ReadOnlyCommandAction::Enable,
        Some(arg) if matches!(arg.as_str(), "exit" | "quit" | "off") => {
            ReadOnlyCommandAction::Disable
        }
        Some(arg) if matches!(arg.as_str(), "--help" | "-h") => ReadOnlyCommandAction::Help,
        Some(_) => ReadOnlyCommandAction::Invalid,
    }
}

/// Main shell application that ties together the REPL loop, command routing,
/// AI handler, security manager, session store, skill manager, and memory manager.
pub struct AishShell {
    pub state: ShellState,
    pub config: ConfigModel,
    pub ai_handler: AiHandler,
    pub security_manager: SecurityManager,
    /// Shared with BashTool so preflight sees `/setting` live policy updates.
    policy_slot: aish_tools::bash::PolicySlot,
    input_guard: aish_security::input_guard::InputGuard,
    secret_check_closure:
        std::sync::Arc<dyn Fn(&str) -> Option<aish_pty::SshSecretCheckResult> + Send + Sync>,
    secret_vault: std::sync::Arc<std::sync::Mutex<aish_security::secret::SecretVault>>,
    /// Cumulative usage reported by auxiliary LLM sessions (SSH followups,
    /// remote queries). Folded into the footer's stats at read time.
    auxiliary_usage: Arc<std::sync::Mutex<aish_llm::TokenStats>>,
    /// Callback handed to auxiliary sessions to report their usage.
    usage_merge_slot: Arc<dyn Fn(&aish_llm::TokenStats) + Send + Sync>,
    snapshot_store: aish_tools::fs::SharedSnapshotStore,
    pub session_store: Option<SessionStore>,
    audit_store: Option<std::sync::Arc<aish_session::AuditStore>>,
    audit_user: Option<String>,
    audit_host: Option<String>,
    current_remote_host: Arc<Mutex<Option<String>>>,
    /// Shared skill catalogue; the AI turn, the skill tool and the background
    /// hot-reloader all access it through its mutex. The prompt loop does not.
    pub skill_manager: SharedSkillManager,
    /// Background skill watcher. Held only to keep its thread alive; it
    /// applies changes itself and is never driven from the prompt loop.
    pub skill_hot_reloader: Option<SkillHotReloader>,
    pub memory_manager: SharedMemoryManager,
    /// The supervisor's own durable memory (task outcomes, decisions,
    /// preferences, environment facts), separate from `MEMORY.md`: it is
    /// board-scoped, so it survives a session switch and a restart, and it is
    /// injected into the planner and review prompts rather than offered as a
    /// tool. `None` when the config directory is not writable — the board then
    /// runs exactly as it did before this existed.
    pub supervisor_memory: Option<aish_supervisor::memory::SharedSupervisorMemory>,
    pub version: String,
    pub operation_in_progress: bool,
    /// Persistent PTY session for executing all external commands.
    /// Wrapped in `Arc<Mutex<>>` so the readline completion handler can
    /// query the PTY bash for tab-completions.
    pty: Arc<Mutex<aish_pty::PersistentPty>>,
    /// UUID for the current session, used to associate history entries.
    session_uuid: String,
    /// Short ticket labels (`s1`, `s2`, …) shared by the fullscreen panel and
    /// the prompt HUD.
    ///
    /// One table, not two: a HUD line that named `tk-plan-1191f99c20d1` while
    /// the panel showed the same card as `s2` made the reminder impossible to
    /// act on — the person had no way to tell which card the prompt meant.
    /// Labels are minted on first sight and never move (see
    /// [`SessionLabels`]), so both fronts name a card identically.
    supervisor_labels: parking_lot::Mutex<SessionLabels>,
    /// Card decision ids mapped to their originating proactive signal.
    ///
    /// Lives on the shell rather than the panel instance so closing and
    /// reopening the board does not forget a pending card whose bounded
    /// timeline entry already rolled off.
    proactive_card_signals: parking_lot::Mutex<ProactiveCardSignals>,
    /// Live ticket state shared with the fullscreen front end.
    ///
    /// Commands on it come from the interactive path (a person's ask) and from
    /// the resident pass loop, which also runs the workers.
    supervisor: Arc<aish_supervisor::Supervisor>,
    /// The UI seam to the supervisor. `Local` keeps today's behavior (the
    /// supervisor lives in this process); `Daemon` forwards to the resident
    /// daemon and leaves the shell stateless. Built once in `run()`.
    supervisor_client: Option<Arc<dyn crate::supervisor_client::SupervisorClient>>,
    /// The resident pass loop. `None` until `run()` creates it, because the
    /// executor needs the shell's tokio runtime.
    supervisor_runtime: Option<Arc<aish_supervisor::Runtime>>,
    /// The shell's tokio runtime handle, kept so the fullscreen UI can run a
    /// worker turn on the same reactor the interactive path uses.
    tokio_runtime_for_ui: Option<tokio::runtime::Handle>,
    board_conversation: crate::board_brain::Conversation,
    /// Durable supervisor state. `None` means the supervisor is a scratch pad
    /// (a test, a one-shot run, a read-only filesystem, or a store another
    /// process is writing).
    supervisor_store: Option<aish_supervisor::Store>,
    /// The exclusive lease that makes this process the store's writer.
    ///
    /// Held for the shell's whole life: dropping it is what lets another
    /// process (or the next shell) take over, so it must outlive every save.
    /// `None` whenever `supervisor_store` is `None`.
    _supervisor_lease: Option<std::fs::File>,
    /// One-shot reporting for failed supervisor writes. A full disk or a
    /// revoked lease must tell the person once, not on every prompt line.
    supervisor_write_fault: Arc<StoreWriteFault>,
    /// A daemon spawn was started but never answered its ping.
    ///
    /// Such a process may still be coming up, and it writes the same store. So
    /// the local board stays memory-only for this session rather than taking the
    /// file out from under a daemon that is about to claim it.
    supervisor_spawn_unconfirmed: bool,
    /// Detects a daemon that took the store over after this shell opened it.
    ///
    /// The lease settles the race at startup; this settles it for the rest of
    /// the session, because a daemon started by hand later takes no lease and
    /// would otherwise be overwritten by the next prompt iteration.
    supervisor_store_guard: Arc<StoreGuard>,
    /// Recent worker output per ticket, shared with every `DetachedExecutor` and
    /// read by the fullscreen window.
    worker_output: WorkerOutput,
    /// Structured worker blocks per ticket: the twin of `worker_output` that
    /// the agent hub renders. Same lifetime, same sharing.
    worker_blocks: aish_core::WorkerBlocks,
    /// Retarget handle for the append-only AI transcript (issue #530):
    /// updated on `/resume` and `/fork` so later appends follow the active
    /// session.
    transcript_session: crate::session_transcript::TranscriptSessionHandle,
    /// Snapshot restored by the most recent `/resume`, consumed once to
    /// seed a legacy session's transcript (issue #530).
    resumed_snapshot_for_seed: Option<Vec<aish_context::ContextMessage>>,
    /// Live-session resource monitor: warns when other detached sessions
    /// exceed CPU/RSS thresholds.
    resource_monitor: crate::resource_monitor::Monitor,
    /// When the REPL last ran a resource check (throttled by config).
    last_resource_check: Option<std::time::Instant>,
    /// Whether streaming has started printing content (to avoid double-printing).
    streamed_content: Arc<AtomicBool>,
    /// Current shell lifecycle phase
    phase: ShellPhase,
    /// Current interruption state
    interruption: InterruptionState,
    /// Timestamp of last Ctrl+C press (for double-press detection)
    last_ctrl_c: Option<std::time::Instant>,
    /// Shared animation spinner, stored so it can be stopped on cancellation.
    animation: Arc<SharedAnimation>,
    /// Sub-agent thinking animation (`  └─ explore · 思考中`), stored so it
    /// can be stopped on cancellation — without this, a Ctrl+C during a
    /// sub-agent tool loop leaks the animation thread, which keeps
    /// overwriting the terminal line.
    sub_agent_animation: Arc<SubAgentThinkingAnimation>,
    /// Monotonic operation generation counter, bumped before each AI turn.
    /// The event callback captures the generation at callback-build time and
    /// rejects events from stale (older) operations to avoid restarting
    /// animations after cancellation + new-operation reset.
    ai_op_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Session history of collapsed outputs for Ctrl+O browsing.
    expand_history: Arc<Mutex<crate::expand_history::ExpandHistory>>,
    /// Shared terminal session recorder for asciinema v2 recording.
    shared_recorder: crate::recorder::SharedRecorder,
    /// Inline AI completer (None when disabled). Stored so `/model` can
    /// update its model at runtime without restarting the shell.
    inline_ai: Option<Arc<crate::inline_completion::InlineCompleter>>,
    /// Session-scoped approval memory shared with the LLM session. Kept on the
    /// shell so slash commands (e.g. `/forget-approvals`) can reset it.
    approval_memory: Arc<parking_lot::Mutex<aish_llm::ApprovalMemory>>,
    /// Upgrade changelog marker version pending confirmation. Set when the
    /// startup summary is displayed; committed to disk on the first real
    /// user command so transient launches do not swallow the notes.
    pending_changelog_marker: Option<String>,
    /// MCP client manager. `None` when the `mcp:` section is inactive
    /// (disabled or no enabled server) or when the shell session is a
    /// restricted one that must not expose MCP tools.
    mcp_manager: Option<std::sync::Arc<aish_mcp::McpManager>>,
    /// Handle of the shell's tokio runtime, stored in [`AishShell::run`] so
    /// `/mcp reload` and `/mcp reconnect` can drive async manager calls
    /// without owning a runtime of their own.
    mcp_runtime: Option<tokio::runtime::Handle>,
    /// Names of the MCP gateway tools this shell registered. A reconfiguration
    /// unregisters exactly these and leaves every other tool untouched.
    mcp_tool_names: std::collections::HashSet<String>,
    /// Live MCP server names for `/mcp <sub> <server>` completion, shared with
    /// the completion engine and refreshed after every reconfiguration.
    mcp_completion_names: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// A `/model` "session only" switch is active: `config.model/api_base/
    /// api_key` hold temporary values that must not reach the config file.
    /// `session_override_baseline` holds the (model, base, key) that was live
    /// before the switch — every persist writes that baseline instead and
    /// restores the override afterwards (issue #592).
    session_model_override: bool,
    /// Baseline endpoint triple for an active `session_model_override`.
    session_override_baseline: Option<(String, String, String)>,
    /// Best-effort mirror of this shell's AI session into the shared daemon.
    agent_bridge: Option<Arc<crate::agent_bridge::AgentBridge>>,
}

#[cfg(test)]
mod phase_tests {
    use super::*;

    #[test]
    fn test_shell_phase_display() {
        assert_eq!(ShellPhase::Booting.to_string(), "booting");
        assert_eq!(ShellPhase::Editing.to_string(), "editing");
        assert_eq!(ShellPhase::Running.to_string(), "running");
        assert_eq!(ShellPhase::Exiting.to_string(), "exiting");
    }

    #[test]
    fn test_interruption_default() {
        assert_eq!(InterruptionState::default(), InterruptionState::Normal);
    }

    #[test]
    fn test_phase_equality() {
        assert_eq!(ShellPhase::Booting, ShellPhase::Booting);
        assert_ne!(ShellPhase::Booting, ShellPhase::Editing);
    }
}

#[cfg(test)]
mod worker_text_tests {
    use super::{first_line_of, looks_like_unescaped_tool_call, needs_own_pty};

    // These functions moved to aish-supervisor-exec; their contract tests live
    // there now (sanitize/unescaped-call/truncation/ring). What stays here is
    // the re-export wiring: the shell must keep exposing them, because
    // `aish --exec` (main.rs) rejects an unexecuted call through this path.
    #[test]
    fn the_reexports_are_live() {
        assert!(looks_like_unescaped_tool_call("<bash>ls</bash>"));
        assert!(!needs_own_pty("read_file", true));
        assert_eq!(first_line_of("one\ntwo"), "one");
    }
}
