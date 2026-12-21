//! The resident runtime: a pass loop and the worker tasks behind it.
//!
//! The supervisor is a state machine with no clock; this module gives it one.
//! Two layers, deliberately separate:
//!
//! * **pass** (synchronous, serial): drain the effect queue, hand each effect to
//!   the executor, and let the engine advance. Never blocks on a worker.
//! * **worker** (asynchronous, one task per ticket): owns its own
//!   [`aish_llm::LlmSession`] and reports back when it ends.
//!
//! The split is what makes the supervisor usable while work is in flight: a
//! slow worker cannot stall the pass that would start the next one, and a
//! crashed worker cannot leave a slot held.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;

pub use crate::worker_channel::WorkerControl;

use crate::domain::{Report, ReportState};
use crate::engine::{Effect, Outcome, QueuedEffect};
use crate::Supervisor;

/// Asks a running worker to stop.
///
/// Stopping used to mean removing the runtime's bookkeeping entry, which freed
/// the slot while the worker kept burning a model call in the background: the
/// ticket said `stopped` and the work continued anyway. A token is the smallest
/// thing that lets the worker itself notice and exit, so the two cannot
/// disagree.
///
/// The token is cooperative by design. Nothing here can kill a thread; what it
/// can do is let every blocking point a worker has — the model stream, a shell
/// command, a child process — check one flag and return.
///
/// A turn whose expensive part is not a poll loop (a `spawn`ed model turn, a
/// child process waiting on a socket) registers a listener instead of polling:
/// [`CancelToken::on_cancel`] runs the listener on the thread that stops the
/// turn, so the stop is immediate rather than up to one poll interval late.
/// Polling alone was enough to *show* a stop and not enough to perform one.
#[derive(Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    /// What to do the moment a stop lands, in registration order.
    ///
    /// Shared, so a `CancelToken` clone registers and fires against the same
    /// list: the runtime hands the same token to the executor and keeps it in
    /// its slot map, and a stop must reach listeners registered through
    /// either handle.
    listeners: Arc<parking_lot::Mutex<Vec<CancelListener>>>,
}

type CancelListener = Arc<dyn Fn() + Send + Sync>;

impl std::fmt::Debug for CancelToken {
    /// `listeners` holds closures, so the derived form does not exist; the
    /// cancelled flag is the only part worth printing.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancelToken {
    /// A fresh, uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Run `listener` when the token is cancelled.
    ///
    /// An already-cancelled token runs it at once, so a stop that landed
    /// between "the worker started" and "the worker registered" is never lost.
    /// Listeners must be cheap and must not block on the supervisor: they are
    /// called with the state lock released, but still on a stop's own thread.
    pub fn on_cancel(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        // Registered under the same lock `cancel` fires with, so a stop cannot
        // slip between the flag check and the insert and never run it.
        let mut listeners = self.listeners.lock();
        if self.is_cancelled() {
            drop(listeners);
            listener();
            return;
        }
        listeners.push(listener);
    }

    /// Ask the worker to stop.
    pub fn cancel(&self) {
        // `swap` makes the listeners fire once: two stops (a person's, then the
        // watchdog's) must not cancel the same session twice.
        if self
            .cancelled
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let listeners: Vec<_> = self.listeners.lock().drain(..).collect();
        for listener in listeners {
            listener();
        }
    }

    /// Whether a stop was requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether both handles name the same stop switch.
    ///
    /// A ticket can be stopped and relaunched (the watchdog does exactly that),
    /// so two worker threads may exist for one ticket for a moment. A thread
    /// must only retire *its own* bookkeeping entry, or the cancelled turn
    /// would erase the slot of the worker that replaced it.
    pub fn same_as(&self, other: &CancelToken) -> bool {
        Arc::ptr_eq(&self.cancelled, &other.cancelled)
    }
}

/// How the runtime runs one assignment.
///
/// Implemented by the shell (which owns the LLM session) and by tests. It is
/// synchronous: an implementation blocks for the whole turn, and the caller is
/// responsible for running it somewhere that can afford to block.
pub trait Executor: Send + Sync {
    /// Run `prompt` for a ticket and return what the worker said.
    ///
    /// Returning `Err` means the worker could not run at all (no session, a
    /// spawn that panicked, every agent refusing); the runtime turns that into
    /// a failed report so the ticket still reaches a person instead of
    /// vanishing.
    ///
    /// `cancel` is the supervisor's stop request. A worker that notices it must
    /// stop promptly and return; its result is then discarded, because the
    /// ticket it belonged to is already over.
    fn run(&self, ticket_id: &str, prompt: &str, cancel: &CancelToken) -> Result<Delivery, String>;

    /// Tell the executor what the ticket's work was authorized to be about.
    ///
    /// The runtime holds the ticket; the executor's approval callback only holds
    /// a turn. Without this the callback cannot answer "is this action part of
    /// the task", so a MEDIUM call would be approved on its tier alone. The
    /// default does nothing, which keeps a test double trivial.
    fn set_mandate(&self, _ticket_id: &str, _scope: String, _acceptance: Vec<String>) {}

    /// Give the executor the ticket's project directory for this and later
    /// turns. The default does nothing so test doubles stay trivial.
    fn set_workdir(&self, _ticket_id: &str, _workdir: Option<std::path::PathBuf>) {}
}

/// One worker turn's result: what it said, and who said it.
///
/// The worker's name is carried out rather than looked up later because only
/// the executor knows it — the supervisor stopped deciding that the moment the
/// ladder was introduced. The panel shows it on the ticket's card, because
/// "why is this result wrong" is answered first by who produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    /// The worker's report.
    pub report: Report,
    /// `aish`, `claude`, `aish-exec`, … Empty when nothing ran.
    pub worker: String,
    /// The handoff text a successor session should start from.
    ///
    /// Present only when the turn ended because its context window was close to
    /// full (one ticket, one turn). The supervisor starts one fresh session
    /// for the same ticket with this text as its input, so the work continues
    /// instead of dying with the window. `None` means the turn ended on its own
    /// terms and nothing follows it.
    /// The handoff text is used only when a fresh session must continue work.
    pub relay: Option<String>,
    /// The worker's bounded final answer, separate from the one-line report.
    ///
    /// `report.summary` is for the board row; it must not replace evidence in
    /// the review card.
    pub result_body: Option<String>,
    /// Whether a worker answered and is still listening for another message.
    ///
    /// The supervisor marks the ticket `conversing` from this, which is what
    /// keeps the runtime slot — and with it the worker process — alive past the
    /// delivery. Without the flag the ticket reads as finished work and the
    /// worker is reaped, so the next message has nobody to reach.
    ///
    /// A bare `bool` rather than the handle: the executor keeps the handle (it
    /// owns the process), and the supervisor only has to know that the
    /// conversation is open.
    pub conversing: bool,
    /// Whether this turn actually executed a literal direct command. Completion
    /// handling may auto-end only such a turn, never an executor follow-up on a
    /// ticket that happened to start as a direct command.
    pub direct_command: bool,
}

impl Delivery {
    /// A delivery from the built-in loop.
    pub fn built_in(report: Report) -> Self {
        Self {
            report,
            worker: "aish".to_string(),
            relay: None,
            result_body: None,
            conversing: false,
            direct_command: false,
        }
    }

    /// A delivery that hands its work to a successor session.
    pub fn relayed(report: Report, worker: impl Into<String>, handoff: String) -> Self {
        Self {
            report,
            worker: worker.into(),
            relay: Some(handoff),
            result_body: None,
            conversing: false,
            direct_command: false,
        }
    }
}

/// What a pass did, for logging and tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassOutcome {
    /// Effects handed to the executor.
    pub dispatched: usize,
    /// Effects that could not start (no slot).
    pub deferred: usize,
}

/// Owns the pass loop's bookkeeping and the live worker slots.
///
/// The executor is **not** stored: it is passed to [`Runtime::pass`], because
/// the thing that runs a worker (the shell's AI handler) is borrowed for the
/// duration of a turn and must not outlive it or be shared across threads.
pub struct Runtime {
    supervisor: Arc<Supervisor>,
    workers: Arc<Mutex<HashMap<String, WorkerSlot>>>,
    /// Texts handed to a running child whose turn has not settled yet.
    ///
    /// A steer is consumed from the supervisor's input table when it is
    /// written, so a turn that ends in failure would drop the person's
    /// message. This entry is what [`Self::recover_steers`] re-queues then.
    steered: Arc<Mutex<HashMap<String, Vec<String>>>>,
    /// Called after every completed worker turn, so a report that lands while
    /// the shell is blocked on input still reaches disk.
    on_report: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Clone, Default)]
struct WorkerSlot {
    running: bool,
    /// The stop switch for this worker, so a later `Cancel` can reach the
    /// thread that is actually running rather than only its bookkeeping entry.
    cancel: CancelToken,
    /// A direct handle to the worker process, when the executor runs one.
    ///
    /// The cancel token is cooperative: it can only reach a worker that polls
    /// it. A process-backed worker also needs its *child* signalled, and only
    /// the executor holds that handle — so it registers one here right after
    /// spawn. `None` for an in-process turn, which has nothing to signal.
    control: Option<Arc<dyn WorkerControl>>,
}

impl Runtime {
    /// Build a runtime over a supervisor.
    pub fn new(supervisor: Arc<Supervisor>) -> Self {
        Self {
            supervisor,
            workers: Arc::new(Mutex::new(HashMap::new())),
            steered: Arc::new(Mutex::new(HashMap::new())),
            on_report: Arc::new(|| {}),
        }
    }

    /// Install a callback that runs after every worker report.
    pub fn with_report_hook(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_report = hook;
        self
    }

    /// The supervisor this runtime drives.
    pub fn supervisor(&self) -> &Arc<Supervisor> {
        &self.supervisor
    }

    /// Run one pass: dispatch effects until the queue drains or a slot refuses.
    ///
    /// This is the resident loop's body and also what a key press can call to
    /// make the UI react immediately instead of waiting for the next tick.
    ///
    /// Slots are counted per pass: a worker that finishes inside the pass
    /// still held a slot while it ran, so the concurrency limit means "at most
    /// N workers at once" rather than "at most N workers per pass".
    pub fn pass(&self, executor: &dyn Executor) -> PassOutcome {
        let mut outcome = PassOutcome::default();
        let mut used_this_pass = 0usize;
        // Bounded so a queue that keeps deferring cannot spin forever: at most
        // one full queue's worth of attempts per pass.
        let budget = self.supervisor.view().pending_effects().max(1) + 1;
        for _ in 0..budget {
            let Some(effect) = self.supervisor.next_effect() else {
                break;
            };
            match self.dispatch(effect, used_this_pass, executor) {
                Dispatch::Done { took_slot } => {
                    outcome.dispatched += 1;
                    if took_slot {
                        used_this_pass += 1;
                    }
                }
                Dispatch::Deferred(effect) => {
                    self.supervisor.settle_effect(effect, Outcome::Later);
                    outcome.deferred += 1;
                }
                // Nothing ran and nothing was queued: the effect named work
                // that no longer exists. It is already gone from the queue, so
                // there is no outcome to record.
                Dispatch::Settled => {}
            }
        }
        outcome
    }

