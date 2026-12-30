//! The shell-side seam to the supervisor: one trait, two hosts.
//!
//! [`SupervisorClient`] is everything the UI (panel, window, `/delegate`)
//! needs from a supervisor. Two implementations:
//!
//! - [`InProcessClient`] — the supervisor lives in this process (today's
//!   behavior, unchanged). Used when the daemon is off or unreachable.
//! - [`DaemonClientHost`] — forwards every call to the resident daemon over
//!   its socket. The shell holds no supervisor state and never opens the
//!   store file: the daemon is the single writer.
//!
//! Switching between them happens once, at shell startup (see
//! `AishShell::build_supervisor_client`); everything downstream is the trait.

use std::collections::HashMap;

use aish_supervisor::daemon::DaemonClient as IpcClient;
use aish_supervisor::decision::Decision as DecisionRecord;
use aish_supervisor::domain::Trigger;
use aish_supervisor::session::SessionRow as LiveSessionRow;
use aish_supervisor::stage::Stage;
use aish_supervisor::watch::WatchItem;
use aish_supervisor::{Refusal, Supervisor, View};

/// One scheduled task, as the console shows it.
///
/// The display fields are the wire's, not a re-derivation: `period` and
/// `due_in` were computed on the daemon's clock, and a client that recomputed
/// them from an absolute due time would show a countdown against the wrong
/// clock the moment the two machines disagree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduledRow {
    /// Content-addressed timer id, the row's selection anchor.
    pub id: String,
    /// The task text as registered.
    pub task: String,
    /// `command` or `goal`.
    pub kind: aish_supervisor::TimerKind,
    /// The period as a person reads it (`30m`).
    pub period: String,
    /// Seconds until the next fire; `0` when it is due now.
    pub due_in: u64,
    /// The session the fired ticket belongs to, as a display label.
    pub thread: String,
    /// Whether the row fires once at `due_in` and is then gone.
    pub once: bool,
    /// How many times this timer has run.
    pub runs: usize,
    /// The detail of the most recent run, or empty when it never ran.
    pub last_run: String,
}

/// Everything the console needs from the supervisor besides the ticket
/// projection: approval cards, automatic decisions, live sessions and the
/// monitored values.
///
/// Split from [`View`] because those live in different places (decisions and
/// watch values in the supervisor's state, sessions in the table its executors
/// write) and because a caller that only wants the tickets should not pay for
/// four copies per frame.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConsoleData {
    /// Every decision, oldest first: pending cards and already-answered ones.
    pub decisions: Vec<DecisionRecord>,
    /// The automatic approvals still inside their undo window at read time.
    pub undoable: Vec<String>,
    /// Who decided what was raised automatically, i.e. the auto rows.
    pub auto: Vec<DecisionRecord>,
    /// Scheduled future work: the timers a person registered, soonest first.
    ///
    /// Not a decision: a timer is work that has not run yet, and the AUTO
    /// column shows it above the verdicts so "what will happen next" is
    /// answerable without reading the whole board.
    pub schedule: Vec<ScheduledRow>,
    /// Live worker sessions, in ticket order.
    pub sessions: Vec<LiveSessionRow>,
    /// Monitored values, in the sampler's order.
    pub watch: Vec<WatchItem>,
    /// The supervisor's own CHAT lines, oldest first.
    ///
    /// Carried here so daemon mode can show the supervisor speaking at all:
    /// the shell's local notice ring only holds what *this* process said.
    pub notices: Vec<aish_supervisor::notice::Notice>,
    /// Every session with its durable lifecycle.
    ///
    /// Separate from [`Self::sessions`] because they are different tables: one
    /// is what a live worker is doing this second, the other is where each
    /// session is in its life. A session with no live row (idle, done) appears
    /// only here, and that is what keeps a finished session visible instead of
    /// silently absent.
    pub hub: Vec<aish_supervisor::hub::HubSession>,
    /// The worker ladder the *dispatching* process would use, in escalation
    /// order.
    ///
    /// Empty in-process, where the caller holds its own probe and the panel
    /// reads that instead: only the daemon needs to carry the answer over the
    /// wire, because only the daemon is the process that dispatches while the
    /// shell holds no ladder at all.
    pub backends: String,
    /// Read-only proactive-plane summary and recent decision audit rows.
    pub proactive: aish_supervisor::daemon::ProactiveWire,
}

/// Errors a UI action can hit. `Daemon(String)` carries the reason so the
/// panel can show it the same way a local `Refusal` would.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    Daemon(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Daemon(e) => write!(f, "{e}"),
        }
    }
}

impl From<Refusal> for ClientError {
    fn from(refusal: Refusal) -> Self {
        // The message is written for CHAT, not for a log: a person reading
        // `无法停止 s2：UnknownTicket("tk-9")` learns nothing, while
        // `没有 tk-9 这个任务` says what happened.
        ClientError::Daemon(match refusal {
            Refusal::UnknownTicket(id) => format!("没有 {id} 这个任务"),
            Refusal::AlreadyEnded(id) => format!("{id} 已经结束了"),
            Refusal::NotApplicable(reason) => reason.to_string(),
        })
    }
}

impl From<aish_supervisor::daemon::ClientError> for ClientError {
    fn from(err: aish_supervisor::daemon::ClientError) -> Self {
        ClientError::Daemon(err.to_string())
    }
}

/// The supervisor as the UI sees it.
///
/// `view` returns the local projection type [`View`] in both hosts: the daemon
/// wire shape is converted before it reaches a caller, so no UI code knows
/// there is a socket anywhere.
pub trait SupervisorClient: Send + Sync {
    /// Whether this host forwards to the resident daemon.
    ///
    /// Reads are cheap in both hosts (an in-process projection, or the daemon
    /// host's sampler), so this is for the actions whose *meaning* differs —
    /// a pass loop the daemon owns, a timer only it can fire — not for
    /// deciding whether reading is affordable.
    fn is_daemon(&self) -> bool;
    /// Hand a task trigger to the supervisor.
    ///
    /// The answer says what actually happened: `created` is false for a
    /// request the gate refused and for one that merged into a ticket already
    /// running it, both of which used to look identical to a fresh ticket
    /// from the caller's side. `/delegate` reports it, so a swallow is visible
    /// instead of a silent "delegated" line.
    fn receive(&self, trigger: &Trigger) -> Result<aish_supervisor::DelegateHandoff, ClientError>;
    /// Register a periodic task (daemon mode only; local mode refuses).
    fn schedule(&self, timer: &aish_supervisor::TimerSpec) -> Result<(), ClientError>;
    /// Remove a periodic task by id; unknown ids are fine.
    ///
    /// Returns whether a timer was actually removed. A caller that prints
    /// "unscheduled" for a typo leaves the person watching a job that will
    /// still fire, so the boolean is the difference between feedback and a
    /// lie.
    fn unschedule(&self, timer_id: &str) -> Result<bool, ClientError>;
    fn answer(&self, ticket: &str, text: &str) -> Result<(), ClientError>;
    /// Send a worker that is still listening another message.
    ///
    /// `false` means no worker took it — one-shot, exited, or unknown — and the
    /// caller must say so rather than report the message as delivered.
    fn converse(&self, ticket: &str, text: &str) -> Result<bool, ClientError>;
    fn say(&self, ticket: &str, text: &str) -> Result<(), ClientError>;
    fn retry(&self, ticket: &str) -> Result<(), ClientError>;
    /// Post a line in the supervisor's voice, durably. `ticket` empty means a
    /// board-level line.
    ///
    /// Autonomous review runs in the shell process, so in daemon mode the
    /// verdict has to travel to the daemon to be persisted; in local mode it is
    /// the supervisor's own `note_*`. Returns the notice id.
    fn note(&self, ticket: &str, text: &str) -> Result<String, ClientError>;
    /// Accept finished work: end the ticket and release whatever waited on it.
    fn accept(&self, ticket: &str) -> Result<(), ClientError>;
    fn stop(&self, ticket: &str) -> Result<(), ClientError>;
    /// Answer an approval card: approve it, or deny it.
    fn decide(&self, decision: &str, approve: bool) -> Result<(), ClientError>;

