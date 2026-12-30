use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;

use super::dispatch::{dispatch_turn, Dispatch};
use super::types::{CancelToken, Delivery, Executor, PassOutcome};
use crate::domain::{Report, ReportState};
use crate::engine::{Effect, Outcome, QueuedEffect};
use crate::worker_channel::WorkerControl;
use crate::Supervisor;

/// Owns the pass loop's bookkeeping and the live worker slots.
///
/// The executor is **not** stored: it is passed to [`Runtime::pass`], because
/// the thing that runs a worker (the shell's AI handler) is borrowed for the
/// duration of a turn and must not outlive it or be shared across threads.
pub struct Runtime {
    pub(super) supervisor: Arc<Supervisor>,
    pub(super) workers: Arc<Mutex<HashMap<String, WorkerSlot>>>,
    /// Texts handed to a running child whose turn has not settled yet.
    ///
    /// A steer is consumed from the supervisor's input table when it is
    /// written, so a turn that ends in failure would drop the person's
    /// message. This entry is what [`Self::recover_steers`] re-queues then.
    pub(super) steered: Arc<Mutex<HashMap<String, Vec<String>>>>,
    /// Called after every completed worker turn, so a report that lands while
    /// the shell is blocked on input still reaches disk.
    pub(super) on_report: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Clone, Default)]
pub(super) struct WorkerSlot {
    pub(super) running: bool,
    /// The stop switch for this worker, so a later `Cancel` can reach the
    /// thread that is actually running rather than only its bookkeeping entry.
    pub(super) cancel: CancelToken,
    /// A direct handle to the worker process, when the executor runs one.
    ///
    /// The cancel token is cooperative: it can only reach a worker that polls
    /// it. A process-backed worker also needs its *child* signalled, and only
    /// the executor holds that handle — so it registers one here right after
    /// spawn. `None` for an in-process turn, which has nothing to signal.
    pub(super) control: Option<Arc<dyn WorkerControl>>,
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

    pub(super) fn dispatch(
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
}