    fn dispatch(
        &self,
        effect: QueuedEffect,
        used_this_pass: usize,
        executor: &dyn Executor,
    ) -> Dispatch {
        match &effect.effect {
            Effect::Launch { ticket_id } => {
                // A launch exists to run the ticket's unread input. When there
                // is none — the turn that beat this effect already took it — a
                // worker would start with an empty prompt, take an assignment
                // row and a slot, and report "no input to run", which the
                // board shows as a real (if empty) result. Drop the effect
                // instead: no assignment, no report, no slot.
                if !self.supervisor.has_unread_input(ticket_id) {
                    tracing::debug!(
                        %ticket_id,
                        "supervisor: dropped a launch with no unread input"
                    );
                    return Dispatch::Settled;
                }
                // The pass's own budget is checked first: the supervisor's
                // running set is released as soon as a worker reports, so it
                // cannot bound a pass on its own.
                if used_this_pass >= crate::MAX_WORKERS {
                    return Dispatch::Deferred(effect);
                }
                // A slot is taken before the worker starts, so a queued launch
                // cannot be raced by another pass.
                if !self.supervisor.assignment_started(ticket_id, false) {
                    return Dispatch::Deferred(effect);
                }
                self.spawn_worker(ticket_id, executor);
                Dispatch::Done { took_slot: true }
            }
            Effect::Deliver { ticket_id } => {
                // Same rule as a launch: a deliver hands new input to a turn.
                // Once the input is read, the effect has nothing to hand over,
                // and starting a turn for it can only produce "no input".
                if !self.supervisor.has_unread_input(ticket_id) {
                    tracing::debug!(
                        %ticket_id,
                        "supervisor: dropped a deliver with no unread input"
                    );
                    return Dispatch::Settled;
                }
                // Same guard as `pass_detached`: a deliver for a ticket whose
                // worker is already running must wait. Starting a second turn
                // here races the first on the same sandbox and session row,
                // and the slower turn's report overwrites the faster one's.
                // Deferring keeps the person's message queued (unread) until
                // the next pass after the live turn ends.
                if self.is_running(ticket_id) {
                    return Dispatch::Deferred(effect);
                }
                // Nobody is running, so the message would sit unread forever.
                // A person's message is a wake-up: start a turn for it, exactly
                // as a launch would, and take the extra person slot.
                if used_this_pass >= crate::MAX_WORKERS {
                    return Dispatch::Deferred(effect);
                }
                if !self.supervisor.assignment_started(ticket_id, true) {
                    return Dispatch::Deferred(effect);
                }
                self.spawn_worker(ticket_id, executor);
                Dispatch::Done { took_slot: true }
            }
            Effect::Cancel { ticket_id } => {
                // Signal first, forget later: removing the entry while the
                // thread still runs is what made "stopped" a label rather than
                // a fact. The worker clears its own entry when it returns.
                self.signal_cancel(ticket_id);
                Dispatch::Done { took_slot: false }
            }
        }
    }

    /// Take the ticket's prompt, handing the ticket back when there is nothing
    /// to run.
    ///
    /// Defensive only: both dispatch paths refuse an effect with no unread
    /// input before they take a slot, so the empty case is unreachable through
    /// the pass loop. It stays as the last line of defence for a caller that
    /// takes the prompt itself — a ticket that somehow reaches a worker with
    /// nothing to say must still be handed back rather than left in "working"
    /// forever.
    fn take_prompt(&self, ticket_id: &str) -> Option<(String, Option<String>)> {
        let Some((inputs, direct_command)) = self.supervisor.take_turn_inputs(ticket_id) else {
            let _ = self.supervisor.report(
                ticket_id,
                Report {
                    state: ReportState::Waiting,
                    summary: "no input to run".to_string(),
                    question: None,
                    reviewed: false,
                },
            );
            return None;
        };
        let mut prompt = inputs.join("\n");
        if prompt.trim().is_empty() {
            let _ = self.supervisor.report(
                ticket_id,
                Report {
                    state: ReportState::Waiting,
                    summary: "no input to run".to_string(),
                    question: None,
                    reviewed: false,
                },
            );
            return None;
        }
        // The worker contract says the ticket's acceptance criteria are what
        // it is judged on, so they must actually be in the ticket text. The
        // planner stores them separately from the step prompt; without this
        // block the worker never learned what review would check.
        let acceptance = self
            .supervisor
            .ticket_mandate(ticket_id)
            .map(|(_, acceptance)| acceptance)
            .unwrap_or_default();
        if !acceptance.is_empty() {
            prompt.push_str(
                "\n\nAcceptance criteria (each must be satisfied and evidenced in the final report):\n",
            );
            for (index, criterion) in acceptance.iter().enumerate() {
                prompt.push_str(&format!("{}. {}\n", index + 1, criterion.trim()));
            }
        }
        Some((prompt, direct_command))
    }

    /// Run one worker to completion, synchronously.
    ///
    /// Called from a pass, which is why it is named "spawn" but does not spawn
    /// a thread: the pass loop itself is the worker's thread in the shell's
    /// single-threaded loop. A caller that wants concurrency drives several
    /// runtimes, which is how the shell keeps its own loop responsive.
    fn spawn_worker(&self, ticket_id: &str, executor: &dyn Executor) {
        let Some((prompt, direct_command)) = self.take_prompt(ticket_id) else {
            return;
        };

        if direct_command.is_none() {
            Self::prime_mandate(&self.supervisor, executor, ticket_id);
        }
        let cancel = CancelToken::new();
        self.workers.lock().insert(
            ticket_id.to_string(),
            WorkerSlot {
                running: true,
                cancel: cancel.clone(),
                control: None,
            },
        );
        // Published to the supervisor as well, so a stop can signal this turn
        // directly instead of waiting for the pass loop to reach the queued
        // cancel effect — which it cannot do while it is inside this very call.
        self.supervisor.register_cancel(ticket_id, cancel.clone());

        let delivery = dispatch_turn(
            &self.supervisor,
            ticket_id,
            &prompt,
            executor,
            direct_command,
            &cancel,
        );
        if cancel.is_cancelled() {
            // A stopped turn delivers nothing; the ticket is over, so the
            // steered text is dropped with it rather than queued again.
            Self::recover_steers(
                &self.supervisor,
                &self.workers,
                &self.steered,
                ticket_id,
                true,
            );
            Self::release_slot(&self.workers, ticket_id, &cancel);
            self.supervisor.release_cancel(ticket_id, &cancel);
            return;
        }

        Self::recover_steers(
            &self.supervisor,
            &self.workers,
            &self.steered,
            ticket_id,
            false,
        );
        // A worker that is still listening keeps its slot *and* its cancel
        // registration: the slot holds the handle that keeps the process up, and
        // the registration is what a later `x` reaches it through. Releasing
        // either one leaves a worker the person can talk to but cannot stop.
        if !delivery.conversing {
            Self::release_slot(&self.workers, ticket_id, &cancel);
            self.supervisor.release_cancel(ticket_id, &cancel);
        }
        Self::settle_delivery(&self.supervisor, ticket_id, delivery);
    }

    /// Hand the ticket's mandate to the executor before a turn starts.
    ///
    /// One call site for both dispatch paths: a worker that begins a turn
    /// without its mandate would have its MEDIUM calls approved on tier alone,
    /// and the scope check would be unreachable in production.
    fn prime_mandate(supervisor: &Supervisor, executor: &dyn Executor, ticket_id: &str) {
        if let Some((scope, acceptance)) = supervisor.ticket_mandate(ticket_id) {
            executor.set_mandate(ticket_id, scope, acceptance);
        }
        executor.set_workdir(ticket_id, supervisor.ticket_workdir(ticket_id));
    }

    /// Record a turn's delivery, handing the work on when it asks for a relay.
    ///
    /// The report and the handoff are one event with two effects: the ticket
    /// learns what happened, and — when the turn ended on its context limit —
    /// the next turn is queued with the worker's handoff as its input. Doing it
    /// here rather than in the executor keeps the executor's job to "run one
    /// turn" and gives both the threaded and detached paths the same behaviour.
    fn settle_delivery(supervisor: &Arc<Supervisor>, ticket_id: &str, delivery: Delivery) {
        // A finished turn's calls are history; the next turn starts with a
        // clean loop count, so a run that was stopped for repeating cannot
        // reap the retry before it has made a single call.
        supervisor.forget_loop(ticket_id);
        let relay = delivery.relay.clone();
        // The ticket's own flag, set before the report so `ticket_stage` reads a
        // consistent picture: a conversation outranks the report its last turn
        // produced, and a `Ready` report here would put the board into "accept
        // this work" for a conversation that is still going.
        supervisor.set_conversing(ticket_id, delivery.conversing);
        if let Err(refusal) = supervisor.report_delivery_from(
            ticket_id,
            delivery.report,
            &delivery.worker,
            delivery.result_body,
            delivery.direct_command,
        ) {
            tracing::warn!(%ticket_id, ?refusal, "worker report rejected");
        }
        // A turn that came from a timer is that timer's evidence: it resets
        // the failure streak when it worked, and pauses a job that keeps
        // failing instead of firing it forever.
        supervisor.record_timer_outcome(ticket_id);
        if let Some(handoff) = relay {
            if let Err(refusal) = supervisor.relay(ticket_id, &handoff) {
                tracing::warn!(%ticket_id, ?refusal, "relay refused");
            }
        }
    }

