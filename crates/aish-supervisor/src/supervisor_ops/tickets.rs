use super::super::*;

impl Supervisor {
    /// Take in a trigger: decide, and create a ticket when accepted.
    ///
    /// Returns the accepted decision, or `None` when the trigger was ignored.
    /// Accepting the same trigger twice is prevented by the caller's
    /// content-addressed id; this method is otherwise idempotent per id.
    ///
    /// This is [`Self::receive_with_tickets`] with the effect folded away. A
    /// caller that reports the outcome to a person must use that one instead:
    /// `Accept` also covers a request the ticket already carries and a timer
    /// fire skipped behind a waiting ticket, both of which queue nothing.
    pub fn receive(&self, trigger: &Trigger) -> Option<Decision> {
        Some(self.receive_with_tickets(trigger).decision)
    }

    /// Take in a trigger and report what it did to the ticket list.
    ///
    /// The decision alone cannot separate "this started work" from "this was
    /// swallowed": a timer fire skipped behind a ticket waiting on a person,
    /// and the same request re-delivered to the ticket that already carries
    /// it, both answer `Accept` while queueing nothing. A front end that
    /// printed "delegated" for either would be wrong, so the effect and the
    /// touched ticket ids travel with the decision.
    pub fn receive_with_tickets(&self, trigger: &Trigger) -> ReceiveOutcome {
        self.receive_with_tickets_inner(trigger, None, false)
    }

    pub(super) fn receive_with_tickets_inner(
        &self,
        trigger: &Trigger,
        origin: Option<crate::domain::ProactiveOrigin>,
        direct_command_approved: bool,
    ) -> ReceiveOutcome {
        let mut state = self.state.lock();
        let has_open = state
            .tickets
            .iter()
            .any(|ticket| ticket.thread == trigger.thread && !ticket.ended);

        let mut effect = IntakeEffect::Ignored;
        let mut tickets: Vec<String> = Vec::new();
        let decision = decide(trigger, has_open);
        match &decision {
            Decision::Accept(mandate) => {
                // A follow-up on an open ticket is delivered to it instead of
                // creating a second one: the ticket already owns the thread.
                if let Some(index) = state
                    .tickets
                    .iter()
                    .position(|t| t.thread == trigger.thread && !t.ended)
                {
                    // A follow-up can tighten the contract: a timer fire or a
                    // later reviewer message carries its own criteria, and
                    // dropping them when the ticket already had a list made a
                    // timer's criteria vanish. Append unseen criteria and never
                    // remove existing ones, so the original promise can only be
                    // narrowed, not loosened.
                    for criterion in &trigger.acceptance {
                        if !state.tickets[index]
                            .acceptance
                            .iter()
                            .any(|existing| existing == criterion)
                        {
                            state.tickets[index].acceptance.push(criterion.clone());
                        }
                    }
                    // A timer fire is a *machine* re-delivery of the same
                    // instruction, so it must not stack work behind a ticket
                    // that is already waiting on a person. The ticket's own
                    // retry is either still backing off or out of budget; a
                    // queued turn would find nothing to run and report "no
                    // input", which is the loop this skip breaks. The slot is
                    // still consumed (`fire_due_timers` advances `next_due`
                    // regardless), so a skipped fire is not a paused timer.
                    //
                    // Scoped to `TriggerKind::Timer`: a person's message on the
                    // same ticket is exactly what unblocks it, and must always
                    // go through.
                    if trigger.kind == crate::domain::TriggerKind::Timer {
                        if let Some(reason) = timer_skip_reason(&state.tickets[index], trigger.at) {
                            // One skip line per failure streak is enough: a
                            // fast timer waiting on a person must not paint the
                            // same skip into CHAT every period. The pause line
                            // at the fatigue limit still marks the escalation.
                            let already_failing = timer_id_from_trigger(&trigger.id)
                                .and_then(|id| state.timer_health.get(id))
                                .is_some_and(|health| health.failures > 0);
                            if !already_failing {
                                let notice = crate::notice::Notice::board(
                                    format!("n-timer-skip-{}", trigger.id),
                                    crate::notice::timer_skipped_line(
                                        &state.tickets[index].title,
                                        &trigger.text,
                                        reason,
                                    ),
                                    trigger.at,
                                );
                                post_notice_locked(&mut state, notice);
                            }
                            return ReceiveOutcome {
                                decision: decision.clone(),
                                effect: IntakeEffect::SkippedTimer,
                                tickets: vec![state.tickets[index].id.clone()],
                            };
                        }
                    }
                    // Two identities are checked, and they answer different
                    // questions. The trigger id catches a re-delivery of the
                    // very same event; the text catches the same *request*
                    // arriving under a second id — a timer firing the words a
                    // person already typed, a panel composer re-submitting a
                    // line. Both are the same work in the same scope (one
                    // thread), so queueing the text twice would run it twice.
                    //
                    // Deliberately scoped to this thread: another thread is a
                    // different workspace, owner or permission set, and equal
                    // text there is a separate task (a person opening a second
                    // conversation with the same instruction). Merging across
                    // threads would silently swallow that work.
                    let already_seen = state.tickets[index].inputs.iter().any(|input| {
                        input.trigger_id == trigger.id
                            || (!input.read && same_request(&input.text, &trigger.text))
                    });
                    if !already_seen {
                        let id = state.tickets[index].id.clone();
                        state.tickets[index].inputs.push(TicketInput {
                            trigger_id: trigger.id.clone(),
                            text: trigger.text.clone(),
                            read: false,
                        });
                        deliver_once(&mut state, &id);
                        effect = IntakeEffect::Followup;
                        tickets.push(id);
                    } else {
                        // The ticket already carries this request. Nothing was
                        // queued, so a caller must not report it as delivered:
                        // `Duplicate` is the whole difference between "your
                        // message joined the running work" and "your message
                        // was dropped because it was already there".
                        effect = IntakeEffect::Duplicate;
                        tickets.push(state.tickets[index].id.clone());
                    }
                } else {
                    let mandate = mandate.clone();
                    let ticket = Ticket {
                        id: Self::unique_ticket_id(&state.tickets, ticket_id(trigger)),
                        title: title_of(trigger),
                        mandate,
                        thread: trigger.thread.clone(),
                        ended: false,
                        prereqs: Vec::new(),
                        priority: 0,
                        // The requester's own criteria are what the judge and
                        // the review card check the work against, so they
                        // travel with the ask that created the ticket.
                        acceptance: trigger.acceptance.clone(),
                        last_progress_at: crate::watchdog::now_secs(),
                        started_at: crate::watchdog::now_secs(),
                        attempts: 0,
                        retry_at: 0,
                        attention: None,
                        assignments: Vec::new(),
                        // The ask that created the ticket is its first input:
                        // the worker needs the request itself, not just a
                        // title, and `take_inputs` is the only way it gets it.
                        inputs: vec![TicketInput {
                            trigger_id: trigger.id.clone(),
                            text: trigger.text.clone(),
                            read: false,
                        }],
                        card: None,
                        conversing: false,
                        origin,
                        direct_command_approved,
                    };
                    let id = ticket.id.clone();
                    state.tickets.push(ticket);
                    launch_once(&mut state, &id);
                    // A trigger id is content-addressed from the request, so a
                    // ticket deleted earlier can be minted again under the same
                    // id. The delete retired it to fence out the old writers;
                    // this ticket owns it now.
                    crate::session::revive(&self.session_generations, &id);
                    effect = IntakeEffect::Created;
                    tickets.push(id);
                }
            }
            Decision::Stop(_) => {
                if let Some(index) = state
                    .tickets
                    .iter()
                    .position(|t| t.thread == trigger.thread && !t.ended)
                {
                    let ticket = &mut state.tickets[index];
                    ticket.ended = true;
                    let id = ticket.id.clone();
                    state.queue.enqueue(Effect::Cancel { ticket_id: id });
                    effect = IntakeEffect::Stopped;
                    tickets.push(state.tickets[index].id.clone());
                }
            }
            Decision::Ignore(_) => {}
        }
        ReceiveOutcome {
            decision,
            effect,
            tickets,
        }
    }

