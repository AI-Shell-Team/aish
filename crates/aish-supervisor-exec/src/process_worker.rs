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

use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use aish_config::ConfigModel;

use aish_supervisor::worker_channel::{
    ChannelEnd, WorkerChannel, WorkerClient, WorkerControl, WorkerHost,
};

use crate::{record_output, WorkerOutput};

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

/// One spawned child, from the supervisor's side.
///
/// Holds the child handle and the channel, and implements the supervisor's
/// [`WorkerControl`] so a session registry can stop it without knowing what a
/// process is.
pub struct ExecWorker {
    ticket: String,
    pid: u32,
    child: Arc<Mutex<Option<Child>>>,
    channel: Arc<WorkerChannel>,
    /// Set once the child has been killed (or is known to be gone).
    ///
    /// Shared (`Arc`) because the reaper that enforces the cancel grace runs on
    /// its own thread and must observe the flag without borrowing the worker.
    killed_flag: Arc<AtomicBool>,
    /// Set once a grace-then-kill reaper has been started for this worker.
    ///
    /// A stop can reach the worker twice — once through the turn's token
    /// listener, once through the runtime's `WorkerControl` handle — and two
    /// reapers would only poll the same child twice. The flag makes the second
    /// one a no-op rather than a second thread.
    reaping: Arc<AtomicBool>,
}

impl ExecWorker {
    /// Ask the child to end its turn, and kill it if it does not.
    ///
    /// Called from the cancel watcher and from a person's Stop; idempotent.
    pub fn cancel_and_reap(&self) {
        self.channel.cancel();
        let deadline = Instant::now() + CANCEL_GRACE;
        loop {
            if let Some(child) = self.child.lock().as_mut() {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => {}
                    Err(_) => return,
                }
            } else {
                return;
            }
            if Instant::now() >= deadline {
                self.kill();
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The child's pid, for logs and for the board's session row.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The ticket this child is working on.
    pub fn ticket(&self) -> &str {
        &self.ticket
    }

    /// A shared handle on the "already killed" flag.
    fn killed_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.killed_flag)
    }
}