    /// [`Self::decide`], saying how long an approval stands.
    ///
    /// Defaults to the one-shot answer so a client that predates scopes — and
    /// every test double — keeps working; the two real clients override it.
    fn decide_scoped(
        &self,
        decision: &str,
        approve: bool,
        scope: aish_supervisor::decision::ApprovalScope,
    ) -> Result<(), ClientError> {
        let _ = scope;
        self.decide(decision, approve)
    }
    /// Take back an automatic decision while its undo window is open.
    fn undo(&self, auto: &str) -> Result<(), ClientError>;
    fn accept_plan(
        &self,
        thread: &aish_supervisor::domain::ThreadKey,
        goal: &str,
        steps: &[aish_supervisor::PlanStep],
    ) -> Result<Vec<String>, ClientError>;
    /// Raise a monitor proposal. Returns the decision id; nothing is installed
    /// until the person approves the card.
    fn propose_watch(
        &self,
        spec: &aish_supervisor::watch::WatchSpec,
        why: &str,
    ) -> Result<String, ClientError>;
    /// Remove a monitor by id. A default signal returns on the next sampling
    /// pass (the sampler owns it); one the person enabled stays gone.
    fn remove_watch(&self, watch: &str) -> Result<(), ClientError>;
    /// Record one shell command outcome for the `cmdfail` watch.
    fn record_command(&self, ok: bool) -> Result<(), ClientError>;
    /// Record the person's reaction to one proactive signal.
    fn proactive_feedback(&self, signal: &str, kind: &str) -> Result<(), ClientError>;
    /// Start an independent session for `goal`; returns its stable id.
    ///
    /// A session is a ticket with an explicit mandate (`aish_supervisor::hub`),
    /// so this is the create half of the lifecycle the SESSIONS column shows.
    /// The id is content-addressed: replanning the same goal in the same
    /// conversation returns the session that already carries it.
    fn create_session(
        &self,
        thread: &aish_supervisor::domain::ThreadKey,
        goal: &str,
        priority: u8,
    ) -> Result<String, ClientError>;
    /// Resume a session from its result card; returns the id it resumed.
    fn resume_session(&self, session: &str) -> Result<String, ClientError>;
    /// Stop a session's worker but keep it resumable.
    fn stop_session(&self, session: &str) -> Result<(), ClientError>;
    /// Remove a session for good, agent instance and all.
    ///
    /// Not a stronger stop: a stop is undone by a resume from the result card,
    /// while a delete takes the ticket, its durable row and its assignment
    /// history away and leaves no tombstone, so a later resume of the same id
    /// is `UnknownTicket` rather than a revival. The supervisor cancels a
    /// running turn first, which is what keeps a worker from writing into a row
    /// that no longer exists.
    fn delete_session(&self, session: &str) -> Result<(), ClientError>;
    /// Every session with its durable lifecycle.
    fn sessions(&self) -> Result<Vec<aish_supervisor::hub::HubSession>, ClientError>;
    fn view(&self) -> Result<View, ClientError>;
    /// The console's non-ticket data, from the same host as [`Self::view`].
    fn console(&self) -> Result<ConsoleData, ClientError>;
    /// Both halves of a snapshot.
    ///
    /// The console pulls this on every slow tick, so a host that has to cross a
    /// socket overrides it: two reads per frame would double the round trips
    /// for data that comes back in one `View` response anyway.
    fn console_state(&self) -> Result<(View, ConsoleData), ClientError> {
        Ok((self.view()?, self.console()?))
    }
    /// Recent worker output for `ticket`, newest last. In-process this is the
    /// shared ring; against the daemon it is whatever the last `View` carried.
    fn output_tail(&self, ticket: &str, max_lines: usize) -> Vec<String>;

    /// The structured transcript for `ticket`, oldest first.
    ///
    /// Same data as [`Self::output_tail`], shaped: tool calls carry their
    /// argument summary, results carry `ok`, prose is separate from reasoning.
    /// Defaulted to an empty vector so a client written before the block ring
    /// existed still compiles and the panel falls back to the plain tail.
    fn output_blocks(&self, ticket: &str, max_blocks: usize) -> Vec<aish_core::OutputBlock> {
        let _ = (ticket, max_blocks);
        Vec::new()
    }
}

/// The supervisor inside this process. Every call maps 1:1 onto the crate API,
/// which is what the UI did before the daemon existed.
pub struct InProcessClient {
    supervisor: std::sync::Arc<Supervisor>,
    output: aish_supervisor_exec::WorkerOutput,
    /// The structured twin of `output`, when the caller keeps one. `None` is a
    /// client that only ever had plain lines.
    blocks: Option<aish_supervisor_exec::WorkerBlocks>,
    /// The runtime that owns this process's workers, when the caller has one.
    ///
    /// `None` means a client that cannot reach a listening worker: a follow-up
    /// then answers `false`, which is the honest answer for a host with no
    /// handle to deliver it through.
    runtime: Option<std::sync::Arc<aish_supervisor::Runtime>>,
}

impl InProcessClient {
    pub fn new(
        supervisor: std::sync::Arc<Supervisor>,
        output: aish_supervisor_exec::WorkerOutput,
    ) -> Self {
        Self {
            supervisor,
            output,
            blocks: None,
            runtime: None,
        }
    }

    /// Give the client the runtime that owns this process's workers.
    pub fn with_runtime(mut self, runtime: std::sync::Arc<aish_supervisor::Runtime>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    /// Serve the structured transcript from `blocks`.
    pub fn with_blocks(mut self, blocks: aish_supervisor_exec::WorkerBlocks) -> Self {
        self.blocks = Some(blocks);
        self
    }
}

impl SupervisorClient for InProcessClient {
    fn is_daemon(&self) -> bool {
        false
    }
    fn receive(&self, trigger: &Trigger) -> Result<aish_supervisor::DelegateHandoff, ClientError> {
        Ok(aish_supervisor::DelegateHandoff::from_outcome(
            &self.supervisor.receive_with_tickets(trigger),
        ))
    }

    fn accept_plan(
        &self,
        thread: &aish_supervisor::domain::ThreadKey,
        goal: &str,
        steps: &[aish_supervisor::PlanStep],
    ) -> Result<Vec<String>, ClientError> {
        Ok(self.supervisor.accept_plan(thread, goal, steps))
    }

    fn propose_watch(
        &self,
        spec: &aish_supervisor::watch::WatchSpec,
        why: &str,
    ) -> Result<String, ClientError> {
        // A refused proposal is a refusal, not a card: the spec could not be
        // sampled, so there is nothing for a person to approve.
        self.supervisor
            .propose_watch(spec.clone(), why)
            .map_err(ClientError::Daemon)
    }

    fn remove_watch(&self, watch: &str) -> Result<(), ClientError> {
        if self.supervisor.remove_watch(watch) {
            Ok(())
        } else {
            Err(ClientError::Daemon(format!("unknown watch: {watch}")))
        }
    }

    fn record_command(&self, ok: bool) -> Result<(), ClientError> {
        self.supervisor.record_command_outcome(ok);
        Ok(())
    }

    fn proactive_feedback(&self, signal: &str, kind: &str) -> Result<(), ClientError> {
        let kind = kind
            .parse::<aish_supervisor::proactive::ProactiveFeedbackKind>()
            .map_err(ClientError::Daemon)?;
        self.supervisor
            .record_proactive_feedback(signal, kind)
            .map_err(ClientError::Daemon)
    }

    fn create_session(
        &self,
        thread: &aish_supervisor::domain::ThreadKey,
        goal: &str,
        priority: u8,
    ) -> Result<String, ClientError> {
        Ok(self.supervisor.create_session(thread, goal, priority)?)
    }

    fn resume_session(&self, session: &str) -> Result<String, ClientError> {
        Ok(self.supervisor.resume_session(session)?)
    }

    fn stop_session(&self, session: &str) -> Result<(), ClientError> {
        Ok(self.supervisor.stop_session(session)?)
    }

    fn delete_session(&self, session: &str) -> Result<(), ClientError> {
        Ok(self.supervisor.delete_session(session)?)
    }

    fn sessions(&self) -> Result<Vec<aish_supervisor::hub::HubSession>, ClientError> {
        Ok(self.supervisor.sessions_overview())
    }