    /// Start the runnable effects on background threads.
    ///
    /// Unlike [`Runtime::pass`], this returns immediately: each worker turn
    /// runs on its own thread and reports back through the supervisor when it
    /// finishes. The panel calls this, because it must keep painting while a
    /// model call is in flight.
    ///
    /// `executor` must be shareable; the shell builds one that owns a
    /// sub-session per call rather than borrowing a handler.
    pub fn pass_detached(&self, executor: Arc<dyn Executor>) -> PassOutcome {
        let mut outcome = PassOutcome::default();
        let mut used = 0usize;
        let budget = self.supervisor.view().pending_effects().max(1) + 1;
        for _ in 0..budget {
            let Some(effect) = self.supervisor.next_effect() else {
                break;
            };
            let ticket_id = match &effect.effect {
                Effect::Launch { ticket_id } | Effect::Deliver { ticket_id } => ticket_id.clone(),
                Effect::Cancel { ticket_id } => {
                    // Signal the thread that is running, and leave the entry
                    // for it to clear: a stopped ticket whose worker is still
                    // burning a model call is not stopped.
                    self.signal_cancel(ticket_id);
                    continue;
                }
            };
            // A launch or a deliver exists to run the ticket's unread input.
            // When there is none — an earlier turn already took it — starting
            // a worker would take an assignment row and a slot only to report
            // "no input to run", which the board shows as a real result.
            // Dropping the effect here is what keeps that empty turn off the
            // board and out of the review queue.
            if !self.supervisor.has_unread_input(&ticket_id) {
                tracing::debug!(
                    %ticket_id,
                    "supervisor: dropped a detached effect with no unread input"
                );
                continue;
            }
            // A message or an answer from the person gets the extra slot: work
            // the human just typed must never sit behind queued machine work.
            // Only a launch that nobody is waiting on is limited to the plain
            // worker budget.
            //
            // A deliver for a ticket whose worker is already running is the one
            // exception: dispatching it would start a second thread on the same
            // sandbox and session row, and the slower turn's report would
            // overwrite the faster one's (`report_delivery` writes the last
            // assignment row). Deferring keeps the person's message queued and
            // intact; the next pass after the live turn ends delivers it.
            let live_deliver =
                matches!(&effect.effect, Effect::Deliver { .. }) && self.is_running(&ticket_id);
            if live_deliver {
                // A correction reaches a running child now, not after the turn:
                // the child queues it and sends it at its next step. An
                // in-process turn has no control here — its own executor polls
                // the supervisor at each step — so the input stays unread and
                // nothing is consumed twice.
                self.steer_live_worker(&ticket_id);
                self.supervisor.settle_effect(effect, Outcome::Later);
                outcome.deferred += 1;
                continue;
            }
            let by_person = self.supervisor.has_person_input(&ticket_id);
            let limit = crate::MAX_WORKERS + usize::from(by_person);
            if used >= limit {
                self.supervisor.settle_effect(effect, Outcome::Later);
                outcome.deferred += 1;
                continue;
            }
            if !self.supervisor.assignment_started(&ticket_id, by_person) {
                self.supervisor.settle_effect(effect, Outcome::Later);
                outcome.deferred += 1;
                continue;
            }
            let Some((prompt, direct_command)) = self.take_prompt(&ticket_id) else {
                continue;
            };

            if direct_command.is_none() {
                Self::prime_mandate(&self.supervisor, executor.as_ref(), &ticket_id);
            }
            let cancel = CancelToken::new();
            self.workers.lock().insert(
                ticket_id.clone(),
                WorkerSlot {
                    running: true,
                    cancel: cancel.clone(),
                    control: None,
                },
            );
            // A stop reaches the running turn through the supervisor's copy of
            // the token, not only through the queued `Cancel` effect: the
            // effect is dispatched by the next pass, and a pass that is inside
            // another ticket's turn never gets there.
            self.supervisor.register_cancel(&ticket_id, cancel.clone());
            used += 1;
            outcome.dispatched += 1;

            let supervisor = Arc::clone(&self.supervisor);
            let workers = Arc::clone(&self.workers);
            let steered = Arc::clone(&self.steered);
            let executor = Arc::clone(&executor);
            let on_report = Arc::clone(&self.on_report);
            let ticket = ticket_id.clone();
            std::thread::spawn(move || {
                let delivery = dispatch_turn(
                    &supervisor,
                    &ticket,
                    &prompt,
                    executor.as_ref(),
                    direct_command,
                    &cancel,
                );
                // A turn that failed never delivered the person's mid-turn
                // message to the model; re-queue it so the next dispatch
                // carries it. A stopped turn drops it with the ticket.
                Runtime::recover_steers(
                    &supervisor,
                    &workers,
                    &steered,
                    &ticket,
                    cancel.is_cancelled(),
                );
                // A worker that is still listening keeps its slot *and* its
                // cancel registration: the slot holds the handle that keeps the
                // process up, and the registration is what a later `x` reaches
                // it through.
                if !delivery.conversing {
                    Runtime::release_slot(&workers, &ticket, &cancel);
                    supervisor.release_cancel(&ticket, &cancel);
                }
                // A worker that was told to stop must not overwrite the ended
                // ticket with the result of work nobody asked for any more.
                if cancel.is_cancelled() {
                    on_report();
                    return;
                }
                Runtime::settle_delivery(&supervisor, &ticket, delivery);
                // The shell is usually blocked on input by now, so nothing else
                // would save this state; the report callback is the only chance.
                on_report();
            });
        }
        outcome
    }

    /// Retire a worker's slot entry, but only if it is still that worker's.
    ///
    /// A watchdog reap cancels a turn and relaunches it, so two threads can
    /// briefly hold one ticket id. An unconditional `remove` let the cancelled
    /// thread delete the slot of the worker that replaced it, which made the
    /// runtime believe nothing was running while a model call was in flight.
    fn release_slot(
        workers: &Arc<Mutex<HashMap<String, WorkerSlot>>>,
        ticket_id: &str,
        cancel: &CancelToken,
    ) {
        let mut guard = workers.lock();
        let is_ours = guard
            .get(ticket_id)
            .is_some_and(|slot| slot.cancel.same_as(cancel));
        if is_ours {
            guard.remove(ticket_id);
        }
    }

    /// Hand a person's new messages to a running child worker.
    ///
    /// Only a process-backed worker can take this: the control handle writes a
    /// `Steer` frame, and the child sends it to the model at its next step. An
    /// in-process turn has no handle — its executor polls the supervisor at
    /// each step instead — so returning here leaves the input unread for that
    /// poller rather than consuming it on a path that cannot deliver it.
    fn steer_live_worker(&self, ticket_id: &str) {
        let control = {
            let workers = self.workers.lock();
            workers.get(ticket_id).and_then(|slot| slot.control.clone())
        };
        let Some(control) = control else {
            tracing::debug!(
                ticket = %ticket_id,
                "supervisor: no live control for a mid-turn message; it stays queued"
            );
            return;
        };
        let says = self.supervisor.take_mid_turn_says(ticket_id);
        if says.is_empty() {
            return;
        }
        // Hold the table across the writes: a turn that settles between a write
        // and the record would leave an id recovery cannot see.
        let mut steered = self.steered.lock();
        let pending = steered.entry(ticket_id.to_string()).or_default();
        for (id, text) in says {
            tracing::debug!(
                ticket = %ticket_id,
                "supervisor: handing a mid-turn message to the running worker"
            );
            pending.push(id.clone());
            if !control.steer(&id, &text) {
                // The turn ended between the pass's look and the write. Put the
                // input back where the person typed it; it was not delivered.
                pending.retain(|recorded| *recorded != id);
                self.supervisor.restore_mid_turn_says(ticket_id, &[id]);
            }
        }
        if pending.is_empty() {
            steered.remove(ticket_id);
        }
    }

    /// Mark what a turn delivered, and make the rest unread again in place.
    ///
    /// A steer is written before the child reaches its next step; a turn that
    /// ends first never sees it. The child reports the input ids it drained in
    /// its `finished` report, so the host can tell the two apart. A stopped turn
    /// drops its pending messages with the ticket; a failed one restores them.
    /// Restoring in place — not re-saying — keeps a later correction later.
    fn recover_steers(
        supervisor: &Supervisor,
        workers: &Mutex<HashMap<String, WorkerSlot>>,
        steered: &Mutex<HashMap<String, Vec<String>>>,
        ticket_id: &str,
        cancelled: bool,
    ) {
        let pending = steered.lock().remove(ticket_id).unwrap_or_default();
        if pending.is_empty() || cancelled {
            return;
        }
        let delivered: Vec<String> = workers
            .lock()
            .get(ticket_id)
            .and_then(|slot| slot.control.as_ref())
            .map(|control| control.delivered())
            .unwrap_or_default();
        let undelivered: Vec<String> = pending
            .into_iter()
            .filter(|id| !delivered.contains(id))
            .collect();
        if !undelivered.is_empty() {
            supervisor.restore_mid_turn_says(ticket_id, &undelivered);
        }
    }

    /// Register the direct handle to a running worker's process.
    ///
    /// Called by an executor right after it spawns its child. Until then the
    /// only stop channel is the cooperative token, which a child that is stuck
    /// in its own model call cannot observe; with a handle, a `Cancel` also
    /// reaches the process itself.
    pub fn set_control(&self, ticket_id: &str, control: Arc<dyn WorkerControl>) {
        let cancel = {
            let mut guard = self.workers.lock();
            match guard.get_mut(ticket_id) {
                Some(slot) => {
                    slot.control = Some(Arc::clone(&control));
                    slot.cancel.is_cancelled()
                }
                None => return,
            }
        };
        // A stop that landed in the spawn window found no handle to signal, so
        // the child would keep running until the turn noticed its token. The
        // registration itself closes that window: an already-cancelled slot
        // stops the process the moment it becomes reachable.
        if cancel {
            control.cancel();
        }
    }

    /// Stop a worker this runtime still holds a handle to.
    ///
    /// The supervisor's own `stop_session` reaches a turn through the token it
    /// registered, which covers a worker that is inside a turn. A worker that
    /// answered and is still listening is past that: its turn returned, so the
    /// only thing still holding it up is the control handle in this runtime's
    /// slot. Without this entry a stop of a listening worker cancels a token
    /// nobody is polling and the process stays up.
    ///
    /// Returns whether a handle was there to cancel.
    pub fn stop_worker(&self, ticket_id: &str) -> bool {
        let control = {
            let guard = self.workers.lock();
            match guard.get(ticket_id) {
                Some(slot) => slot.control.clone(),
                None => return false,
            }
        };
        control.is_some_and(|control| {
            control.cancel();
            true
        })
    }

    /// Send the person another message to a running worker.
    ///
    /// Returns whether it reached a worker that can take one. A `false` is not an
    /// error: the worker is one-shot, has exited, or the ticket is unknown, and
    /// the caller falls back to dispatching a new ticket. It must never be
    /// reported as delivered — a follow-up that silently vanished reads to the
    /// person as a worker that ignored them.
    pub fn prompt(&self, ticket_id: &str, text: &str) -> bool {
        let control = {
            let guard = self.workers.lock();
            match guard.get(ticket_id) {
                Some(slot) => slot.control.clone(),
                None => return false,
            }
        };
        control.is_some_and(|control| control.prompt(text))
    }

    /// Signal a stop through every channel the worker has.
    ///
    /// The token first (an in-process turn polls it), then the process handle
    /// when one is registered. Both are idempotent, and a worker that already
    /// returned simply has no slot left to signal.
    fn signal_cancel(&self, ticket_id: &str) {
        // The handle is cloned out so the lock is not held across `cancel()`,
        // which signals a child process and may block briefly.
        let (token, control) = {
            let guard = self.workers.lock();
            match guard.get(ticket_id) {
                Some(slot) => (slot.cancel.clone(), slot.control.clone()),
                None => return,
            }
        };
        token.cancel();
        if let Some(control) = control {
            control.cancel();
        }
    }

    /// Whether any worker thread is still running.
    pub fn any_running(&self) -> bool {
        self.workers.lock().values().any(|slot| slot.running)
    }

    /// Whether a worker is currently running for a ticket.
    pub fn is_running(&self, ticket_id: &str) -> bool {
        self.workers
            .lock()
            .get(ticket_id)
            .is_some_and(|slot| slot.running)
    }
}

