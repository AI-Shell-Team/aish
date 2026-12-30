//! Worker execution for the aish supervisor.
//!
//! The supervisor crate decides *who* runs a ticket ([`aish_supervisor::plan`]);
//! this crate is *how* a worker actually runs. [`DetachedExecutor`] implements
//! [`aish_supervisor::Executor`]: each ticket gets its own sub-session, its own
//! working directory and (for the bash tool) its own PTY, runs to completion on
//! one thread, and reports back through a [`aish_supervisor::Delivery`].
//!
//! Everything here is process-agnostic: it borrows a [`aish_llm::LlmSession`]
//! and a tool list, never a shell. That is what lets the same executor run
//! inside the REPL process (in-process supervisor) and inside the resident
//! supervisor daemon.
//!
//! # Tool appendix caveat
//!
//! `aish_llm::spawn` with a `None` system message leaves the sub-session
//! without the tool appendix, and the model then answers with tool-call *text*
//! instead of calling anything. Workers therefore pass an empty system message
//! (`Some(String::new())`), which keeps the appendix.

/// The single approval policy both worker transports share.
pub mod approval_gate;
/// Coalescing a token stream into structured blocks.
pub mod blocks;
/// A conversation's turns on disk, so a worker that is gone can be resumed.
pub mod dialog;
/// The default worker: an independent `aish --exec` process.
pub mod process_worker;

mod approvals;
mod config;
mod events;
mod executor;
mod output;
mod session;

#[cfg(test)]
mod tests;

pub use approval_gate::ApprovalGate;
pub use approvals::{approval_request_for, install_approval_callback, risk_tier, LlmJudge};
pub use config::{
    apply_agent_consent, apply_autonomy, autonomy_mode_from_config, clamp_worker_turns,
    llm_session_from_config, stream_context_from_config, worker_turns_from_config,
    worker_user_message, DEFAULT_WORKER_TURNS, MIN_WORKER_TURNS, WORKER_MAX_TURNS,
};
pub use events::worker_event_line;
pub use executor::DetachedExecutor;
pub use output::{
    args_summary, ctx_percent, escalates_on_check, first_line_of, looks_like_unescaped_tool_call,
    needs_own_pty, record_output, sanitize_ticket, summarize, truncate_for_report,
};
pub use process_worker::{
    channel_from_env, exec_program, is_worker_child, process_worker_available, run_child_turn,
    run_child_turn_with, spawn_exec_worker, ticket_from_env, ChildEnd, ExecWorker, ExecWorkerTable,
    TurnHost, TurnOutcome, CONVERSE_ENV,
};

// The shared output ring lives in `aish-core` (the supervisor crate reads it
// too and must not depend on this crate); re-exported for existing callers.
pub use aish_core::types::{WorkerBlocks, WorkerOutput, WORKER_BLOCK_LINES, WORKER_OUTPUT_LINES};

// Crate-private helpers shared with the tests.
#[cfg(test)]
pub(crate) use approvals::publish_approval;
#[cfg(test)]
pub(crate) use events::{tool_target, track_session_event};
#[cfg(test)]
pub(crate) use output::strip_ansi;
#[cfg(test)]
pub(crate) use session::SessionGuard;