    fn schedule(&self, _timer: &aish_supervisor::TimerSpec) -> Result<(), ClientError> {
        // The in-process supervisor has no clock: its passes run when the user
        // types, so a timer would never fire. Refusing beats accepting a task
        // that silently does nothing.
        Err(ClientError::Daemon(
            "timers need the resident supervisor daemon".into(),
        ))
    }

    fn unschedule(&self, timer_id: &str) -> Result<bool, ClientError> {
        // Local mode never registered a timer (`schedule` refuses), so there
        // is nothing to remove and `false` is the honest answer.
        Ok(self.supervisor.unschedule(timer_id))
    }

    fn answer(&self, ticket: &str, text: &str) -> Result<(), ClientError> {
        Ok(self.supervisor.answer(ticket, text)?)
    }

    fn converse(&self, ticket: &str, text: &str) -> Result<bool, ClientError> {
        // The local host runs the worker in this process, so its own runtime
        // holds the handle. Without one there is nothing to deliver through,
        // and saying so beats reporting a message that went nowhere.
        Ok(self
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.prompt(ticket, text)))
    }

    fn say(&self, ticket: &str, text: &str) -> Result<(), ClientError> {
        Ok(self.supervisor.say(ticket, text)?)
    }

    fn retry(&self, ticket: &str) -> Result<(), ClientError> {
        Ok(self.supervisor.retry(ticket)?)
    }

    fn note(&self, ticket: &str, text: &str) -> Result<String, ClientError> {
        // An empty ticket is a board-level line, not a line about "".
        Ok(if ticket.is_empty() {
            self.supervisor.note_board(text)
        } else {
            self.supervisor.note_ticket(ticket, text)
        })
    }

    fn accept(&self, ticket: &str) -> Result<(), ClientError> {
        Ok(self.supervisor.accept(ticket)?)
    }

    fn stop(&self, ticket: &str) -> Result<(), ClientError> {
        Ok(self.supervisor.stop(ticket)?)
    }

    fn decide(&self, decision: &str, approve: bool) -> Result<(), ClientError> {
        self.supervisor
            .decide(decision, approve)
            .map_err(ClientError::Daemon)
    }

    fn decide_scoped(
        &self,
        decision: &str,
        approve: bool,
        scope: aish_supervisor::decision::ApprovalScope,
    ) -> Result<(), ClientError> {
        self.supervisor
            .decide_with_scope(decision, approve, scope)
            .map_err(ClientError::Daemon)
    }

    fn undo(&self, auto: &str) -> Result<(), ClientError> {
        self.supervisor
            .undo_auto(auto, aish_supervisor::now_secs())
            .map(|_| ())
            .map_err(ClientError::Daemon)
    }

    fn view(&self) -> Result<View, ClientError> {
        Ok(self.supervisor.view())
    }

    fn console(&self) -> Result<ConsoleData, ClientError> {
        // The same partition the daemon's `with_live` applies: a pending
        // question is somebody's to answer, so it belongs to CHAT and not to
        // the AUTO column, which only lists verdicts already reached. Sharing
        // `is_auto_decision` is what keeps the two hosts showing the same board.
        let now = aish_supervisor::now_secs();
        let mut decisions = Vec::new();
        let mut auto = Vec::new();
        let mut undoable = Vec::new();
        for decision in self.supervisor.decisions() {
            if aish_supervisor::daemon::is_auto_decision(&decision) && !decision.is_pending() {
                if self.supervisor.auto_undoable(&decision.id, now) {
                    undoable.push(decision.id.clone());
                }
                auto.push(decision);
            } else {
                decisions.push(decision);
            }
        }
        let start = auto.len().saturating_sub(aish_supervisor::AUTO_KEEP);
        auto.drain(..start);
        Ok(ConsoleData {
            decisions,
            undoable,
            auto,
            schedule: self
                .supervisor
                .scheduled()
                .into_iter()
                .map(|timer| {
                    let runs = self.supervisor.timer_runs(&timer.id);
                    ScheduledRow {
                        id: timer.id.clone(),
                        task: timer.task.clone(),
                        kind: timer.kind,
                        period: timer.period_label(),
                        // In-process there is no clock skew: the supervisor and
                        // the panel share one.
                        due_in: timer.next_due.saturating_sub(aish_supervisor::now_secs()),
                        thread: timer.thread.clone(),
                        once: timer.once,
                        runs: runs.len(),
                        last_run: runs
                            .last()
                            .map(|run| run.detail.clone())
                            .unwrap_or_default(),
                    }
                })
                .collect(),
            sessions: self.supervisor.session_rows(),
            watch: self.supervisor.watch(),
            notices: self.supervisor.notices(),
            // The same projection the daemon's `with_live` carries, so both
            // hosts answer "where is this session in its life" identically.
            hub: self.supervisor.sessions_overview(),
            // In-process the panel already holds the shell's own probe, so the
            // ladder is not duplicated here: see `ConsoleData::backends`.
            backends: String::new(),
            proactive: aish_supervisor::daemon::ProactiveWire::from_supervisor(&self.supervisor),
        })
    }

    fn output_tail(&self, ticket: &str, max_lines: usize) -> Vec<String> {
        let guard = self.output.lock();
        guard
            .get(ticket)
            .map(|buf| buf.iter().rev().take(max_lines).rev().cloned().collect())
            .unwrap_or_default()
    }

    fn output_blocks(&self, ticket: &str, max_blocks: usize) -> Vec<aish_core::OutputBlock> {
        if max_blocks == 0 {
            return Vec::new();
        }
        let Some(blocks) = self.blocks.as_ref() else {
            return Vec::new();
        };
        let guard = blocks.lock();
        guard
            .get(ticket)
            .map(|ring| {
                let skip = ring.len().saturating_sub(max_blocks);
                ring.iter().skip(skip).cloned().collect()
            })
            .unwrap_or_default()
    }
}

/// The resident daemon, seen from the shell. State stays on the other side of
/// the socket; `view` converts the wire projection into the local [`View`].
pub struct DaemonClientHost {
    ipc: IpcClient,
    /// The last `View` the refresher brought back, plus the switch that stops
    /// it. Shared with that thread, which is why it is behind an `Arc`.
    cache: std::sync::Arc<DaemonCache>,
}

use aish_supervisor::daemon::ViewWire;

/// How often the refresher pulls a `View` from the daemon while somebody is
/// reading the board.
///
/// The panel's slow tick is 500 ms, so a slightly faster sample leaves the
/// cache never much older than one frame without polling the socket from the
/// paint loop.
const REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(400);

/// How long a read keeps the refresher sampling.
///
/// The sampler exists for the board, which reads several times per frame; an
/// idle prompt reads once per command. Without this the shell would open a
/// socket every 400 ms for the whole session, which is a daemon wakeup per
/// peck on the keyboard for a line nobody is looking at.
const DEMAND_WINDOW: std::time::Duration = std::time::Duration::from_millis(1500);

/// The first read is non-blocking: the panel will ask again on its next tick.
///
/// What the refresher thread and the readers share.
///
/// One lock and one condition variable rather than a channel: the readers only
/// ever want the newest sample, and a queue of stale frames would make them
/// render the past.
struct DaemonCache {
    state: parking_lot::Mutex<DaemonCacheState>,
    /// Wakes the refresher early after a read or write.
    signal: parking_lot::Condvar,
}

/// The mutable half of [`DaemonCache`], under its mutex.
#[derive(Default)]
struct DaemonCacheState {
    /// The newest successful read; `None` until the first one lands.
    wire: Option<ViewWire>,
    /// Why the last read failed, cleared by a success.
    error: Option<String>,
    /// Whether a read has failed since the last success, so the transition is
    /// logged once instead of every sample.
    failing: bool,
    /// When a reader last asked for a sample. The refresher samples only while
    /// this is recent.
    demand: Option<std::time::Instant>,
    /// Set when a write happened and the next sample must not be skipped.
    forced: bool,
    /// Bumped by every write that demands a post-write sample.
    ///
    /// A sample that was already in flight when the write landed describes the
    /// board from before it, so it must not clear the new `forced` flag — that
    /// would leave the write's own result one refresh interval late.
    generation: u64,
    /// The refresher checks this between samples and exits when set.
    stop: bool,
}

impl DaemonCacheState {
    /// Whether the refresher should sample now.
    fn wanted(&self) -> bool {
        self.forced || self.demand.is_some_and(|at| at.elapsed() <= DEMAND_WINDOW)
    }