/// Run one turn through either the direct command runner or the worker.
fn dispatch_turn(
    supervisor: &Supervisor,
    ticket_id: &str,
    prompt: &str,
    executor: &dyn Executor,
    direct_command: Option<String>,
    cancel: &CancelToken,
) -> Delivery {
    if let Some(command) = direct_command {
        let mut delivery = run_direct_command(
            &command,
            supervisor.ticket_workdir(ticket_id).as_deref(),
            supervisor.direct_command_approved(ticket_id),
            cancel,
        );
        delivery.direct_command = true;
        return delivery;
    }
    executor
        .run(ticket_id, prompt, cancel)
        .unwrap_or_else(|error| Delivery {
            report: Report {
                state: ReportState::Failed,
                summary: error,
                question: None,
                reviewed: false,
            },
            // Nothing ran, so there is no worker to name; the summary lists who
            // was tried.
            worker: String::new(),
            relay: None,
            result_body: None,
            conversing: false,
            direct_command: false,
        })
}

/// Longest a literal command timer may run before it is killed.
const DIRECT_COMMAND_TIMEOUT_SECS: u64 = 60;
/// Retained stdout/stderr bytes per stream.
const DIRECT_COMMAND_OUTPUT_BYTES: usize = 8192;

fn run_direct_command(
    command: &str,
    cwd: Option<&std::path::Path>,
    approved: bool,
    cancel: &CancelToken,
) -> Delivery {
    use std::time::Duration;

    fn failure(summary: String) -> Delivery {
        Delivery {
            report: Report {
                state: ReportState::Failed,
                summary: summary.clone(),
                question: None,
                reviewed: false,
            },
            worker: "shell".to_string(),
            relay: None,
            result_body: Some(summary),
            conversing: false,
            direct_command: true,
        }
    }
    fn clip(text: &str, max: usize) -> String {
        if text.chars().count() <= max {
            return text.to_string();
        }
        let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }

    let actual_cwd = cwd
        .filter(|dir| dir.is_dir())
        .map(std::path::Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("/"));
    // Fail closed: a policy file that cannot be read or parsed must never
    // silently fall back to the permissive default policy for an unattended
    // command. The watch probe path already loads with try_load_policy.
    let Ok(policy) = aish_security::try_load_policy(None) else {
        return failure("command blocked: security policy unavailable".to_string());
    };
    let request = aish_security::SecurityRequest::ai_command()
        .with_cwd(actual_cwd.clone())
        .with_repo_root(actual_cwd.clone());
    let manager = aish_security::SecurityManager::new(policy);
    let decision = manager.decide_with_request(command, &request);
    if !decision.allow || matches!(decision.level, aish_security::RiskLevel::High) {
        return failure("command blocked by security policy".to_string());
    }
    if decision.require_confirmation && !approved {
        return failure("command requires confirmation; not run unattended".to_string());
    }

    let run = match crate::process::run_shell_command(
        command,
        &actual_cwd,
        Duration::from_secs(DIRECT_COMMAND_TIMEOUT_SECS),
        DIRECT_COMMAND_OUTPUT_BYTES,
        true,
        || cancel.is_cancelled(),
    ) {
        Ok(run) => run,
        Err(error) => return failure(format!("command failed: {error}")),
    };
    let mut combined = run.stdout;
    if !run.stderr.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&run.stderr);
    }
    // A direct command's output reaches cards, CHAT and the durable store, so
    // screen secrets before any summary or result body is built.
    let combined = aish_security::secret::redact_secrets(combined.trim(), manager.secret_scanner());
    let Some(status) = run.status else {
        let reason = match run.aborted {
            Some(crate::process::ShellAbort::Cancelled) => "command cancelled",
            Some(crate::process::ShellAbort::TimedOut) => "command timed out",
            None => "command did not finish",
        };
        return failure(if combined.is_empty() {
            reason.to_string()
        } else {
            let first = combined
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("");
            format!("{reason}: {}", clip(first.trim(), 160))
        });
    };
    let exit = status.code().unwrap_or(-1);
    let output = combined;
    let first = output
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let summary = if exit == 0 {
        if first.is_empty() {
            "exit 0".to_string()
        } else {
            clip(first.trim(), 180)
        }
    } else if first.is_empty() {
        format!("exit {exit}")
    } else {
        format!("exit {exit}: {}", clip(first.trim(), 160))
    };
    let body = if output.is_empty() {
        format!("exit {exit}")
    } else if exit == 0 {
        output
    } else {
        format!("exit {exit}\n{output}")
    };
    Delivery {
        report: Report {
            state: if exit == 0 {
                ReportState::Ready
            } else {
                ReportState::Failed
            },
            summary,
            question: None,
            reviewed: false,
        },
        worker: "shell".to_string(),
        relay: None,
        result_body: Some(body),
        conversing: false,
        direct_command: true,
    }
}

