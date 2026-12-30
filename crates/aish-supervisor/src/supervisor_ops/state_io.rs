use super::super::*;

impl Supervisor {
    /// Take the next effect to run.
    ///
    /// Launches are ranked so the board works in urgency order: higher
    /// [`Ticket::priority`] first, then the ticket's creation order (its
    /// position in the ticket list), then the effect's own sequence number.
    /// A launch that cannot run yet — its prerequisites are still in flight —
    /// is skipped in favour of one that can, which is what keeps a high
    /// priority from starving a ready ticket behind it.
    ///
    /// A `deliver` or a `cancel` is never ranked above a launch: those belong
    /// to work that already exists and keep their own queue order.
    ///
    /// A launch whose dependency can never deliver (a cycle, or an upstream
    /// that failed or was stopped) is dropped here rather than returned:
    /// returning it would make every pass defer it again, which is the
    /// "queued forever" the board must never show. The ticket itself stays on
    /// the board as `Blocked`, and a successful retry of the upstream enqueues
    /// the launch again (see `report_by`).
    pub fn next_effect(&self) -> Option<QueuedEffect> {
        let mut state = self.state.lock();
        // Copied out of the ticket set so the queue can be borrowed mutably
        // below; the ids are short and this runs once per effect.
        let rankings: std::collections::HashMap<String, (u8, usize)> = state
            .tickets
            .iter()
            .enumerate()
            .map(|(position, ticket)| (ticket.id.clone(), (ticket.priority, position)))
            .collect();
        // Can never run again: the ticket is over, its dependency failed or
        // was stopped, or it sits on a cycle. A ticket the board does not have
        // is treated the same way — `assignment_started` would refuse it
        // forever, so keeping it queued is a permanent leak.
        let dead: std::collections::HashSet<String> = state
            .tickets
            .iter()
            .filter(|ticket| ticket.ended || dependency_held(ticket, &state.tickets))
            .map(|ticket| ticket.id.clone())
            .collect();
        // Purge first, so `pending_effects` never counts an effect that can
        // never run — a board that says "1 queued" forever is exactly the lie
        // this is here to prevent. A `Cancel` always survives: a stop must
        // reach the worker even when the ticket's dependencies are broken.
        //
        // A dropped effect is not silent: the ticket keeps the unread inputs
        // that effect would have run, and they will never run until the ticket
        // is retried. The purge remembers every ticket it dropped work for so
        // the note below can name it: nothing the board
        // shows or does to a person's work is invisible.
        let mut dropped: Vec<String> = Vec::new();
        state.queue.retain(|queued| match &queued.effect {
            // An effect naming a ticket the board does not have cannot become
            // runnable either: `assignment_started` would refuse it forever.
            Effect::Launch { ticket_id } | Effect::Deliver { ticket_id } => {
                let keep =
                    rankings.contains_key(ticket_id.as_str()) && !dead.contains(ticket_id.as_str());
                if !keep && !dropped.iter().any(|id| id == ticket_id) {
                    dropped.push(ticket_id.clone());
                }
                keep
            }
            Effect::Cancel { .. } => true,
        });
        // One line per ticket whose queued work was dropped, and only while it
        // actually holds unread input: an effect dropped for work that already
        // ran has nothing to lose, and a repeated purge of the same unread
        // state must not repeat the line (the id carries the first unread
        // input's sequence, so the same state is the same notice).
        let mut lines: Vec<(String, String, String)> = Vec::new();
        for ticket_id in &dropped {
            let Some(ticket) = state.tickets.iter().find(|ticket| &ticket.id == ticket_id) else {
                continue;
            };
            let Some(first_unread) = ticket.inputs.iter().position(|input| !input.read) else {
                continue;
            };
            let queued = ticket.inputs.iter().filter(|input| !input.read).count();
            let retryable = !ticket.ended;
            let reason = if ticket.ended {
                "工单已结束".to_string()
            } else {
                dependency_detail(ticket, &state.tickets)
                    .unwrap_or_else(|| "依赖永远不会交付".to_string())
            };
            let text = crate::notice::dropped_work_line(&ticket.title, &reason, queued, retryable);
            lines.push((
                format!("n-drop-{ticket_id}-{}", first_unread + 1),
                ticket_id.clone(),
                text,
            ));
        }
        let at = now_secs();
        for (id, ticket_id, text) in lines {
            post_notice_locked(
                &mut state,
                crate::notice::Notice::about(id, ticket_id, text, at),
            );
        }
        // Not yet: a prerequisite is still in flight. Such an effect stays
        // queued (it is legitimate work in progress) but is skipped, so a high
        // priority cannot starve a ticket that is ready, and a message whose
        // turn cannot start yet is not deferred on every pass.
        let waiting: std::collections::HashSet<String> = state
            .tickets
            .iter()
            .filter(|ticket| prereq_wait(ticket, &state.tickets))
            .map(|ticket| ticket.id.clone())
            .collect();
        let take_unranked = |queue: &mut EffectQueue| {
            queue.take_first_where(|queued| match &queued.effect {
                Effect::Launch { .. } => false,
                Effect::Deliver { ticket_id } => !waiting.contains(ticket_id.as_str()),
                Effect::Cancel { .. } => true,
            })
        };

        // A message or a stop that was decided first keeps its place: those
        // effects belong to work that already exists and must not slide behind
        // newly decided work.
        let head_is_launch = state
            .queue
            .iter()
            .next()
            .is_some_and(|queued| matches!(queued.effect, Effect::Launch { .. }));
        if !head_is_launch {
            // Only a *runnable* unranked effect keeps its place; one that has
            // to wait must not stop a launch behind it from being considered.
            if let Some(effect) = take_unranked(&mut state.queue) {
                return Some(effect);
            }
        }

        let rank = |queued: &QueuedEffect| match &queued.effect {
            Effect::Launch { ticket_id } => {
                if waiting.contains(ticket_id.as_str()) {
                    return None;
                }
                // Every queued launch names a live ticket (the purge above
                // removed the rest), so this always finds an entry.
                Some(
                    rankings
                        .get(ticket_id.as_str())
                        .map(|&(priority, position)| {
                            // Earlier-created tickets win within one priority,
                            // which is why creation order is inverted: the
                            // ranking is max-first.
                            (priority, std::cmp::Reverse(position))
                        })
                        .unwrap_or((0, std::cmp::Reverse(usize::MAX))),
                )
            }
            // Only launches are ranked; the rest is served above, in order.
            Effect::Deliver { .. } | Effect::Cancel { .. } => None,
        };
        if let Some(effect) = state.queue.take_best_by(rank) {
            return Some(effect);
        }

        // No launch is runnable now, so serve whatever else can run.
        take_unranked(&mut state.queue)
    }