    /// Whether the ticket's newest unread input came from a person.
    ///
    /// The runtime uses this to grant the reserved slot: a reply someone just
    /// typed must not queue behind machine work, while a re-delivery of the
    /// same task is ordinary work and takes a normal slot. The supervisor's own
    /// re-dispatch is machine work for the same reason: its trigger id starts
    /// with `retry-` too, so the prefix alone would let a failing ticket hold
    /// the place that exists for the person.
    pub fn has_person_input(&self, ticket_id: &str) -> bool {
        self.state
            .lock()
            .tickets
            .iter()
            .find(|ticket| ticket.id == ticket_id)
            .is_some_and(|ticket| {
                ticket.inputs.iter().any(|input| {
                    !input.read
                        && !input.trigger_id.starts_with(AUTO_RETRY_PREFIX)
                        && (input.trigger_id.starts_with("answer-")
                            || input.trigger_id.starts_with("retry-")
                            || input.trigger_id.starts_with(SAY_PREFIX))
                })
            })
    }

    /// Take the person's messages that arrived while this turn was running.
    ///
    /// A running worker polls this at each model step and sends what it gets as
    /// the current turn's tail, so a correction reaches the model where it can
    /// still act on it instead of waiting for a turn that may run for minutes.
    /// Only `say-` inputs move: an `answer-`, `retry-` or `relay-` is a *new
    /// turn's* brief, and folding it into a running turn would make the next
    /// dispatch find nothing to run.
    ///
    /// Taking marks the input read, which is what keeps the message from being
    /// repeated as the next turn's prompt. A turn that ends before its next step
    /// never calls this, so the message stays unread and becomes that next
    /// turn's input — the correction is delivered once, not lost and not
    /// duplicated.
    pub fn take_mid_turn_says(&self, ticket_id: &str) -> Vec<(String, String)> {
        let mut state = self.state.lock();
        let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == ticket_id) else {
            return Vec::new();
        };
        if ticket.ended {
            return Vec::new();
        }
        let mut says = Vec::new();
        for input in &mut ticket.inputs {
            if !input.read && input.trigger_id.starts_with(SAY_PREFIX) {
                input.read = true;
                says.push((input.trigger_id.clone(), input.text.clone()));
            }
        }
        says
    }

    /// Make a running turn's messages unread again, in place.
    ///
    /// A steering write marks the input read before the child has necessarily
    /// drained it. When the turn ends without that delivery, the input goes back
    /// where the person typed it instead of being appended as a new message:
    /// order is what makes "actually use production" supersede "use staging".
    /// An id that no longer exists (the ticket ended) is ignored.
    pub fn restore_mid_turn_says(&self, ticket_id: &str, input_ids: &[String]) {
        if input_ids.is_empty() {
            return;
        }
        let mut state = self.state.lock();
        let restored = {
            let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == ticket_id) else {
                return;
            };
            if ticket.ended {
                return;
            }
            let mut restored = false;
            for input in &mut ticket.inputs {
                if input_ids.iter().any(|id| id == &input.trigger_id) {
                    input.read = false;
                    restored = true;
                }
            }
            restored
        };
        if restored {
            // The turn that consumed the input has ended, so the effect that
            // would dispatch the unread message is gone with it. Queue one, or
            // the correction sits unread until something else wakes the ticket.
            deliver_once(&mut state, ticket_id);
        }
    }

    /// Whether a worker turn for this ticket would have anything to run.
    ///
    /// Unread inputs are the whole prompt a turn gets — taking them marks them
    /// read — so an effect that reaches dispatch after its input was already
    /// consumed has nothing to say. The dispatch layer asks this *before* it
    /// takes a slot or pushes an assignment: a turn with an empty prompt can
    /// only report "no input", which spends an assignment row and a review
    /// round on work nobody asked for again.
    ///
    /// The rework brief is not counted: it is composed from the ticket's card
    /// when the prompt is assembled, and a ticket with no unread input has no
    /// turn for it to attach to.
    pub fn has_unread_input(&self, ticket_id: &str) -> bool {
        self.state
            .lock()
            .tickets
            .iter()
            .find(|ticket| ticket.id == ticket_id)
            .is_some_and(|ticket| ticket.inputs.iter().any(|input| !input.read))
    }

    /// Whether an open ticket on `thread` already carries `trigger_id`.
    ///
    /// This is the duplicate test a caller should use before delegating. The
    /// old daemon check refused any second delegation on a thread, even after
    /// the first ticket had ended, so a second `/delegate` in the same session
    /// could never be accepted. A request is a duplicate only while the ticket
    /// that carries it is still open.
    pub fn open_ticket_carries(&self, thread: &ThreadKey, trigger_id: &str) -> bool {
        self.open_ticket_carrying(thread, trigger_id).is_some()
    }

    /// The id of the open ticket on `thread` that already carries `trigger_id`.
    ///
    /// Same test as [`Self::open_ticket_carries`], but a caller that refuses a
    /// duplicate has to name the ticket that already holds the request: a bare
    /// "duplicate" leaves the person hunting the board for what their request
    /// collided with, and the wire has to carry the id anyway so a front end
    /// can report "already running as tk-…".
    pub fn open_ticket_carrying(&self, thread: &ThreadKey, trigger_id: &str) -> Option<String> {
        self.state
            .lock()
            .tickets
            .iter()
            .find(|ticket| {
                &ticket.thread == thread
                    && !ticket.ended
                    && ticket
                        .inputs
                        .iter()
                        .any(|input| input.trigger_id == trigger_id)
            })
            .map(|ticket| ticket.id.clone())
    }

    /// Give a ticket id that no ticket holds yet.
    ///
    /// A content-addressed id is shared by every request with the same text, so
    /// the same request after its first ticket ended would collide with the row
    /// that is still in the store. Suffixing keeps both: the first is history,
    /// the second is the run the person actually asked for.
    fn unique_ticket_id(tickets: &[Ticket], base: String) -> String {
        if !tickets.iter().any(|ticket| ticket.id == base) {
            return base;
        }
        for suffix in 2.. {
            let candidate = format!("{base}-{suffix}");
            if !tickets.iter().any(|ticket| ticket.id == candidate) {
                return candidate;
            }
        }
        unreachable!("a free id always exists")
    }

    /// Take in a person's message addressed at an existing ticket.
    ///
    /// This is the panel's "talk to this worker" path: the message reaches the
    /// ticket that already owns the thread instead of starting new work, which
    /// is what keeps a conversation in one place.
    pub fn say(&self, ticket_id: &str, text: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        let index = state
            .tickets
            .iter()
            .position(|t| t.id == ticket_id)
            .ok_or_else(|| Refusal::UnknownTicket(ticket_id.to_string()))?;
        if state.tickets[index].ended {
            return Err(Refusal::AlreadyEnded(ticket_id.to_string()));
        }
        let trigger_id = format!(
            "{SAY_PREFIX}{ticket_id}-{}",
            state.tickets[index].inputs.len() + 1
        );
        state.tickets[index].inputs.push(TicketInput {
            trigger_id,
            text: text.to_string(),
            read: false,
        });
        // A person's message releases a blocked or failed ticket, as it does
        // in the execution document: they are the one who can unblock it.
        state.tickets[index].attention = None;
        // Typed words are due now; a backoff scoped to automatic retries must
        // not delay the turn they just asked for.
        state.tickets[index].retry_at = 0;
        let id = ticket_id.to_string();
        deliver_once(&mut state, &id);
        Ok(())
    }

    /// Mark whether a ticket's worker answered and is still listening.
    ///
    /// The flag is what `ticket_stage` reads to say `Conversing`, and what keeps
    /// the runtime slot — and the worker process with it — alive past the
    /// delivery that reported the answer. Clearing it is how a conversation
    /// ends: the worker is stopped, the idle timeout closes it, or a person
    /// accepts the answer as the result.
    ///
    /// An unknown or ended ticket is ignored rather than refused: the caller is
    /// the runtime settling a delivery, and a ticket that vanished under it must
    /// not turn into an error on a path that has nothing left to do.
    pub fn set_conversing(&self, ticket_id: &str, conversing: bool) {
        let mut state = self.state.lock();
        if let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == ticket_id) {
            if !ticket.ended {
                ticket.conversing = conversing;
            }
        }
    }

    /// Hand a ticket's work to a fresh session.
    ///
    /// Called when a turn ends with its context near the window limit: the
    /// worker left a handoff, and the work continues in a new session instead
    /// of dying with the old one (one ticket, one turn). The handoff
    /// becomes the next turn's input, prefixed so the successor knows what it
    /// is reading and that finished work must not be repeated.
    ///
    /// A ticket that already spent its relay budget is refused: at that point
    /// the task does not fit one window and a person has to decide, rather than
    /// the supervisor looping through windows forever. The session row is the
    /// budget's home because the executor writes it and the supervisor reads
    /// it — one place, no second counter to drift.
    pub fn relay(&self, ticket_id: &str, handoff: &str) -> Result<(), Refusal> {
        // The session row is read before the state lock: it is a different
        // mutex, and taking it under the state lock would order the two locks
        // one way here and the other way in the executor's writers.
        let sessions = self.sessions();
        let used = sessions
            .lock()
            .get(ticket_id)
            .map(|row| row.relays)
            .unwrap_or(0);
        if used >= crate::card::MAX_RELAYS_PER_TICKET {
            return Err(Refusal::NotApplicable(
                "relay budget spent; this task needs a person",
            ));
        }
        let mut state = self.state.lock();
        let index = state
            .tickets
            .iter()
            .position(|t| t.id == ticket_id)
            .ok_or_else(|| Refusal::UnknownTicket(ticket_id.to_string()))?;
        if state.tickets[index].ended {
            return Err(Refusal::AlreadyEnded(ticket_id.to_string()));
        }
        let seq = state.tickets[index].inputs.len() + 1;
        state.tickets[index].inputs.push(TicketInput {
            trigger_id: format!("relay-{ticket_id}-{seq}"),
            text: crate::card::relay_input(handoff),
            read: false,
        });
        let id = ticket_id.to_string();
        deliver_once(&mut state, &id);
        // Count the handoff now that the next turn is really queued: a relay
        // that was refused must not spend the budget, and one that was queued
        // must, or a task could loop through windows forever. A ticket retired
        // between the queue write and here keeps no row — `record_handoff`
        // checks the generation rather than trusting the earlier read.
        crate::session::record_handoff(&sessions, &self.session_generations, ticket_id, handoff);
        Ok(())
    }

    /// Record that a worker took the slot and started.
    ///
    /// Returns `false` when no slot was free; the caller then leaves the
    /// launch queued (`Outcome::Later`) rather than treating it as a failure.
    /// It also returns `false` while a prerequisite has not delivered, and —
    /// for a dependency that can never deliver (a cycle, or an upstream that
    /// failed) — permanently, which is what keeps such a ticket from being
    /// re-deferred on every pass.
    pub fn assignment_started(&self, ticket_id: &str, by_person: bool) -> bool {
        let mut state = self.state.lock();
        let limit = MAX_WORKERS + usize::from(by_person);
        if state.running.len() >= limit {
            return false;
        }
        let Some(index) = state.tickets.iter().position(|t| t.id == ticket_id) else {
            return false;
        };
        // A ticket with unfinished prerequisites stays queued: returning false
        // defers the effect without consuming a slot or counting a failure.
        // A ticket whose dependency can never deliver is refused the same way,
        // but its launch effect is dropped by `next_effect` instead of being
        // retried, so the board does not show a queued job that never runs.
        let ticket = &state.tickets[index];
        if dependency_held(ticket, &state.tickets) || prereq_wait(ticket, &state.tickets) {
            return false;
        }
        // A backoff is not a failure and not a hold: the turn exists and is
        // ready, it is simply not due yet. Deferring it with `Later` keeps the
        // effect queued without spending an attempt, so the next pass that
        // comes after `retry_at` dispatches it.
        if ticket.retry_at > crate::watchdog::now_secs() {
            return false;
        }
        let ticket = &mut state.tickets[index];
        // A dispatch is the first sign of life for a turn: the watchdog counts
        // the quiet from here until the worker says something.
        ticket.last_progress_at = crate::watchdog::now_secs();
        ticket.retry_at = 0;
        ticket.assignments.push(Assignment {
            id: format!("{ticket_id}-{}", ticket.assignments.len() + 1),
            state: AssignmentState::Running,
            report: None,
            worker: String::new(),
        });
        state.running.push(ticket_id.to_string());
        true
    }

    /// Record a worker's structured report.
    ///
    /// `question` is the only way a ticket reaches "awaiting answer"; the
    /// summary is never parsed for intent.
    pub fn report(&self, ticket_id: &str, report: Report) -> Result<(), Refusal> {
        self.report_by(ticket_id, report, "")
    }

    /// Record a report together with the worker that produced it.
    ///
    /// The worker's name travels with the report because the executor is the
    /// only thing that knows it, and the panel shows it on the ticket's card:
    /// "why is this result wrong" is answered by who ran it. An empty name
    /// leaves whatever the assignment already recorded.
    pub fn report_by(&self, ticket_id: &str, report: Report, worker: &str) -> Result<(), Refusal> {
        self.report_delivery(ticket_id, report, worker, None)
    }

    /// Record a report and its full bounded result body.
    pub fn report_delivery(
        &self,
        ticket_id: &str,
        report: Report,
        worker: &str,
        result_body: Option<String>,
    ) -> Result<(), Refusal> {
        self.report_delivery_from(ticket_id, report, worker, result_body, false)
    }

    /// Record a delivery that also says whether this turn ran a literal
    /// direct command. Only such a ready turn may auto-complete its ticket.
    pub fn report_delivery_from(
        &self,
        ticket_id: &str,
        report: Report,
        worker: &str,
        result_body: Option<String>,
        ran_direct_command: bool,
    ) -> Result<(), Refusal> {
        // The card is built from the live session row's tool calls (the paths a
        // worker actually touched), so it is taken *before* the state lock:
        // nesting the two locks here would let a delete (state → sessions)
        // race this (sessions → state) into a deadlock.
        // `sessions` is `Mutex<SessionTable>` where the table is itself an
        // `Arc<Mutex<…>>`: the accessor hands out the inner handle so this
        // takes one lock, not two.
        let sessions = self.sessions();
        let row = crate::session::row(&sessions, ticket_id);
        // The line CHAT gets when the turn could not go on, filled in under the
        // state lock and posted after it: `post_notice` takes the same lock.
        let mut failure: Option<(String, ReportState, String)> = None;
        let mut direct_notice: Option<String> = None;
        let mut direct_finished = false;
        let proactive_for_timer = self.proactive_policy();
        let mut state = self.state.lock();
        let ends_turn = {
            let ticket = state
                .tickets
                .iter_mut()
                .find(|t| t.id == ticket_id)
                .ok_or_else(|| Refusal::UnknownTicket(ticket_id.to_string()))?;
            if ticket.ended {
                return Err(Refusal::AlreadyEnded(ticket_id.to_string()));
            }
            let question = report.question.clone();
            let report_state = report.state;
            // A report ends the turn whenever the worker stopped working:
            // `Waiting`, `Ready` and `Dropped` hand the ticket back, and
            // `Blocked` / `Failed` are the worker saying it cannot go on. The
            // slot accounting follows the same fact — a worker that already
            // stopped must not stay counted against `MAX_WORKERS`, or each
            // failure permanently burns one place on the board and
            // `resume_session` refuses a session nobody is running.
            let ends_turn = matches!(
                report.state,
                ReportState::Waiting
                    | ReportState::Ready
                    | ReportState::Dropped
                    | ReportState::Blocked
                    | ReportState::Failed
            );
            if let Some(assignment) = ticket.assignments.last_mut() {
                assignment.report = Some(report);
                if !worker.is_empty() {
                    assignment.worker = worker.to_string();
                }
                if ends_turn {
                    assignment.state = AssignmentState::Ended;
                }
            } else {
                ticket.assignments.push(Assignment {
                    id: format!("{ticket_id}-1"),
                    state: if ends_turn {
                        AssignmentState::Ended
                    } else {
                        AssignmentState::Running
                    },
                    report: Some(report),
                    worker: worker.to_string(),
                });
            }
            // An answered question clears the attention; a new one sets it.
            ticket.attention = question;
            // A report is the loudest sign of life there is: it also resets the
            // watchdog's clock, so a turn that reports and keeps running (a
            // `Progress` line) is never mistaken for a stall.
            ticket.last_progress_at = crate::watchdog::now_secs();
            // A turn that ended leaves a bounded card behind, and the card is
            // the durable record a later resume reads (`crate::hub`). A failure
            // card carries the agent's own reason, which is what a person
            // resuming the session needs. `Progress` is not a result:
            // overwriting the card on every progress line would replace a real
            // result with a status word.
            if ends_turn {
                if let Some(report) = ticket.latest_report() {
                    let body = result_body.as_deref().unwrap_or(&report.summary);
                    let card =
                        crate::card::card_for_turn(row.as_ref(), body, report.question.as_deref())
                            .with_acceptance(&ticket.acceptance);
                    // The board row says `✗ failed`; the reason is what a
                    // person needs, and the card that carries it is behind
                    // the hub overlay. So a turn that could not go on also
                    // speaks in CHAT — here, where the report is recorded,
                    // because every transport (daemon, in-process, executor
                    // error) ends up in this one function. Read before the
                    // card write: the report borrows the ticket.
                    if matches!(report.state, ReportState::Failed | ReportState::Blocked) {
                        failure =
                            Some((ticket.title.clone(), report.state, report.summary.clone()));
                    }
                    if !card.is_empty() {
                        let headline = crate::card::ResultCard::chat_headline(&card.body, 180);
                        ticket.card = Some(card);
                        if ran_direct_command
                            && report_state == ReportState::Ready
                            && ticket.acceptance.is_empty()
                            && !ticket.inputs.iter().any(|input| !input.read)
                        {
                            // A literal command has an objective exit status and
                            // output: reviewing it with another LLM would spend
                            // tokens to re-read what the shell already proved.
                            ticket.ended = true;
                            ticket.attention = None;
                            direct_finished = true;
                            direct_notice =
                                Some(format!("✓ {} · {}", ticket.title.trim(), headline));
                        }
                    }
                }
            }
            ends_turn
        };
        // A turn that ended releases its worker slot for the next ticket.
        if ends_turn {
            state.running.retain(|id| id != ticket_id);
        }
        if direct_finished {
            // Update timer health before this ended ticket can be pruned; the
            // worker-side call runs after the lock is released and may find the
            // ticket already gone.
            Self::record_timer_outcome_locked(&proactive_for_timer, &mut state, ticket_id);
        }

        // A failure with budget left is re-dispatched here rather than handed
        // to the person: the supervisor exists to keep work moving, and making
        // someone press retry for a transient model failure is the opposite of
        // that. The failure reason travels into the next prompt so the retry
        // is informed rather than a blind replay.
        self.retry_failed_within_budget(&mut state, ticket_id);

        Self::launch_ready_dependents(&mut state);
        // Posted after the lock: `note_ticket` takes it again, and the line is
        // the board's account of a turn that could not go on. It is skipped
        // when the supervisor already re-dispatched the failure (a reviewed
        // failure with budget left), because then the ticket reads as queued
        // work and `✗ … 失败` would contradict the row beside it.
        let asks_person = failure.is_some()
            && state.tickets.iter().any(|ticket| {
                ticket.id == ticket_id
                    && matches!(
                        crate::stage::ticket_stage_in(ticket, &state.tickets),
                        Stage::Person(PersonAction::Failed | PersonAction::Blocked)
                    )
            });
        drop(state);
        if let Some(line) = direct_notice {
            crate::session::retire(&self.sessions(), &self.session_generations, ticket_id);
            self.note_ticket(ticket_id, line);
        }
        if let Some((title, report_state, reason)) = failure.filter(|_| asks_person) {
            let line = crate::notice::failure_line(&title, report_state, &reason);
            self.note_ticket(ticket_id, line);
        }
        Ok(())
    }

    /// Re-dispatch a failed ticket while it still has retry budget.
    ///
    /// Separate from [`Supervisor::report_by`] so the borrow of the ticket does
    /// not have to outlive the decision: the check reads the whole ticket set
    /// (prerequisites) and the action mutates one ticket.
    fn retry_failed_within_budget(&self, state: &mut State, ticket_id: &str) {
        let policy = self.retry_policy();
        let Some(ticket) = state.tickets.iter().find(|t| t.id == ticket_id) else {
            return;
        };
        if ticket.ended {
            return;
        }
        if ticket.attempts >= policy.max_attempts() {
            // Out of budget: the reviewed failure now waits for a person.
            // The auto-retry inputs must not read as "someone has spoken
            // since", or the failed ticket would look answered and the
            // person would never be asked.
            if let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == ticket_id) {
                for input in &mut ticket.inputs {
                    if input.trigger_id.starts_with(AUTO_RETRY_PREFIX) {
                        input.read = true;
                    }
                }
            }
            return;
        }
        // Only a *review* failure is retried automatically. A worker that
        // crashed, refused, or reported blocked has told the person something
        // they may need to act on, and silently replaying it would hide that;
        // the auto-retry exists for work that ran and fell short of the
        // acceptance criteria, not for work that never ran.
        let review_failed = ticket
            .latest_report()
            .is_some_and(|report| report.state == ReportState::Failed && report.reviewed);
        if !review_failed {
            return;
        }
        // A ticket whose own prerequisites are unfinished is not retried here;
        // it is held by the dependency gate and reports `Blocked` instead.
        let prereqs_open = ticket.prereqs.iter().any(|prereq| {
            state
                .tickets
                .iter()
                .any(|other| &other.id == prereq && !other.ended)
        });
        if prereqs_open {
            return;
        }
        let reason = ticket
            .latest_report()
            .map(|report| report.summary.clone())
            .unwrap_or_default();
        let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == ticket_id) else {
            return;
        };
        ticket.attempts = ticket.attempts.saturating_add(1);
        ticket.attention = None;
        // Space the retry out. The budget caps the number of retries; without
        // a delay the retries themselves run back to back, so a provider that
        // is down burns the whole budget in a second and hands the person a
        // "failed after 3 attempts" that never waited for the outage to pass.
        ticket.retry_at = crate::watchdog::now_secs() + policy.delay_for(ticket.attempts).as_secs();
        let seq = ticket.inputs.len() + 1;
        ticket.inputs.push(TicketInput {
            trigger_id: format!("{AUTO_RETRY_PREFIX}{ticket_id}-{seq}"),
            text: format!("The previous attempt failed: {reason}\n\nFix that and finish the task."),
            read: false,
        });
        state.running.retain(|running| running != ticket_id);
        let id = ticket_id.to_string();
        deliver_once(state, &id);
    }

    /// Queue a launch for every ticket whose prerequisites have just delivered.
    ///
    /// A plan only launches its roots; the rest are held by their edges. This
    /// is the other half of that gate: when upstream work succeeds, whatever
    /// was waiting on it becomes runnable, and without this the pipeline would
    /// stop at the first dependency because no effect ever existed for the
    /// downstream tickets.
    ///
    /// Only a ticket that has never been dispatched is launched here: one that
    /// already ran is resumed by its own reports and inputs, not by a fresh
    /// worker into the same directory.
    pub(crate) fn launch_ready_dependents(state: &mut State) {
        // A ticket that already has an effect queued needs nothing: a second
        // launch beside a pending deliver would start two workers on one
        // ticket's input.
        let queued: Vec<String> = state
            .queue
            .iter()
            .filter_map(|queued| match &queued.effect {
                Effect::Launch { ticket_id } | Effect::Deliver { ticket_id } => {
                    Some(ticket_id.clone())
                }
                Effect::Cancel { .. } => None,
            })
            .collect();
        let ready: Vec<String> = state
            .tickets
            .iter()
            .filter(|ticket| {
                // Never reported: either never dispatched, or dispatched into
                // a turn that produced nothing. A ticket with a report is
                // resumed by a deliver, not by a fresh launch.
                //
                // A launch exists to run unread input, so a ticket that has
                // none has nothing to launch: queueing one anyway would be
                // dropped at dispatch (see `Runtime::dispatch`), and every
                // later report would enqueue it again for nothing.
                !ticket.ended
                    && ticket.latest_report().is_none()
                    && ticket.inputs.iter().any(|input| !input.read)
                    && !queued.contains(&ticket.id)
                    && !state.running.contains(&ticket.id)
                    && !dependency_held(ticket, &state.tickets)
                    && prereqs_satisfied(ticket, &state.tickets)
            })
            .map(|ticket| ticket.id.clone())
            .collect();
        for ticket_id in ready {
            launch_once(state, &ticket_id);
        }
    }

    /// Answer an open question and hand the ticket back to a worker.
    pub fn answer(&self, ticket_id: &str, answer: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        let ticket = state
            .tickets
            .iter_mut()
            .find(|t| t.id == ticket_id)
            .ok_or_else(|| Refusal::UnknownTicket(ticket_id.to_string()))?;
        if ticket.ended {
            return Err(Refusal::AlreadyEnded(ticket_id.to_string()));
        }
        if ticket.attention.take().is_none() {
            return Err(Refusal::NotApplicable("no open question"));
        }
        ticket.inputs.push(TicketInput {
            trigger_id: format!("answer-{}", ticket.inputs.len() + 1),
            text: answer.to_string(),
            read: false,
        });
        // A person's answer is due now; an automatic backoff must not make the
        // turn they just unblocked sit in the queue.
        ticket.retry_at = 0;
        ticket.assignments.push(Assignment {
            id: format!("{ticket_id}-{}", ticket.assignments.len() + 1),
            state: AssignmentState::Pending,
            report: None,
            worker: String::new(),
        });
        let id = ticket.id.clone();
        deliver_once(&mut state, &id);
        Ok(())
    }

    /// Accept the work: end the ticket as reviewed.
    ///
    /// A ticket whose worker reported `ready` is not finished until a person
    /// says so, which is what makes `Person(Review)` mean something. Accepting
    /// also releases the tickets that were waiting on this one, so a plan whose
    /// first steps are done does not stall on a human acknowledgement that
    /// never turns into an event.
    pub fn accept(&self, ticket_id: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        Self::require_review_stage_locked(&state, ticket_id)?;
        Self::finish_accept_locked(&mut state, ticket_id);
        drop(state);
        // The session row belongs to a turn, and the ticket has no turns left.
        // Dropping it here is what keeps the SESSIONS column from showing a
        // finished ticket forever; the table is a different lock, so it is
        // taken after the state lock is released.
        crate::session::retire(&self.sessions(), &self.session_generations, ticket_id);
        Ok(())
    }

    /// Retry a ticket that is stuck on a person.
    ///
    /// A ticket held by a failed dependency is refused: retrying it would run
    /// work whose input never arrived. The retry belongs to the dependency
    /// that failed; once that one succeeds this ticket is launchable again.
    pub fn retry(&self, ticket_id: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        let index = state
            .tickets
            .iter()
            .position(|t| t.id == ticket_id)
            .ok_or_else(|| Refusal::UnknownTicket(ticket_id.to_string()))?;
        if !can_retry_in(&state.tickets[index], &state.tickets) {
            return Err(Refusal::NotApplicable("retry does not apply here"));
        }
        let ticket = &mut state.tickets[index];
        ticket.inputs.push(TicketInput {
            trigger_id: format!("retry-{}", ticket.inputs.len() + 1),
            text: "retry".to_string(),
            read: false,
        });
        ticket.attention = None;
        // A person pressing retry outranks an automatic backoff: the delay
        // exists to spare a provider that is down, not to make the person wait
        // for it.
        ticket.retry_at = 0;
        ticket.assignments.push(Assignment {
            id: format!("{ticket_id}-{}", ticket.assignments.len() + 1),
            state: AssignmentState::Pending,
            report: None,
            worker: String::new(),
        });
        let id = ticket.id.clone();
        deliver_once(&mut state, &id);
        Ok(())
    }

    /// Stop a ticket for good. Only a person may do this.
    pub fn stop(&self, ticket_id: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        let ticket = state
            .tickets
            .iter_mut()
            .find(|t| t.id == ticket_id)
            .ok_or_else(|| Refusal::UnknownTicket(ticket_id.to_string()))?;
        if ticket.ended {
            return Err(Refusal::AlreadyEnded(ticket_id.to_string()));
        }
        ticket.ended = true;
        ticket.attention = None;
        let id = ticket.id.clone();
        state.running.retain(|running| running != &id);
        state.queue.enqueue(Effect::Cancel {
            ticket_id: id.clone(),
        });
        // Signal the turn directly, for the same reason `stop_session` does: a
        // pass that is inside another ticket's turn never reaches the queued
        // effect, and a worker parked on an approval waits on the condvar, not
        // on the queue. Cloned out and cancelled after the lock is released:
        // `CancelToken::cancel` runs the turn's listeners, and a listener that
        // reached back into the supervisor would deadlock under this lock.
        let token = state.cancels.get(&id).cloned();
        drop(state);
        self.decide_cv.notify_all();
        if let Some(token) = token {
            token.cancel();
        }
        crate::session::retire(&self.sessions(), &self.session_generations, ticket_id);
        Ok(())
    }

    /// Declare ticket dependencies: `ticket` waits on `prereqs` before its
    /// worker may start. Idempotent — re-declaring replaces the list.
    ///
    /// This is the DAG half of the supervisor: a plan (a person's own order,
    /// or a planner's) turns one request into several tickets with edges, and
    /// the dispatch gate (see `assignment_started`) holds each one queued
    /// until its prerequisites have ended.
    pub fn set_prereqs(&self, ticket: &str, prereqs: Vec<String>) {
        let mut state = self.state.lock();
        if let Some(entry) = state.tickets.iter_mut().find(|t| t.id == ticket) {
            entry.prereqs = prereqs;
        }
        // Editing the edges can make a ticket runnable that was held before
        // (a person breaking a cycle, a plan corrected after the fact). A held
        // launch is dropped rather than retried, so without this the ticket
        // would never be dispatched again.
        Self::launch_ready_dependents(&mut state);
    }

    /// Rank a ticket for dispatch: higher numbers run first.
    ///
    /// Priority is a property of the work, not of the queue, so setting it
    /// reorders a launch that is already waiting: the queue is ranked when an
    /// effect is taken, never when it is enqueued.
    pub fn set_priority(&self, ticket: &str, priority: u8) {
        let mut state = self.state.lock();
        if let Some(entry) = state.tickets.iter_mut().find(|t| t.id == ticket) {
            entry.priority = priority;
        }
    }

    /// The prerequisite ids a ticket is still waiting on.
    ///
    /// "Waiting" is narrower than "not ended": a prerequisite that delivered a
    /// `Ready`/`Dropped` report has done its job, and one that failed (or was
    /// stopped) will never do it, so neither is something to wait for. What
    /// remains are prerequisites still in flight.
    pub fn open_prereqs(&self, ticket: &str) -> Vec<String> {
        let state = self.state.lock();
        let Some(entry) = state.tickets.iter().find(|t| t.id == ticket) else {
            return Vec::new();
        };
        crate::stage::pending_prereqs(entry, &state.tickets)
    }

    /// Every ticket id the board currently holds, in creation order.
    ///
    /// A plan may order a new step behind work that is already on the board, so
    /// a caller validating a plan's `depends_on` before [`Self::accept_plan`]
    /// has to know these ids: they are the second namespace a reference may use
    /// (the first being the plan's own step ids).
    pub fn known_ticket_ids(&self) -> Vec<String> {
        let state = self.state.lock();
        state
            .tickets
            .iter()
            .map(|ticket| ticket.id.clone())
            .collect()
    }

    /// Turn a parsed plan into tickets, one per step, with its edges.
    ///
    /// Returns the created ticket ids in step order. A plan is a decomposition
    /// of one request, so every step runs under that request's mandate and the
    /// same thread; only the root steps are launched, the rest are held by the
    /// existing prereq gate and start when their prerequisites end.
    ///
    /// Ids are content-addressed from the thread, step id, prompt and
    /// acceptance criteria, so re-applying a plan adds nothing unless its
    /// contract changes.
    ///
    /// A step that names no agent inherits the goal's delegation clause (the
    /// `"用 omp"` in a goal that says `"用 omp 修一下这个测试"`): the split drops
    /// who the person named, and the dispatcher reads only the ticket text.
    /// A step that names its own agent keeps its wording.
    pub fn accept_plan(&self, thread: &ThreadKey, goal: &str, steps: &[PlanStep]) -> Vec<String> {
        if steps.is_empty() {
            return Vec::new();
        }
        // A planner splits one request into steps and routinely restates the
        // goal as a task while dropping *who* does it: "用 omp 修一下这个测试"
        // becomes "修一下这个测试". Nothing else carries the instruction — the
        // dispatcher picks the worker from the ticket text alone (see
        // `escalate::requested_agent`) — so the goal's clause is prepended to
        // every step that names nobody. This is deterministic text work: no
        // model call, no CHAT entry.
        //
        // Idempotence: the injection happens here, before `plan_ticket_id`
        // hashes the prompt, so the same goal and steps hash to the same ids on
        // a second submission and re-applying a plan still adds nothing.
        //
        // A goal that names nobody skips the copy entirely: the common plan
        // must not pay to clone every step it will not change.
        let delegation = delegation_clause(goal);
        let goal_workdir = crate::workdir::working_directory_from_text(goal);
        let planned: Option<Vec<PlanStep>> = if delegation.is_some() || goal_workdir.is_some() {
            Some(
                steps
                    .iter()
                    .map(|step| {
                        let mut step = step.clone();
                        if let Some((_, clause)) = &delegation {
                            step.prompt = inject_delegation(clause, &step.prompt);
                        }
                        if let Some(dir) = &goal_workdir {
                            if crate::workdir::working_directory_from_text(&step.prompt).is_none() {
                                let dir_text = dir.display().to_string();
                                let quote = ['"', '\'', '`']
                                    .into_iter()
                                    .find(|q| !dir_text.contains(*q))
                                    .unwrap_or('"');
                                step.prompt = format!(
                                    "{}\n\n工作目录：{quote}{dir_text}{quote}",
                                    step.prompt.trim_end()
                                );
                            }
                        }
                        step
                    })
                    .collect(),
            )
        } else {
            None
        };
        let steps: &[PlanStep] = planned.as_deref().unwrap_or(steps);
        let mut state = self.state.lock();
        let mandate = Mandate {
            strength: Strength::Explicit,
            basis: Basis::Direct,
            scope: goal.trim().to_string(),
        };
        // Step id -> ticket id, for the edges. A dependency on a step created
        // earlier in this call resolves to its id; a dependency on a step that
        // already existed resolves to the stored one.
        let mut resolved: std::collections::HashMap<&str, String> =
            std::collections::HashMap::new();
        for step in steps {
            resolved.insert(step.id.as_str(), plan_ticket_id(thread, step));
        }
        let mut created = Vec::new();
        for step in steps {
            let id = plan_ticket_id(thread, step);
            if state.tickets.iter().any(|ticket| ticket.id == id) {
                continue;
            }
            // Same scope, same request: a step whose prompt is already in
            // flight on this plan's thread — a `/delegate` that is still
            // running, an earlier plan that produced the same line — is the
            // same work, so the step points at that ticket instead of starting
            // a second worker on it. Scoped to this thread on purpose: another
            // thread is a different workspace and owner, and equal text there
            // is a separate task the person asked for.
            if let Some(existing) = state.tickets.iter().find(|ticket| {
                !ticket.ended
                    && ticket.thread == *thread
                    && ticket
                        .inputs
                        .first()
                        .is_some_and(|input| same_request(&input.text, &step.prompt))
                    && same_acceptance(&ticket.acceptance, &step.acceptance)
            }) {
                resolved.insert(step.id.as_str(), existing.id.clone());
                // Report the ticket the step resolves to, so a caller that
                // counts "new agenda items" sees the step as applied rather
                // than missing.
                if !created.contains(&existing.id) {
                    created.push(existing.id.clone());
                }
                continue;
            }
            // A dependency may name a step of this plan or a ticket already on
            // the board (the planner is allowed to order new work behind
            // existing Agenda items). `resolved` is checked first so a dep that
            // names an earlier step of this plan keeps its own edge; the
            // fallback is what stops an Agenda edge from being dropped
            // silently, which would run the step before its prerequisite.
            let prereqs: Vec<String> = step
                .depends_on
                .iter()
                .filter_map(|dep| {
                    resolved.get(dep.as_str()).cloned().or_else(|| {
                        state
                            .tickets
                            .iter()
                            .any(|ticket| ticket.id == *dep)
                            .then(|| dep.clone())
                    })
                })
                .collect();
            state.tickets.push(Ticket {
                id: id.clone(),
                title: if step.title.trim().is_empty() {
                    title_from_text(&step.prompt)
                } else {
                    step.title.trim().to_string()
                },
                mandate: mandate.clone(),
                thread: thread.clone(),
                ended: false,
                prereqs,
                priority: step.priority,
                acceptance: step.acceptance.clone(),
                // A plan step has not been dispatched yet, so neither the
                // watchdog's clock nor its retry budget has started.
                last_progress_at: 0,
                started_at: crate::watchdog::now_secs(),
                attempts: 0,
                retry_at: 0,
                attention: None,
                assignments: Vec::new(),
                inputs: vec![TicketInput {
                    trigger_id: id.clone(),
                    text: step.prompt.clone(),
                    read: false,
                }],
                card: None,
                conversing: false,
                origin: None,
                direct_command_approved: false,
            });
            created.push(id);
        }
        // One gate decides what may start, for both fresh and re-applied plans:
        // roots qualify immediately, and so does a step whose prerequisite had
        // already delivered before this plan was accepted (a re-applied plan, a
        // plan naming work that finished earlier). A manual "launch the roots"
        // loop would strand that second case with no effect at all.
        Self::launch_ready_dependents(&mut state);
        // Plan ids are content-addressed too, so a step can name the id of a
        // session that was deleted and is now being minted again. The delete
        // retired that id; the new ticket owns it. Reviving before the state
        // lock is released is what keeps a dispatch from starting the step's
        // turn between the two writes (the reason `resume_session` does the
        // same): that turn would hold a token from the retired generation and
        // could never publish its row.
        for id in &created {
            crate::session::revive(&self.session_generations, id);
        }
        created
    }
}