    /// Demand a sample that starts after this call.
    fn force(&mut self) {
        self.forced = true;
        self.generation += 1;
        self.demand = Some(std::time::Instant::now());
    }

    /// Fold one sample into the cache.
    ///
    /// `generation` is the cache's generation when the sample began. Only the
    /// sample a write asked for clears `forced`; one that started before the
    /// write is older than the board it would show.
    fn store(
        &mut self,
        generation: u64,
        result: Result<ViewWire, aish_supervisor::daemon::ClientError>,
    ) {
        if generation == self.generation {
            self.forced = false;
        }
        match result {
            Ok(wire) => {
                self.wire = Some(wire);
                self.error = None;
                if self.failing {
                    self.failing = false;
                    tracing::info!("supervisor daemon: view reads resumed");
                }
            }
            Err(err) => {
                self.error = Some(err.to_string());
                // Once, at the transition: a daemon that is down for a minute
                // is one problem, not 150.
                if !self.failing {
                    self.failing = true;
                    tracing::debug!(%err, "supervisor daemon: view read failed");
                }
            }
        }
    }
}

impl DaemonCache {
    fn new() -> Self {
        Self {
            state: parking_lot::Mutex::new(DaemonCacheState::default()),
            signal: parking_lot::Condvar::new(),
        }
    }
}

impl DaemonClientHost {
    pub fn new(ipc: IpcClient) -> Self {
        let cache = std::sync::Arc::new(DaemonCache::new());
        spawn_refresher(ipc.clone(), std::sync::Arc::clone(&cache));
        Self { ipc, cache }
    }

    pub fn inner(&self) -> &IpcClient {
        &self.ipc
    }

    /// Ask the refresher to sample again now.
    ///
    /// Called after a write so the next frame shows the result of the key the
    /// person just pressed instead of the state from before it.
    fn refresh_now(&self) {
        let mut guard = self.cache.state.lock();
        guard.force();
        self.cache.signal.notify_all();
    }

    /// The newest sampled projection, never waiting for the sampler.
    ///
    /// A missing first sample is reported immediately. The panel's regular
    /// snapshot tick retries while animation and input handling remain live.
    fn cached_wire(&self) -> Result<ViewWire, ClientError> {
        let mut guard = self.cache.state.lock();
        guard.demand = Some(std::time::Instant::now());
        if guard.wire.is_none() {
            self.cache.signal.notify_all();
        }
        match &guard.wire {
            Some(wire) => Ok(wire.clone()),
            None => Err(ClientError::Daemon(guard.error.clone().unwrap_or_else(
                || "resident supervisor has not answered yet".into(),
            ))),
        }
    }
}

/// Keep [`DaemonCache::wire`] fresh for whoever is reading the board.
///
/// Every read of the board goes through this: a socket round trip in the paint
/// loop means one stalled daemon freezes the whole terminal, and the same read
/// happens more than once per frame (`console_state`, `output_tail`, the HUD).
/// One sampler serves all of them, and it only samples while somebody is
/// reading ([`DEMAND_WINDOW`]) or after a write.
///
/// The thread is deliberately not joined: it holds its own sample interval,
/// sees the stop flag and exits, so the shell's shutdown never waits on a
/// socket that stopped answering.
fn spawn_refresher(ipc: IpcClient, cache: std::sync::Arc<DaemonCache>) {
    let spawned = std::thread::Builder::new()
        .name("aish-supervisor-view".into())
        .spawn(move || loop {
            let generation = {
                let mut guard = cache.state.lock();
                if guard.stop {
                    return;
                }
                if !guard.wanted() {
                    // Nobody is looking and nothing was written: sleep until a
                    // reader or writer wakes us. An idle prompt costs nothing.
                    cache.signal.wait_for(&mut guard, REFRESH_INTERVAL);
                    continue;
                }
                guard.generation
            };
            let result = ipc.view();
            let mut guard = cache.state.lock();
            if guard.stop {
                return;
            }
            guard.store(generation, result);
            cache.signal.wait_for(&mut guard, REFRESH_INTERVAL);
        });
    if let Err(err) = spawned {
        // Without the sampler every read reports the daemon as unavailable,
        // which the panel shows as an empty board rather than a wrong one.
        tracing::warn!(%err, "supervisor daemon: could not start the view refresher");
    }
}

impl Drop for DaemonClientHost {
    fn drop(&mut self) {
        self.cache.state.lock().stop = true;
        self.cache.signal.notify_all();
    }
}

impl SupervisorClient for DaemonClientHost {
    fn is_daemon(&self) -> bool {
        true
    }
    fn receive(&self, trigger: &Trigger) -> Result<aish_supervisor::DelegateHandoff, ClientError> {
        let handoff = self.ipc.delegate(trigger)?;
        self.refresh_now();
        Ok(handoff)
    }

    fn schedule(&self, timer: &aish_supervisor::TimerSpec) -> Result<(), ClientError> {
        self.ipc.schedule(timer)?;
        self.refresh_now();
        Ok(())
    }

    fn unschedule(&self, timer_id: &str) -> Result<bool, ClientError> {
        let removed = self.ipc.unschedule(timer_id)?;
        self.refresh_now();
        Ok(removed)
    }

    fn answer(&self, ticket: &str, text: &str) -> Result<(), ClientError> {
        self.ipc.answer(ticket, text)?;
        self.refresh_now();
        Ok(())
    }

    fn converse(&self, ticket: &str, text: &str) -> Result<bool, ClientError> {
        // The worker belongs to the daemon, so the message has to travel there;
        // this process holds no handle to reach it with.
        let delivered = self.ipc.converse(ticket, text)?;
        self.refresh_now();
        Ok(delivered)
    }

    fn say(&self, ticket: &str, text: &str) -> Result<(), ClientError> {
        self.ipc.say(ticket, text)?;
        self.refresh_now();
        Ok(())
    }

    fn retry(&self, ticket: &str) -> Result<(), ClientError> {
        self.ipc.retry(ticket)?;
        self.refresh_now();
        Ok(())
    }

    fn note(&self, ticket: &str, text: &str) -> Result<String, ClientError> {
        let id = self.ipc.note(ticket, text)?;
        // The line has to be on the board before the panel redraws, or a
        // verdict written this frame would show up a tick late.
        self.refresh_now();
        Ok(id)
    }

    fn accept(&self, ticket: &str) -> Result<(), ClientError> {
        self.ipc.accept(ticket)?;
        self.refresh_now();
        Ok(())
    }

    fn stop(&self, ticket: &str) -> Result<(), ClientError> {
        self.ipc.stop(ticket)?;
        self.refresh_now();
        Ok(())
    }

    fn decide(&self, decision: &str, approve: bool) -> Result<(), ClientError> {
        self.ipc.decide(decision, approve)?;
        self.refresh_now();
        Ok(())
    }

    fn decide_scoped(
        &self,
        decision: &str,
        approve: bool,
        scope: aish_supervisor::decision::ApprovalScope,
    ) -> Result<(), ClientError> {
        self.ipc.decide_scoped(decision, approve, scope)?;
        self.refresh_now();
        Ok(())
    }

    fn undo(&self, auto: &str) -> Result<(), ClientError> {
        self.ipc.undo(auto)?;
        self.refresh_now();
        Ok(())
    }

    fn accept_plan(
        &self,
        thread: &aish_supervisor::domain::ThreadKey,
        goal: &str,
        steps: &[aish_supervisor::PlanStep],
    ) -> Result<Vec<String>, ClientError> {
        // The daemon answers with the ticket ids it created (`created`); a
        // re-applied plan creates none, which is an empty list and not an
        // error.
        let created = self.ipc.accept_plan(thread, goal, steps)?;
        self.refresh_now();
        Ok(created)
    }

    fn propose_watch(
        &self,
        spec: &aish_supervisor::watch::WatchSpec,
        why: &str,
    ) -> Result<String, ClientError> {
        let decision = self.ipc.propose_watch(spec, why)?;
        // The card must be on the board before the panel redraws, or pressing
        // `y` on the frame right after the proposal answers nothing.
        self.refresh_now();
        Ok(decision)
    }

