//! The default worker: an independent `aish --exec` process.
//!
//! A supervisor's worker used to be a thread inside the supervisor, sharing its
//! allocator, its runtime and its life. The default is now the opposite: each
//! ticket gets a child process, and the supervisor talks to it over
//! [`aish_supervisor::worker_channel`]. Three properties come from that
//! separation and none of them can be had in-process:
//!
//! * **A worker cannot take the board down.** A panic, an abort, an OOM kill or
//!   a wedged provider stops one ticket rather than every ticket.
//! * **Stopping means stopping.** The supervisor asks over the channel and, if
//!   the child does not respond, kills it. There is no thread to leak.
//! * **The child is the shipped binary.** `aish --exec` is what a person would
//!   run by hand, so a worker has exactly the tools, the policy and the prompt
//!   the product gives any headless run — not a private approximation.
//!
//! The in-process loop stays as the second rung: when the child cannot even
//! start (no binary, an environment that forbids fork), the ticket still runs.
//!
//! # Approvals
//!
//! A child has no terminal, so its preflight confirmations travel over the
//! channel: the child sends the tool, a redacted argument summary and the risk
//! tier; the host answers. The *host* owns the policy — autonomy mode, judge,
//! approval sink — so `supervisor.autonomy: off` means the same thing for both
//! kinds of worker, and there is exactly one place where a HIGH risk call waits
//! for a person. `Block` never creates a confirmation at all, so nothing on
//! this path can turn a refusal into a run.

mod child;
mod exec_worker;
mod host;
mod turn;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::time::Duration;

pub use child::{child_tool_target, run_child_turn, run_child_turn_with, ChildEnd};
pub use exec_worker::{spawn_exec_worker, ExecWorker, ExecWorkerTable};
pub use host::{NullHost, OnSpawn, ProcessTurn, TurnHost};
pub use turn::{run_process_turn, TurnOutcome, PROMPT_WAIT, TURN_BUDGET};

#[cfg(test)]
pub(crate) use child::worker_tool_slots;

/// Environment marker set in a worker child.
///
/// Its only job is to make a nested supervisor impossible: a worker that
/// started its own board would spawn workers forever.
pub const WORKER_ENV: &str = "AISH_SUPERVISOR_WORKER";
/// Set to `1` when the child should keep its session and wait for follow-ups.
///
/// An environment variable rather than a flag for the same reason the channel
/// and the ticket travel that way: argv is world-readable in the process list,
/// and this is not a secret but it is not a thing a person types either.
pub const CONVERSE_ENV: &str = "AISH_WORKER_CONVERSE";
/// Scratch directory for the child's conversation log, separate from its cwd.
pub const WORKER_STATE_DIR_ENV: &str = "AISH_WORKER_STATE_DIR";

/// Hidden flag carrying the ticket id into the child.
///
/// Accepted by the CLI for a hand-run worker, but **not** passed by
/// [`spawn_exec_worker`]: the ticket already travels in
/// [`TICKET_ENV`](aish_supervisor::worker_channel::TICKET_ENV), and an argument
/// is one more thing an older or repackaged binary can reject with a clap error
/// (`exit status: 2`, observed), which would take the whole default rung down
/// for no gain.
pub const TICKET_FLAG: &str = "--exec-ticket";

/// How long a child gets to react to a polite cancel before it is killed.
///
/// The channel message asks the child to stop its own turn, which it does as
/// soon as it next checks the token. A child that is blocked somewhere that
/// does not check (a tool's own subprocess) would otherwise hold the slot for
/// the full budget, so the grace is short on purpose.
pub const CANCEL_GRACE: Duration = Duration::from_secs(3);

/// How long a launcher gets to exit after its worker reported `finished`.
///
/// The spawned process is usually the agent itself and is already gone by the
/// time its last frame is parsed. When `AISH_EXEC_PATH` is a wrapper (`node`
/// shims, `npx`, a person's own alias) it can outlive the agent it started, and
/// waiting on *it* instead of on the channel is what made a finished turn look
/// unfinished for thirty minutes. The grace is generous enough for a real child
/// to finish flushing its stdout into the log; after it, the group is signalled,
/// because the ticket is over and nothing it started may keep running.
pub const LAUNCHER_GRACE: Duration = Duration::from_secs(2);

/// How long a `Disconnected` channel waits for the exit status that explains it.
///
/// A socket that closes without a `finished` frame usually means the child died,
/// and its exit status is the better reason. A launcher that outlives a silent
/// child must not hold the turn for the full budget, so this bound turns the
/// ambiguity into a report instead of into a wait.
pub const DISCONNECT_GRACE: Duration = Duration::from_secs(2);

/// Whether a process worker can run on this machine.
///
/// Both halves must exist: a binary that owns `--exec`, and a directory to run
/// in. A ticket with no work root has nowhere to put its files and no place for
/// the child's log, so it stays in-process rather than starting a child that
/// can only fail.
pub fn process_worker_available(program: Option<&Path>, work_root: Option<&Path>) -> bool {
    program.is_some_and(|path| path.is_file()) && work_root.is_some()
}

/// The program that owns `--exec`, honouring the test pin.
pub fn exec_program() -> Option<PathBuf> {
    aish_supervisor::Agent::self_executable()
}

/// The ticket a child was started for, from the environment.
pub fn ticket_from_env() -> Option<String> {
    std::env::var(aish_supervisor::worker_channel::TICKET_ENV)
        .ok()
        .filter(|ticket| !ticket.trim().is_empty())
}

/// The channel a child was started with, from the environment.
pub fn channel_from_env() -> Option<PathBuf> {
    std::env::var(aish_supervisor::worker_channel::CHANNEL_ENV)
        .ok()
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
}

/// Whether this process *is* a supervised worker child.
pub fn is_worker_child() -> bool {
    std::env::var(WORKER_ENV).as_deref() == Ok("1") && channel_from_env().is_some()
}
