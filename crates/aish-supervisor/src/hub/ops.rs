use crate::domain::{ThreadKey, Ticket, TicketInput};
use crate::engine::Effect;
use crate::same_request;
use crate::Refusal;

/// Everything the hub needs from the supervisor's internals.
///
/// Kept as a small impl block on [`crate::Supervisor`] so the lifecycle
/// commands are one module rather than scattered across `lib.rs`: a reader who
/// asks "what can happen to a session" gets one file, and `lib.rs` keeps its
/// ticket/effect machinery.
impl crate::Supervisor {
    /// Every session the supervisor knows, newest last.
    pub fn sessions_overview(&self) -> Vec<crate::hub::HubSession> {
        self.prune_history(crate::now_secs());
        // Locks are taken one at a time, in the same order everywhere: the
        // live table first, then the state. Nesting them here would be the
        // only place that holds two, and one reversed call site is all a
        // deadlock needs.
        let table = self.sessions();
        let live: std::collections::HashMap<String, crate::session::SessionRow> =
            crate::session::snapshot(&table)
                .into_iter()
                .map(|row| (row.ticket.clone(), row))
                .collect();
        let state = self.state.lock();
        state
            .tickets
            .iter()
            .map(|ticket| {
                let row = live.get(&ticket.id);
                crate::hub::HubSession {
                    id: ticket.id.clone(),
                    title: ticket.title.clone(),
                    lifecycle: crate::hub::lifecycle_of(ticket, &state.tickets),
                    wait: crate::hub::wait_of(ticket, &state.tickets),
                    goal: ticket
                        .inputs
                        .first()
                        .map(|input| crate::card::limit_tokens(&input.text, 200))
                        .unwrap_or_default(),
                    worker: ticket
                        .assignments
                        .last()
                        .map(|assignment| assignment.worker.clone())
                        .unwrap_or_default(),
                    card: ticket.card.clone(),
                    relays: row.map(|row| row.relays).unwrap_or(0),
                    ctx_percent: row.map(|row| row.ctx_percent).unwrap_or(0),
                    updated_at: ticket.last_progress_at,
                }
            })
            .collect()
    }

    /// One session by id.
    pub fn session(&self, id: &str) -> Option<crate::hub::HubSession> {
        self.sessions_overview()
            .into_iter()
            .find(|session| session.id == id)
    }

    /// Start an independent session for `goal` in `thread`.
    ///
    /// Returns the new session's id. The id is content-addressed from the
    /// thread and the goal, so replanning the same request attaches to the
    /// session that already exists instead of starting a duplicate.
    pub fn create_session(
        &self,
        thread: &ThreadKey,
        goal: &str,
        priority: u8,
    ) -> Result<String, Refusal> {
        let goal = goal.trim();
        if goal.is_empty() {
            return Err(Refusal::NotApplicable("a session needs a goal"));
        }
        let base = crate::hub::session_base_id(thread, goal);
        let mut state = self.state.lock();
        // Re-planning the same request attaches to the session that already
        // carries it: one goal in one conversation is one session, whether it
        // is still running, finished or stopped.
        if state.tickets.iter().any(|ticket| ticket.id == base) {
            return Ok(base);
        }
        // The same request may also be in flight under another id — a
        // `/delegate` that started it, a timer that fired the person's own
        // words. That ticket is already doing this work in this conversation,
        // so the session attaches to it instead of starting a second worker on
        // the same instruction. The thread comparison is the scope test: equal
        // text on a different thread is a different workspace and a separate
        // task.
        if let Some(existing) = state.tickets.iter().find(|ticket| {
            !ticket.ended
                && &ticket.thread == thread
                && ticket
                    .inputs
                    .first()
                    .is_some_and(|input| same_request(&input.text, goal))
        }) {
            return Ok(existing.id.clone());
        }
        let id = base;
        state.tickets.push(Ticket {
            id: id.clone(),
            title: crate::title_from_text(goal),
            mandate: crate::explicit_mandate(goal),
            thread: thread.clone(),
            ended: false,
            prereqs: Vec::new(),
            priority,
            acceptance: Vec::new(),
            last_progress_at: 0,
            started_at: crate::watchdog::now_secs(),
            attempts: 0,
            retry_at: 0,
            attention: None,
            assignments: Vec::new(),
            inputs: vec![TicketInput {
                trigger_id: id.clone(),
                text: goal.to_string(),
                read: false,
            }],
            card: None,
            conversing: false,
            origin: None,
            direct_command_approved: false,
        });
        crate::launch_once(&mut state, &id);
        // An id is content-addressed, so the same goal in the same thread is the
        // same id — including the id of a session a person deleted earlier. The
        // delete retired that id so no late turn could write its row back; a
        // newly minted ticket legitimately owns it again, which is what `revive`
        // says (and it moves the generation past every turn that existed
        // before, so the deleted session's writers stay fenced out).
        crate::session::revive(&self.session_generations, &id);
        Ok(id)
    }