    fn remove_watch(&self, watch: &str) -> Result<(), ClientError> {
        self.ipc.remove_watch(watch)?;
        self.refresh_now();
        Ok(())
    }

    fn record_command(&self, ok: bool) -> Result<(), ClientError> {
        // No `refresh_now`: the failure rate is sampled, not read back, and a
        // command outcome happens after every prompt line.
        self.ipc.record_command(ok)?;
        Ok(())
    }

    fn proactive_feedback(&self, signal: &str, kind: &str) -> Result<(), ClientError> {
        self.ipc.proactive_feedback(signal, kind)?;
        self.refresh_now();
        Ok(())
    }

    fn create_session(
        &self,
        thread: &aish_supervisor::domain::ThreadKey,
        goal: &str,
        priority: u8,
    ) -> Result<String, ClientError> {
        let id = self.ipc.create_session(thread, goal, priority)?;
        // A create changes the session list, which the panel draws from the
        // cache: leaving it stale would show the new session on the next
        // sampler tick instead of at once.
        self.refresh_now();
        Ok(id)
    }

    fn resume_session(&self, session: &str) -> Result<String, ClientError> {
        let id = self.ipc.resume_session(session)?;
        self.refresh_now();
        Ok(id)
    }

    fn stop_session(&self, session: &str) -> Result<(), ClientError> {
        self.ipc.stop_session(session)?;
        self.refresh_now();
        Ok(())
    }

    fn delete_session(&self, session: &str) -> Result<(), ClientError> {
        self.ipc.delete_session(session)?;
        // The row is gone, not merely idle, so the cached projection must be
        // resampled before the next frame: otherwise the panel would keep
        // drawing a session the person just deleted.
        self.refresh_now();
        Ok(())
    }

    fn sessions(&self) -> Result<Vec<aish_supervisor::hub::HubSession>, ClientError> {
        // Read from the cached projection: it is refreshed on every sampler
        // tick and after every session command, and a second socket round trip
        // per frame would be paid for data the same `View` already carries.
        Ok(self.cached_wire()?.hub)
    }

    fn view(&self) -> Result<View, ClientError> {
        Ok(wire_to_view(&self.cached_wire()?))
    }

    fn console(&self) -> Result<ConsoleData, ClientError> {
        Ok(console_from_wire(&self.cached_wire()?))
    }

    fn console_state(&self) -> Result<(View, ConsoleData), ClientError> {
        // One sample serves both halves: the ticket rows and the live columns
        // come back in the same `View` response, so reading them apart would
        // describe two different instants.
        let wire = self.cached_wire()?;
        Ok((wire_to_view(&wire), console_from_wire(&wire)))
    }

    fn output_tail(&self, ticket: &str, max_lines: usize) -> Vec<String> {
        // The daemon carries each row's output tail in the ViewWire (read
        // from its shared output ring), so the cached sample is the source.
        let guard = self.cache.state.lock();
        guard
            .wire
            .as_ref()
            .and_then(|wire| wire.rows.iter().find(|row| row.id == ticket))
            .map(|row| {
                if max_lines == 0 {
                    Vec::new()
                } else {
                    let skip = row.output_tail.len().saturating_sub(max_lines);
                    row.output_tail[skip..].to_vec()
                }
            })
            .unwrap_or_default()
    }

    fn output_blocks(&self, ticket: &str, max_blocks: usize) -> Vec<aish_core::OutputBlock> {
        // Like the line tail, the daemon carries this in the View sample: no
        // extra round trip, and the panel cannot see a block it will not also
        // see the next time the sample refreshes.
        let guard = self.cache.state.lock();
        guard
            .wire
            .as_ref()
            .and_then(|wire| wire.rows.iter().find(|row| row.id == ticket))
            .map(|row| {
                if max_blocks == 0 {
                    Vec::new()
                } else {
                    let skip = row.blocks_tail.len().saturating_sub(max_blocks);
                    row.blocks_tail[skip..].to_vec()
                }
            })
            .unwrap_or_default()
    }
}

/// Convert the wire projection into the local [`View`].
fn wire_to_view(wire: &ViewWire) -> View {
    let rows = wire
        .rows
        .iter()
        .map(|row| aish_supervisor::TicketRow {
            id: row.id.clone(),
            title: row.title.clone(),
            stage: parse_stage(&row.stage),
            retryable: row.retryable,
            detail: row.detail.clone(),
            question: row.question.clone(),
            thread: row.thread.clone(),
            worker: row.worker.clone(),
            goal: row.goal.clone(),
            acceptance: row.acceptance.clone(),
            review_body: row.review_body.clone(),
            priority: row.priority,
            started_at: row.started_at,
            blocked_by: row.blocked_by.clone(),
            dependency_held: row.dependency_held,
            waiting_on: row.waiting_on.clone(),
            workdir: row.workdir.clone(),
        })
        .collect();
    View::from_parts(rows, wire.pending_effects)
}

/// Parse the `format!("{stage:?}")` the wire carries back into a [`Stage`].
fn parse_stage(text: &str) -> Stage {
    match text {
        "Ended" => Stage::Ended,
        "Interrupted" => Stage::Interrupted,
        "Idle" => Stage::Idle,
        "Person(Answer)" => Stage::Person(aish_supervisor::stage::PersonAction::Answer),
        "Person(Review)" => Stage::Person(aish_supervisor::stage::PersonAction::Review),
        "Person(Blocked)" => Stage::Person(aish_supervisor::stage::PersonAction::Blocked),
        "Person(Failed)" => Stage::Person(aish_supervisor::stage::PersonAction::Failed),
        "Working { queued: true }" => Stage::Working { queued: true },
        "Working { queued: false }" => Stage::Working { queued: false },
        other => {
            // `format!("{:?}")` is stable within a build, but never guess on a
            // mismatch: a stage the parser does not know reads as working, the
            // safest middle state (retryable/stop still address it).
            tracing::debug!(%other, "unknown wire stage");
            Stage::Working { queued: false }
        }
    }
}