enum Dispatch {
    Done {
        took_slot: bool,
    },
    /// The effect was dropped without running.
    ///
    /// It named work that no longer exists — the input it was queued for was
    /// already taken by an earlier turn — so there is no turn to start, no
    /// slot to take and nothing to report. Counting it as `dispatched` would
    /// claim a worker ran, and re-queueing it would make the pass loop spin on
    /// work that can never run.
    Settled,
    Deferred(QueuedEffect),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Actor, ThreadKey, Trigger, TriggerKind};
    use parking_lot::Mutex as ParkingMutex;

    /// An executor that records prompts and replies with a scripted report.
    struct RecordingExecutor {
        prompts: ParkingMutex<Vec<(String, String)>>,
        reply: Delivery,
    }

    impl RecordingExecutor {
        fn new(reply: Delivery) -> Self {
            Self {
                prompts: ParkingMutex::new(Vec::new()),
                reply,
            }
        }

        fn launched(&self) -> usize {
            self.prompts.lock().len()
        }
    }

    impl Executor for RecordingExecutor {
        fn run(
            &self,
            ticket_id: &str,
            prompt: &str,
            _cancel: &CancelToken,
        ) -> Result<Delivery, String> {
            self.prompts
                .lock()
                .push((ticket_id.to_string(), prompt.to_string()));
            Ok(self.reply.clone())
        }
    }

    fn ask(text: &str, thread: &str) -> Trigger {
        Trigger {
            id: format!("h-{text}"),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: text.to_string(),
            thread: ThreadKey(thread.to_string()),
            acceptance: Vec::new(),
            at: 0,
        }
    }

    /// A delivery from the built-in worker, as a real turn would produce.
    fn ready() -> Delivery {
        Delivery::built_in(Report {
            state: ReportState::Ready,
            summary: "done".to_string(),
            question: None,
            reviewed: false,
        })
    }

    #[test]
    fn a_worker_prompt_carries_the_tickets_acceptance_criteria() {
        let supervisor = Arc::new(Supervisor::new());
        let executor = RecordingExecutor::new(ready());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        let mut trigger = ask("fix the parser", "th1");
        trigger.acceptance = vec!["the parser test passes".to_string()];
        supervisor.receive(&trigger);

        runtime.pass(&executor);

        let prompts = executor.prompts.lock();
        assert_eq!(prompts.len(), 1);
        let prompt = &prompts[0].1;
        assert!(prompt.contains("fix the parser"), "{prompt}");
        assert!(
            prompt.contains("Acceptance criteria"),
            "the worker must be told what it is judged on: {prompt}"
        );
        assert!(
            prompt.contains("1. the parser test passes"),
            "the criterion itself must travel: {prompt}"
        );
    }

    #[test]
    fn a_prompt_mentioning_the_acceptance_heading_still_gets_ticket_criteria() {
        let supervisor = Arc::new(Supervisor::new());
        let executor = RecordingExecutor::new(ready());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        let mut trigger = ask("write 'Acceptance criteria' in the docs", "th1");
        trigger.acceptance = vec!["the parser test passes".to_string()];
        supervisor.receive(&trigger);

        runtime.pass(&executor);

        let prompts = executor.prompts.lock();
        let prompt = &prompts[0].1;
        assert!(
            prompt.contains("1. the parser test passes"),
            "a user phrase must not suppress the real criteria list: {prompt}"
        );
    }

    #[test]
    fn a_command_timer_runs_without_calling_the_executor() {
        use crate::store::{TimerKind, TimerSpec};
        let supervisor = Arc::new(Supervisor::new());
        supervisor.schedule(TimerSpec {
            id: "timer-echo".to_string(),
            task: "echo direct-42".to_string(),
            every_seconds: 60,
            thread: "th1".to_string(),
            next_due: 5,
            kind: TimerKind::Command,
            once: true,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(10), 1);
        let executor = RecordingExecutor::new(ready());
        let runtime = Runtime::new(Arc::clone(&supervisor));

        let outcome = runtime.pass(&executor);

        assert_eq!(outcome.dispatched, 1);
        assert!(
            executor.prompts.lock().is_empty(),
            "a literal command timer must not call an LLM executor"
        );
        let view = supervisor.view();
        let runs = supervisor.timer_runs("timer-echo");
        assert_eq!(runs.len(), 1, "the direct run is recorded on its timer");
        assert_eq!(runs[0].title, "echo direct-42");
        assert!(
            runs[0].detail.contains("direct-42"),
            "the run detail carries the output: {runs:?}"
        );
        assert!(
            view.pending_effects() == 0,
            "no work is left queued after the direct run"
        );
        assert!(
            supervisor
                .notices()
                .iter()
                .any(|notice| notice.text.contains("echo direct-42")
                    && notice.text.contains("direct-42")),
            "CHAT carries the command and its output: {:?}",
            supervisor.notices()
        );
    }

    #[test]
    fn a_human_followup_on_a_failed_direct_command_reaches_the_executor() {
        use crate::store::{TimerKind, TimerSpec};
        let supervisor = Arc::new(Supervisor::new());
        supervisor.schedule(TimerSpec {
            id: "timer-fail".to_string(),
            task: "exit 3".to_string(),
            every_seconds: 60,
            thread: "th1".to_string(),
            next_due: 5,
            kind: TimerKind::Command,
            once: true,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(10), 1);
        let id = supervisor.view().rows()[0].id.clone();
        let executor = RecordingExecutor::new(ready());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        let outcome = runtime.pass(&executor);
        assert_eq!(outcome.dispatched, 1);
        assert!(
            executor.prompts.lock().is_empty(),
            "the first dispatch runs the literal command directly"
        );

        supervisor
            .say(&id, "explain the failure without running it again")
            .expect("say");
        let outcome = runtime.pass(&executor);
        assert_eq!(outcome.dispatched, 1);
        let prompts = executor.prompts.lock();
        assert_eq!(prompts.len(), 1, "the follow-up goes to the executor");
        assert!(
            prompts[0].1.contains("explain the failure"),
            "the human message reaches the worker, not the old command: {prompts:?}"
        );
        drop(prompts);
        assert_eq!(
            supervisor.view().rows()[0].stage.label(),
            "Awaiting review",
            "an executor follow-up Ready must not auto-complete the direct-command ticket"
        );
    }

    #[test]
    fn direct_command_output_is_redacted_before_it_reaches_the_board() {
        use crate::store::{TimerKind, TimerSpec};
        let secret = "sk-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuv";
        let supervisor = Arc::new(Supervisor::new());
        supervisor.schedule(TimerSpec {
            id: "timer-secret".to_string(),
            task: format!("printf 'sk-%s' '{}'", secret.trim_start_matches("sk-")),
            every_seconds: 60,
            thread: "th1".to_string(),
            next_due: 5,
            kind: TimerKind::Command,
            once: true,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(10), 1);
        let executor = RecordingExecutor::new(ready());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        runtime.pass(&executor);
        let notices = supervisor.notices();
        assert!(
            notices.iter().all(|notice| !notice.text.contains(secret)),
            "no notice may leak the secret: {notices:?}"
        );
        assert!(
            notices
                .iter()
                .any(|notice| notice.text.contains("[REDACTED")),
            "the printed secret is redacted, not dropped: {notices:?}"
        );
        let runs = supervisor.timer_runs("timer-secret");
        assert!(
            runs.iter()
                .all(|run| !run.detail.contains(secret) && !run.title.contains(secret)),
            "timer history must not leak the secret: {runs:?}"
        );
    }

    #[test]
    fn a_command_followup_does_not_reclassify_a_normal_ticket() {
        let supervisor = Arc::new(Supervisor::new());
        supervisor.receive(&ask("fix the parser", "th1"));
        let followup = Trigger {
            id: "timer-command-x-1".to_string(),
            kind: TriggerKind::Timer,
            actor: Actor::User,
            text: "echo not-direct".to_string(),
            thread: ThreadKey("th1".to_string()),
            acceptance: Vec::new(),
            at: 0,
        };
        supervisor.receive(&followup);
        let view = supervisor.view();
        assert_eq!(view.rows().len(), 1);
        assert!(
            supervisor.direct_command(&view.rows()[0].id).is_none(),
            "only a ticket created as direct command may execute directly"
        );
    }

    #[test]
    fn a_pass_launches_a_worker_and_reports_back() {
        let supervisor = Arc::new(Supervisor::new());
        let executor = RecordingExecutor::new(ready());
        let runtime = Runtime::new(Arc::clone(&supervisor));

        supervisor.receive(&ask("fix the parser", "th1"));
        let outcome = runtime.pass(&executor);

        assert_eq!(outcome.dispatched, 1);
        let prompts = executor.prompts.lock();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].1, "fix the parser", "the ask is the prompt");
        drop(prompts);

        let view = supervisor.view();
        assert_eq!(
            view.rows()[0].stage.label(),
            "Awaiting review",
            "the report reached the ticket"
        );
    }

    #[test]
    fn the_panel_learns_which_worker_ran_the_ticket() {
        // The regression: `Assignment.worker` existed, was persisted and was
        // drawn on the card, but nothing ever wrote it — every ticket read
        // "not dispatched yet" however it had been run.
        struct Omp;
        impl Executor for Omp {
            fn run(&self, _: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
                Ok(Delivery {
                    report: Report {
                        state: ReportState::Ready,
                        summary: "migrated".to_string(),
                        question: None,
                        reviewed: false,
                    },
                    worker: "omp".to_string(),
                    relay: None,
                    result_body: None,
                    conversing: false,
                    direct_command: false,
                })
            }
        }
        let supervisor = Arc::new(Supervisor::new());
        let runtime = Runtime::new(Arc::clone(&supervisor));

        supervisor.receive(&ask("migrate the module", "th1"));
        runtime.pass(&Omp);

        let view = supervisor.view();
        assert_eq!(view.rows()[0].worker, "omp");
    }

    #[test]
    fn a_failed_turn_names_no_worker() {
        // Nothing ran, so there is nobody to credit; the summary says who was
        // tried instead, and the card must not claim a worker.
        struct AllRefused;
        impl Executor for AllRefused {
            fn run(&self, _: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
                Err("claude: not logged in".to_string())
            }
        }
        let supervisor = Arc::new(Supervisor::new());
        let runtime = Runtime::new(Arc::clone(&supervisor));

        supervisor.receive(&ask("fix it", "th1"));
        runtime.pass(&AllRefused);

        let view = supervisor.view();
        let row = &view.rows()[0];
        assert_eq!(row.worker, "");
        assert_eq!(row.detail, "claude: not logged in");
    }

    #[test]
    fn a_worker_failure_still_reaches_a_person() {
        struct Failing;
        impl Executor for Failing {
            fn run(&self, _: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
                Err("no session".to_string())
            }
        }
        let supervisor = Arc::new(Supervisor::new());
        let runtime = Runtime::new(Arc::clone(&supervisor));

        supervisor.receive(&ask("fix", "th1"));
        runtime.pass(&Failing);

        let view = supervisor.view();
        assert_eq!(view.rows()[0].stage.label(), "Failed");
        assert_eq!(view.rows()[0].detail, "no session");
    }

    #[test]
    fn a_pass_never_starts_more_work_than_there_are_slots() {
        let supervisor = Arc::new(Supervisor::new());
        let executor = RecordingExecutor::new(ready());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        for i in 0..(crate::MAX_WORKERS + 2) {
            supervisor.receive(&ask(&format!("t{i}"), &format!("th{i}")));
        }
        runtime.pass(&executor);

        assert_eq!(
            executor.launched(),
            crate::MAX_WORKERS,
            "one pass must respect the slot limit"
        );
        assert!(
            supervisor.view().pending_effects() > 0,
            "the deferred launches must stay queued, not vanish"
        );
    }

    #[test]
    fn a_second_pass_picks_up_work_the_first_deferred() {
        let supervisor = Arc::new(Supervisor::new());
        let executor = RecordingExecutor::new(ready());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        for i in 0..(crate::MAX_WORKERS + 1) {
            supervisor.receive(&ask(&format!("t{i}"), &format!("th{i}")));
        }
        runtime.pass(&executor);
        // The first pass filled every slot; the reports ended those turns, so
        // the next pass can start the rest.
        runtime.pass(&executor);
        assert_eq!(executor.launched(), crate::MAX_WORKERS + 1);
    }

    #[test]
    fn an_idle_pass_does_nothing() {
        let supervisor = Arc::new(Supervisor::new());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        let executor = RecordingExecutor::new(ready());
        assert_eq!(runtime.pass(&executor), PassOutcome::default());
        assert_eq!(executor.launched(), 0);
    }

    #[test]
    fn a_ticket_with_no_input_builds_no_assignment() {
        let supervisor = Arc::new(Supervisor::new());
        let executor = RecordingExecutor::new(ready());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        // Consume the input before the pass runs, as a lost delivery would.
        let _ = supervisor.take_inputs(&id);

        let outcome = runtime.pass(&executor);
        assert_eq!(outcome.dispatched, 0, "nothing was dispatched: {outcome:?}");
        assert_eq!(executor.launched(), 0, "nothing to run");
        // The launch is settled, not deferred: an effect that can never run
        // must not stay on the queue and make the board animate forever.
        assert_eq!(
            supervisor.view().pending_effects(),
            0,
            "the effect is dropped, not re-queued"
        );
        let ticket = &supervisor.export().tickets[0];
        assert!(
            ticket.assignments.is_empty(),
            "an empty prompt must not spend an assignment row: {:?}",
            ticket.assignments
        );
        assert!(
            ticket.latest_report().is_none(),
            "no 'no input to run' report is recorded: {:?}",
            ticket.latest_report()
        );
        assert!(
            supervisor.view().rows()[0].detail.is_empty(),
            "the board says nothing happened, because nothing did"
        );
    }

    #[test]
    fn a_deliver_for_an_already_consumed_input_starts_no_turn() {
        // The audit's loop: an effect reaches dispatch after its input was
        // taken by an earlier turn. Starting a worker for it produced an
        // assignment, a "no input to run" report and a review round on work
        // nobody asked for again.
        let supervisor = Arc::new(Supervisor::new());
        let executor = RecordingExecutor::new(ready());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.take_inputs(&id);
        supervisor.say(&id, "one more thing").expect("said");
        let _ = supervisor.take_inputs(&id);
        let assignments_before = supervisor.export().tickets[0].assignments.len();

        let outcome = runtime.pass(&executor);
        assert_eq!(outcome.dispatched, 0, "no worker ran: {outcome:?}");
        assert_eq!(executor.launched(), 0, "the executor was not called");
        assert_eq!(
            supervisor.export().tickets[0].assignments.len(),
            assignments_before,
            "the deliver must not push an assignment"
        );
        assert!(
            supervisor
                .export()
                .tickets
                .iter()
                .all(|ticket| ticket.latest_report().is_none()),
            "no waiting report was recorded"
        );
        assert_eq!(supervisor.view().pending_effects(), 0, "the effect is gone");
    }

    #[test]
    fn one_input_never_starts_two_turns() {
        // A launch and a deliver can both name one unread input: the launch is
        // queued first and takes it, and the deliver that follows has nothing
        // left to hand over. It must settle silently instead of starting a
        // second, empty turn.
        let supervisor = Arc::new(Supervisor::new());
        let executor = RecordingExecutor::new(ready());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.say(&id, "one more thing").expect("said");

        let outcome = runtime.pass(&executor);
        assert_eq!(outcome.dispatched, 1, "one turn for one input: {outcome:?}");
        assert_eq!(executor.launched(), 1);
        assert_eq!(
            supervisor.export().tickets[0].assignments.len(),
            1,
            "the second effect must not push a second assignment"
        );
        let prompts = executor.prompts.lock();
        assert!(
            prompts[0].1.contains("fix") && prompts[0].1.contains("one more thing"),
            "the single turn carries both inputs: {}",
            prompts[0].1
        );
    }

    #[test]
    fn a_message_to_an_idle_ticket_wakes_a_worker() {
        // The ticket's turn ended, then a person posted a message. Without a
        // wake-up the message would sit unread forever.
        let supervisor = Arc::new(Supervisor::new());
        let executor = RecordingExecutor::new(ready());
        let runtime = Runtime::new(Arc::clone(&supervisor));

        supervisor.receive(&ask("fix", "th1"));
        runtime.pass(&executor);
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.say(&id, "one more thing").unwrap();

        let outcome = runtime.pass(&executor);
        assert_eq!(
            outcome.dispatched, 1,
            "the message must start a turn: {outcome:?}"
        );
        let prompts = executor.prompts.lock();
        assert_eq!(prompts.len(), 2);
        // The message leads (it is what the turn is doing) and the brief after
        // it is what lets the turn answer from the previous report instead of
        // replaying the work.
        assert!(
            prompts[1].1.starts_with("one more thing"),
            "the worker's task leads the prompt: {}",
            prompts[1].1
        );
        assert!(
            prompts[1].1.contains("already ran in this directory"),
            "a hand-back carries the previous result: {}",
            prompts[1].1
        );
        assert!(
            !prompts[0].1.contains("already ran in this directory"),
            "the first dispatch is the task itself, not a hand-back: {}",
            prompts[0].1
        );
    }

    #[test]
    fn a_detached_pass_returns_before_the_worker_finishes() {
        // The panel must stay responsive: pass_detached answers immediately,
        // the turn lands later.
        struct Slow {
            done: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Executor for Slow {
            fn run(&self, _: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
                std::thread::sleep(std::time::Duration::from_millis(120));
                self.done.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(ready())
            }
        }
        let supervisor = Arc::new(Supervisor::new());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let executor: Arc<dyn Executor> = Arc::new(Slow {
            done: Arc::clone(&done),
        });

        supervisor.receive(&ask("fix", "th1"));
        let outcome = runtime.pass_detached(executor);
        assert_eq!(outcome.dispatched, 1);
        assert!(
            !done.load(std::sync::atomic::Ordering::SeqCst),
            "pass_detached must not block on the turn"
        );
        assert!(runtime.any_running());

        // The report lands on its own.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !done.load(std::sync::atomic::Ordering::SeqCst)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let after = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while supervisor.view().rows()[0].stage.label() != "Awaiting review"
            && std::time::Instant::now() < after
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(supervisor.view().rows()[0].stage.label(), "Awaiting review");
        assert!(!runtime.any_running(), "the slot is released");
    }

    #[test]
    fn a_relaying_turn_queues_the_handoff_for_a_fresh_session() {
        // The 70% handoff (one ticket, one turn): a turn that ends on its
        // context limit must not report "done" and must not stop — the work
        // continues in a new session whose input is the worker's handoff.
        struct HandsOff {
            second: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Executor for HandsOff {
            fn run(
                &self,
                _: &str,
                prompt: &str,
                _cancel: &CancelToken,
            ) -> Result<Delivery, String> {
                if prompt.contains("Continue from where it stopped") {
                    self.second.store(true, std::sync::atomic::Ordering::SeqCst);
                    return Ok(ready());
                }
                Ok(Delivery::relayed(
                    Report {
                        state: ReportState::Waiting,
                        summary: "context 82%".to_string(),
                        question: None,
                        reviewed: false,
                    },
                    "aish",
                    "step 1 done, step 2 pending".to_string(),
                ))
            }
        }
        let supervisor = Arc::new(Supervisor::new());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        let executor = HandsOff {
            second: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };

        supervisor.receive(&ask("do a big task", "th1"));
        runtime.pass(&executor);
        runtime.pass(&executor);
        assert!(
            executor.second.load(std::sync::atomic::Ordering::SeqCst),
            "the relayed handoff must reach a fresh session"
        );
        // The handoff turn never reported finished work: the ticket ends on the
        // successor's own result, not on the window that ran out of room.
        assert_eq!(supervisor.view().rows()[0].stage.label(), "Awaiting review");
        assert_eq!(supervisor.session_rows()[0].relays, 1);
    }

    #[test]
    fn a_detached_pass_respects_the_slot_limit() {
        struct Blocking {
            release: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Executor for Blocking {
            fn run(&self, _: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
                while !self.release.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(ready())
            }
        }
        let supervisor = Arc::new(Supervisor::new());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let executor: Arc<dyn Executor> = Arc::new(Blocking {
            release: Arc::clone(&release),
        });
        for i in 0..(crate::MAX_WORKERS + 2) {
            supervisor.receive(&ask(&format!("t{i}"), &format!("th{i}")));
        }
        let outcome = runtime.pass_detached(executor);
        assert_eq!(outcome.dispatched, crate::MAX_WORKERS);
        assert!(outcome.deferred >= 2, "the rest must stay queued");
        release.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn the_detached_path_settles_an_effect_with_no_unread_input() {
        // `pass_detached` is the production loop (the daemon and the panel both
        // call it), so the empty-prompt rule must hold there too: a launch
        // whose input an earlier turn already took must not start a worker,
        // spend an assignment row, or record a "no input" report.
        let supervisor = Arc::new(Supervisor::new());
        let executor = Arc::new(RecordingExecutor::new(ready()));
        let runtime = Runtime::new(Arc::clone(&supervisor));
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.take_inputs(&id);

        let outcome = runtime.pass_detached(executor.clone());
        assert_eq!(outcome.dispatched, 0, "no worker ran: {outcome:?}");
        assert_eq!(executor.launched(), 0, "the executor was not called");
        assert!(
            supervisor.export().tickets[0].assignments.is_empty(),
            "no assignment row is spent"
        );
        assert!(
            supervisor.export().tickets[0].latest_report().is_none(),
            "no 'no input to run' report is recorded"
        );
        assert_eq!(supervisor.view().pending_effects(), 0, "the effect is gone");
    }

    #[test]
    fn a_deliver_for_a_live_worker_defers_instead_of_spawning_a_second_worker() {
        // A person's `say` landing while a worker turn is in flight must hand
        // its text to the NEXT turn, not start a second concurrent worker on
        // the same ticket. Spawning one is the defect this pins: two threads
        // racing one sandbox, one result overwriting the other (the follow-up's
        // report was lost to the slower turn), and the superseded cancel token
        // leaving the first thread unstoppable (evidence: assignment 0 stayed
        // `running` forever while assignment 1 delivered twice, its report
        // erased by the slower turn).
        struct Gate {
            release: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Executor for Gate {
            fn run(&self, _: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
                while !self.release.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(Delivery::built_in(Report {
                    state: ReportState::Ready,
                    summary: "slow turn done".to_string(),
                    question: None,
                    reviewed: false,
                }))
            }
        }
        let supervisor = Arc::new(Supervisor::new());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let executor: Arc<dyn Executor> = Arc::new(Gate {
            release: Arc::clone(&release),
        });

        supervisor.receive(&ask("slow job", "th1"));
        runtime.pass_detached(Arc::clone(&executor));
        let id = supervisor.view().rows()[0].id.clone();
        assert!(
            runtime.is_running(&id),
            "the first turn must be live for the race to be reachable"
        );

        // The person speaks while the turn runs: the deliver must not displace
        // the running worker.
        supervisor.say(&id, "add a note").expect("say");
        let after_say = runtime.pass_detached(Arc::clone(&executor));
        assert_eq!(
            after_say.dispatched, 0,
            "a deliver for a live worker must not start a second worker: {after_say:?}"
        );
        assert_eq!(
            supervisor.export().tickets[0].assignments.len(),
            1,
            "no second assignment row for a turn nobody started"
        );

        // The queued deliver still gets its turn after the live one ends. The
        // executor unblocks, the first report lands, the slot is freed, and a
        // following pass dispatches the deliver.
        release.store(true, std::sync::atomic::Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while supervisor.export().tickets[0].assignments.len() < 2
            && std::time::Instant::now() < deadline
        {
            runtime.pass_detached(Arc::clone(&executor));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            supervisor.export().tickets[0].assignments.len(),
            2,
            "the follow-up turn runs once the first worker is gone"
        );
    }

    #[test]
    fn a_mid_turn_say_reaches_a_running_child_and_is_not_repeated() {
        let supervisor = Arc::new(Supervisor::new());
        supervisor.receive(&ask("deploy the api", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.take_inputs(&id);
        supervisor.say(&id, "use the staging key").expect("said");

        let runtime = Runtime::new(Arc::clone(&supervisor));
        let control = Arc::new(RecordingControl {
            accept: true,
            ..Default::default()
        });
        runtime.workers.lock().insert(
            id.clone(),
            WorkerSlot {
                running: true,
                cancel: CancelToken::new(),
                control: Some(Arc::clone(&control) as Arc<dyn crate::worker_channel::WorkerControl>),
            },
        );

        runtime.steer_live_worker(&id);

        let sends = control.steers();
        assert_eq!(sends.len(), 1, "one message, one write");
        assert_eq!(sends[0].1, "use the staging key");
        assert!(
            sends[0].0.starts_with(crate::SAY_PREFIX),
            "the write carries the input id the child reports back"
        );
        assert!(
            supervisor.take_mid_turn_says(&id).is_empty(),
            "a message the child took must not become a second turn"
        );
    }

    #[test]
    fn a_mid_turn_say_stays_queued_when_no_child_can_take_it() {
        // An in-process turn has no control handle: its executor polls the
        // supervisor at each step, so the input must stay unread here.
        let supervisor = Arc::new(Supervisor::new());
        supervisor.receive(&ask("deploy the api", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.take_inputs(&id);
        supervisor.say(&id, "use the staging key").expect("said");

        let runtime = Runtime::new(Arc::clone(&supervisor));
        runtime.steer_live_worker(&id);

        let says = supervisor.take_mid_turn_says(&id);
        assert_eq!(says.len(), 1, "the poller still finds the correction");
        assert_eq!(says[0].1, "use the staging key");
    }

    #[test]
    fn a_failed_turn_queues_its_steered_message_again() {
        let supervisor = Arc::new(Supervisor::new());
        supervisor.receive(&ask("deploy the api", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.take_inputs(&id);
        supervisor.say(&id, "use the staging key").expect("said");

        let runtime = Runtime::new(Arc::clone(&supervisor));
        let control = Arc::new(RecordingControl {
            accept: true,
            ..Default::default()
        });
        runtime.workers.lock().insert(
            id.clone(),
            WorkerSlot {
                running: true,
                cancel: CancelToken::new(),
                control: Some(Arc::clone(&control) as Arc<dyn crate::worker_channel::WorkerControl>),
            },
        );
        runtime.steer_live_worker(&id);
        assert_eq!(
            runtime.steered.lock().get(&id).map(Vec::len),
            Some(1),
            "the input id is held until the turn settles"
        );

        Runtime::recover_steers(&supervisor, &runtime.workers, &runtime.steered, &id, false);

        let says = supervisor.take_mid_turn_says(&id);
        assert_eq!(
            says.len(),
            1,
            "a failed turn makes the correction unread again"
        );
        assert_eq!(says[0].1, "use the staging key");
        assert!(
            runtime.steered.lock().get(&id).is_none(),
            "the entry is consumed"
        );
    }

    #[test]
    fn a_delivered_message_is_not_repeated_by_a_successful_turn() {
        let supervisor = Arc::new(Supervisor::new());
        supervisor.receive(&ask("deploy the api", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.take_inputs(&id);
        supervisor.say(&id, "use the staging key").expect("said");

        let runtime = Runtime::new(Arc::clone(&supervisor));
        let control = Arc::new(RecordingControl {
            accept: true,
            ..Default::default()
        });
        runtime.workers.lock().insert(
            id.clone(),
            WorkerSlot {
                running: true,
                cancel: CancelToken::new(),
                control: Some(Arc::clone(&control) as Arc<dyn crate::worker_channel::WorkerControl>),
            },
        );
        runtime.steer_live_worker(&id);
        // The child reports the id it drained in its `finished` report.
        let drained = runtime.steered.lock().get(&id).cloned().unwrap_or_default();
        control.delivered.lock().extend(drained);
        Runtime::recover_steers(&supervisor, &runtime.workers, &runtime.steered, &id, false);

        assert!(
            supervisor.take_mid_turn_says(&id).is_empty(),
            "a delivered message is not repeated"
        );
    }

    #[test]
    fn a_late_steer_on_a_successful_turn_stays_unread() {
        let supervisor = Arc::new(Supervisor::new());
        supervisor.receive(&ask("deploy the api", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.take_inputs(&id);
        supervisor.say(&id, "use the staging key").expect("said");

        let runtime = Runtime::new(Arc::clone(&supervisor));
        let control = Arc::new(RecordingControl {
            accept: true,
            ..Default::default()
        });
        runtime.workers.lock().insert(
            id.clone(),
            WorkerSlot {
                running: true,
                cancel: CancelToken::new(),
                control: Some(Arc::clone(&control) as Arc<dyn crate::worker_channel::WorkerControl>),
            },
        );
        runtime.steer_live_worker(&id);
        // The write succeeded, but the child finished before its next step: no
        // id in the report. The message must survive as the next turn's input.
        Runtime::recover_steers(&supervisor, &runtime.workers, &runtime.steered, &id, false);

        let says = supervisor.take_mid_turn_says(&id);
        assert_eq!(says.len(), 1, "a late correction is not lost");
        assert_eq!(says[0].1, "use the staging key");
    }

    #[test]
    fn a_write_that_fails_puts_the_message_back_immediately() {
        let supervisor = Arc::new(Supervisor::new());
        supervisor.receive(&ask("deploy the api", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.take_inputs(&id);
        supervisor.say(&id, "use the staging key").expect("said");

        let runtime = Runtime::new(Arc::clone(&supervisor));
        // The control refuses the write: the turn ended between the pass's look
        // and the socket write.
        let control = Arc::new(RecordingControl::default());
        runtime.workers.lock().insert(
            id.clone(),
            WorkerSlot {
                running: true,
                cancel: CancelToken::new(),
                control: Some(Arc::clone(&control) as Arc<dyn crate::worker_channel::WorkerControl>),
            },
        );
        runtime.steer_live_worker(&id);

        assert!(
            runtime.steered.lock().get(&id).is_none(),
            "a refused write is not recorded as pending"
        );
        let says = supervisor.take_mid_turn_says(&id);
        assert_eq!(says.len(), 1, "the message is unread again");
        assert_eq!(says[0].1, "use the staging key");
    }

    /// A worker control that records what it was asked to hand to the turn.
    #[derive(Default)]
    struct RecordingControl {
        steers: parking_lot::Mutex<Vec<(String, String)>>,
        delivered: parking_lot::Mutex<Vec<String>>,
        accept: bool,
    }

    impl RecordingControl {
        fn steers(&self) -> Vec<(String, String)> {
            self.steers.lock().clone()
        }
    }

    impl crate::worker_channel::WorkerControl for RecordingControl {
        fn cancel(&self) {}
        fn kill(&self) {}
        fn steer(&self, id: &str, text: &str) -> bool {
            self.steers.lock().push((id.to_string(), text.to_string()));
            self.accept
        }
        fn delivered(&self) -> Vec<String> {
            self.delivered.lock().clone()
        }
    }

    #[test]
    fn the_synchronous_pass_defers_a_deliver_for_a_live_worker() {
        // The detached loop learned this guard first; `pass` used to start a
        // second turn synchronously for a deliver naming a live ticket,
        // overwriting the running slot and racing it on the same sandbox and
        // session row. The same guard must hold here.
        struct Gate {
            release: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Executor for Gate {
            fn run(&self, _: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
                while !self.release.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(ready())
            }
        }
        let supervisor = Arc::new(Supervisor::new());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let live: Arc<dyn Executor> = Arc::new(Gate {
            release: Arc::clone(&release),
        });

        supervisor.receive(&ask("slow job", "th1"));
        runtime.pass_detached(Arc::clone(&live));
        let id = supervisor.view().rows()[0].id.clone();
        assert!(
            runtime.is_running(&id),
            "the first turn must be live for the race to be reachable"
        );

        supervisor.say(&id, "add a note").expect("say");
        let recorder = RecordingExecutor::new(ready());
        let outcome = runtime.pass(&recorder);
        assert_eq!(
            outcome.dispatched, 0,
            "a deliver for a live worker must not start a second worker: {outcome:?}"
        );
        assert_eq!(
            recorder.launched(),
            0,
            "the synchronous executor must not run while the ticket is live"
        );
        assert_eq!(
            supervisor.export().tickets[0].assignments.len(),
            1,
            "no second assignment row for a turn nobody started"
        );

        // Once the live turn ends, the queued deliver gets its own turn.
        release.store(true, std::sync::atomic::Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while runtime.is_running(&id) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!runtime.is_running(&id), "the first turn ends");
        let outcome = runtime.pass(&recorder);
        assert_eq!(
            outcome.dispatched, 1,
            "the deferred deliver runs once the worker is gone: {outcome:?}"
        );
        assert_eq!(recorder.launched(), 1);
    }

    #[test]
    fn a_running_worker_is_visible_to_the_runtime() {
        struct Slow {
            saw_running: ParkingMutex<bool>,
            runtime: ParkingMutex<Option<Arc<Runtime>>>,
        }
        impl Executor for Slow {
            fn run(
                &self,
                ticket_id: &str,
                _: &str,
                _cancel: &CancelToken,
            ) -> Result<Delivery, String> {
                if let Some(runtime) = self.runtime.lock().as_ref() {
                    *self.saw_running.lock() = runtime.is_running(ticket_id);
                }
                Ok(ready())
            }
        }
        let supervisor = Arc::new(Supervisor::new());
        let slow = Slow {
            saw_running: ParkingMutex::new(false),
            runtime: ParkingMutex::new(None),
        };
        let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
        *slow.runtime.lock() = Some(Arc::clone(&runtime));

        supervisor.receive(&ask("fix", "th1"));
        runtime.pass(&slow);
        assert!(
            *slow.saw_running.lock(),
            "the runtime should know the ticket is running"
        );
        assert!(!runtime.is_running("tk-h-fix"));
    }

    /// Stopping a ticket must reach the worker, not just the bookkeeping.
    ///
    /// The old behaviour removed the slot entry and called the ticket stopped
    /// while the thread kept running a model call; the slot count and the real
    /// concurrency then disagreed. Here the worker blocks until it is told to
    /// stop, which is the only way to observe that the signal arrives.
    #[test]
    fn a_cancelled_worker_is_signalled_and_its_result_is_dropped() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Patient {
            stopped: Arc<AtomicBool>,
            released: Arc<AtomicBool>,
        }

        impl Executor for Patient {
            fn run(
                &self,
                _ticket: &str,
                _prompt: &str,
                cancel: &CancelToken,
            ) -> Result<Delivery, String> {
                // Wait for the supervisor's stop, then report anyway: a
                // cancelled worker's report must not reach the ticket.
                while !cancel.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                self.stopped.store(true, Ordering::SeqCst);
                self.released.store(true, Ordering::SeqCst);
                Ok(Delivery::built_in(Report {
                    state: ReportState::Ready,
                    summary: "work nobody wants any more".to_string(),
                    question: None,
                    reviewed: false,
                }))
            }
        }

        let supervisor = Arc::new(Supervisor::new());
        let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
        let stopped = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let executor: Arc<dyn Executor> = Arc::new(Patient {
            stopped: Arc::clone(&stopped),
            released: Arc::clone(&released),
        });

        supervisor.receive(&Trigger {
            id: "cancel-1".to_string(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: "block until stopped".to_string(),
            thread: ThreadKey("cancel-thread".to_string()),
            acceptance: Vec::new(),
            at: 0,
        });
        runtime.pass_detached(Arc::clone(&executor));

        // The worker is now blocked, holding a slot.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !runtime.is_running("tk-cancel-1") && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(runtime.is_running("tk-cancel-1"), "worker must be running");

        supervisor.stop("tk-cancel-1").expect("stop accepted");
        // The stop arrives as an effect; a pass turns it into a signal.
        runtime.pass_detached(Arc::clone(&executor));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !stopped.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            stopped.load(Ordering::SeqCst),
            "the worker must observe the stop"
        );

        // The slot is released only after the thread returns.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while runtime.is_running("tk-cancel-1") && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!runtime.is_running("tk-cancel-1"), "slot must be released");
        // And the stopped ticket never takes the cancelled work as a result.
        assert_eq!(
            supervisor.view().rows()[0].stage,
            crate::stage::Stage::Ended
        );
    }

    /// A cancel listener runs on the stopping thread, not on the next poll.
    ///
    /// This is the difference between "stopped" as a label and "stopped" as a
    /// fact: a turn blocked inside a model call cannot poll anything, so the
    /// only way a stop reaches it promptly is a callback fired by the stop
    /// itself. The test asserts both halves — the listener runs, and it runs
    /// once even when two stops land.
    #[test]
    fn a_cancel_listener_fires_immediately_and_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let token = CancelToken::new();
        let fired = Arc::new(AtomicUsize::new(0));
        {
            let fired = Arc::clone(&fired);
            token.on_cancel(Arc::new(move || {
                fired.fetch_add(1, Ordering::SeqCst);
            }));
        }
        assert_eq!(fired.load(Ordering::SeqCst), 0, "not before a stop");

        // The stop thread itself runs the listener, so the count is already
        // right when `cancel` returns.
        token.cancel();
        assert_eq!(fired.load(Ordering::SeqCst), 1, "the stop runs it");
        token.cancel();
        assert_eq!(
            fired.load(Ordering::SeqCst),
            1,
            "a second stop must not run it again"
        );

        // A listener registered after the stop is not lost: it runs at once. A
        // worker that started while the stop was landing would otherwise miss
        // it and keep working.
        let late = CancelToken::new();
        late.cancel();
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let ran = Arc::clone(&ran);
            late.on_cancel(Arc::new(move || {
                ran.store(true, Ordering::SeqCst);
            }));
        }
        assert!(ran.load(Ordering::SeqCst), "a late listener runs at once");
    }

    /// A stopped turn never reports its result, and the ticket stays stopped.
    ///
    /// The defect: a worker that finished its model call *after* the person
    /// stopped the ticket reported `Ready`, which the supervisor accepted as
    /// new work on an ended ticket. The runtime must drop the delivery of a
    /// cancelled turn instead of recording it.
    #[test]
    fn a_stopped_turns_late_report_is_dropped() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SlowButSure {
            finished: Arc<AtomicBool>,
        }
        impl Executor for SlowButSure {
            fn run(
                &self,
                _: &str,
                _prompt: &str,
                cancel: &CancelToken,
            ) -> Result<Delivery, String> {
                // The work lands *after* the stop: exactly the race.
                while !cancel.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                self.finished.store(true, Ordering::SeqCst);
                Ok(Delivery::built_in(Report {
                    state: ReportState::Ready,
                    summary: "finished anyway".to_string(),
                    question: None,
                    reviewed: false,
                }))
            }
        }

        let supervisor = Arc::new(Supervisor::new());
        let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
        let finished = Arc::new(AtomicBool::new(false));
        let executor: Arc<dyn Executor> = Arc::new(SlowButSure {
            finished: Arc::clone(&finished),
        });

        supervisor.receive(&ask("race", "race-th"));
        runtime.pass_detached(Arc::clone(&executor));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.stop(&id).expect("stopped");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !finished.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(finished.load(Ordering::SeqCst), "the turn ran to its end");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while runtime.is_running(&id) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!runtime.is_running(&id), "the slot is released");
        // The ended ticket never sees the late "finished anyway".
        let row = supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.id == id)
            .cloned()
            .expect("row");
        assert_eq!(row.stage, crate::stage::Stage::Ended);
        assert!(
            !row.detail.contains("finished anyway"),
            "a stopped turn's report must be dropped: {row:?}"
        );
    }

    /// A registered process handle is signalled by a stop, not only the token.
    ///
    /// The cooperative token can only reach a worker that polls it. A child
    /// process blocked inside its own model call does not, so a stop must also
    /// reach the handle the executor registered — otherwise "stopped" would be
    /// a bookkeeping fact while the child kept running.
    #[test]
    fn a_stop_reaches_a_registered_process_handle() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct Handle {
            cancelled: Arc<AtomicBool>,
            kills: Arc<AtomicUsize>,
        }
        impl WorkerControl for Handle {
            fn cancel(&self) {
                self.cancelled.store(true, Ordering::SeqCst);
            }
            fn kill(&self) {
                self.kills.fetch_add(1, Ordering::SeqCst);
            }
        }

        /// Blocks until the token, the handle or the budget says stop.
        struct Registers {
            handle: Arc<Handle>,
        }
        impl Executor for Registers {
            fn run(
                &self,
                _ticket: &str,
                _prompt: &str,
                _cancel: &CancelToken,
            ) -> Result<Delivery, String> {
                // Model a process worker that only stops when its handle is
                // signalled: exiting on the cooperative token would race this
                // test — the worker could clean up its slot before the second
                // pass dispatches the queued `Cancel`, and `signal_cancel`
                // would find no entry to signal. The token is what reaches a
                // turn parked in a model call; the handle is what reaches a
                // child process, which is the path this test pins.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !self.handle.cancelled.load(Ordering::SeqCst)
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(ready())
            }
        }

        let supervisor = Arc::new(Supervisor::new());
        let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
        let handle = Arc::new(Handle {
            cancelled: Arc::new(AtomicBool::new(false)),
            kills: Arc::new(AtomicUsize::new(0)),
        });
        let executor: Arc<dyn Executor> = Arc::new(Registers {
            handle: Arc::clone(&handle),
        });

        supervisor.receive(&ask("long turn", "proc-th"));
        let ticket = "tk-h-long turn";
        // Register from the worker's own start, as an executor does right after
        // spawn: the slot exists before `run` is entered. The token is captured
        // here too, so the assertion does not race the worker's exit.
        let workers = Arc::clone(&runtime.workers);
        let control: Arc<dyn WorkerControl> = Arc::clone(&handle) as Arc<dyn WorkerControl>;
        let register = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                let mut guard = workers.lock();
                if let Some(slot) = guard.get_mut("tk-h-long turn") {
                    slot.control = Some(control);
                    return slot.cancel.clone();
                }
                drop(guard);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            panic!("the worker never took a slot");
        });
        runtime.pass_detached(Arc::clone(&executor));
        let token = register.join().unwrap();

        supervisor.stop(ticket).expect("stop accepted");
        // The stop arrives as an effect; a pass turns it into a signal.
        runtime.pass_detached(executor);

        assert!(
            handle.cancelled.load(Ordering::SeqCst),
            "the registered handle must be told to stop"
        );
        assert!(
            token.is_cancelled(),
            "the cooperative token is signalled as well"
        );
        assert_eq!(handle.kills.load(Ordering::SeqCst), 0, "cancel, not kill");
    }

    /// A reaped ticket has a cancelled turn and a fresh one at the same time.
    ///
    /// The cancelled thread used to remove the slot unconditionally, which
    /// deleted the *replacement's* entry: the runtime then believed nothing was
    /// running while a model call was in flight, so the card showed an idle
    /// ticket and the stall watchdog could never see it again.
    #[test]
    fn a_cancelled_worker_does_not_erase_its_replacement_slot() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Patient {
            started: Arc<AtomicBool>,
            released: Arc<AtomicBool>,
        }

        impl Executor for Patient {
            fn run(
                &self,
                _ticket: &str,
                prompt: &str,
                cancel: &CancelToken,
            ) -> Result<Delivery, String> {
                self.started.store(true, Ordering::SeqCst);
                if prompt.contains("second") {
                    // The replacement stays in flight until the test releases it.
                    while !self.released.load(Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    return Ok(ready());
                }
                // The first turn ends as soon as it is cancelled.
                while !cancel.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err("stopped".to_string())
            }
        }

        let supervisor = Arc::new(Supervisor::new());
        let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
        let started = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let executor: Arc<dyn Executor> = Arc::new(Patient {
            started: Arc::clone(&started),
            released: Arc::clone(&released),
        });

        supervisor.receive(&ask("first", "slot-thread"));
        let id = supervisor.view().rows()[0].id.clone();
        runtime.pass_detached(Arc::clone(&executor));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !started.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let old_token = runtime
            .workers
            .lock()
            .get(&id)
            .map(|slot| slot.cancel.clone())
            .expect("the first turn holds a slot");

        // Stop and relaunch, as a person's follow-up does: the old thread
        // retires its own entry, and the replacement's slot survives. The
        // deliver waits for the old worker to be gone first — one worker per
        // ticket is the invariant; starting the replacement while the first
        // thread still wound down is the race the live-deliver guard pins.
        supervisor.say(&id, "second").expect("message accepted");
        old_token.cancel();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while runtime.is_running(&id) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        runtime.pass_detached(Arc::clone(&executor));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !runtime.is_running(&id) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let current = runtime
            .workers
            .lock()
            .get(&id)
            .map(|slot| slot.cancel.clone());
        assert!(
            current
                .as_ref()
                .is_some_and(|token| !token.same_as(&old_token)),
            "the replacement holds its own slot"
        );
        released.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while runtime.is_running(&id) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!runtime.is_running(&id), "the replacement retires it");
    }

    /// A reply the person just typed must not queue behind machine work.
    ///
    /// This is the invariant the reserved slot exists for: with every ordinary
    /// slot taken, a ticket carrying an unanswered human input still starts.
    /// `pass_detached` used to pass `by_person=false` unconditionally, so a
    /// person waited behind their own background jobs.
    #[test]
    fn a_persons_reply_takes_the_reserved_slot() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Counting {
            ran: Arc<AtomicUsize>,
        }
        impl Executor for Counting {
            fn run(&self, _: &str, _prompt: &str, _c: &CancelToken) -> Result<Delivery, String> {
                self.ran.fetch_add(1, Ordering::SeqCst);
                Ok(Delivery::built_in(Report {
                    state: ReportState::Waiting,
                    summary: "waiting".to_string(),
                    question: None,
                    reviewed: false,
                }))
            }
        }

        let supervisor = Arc::new(Supervisor::new());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        let ran = Arc::new(AtomicUsize::new(0));
        let executor: Arc<dyn Executor> = Arc::new(Counting {
            ran: Arc::clone(&ran),
        });

        // Occupy every ordinary slot. `pass` is the synchronous path, so each
        // turn has finished before the next check and the slot accounting is
        // deterministic.
        for index in 0..crate::MAX_WORKERS {
            supervisor.receive(&ask(&format!("background {index}"), &format!("th{index}")));
        }
        runtime.pass(executor.as_ref());
        assert_eq!(
            ran.load(Ordering::SeqCst),
            crate::MAX_WORKERS,
            "the machine workers should have started"
        );
        // A Waiting report releases the slot; re-take them so the board is
        // full when the person speaks.
        for index in 0..crate::MAX_WORKERS {
            let ticket = supervisor
                .view()
                .rows()
                .iter()
                .find(|row| row.thread == format!("th{index}"))
                .map(|row| row.id.clone())
                .expect("background ticket");
            let _ = supervisor.answer(&ticket, "keep going");
        }
        runtime.pass(executor.as_ref());

        // The person answers a question on a *new* ticket while every slot is
        // busy: it must start anyway.
        supervisor.receive(&ask("what did you change?", "person-th"));
        let ticket = supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.thread == "person-th")
            .map(|row| row.id.clone())
            .expect("person ticket");
        supervisor
            .report(
                &ticket,
                Report {
                    state: ReportState::Waiting,
                    summary: "which branch?".to_string(),
                    question: Some("which branch?".to_string()),
                    reviewed: false,
                },
            )
            .expect("report");
        supervisor.answer(&ticket, "main").expect("answer");

        let before = ran.load(Ordering::SeqCst);
        runtime.pass(executor.as_ref());
        assert!(
            ran.load(Ordering::SeqCst) > before,
            "the answered ticket must start even with every normal slot taken"
        );
    }

    /// The detached path must honour the same reserved slot.
    ///
    /// `pass` and `pass_detached` are separate dispatch loops, and only the
    /// detached one runs in production. A fix that lands in `pass` alone would
    /// pass every test while the product still queued a person behind their
    /// own workers.
    #[test]
    fn the_detached_path_counts_an_answer_as_person_work() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Blocking {
            started: Arc<AtomicUsize>,
            release: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Executor for Blocking {
            fn run(&self, _: &str, _prompt: &str, _c: &CancelToken) -> Result<Delivery, String> {
                self.started.fetch_add(1, Ordering::SeqCst);
                while !self.release.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(Delivery::built_in(Report {
                    state: ReportState::Ready,
                    summary: "done".to_string(),
                    question: None,
                    reviewed: false,
                }))
            }
        }

        let supervisor = Arc::new(Supervisor::new());
        let runtime = Runtime::new(Arc::clone(&supervisor));
        let started = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let executor: Arc<dyn Executor> = Arc::new(Blocking {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });

        // One answered question that is ready to run, and MAX_WORKERS busy
        // background tickets, all dispatched through the detached path.
        for index in 0..crate::MAX_WORKERS {
            supervisor.receive(&ask(&format!("background {index}"), &format!("th{index}")));
        }
        runtime.pass_detached(Arc::clone(&executor));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while started.load(Ordering::SeqCst) < crate::MAX_WORKERS
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            started.load(Ordering::SeqCst),
            crate::MAX_WORKERS,
            "the board must be full"
        );

        // The person answers on a fourth ticket.
        supervisor.receive(&ask("what changed?", "person-th"));
        let ticket = supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.thread == "person-th")
            .map(|row| row.id.clone())
            .expect("person ticket");
        supervisor
            .report(
                &ticket,
                Report {
                    state: ReportState::Waiting,
                    summary: "which branch?".to_string(),
                    question: Some("which branch?".to_string()),
                    reviewed: false,
                },
            )
            .expect("report");
        supervisor.answer(&ticket, "main").expect("answer");

        let before = started.load(Ordering::SeqCst);
        runtime.pass_detached(Arc::clone(&executor));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while started.load(Ordering::SeqCst) == before && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let extra = started.load(Ordering::SeqCst) > before;
        release.store(true, Ordering::SeqCst);
        assert!(
            extra,
            "the detached path must start an answered ticket with every normal slot taken"
        );
    }
}