    /// Resume a session: hand its result card to a fresh turn.
    ///
    /// The card, not the transcript (§1.2 of the board spec). A session that
    /// never reported still resumes — with an explicit "no card" note, so the
    /// worker does not read silence as "nothing was done".
    pub fn resume_session(&self, id: &str) -> Result<String, Refusal> {
        let mut state = self.state.lock();
        let index = state
            .tickets
            .iter()
            .position(|ticket| ticket.id == id)
            .ok_or_else(|| Refusal::UnknownTicket(id.to_string()))?;
        let lifecycle = crate::hub::lifecycle_of(&state.tickets[index], &state.tickets);
        if !lifecycle.can_resume() {
            return Err(match lifecycle {
                crate::hub::SessionLifecycle::Running => {
                    Refusal::NotApplicable("it is running; stop it before resuming")
                }
                crate::hub::SessionLifecycle::Waiting => {
                    match crate::hub::wait_of(&state.tickets[index], &state.tickets) {
                        // A question is what the turn ended on; a review is work
                        // that already finished. Both refuse a resume, but for
                        // different reasons and with different remedies, so the
                        // sentence names which one it is.
                        Some(crate::hub::SessionWait::Review) => Refusal::NotApplicable(
                            "it is finished and waiting for acceptance, not for a resume",
                        ),
                        _ => {
                            Refusal::NotApplicable("it is waiting for an answer, not for a resume")
                        }
                    }
                }
                _ => Refusal::NotApplicable("this session cannot be resumed"),
            });
        }
        if state.running.contains(&state.tickets[index].id) {
            return Err(Refusal::NotApplicable("a worker still holds this session"));
        }
        {
            let ticket = &mut state.tickets[index];
            let card = ticket.card.clone();
            let seq = ticket.inputs.len() + 1;
            ticket.inputs.push(TicketInput {
                trigger_id: format!("resume-{id}-{seq}"),
                text: crate::hub::resume_input(card.as_ref()),
                read: false,
            });
            // A resume is a person's act, so it clears the stale `ended` flag
            // an accepted session carries: the work is open again on the same
            // id, which is what "resume" means to somebody looking at the
            // board.
            ticket.ended = false;
            ticket.attention = None;
            ticket.assignments.push(crate::domain::Assignment {
                id: format!("{id}-{}", ticket.assignments.len() + 1),
                state: crate::domain::AssignmentState::Pending,
                report: None,
                worker: String::new(),
            });
        }
        state.queue.enqueue(Effect::Deliver {
            ticket_id: id.to_string(),
        });
        // The ticket may have been retired by a stop, an accept or a delete —
        // the row that belonged to the turn before this one must not be the one
        // the resumed turn writes, and the resumed turn must be allowed to
        // publish at all. Reviving under the state lock keeps a dispatch from
        // starting the new turn between the two writes.
        crate::session::revive(&self.session_generations, id);
        Ok(id.to_string())
    }