/// Convert the wire's live halves into the console's data.
///
/// A row whose enum field does not parse is dropped rather than guessed at: a
/// card shown with the wrong risk tier is worse than a card that is missing
/// until the daemon and the shell speak a common version.
fn console_from_wire(wire: &ViewWire) -> ConsoleData {
    let decisions = wire
        .decisions
        .iter()
        .filter_map(|decision| {
            Some(DecisionRecord {
                id: decision.id.clone(),
                kind: decision.kind.parse().ok()?,
                ticket: decision.ticket.clone(),
                tool: decision.tool.clone(),
                args_summary: decision.args_summary.clone(),
                target: String::new(),
                risk: decision.risk.parse().ok()?,
                why: decision.why.clone(),
                state: decision.state.parse().ok()?,
                at: decision.at,
                // The spec is what the detail overlay shows and what an
                // approval installs; dropping it would make the card text the
                // only record of what was proposed.
                spec: decision.watch.clone(),
                // The action a proactive card would perform on approval.
                action: decision.action.clone(),
                // Scopes are an answer's property, not the card's; the panel
                // renders a pending card the same either way.
                scope: aish_supervisor::decision::ApprovalScope::Once,
                requires_explicit_confirmation: decision.requires_explicit_confirmation,
            })
        })
        .collect();
    let auto = wire
        .auto
        .iter()
        .filter_map(|entry| {
            Some(DecisionRecord {
                id: entry.id.clone(),
                kind: aish_supervisor::decision::DecisionKind::DangerousTool,
                ticket: entry.ticket.clone(),
                tool: entry.tool.clone(),
                args_summary: entry.args_summary.clone(),
                target: String::new(),
                risk: entry.risk.parse().ok()?,
                why: entry.why.clone(),
                state: entry.state.parse().ok()?,
                at: entry.at,
                // An automatic verdict is only ever reached for a tool call, so
                // there is never a monitor spec on this side.
                spec: None,
                action: None,
                scope: aish_supervisor::decision::ApprovalScope::Once,
                requires_explicit_confirmation: false,
            })
        })
        .collect::<Vec<_>>();
    let sessions = wire
        .sessions
        .iter()
        .filter_map(|session| {
            Some(LiveSessionRow {
                ticket: session.ticket.clone(),
                worker: session.worker.clone(),
                task: session.task.clone(),
                state: session.state.parse().ok()?,
                ctx_percent: session.ctx_percent,
                approval: session.approval.clone(),
                // The handoff text is the supervisor's, not the board's: a
                // session's context never enters a projection that a panel
                // reads. The count is enough to show that a relay happened.
                handoff: None,
                relays: session.relays,
                tools: session
                    .tools
                    .iter()
                    .map(|call| aish_supervisor::session::ToolCall {
                        name: call.name.clone(),
                        target: call.target.clone(),
                        ok: call.ok,
                        at: call.at,
                    })
                    .collect(),
                artifacts: session.artifacts.clone(),
            })
        })
        .collect();
    let watch = wire
        .watch
        .iter()
        .map(|item| WatchItem {
            id: item.id.clone(),
            name: item.name.clone(),
            value: item.value,
            unit: item.unit.clone(),
            limit: item.limit,
            above_is_bad: item.above_is_bad,
            history: item.history.clone(),
            at: item.at,
            // An unknown-origin string is read as a machine signal, the
            // conservative default: the panel then offers no "remove" action
            // for a watch it does not know the provenance of.
            origin: item.origin.parse().unwrap_or_default(),
            kind: item.kind,
            note: item.note.clone(),
            command: item.command.clone(),
            interval_secs: item.interval_secs,
            priority: item.priority,
            failed: item.failed,
        })
        .collect();
    let schedule = wire
        .schedule
        .iter()
        .filter_map(|entry| {
            Some(ScheduledRow {
                id: entry.id.clone(),
                task: entry.task.clone(),
                kind: entry.kind.parse().ok()?,
                period: entry.period.clone(),
                due_in: entry.due_in,
                thread: entry.thread.clone(),
                once: entry.once,
                runs: entry.runs,
                last_run: entry.last_run.clone(),
            })
        })
        .collect::<Vec<_>>();
    ConsoleData {
        decisions,
        undoable: wire
            .auto
            .iter()
            .filter(|entry| entry.undoable)
            .map(|entry| entry.id.clone())
            .collect(),
        auto,
        schedule,
        sessions,
        watch,
        notices: wire.notices.clone(),
        hub: wire.hub.clone(),
        // The daemon's own ladder, carried over the wire: it is the process that
        // dispatches, so its roster is the one the title bar must show. The
        // shell's probe is never taken in daemon mode.
        backends: wire.backends.clone(),
        proactive: wire.proactive.clone(),
    }
}

/// Ticket id → the console's short session label, and back.
///
/// Both directions are needed: the board draws `s1` and the supervisor's API
/// speaks ticket ids, so a key press has to cross back. A label is assigned on
/// first sight and never moves afterwards: renumbering when a session ends
/// would point `s1` at different work from one frame to the next, which is
/// exactly what a person reading the board cannot afford.
#[derive(Debug, Default)]
pub(crate) struct SessionLabels {
    by_ticket: HashMap<String, String>,
    /// The next number to hand out; monotonic within one panel.
    next: usize,
}

impl SessionLabels {
    /// The label for `ticket`, minting one on first sight.
    pub(crate) fn assign(&mut self, ticket: &str) -> String {
        if let Some(label) = self.by_ticket.get(ticket) {
            return label.clone();
        }
        self.next += 1;
        let label = format!("s{}", self.next);
        self.by_ticket.insert(ticket.to_string(), label.clone());
        label
    }

    /// The ticket a label stands for.
    pub(crate) fn ticket_of(&self, label: &str) -> Option<&str> {
        self.by_ticket
            .iter()
            .find(|(_, minted)| minted.as_str() == label)
            .map(|(ticket, _)| ticket.as_str())
    }

    /// Mint labels for every ticket on the board, in the order the board lists
    /// them, so the numbering follows what a person watches appear.
    pub(crate) fn prime(
        &mut self,
        view: &aish_supervisor::View,
        console: &crate::supervisor_client::ConsoleData,
    ) {
        for row in console.sessions.iter() {
            self.assign(&row.ticket);
        }
        for row in view.rows() {
            self.assign(&row.id);
        }
        for decision in console.decisions.iter() {
            if !decision.ticket.is_empty() {
                self.assign(&decision.ticket);
            }
        }
    }