impl WorkerControl for ExecWorker {
    /// Ask the child to stop, then make sure it did.
    ///
    /// The runtime calls this from the pass loop, so it must return promptly:
    /// the grace period and the kill run on a short-lived thread. A worker that
    /// ignores the message therefore still dies, and the pass that dispatched
    /// the next ticket is never held up by the one being stopped.
    fn cancel(&self) {
        self.channel.cancel();
        if self.killed_flag.load(Ordering::SeqCst) {
            return;
        }
        // A stop can reach this worker through two channels (the turn's token
        // listener and the runtime's effect). One reaper is enough, and a
        // second thread polling one child would only add a race with the first.
        if self.reaping.swap(true, Ordering::SeqCst) {
            return;
        }
        let child = Arc::clone(&self.child);
        let killed = self.killed_flag();
        let pid = self.pid;
        std::thread::spawn(move || {
            let deadline = Instant::now() + CANCEL_GRACE;
            loop {
                if killed.load(Ordering::SeqCst) {
                    return;
                }
                let exited = {
                    let mut guard = child.lock();
                    match guard.as_mut() {
                        Some(process) => match process.try_wait() {
                            Ok(Some(_)) => true,
                            Ok(None) => false,
                            Err(_) => true,
                        },
                        None => true,
                    }
                };
                if exited {
                    return;
                }
                if Instant::now() >= deadline {
                    // The whole group, not only the launcher: a child that
                    // started something and then hung leaves that something
                    // running when only the pid is killed.
                    aish_supervisor::process::kill_group(pid);
                    killed.store(true, Ordering::SeqCst);
                    if let Some(process) = child.lock().as_mut() {
                        let _ = process.kill();
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
    }

    fn kill(&self) {
        if self.killed_flag.swap(true, Ordering::SeqCst) {
            return;
        }
        aish_supervisor::process::kill_group(self.pid);
        let mut guard = self.child.lock();
        if let Some(child) = guard.as_mut() {
            let _ = child.kill();
        }
    }

    /// Send a follow-up to a child that is waiting for one.
    ///
    /// `false` when the channel has nobody on the other end — the child was
    /// spawned one-shot, has exited, or was never up. The caller has to fall back
    /// to a new ticket in that case, so this must not report success it cannot
    /// deliver.
    fn prompt(&self, text: &str) -> bool {
        self.channel.prompt(text)
    }

    /// Hand the person's message to the running child turn.
    ///
    /// The child queues it and sends it to the model at its next step; a write
    /// that fails means the turn is already over, and the caller then keeps the
    /// input for the next turn instead of reporting it as delivered.
    fn steer(&self, id: &str, text: &str) -> bool {
        self.channel.steer(id, text)
    }

    /// Input ids the child reported draining in its last `finished` frame.
    ///
    /// The write only proves the child has the message; this proves the model
    /// saw it, which is what lets the host restore the rest.
    fn delivered(&self) -> Vec<String> {
        // A question ends the turn without a `finished` report; the question
        // frame carries the same proof of delivery.
        if let Some(report) = self.channel.finished() {
            return report.delivered;
        }
        self.channel.question_delivered()
    }
}

impl Drop for ExecWorker {
    fn drop(&mut self) {
        // A worker whose supervisor is gone must not keep spending tokens. The
        // channel is asked first: that is what makes the child end its turn on
        // its own, and it is the same request a stop makes.
        self.channel.cancel();
        let mut guard = self.child.lock();
        let Some(child) = guard.as_mut() else {
            // The turn already reaped it (`take` after `try_wait`). Its pid may
            // have been recycled by now, so nothing here may be signalled by
            // number.
            return;
        };
        // `try_wait` reaps an exited child as a side effect, which is exactly
        // what makes the group signal below safe to skip in that case.
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        if self.killed_flag.swap(true, Ordering::SeqCst) {
            return;
        }
        aish_supervisor::process::kill_group(self.pid);
        let _ = child.kill();
    }
}

/// Create `path` if absent and return its absolute, canonical form.
///
/// Used for directories handed to a child process, which resolves relative
/// paths from its own working directory.
fn absolute_dir(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(path)?;
    std::fs::canonicalize(path)
}

/// Spawn one worker child for `ticket`.
///
/// `program` is the binary that owns `--exec` — usually `Agent::self_executable`,
/// resolved by the caller so a test can point at a stub instead of the product.
/// The channel is bound *before* the spawn: a child that connects immediately
/// must find a listener waiting, not a race.
///
/// The child's output goes to a file in the ticket's scratch directory rather
/// than a pipe: a worker can print for half an hour, and an undrained pipe would
/// block it at 64 KiB.
///
/// `work_dir` is the effective project directory a ticket named, when it named
/// one. The child's cwd and `--exec-cwd` follow it; the log and other scratch
/// artifacts stay in `dir`, so the project tree is never polluted by worker
/// bookkeeping.
///
/// Both directories are created if absent and resolved to absolute paths
/// before the spawn. A relative scratch directory or relative work directory
/// would otherwise be reinterpreted by the child after `.current_dir` moved
/// it: the state directory would point at the wrong tree (losing the dialog)
/// and `--exec-cwd` would be resolved against the child's own cwd instead of
/// the supervisor's.
pub fn spawn_exec_worker(
    program: &Path,
    ticket: &str,
    prompt: &str,
    dir: &Path,
    work_dir: Option<&Path>,
    max_turns: u32,
    converse: bool,
) -> std::io::Result<(Arc<ExecWorker>, Arc<WorkerChannel>)> {
    let dir = absolute_dir(dir)?;
    let work_dir = match work_dir {
        Some(path) => Some(absolute_dir(path)?),
        None => None,
    };
    let channel = Arc::new(WorkerChannel::bind(ticket)?);
    let log_path = dir.join(".aish-worker.log");
    let log = std::fs::File::create(&log_path)?;
    let log_err = log.try_clone()?;
    let cwd = work_dir.as_deref().unwrap_or(dir.as_path());

    let mut command = Command::new(program);
    command
        // `--exec=<prompt>` rather than `--exec <prompt>`: a ticket prompt may
        // begin with `-` (often a quoted command), and clap would read that as
        // another flag and refuse to start — the ticket then failed as though
        // the worker were broken.
        .arg(format!("--exec={prompt}"))
        .arg("--exec-cwd")
        .arg(cwd)
        // The turn budget travels as argv, not a default: the child is a
        // separate process and cannot read this config, so a person who raised
        // `supervisor.max_turns` must see it applied to the child rung too.
        // Without this the child silently ran on the CLI default while the
        // in-process loop used the configured number.
        .arg("--exec-turns")
        .arg(max_turns.to_string())
        // The child starts in the effective project directory: a worker that
        // writes a relative path must land in the project tree (or, when no
        // directory was named, the ticket's scratch tree), never in the shell's.
        .current_dir(cwd)
        // The channel and the ticket travel in the environment; argv is
        // world-readable in the process list, and the rule that keeps every
        // other handoff out of argv is worth keeping uniform.
        .env(aish_supervisor::worker_channel::CHANNEL_ENV, channel.path())
        .env(aish_supervisor::worker_channel::TICKET_ENV, ticket)
        .env(WORKER_ENV, "1")
        .env(CONVERSE_ENV, if converse { "1" } else { "0" })
        .env(WORKER_STATE_DIR_ENV, &dir)
        // A worker must never start a PTY daemon or another supervisor: it is
        // one turn, and both would outlive it.
        .env("AISH_PTY_DAEMON", "0")
        .env_remove("AISH_SUPERVISOR_WORK_ROOT")
        // No terminal: the child must not inherit our stdin and then wait on a
        // prompt nobody will type into.
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        // Its own process group, so a Ctrl+C aimed at the shell does not reach
        // a worker that is already being stopped through the channel.
        .process_group(0);

    let child = aish_supervisor::worker_channel::spawn_retrying(&mut command)?;
    let pid = child.id();
    let worker = Arc::new(ExecWorker {
        ticket: ticket.to_string(),
        pid,
        child: Arc::new(Mutex::new(Some(child))),
        channel: Arc::clone(&channel),
        killed_flag: Arc::new(AtomicBool::new(false)),
        reaping: Arc::new(AtomicBool::new(false)),
    });
    Ok((worker, channel))
}

/// The host half: answers a child's approvals from the supervisor's policy.
///
/// One instance per turn, because the mandate, the ticket and the session row
/// are all per-turn facts.
pub struct TurnHost {
    turn: aish_supervisor::session::TurnToken,
    gate: Arc<crate::ApprovalGate>,
    output: WorkerOutput,
    /// The ticket's structured transcript, beside the plain line ring.
    blocks: aish_core::WorkerBlocks,
}

impl TurnHost {
    /// A host for one turn.
    pub fn new(
        turn: aish_supervisor::session::TurnToken,
        gate: Arc<crate::ApprovalGate>,
        output: WorkerOutput,
    ) -> Self {
        Self {
            turn,
            gate,
            output,
            blocks: Default::default(),
        }
    }

    /// Serve the same turn's structured transcript into `blocks`.
    ///
    /// A separate builder rather than a fourth positional argument: every
    /// existing caller keeps compiling, and a host built without it simply
    /// writes no blocks (the plain line ring still carries the turn).
    pub fn with_blocks(mut self, blocks: aish_core::WorkerBlocks) -> Self {
        self.blocks = blocks;
        self
    }
}

impl WorkerHost for TurnHost {
    fn decide(
        &self,
        request: &aish_supervisor::decision::ApprovalRequest,
    ) -> aish_supervisor::decision::ApprovalOutcome {
        let mut request = request.clone();
        // The wire request carries the tool and the action, not the ticket: the
        // host knows which ticket it is serving, and trusting the child's copy
        // would let a confused worker address a card to somebody else's work.
        request.ticket = self.turn.ticket().to_string();
        self.gate.decide(request)
    }

    fn question(&self, text: &str) {
        self.turn.edit("", |row| {
            row.state = aish_supervisor::session::SessionState::Waiting;
        });
        record_output(
            &self.output,
            self.turn.ticket(),
            &format!("[question] {text}"),
        );
    }

    fn tool_start(&self, name: &str, target: &str, at: u64) {
        self.turn.edit("", |row| {
            row.record_tool(name, target, None, at);
        });
    }

    fn tool_end(&self, name: &str, ok: bool) {
        self.turn.edit("", |row| {
            row.finish_tool(name, ok);
        });
    }

    fn context(&self, percent: u8) {
        self.turn.edit("", |row| {
            row.ctx_percent = percent;
        });
    }

    fn log(&self, text: &str) {
        record_output(&self.output, self.turn.ticket(), text);
    }

    fn block(&self, block: &aish_core::OutputBlock) {
        aish_core::record_block(&self.blocks, self.turn.ticket(), block.clone());
    }

    fn delta(&self, kind: &aish_core::BlockKind, replace: bool, text: &str) {
        aish_core::record_delta(&self.blocks, self.turn.ticket(), *kind, replace, text);
    }

    fn ready(&self, pid: u32) {
        record_output(
            &self.output,
            self.turn.ticket(),
            &format!("[worker] aish --exec connected (pid {pid})"),
        );
    }
}

/// Called with the live handle right after the child is spawned.
///
/// The registration must happen *before* the child can block in a model call:
/// a stop that arrives during the spawn window is otherwise only the
/// cooperative token, which a child that has not started polling never sees.
pub type OnSpawn = Arc<dyn Fn(Arc<dyn WorkerControl>) + Send + Sync>;

/// Everything one process turn is spawned with.
///
/// A struct rather than nine arguments: every field belongs to the same turn,
/// so a caller that gets one wrong should be wrong in one named place, and a
/// future field does not renumber every call site.
pub struct ProcessTurn<'a> {
    /// The binary that owns `--exec`.
    pub program: &'a Path,
    /// The ticket being worked on.
    pub ticket: &'a str,
    /// The prompt the child receives.
    pub prompt: &'a str,
    /// The ticket's scratch directory: the worker log and artifacts live here.
    pub dir: &'a Path,
    /// The effective project directory to run the child in; `None` falls back to
    /// [`Self::dir`].
    pub work_dir: Option<&'a Path>,
    /// Model turns the child may spend before it reports incomplete.
    ///
    /// Forwarded as `--exec-turns`: the child is a separate process, so the
    /// configured `supervisor.max_turns` has to travel with the spawn or the
    /// child silently runs on the CLI default.
    pub max_turns: u32,
    /// Where the child's confirmations are decided.
    pub gate: Arc<crate::ApprovalGate>,
    /// The turn this child runs for: it names the ticket and gates every
    /// session-row write, so a child that outlives a stop cannot publish.
    pub token: aish_supervisor::session::TurnToken,
    /// The per-ticket output window.
    pub output: WorkerOutput,
    /// The per-ticket structured transcript. `None` keeps the old behaviour
    /// (plain lines only), which is what a test that asserts lines wants.
    pub blocks: Option<aish_core::WorkerBlocks>,
    /// The supervisor's stop request.
    pub cancel: &'a aish_supervisor::runtime::CancelToken,
    /// Called with the stop handle immediately after the spawn.
    pub on_spawn: Option<OnSpawn>,
    /// Whether the child keeps its session and waits for follow-up prompts.
    ///
    /// `false` is the one-shot shape: the child answers and exits. `true` leaves
    /// it waiting, which is what lets a person continue a task from the hub's
    /// dialog instead of starting a new ticket that knows nothing about it.
    pub converse: bool,
}

/// Run one turn as an independent child process.
///
/// Returns the child's final text and the channel's ending. Approvals, tool
/// events and context depth reach the host while the turn runs; the return
/// value is what the ticket's report is built from.
pub fn run_process_turn(turn: ProcessTurn<'_>) -> Result<TurnOutcome, String> {
    use aish_supervisor::session::SessionState;

    let ProcessTurn {
        program,
        ticket,
        prompt,
        dir,
        work_dir,
        max_turns,
        gate,
        output,
        blocks,
        cancel,
        on_spawn,
        token,
        converse,
    } = turn;
    let (worker, channel) =
        spawn_exec_worker(program, ticket, prompt, dir, work_dir, max_turns, converse)
            .map_err(|err| format!("aish --exec could not start: {err}"))?;
    // The turn's own stop switch is the *real* stop path, not a fallback for
    // the runtime's control handle. A person's Stop signals this token
    // synchronously, and the runtime's `Cancel` effect only reaches the process
    // on the next pass — which, in the shell's single-threaded loop, can be the
    // other side of a worker turn. Observed: session stopped, pid still alive
    // minutes later, because the pass that would have signalled the handle was
    // itself waiting on another ticket.
    //
    // Two listeners, in this order: ask the child to end its own turn over the
    // channel (it can then flush and exit clean), and start the grace-then-kill
    // reaper so a child that is blocked somewhere the channel cannot reach still
    // dies.
    {
        let channel = Arc::clone(&channel);
        cancel.on_cancel(Arc::new(move || channel.cancel()));
    }
    {
        let control = Arc::clone(&worker) as Arc<dyn WorkerControl>;
        cancel.on_cancel(Arc::new(move || control.cancel()));
    }
    let mut host = TurnHost::new(token.clone(), Arc::clone(&gate), Arc::clone(&output));
    if let Some(blocks) = blocks.as_ref() {
        host = host.with_blocks(Arc::clone(blocks));
    }
    let host: Arc<dyn WorkerHost> = Arc::new(host);
    channel.serve(host);
    // Registered once the channel is serving, not before: a handle published
    // before `serve` cannot reach the child yet (`connected()` is false until
    // the accept sets the writer), so a follow-up sent through it would be
    // refused as undeliverable. `cancel` is unaffected — it signals the token
    // and the reaper, both of which work without the socket.
    if let Some(register) = on_spawn {
        register(Arc::clone(&worker) as Arc<dyn WorkerControl>);
    }

    let started = Instant::now();
    let budget = crate::process_worker::TURN_BUDGET;
    let mut cancelled = false;
    let mut logged_cancel = false;
    // When the socket first closed without the child saying how its turn ended.
    let mut disconnected_at: Option<Instant> = None;
    // The turn this wait is for. A child that answers and then waits for a
    // follow-up reports `finished` without ending the conversation, so the
    // channel stays open and `turns()` is what says this turn is over.
    let turns_before = channel.turns();
    // Watch the child, the channel and the supervisor's stop request on the
    // same loop: the child may be mid-model-call with no idea the ticket is
    // over, and — the defect this loop exists to prevent — the child may have
    // *finished and reported* while the process the supervisor spawned is still
    // alive.
    //
    // That second case is not exotic: `AISH_EXEC_PATH` is often a wrapper
    // (`node` shims, `npx`, a user's own alias) that execs the real agent and
    // then stays up. The channel says the turn is over the moment the child
    // sends `finished` — the serve thread records `ChannelEnd::Finished` and
    // closes the stream before waiting for the process — while `try_wait` keeps
    // returning `None` for the shim. Waiting on the process alone therefore
    // reported nothing until `TURN_BUDGET` (1800 s), and the runtime's slot
    // stayed taken the whole time, so `MAX_WORKERS` filled up and every later
    // ticket sat `queued`.
    //
    // The stop itself is not performed here: the token listeners registered
    // above already asked the child to finish and started the grace-then-kill
    // reaper, on the stopping thread. This loop only has to notice the stop so
    // the outcome says so and the result is dropped.
    loop {
        if cancel.is_cancelled() && !logged_cancel {
            logged_cancel = true;
            cancelled = true;
        }
        let exited = {
            let mut guard = worker.child.lock();
            match guard.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => Some(status),
                    Ok(None) => None,
                    Err(err) => return Err(format!("waiting for aish --exec failed: {err}")),
                },
                None => None,
            }
        };
        // The channel's ending is a turn ending in its own right. A reported
        // turn (`turns()` moved) is the child answering and then waiting for a
        // follow-up, so the channel is still open; `Cancelled` means the host
        // asked it to stop. Either way there is a report to build, and the
        // process behind the channel is only a launcher that may still be up.
        let channel_end = channel.end();
        if let Some(status) = exited {
            return finish_turn(
                Some(status),
                &worker,
                &channel,
                &token,
                &output,
                ticket,
                dir,
                cancelled,
                max_turns,
            );
        }
        // The child reported a turn. What that means depends on how it was
        // spawned: a conversing worker stays up for a follow-up, so its channel
        // is left open; a one-shot worker is done, and its turn ends here
        // without waiting for a launcher that may never exit.
        if channel.turns() > turns_before {
            return finish_turn_keeping(
                None,
                &worker,
                &channel,
                &token,
                &output,
                ticket,
                dir,
                cancelled || channel_end == Some(ChannelEnd::Cancelled),
                converse,
                max_turns,
            );
        }
        if channel_end.is_some() {
            // `Finished`/`Cancelled` are the child's own account of how its turn
            // ended, so they are authoritative. `Disconnected` is not: it only
            // says the socket closed, and the exit status a moment later
            // explains a crash far better. A launcher that outlives a *silent*
            // child is not worth the full turn budget either, so the wait for an
            // exit status is bounded by `DISCONNECT_GRACE`.
            let settled = channel_end != Some(ChannelEnd::Disconnected)
                || match disconnected_at {
                    Some(at) => Instant::now().duration_since(at) >= DISCONNECT_GRACE,
                    None => {
                        disconnected_at = Some(Instant::now());
                        false
                    }
                };
            if settled {
                return finish_turn(
                    None,
                    &worker,
                    &channel,
                    &token,
                    &output,
                    ticket,
                    dir,
                    cancelled || channel_end == Some(ChannelEnd::Cancelled),
                    max_turns,
                );
            }
        }
        if Instant::now().duration_since(started) >= budget {
            worker.cancel_and_reap();
            let _ = worker.child.lock().take();
            let reason = format!("aish --exec exceeded {}s and was killed", budget.as_secs());
            record_output(&output, ticket, &reason);
            token.edit("", |row| {
                row.state = SessionState::Idle;
            });
            channel.close();
            return Ok(TurnOutcome {
                text: String::new(),
                question: None,
                cancelled,
                failure: Some(reason),
                incomplete: None,
                conversation: None,
            });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Everything one process turn produced, before it becomes a `Report`.
///
/// `Debug` is written by hand because [`TurnOutcome::conversation`] holds a
/// live process handle: a trait object with no printable form, and printing its
/// address would say nothing about the outcome.
#[derive(Clone, Default)]
pub struct TurnOutcome {
    /// The child's final text; empty when it failed or was stopped.
    pub text: String,
    /// The question the child ended the turn on, if any.
    pub question: Option<String>,
    /// Whether the supervisor stopped it.
    pub cancelled: bool,
    /// Why it failed, when it did.
    pub failure: Option<String>,
    /// Why the turn is unfinished when it ran out of turn budget.
    ///
    /// Separate from `failure` because the two lead somewhere different: a
    /// failure is the worker saying it could not do the work, while this is the
    /// budget saying the work was still going. The executor reports the second
    /// as `Blocked` with the reason, so a person can resume it with a bigger
    /// instruction instead of reading a `Ready` for half a task.
    pub incomplete: Option<String>,
    /// The worker still listening for a follow-up, when it was spawned to
    /// converse and is still up.
    ///
    /// Handed back rather than driven here because the conversation outlives
    /// this function: a person answers whenever they answer, and the caller is
    /// the side that knows how to reach them. `None` for a one-shot child, a
    /// finished conversation, or a stop — a handle to a worker that cannot take
    /// another message would be a promise this type cannot keep.
    pub conversation: Option<Arc<dyn WorkerControl>>,
}

impl std::fmt::Debug for TurnOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnOutcome")
            .field("text", &self.text)
            .field("question", &self.question)
            .field("cancelled", &self.cancelled)
            .field("failure", &self.failure)
            .field("incomplete", &self.incomplete)
            // Whether a conversation is still open, not the handle itself.
            .field("conversing", &self.conversation.is_some())
            .finish()
    }
}

/// How long one child turn may run before the parent kills it.
///
/// This is a backstop for a child that is alive but doing nothing — the
/// watchdog handles silence, and this handles a child that keeps printing. It
/// is deliberately far above what [`crate::WORKER_MAX_TURNS`] can take: at a
/// realistic 15–30 s per model turn, a legitimate full budget is 15–30 minutes,
/// and a wall clock set near that would kill turns that were *working*. The
/// number used to be ten minutes, which matched the old twenty-round budget;
/// leaving it there while the turn count rose would have replaced "stopped at
/// the turn budget, incomplete" with "killed at ten minutes, failed" — the same
/// truncated work, but reported as a fault.
///
/// The bound is therefore thirty minutes: long enough that it never truncates a
/// legitimate budget, short enough that a wedged process cannot hold a worker
/// slot for an afternoon.
pub const TURN_BUDGET: Duration = Duration::from_secs(1800);

/// How long an idle worker waits for the person to say something more.
///
/// Short and repeated rather than one long block: the wait has to notice a host
/// that went away (the channel reader sets `host_alive` and cancels), and an
/// idle worker holding a `MAX_WORKERS` slot for half an hour would starve every
/// later ticket the way the old process-only wait did.
pub const PROMPT_WAIT: Duration = Duration::from_secs(2);

#[allow(clippy::too_many_arguments)]
fn finish_turn(
    status: Option<std::process::ExitStatus>,
    worker: &Arc<ExecWorker>,
    channel: &WorkerChannel,
    turn: &aish_supervisor::session::TurnToken,
    output: &WorkerOutput,
    ticket: &str,
    dir: &Path,
    cancelled: bool,
    max_turns: u32,
) -> Result<TurnOutcome, String> {
    finish_turn_keeping(
        status, worker, channel, turn, output, ticket, dir, cancelled, false, max_turns,
    )
}

/// [`finish_turn`], with a say over whether the conversation survives.
///
/// `keep_open` is what separates a turn that ended from a conversation that did:
/// a child that answered and is waiting for a follow-up must keep its process,
/// its channel and its session row, because the next message needs all three.
/// Tearing them down here is what made the hub's dialog a transcript.
#[allow(clippy::too_many_arguments)]
fn finish_turn_keeping(
    status: Option<std::process::ExitStatus>,
    worker: &Arc<ExecWorker>,
    channel: &WorkerChannel,
    turn: &aish_supervisor::session::TurnToken,
    output: &WorkerOutput,
    ticket: &str,
    dir: &Path,
    cancelled: bool,
    keep_open: bool,
    max_turns: u32,
) -> Result<TurnOutcome, String> {
    use aish_supervisor::session::SessionState;

    // Give the serving thread a moment to consume the child's last lines: the
    // exit status can beat the socket by a scheduling quantum, and a `question`
    // or `finished` line lost that way would turn a parked turn into a failure.
    //
    // The wait is on the *ending*, not on a fixed sleep, because a child that
    // asked a question may close its socket several lines later. What must not
    // happen is reading `channel.question()` while the serve thread is still
    // parsing that frame: a question read too early is `None`, and the ticket
    // then reports `Failed` for a turn that is actually waiting on a person.
    //
    // A conversation that goes on has no ending to wait for — `finished` is
    // already in hand from the turn counter — so the wait is skipped rather
    // than spent in full on every follow-up.
    if !keep_open {
        let deadline = Instant::now() + Duration::from_millis(500);
        while channel.end().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        // The question/greeting frames precede the ending on the same socket, so
        // by the time the ending is visible the serve thread has already handled
        // them. One more short grace period covers the case where the *last*
        // frame was the question and the reader is between frames.
        if channel.question().is_none() && channel.end().is_none() {
            let grace = Instant::now() + Duration::from_millis(200);
            while channel.question().is_none() && Instant::now() < grace {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    let question = channel.question();
    let finished = channel.finished();
    let end = channel.end();
    let log_tail = read_log_tail(dir);
    if !keep_open {
        // The launcher may still be alive when the turn ended on the channel (a
        // wrapper that outlives the agent it started). Give it a moment to exit
        // on its own — a real child is already gone by the time its `finished`
        // frame is parsed — and then stop the whole group, because the ticket is
        // over and nothing it started may keep running.
        //
        // The handle is taken inside its own scope: the launcher grace can last
        // up to `LAUNCHER_GRACE`, and holding the child mutex across it would
        // stall a stop's reaper on the same lock.
        let launcher = { worker.child.lock().take() };
        stop_launcher(worker, launcher);
        channel.close();
        // Fenced by the turn: a child that outlived a stop must not write an idle
        // row for the session the person already closed.
        turn.edit("", |row| {
            row.state = SessionState::Idle;
            row.set_approval(None);
        });
        let _ = std::fs::remove_file(dir.join(".aish-worker.log"));
    }

    if cancelled {
        record_output(output, ticket, "[stopped by the person]");
        return Ok(TurnOutcome {
            text: String::new(),
            question: None,
            cancelled: true,
            failure: None,
            incomplete: None,
            conversation: None,
        });
    }
    if let Some(question) = question {
        return Ok(TurnOutcome {
            text: String::new(),
            question: Some(question),
            cancelled: false,
            failure: None,
            incomplete: None,
            conversation: None,
        });
    }
    // A child that ended at its turn budget reported that explicitly. Its text
    // is a progress line, so it is surfaced as an incomplete outcome rather than
    // a delivered answer: the executor turns that into a report the person can
    // act on instead of a ticket marked finished.
    if let Some(report) = finished.as_ref().filter(|report| report.incomplete) {
        let raw = report.text.trim();
        let old_summary = aish_llm::is_incomplete_summary(raw);
        let reason = if raw.is_empty() {
            "aish --exec stopped at its turn budget; the work is incomplete".to_string()
        } else if old_summary {
            // Older children sent only the summary line. Keep it intact
            // rather than nesting another budget tag around it.
            raw.to_string()
        } else {
            aish_llm::incomplete_summary(max_turns, raw)
        };
        let body = if old_summary {
            raw.to_string()
        } else {
            aish_llm::incomplete_body(raw).to_string()
        };
        record_output(output, ticket, &reason);
        return Ok(TurnOutcome {
            text: body,
            question: None,
            cancelled: false,
            failure: None,
            incomplete: Some(reason),
            conversation: None,
        });
    }
    // The turn succeeded when the child said so — through its `finished` frame,
    // or through a zero exit status for a child that never spoke the protocol.
    // A `finished` frame is the stronger fact: it exists even when the process
    // that delivered it is a launcher still running, which is exactly the case
    // that used to hang. A `Finished` channel ending with no report read yet is
    // the same fact observed a microsecond earlier, so it counts as success too.
    let succeeded = finished
        .as_ref()
        .map(|report| report.ok)
        .unwrap_or_else(|| {
            end == Some(ChannelEnd::Finished) || status.is_some_and(|status| status.success())
        });
    if succeeded {
        let text = finished
            .map(|report| report.text)
            .or_else(|| {
                // A child that exited 0 without a `finished` line still did the
                // work; its stdout went to the log, so the last non-empty lines
                // are its answer rather than a lost turn.
                log_tail
                    .iter()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .cloned()
            })
            .unwrap_or_default();
        if text.trim().is_empty() {
            // A success frame with no text is still a finished turn; the
            // executor treats empty text as "ended without an answer", so say
            // why here instead of letting the launcher's silence speak.
            let why = "aish --exec reported success without any text".to_string();
            record_output(output, ticket, &why);
            return Ok(TurnOutcome {
                text: String::new(),
                question: None,
                cancelled: false,
                failure: Some(why),
                incomplete: None,
                conversation: None,
            });
        }
        return Ok(TurnOutcome {
            text,
            question: None,
            cancelled: false,
            failure: None,
            incomplete: None,
            // Only a conversation that is still open may be handed back. The
            // worker is reachable exactly when the channel was left serving and
            // the child did not exit, so a one-shot child or a crashed one gets
            // `None` rather than a handle that would refuse every message.
            conversation: if keep_open && channel.connected() {
                Some(Arc::clone(worker) as Arc<dyn WorkerControl>)
            } else {
                None
            },
        });
    }
    // The child's own words come first: a `finished{ok:false}` frame said why,
    // and neither the launcher's exit status (which may be 0 for a wrapper) nor
    // a wrapper that outlived it may replace that with a guess.
    let reason = if let Some(report) = finished.as_ref().filter(|report| !report.ok) {
        match report.text.trim() {
            "" => "aish --exec reported failure without a reason".to_string(),
            text => text.to_string(),
        }
    } else {
        let why = match (status, end) {
            (Some(status), _) => format!("aish --exec exited {status}"),
            // A channel that closed without a frame is a child that died; the
            // exit status explains it better and is preferred above.
            (None, Some(ChannelEnd::Disconnected)) => {
                "aish --exec exited without reporting".to_string()
            }
            // No status and no protocol ending: the channel closed while the
            // child said nothing about how its turn went.
            (None, _) => "aish --exec reported failure without a reason".to_string(),
        };
        match log_tail
            .last()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
        {
            Some(last) => format!("{why}: {last}"),
            None => why,
        }
    };
    record_output(output, ticket, &reason);
    Ok(TurnOutcome {
        text: String::new(),
        question: None,
        cancelled: false,
        failure: Some(reason),
        incomplete: None,
        conversation: None,
    })
}

/// Stop a worker's launcher once its turn is over.
///
/// The process the supervisor spawned is usually the agent itself and has
/// already exited when its report is read. A wrapper that outlives it (`node`
/// shims, `npx`, a person's own alias) is given [`LAUNCHER_GRACE`] to finish on
/// its own, and is then killed with its whole group: the ticket is over, so
/// nothing it started may keep running. The handle is `None` when the turn
/// already reaped it, and a pid that may have been recycled is never signalled
/// by number alone — the group signal is sent only for a child this call still
/// observed as running.
fn stop_launcher(worker: &ExecWorker, launcher: Option<Child>) {
    let mut launcher = launcher;
    if launcher
        .as_mut()
        .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    {
        let grace = Instant::now() + LAUNCHER_GRACE;
        while Instant::now() < grace {
            let exited = !launcher
                .as_mut()
                .is_some_and(|child| matches!(child.try_wait(), Ok(None)));
            if exited {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    } else {
        return;
    }
    // Re-checked after the grace: a child that exited on its own must not be
    // signalled, because its pid may already belong to somebody else.
    if launcher
        .as_mut()
        .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    {
        aish_supervisor::process::kill_group(worker.pid());
        if let Some(child) = launcher.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The last few lines the child printed, for a failure's explanation.
fn read_log_tail(dir: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(dir.join(".aish-worker.log")) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .rev()
        .take(5)
        .map(str::to_string)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

// --- child side -------------------------------------------------------------

/// What a child did with its turn, for the CLI to turn into an exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildEnd {
    /// The turn finished and its text was sent to the host.
    Done(String),
    /// The worker needs a person; the question was sent and the turn ends.
    Asked(String),
    /// The turn hit its budget with the work unfinished. The reason says so,
    /// and the host was told the ending was incomplete.
    Incomplete(String),
    /// Nothing usable came out.
    Failed(String),
    /// The supervisor stopped the turn.
    Cancelled,
}

/// The tool slots a `--exec` worker turn runs with.
///
/// A child has no terminal, so PTY, vault and the question box stay empty: it
/// asks through `ask_supervisor` instead. The policy and memory slots are
/// filled from disk, because a worker must still refuse what the person's
/// policy forbids and must be able to record and recall memory.
///
/// Memory resolves through `MemoryManager::default_path`, which goes through
/// `ConfigLoader::config_dir`, so `AISH_CONFIG_DIR` applies and a sandbox never
/// reads the real profile. A file that cannot be opened degrades to "memory
/// unavailable" — the same best-effort behaviour the shell has — rather than
/// failing the turn. The scanner comes from the policy on disk so a secret the
/// model chose to remember is redacted both on the way in and on the way out.
fn worker_tool_slots() -> aish_tools::build::ToolSlots {
    let policy = aish_security::load_policy(None);
    let scanner = aish_security::SecurityManager::new(policy.clone())
        .secret_scanner()
        .clone();
    let memory: aish_memory::SharedMemoryManager = Arc::new(std::sync::Mutex::new(
        aish_memory::MemoryManager::new(aish_memory::MemoryManager::default_path()).ok(),
    ));
    aish_tools::build::ToolSlots {
        policy: Some(Arc::new(std::sync::Mutex::new(Some(policy)))),
        memory: Some(aish_tools::MemoryWiring {
            mm: memory,
            // A `--exec` child has no interactive session, so there is no
            // session UUID or host to stamp on an entry; both are optional
            // provenance.
            session_uuid: None,
            audit_host: None,
            scanner: Some(scanner),
        }),
        ..aish_tools::build::ToolSlots::default()
    }
}

/// Run one turn as a supervised worker child.
///
/// Called from `aish --exec` when the channel variable is present. Everything
/// this function decides is reported to the host before it returns: a question
/// becomes a `Question` line, a result a `Finished` line, and a stop is left as
/// the socket closing. The host never has to guess from an exit code alone.
pub fn run_child_turn(
    config: &ConfigModel,
    prompt: &str,
    dir: &Path,
    max_turns: u32,
    channel_path: &Path,
    ticket: &str,
) -> ChildEnd {
    run_child_turn_with(config, prompt, dir, max_turns, channel_path, ticket, false)
}

/// The person's mid-turn messages as the child receives them.
///
/// Pulled at each step of the child's own tool loop, which is the only place
/// that knows a step boundary. Empty between messages, so a step nobody
/// interrupted sends exactly what it would have sent without this source.
struct ChannelSteers {
    client: Arc<WorkerClient>,
}

impl aish_llm::StepNoticeSource for ChannelSteers {
    fn drain(&self) -> Vec<aish_llm::StepNotice> {
        self.client
            .try_steer()
            .into_iter()
            .map(|(id, text)| aish_llm::StepNotice::person_with_id(id, text))
            .collect()
    }

    /// A request that never reached the model did not deliver the message.
    ///
    /// The id was recorded when the step drained it; forget it before the turn
    /// reports `finished`, or the host would exclude it from recovery and the
    /// person's correction would be lost with the failed request.
    fn restore(&self, notices: Vec<aish_llm::StepNotice>) {
        let ids: Vec<String> = notices
            .iter()
            .filter_map(|notice| notice.raw_id().map(str::to_string))
            .collect();
        self.client.forget_steered(&ids);
    }
}

/// [`run_child_turn`], with a say over whether the child waits for follow-ups.
///
/// `converse` is explicit because the two shapes have different lifetimes: a
/// one-shot child must exit the moment it answers, or a host that never sends
/// another prompt leaves the process holding a worker slot. A conversing child
/// waits, which is what lets the hub's dialog continue a task instead of
/// starting a new one.
#[allow(clippy::too_many_arguments)]
pub fn run_child_turn_with(
    config: &ConfigModel,
    prompt: &str,
    dir: &Path,
    max_turns: u32,
    channel_path: &Path,
    ticket: &str,
    converse: bool,
) -> ChildEnd {
    use aish_llm::{PromptContext, ToolLoopConfig};
    use aish_supervisor::worker_channel::{CHANNEL_ENV, CONNECT_BUDGET};

    let _ = CHANNEL_ENV;
    let dialog_dir = match std::env::var_os(WORKER_STATE_DIR_ENV) {
        Some(value) => std::path::PathBuf::from(value),
        None => {
            // Never fall back to the project directory: a worker's dialog
            // belongs beside the ticket's scratch artifacts, and writing it
            // into the project tree would leak the conversation into a repo.
            let why = format!(
                "{WORKER_STATE_DIR_ENV} is not set; refusing to write the dialog into the project directory"
            );
            eprintln!("aish exec: {why}");
            return ChildEnd::Failed(why);
        }
    };
    let base = Arc::new(crate::llm_session_from_config(config));
    let cancel = aish_supervisor::runtime::CancelToken::new();
    let client = match WorkerClient::connect(channel_path, CONNECT_BUDGET, cancel.clone()) {
        Ok(client) => Arc::new(client),
        Err(err) => {
            eprintln!("aish exec: cannot reach the supervisor channel: {err}");
            return ChildEnd::Failed(format!("channel connect failed: {err}"));
        }
    };
    if let Err(err) = client.ready(ticket) {
        eprintln!("aish exec: channel handshake failed: {err}");
        return ChildEnd::Failed(format!("channel handshake failed: {err}"));
    }

    // The child's own session: the same provider and window the supervisor
    // configured, with the worker tool set and no terminal-only tools.
    let mut session = base.create_subsession();
    let slots = worker_tool_slots();
    for tool in
        aish_tools::build::build_tools(config, &slots, aish_tools::build::ToolProfile::Worker)
    {
        session.register_tool(tool);
    }
    // A person's correction travels over the channel and is handed to the
    // session at its next step; the loop, not this file, picks the moment.
    session.set_step_notice_source(Arc::new(ChannelSteers {
        client: Arc::clone(&client),
    }));

    // Confirmation: the host owns the policy, so the child only transports the
    // question. A missing answer is a refusal — for every tier.
    let approval_timeout = config.supervisor.stall_timeout();
    let request_client = Arc::clone(&client);
    session.set_confirmation_callback(Arc::new(move |ctx| {
        use aish_llm::ApprovalChoice;
        let request = crate::approval_request_for(ctx);
        match request_client.request_approval(&request, approval_timeout) {
            aish_supervisor::decision::ApprovalOutcome::Approved => ApprovalChoice::Once,
            aish_supervisor::decision::ApprovalOutcome::Denied => ApprovalChoice::Deny,
        }
    }));

    // Live feedback: the SESSIONS column and the output window are built from
    // these, not from the final text.
    let event_client = Arc::clone(&client);
    let window = base.context_window_tokens();
    // Streaming text is batched here, in the child, before it reaches the
    // wire: a delta per token would be hundreds of lines a second for text the
    // panel renders once. The batching policy lives in `crate::blocks`, so the
    // in-process worker groups its deltas identically.
    let stream = Arc::new(parking_lot::Mutex::new(crate::blocks::BlockStream::new()));
    session.set_event_callback(Arc::new(move |event| {
        use aish_core::LlmEventType;
        match event.event_type {
            LlmEventType::ToolExecutionStart => {
                let name = event
                    .data
                    .get("tool_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                let target = event
                    .data
                    .get("tool_args")
                    .map(child_tool_target)
                    .unwrap_or_default();
                let _ = event_client.tool_start(name, &target, event.timestamp as u64);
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
                let _ = event_client.tool_end(name, ok);
            }
            LlmEventType::GenerationStart => {
                if let Some(estimate) = event.data.get("prompt_estimate").and_then(|v| v.as_u64()) {
                    let _ = event_client.context(crate::ctx_percent(estimate, window));
                }
            }
            _ => {}
        }
        // The structured transcript: deltas are coalesced, tool boundaries
        // close the open block and open a card of their own.
        {
            let actions = {
                let mut stream = stream.lock();
                crate::blocks::apply_event(&mut stream, &event, Instant::now())
            };
            for action in actions {
                match action {
                    crate::blocks::BlockAction::Delta(payload) => {
                        let _ = event_client.delta(payload.kind, payload.replace, &payload.text);
                    }
                    crate::blocks::BlockAction::Block(block) => {
                        let _ = event_client.block(&block);
                    }
                }
            }
        }
        if let Some(line) = crate::worker_event_line(&event) {
            let _ = event_client.log(&line);
        }
        None
    }));

    // A worker's only way to reach a person: the question is sent to the host
    // and the turn ends, so the answer arrives as the next turn's input.
    let questions = aish_tools::ask_supervisor::QuestionSink::new();
    session.register_shared_tool(aish_tools::ask_supervisor::AskSupervisorTool::shared(
        questions.clone(),
    ));

    // Bridge the host's stop into the session: the model stream, the bash tool
    // and the Python tool all watch the session token. A listener rather than a
    // thread polling every 100 ms, for the same reason the host side uses one:
    // the child must stop when it is told, not at its next tick.
    let session_cancel = session.cancellation_token_arc();
    let channel_cancel = client.cancel_token();
    if channel_cancel.is_cancelled() {
        session_cancel.cancel();
    } else {
        let session_cancel = std::sync::Arc::clone(&session_cancel);
        channel_cancel.on_cancel(std::sync::Arc::new(move || session_cancel.cancel()));
    }

    // The ticket's standing rules: the person's preferences and the
    // environment facts a worker's task may depend on. Read here, in the child,
    // because this process is the worker — the in-process path injects the same
    // block from the same file, so a ticket behaves the same whichever rung ran
    // it. Opened through `ConfigLoader::config_dir`, so `AISH_CONFIG_DIR`
    // applies and a sandbox never reads the real profile. A missing or
    // unreadable store simply means "no standing rules", never a failed turn.
    let memory = {
        let scanner = aish_security::load_policy(None);
        let scanner = aish_security::SecurityManager::new(scanner);
        aish_supervisor::memory::SupervisorMemory::open(
            &aish_config::ConfigLoader::config_dir(),
            scanner.secret_scanner().clone(),
        )
        .ok()
        .map(|store| store.worker_block(aish_supervisor::memory::WORKER_BLOCK_BYTES))
        .unwrap_or_default()
    };

    let loop_config = ToolLoopConfig {
        max_turns,
        // An empty *present* system message: the prompt assembly only emits the
        // system turn when it is `Some`, and that turn carries the tool
        // appendix. `None` leaves the model inventing its own envelope. The
        // worker contract is the base the appendix is merged onto, with the
        // person's standing rules after it — the same composition the
        // in-process rung uses, from the same constant.
        system_message: Some(aish_supervisor::card::worker_system_message(&memory)),
        prompt_context: PromptContext::MainChat,
        // The host paints blocks from the channel as they arrive: a long
        // model call shows reasoning and prose instead of a silent spinner.
        // A dead stream is retried once without streaming inside the loop, so
        // the turn's result does not depend on this.
        stream: true,
        ..ToolLoopConfig::default()
    };
    let user = crate::worker_user_message(prompt, Some(dir));

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            let why = format!("no runtime: {err}");
            let _ = client.finished(false, &why, false);
            return ChildEnd::Failed(why);
        }
    };
    // Every turn so far, replayed as context for the next one. `run_tool_loop`
    // builds its message list from scratch on each call, so a follow-up without
    // this would answer as if the first turn never happened — the model would
    // see a new question with no history behind it.
    let mut history: Vec<aish_llm::ChatMessage> = Vec::new();
    // A resumed worker starts from the conversation on disk, so a process that
    // ended — a stop, the idle timeout, a restart — does not cost the person
    // everything the worker already learned. Only the text turns are replayed:
    // the tool calls of a past turn are not something this model can re-execute,
    // and replaying them as prose would tell it work happened that did not.
    let dialog = crate::dialog::Dialog::in_dir(&dialog_dir);
    // A conversation on disk outlives the process, is replayed into every later
    // turn, and sits in a directory an earlier agent on the same ticket may
    // read. A token the person pasted or a worker quoted is redacted before it
    // is written, the same way the board's own transcript redacts its turns.
    let scanner = aish_security::SecurityManager::new(aish_security::load_policy(None))
        .secret_scanner()
        .clone();
    // What the person said for this turn, recorded with the answer it produced.
    let mut first_user_text = prompt.to_string();
    for turn in dialog.read() {
        let message = match turn.role.as_str() {
            "user" => aish_llm::ChatMessage::user(turn.text),
            _ => aish_llm::ChatMessage::assistant(turn.text),
        };
        history.push(message);
    }
    let mut next = user;
    // What the conversation ended with, once a turn is genuinely over.
    let ending: ChildEnd = loop {
        let outcome = runtime.block_on(aish_llm::agents::run_tool_loop_until_done(
            &session,
            &next,
            &history,
            &loop_config,
        ));

        if client.cancelled() {
            let _ = client.finished(false, "stopped by the person", false);
            break ChildEnd::Cancelled;
        }
        if let Some(question) = questions.take() {
            // A question ends the turn: the answer has to reach the worker as
            // the next turn's input, which is the host's job, not a reply here.
            let _ = client.question(&question);
            break ChildEnd::Asked(question);
        }
        // The loop that ran out of budget did not finish the task. Its text is
        // the last progress line, and handing that back as the answer (which
        // the old shape did, because the text was non-empty) is how a half-done
        // ticket reached the board marked `ready`. The host is told which it
        // is; the CLI exits non-zero for the same reason, so the standalone
        // `--exec` caller cannot mistake it for a result either.
        if outcome.status == aish_llm::LoopStatus::Incomplete {
            let why = aish_llm::incomplete_summary(max_turns, &outcome.text);
            // Send the worker's own closing report, not just the 160-char
            // summary. The host builds the result card and the reviewer's
            // bounded report from this text; dropping it here was why a
            // budget stop reached review with only its last line.
            let _ = client.finished(false, &outcome.text, true);
            break ChildEnd::Incomplete(why);
        }
        if outcome.text.trim().is_empty() {
            let why = format!("worker ended with {:?}", outcome.status);
            let _ = client.finished(false, &why, false);
            break ChildEnd::Failed(why);
        }
        if crate::looks_like_unescaped_tool_call(&outcome.text) {
            let why =
                "the model returned an unexecuted tool call instead of running it".to_string();
            let _ = client.finished(false, &why, false);
            break ChildEnd::Failed(why);
        }

        // This turn is an answer. Report it, then wait: the person may have
        // more to say, and a worker that exits here would make the hub's dialog
        // a transcript instead of a conversation.
        let _ = client.finished(true, &outcome.text, false);
        // Persist the exchange before anything can end the process, so a worker
        // that is stopped or times out can be resumed with its memory intact.
        dialog.append(&crate::dialog::Turn::user(
            aish_security::secret::redact_secrets(&first_user_text, &scanner),
        ));
        dialog.append(&crate::dialog::Turn::assistant(
            aish_security::secret::redact_secrets(&outcome.text, &scanner),
        ));
        history.push(next);
        history.extend(outcome.new_messages);

        if !converse {
            break ChildEnd::Done(outcome.text);
        }
        // Wait for the person. The wait is short and repeated: a host that is
        // alive but silent keeps the conversation open, while one that went away
        // ends it — the reader thread's exit closes the prompt channel, so a
        // dead socket wakes this at once instead of stranding the process.
        let text = loop {
            if client.cancelled() {
                break None;
            }
            match client.next_prompt(PROMPT_WAIT) {
                Some(text) => break Some(text),
                None if !client.host_alive() => break None,
                None => continue,
            }
        };
        let Some(text) = text else {
            break ChildEnd::Done(outcome.text);
        };
        if text.trim().is_empty() {
            break ChildEnd::Done(outcome.text);
        }
        first_user_text = text.clone();
        next = aish_llm::ChatMessage::user(text);
    };
    ending
}

/// The one-line target of a tool call, from its raw arguments.
///
/// The child sends the same summary the in-process worker's session row shows,
/// so both kinds of worker produce rows a person reads the same way.
pub fn child_tool_target(args: &serde_json::Value) -> String {
    use serde_json::Value;
    match args {
        Value::Object(map) => {
            if let Some(command) = map.get("command").and_then(|v| v.as_str()) {
                return crate::summarize(command);
            }
            if let Some(path) = map.get("path").and_then(|v| v.as_str()) {
                return crate::summarize(path);
            }
            if let Some(pattern) = map.get("pattern").and_then(|v| v.as_str()) {
                return crate::summarize(pattern);
            }
            crate::args_summary(args)
        }
        other => crate::summarize(&other.to_string()),
    }
}

/// Whether a process worker can run on this machine.
///
/// Both halves must exist: a binary that owns `--exec`, and a directory to run
/// in. A ticket with no work root has nowhere to put its files and no place for
/// the child's log, so it stays in-process rather than starting a child that
/// can only fail.
pub fn process_worker_available(program: Option<&Path>, work_root: Option<&Path>) -> bool {
    program.is_some_and(|path| path.is_file()) && work_root.is_some()
}

/// A per-ticket registry of running children.
///
/// The executor keeps one so a `WorkerControl` can be handed to a session
/// registry (or a test) without exposing the process machinery. Entries are
/// removed when their turn returns.
#[derive(Clone, Default)]
pub struct ExecWorkerTable {
    inner: Arc<Mutex<HashMap<String, Arc<ExecWorker>>>>,
}

impl ExecWorkerTable {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the worker for `ticket`.
    pub fn insert(&self, ticket: &str, worker: Arc<ExecWorker>) {
        self.inner.lock().insert(ticket.to_string(), worker);
    }

    /// Remove and hand back the worker for `ticket`.
    pub fn take(&self, ticket: &str) -> Option<Arc<ExecWorker>> {
        self.inner.lock().remove(ticket)
    }

    /// The worker for `ticket`, as the supervisor's control handle.
    pub fn control(&self, ticket: &str) -> Option<Arc<dyn WorkerControl>> {
        self.inner
            .lock()
            .get(ticket)
            .map(|worker| Arc::clone(worker) as Arc<dyn WorkerControl>)
    }

    /// How many children are live.
    pub fn len(&self) -> usize {
        self.inner.lock().len()
    }

    /// Whether no child is running.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Stop and drop every recorded worker.
    pub fn cancel_all(&self) {
        let workers: Vec<Arc<ExecWorker>> = self.inner.lock().drain().map(|(_, w)| w).collect();
        for worker in workers {
            worker.cancel_and_reap();
        }
    }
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

/// A no-op host for tests that only exercise transport.
pub struct NullHost;

impl WorkerHost for NullHost {
    fn decide(
        &self,
        _request: &aish_supervisor::decision::ApprovalRequest,
    ) -> aish_supervisor::decision::ApprovalOutcome {
        aish_supervisor::decision::ApprovalOutcome::Denied
    }
    fn question(&self, _text: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use aish_llm::Tool;
    use aish_supervisor::decision::{ApprovalOutcome, ApprovalRequest, RiskTier};

    fn stub_program(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("aish-stub");
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A table plus an open turn for `ticket`, the pair every session write in
    /// a turn needs.
    fn turn_for(
        table: &aish_supervisor::session::SessionTable,
        ticket: &str,
    ) -> aish_supervisor::session::TurnToken {
        let generations = aish_supervisor::session::new_generations();
        aish_supervisor::session::turn(&generations, table, ticket)
    }

    fn gate_for(turn: aish_supervisor::session::TurnToken) -> Arc<crate::ApprovalGate> {
        Arc::new(crate::ApprovalGate::new(
            turn,
            None,
            aish_supervisor::decision::AutonomyMode::Ask,
            None,
            None,
        ))
    }

    fn wait_for_exit(worker: &ExecWorker, budget: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if let Some(child) = worker.child.lock().as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    return Some(status);
                }
            } else {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    /// Wait for a file the child writes, so a test can observe that it got far
    /// enough to act on what it was sent.
    fn wait_for_file(path: impl AsRef<Path>, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if path.as_ref().exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// A temp config tree with the environment pointed at it.
    ///
    /// `worker_tool_slots` reads the security policy and opens `MEMORY.md` at
    /// paths resolved from the environment, so a test that ran against the
    /// developer's real profile would seed it. The guard restores the previous
    /// values on drop; the lock is process-global because the environment is.
    struct ConfigSandbox {
        root: tempfile::TempDir,
        previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl ConfigSandbox {
        fn new() -> Self {
            let root = tempfile::tempdir().expect("tempdir");
            let config_dir = root.path().join("config/aish");
            std::fs::create_dir_all(&config_dir).expect("config dir");
            let previous = ["AISH_CONFIG_DIR", "XDG_CONFIG_HOME", "HOME"]
                .into_iter()
                .map(|key| (key, std::env::var_os(key)))
                .collect();
            std::env::set_var("AISH_CONFIG_DIR", &config_dir);
            std::env::set_var("XDG_CONFIG_HOME", root.path().join("config"));
            std::env::set_var("HOME", root.path());
            Self { root, previous }
        }

        fn config_dir(&self) -> PathBuf {
            self.root.path().join("config/aish")
        }
    }

    impl Drop for ConfigSandbox {
        fn drop(&mut self) {
            for (key, value) in self.previous.drain(..) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    /// Serializes tests that mutate the process-global environment.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Restores one environment variable when the test ends.
    struct EnvVarGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, previous }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn worker_user_message_separates_environment_and_task() {
        let message = crate::worker_user_message("do it", Some(std::path::Path::new("/tmp/work")));
        let parts = match message.content.as_ref().expect("content") {
            aish_llm::MessageContent::Blocks(parts) => parts,
            other => panic!("expected parts, got {other:?}"),
        };
        assert_eq!(parts.len(), 2, "environment and task are distinct parts");
        let environment = match &parts[0] {
            aish_llm::ContentBlock::Text { text } => text,
            other => panic!("expected text environment, got {other:?}"),
        };
        let task = match &parts[1] {
            aish_llm::ContentBlock::Text { text } => text,
            other => panic!("expected text task, got {other:?}"),
        };
        assert!(environment.contains("/tmp/work"), "{environment}");
        assert!(task.contains("do it"), "{task}");

        let message = crate::worker_user_message("do it", None);
        let parts = match message.content.as_ref().expect("content") {
            aish_llm::MessageContent::Blocks(parts) => parts,
            other => panic!("expected parts, got {other:?}"),
        };
        assert_eq!(parts.len(), 1, "no directory means no environment part");
    }

    /// A `--exec` child is a supervisor worker with no terminal: it must get the
    /// memory tool (records and recalls through the same `MEMORY.md` the shell
    /// uses) and must not get the terminal question box.
    #[test]
    fn exec_worker_slots_wire_memory_and_skip_the_terminal_question_box() {
        let _guard = env_lock();
        let sandbox = ConfigSandbox::new();
        let config = aish_config::ConfigModel::default();
        let slots = worker_tool_slots();
        let tools =
            aish_tools::build::build_tools(&config, &slots, aish_tools::build::ToolProfile::Worker);
        let names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();
        assert!(
            names.contains(&"memory"),
            "an exec worker must be able to record and recall memory: {names:?}"
        );
        assert!(
            !names.contains(&"ask_user"),
            "a worker has no terminal: {names:?}"
        );
        // Opening the manager creates the file with just a header. Its presence
        // under the sandbox proves the path came from `AISH_CONFIG_DIR` and
        // that the wiring did open a store rather than silently degrade.
        assert!(
            sandbox.config_dir().join("MEMORY.md").is_file(),
            "memory must resolve inside the configured directory"
        );
    }

    /// The wiring is not just a name: a stored fact round-trips through the
    /// same store the shell writes, which is what makes a worker's memory
    /// durable across tickets.
    #[test]
    fn exec_worker_memory_round_trips_through_the_shared_store() {
        let _guard = env_lock();
        let _sandbox = ConfigSandbox::new();
        let slots = worker_tool_slots();
        let wiring = slots.memory.expect("memory slot is wired");
        let tool = aish_tools::MemoryTool::wire(wiring);
        let stored = tool.execute(serde_json::json!({
            "action": "store",
            "content": "deploys go through the staging pipeline",
        }));
        assert!(stored.ok, "{}", stored.output);

        let found = tool.execute(serde_json::json!({
            "action": "search",
            "query": "staging",
        }));
        assert!(found.ok);
        assert!(
            found
                .output
                .contains("deploys go through the staging pipeline"),
            "{}",
            found.output
        );
    }

    #[test]
    fn the_child_receives_its_ticket_and_a_live_channel() {
        // A stub worker proves the contract the real binary is written against:
        // the channel path and the ticket are in the environment, its working
        // directory is the ticket's, and the ticket is *not* on argv (an extra
        // flag is one more thing a repackaged binary can reject with a clap
        // error, and the environment already carries it).
        let tmp = tempfile::tempdir().unwrap();
        let program = stub_program(
            tmp.path(),
            // Absolute paths: the stub is shell, so a relative redirect would
            // depend on the child's working directory being the temp dir.
            &format!(
                "#!/bin/sh\n\
                 printf '%s' \"$AISH_WORKER_CHANNEL\" > '{}/channel.txt'\n\
                 printf '%s' \"$AISH_WORKER_TICKET\" > '{}/ticket.txt'\n\
                 printf '%s' \"$*\" > '{}/argv.txt'\n\
                 pwd -P > '{}/cwd.txt'\n\
                 exit 0\n",
                tmp.path().display(),
                tmp.path().display(),
                tmp.path().display(),
                tmp.path().display()
            ),
        );
        let (worker, channel) = spawn_exec_worker(
            &program,
            "tk-1",
            "do it",
            tmp.path(),
            None,
            crate::WORKER_MAX_TURNS,
            false,
        )
        .unwrap();
        assert!(
            wait_for_exit(&worker, Duration::from_secs(10)).is_some(),
            "the stub exits"
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("channel.txt")).unwrap(),
            channel.path().display().to_string()
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("ticket.txt")).unwrap(),
            "tk-1"
        );
        let cwd = std::fs::read_to_string(tmp.path().join("cwd.txt")).unwrap();
        assert_eq!(
            std::fs::canonicalize(cwd.trim()).unwrap(),
            std::fs::canonicalize(tmp.path()).unwrap(),
            "without a named workdir the child runs in its scratch directory"
        );
        let argv = std::fs::read_to_string(tmp.path().join("argv.txt")).unwrap();
        assert!(argv.contains("--exec"), "{argv}");
        let expected_cwd = std::fs::canonicalize(tmp.path()).unwrap();
        assert!(
            argv.contains(&format!("--exec-cwd {}", expected_cwd.display())),
            "the fallback cwd is forwarded as an absolute --exec-cwd: {argv}"
        );
        // The turn budget is forwarded: the child is a separate process, so
        // `supervisor.max_turns` only reaches it as argv.
        assert!(
            argv.contains(&format!("--exec-turns {}", crate::WORKER_MAX_TURNS)),
            "the budget must ride on argv: {argv}"
        );
        assert!(
            !argv.contains(TICKET_FLAG),
            "the ticket must not ride on argv: {argv}"
        );
        assert!(
            !argv.contains("tk-1"),
            "the ticket must not ride on argv: {argv}"
        );
        channel.close();
    }

    #[test]
    fn a_named_workdir_is_the_childs_cwd_while_the_log_stays_in_scratch() {
        let tmp = tempfile::tempdir().unwrap();
        let scratch = tmp.path().join("scratch");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let cwd_file = tmp.path().join("cwd.txt");
        let argv_file = tmp.path().join("argv.txt");
        let program = stub_program(
            tmp.path(),
            &format!(
                "#!/bin/sh\n\
                 pwd -P > '{}'\n\
                 printf '%s' \"$*\" > '{}'\n\
                 exit 0\n",
                cwd_file.display(),
                argv_file.display()
            ),
        );
        let (worker, channel) = spawn_exec_worker(
            &program,
            "tk-1",
            "do it",
            &scratch,
            Some(&project),
            crate::WORKER_MAX_TURNS,
            false,
        )
        .unwrap();
        assert!(
            wait_for_exit(&worker, Duration::from_secs(10)).is_some(),
            "the stub exits"
        );
        let cwd = std::fs::read_to_string(&cwd_file).unwrap();
        assert_eq!(
            std::fs::canonicalize(cwd.trim()).unwrap(),
            std::fs::canonicalize(&project).unwrap(),
            "the child runs in the named project directory"
        );
        let argv = std::fs::read_to_string(&argv_file).unwrap();
        let expected_project = std::fs::canonicalize(&project).unwrap();
        assert!(
            argv.contains(&format!("--exec-cwd {}", expected_project.display())),
            "the effective project directory is forwarded as an absolute --exec-cwd: {argv}"
        );
        assert!(
            scratch.join(".aish-worker.log").exists(),
            "the worker log stays in the ticket scratch directory"
        );
        assert!(
            !project.join(".aish-worker.log").exists(),
            "the project directory must not receive worker bookkeeping"
        );
        channel.close();
    }

    #[test]
    fn a_process_turn_reports_the_childs_text_and_strips_its_log() {
        let tmp = tempfile::tempdir().unwrap();
        // A worker that speaks the protocol: it connects, says finished, exits.
        let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(b'{\"kind\":\"tool_start\",\"name\":\"bash\",\"target\":\"ls\",\"at\":1}\\n')\n\
             s.sendall(b'{\"kind\":\"tool_end\",\"name\":\"bash\",\"ok\":true}\\n')\n\
             s.sendall(b'{\"kind\":\"context\",\"percent\":12}\\n')\n\
             s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"all done\"}).encode()+b'\\n')\n\
             sys.exit(0)\n",
        );
        let sessions = aish_supervisor::session::new_table();
        let token = turn_for(&sessions, "tk-1");
        let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
        let outcome = run_process_turn(ProcessTurn {
            program: &program,
            ticket: "tk-1",
            prompt: "do it",
            dir: tmp.path(),
            work_dir: None,
            max_turns: crate::WORKER_MAX_TURNS,
            gate: gate_for(token.clone()),
            token,
            output: Arc::clone(&output),
            blocks: None,
            cancel: &aish_supervisor::runtime::CancelToken::new(),
            on_spawn: None,
            converse: false,
        })
        .expect("turn runs");
        assert_eq!(outcome.failure, None);
        assert_eq!(outcome.text, "all done");
        assert!(!tmp.path().join(".aish-worker.log").exists());
        let row = sessions.lock().get("tk-1").cloned().expect("row");
        assert_eq!(row.ctx_percent, 12);
        assert_eq!(row.tools.last().map(|t| t.name.as_str()), Some("bash"));
        assert_eq!(row.tools.last().and_then(|t| t.ok), Some(true));
        assert!(output.lock().get("tk-1").is_some());
    }

    #[test]
    fn a_process_turn_runs_in_the_named_workdir_and_cleans_the_scratch_log() {
        let tmp = tempfile::tempdir().unwrap();
        let scratch = tmp.path().join("scratch");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let cwd_file = tmp.path().join("cwd.txt");
        let log_file = tmp.path().join("log.txt");
        let scratch_log = scratch.join(".aish-worker.log");
        let program = stub_program(
            tmp.path(),
            &format!(
                "#!/usr/bin/env python3\n\
                 import json, os, socket, sys\n\
                 open({cwd:?}, 'w').write(os.getcwd())\n\
                 open({log:?}, 'w').write('yes' if os.path.exists({scratch_log:?}) else 'no')\n\
                 s = socket.socket(socket.AF_UNIX)\n\
                 s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
                 s.sendall(b'{{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}}\\n')\n\
                 s.sendall(json.dumps({{\"kind\":\"finished\",\"ok\":True,\"text\":\"project done\"}}).encode()+b'\\n')\n\
                 sys.exit(0)\n",
                cwd = cwd_file.display().to_string(),
                log = log_file.display().to_string(),
                scratch_log = scratch_log.display().to_string(),
            ),
        );
        let sessions = aish_supervisor::session::new_table();
        let token = turn_for(&sessions, "tk-1");
        let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
        let outcome = run_process_turn(ProcessTurn {
            program: &program,
            ticket: "tk-1",
            prompt: "do it",
            dir: &scratch,
            work_dir: Some(&project),
            max_turns: crate::WORKER_MAX_TURNS,
            gate: gate_for(token.clone()),
            token,
            output: Arc::clone(&output),
            blocks: None,
            cancel: &aish_supervisor::runtime::CancelToken::new(),
            on_spawn: None,
            converse: false,
        })
        .expect("turn runs");
        assert_eq!(outcome.text, "project done");
        let cwd = std::fs::read_to_string(&cwd_file).unwrap();
        assert_eq!(
            std::fs::canonicalize(cwd.trim()).unwrap(),
            std::fs::canonicalize(&project).unwrap(),
            "the child runs in the named project directory"
        );
        assert_eq!(
            std::fs::read_to_string(&log_file).unwrap(),
            "yes",
            "the worker log is created in the ticket scratch directory while the child runs"
        );
        assert!(
            !scratch_log.exists(),
            "the scratch log is cleaned up once the turn ends"
        );
        assert!(
            !project.join(".aish-worker.log").exists(),
            "the project directory must not receive worker bookkeeping"
        );
    }

    /// A conversing child answers, waits, and answers again in the same session.
    ///
    /// The stub speaks the protocol the way a real child does: report a turn,
    /// read a `prompt` command off the socket, report the next turn. That second
    /// report is the point — a one-shot child would have exited after the first,
    /// and the hub's dialog would be a transcript.
    ///
    /// The follow-up goes through the handle the outcome hands back, which is
    /// the path the panel uses: the caller owns the conversation, not this
    /// function.
    #[test]
    fn a_conversing_child_answers_a_follow_up_in_the_same_session() {
        let tmp = tempfile::tempdir().unwrap();
        let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             f = s.makefile('rwb')\n\
             f.write(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             f.write(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"first\"}).encode()+b'\\n')\n\
             f.flush()\n\
             # Wait for the person's follow-up, then answer it.\n\
             cmd = json.loads(f.readline())\n\
             assert cmd['kind'] == 'prompt', cmd\n\
             open(os.path.join(os.getcwd(), 'saw.txt'), 'w').write(cmd['text'])\n\
             f.write(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"second\"}).encode()+b'\\n')\n\
             f.flush()\n\
             sys.exit(0)\n",
        );
        let sessions = aish_supervisor::session::new_table();
        let token = turn_for(&sessions, "tk-1");
        let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
        let outcome = run_process_turn(ProcessTurn {
            program: &program,
            ticket: "tk-1",
            prompt: "do it",
            dir: tmp.path(),
            work_dir: None,
            max_turns: crate::WORKER_MAX_TURNS,
            gate: gate_for(token.clone()),
            token,
            output: Arc::clone(&output),
            blocks: None,
            cancel: &aish_supervisor::runtime::CancelToken::new(),
            on_spawn: None,
            converse: true,
        })
        .expect("turn runs");
        assert_eq!(outcome.text, "first", "the first turn's answer");
        let conversation = outcome
            .conversation
            .expect("a conversing child hands its handle back");

        // The first turn is reported; now say something more.
        assert!(
            conversation.prompt("and now this"),
            "the follow-up reached the child"
        );
        // The child answers the follow-up in the same session.
        assert!(
            wait_for_file(tmp.path().join("saw.txt"), Duration::from_secs(10)),
            "the child read the follow-up"
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("saw.txt")).unwrap(),
            "and now this",
            "the child read the follow-up verbatim"
        );
        conversation.cancel();
    }

    /// A one-shot child does not wait: the default is still one turn and exit.
    #[test]
    fn a_one_shot_child_exits_without_waiting_for_a_follow_up() {
        let tmp = tempfile::tempdir().unwrap();
        // The stub would block forever on a `prompt` read; a one-shot child must
        // exit before it ever gets there, so this test finishing is the proof.
        let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             f = s.makefile('rwb')\n\
             f.write(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             f.write(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"done\"}).encode()+b'\\n')\n\
             f.flush()\n\
             f.readline()\n\
             sys.exit(0)\n",
        );
        let sessions = aish_supervisor::session::new_table();
        let token = turn_for(&sessions, "tk-1");
        let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
        let outcome = run_process_turn(ProcessTurn {
            program: &program,
            ticket: "tk-1",
            prompt: "do it",
            dir: tmp.path(),
            work_dir: None,
            max_turns: crate::WORKER_MAX_TURNS,
            gate: gate_for(token.clone()),
            token,
            output: Arc::clone(&output),
            blocks: None,
            cancel: &aish_supervisor::runtime::CancelToken::new(),
            on_spawn: None,
            converse: false,
        })
        .expect("turn runs");
        assert_eq!(outcome.text, "done");
    }

    #[test]
    fn a_childs_block_and_delta_lines_land_in_the_shared_ring() {
        // The host half of the block channel: what the child sends as `block`
        // and `delta` must end up in the ticket's transcript, with the delta's
        // `replace` extending the last block instead of appending.
        let tmp = tempfile::tempdir().unwrap();
        let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(b'{\"kind\":\"delta\",\"block_kind\":{\"kind\":\"thinking\"},\"replace\":false,\"text\":\"hmm\"}\\n')\n\
             s.sendall(b'{\"kind\":\"delta\",\"block_kind\":{\"kind\":\"thinking\"},\"replace\":true,\"text\":\"hmm, more\"}\\n')\n\
             s.sendall(b'{\"kind\":\"block\",\"block\":{\"kind\":\"tool_call\",\"tool\":\"bash\",\"text\":\"ls -la\"}}\\n')\n\
             s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"all done\"}).encode()+b'\\n')\n\
             sys.exit(0)\n",
        );
        let sessions = aish_supervisor::session::new_table();
        let token = turn_for(&sessions, "tk-1");
        let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
        let blocks: aish_core::WorkerBlocks = Arc::new(parking_lot::Mutex::new(Default::default()));
        let outcome = run_process_turn(ProcessTurn {
            program: &program,
            ticket: "tk-1",
            prompt: "do it",
            dir: tmp.path(),
            work_dir: None,
            max_turns: crate::WORKER_MAX_TURNS,
            gate: gate_for(token.clone()),
            token,
            output: Arc::clone(&output),
            blocks: Some(Arc::clone(&blocks)),
            cancel: &aish_supervisor::runtime::CancelToken::new(),
            on_spawn: None,
            converse: false,
        })
        .expect("turn runs");
        assert_eq!(outcome.text, "all done");
        let guard = blocks.lock();
        let ring = guard.get("tk-1").expect("the ticket has a transcript");
        assert_eq!(ring.len(), 2, "{ring:?}");
        assert_eq!(ring[0].kind, aish_core::BlockKind::Thinking);
        assert_eq!(ring[0].text, "hmm, more", "replace extends in place");
        assert_eq!(ring[1].kind, aish_core::BlockKind::ToolCall);
        assert_eq!(ring[1].tool, "bash");
        assert_eq!(ring[1].text, "ls -la");
    }

    #[test]
    fn a_child_that_exhausted_its_turn_budget_reports_incomplete_not_done() {
        // The reported defect: a worker that ran out of model turns printed its
        // last progress line and was recorded as a finished answer, so a
        // half-done ticket reached the board marked `ready`. The host must see
        // the ending as unfinished, with the child's own words as the reason.
        let tmp = tempfile::tempdir().unwrap();
        let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":False,\"incomplete\":True,\"text\":\"[incomplete: max turns reached]\\nresult: crate 3 ported\\nopen: docs update\"}).encode()+b'\\n')\n\
             sys.exit(5)\n",
        );
        let sessions = aish_supervisor::session::new_table();
        let token = turn_for(&sessions, "tk-1");
        let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
        let outcome = run_process_turn(ProcessTurn {
            program: &program,
            ticket: "tk-1",
            prompt: "do it",
            dir: tmp.path(),
            work_dir: None,
            max_turns: crate::WORKER_MAX_TURNS,
            gate: gate_for(token.clone()),
            token,
            output: Arc::clone(&output),
            blocks: None,
            cancel: &aish_supervisor::runtime::CancelToken::new(),
            on_spawn: None,
            converse: false,
        })
        .expect("turn runs");
        assert_eq!(
            outcome.failure, None,
            "an exhausted budget is not a failure"
        );
        assert!(
            outcome.text.contains("crate 3 ported") && outcome.text.contains("docs update"),
            "the full closing report must survive for the result card: {outcome:?}"
        );
        let reason = outcome.incomplete.expect("reported as incomplete");
        assert!(aish_llm::is_incomplete_summary(&reason), "{reason}");
        assert!(reason.contains("crate 3"), "{reason}");
        assert!(
            !reason.contains('\n'),
            "the board summary is one line: {reason}"
        );
        // The window still shows what the worker said, for the person reading it.
        let window = output.lock();
        let lines = window.get("tk-1").cloned().unwrap_or_default();
        assert!(
            lines.iter().any(|line| line.contains("crate 3")),
            "{lines:?}"
        );
    }

    #[test]
    fn a_finished_line_without_the_flag_is_still_a_result() {
        // Older children do not send `incomplete`; the field defaults to false,
        // so a repackaged or downgraded binary keeps working.
        let tmp = tempfile::tempdir().unwrap();
        let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(b'{\"kind\":\"finished\",\"ok\":true,\"text\":\"legacy answer\"}\\n')\n\
             sys.exit(0)\n",
        );
        let sessions = aish_supervisor::session::new_table();
        let token = turn_for(&sessions, "tk-1");
        let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
        let outcome = run_process_turn(ProcessTurn {
            program: &program,
            ticket: "tk-1",
            prompt: "do it",
            dir: tmp.path(),
            work_dir: None,
            max_turns: crate::WORKER_MAX_TURNS,
            gate: gate_for(token.clone()),
            token,
            output,
            blocks: None,
            cancel: &aish_supervisor::runtime::CancelToken::new(),
            on_spawn: None,
            converse: false,
        })
        .expect("turn runs");
        assert_eq!(outcome.text, "legacy answer");
        assert!(outcome.incomplete.is_none(), "{outcome:?}");
    }

    #[test]
    fn an_approval_request_from_the_child_is_answered_by_the_host_policy() {
        // The child asks over the channel; with no sink and autonomy `ask`, the
        // gate refuses. This is the path that keeps a daemon worker from
        // running HIGH commands with nobody at the keyboard.
        let tmp = tempfile::tempdir().unwrap();
        let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys, time\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(b'{\"kind\":\"approval\",\"id\":1,\"tool\":\"bash\",\"args_summary\":\"rm -rf /etc/x\",\"risk\":\"high\",\"why\":\"destructive\"}\\n')\n\
             f = s.makefile('r')\n\
             line = f.readline()\n\
             verdict = json.loads(line)['approve']\n\
             s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":verdict,\"text\":\"approve\" if verdict else \"denied\"}).encode()+b'\\n')\n\
             # The exit code agrees with the frame: a refused turn is a failed\n\
             # one, and the two must not disagree about it.\n\
             sys.exit(0 if verdict else 1)\n",
        );
        let sessions = aish_supervisor::session::new_table();
        let token = turn_for(&sessions, "tk-1");
        let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
        let outcome = run_process_turn(ProcessTurn {
            program: &program,
            ticket: "tk-1",
            prompt: "do it",
            dir: tmp.path(),
            work_dir: None,
            max_turns: crate::WORKER_MAX_TURNS,
            gate: gate_for(token.clone()),
            token,
            output: Arc::clone(&output),
            blocks: None,
            cancel: &aish_supervisor::runtime::CancelToken::new(),
            on_spawn: None,
            converse: false,
        })
        .expect("turn runs");
        // The child's verdict is the turn's verdict: it reported `ok: false`
        // with the word "denied", so the turn failed with that word as its
        // reason. Reading success off the exit path instead (the old shape) let
        // a `finished{ok:false}` frame travel as a delivered answer.
        let failure = outcome.failure.as_deref().unwrap_or_default();
        assert!(
            failure.contains("denied"),
            "no sink means every confirmation is refused, and the child's own \
             word for it is the reason: {outcome:?}"
        );
        assert!(
            outcome.text.is_empty(),
            "a refused turn must not deliver text: {outcome:?}"
        );
    }

    #[test]
    fn a_child_explicit_confirmation_is_refused_under_auto_without_a_sink() {
        let tmp = tempfile::tempdir().unwrap();
        let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(b'{\"kind\":\"approval\",\"id\":1,\"tool\":\"bash\",\"args_summary\":\"sudo id\",\"risk\":\"medium\",\"why\":\"sudo confirmation\",\"requires_explicit_confirmation\":true}\\n')\n\
             f = s.makefile('r')\n\
             verdict = json.loads(f.readline())['approve']\n\
             s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":verdict,\"text\":\"approve\" if verdict else \"denied\"}).encode()+b'\\n')\n\
             sys.exit(0 if verdict else 1)\n",
        );
        let sessions = aish_supervisor::session::new_table();
        let token = turn_for(&sessions, "tk-1");
        let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
        let gate = Arc::new(crate::ApprovalGate::new(
            token.clone(),
            None,
            aish_supervisor::decision::AutonomyMode::Auto,
            None,
            None,
        ));
        let outcome = run_process_turn(ProcessTurn {
            program: &program,
            ticket: "tk-1",
            prompt: "do it",
            dir: tmp.path(),
            work_dir: None,
            max_turns: crate::WORKER_MAX_TURNS,
            gate,
            token,
            output,
            blocks: None,
            cancel: &aish_supervisor::runtime::CancelToken::new(),
            on_spawn: None,
            converse: false,
        })
        .expect("turn runs");

        let failure = outcome.failure.as_deref().unwrap_or_default();
        assert!(
            failure.contains("denied"),
            "an explicit confirmation must not be auto-approved for a child worker: {outcome:?}"
        );
        assert!(
            outcome.text.is_empty(),
            "a refused explicit confirmation must not deliver text: {outcome:?}"
        );
    }

    #[test]
    fn cancellation_reaches_the_child_and_ends_the_turn_promptly() {
        let tmp = tempfile::tempdir().unwrap();
        // A child that connects and then waits forever.
        let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import os, socket, time\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             time.sleep(120)\n",
        );
        let sessions = aish_supervisor::session::new_table();
        let turn_token = turn_for(&sessions, "tk-1");
        let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
        let cancel = aish_supervisor::runtime::CancelToken::new();
        let stopper = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            stopper.cancel();
        });
        let started = Instant::now();
        let outcome = run_process_turn(ProcessTurn {
            program: &program,
            ticket: "tk-1",
            prompt: "do it",
            dir: tmp.path(),
            work_dir: None,
            max_turns: crate::WORKER_MAX_TURNS,
            gate: gate_for(turn_token.clone()),
            token: turn_token,
            output: Arc::clone(&output),
            blocks: None,
            cancel: &cancel,
            on_spawn: None,
            converse: false,
        })
        .expect("turn runs");
        assert!(outcome.cancelled, "{outcome:?}");
        assert!(outcome.failure.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "cancel must not wait for the child's own timeout: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_child_that_dies_without_reporting_is_a_failure_with_its_last_line() {
        let tmp = tempfile::tempdir().unwrap();
        let program = stub_program(
            tmp.path(),
            "#!/bin/sh\necho 'boom: provider rejected the key' >&2\nexit 3\n",
        );
        let sessions = aish_supervisor::session::new_table();
        let token = turn_for(&sessions, "tk-1");
        let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
        let outcome = run_process_turn(ProcessTurn {
            program: &program,
            ticket: "tk-1",
            prompt: "do it",
            dir: tmp.path(),
            work_dir: None,
            max_turns: crate::WORKER_MAX_TURNS,
            gate: gate_for(token.clone()),
            token,
            output,
            blocks: None,
            cancel: &aish_supervisor::runtime::CancelToken::new(),
            on_spawn: None,
            converse: false,
        })
        .expect("turn runs");
        let failure = outcome.failure.expect("failed");
        assert!(failure.contains("exited"), "{failure}");
        assert!(failure.contains("provider rejected"), "{failure}");
    }

    #[test]
    fn a_question_is_reported_instead_of_a_result() {
        let tmp = tempfile::tempdir().unwrap();
        let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(json.dumps({\"kind\":\"question\",\"id\":2,\"text\":\"which branch?\"}).encode()+b'\\n')\n\
             sys.exit(0)\n",
        );
        let sessions = aish_supervisor::session::new_table();
        let token = turn_for(&sessions, "tk-1");
        let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
        let outcome = run_process_turn(ProcessTurn {
            program: &program,
            ticket: "tk-1",
            prompt: "do it",
            dir: tmp.path(),
            work_dir: None,
            max_turns: crate::WORKER_MAX_TURNS,
            gate: gate_for(token.clone()),
            token,
            output,
            blocks: None,
            cancel: &aish_supervisor::runtime::CancelToken::new(),
            on_spawn: None,
            converse: false,
        })
        .expect("turn runs");
        assert_eq!(outcome.question.as_deref(), Some("which branch?"));
        assert_eq!(outcome.text, "");
    }

    #[test]
    fn the_gate_refuses_high_risk_without_a_sink_and_never_calls_it_a_judgement() {
        let table = aish_supervisor::session::new_table();
        let gate = gate_for(turn_for(&table, "tk-1"));
        let outcome = gate.decide(ApprovalRequest {
            ticket: "tk-1".to_string(),
            tool: "bash".to_string(),
            args_summary: "rm -rf /etc".to_string(),
            target: "rm -rf /etc".to_string(),
            risk: RiskTier::High,
            why: "destructive".to_string(),
            requires_explicit_confirmation: false,
        });
        assert_eq!(outcome, ApprovalOutcome::Denied);
    }

    #[test]
    fn autonomy_off_refuses_medium_without_asking_anyone() {
        let table = aish_supervisor::session::new_table();
        let gate = Arc::new(crate::ApprovalGate::new(
            turn_for(&table, "tk-1"),
            None,
            aish_supervisor::decision::AutonomyMode::Off,
            None,
            None,
        ));
        let outcome = gate.decide(ApprovalRequest {
            ticket: "tk-1".to_string(),
            tool: "write_file".to_string(),
            args_summary: "src/a.rs".to_string(),
            target: "src/a.rs".to_string(),
            risk: RiskTier::Medium,
            why: "writes".to_string(),
            requires_explicit_confirmation: false,
        });
        assert_eq!(outcome, ApprovalOutcome::Denied);
    }

    /// The `--exec` child must send the shared worker contract as its system
    /// message.
    ///
    /// The defect this pins: the child's system prompt was the memory block,
    /// which is `""` on a machine with no standing rules — so the worker got no
    /// system prompt at all and ended its turn with an ack the bounded card
    /// could not turn into a judgement.
    #[test]
    fn the_exec_child_sends_the_shared_contract_as_its_system_message() {
        let _guard = env_lock();
        let sandbox = ConfigSandbox::new();
        let state = tempfile::tempdir().expect("state dir");
        let _state_env = EnvVarGuard::set(WORKER_STATE_DIR_ENV, state.path());
        // A provider that answers one completion and records the request body.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind provider");
        let port = listener.local_addr().expect("addr").port();
        let captured: std::sync::Arc<parking_lot::Mutex<Vec<String>>> =
            std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let collected = std::sync::Arc::clone(&captured);
        let handle = std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                let header_end = loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break None,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                        }
                    }
                };
                if let Some(header_end) = header_end {
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + length {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    collected
                        .lock()
                        .push(String::from_utf8_lossy(&buf[header_end..]).to_string());
                }
                let payload = serde_json::json!({
                    "id": "chatcmpl-child",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": "all probes finished" },
                        "finish_reason": "stop"
                    }]
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });

        // The channel is bound here; the child connects to it.
        let dir = tempfile::tempdir().expect("work dir");
        let channel = std::sync::Arc::new(
            aish_supervisor::worker_channel::WorkerChannel::bind_at(&dir.path().join("w.sock"))
                .expect("bind channel"),
        );
        channel.serve(std::sync::Arc::new(NullHost));

        let config = ConfigModel {
            api_base: format!("http://127.0.0.1:{port}/v1"),
            api_key: "key".to_string(),
            model: "model".to_string(),
            ..ConfigModel::default()
        };
        let ended = run_child_turn(
            &config,
            "probe the workspace",
            dir.path(),
            1,
            channel.path(),
            "tk-child",
        );
        assert!(
            matches!(ended, ChildEnd::Done(_) | ChildEnd::Incomplete(_)),
            "the child must reach the provider: {ended:?}"
        );
        handle.join().expect("provider thread");

        let bodies = captured.lock().clone();
        let request = bodies.first().expect("the child reached the provider");
        let parsed: serde_json::Value = serde_json::from_str(request).expect("request JSON");
        let system = parsed["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .find(|message| message["role"] == "system")
            .and_then(|message| message["content"].as_str())
            .expect("a system turn reaches the worker");
        let head: String = aish_supervisor::card::WORKER_SYSTEM
            .chars()
            .take(40)
            .collect();
        assert!(
            system.contains(&head),
            "the worker contract must be the system prompt: {system}"
        );
        channel.close();
        drop(sandbox);
    }

    /// Relative scratch and work directories must be resolved against the
    /// supervisor before the spawn: the child reinterprets relative paths from
    /// its own cwd, so an unabsolutized state directory would lose the dialog
    /// and an unabsolutized `--exec-cwd` would fail to start.
    #[test]
    fn relative_directories_are_absolutized_before_the_child_spawns() {
        let cwd = std::env::current_dir().expect("cwd");
        let root = tempfile::Builder::new()
            .prefix(".aish-rel-test-")
            .tempdir_in(&cwd)
            .expect("tempdir in cwd");
        let root_rel = root
            .path()
            .strip_prefix(&cwd)
            .expect("relative fixture root")
            .to_path_buf();
        assert!(!root_rel.is_absolute(), "fixture is relative: {root_rel:?}");
        let scratch_rel = root_rel.join("scratch");
        let cwd_file = root.path().join("cwd.txt");
        let argv_file = root.path().join("argv.txt");
        let state_file = root.path().join("state.txt");
        let program = stub_program(
            root.path(),
            &format!(
                "#!/bin/sh\n\
                 pwd -P > '{}'\n\
                 printf '%s' \"$*\" > '{}'\n\
                 printf '%s' \"$AISH_WORKER_STATE_DIR\" > '{}'\n\
                 exit 0\n",
                cwd_file.display(),
                argv_file.display(),
                state_file.display()
            ),
        );
        let (worker, channel) = spawn_exec_worker(
            &program,
            "tk-rel",
            "do it",
            &scratch_rel,
            None,
            crate::WORKER_MAX_TURNS,
            false,
        )
        .unwrap();
        assert!(
            wait_for_exit(&worker, Duration::from_secs(10)).is_some(),
            "the stub exits"
        );
        let expected_scratch = std::fs::canonicalize(root.path().join("scratch")).unwrap();
        let child_cwd = std::fs::read_to_string(&cwd_file).unwrap();
        assert_eq!(
            std::fs::canonicalize(child_cwd.trim()).unwrap(),
            expected_scratch,
            "without a named workdir the child runs in its absolutized scratch directory"
        );
        let argv = std::fs::read_to_string(&argv_file).unwrap();
        assert!(
            argv.contains(&format!("--exec-cwd {}", expected_scratch.display())),
            "the relative scratch directory is forwarded as an absolute --exec-cwd: {argv}"
        );
        let state = std::fs::read_to_string(&state_file).unwrap();
        assert_eq!(
            PathBuf::from(state.trim()),
            expected_scratch,
            "the state directory is absolute before the spawn"
        );
        assert!(expected_scratch.join(".aish-worker.log").exists());
        channel.close();
    }

    #[test]
    fn a_relative_named_workdir_is_created_and_absolutized_before_the_spawn() {
        let cwd = std::env::current_dir().expect("cwd");
        let root = tempfile::Builder::new()
            .prefix(".aish-rel-test-")
            .tempdir_in(&cwd)
            .expect("tempdir in cwd");
        let root_rel = root
            .path()
            .strip_prefix(&cwd)
            .expect("relative fixture root")
            .to_path_buf();
        let scratch_rel = root_rel.join("scratch");
        let project_rel = root_rel.join("project");
        assert!(!project_rel.exists(), "the named workdir starts absent");
        let cwd_file = root.path().join("cwd.txt");
        let argv_file = root.path().join("argv.txt");
        let state_file = root.path().join("state.txt");
        let program = stub_program(
            root.path(),
            &format!(
                "#!/bin/sh\n\
                 pwd -P > '{}'\n\
                 printf '%s' \"$*\" > '{}'\n\
                 printf '%s' \"$AISH_WORKER_STATE_DIR\" > '{}'\n\
                 exit 0\n",
                cwd_file.display(),
                argv_file.display(),
                state_file.display()
            ),
        );
        let (worker, channel) = spawn_exec_worker(
            &program,
            "tk-rel-project",
            "do it",
            &scratch_rel,
            Some(&project_rel),
            crate::WORKER_MAX_TURNS,
            false,
        )
        .unwrap();
        assert!(
            wait_for_exit(&worker, Duration::from_secs(10)).is_some(),
            "the stub exits"
        );
        let expected_project = std::fs::canonicalize(root.path().join("project")).unwrap();
        let expected_scratch = std::fs::canonicalize(root.path().join("scratch")).unwrap();
        let child_cwd = std::fs::read_to_string(&cwd_file).unwrap();
        assert_eq!(
            std::fs::canonicalize(child_cwd.trim()).unwrap(),
            expected_project,
            "the child runs in the named relative workdir"
        );
        let argv = std::fs::read_to_string(&argv_file).unwrap();
        assert!(
            argv.contains(&format!("--exec-cwd {}", expected_project.display())),
            "the named workdir is forwarded as an absolute --exec-cwd: {argv}"
        );
        let state = std::fs::read_to_string(&state_file).unwrap();
        assert_eq!(
            PathBuf::from(state.trim()),
            expected_scratch,
            "the state directory stays in the absolutized scratch tree"
        );
        assert!(
            expected_scratch.join(".aish-worker.log").exists(),
            "the log stays in the scratch tree"
        );
        assert!(
            !expected_project.join(".aish-worker.log").exists(),
            "the project directory must not receive worker bookkeeping"
        );
        channel.close();
    }

    #[test]
    fn a_child_without_a_state_dir_refuses_to_write_the_dialog_into_the_project() {
        let _guard = env_lock();
        let _env = EnvVarGuard::remove(WORKER_STATE_DIR_ENV);
        let project = tempfile::tempdir().unwrap();
        let ended = run_child_turn_with(
            &ConfigModel::default(),
            "probe",
            project.path(),
            1,
            Path::new("/nonexistent-aish-channel.sock"),
            "tk-no-state",
            false,
        );
        assert!(
            matches!(ended, ChildEnd::Failed(ref why) if why.contains(WORKER_STATE_DIR_ENV)),
            "missing state dir is an explicit failure: {ended:?}"
        );
        assert!(
            !project.path().join(crate::dialog::DIALOG_FILE).exists(),
            "the dialog must never fall back into the project directory"
        );
    }

    #[test]
    fn a_process_worker_needs_both_a_program_and_a_work_root() {
        let tmp = tempfile::tempdir().unwrap();
        let program = stub_program(tmp.path(), "#!/bin/sh\nexit 0\n");
        assert!(process_worker_available(Some(&program), Some(tmp.path())));
        assert!(!process_worker_available(Some(&program), None));
        assert!(!process_worker_available(None, Some(tmp.path())));
        assert!(!process_worker_available(
            Some(&tmp.path().join("nope")),
            Some(tmp.path())
        ));
    }
}