    /// Stop a session's worker but leave the session resumable.
    ///
    /// Different from [`crate::Supervisor::stop`], which *ends* the ticket: a
    /// stop here signals the running turn and drops whatever follow-up was
    /// queued, and the session stays on the board as `Idle`.
    pub fn stop_session(&self, id: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        let index = state
            .tickets
            .iter()
            .position(|ticket| ticket.id == id)
            .ok_or_else(|| Refusal::UnknownTicket(id.to_string()))?;
        let lifecycle = crate::hub::lifecycle_of(&state.tickets[index], &state.tickets);
        // `done` is the ordinary ended state, but a session the watchdog ended
        // reads `failed` and is still over: the guard is the ticket's own flag,
        // so "stop" never resolves into a stop of work that no longer exists.
        if state.tickets[index].ended || lifecycle == crate::hub::SessionLifecycle::Done {
            return Err(Refusal::AlreadyEnded(id.to_string()));
        }
        // The worker keeps its assignment row (the Cancel effect is about to
        // reach it); what a stop changes is that nothing new is handed to it.
        state.running.retain(|running| running != id);
        state.queue.retain(|queued| match &queued.effect {
            Effect::Launch { ticket_id } | Effect::Deliver { ticket_id } => ticket_id != id,
            Effect::Cancel { .. } => true,
        });
        if let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == id) {
            // A turn that was in flight is interrupted, not ended: the session
            // must read as "no worker" so a resume is allowed, while ending it
            // would claim the work finished.
            if let Some(assignment) = ticket.assignments.last_mut() {
                if assignment.state == crate::domain::AssignmentState::Running {
                    assignment.state = crate::domain::AssignmentState::Interrupted;
                }
            }
            ticket.attention = None;
            // A stop ends the conversation as well as the turn: the worker is
            // being killed, so a ticket left marked `conversing` would keep
            // reading as "listening" for a process that is gone.
            ticket.conversing = false;
            ticket.attempts = 0;
            // A person's stop is a reset: the backoff decided for the turn
            // that just ended must not delay the resume they ask for next.
            ticket.retry_at = 0;
            // Any input nobody read yet is dropped: it was meant for the turn
            // that just stopped, and handing it to the *next* resume would run
            // a stale instruction the person never confirmed.
            ticket.inputs.retain(|input| input.read);
        }
        state.queue.enqueue(Effect::Cancel {
            ticket_id: id.to_string(),
        });
        // Signal the turn *now* rather than waiting for the next pass to reach
        // the queued cancel. A worker blocked in an approval holds no lock the
        // pass could take, and a pass that is itself inside another ticket's
        // synchronous turn would never reach the effect — which is how "stop"
        // came to mean "stop at some point in the future, if at all". The
        // queued effect stays as the fallback for a turn that has not
        // registered a token yet (it is dispatched between this write and the
        // worker's first poll).
        //
        // Cloned out and fired after the lock is released: `cancel` runs the
        // turn's listeners (a session token, a child's channel, a process
        // handle), and any of them that reached back into the supervisor would
        // deadlock under this lock.
        let token = state.cancels.get(id).cloned();
        drop(state);
        // Wake every approval waiter: a worker parked on a decision has to
        // re-check the token above and return `Denied` instead of sitting out
        // the stall timeout.
        self.decide_cv.notify_all();
        if let Some(token) = token {
            token.cancel();
        }
        // A stop keeps the session (it is resumable), so its row stays — but the
        // turn that was running must not write into it any more, and the row must
        // stop claiming a spinner or a parked approval. One call does both, in one
        // critical section: fencing alone would leave a row claiming work, parking
        // alone would let the still-cancelling turn write it again.
        crate::session::fence(&self.sessions(), &self.session_generations, id);
        // A stopped turn is not evidence about the next one.
        self.forget_loop(id);
        Ok(())
    }

    /// Remove a session for good: the one operation with no way back.
    ///
    /// Different from [`Self::stop_session`], and the difference is the whole
    /// reason both exist: a stop cancels the turn and keeps the session on the
    /// board, resumable from its result card, while a delete takes the ticket,
    /// its queued effects, its live row and its durable row away and leaves
    /// **no tombstone**. Afterwards the id is simply unknown — a resume or a
    /// second delete is [`Refusal::UnknownTicket`], never a revival.
    ///
    /// A running turn is cancelled **first**, through the same channels a stop
    /// uses (the turn's own token, the queued `Cancel` effect that reaches the
    /// runtime's process handle, the decision condvar), so nothing can write
    /// back into a session that no longer exists. The row is *retired* rather
    /// than merely removed for the same reason: a worker still unwinding from
    /// the cancelled turn holds a token from before this call, and retirement
    /// is what turns its late write into a no-op instead of a resurrection.
    ///
    /// Two consequences are deliberate:
    ///
    /// * A pending approval card raised by this session is dropped with it. It
    ///   asks a person to authorize work in a session that is gone, and
    ///   answering it would only write a verdict nobody can act on. Answered
    ///   records stay: they are the audit of gates that really happened.
    /// * The edge is dropped from every session that waited on this one, and
    ///   the released sessions are launched if they are otherwise ready. The
    ///   alternative — leaving the edge — is worse than it looks: a
    ///   prerequisite id that resolves to no ticket is `Pending` forever
    ///   (`stage`), so its dependents would sit on the board claiming
    ///   `Queued` with no effect that could ever run them, which is the
    ///   "queued forever" the dispatch gate exists to prevent. A released
    ///   session runs without the deleted session's result card; that is
    ///   honest, because the card it would have waited for no longer exists.
    pub fn delete_session(&self, id: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        if !state.tickets.iter().any(|ticket| ticket.id == id) {
            return Err(Refusal::UnknownTicket(id.to_string()));
        }
        // Cancel before forgetting, in the same order a stop uses: the worker
        // keeps running until its token says otherwise, and this id is about
        // to stop existing underneath it.
        //
        // Whether a turn can still be in flight is read *before* the ticket
        // goes: an idle session needs no cancel, and queueing one anyway would
        // leave a `Cancel` the board counts as pending work for a session that
        // does not exist.
        let in_flight =
            state.running.iter().any(|running| running == id) || state.cancels.contains_key(id);
        state.running.retain(|running| running != id);
        // Every effect aimed at the session goes, a cancel included: one is
        // re-queued below, and only when there is something left to stop. A
        // stale cancel kept from an earlier stop would otherwise be counted as
        // pending work for an id that no longer exists.
        state.queue.retain(|queued| match &queued.effect {
            Effect::Launch { ticket_id }
            | Effect::Deliver { ticket_id }
            | Effect::Cancel { ticket_id } => ticket_id != id,
        });
        // The turn's stop switch leaves the map with its ticket; it is fired
        // after the lock is released, because `cancel` runs the turn's
        // listeners (the worker's channel, its child process handle) and any of
        // them that reached back into the supervisor would deadlock.
        let token = state.cancels.remove(id);
        // A cancel effect is needed only for the window where a slot is taken
        // but the turn has not registered its switch yet (a dispatch runs
        // between the two). Once a token exists, firing it reaches every stop
        // channel the worker has — including the process handle — so queueing
        // an effect as well would leave the board animating for an id that is
        // already gone.
        if in_flight && token.is_none() {
            state.queue.enqueue(Effect::Cancel {
                ticket_id: id.to_string(),
            });
        }
        state
            .decisions
            .retain(|decision| decision.ticket != id || !decision.state.is_pending());
        // The edge is dropped before the ticket is: a prerequisite that no
        // longer resolves would hold its dependents `Pending` for the life of
        // the store.
        for ticket in &mut state.tickets {
            ticket.prereqs.retain(|prereq| prereq != id);
        }
        state.tickets.retain(|ticket| ticket.id != id);
        // Whatever waited only on this session is now runnable (or at least no
        // longer pinned by an id that cannot answer). Queued under the state
        // lock so a pass cannot start a turn between the removal and this call.
        Self::launch_ready_dependents(&mut state);
        // Retired, not fenced: the generation moves past every token handed out
        // so far *and* the ticket may no longer own a row, so a worker still
        // unwinding from the cancelled turn cannot recreate it. Done before the
        // state lock is released — `state → generation → table` is the order
        // `relay` already takes — because a create that re-mints this
        // content-addressed id is the later decision: it must not revive the id
        // and then have this retire fence it out again.
        crate::session::retire(&self.sessions(), &self.session_generations, id);
        drop(state);
        self.decide_cv.notify_all();
        if let Some(token) = token {
            token.cancel();
        }
        self.dependency_cards.lock().remove(id);
        self.output_marks.lock().remove(id);
        self.block_marks.lock().remove(id);
        self.forget_loop(id);
        // A ticket's standing answers die with it: a recreated id must not
        // inherit authority it was never given.
        self.state.lock().grants.retain(|grant| grant.ticket != id);
        Ok(())
    }

    /// Record the result card a worker handed back for `ticket`.
    ///
    /// The card is the durable record (`Ticket::card`); the report summary
    /// stays for the current session's CHAT line. Merging them at the source is
    /// what keeps "what did this session do" answerable without replaying
    /// prose.
    pub fn record_card(&self, ticket_id: &str, card: crate::card::ResultCard) {
        let mut state = self.state.lock();
        if let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == ticket_id) {
            if !card.is_empty() {
                ticket.card = Some(card);
            }
        }
    }

    /// The stage check shared by `accept` and atomic review acceptance.
    pub(crate) fn require_review_stage_locked(
        state: &crate::State,
        ticket_id: &str,
    ) -> Result<(), crate::Refusal> {
        let ticket = state
            .tickets
            .iter()
            .find(|t| t.id == ticket_id)
            .ok_or_else(|| crate::Refusal::UnknownTicket(ticket_id.to_string()))?;
        if ticket.ended {
            return Err(crate::Refusal::AlreadyEnded(ticket_id.to_string()));
        }
        let stage = crate::stage::ticket_stage_in(ticket, &state.tickets);
        if !matches!(
            stage,
            crate::stage::Stage::Person(crate::stage::PersonAction::Review)
        ) {
            return Err(crate::Refusal::NotApplicable(
                "only finished work can be accepted",
            ));
        }
        Ok(())
    }

    /// Mark a reviewed ticket accepted and release its dependents.
    pub(crate) fn finish_accept_locked(state: &mut crate::State, ticket_id: &str) {
        if let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == ticket_id) {
            ticket.ended = true;
            ticket.attention = None;
        }
        state.running.retain(|running| running != ticket_id);
        Self::launch_ready_dependents(state);
    }

    /// Atomically verify the review card still matches the reviewed event,
    /// attach the per-criterion verdicts, and accept the ticket.
    ///
    /// A delayed review must not write verdicts onto a newer report's card or
    /// accept work the person has since replaced with a follow-up turn.
    pub fn accept_review_with_criteria(
        &self,
        ticket_id: &str,
        expected_card: &str,
        expected_card_truncated: bool,
        expected_acceptance: &[String],
        card_acceptance: Vec<String>,
    ) -> Result<(), crate::Refusal> {
        let mut state = self.state.lock();
        Self::require_review_stage_locked(&state, ticket_id)?;
        {
            let ticket = state
                .tickets
                .iter_mut()
                .find(|t| t.id == ticket_id)
                .ok_or_else(|| crate::Refusal::UnknownTicket(ticket_id.to_string()))?;
            // Review events carry criteria bounded to 500 UTF-8 bytes for the
            // prompt; compare under the same bound so an unchanged long
            // criterion is not reported as stale.
            let criteria_match =
                ticket.acceptance.len() == expected_acceptance.len()
                    && ticket.acceptance.iter().zip(expected_acceptance).all(
                        |(current, expected)| {
                            let bounded = if current.len() <= 500 {
                                current.as_str()
                            } else {
                                let mut end = 500;
                                while !current.is_char_boundary(end) {
                                    end -= 1;
                                }
                                &current[..end]
                            };
                            bounded == expected
                        },
                    );
            if !criteria_match {
                return Err(crate::Refusal::NotApplicable(
                    "the review event is stale (criteria changed)",
                ));
            }
            let source = ticket
                .card
                .as_ref()
                .map(|card| card.body.as_str())
                .filter(|body| !body.is_empty())
                .or_else(|| ticket.latest_report().map(|report| report.summary.as_str()))
                .unwrap_or("");
            let current = source == expected_card
                || (expected_card_truncated && source.starts_with(expected_card));
            if !current {
                return Err(crate::Refusal::NotApplicable(
                    "the review event is stale (report changed)",
                ));
            }
            if !card_acceptance.is_empty() {
                let Some(card) = ticket.card.as_mut() else {
                    return Err(crate::Refusal::NotApplicable(
                        "the review card is no longer available",
                    ));
                };
                card.acceptance = card_acceptance;
            }
        }
        Self::finish_accept_locked(&mut state, ticket_id);
        drop(state);
        crate::session::retire(&self.sessions(), &self.session_generations, ticket_id);
        Ok(())
    }
}