    /// Forget labels nothing on the board refers to any more.
    ///
    /// A finished session is gone from every later frame, so remembering it
    /// would only grow the map for the life of the panel.
    pub(crate) fn retain(&mut self, alive: impl Fn(&str) -> bool) {
        self.by_ticket.retain(|ticket, _| alive(ticket));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aish_supervisor::decision::{DecisionState, RiskTier};
    use aish_supervisor::domain::{Actor, ThreadKey, TriggerKind};

    fn trigger(id: &str) -> Trigger {
        Trigger {
            id: id.into(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: "task".into(),
            thread: ThreadKey("s".into()),
            acceptance: Vec::new(),
            at: 0,
        }
    }

    #[test]
    fn in_process_client_creates_a_ticket_via_receive() {
        let client = InProcessClient::new(
            std::sync::Arc::new(Supervisor::new()),
            std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
        );
        let handoff = client.receive(&trigger("t-1")).unwrap();
        assert!(handoff.created, "the first request starts a ticket");
        assert_eq!(handoff.effect, "created");
        assert_eq!(handoff.tickets, vec!["tk-t-1".to_string()]);
        let view = client.view().unwrap();
        assert_eq!(view.rows().len(), 1);
        assert_eq!(view.rows()[0].id, "tk-t-1");
        assert!(matches!(view.rows()[0].stage, Stage::Working { .. }));
    }

    /// The in-process host answers the same handoff the daemon does, so a
    /// duplicate is visible in local mode too.
    #[test]
    fn in_process_client_reports_a_duplicate_handoff() {
        let client = InProcessClient::new(
            std::sync::Arc::new(Supervisor::new()),
            std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
        );
        client.receive(&trigger("t-1")).unwrap();
        let duplicate = client.receive(&trigger("t-1")).unwrap();
        assert!(!duplicate.created, "no second ticket: {duplicate:?}");
        assert_eq!(duplicate.effect, "duplicate");
        assert_eq!(duplicate.tickets, vec!["tk-t-1".to_string()]);
        assert_eq!(client.view().unwrap().rows().len(), 1);
    }

    /// F4.5: local mode must refuse to register a timer, with a message that
    /// names the daemon requirement. The in-process supervisor has no clock,
    /// so an accepted timer would silently never fire.
    #[test]
    fn in_process_client_refuses_to_register_a_timer() {
        let client = InProcessClient::new(
            std::sync::Arc::new(Supervisor::new()),
            std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
        );
        let timer = aish_supervisor::TimerSpec {
            id: "timer-local".into(),
            task: "check CI".into(),
            every_seconds: 30,
            thread: "s".into(),
            next_due: 0,
            kind: aish_supervisor::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        };
        let error = client.schedule(&timer).expect_err("local mode must refuse");
        let text = error.to_string();
        assert!(
            text.to_lowercase().contains("daemon"),
            "the refusal must name the daemon requirement: {text}"
        );
    }

    /// F4.5: with no timer registered, unscheduling is a clean "not there"
    /// rather than an error.
    #[test]
    fn in_process_client_unschedule_without_a_timer_reports_absent() {
        let client = InProcessClient::new(
            std::sync::Arc::new(Supervisor::new()),
            std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
        );
        assert!(!client.unschedule("no-such-timer").unwrap());
    }

    #[test]
    fn in_process_client_answers_a_card_and_undoes_an_auto_verdict() {
        use aish_supervisor::decision::{ApprovalOutcome, NewDecision};

        let supervisor = std::sync::Arc::new(Supervisor::new());
        let client = InProcessClient::new(
            std::sync::Arc::clone(&supervisor),
            std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
        );
        // A human question, answered through the seam the panel uses.
        let card = supervisor.request_decision(NewDecision::tool("tk-1", "bash", RiskTier::High));
        assert_eq!(client.console().unwrap().decisions.len(), 1);
        client.decide(&card, true).unwrap();
        assert_eq!(
            supervisor.decision(&card).map(|d| d.state),
            Some(DecisionState::Approved)
        );
        // Answering twice is refused, not silently accepted.
        assert!(client.decide(&card, false).is_err());

        // An automatic verdict lands in its own list and can be undone while
        // the window is open.
        let auto = supervisor.record_auto_decision(
            NewDecision::tool("tk-1", "read_file", RiskTier::Low),
            ApprovalOutcome::Approved,
        );
        let console = client.console().unwrap();
        assert_eq!(console.auto.len(), 1);
        assert_eq!(console.auto[0].id, auto);
        assert_eq!(console.undoable, vec![auto.clone()]);
        assert!(console.decisions.iter().all(|d| d.id != auto));
        client.undo(&auto).unwrap();
        assert!(supervisor
            .pending_decisions()
            .iter()
            .any(|d| d.id.starts_with(aish_supervisor::AUTO_UNDO_PREFIX)));
    }

    #[test]
    fn in_process_client_records_proactive_feedback_and_refuses_unknown_signals() {
        use aish_supervisor::proactive::{
            CategoryPolicy, ProactiveCategory, ProactiveMode, ProactivePolicy, ProactiveSignal,
        };
        use aish_supervisor::watch::WatchBreach;

        let supervisor = std::sync::Arc::new(Supervisor::new());
        let mut policy = ProactivePolicy {
            mode: ProactiveMode::Active,
            ..ProactivePolicy::default()
        };
        policy.categories.insert(
            ProactiveCategory::Watch,
            CategoryPolicy {
                enabled: true,
                ..CategoryPolicy::default()
            },
        );
        supervisor.set_proactive_policy(policy);
        let signal = ProactiveSignal::watch_breach(
            &WatchBreach {
                id: "disk".into(),
                name: "disk /".into(),
                value: "95%".into(),
                limit: "90%".into(),
                above: true,
            },
            100,
        );
        let decision = supervisor
            .observe_proactive_signal(signal)
            .expect("active watch signal is recorded");
        let client = InProcessClient::new(
            std::sync::Arc::clone(&supervisor),
            std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
        );
        client
            .proactive_feedback(&decision.signal_id, "useful")
            .expect("known signal accepts feedback");
        assert_eq!(
            supervisor.proactive_feedback().len(),
            1,
            "the feedback reached the supervisor state"
        );
        assert!(
            client
                .proactive_feedback(&decision.signal_id, "not-a-kind")
                .is_err(),
            "an unknown feedback kind is refused"
        );
        assert!(
            client
                .proactive_feedback("unknown-signal", "useful")
                .is_err(),
            "an unknown signal is refused"
        );
        let console = client.console().unwrap();
        assert_eq!(console.proactive.mode, "active");
        assert_eq!(console.proactive.recent_log.len(), 1);
    }

    #[test]
    fn in_process_console_carries_sessions_and_watch() {
        use aish_supervisor::session::{update, SessionState};
        use aish_supervisor::watch::{WatchItem, WatchKind, WatchSpec};

        let supervisor = std::sync::Arc::new(Supervisor::new());
        let table = aish_supervisor::session::new_table();
        update(&table, "tk-1", "backup", |row| {
            row.state = SessionState::Running;
            row.ctx_percent = 42;
        });
        supervisor.set_sessions(table);
        supervisor.set_watch(vec![WatchItem::define(
            &WatchSpec::new("disk", "disk /", WatchKind::Disk, "%", 90.0, true),
            aish_supervisor::watch::WatchOrigin::Default,
            10,
        )]);
        let client = InProcessClient::new(
            std::sync::Arc::clone(&supervisor),
            std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
        );
        let (view, console) = client.console_state().unwrap();
        assert!(view.rows().is_empty());
        assert_eq!(console.sessions.len(), 1);
        assert_eq!(console.sessions[0].ctx_percent, 42);
        assert_eq!(console.watch[0].name, "disk /");
        // A never-sampled watch shows no reading rather than a zero.
        assert!(console.watch[0].is_pending());
    }

    #[test]
    fn in_process_client_drives_the_session_lifecycle_and_reports_it() {
        let supervisor = std::sync::Arc::new(Supervisor::new());
        let client = InProcessClient::new(
            std::sync::Arc::clone(&supervisor),
            std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
        );
        let thread = ThreadKey("sess".into());
        let id = client
            .create_session(&thread, "fix the parser", 0)
            .expect("created");
        // Re-planning the same goal attaches to the same session.
        assert_eq!(
            client.create_session(&thread, "fix the parser", 0).unwrap(),
            id
        );
        let sessions = client.sessions().expect("listed");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, id);
        // The console's hub half is the same projection, so a host that only
        // reads `console_state` still sees where the session is in its life.
        let (_, console) = client.console_state().unwrap();
        assert_eq!(console.hub.len(), 1);
        assert_eq!(
            console.hub[0].lifecycle,
            aish_supervisor::hub::SessionLifecycle::Idle
        );

        client.stop_session(&id).expect("stopped");
        // A stop keeps the session resumable rather than ending it.
        client.resume_session(&id).expect("resumable");
        let (_, console) = client.console_state().unwrap();
        assert_eq!(
            console.hub[0].lifecycle,
            aish_supervisor::hub::SessionLifecycle::Idle
        );
    }

    /// The one thing a delete promises that a stop does not: afterwards the
    /// session is gone from every projection, and a resume is a refusal rather
    /// than a revival. Asserting the stop's opposite here is what keeps the two
    /// commands from being collapsed into one by a later refactor.
    #[test]
    fn in_process_client_deletes_a_session_for_good() {
        let supervisor = std::sync::Arc::new(Supervisor::new());
        let client = InProcessClient::new(
            std::sync::Arc::clone(&supervisor),
            std::sync::Arc::new(parking_lot::Mutex::new(Default::default())),
        );
        let thread = ThreadKey("sess".into());
        let id = client
            .create_session(&thread, "throwaway work", 0)
            .expect("created");
        assert_eq!(client.sessions().expect("listed").len(), 1);

        client.delete_session(&id).expect("deleted");

        // Not idle, not done: absent.
        assert!(client.sessions().expect("listed").is_empty());
        let (view, console) = client.console_state().unwrap();
        assert!(console.hub.is_empty(), "the console still shows it");
        assert!(!view.rows().iter().any(|row| row.id == id));
        assert!(
            client.delete_session(&id).is_err(),
            "a second delete must not be a silent success"
        );
        assert!(
            client.resume_session(&id).is_err(),
            "a deleted session has nothing to resume"
        );
    }

    #[test]
    fn the_hub_wire_half_reaches_the_console() {
        let session = aish_supervisor::hub::HubSession {
            id: "tk-s-1".into(),
            title: "fix the parser".into(),
            lifecycle: aish_supervisor::hub::SessionLifecycle::Done,
            wait: None,
            goal: "fix the parser".into(),
            worker: "aish-exec".into(),
            card: None,
            relays: 0,
            ctx_percent: 0,
            updated_at: 7,
        };
        let wire = ViewWire {
            hub: vec![session.clone()],
            ..Default::default()
        };
        let console = console_from_wire(&wire);
        assert_eq!(console.hub, vec![session]);
    }

    #[test]
    fn wire_live_halves_become_console_data() {
        let wire = ViewWire {
            decisions: vec![aish_supervisor::daemon::DecisionWire {
                id: "d-1".into(),
                kind: "dangerous_tool".into(),
                ticket: "tk-1".into(),
                tool: "bash".into(),
                args_summary: "rm -rf /tmp/x".into(),
                risk: "high".into(),
                why: "destructive".into(),
                state: "pending".into(),
                at: 20,
                watch: None,
                action: None,
                requires_explicit_confirmation: false,
            }],
            auto: vec![aish_supervisor::daemon::AutoWire {
                id: "au-d-2".into(),
                ticket: "tk-1".into(),
                tool: "read_file".into(),
                args_summary: "~/.kube/config".into(),
                risk: "low".into(),
                state: "approved".into(),
                why: String::new(),
                at: 21,
                undoable: true,
            }],
            sessions: vec![aish_supervisor::daemon::SessionWire {
                ticket: "tk-1".into(),
                worker: "aish".into(),
                task: "backup".into(),
                state: "waiting".into(),
                lifecycle: "waiting".into(),
                card: "did: backed up the token".into(),
                ctx_percent: 41,
                approval: Some("bash rm -rf /tmp/x".into()),
                relays: 2,
                tools: vec![aish_supervisor::daemon::ToolCallWire {
                    name: "bash".into(),
                    target: "rm -rf /tmp/x".into(),
                    ok: None,
                    at: 22,
                }],
                artifacts: vec!["/work/report.md".into()],
            }],
            watch: vec![aish_supervisor::daemon::WatchWire {
                id: "disk".into(),
                name: "disk /".into(),
                value: 71.0,
                unit: "%".into(),
                limit: 90.0,
                above_is_bad: true,
                history: vec![70.0, 71.0],
                at: 23,
                bad: false,
                origin: "default".into(),
                kind: aish_supervisor::watch::WatchKind::Disk,
                note: String::new(),
                pending: false,
                display: "71%".into(),
                failed: false,
                command: String::new(),
                interval_secs: 0,
                priority: 0,
            }],
            backends: "omp, aish-exec, aish".into(),
            ..Default::default()
        };
        let console = console_from_wire(&wire);
        assert_eq!(console.decisions.len(), 1);
        assert_eq!(console.decisions[0].state, DecisionState::Pending);
        assert_eq!(console.decisions[0].risk, RiskTier::High);
        assert_eq!(console.auto.len(), 1);
        assert_eq!(console.auto[0].state, DecisionState::Approved);
        assert_eq!(console.undoable, vec!["au-d-2".to_string()]);
        // A parked approval is what the row shows as `◆ 等审批`, and the relay
        // count is the only trace the board keeps of a handoff.
        assert_eq!(
            console.sessions[0].state,
            aish_supervisor::session::SessionState::Waiting
        );
        assert_eq!(
            console.sessions[0].approval.as_deref(),
            Some("bash rm -rf /tmp/x")
        );
        assert_eq!(console.sessions[0].relays, 2);
        assert_eq!(console.sessions[0].tools[0].target, "rm -rf /tmp/x");
        // The handoff text never crosses the wire, so the projection has none.
        assert!(console.sessions[0].handoff.is_none());
        assert_eq!(console.sessions[0].ctx_percent, 41);
        assert!(!console.watch[0].is_bad());
        assert_eq!(console.watch[0].note, "");
        assert_eq!(console.watch[0].display_value(), "71%");
        // The ladder is the daemon's own answer, carried verbatim: the panel has
        // no probe of its own in daemon mode, so re-deriving it here would be a
        // second, possibly different, answer to "who will run this ticket".
        assert_eq!(console.backends, wire.backends);
    }

    #[test]
    fn wire_stage_parsing_covers_every_variant() {
        assert!(matches!(parse_stage("Ended"), Stage::Ended));
        assert!(matches!(parse_stage("Idle"), Stage::Idle));
        assert!(matches!(
            parse_stage("Person(Answer)"),
            Stage::Person(aish_supervisor::stage::PersonAction::Answer)
        ));
        assert!(matches!(
            parse_stage("Working { queued: true }"),
            Stage::Working { queued: true }
        ));
        assert!(matches!(
            parse_stage("Working { queued: false }"),
            Stage::Working { queued: false }
        ));
        assert!(matches!(parse_stage("??"), Stage::Working { .. }));
    }

    #[test]
    fn wire_to_view_keeps_fields_and_counts() {
        let wire = ViewWire {
            rows: vec![aish_supervisor::daemon::TicketRowWire {
                id: "tk-x".into(),
                title: "T".into(),
                stage: "Working { queued: false }".into(),
                retryable: false,
                detail: "d".into(),
                question: None,
                thread: "s".into(),
                worker: "aish".into(),
                goal: String::new(),
                acceptance: Vec::new(),
                review_body: String::new(),
                priority: 0,
                started_at: 0,
                blocked_by: String::new(),
                dependency_held: false,
                waiting_on: Vec::new(),
                workdir: "/tmp/aish-project".into(),
                output_tail: vec!["[worker] start: t".into()],
                blocks_tail: Vec::new(),
            }],
            pending_effects: 2,
            waiting_count: 0,
            open_count: 1,
            summary: "s".into(),
            ..Default::default()
        };
        let view = wire_to_view(&wire);
        assert_eq!(view.rows().len(), 1);
        assert_eq!(view.rows()[0].worker, "aish");
        assert_eq!(view.rows()[0].workdir, "/tmp/aish-project");
        assert_eq!(view.pending_effects(), 2);
    }

    #[test]
    fn daemon_client_output_tail_reads_the_cached_wire() {
        let ipc = aish_supervisor::daemon::DaemonClient::new("nonexistent.sock".into());
        // Built without `new`: the refresher would overwrite the injected
        // sample with whatever a missing socket reports, and this test is
        // about the projection, not the round trip.
        let host = DaemonClientHost {
            ipc,
            cache: std::sync::Arc::new(DaemonCache::new()),
        };
        let wire = ViewWire {
            rows: vec![aish_supervisor::daemon::TicketRowWire {
                id: "tk-1".into(),
                title: "T".into(),
                stage: "Idle".into(),
                retryable: false,
                detail: "d".into(),
                question: None,
                thread: "s".into(),
                worker: "aish".into(),
                goal: String::new(),
                acceptance: Vec::new(),
                review_body: String::new(),
                priority: 0,
                started_at: 0,
                blocked_by: String::new(),
                dependency_held: false,
                waiting_on: Vec::new(),
                workdir: String::new(),
                output_tail: vec!["a".into(), "b".into(), "c".into()],
                blocks_tail: Vec::new(),
            }],
            pending_effects: 0,
            waiting_count: 0,
            open_count: 1,
            summary: "s".into(),
            ..Default::default()
        };
        host.cache.state.lock().wire = Some(wire);
        assert_eq!(host.output_tail("tk-1", 10), vec!["a", "b", "c"]);
        assert_eq!(host.output_tail("tk-1", 2), vec!["b", "c"]);
        assert!(host.output_tail("tk-missing", 5).is_empty());
    }

    #[test]
    fn a_daemon_with_no_answer_yields_an_error_not_a_hang() {
        // No socket at this path, so every read fails. The panel must still
        // get an answer: an unreachable supervisor is an empty board, and a
        // reader parked here would freeze the terminal.
        let ipc = aish_supervisor::daemon::DaemonClient::new("nonexistent.sock".into());
        let host = DaemonClientHost::new(ipc);
        let started = std::time::Instant::now();
        assert!(host.view().is_err());
        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        assert!(host.console_state().is_err());
    }

    /// A sample that was already in flight when a write landed must not clear
    /// the forced resample: the board it carries predates the write.
    #[test]
    fn an_in_flight_sample_does_not_clear_a_forced_resample() {
        let mut state = DaemonCacheState::default();
        state.store(0, Ok(ViewWire::default()));
        assert!(!state.forced);

        state.force();
        assert!(state.forced);
        // The refresher was already waiting on a sample that began before the
        // write, so its result is the old board.
        state.store(0, Ok(ViewWire::default()));
        assert!(state.forced, "an old sample cleared the new demand");

        // Only the sample that started after the write settles it.
        let generation = state.generation;
        state.store(generation, Ok(ViewWire::default()));
        assert!(!state.forced);
    }

    #[test]
    fn waiting_on_survives_the_wire_both_ways() {
        let wire = ViewWire {
            rows: vec![aish_supervisor::daemon::TicketRowWire {
                id: "tk-2".into(),
                title: "verify".into(),
                stage: "Idle".into(),
                retryable: false,
                detail: String::new(),
                question: None,
                thread: "s".into(),
                worker: String::new(),
                goal: String::new(),
                acceptance: Vec::new(),
                review_body: String::new(),
                priority: 0,
                started_at: 0,
                blocked_by: String::new(),
                dependency_held: false,
                waiting_on: vec!["tk-1".into()],
                workdir: String::new(),
                output_tail: Vec::new(),
                blocks_tail: Vec::new(),
            }],
            ..Default::default()
        };
        let view = wire_to_view(&wire);
        assert_eq!(view.rows()[0].waiting_on, vec!["tk-1".to_string()]);
        // And back: the wire the shell builds from a local view keeps the edge.
        let again: aish_supervisor::daemon::TicketRowWire =
            aish_supervisor::daemon::TicketRowWire::from(&view.rows()[0]);
        assert_eq!(again.waiting_on, vec!["tk-1".to_string()]);
    }
}