    /// Settle an effect after an attempt.
    pub fn settle_effect(&self, effect: crate::engine::QueuedEffect, outcome: Outcome) {
        self.state.lock().queue.settle(effect, outcome);
    }

    /// The panel projection.
    pub fn view(&self) -> View {
        self.prune_history(now_secs());
        let state = self.state.lock();
        let tickets = &state.tickets;
        let mut rows: Vec<TicketRow> = tickets
            .iter()
            .map(|ticket| {
                let dependency_note = dependency_detail(ticket, tickets);
                TicketRow {
                    id: ticket.id.clone(),
                    title: ticket.title.clone(),
                    stage: ticket_stage_in(ticket, tickets),
                    retryable: can_retry_in(ticket, tickets),
                    // A ticket held by a dependency has no report of its own;
                    // naming the dependency is the only honest detail there.
                    detail: dependency_note
                        .or_else(|| ticket.latest_report().map(|r| r.summary.clone()))
                        .unwrap_or_default(),
                    question: ticket.attention.clone(),
                    thread: ticket.thread.0.clone(),
                    // The worker that produced the report being shown, not
                    // whichever row happens to be last. A review round appends
                    // its own assignment (`say` → a new turn), so reading `last()`
                    // labelled finished work with the reviewer's name: a ticket
                    // omp completed displayed `aish`, which sends a person
                    // looking for the wrong agent's output.
                    worker: ticket
                        .assignments
                        .iter()
                        .rev()
                        .find(|assignment| assignment.report.is_some())
                        .or_else(|| ticket.assignments.last())
                        .map(|a| a.worker.clone())
                        .unwrap_or_default(),
                    goal: ticket
                        .inputs
                        .first()
                        .map(|input| input.text.clone())
                        .unwrap_or_default(),
                    acceptance: ticket.acceptance.clone(),
                    review_body: ticket
                        .card
                        .as_ref()
                        .map(|card| card.body.clone())
                        .unwrap_or_default(),
                    priority: ticket.priority,
                    started_at: ticket.started_at,
                    blocked_by: crate::stage::blocked_by(ticket, tickets).unwrap_or_default(),
                    dependency_held: crate::stage::dependency_held(ticket, tickets),
                    // its prerequisites; once a worker has run, its own reports
                    // and the person's messages drive it (`stage::prereq_wait`).
                    waiting_on: if crate::stage::prereq_wait(ticket, tickets) {
                        crate::stage::pending_prereqs(ticket, tickets)
                    } else {
                        Vec::new()
                    },
                    workdir: ticket_workdir_in(ticket)
                        .map(|path| path.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                }
            })
            .collect();
        // Needs-a-person first, then open work, then ended: the panel answers
        // "does anything need me" before anything else.
        rows.sort_by_key(|row| match row.stage {
            Stage::Person(_) => 0,
            Stage::Working { .. } | Stage::Interrupted => 1,
            // A live conversation sorts with the work, not with the settled
            // rows: a person is still in it, even though nothing is running.
            Stage::Conversing => 1,
            Stage::Idle => 2,
            Stage::Ended => 3,
        });
        View {
            rows,
            // Counted against the live tickets, not the raw queue: an effect
            // for a ticket that can never run again is not work in flight, and
            // the panel animates on this number.
            pending_effects: state
                .queue
                .iter()
                .filter(|queued| effect_is_runnable(queued, tickets))
                .count(),
        }
    }

    /// Where a ticket's worker should run.
    ///
    /// Each ticket gets its own directory under the work root, so two workers
    /// cannot overwrite each other's files. The directory is created lazily:
    /// a ticket that never runs leaves nothing behind.
    pub fn ticket_dir(
        &self,
        ticket_id: &str,
        work_root: &std::path::Path,
    ) -> std::io::Result<std::path::PathBuf> {
        let dir = work_root.join(sanitize_for_path(ticket_id));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Unread inputs for a ticket, in order.
    ///
    /// The runtime turns these into the worker's prompt. The one exception to
    /// "the supervisor never renders text" is the rework brief: a turn that
    /// answers work that already ran gets the previous report appended, because
    /// only this function knows the ticket's card and acceptance contract, and a
    /// worker that cannot see its own last report can only answer "prove it" by
    /// doing the work again (see [`crate::card::rework_input`]).
    pub fn take_inputs(&self, ticket_id: &str) -> Vec<String> {
        self.take_turn_inputs(ticket_id)
            .map(|(texts, _)| texts)
            .unwrap_or_default()
    }

    /// Atomically choose this turn's execution mode and consume its inputs.
    ///
    /// Selecting the mode and marking inputs read in one lock prevents a
    /// person's `say` landing between the two calls from being consumed by a
    /// cached direct command that ignores it.
    pub fn take_turn_inputs(&self, ticket_id: &str) -> Option<(Vec<String>, Option<String>)> {
        let mut state = self.state.lock();
        let index = state
            .tickets
            .iter()
            .position(|ticket| ticket.id == ticket_id)?;
        let direct_command = direct_command_in(&state.tickets[index]);
        // "First dispatch" cannot be `assignments.is_empty()`: the runtime
        // calls `assignment_started` before it takes the prompt, so the row for
        // this very turn already exists. What makes it the first turn is that no
        // previous turn has reported anything.
        let is_first_dispatch = state.tickets[index]
            .assignments
            .iter()
            .all(|assignment| assignment.report.is_none());
        let mut texts: Vec<String> = state.tickets[index]
            .inputs
            .iter()
            .filter(|input| !input.read)
            .map(|input| input.text.clone())
            .collect();
        // A turn that answers a hand-back starts from nothing but the hand-back:
        // every turn is a fresh conversation, so the previous report and its
        // tool results are not in the worker's context. Repeating them here is
        // what lets a follow-up about missing evidence be answered by amending
        // the report instead of re-running commands that already succeeded.
        // Only a ticket whose last turn handed back a result has something to
        // amend; a retry or a person's follow-up after `failed`/`blocked` is
        // work that fell short, and telling the worker there to "amend the
        // report instead of replaying the work" would contradict it. A retry
        // mixed in keeps the brief off for the same reason.
        //
        // The state is read from the newest assignment that has a report: the
        // runtime pushes this turn's assignment before it takes the prompt, and
        // that one has no report yet.
        let says_something = state.tickets[index]
            .inputs
            .iter()
            .any(|input| !input.read && input.trigger_id.starts_with(SAY_PREFIX));
        let says_retry = state.tickets[index]
            .inputs
            .iter()
            .any(|input| !input.read && input.trigger_id.starts_with("retry-"));
        let report_stands = state.tickets[index]
            .assignments
            .iter()
            .rev()
            .find_map(|assignment| assignment.report.as_ref())
            .is_some_and(|report| {
                matches!(
                    report.state,
                    ReportState::Ready | ReportState::Waiting | ReportState::Dropped
                )
            });
        let rework = !is_first_dispatch && report_stands && says_something && !says_retry;
        if rework {
            let ticket = &state.tickets[index];
            // Appended, not prepended: the instruction stays the prompt's first
            // line, which is what the OUTPUT window and the worker logs quote
            // as what this turn is doing.
            texts.push(crate::card::rework_input(
                ticket.card.as_ref(),
                &ticket.acceptance,
            ));
        }
        let cards_pending = !state.tickets[index].prereqs.is_empty()
            && !self.dependency_cards.lock().contains(ticket_id);
        if is_first_dispatch && cards_pending {
            let cards: Vec<String> = state.tickets[index]
                .prereqs
                .iter()
                .filter_map(|id| {
                    let upstream = state.tickets.iter().find(|ticket| &ticket.id == id)?;
                    let report = upstream.latest_report()?;
                    Some(format!(
                        "[dependency result: {}]\n{}",
                        upstream.title,
                        report.summary.chars().take(2000).collect::<String>()
                    ))
                })
                .collect();
            if !cards.is_empty() {
                self.dependency_cards.lock().insert(ticket_id.to_string());
                texts.insert(0, format!("Completed prerequisite results (use as context; do not repeat their work):\n{}", cards.join("\n\n")));
            }
        }
        let mut consumed_timers: Vec<String> = state.tickets[index]
            .inputs
            .iter()
            .filter(|input| !input.read)
            .filter_map(|input| timer_id_from_trigger(&input.trigger_id))
            .map(str::to_string)
            .collect();
        // A retry turn consumes a `retry-` input; inherit only the
        // attribution of the failed turn being retried, not an older timer
        // hidden behind an intervening person turn.
        if consumed_timers.is_empty()
            && state.tickets[index]
                .inputs
                .iter()
                .any(|input| !input.read && input.trigger_id.starts_with("retry-"))
        {
            consumed_timers = state
                .last_turn_timers
                .get(ticket_id)
                .cloned()
                .unwrap_or_default();
        }
        state
            .turn_timer_inputs
            .insert(ticket_id.to_string(), consumed_timers);
        for input in &mut state.tickets[index].inputs {
            input.read = true;
        }
        Some((texts, direct_command))
    }

    /// The mandate and acceptance criteria a ticket's turn runs under.
    ///
    /// The executor's approval callback needs it to answer "is this action part
    /// of the task": the runtime knows the ticket, the callback only the turn.
    /// `None` for an unknown ticket, which the judge treats as "no opinion"
    /// rather than as a refusal.
    pub fn ticket_mandate(&self, ticket_id: &str) -> Option<(String, Vec<String>)> {
        let state = self.state.lock();
        let ticket = state.tickets.iter().find(|t| t.id == ticket_id)?;
        Some((ticket.mandate.scope.clone(), ticket.acceptance.clone()))
    }

    /// Project directory named by a ticket's history, if any.
    ///
    /// Inputs are marked read rather than removed, so scanning them newest to
    /// oldest keeps a project directory across turns and daemon restarts: a
    /// follow-up prompt that omits the directory still resolves to the
    /// original one, while an explicit later directory overrides it. The
    /// mandate scope is the last fallback for a ticket whose inputs were
    /// trimmed or never carried the line.
    pub fn ticket_workdir(&self, ticket_id: &str) -> Option<std::path::PathBuf> {
        let state = self.state.lock();
        let ticket = state.tickets.iter().find(|t| t.id == ticket_id)?;
        ticket_workdir_in(ticket)
    }

    /// Snapshot the whole state for persistence.
    pub fn export(&self) -> Persisted {
        self.prune_history(now_secs());
        let state = self.state.lock();
        Persisted {
            tickets: state.tickets.clone(),
            effects: state
                .queue
                .iter()
                // An effect naming a ticket the board does not have can never
                // act again: a launch or a deliver would be refused by
                // `assignment_started`, and a cancel signals a worker that does
                // not survive the restart either. Such an effect exists for
                // exactly one reason — a hard delete keeps the cancel queued so
                // the *running* process is stopped before the id is forgotten —
                // and persisting it would leave the deleted id in the store,
                // which is the one thing a delete promises not to do.
                .filter(|queued| {
                    let ticket_id = match &queued.effect {
                        crate::engine::Effect::Launch { ticket_id }
                        | crate::engine::Effect::Deliver { ticket_id }
                        | crate::engine::Effect::Cancel { ticket_id } => ticket_id,
                    };
                    state.tickets.iter().any(|ticket| &ticket.id == ticket_id)
                })
                .map(|queued| {
                    let (kind, ticket_id) = match &queued.effect {
                        crate::engine::Effect::Launch { ticket_id } => ("launch", ticket_id),
                        crate::engine::Effect::Deliver { ticket_id } => ("deliver", ticket_id),
                        crate::engine::Effect::Cancel { ticket_id } => ("cancel", ticket_id),
                    };
                    (kind.to_string(), ticket_id.clone())
                })
                .collect(),
            timers: state.timers.clone(),
            decisions: state.decisions.clone(),
            watch: state.watch.clone(),
            notices: state.notices.clone(),
            explore: state.explore.clone(),
            timer_health: state.timer_health.clone(),
            grants: state.grants.clone(),
            proactive_state: state.proactive.clone(),
            proactive_log: state.proactive_log.clone(),
            timer_runs: state.timer_runs.clone(),
            timer_run_totals: state.timer_run_totals.clone(),
        }
    }

    /// Replace the live session table.
    ///
    /// The table is handed in by the executor, which owns the worker threads
    /// that write it; replacing it (rather than copying) is what lets a caller
    /// built earlier keep writing into the same table the panel reads.
    pub fn set_sessions(&self, table: SessionTable) {
        *self.sessions.lock() = table;
    }

    /// The shared turn-generation map for the session table.
    ///
    /// Handed to an executor so a turn that was already in flight when its
    /// ticket was stopped cannot resurrect the row, and so the rows a *resumed*
    /// session publishes are the new turn's rather than the stopped one's.
    pub fn session_generations(&self) -> crate::session::GenerationSet {
        std::sync::Arc::clone(&self.session_generations)
    }

    /// Publish a turn's stop switch so a later stop can reach it.
    ///
    /// The runtime registers the token when it dispatches a worker and clears
    /// it when the turn returns. Without it, `stop_session` could only queue a
    /// cancel effect, and a worker parked in an approval would never see the
    /// stop until the effect was dispatched — which is exactly the "shows
    /// stopped, still running" defect.
    pub fn register_cancel(&self, ticket: &str, token: crate::runtime::CancelToken) {
        self.state.lock().cancels.insert(ticket.to_string(), token);
    }

    /// Drop a turn's stop switch once it has returned.
    ///
    /// Only the entry the turn itself registered is removed: a watchdog
    /// relaunch can register a new token for the same ticket before the old
    /// turn returns, and the old turn must not erase the new one's switch.
    pub fn release_cancel(&self, ticket: &str, token: &crate::runtime::CancelToken) {
        let mut state = self.state.lock();
        if state
            .cancels
            .get(ticket)
            .is_some_and(|registered| registered.same_as(token))
        {
            state.cancels.remove(ticket);
        }
    }

    /// Open a new turn on `ticket`: the token every writer for it must hold.
    ///
    /// A retired ticket yields a token that cannot write, which is the point:
    /// a caller that skipped the resumable checks still cannot publish a row
    /// for work the person closed.
    pub fn turn_token(&self, ticket: &str) -> crate::session::TurnToken {
        let table = self.sessions();
        crate::session::turn(&self.session_generations, &table, ticket)
    }

    /// The live session table.
    pub fn sessions(&self) -> SessionTable {
        std::sync::Arc::clone(&self.sessions.lock())
    }

    /// The live sessions, as a snapshot in ticket order.
    pub fn session_rows(&self) -> Vec<crate::session::SessionRow> {
        let table = self.sessions();
        crate::session::snapshot(&table)
    }

    /// Rebuild a supervisor from persisted state.
    ///
    /// Queued effects are re-enqueued in their original order, so a launch that
    /// never ran is attempted again rather than forgotten.
    pub fn from_persisted(persisted: Persisted) -> Self {
        let supervisor = Self::new();
        let mut state = supervisor.state.lock();
        state.tickets = persisted.tickets;
        // A store written before the goal-id guard could hold a timer whose
        // trigger id would be read as a direct command; drop it on load.
        state.timers = persisted
            .timers
            .into_iter()
            .filter(|timer| {
                !(timer.kind == crate::store::TimerKind::Goal
                    && (timer.id == "command" || timer.id.starts_with("command-")))
            })
            .collect();
        state.decisions = persisted.decisions;
        state.watch = persisted.watch;
        state.notices = persisted.notices;
        state.explore = persisted.explore;
        state.timer_health = persisted.timer_health;
        state.grants = persisted.grants;
        state.proactive = persisted.proactive_state;
        state.proactive_log = persisted.proactive_log;
        state.timer_runs = persisted.timer_runs;
        state.timer_run_totals = persisted.timer_run_totals;

        // Nothing survived the process that was running these assignments, so
        // a persisted `Running` is wrong twice over: the row claims work is in
        // flight and no slot is held. Mark them interrupted, make their last
        // message unread again (a relaunch reads unread input only), and queue
        // one launch so the ticket resumes instead of sitting there forever.
        let already_queued: Vec<String> = state
            .queue
            .iter()
            .filter_map(|queued| match &queued.effect {
                crate::engine::Effect::Launch { ticket_id } => Some(ticket_id.clone()),
                _ => None,
            })
            .collect();
        let mut relaunch: Vec<String> = Vec::new();
        for ticket in &mut state.tickets {
            let was_running = ticket
                .assignments
                .iter()
                .any(|assignment| assignment.state == AssignmentState::Running);
            // A tick that was interrupted before it ever reported is the same
            // accident as a `Running` row: the process died (or a cancel landed)
            // between dispatch and the report, so nothing was delivered and
            // nobody decided anything. It used to be skipped here, which left
            // the ticket as a tombstone with a read input: no relaunch reads it,
            // no stage claims it is waiting, and `accept` refuses work that is
            // not in the review stage — the exact shape of a ticket a worker
            // finished but the board never ended.
            //
            // A ticket that *did* report before being stopped is deliberately
            // excluded: a person's stop on finished work is a decision, and
            // re-running it behind their back would undo it. A ticket that
            // reported earlier and then crashed on a follow-up is also left
            // alone here — its finished result is now visible through
            // `latest_report`, so the review stage picks it up instead of a
            // worker redoing work that is already on the board.
            let orphaned_interrupt = !was_running
                && ticket.assignments.last().is_some_and(|assignment| {
                    assignment.state == AssignmentState::Interrupted && assignment.report.is_none()
                })
                && ticket.latest_report().is_none();
            if !was_running && !orphaned_interrupt {
                continue;
            }
            for assignment in &mut ticket.assignments {
                if assignment.state == AssignmentState::Running {
                    assignment.state = AssignmentState::Interrupted;
                }
            }
            if ticket.ended || ticket.attention.is_some() {
                continue;
            }
            if let Some(last) = ticket.inputs.last_mut() {
                last.read = false;
            }
            if !already_queued.contains(&ticket.id) {
                relaunch.push(ticket.id.clone());
            }
        }
        for ticket_id in relaunch {
            state
                .queue
                .enqueue(crate::engine::Effect::Launch { ticket_id });
        }

        for (kind, ticket_id) in persisted.effects {
            let effect = match kind.as_str() {
                "deliver" => crate::engine::Effect::Deliver { ticket_id },
                "cancel" => crate::engine::Effect::Cancel { ticket_id },
                _ => crate::engine::Effect::Launch { ticket_id },
            };
            state.queue.enqueue(effect);
        }
        drop(state);
        supervisor
    }

    /// Persist the current state, if a store is configured.
    ///
    /// Snapshot and write happen under a process-wide save lock so concurrent
    /// savers cannot reorder them: with the snapshot taken inside the lock, the
    /// writes land in snapshot order and the store always ends on the newest
    /// state. The state lock is still only held by `export` itself, never
    /// across the store I/O.
    pub fn save(&self, store: &Store) -> Result<(), String> {
        let _save = SAVE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        store.save(&self.export())
    }

    /// Number of live worker slots.
    pub fn running_count(&self) -> usize {
        self.state.lock().running.len()
    }

    /// The person-action a row offers, if it needs one.
    pub fn person_action(&self, ticket_id: &str) -> Option<PersonAction> {
        let state = self.state.lock();
        let ticket = state.tickets.iter().find(|t| t.id == ticket_id)?;
        match ticket_stage_in(ticket, &state.tickets) {
            Stage::Person(action) => Some(action),
            _ => None,
        }
    }
}
