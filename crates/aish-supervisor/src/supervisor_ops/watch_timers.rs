use super::super::*;

impl Supervisor {
    /// Register a periodic task. Re-registering the same id updates the
    /// schedule in place (and resets its clock) instead of duplicating.
    pub fn schedule(&self, timer: TimerSpec) {
        if timer.kind == crate::store::TimerKind::Goal
            && (timer.id == "command" || timer.id.starts_with("command-"))
        {
            // The trigger id encodes the timer kind as a prefix; a goal timer
            // whose id starts with `command` would be executed as a shell
            // command by the runtime. Refuse it at the one choke point every
            // caller goes through.
            tracing::warn!(id = %timer.id, "supervisor: refused goal timer with command-* id");
            return;
        }
        let mut state = self.state.lock();
        let id = timer.id.clone();
        if let Some(existing) = state.timers.iter_mut().find(|t| t.id == id) {
            *existing = timer;
        } else {
            state.timers.push(timer);
        }
        // Registering a schedule again is the person saying "try this": the
        // failure streak (and a pause it caused) starts over with it.
        state.timer_health.remove(&id);
    }

    /// Remove a timer by id. Unknown ids are fine: unscheduling twice is not
    /// an error, it is idempotence.
    ///
    /// Returns whether a timer was actually removed, so a caller can tell a
    /// real removal from a typo. Idempotence is about the *state*, not about
    /// the report: a person who mistyped an id must not be told the job is
    /// gone.
    pub fn unschedule(&self, timer_id: &str) -> bool {
        let mut state = self.state.lock();
        let before = state.timers.len();
        state.timers.retain(|timer| timer.id != timer_id);
        state.timer_health.remove(timer_id);
        state.timers.len() != before
    }

    /// Fold one finished turn into the health of the timer that fired it.
    ///
    /// A `Ready` turn is the timer working, so the streak resets. A `Failed` or
    /// `Blocked` turn counts as one failed fire; at [`TIMER_FATIGUE_LIMIT`] the
    /// timer is paused and one notice says so. Other states (progress,
    /// waiting for a person) are not verdicts about the schedule.
    pub fn record_timer_outcome(&self, ticket_id: &str) {
        let proactive = self.proactive_policy();
        let mut state = self.state.lock();
        Self::record_timer_outcome_locked(&proactive, &mut state, ticket_id);
    }

    /// The lock-held half of [`Self::record_timer_outcome`], also called from
    /// `report_delivery` before a finished direct-command ticket becomes
    /// pruneable.
    pub(super) fn record_timer_outcome_locked(
        proactive: &crate::proactive::ProactivePolicy,
        state: &mut State,
        ticket_id: &str,
    ) {
        // When the runtime took this turn's prompt it recorded the timer
        // inputs consumed; an empty list means a person's turn that never
        // consumed the unread timer input appended mid-turn, so it must not
        // count as that timer's outcome. The fallback covers direct state
        // calls in tests that never ran `take_inputs`.
        let consumed = state.turn_timer_inputs.remove(ticket_id);
        if let Some(ids) = &consumed {
            if ids.is_empty() {
                state.last_turn_timers.remove(ticket_id);
            } else {
                state
                    .last_turn_timers
                    .insert(ticket_id.to_string(), ids.clone());
            }
        }
        let (timer_id, task, timer_exists, failed, ready) = {
            let Some(ticket) = state.tickets.iter().find(|t| t.id == ticket_id) else {
                return;
            };
            let Some(report) = ticket.latest_report() else {
                return;
            };
            let consumed_input = match &consumed {
                Some(ids) => match ids.last() {
                    Some(id) => ticket
                        .inputs
                        .iter()
                        .rev()
                        .find(|input| timer_id_from_trigger(&input.trigger_id) == Some(id.as_str()))
                        .map(|input| (id.clone(), input.text.clone())),
                    None => return,
                },
                None => ticket.inputs.iter().rev().find_map(|input| {
                    timer_id_from_trigger(&input.trigger_id)
                        .map(|id| (id.to_string(), input.text.clone()))
                }),
            };
            let Some((timer_id, input_text)) = consumed_input else {
                return;
            };
            let (timer_exists, task) = match state.timers.iter().find(|timer| timer.id == timer_id)
            {
                Some(timer) => (true, timer.task.clone()),
                // A one-shot is removed when it fires; its ticket input still
                // carries the task, so its outcome can still be judged.
                None => (false, input_text),
            };
            (
                timer_id,
                task,
                timer_exists,
                matches!(report.state, ReportState::Failed | ReportState::Blocked),
                report.state == ReportState::Ready,
            )
        };
        if !failed && !ready {
            return;
        }
        if ready {
            if let Some(health) = state.timer_health.get_mut(&timer_id) {
                health.failures = 0;
            }
            return;
        }
        let at = now_secs();
        if timer_exists {
            note_timer_failure(state, &timer_id, &task, at);
        }
        let health = if timer_exists {
            state.timer_health.get(&timer_id).copied()
        } else {
            // A one-shot timer is removed when it fires; its failure still
            // reaches the proactive plane as a one-failure signal.
            Some(crate::store::TimerHealth {
                failures: 1,
                muted: false,
            })
        };
        if let Some(health) = health {
            let signal =
                crate::proactive::ProactiveSignal::timer_health(&timer_id, &task, &health, at);
            record_proactive_signal_locked(state, proactive, signal);
        }
    }

    /// The literal command a command-timer ticket should execute directly, if
    /// any. The runtime runs it without an LLM or aish-exec.
    pub fn direct_command(&self, ticket_id: &str) -> Option<String> {
        let state = self.state.lock();
        state
            .tickets
            .iter()
            .find(|ticket| ticket.id == ticket_id)
            .and_then(direct_command_in)
    }

    /// Whether a person explicitly approved this direct command's card.    /// Whether a person explicitly approved this direct command's card.
    pub fn direct_command_approved(&self, ticket_id: &str) -> bool {
        let state = self.state.lock();
        state
            .tickets
            .iter()
            .find(|ticket| ticket.id == ticket_id)
            .is_some_and(|ticket| {
                ticket.direct_command_approved
                    && ticket.inputs.first().is_some_and(|input| {
                        crate::store::is_direct_command_trigger(&input.trigger_id)
                    })
            })
    }

    /// The registered timers, for the daemon's scheduler.
    pub fn timers(&self) -> Vec<TimerSpec> {
        self.state.lock().timers.clone()
    }

    /// The registered timers as the AUTO column shows them, soonest first.
    ///
    /// Sorted here rather than in the view: "what fires next" is the question
    /// the column answers, and a row order that changed with insertion order
    /// would make the person hunt for the next deadline. Ties break on id so
    /// two timers due in the same second keep a stable order between frames.
    pub fn scheduled(&self) -> Vec<TimerSpec> {
        self.prune_history(now_secs());
        let mut timers = self.timers();
        timers.sort_by(|left, right| {
            left.next_due
                .cmp(&right.next_due)
                .then_with(|| left.id.cmp(&right.id))
        });
        timers
    }

    /// Fire every timer whose `next_due` has passed: turn it into a
    /// `TriggerKind::Timer` receive and push its next due time out. The
    /// trigger id embeds the due slot, so a fire is content-addressed per slot
    /// and a crash between fire and re-save cannot double-create the ticket.
    pub fn fire_due_timers(&self, now: u64) -> usize {
        let proactive = self.proactive_policy();
        let due: Vec<TimerSpec> = {
            let state = self.state.lock();
            state
                .timers
                .iter()
                .filter(|timer| timer.next_due <= now)
                // A paused timer is not a due timer: firing it would only
                // recreate the failure streak that paused it.
                .filter(|timer| {
                    !state
                        .timer_health
                        .get(&timer.id)
                        .is_some_and(|health| health.muted)
                })
                .cloned()
                .collect()
        };
        let mut fired = 0;
        for timer in due {
            // Slot id: for a periodic timer, how many whole periods have
            // elapsed keeps a fire content-addressed even if the daemon slept
            // past several slots. A one-shot has no period, so its own due time
            // is the slot: the id is then the same however late it fires.
            let slot = if timer.once {
                timer.next_due
            } else {
                now / timer.every_seconds.max(1)
            };
            let trigger = Trigger {
                id: format!(
                    "{}{}-{}",
                    match timer.kind {
                        crate::store::TimerKind::Command => {
                            crate::store::TIMER_COMMAND_TRIGGER_PREFIX
                        }
                        crate::store::TimerKind::Goal => "timer-",
                    },
                    timer.id,
                    slot
                ),
                kind: crate::domain::TriggerKind::Timer,
                actor: crate::domain::Actor::User,
                // Both goal and command timers carry the person's literal
                // text; command timers are recognized by the trigger-id
                // prefix and executed directly by the runtime.
                text: timer.trigger_text(),
                // A literal command runs on its own timer thread so it can
                // never be appended to a person's open ticket as a follow-up.
                thread: crate::domain::ThreadKey(match timer.kind {
                    crate::store::TimerKind::Command => format!("timer-{}", timer.id),
                    crate::store::TimerKind::Goal => timer.thread.clone(),
                }),
                // The planner stores the criteria on the timer; a fired ticket
                // is created directly (no planning round), so this is the
                // only path that brings its acceptance contract to review.
                acceptance: timer.acceptance.clone(),
                at: now,
            };
            let outcome = self.receive_with_tickets(&trigger);
            // A fire that could not run is the timer's failure, not a turn's:
            // counting it here is what lets a broken job go quiet even though
            // no worker ever started.
            let skipped = matches!(outcome.effect, IntakeEffect::SkippedTimer);
            {
                let mut state = self.state.lock();
                if timer.once {
                    // A one-shot is spent by firing: leaving the row on the
                    // board would promise a fire that will never come, and
                    // `next_due` in the past would re-fire it on every tick.
                    state.timers.retain(|t| t.id != timer.id);
                } else if let Some(entry) = state.timers.iter_mut().find(|t| t.id == timer.id) {
                    entry.next_due = (slot + 1) * entry.every_seconds.max(1);
                }
                if skipped {
                    note_timer_failure(&mut state, &timer.id, &timer.task, now);
                    if let Some(health) = state.timer_health.get(&timer.id).copied() {
                        let signal = crate::proactive::ProactiveSignal::timer_health(
                            &timer.id,
                            &timer.task,
                            &health,
                            now,
                        );
                        record_proactive_signal_locked(&mut state, &proactive, signal);
                    }
                }
            }
            fired += 1;
        }
        fired
    }

    /// Completed run history for one timer, oldest first.
    pub fn timer_run_count(&self, timer_id: &str) -> usize {
        let state = self.state.lock();
        let total = state.timer_run_totals.get(timer_id).copied().unwrap_or(0);
        let retained = state.timer_runs.get(timer_id).map_or(0, Vec::len);
        total.max(retained as u64) as usize
    }

    pub fn timer_runs(&self, timer_id: &str) -> Vec<crate::store::TimerRun> {
        self.state
            .lock()
            .timer_runs
            .get(timer_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Prune ended ticket history, folding ended timer tickets into runs.
    pub fn prune_history(&self, now: u64) -> usize {
        let mut state = self.state.lock();
        prune_history_locked(&mut state, now)
    }

    /// Fold one sampling pass into the board.
    ///
    /// Sampling belongs to whoever owns the clock, so the sampler hands over one
    /// reading per watch it could measure — and the supervisor decides what the
    /// board looks like afterwards: readings append to the trend ring, a watch a
    /// person approved keeps *their* threshold, and one the sampler stopped
    /// reading only disappears when nobody approved it (see
    /// [`crate::watch::merge_samples`]).
    pub fn set_watch(&self, items: Vec<WatchItem>) {
        let mut state = self.state.lock();
        state.watch = crate::watch::merge_samples(std::mem::take(&mut state.watch), items);
    }

    /// The monitored values, highest priority first; ties keep sampler order.
    pub fn watch(&self) -> Vec<WatchItem> {
        let mut items = self.state.lock().watch.clone();
        items.sort_by_key(|right| std::cmp::Reverse(right.priority));
        items
    }

    /// One monitored value by id.
    pub fn watch_item(&self, id: &str) -> Option<WatchItem> {
        self.state
            .lock()
            .watch
            .iter()
            .find(|item| item.id == id)
            .cloned()
    }

    /// Apply a sampling pass and report the breaches it revealed.
    ///
    /// This is the daemon's whole watch wiring, and it is one call on purpose:
    /// the comparison (which watch just crossed, as opposed to which watch is
    /// still crossed) has to happen against the previous board, and a caller
    /// that had to remember the previous snapshot itself would eventually get it
    /// wrong and post the same alarm every two seconds.
    pub fn apply_watch_samples(&self, samples: Vec<WatchItem>) -> Vec<WatchBreach> {
        let mut state = self.state.lock();
        let before = std::mem::take(&mut state.watch);
        // A watch removed while its probe was in flight must not come back as
        // a fresh default row. An empty board accepts nothing: initial seeding
        // goes through `seed_default_watches`/`set_watch`, never through a
        // sampling pass.
        let samples: Vec<WatchItem> = samples
            .into_iter()
            .filter(|sample| before.iter().any(|old| old.id == sample.id))
            .collect();
        let after = crate::watch::merge_samples(before.clone(), samples);
        let breaches = crate::watch::breach_transitions(&before, &after);
        state.watch = after;
        breaches
    }

    /// Install the shipped signals, once, applying the `supervisor.watch`
    /// edits.
    ///
    /// The daemon seeds these at startup, but only when the board is empty,
    /// which quietly resurrected every signal a person had deleted. Keying on
    /// the exploration memory instead makes the seeding idempotent *and*
    /// respectful: an id the person removed by hand is never put back, while a
    /// signal the sampler lost for another reason (a store restored from an older
    /// binary) still returns.
    ///
    /// The plan is the shipped set after the config's edits, so this is also
    /// where a changed threshold takes effect: a persisted default row is
    /// refreshed from the plan (its history kept) instead of keeping whatever
    /// the previous run seeded. A monitor the person installed themselves
    /// (`user` / `proposed`) is never rewritten — the config edits the shipped
    /// set, not the person's own — but an id the config switches off leaves
    /// the board whatever its origin, because the config is the declaration of
    /// what the board is.
    ///
    /// Returns how many rows were added.
    pub fn seed_default_watches(&self, plan: &crate::watch::WatchPlan) -> usize {
        let at = now_secs();
        let mut state = self.state.lock();
        // A monitor the config switched off leaves the board. This is not
        // recorded in the removal memory: the config is the declaration, so
        // dropping the entry brings the shipped signal back.
        state.watch.retain(|item| {
            if plan.disabled.iter().any(|id| id == &item.id) {
                return false;
            }
            if item.origin == WatchOrigin::Default && item.kind == crate::watch::WatchKind::Command
            {
                return plan.specs.iter().any(|spec| spec.id == item.id);
            }
            true
        });
        // A watch that left the board must not settle a queued slow-judge
        // decision later.
        let live_watch_ids: std::collections::HashSet<String> =
            state.watch.iter().map(|item| item.id.clone()).collect();
        state.proactive.pending_slow.retain(|signal| {
            signal.category != crate::proactive::ProactiveCategory::Watch
                || live_watch_ids.contains(&signal.subject)
        });
        // An id the config names is a later decision than a row deleted from
        // the board, so the delete no longer blocks it.
        for id in &plan.explicit {
            state.explore.forget(id);
        }
        let mut added = 0;
        for spec in &plan.specs {
            let spec = spec.clone().trimmed();
            if spec.validate().is_err() {
                continue;
            }
            if let Some(existing) = state.watch.iter_mut().find(|item| item.id == spec.id) {
                if existing.origin == WatchOrigin::Default {
                    existing.apply_spec(&spec);
                }
                continue;
            }
            if state.explore.was_removed(&spec.id) {
                continue;
            }
            state
                .watch
                .push(WatchItem::define(&spec, WatchOrigin::Default, at));
            added += 1;
        }
        added
    }

    /// Let the exploration plugin look at its own evidence and, if it finds
    /// something worth asking about, raise one card.
    ///
    /// This is the whole autonomous half of the plugin, and it is one call so
    /// the daemon's pass loop cannot install a monitor: the outcome is a
    /// `proposed_watch` decision and nothing else. Every reason not to ask —
    /// disabled, too soon, too many open cards, something already needs a
    /// person — is decided here, against the same lock that would have to be
    /// taken to install the watch, so two passes cannot race into two cards.
    ///
    /// Returns the decision id when a card was raised.
    pub fn explore(&self, policy: &crate::explore::ExplorePolicy, now: u64) -> Option<String> {
        if !policy.enabled {
            return None;
        }
        let proactive = self.proactive_policy();
        let mut state = self.state.lock();
        if !policy.interval_elapsed(state.explore.last_at, now) {
            return None;
        }
        // A person who has not answered a card yet is the only reader the plugin
        // has; asking a second question before the first is answered is noise.
        let pending: std::collections::HashSet<String> = state
            .decisions
            .iter()
            .filter(|decision| decision.is_pending())
            .filter_map(|decision| decision.spec.as_ref().map(|spec| spec.id.clone()))
            .collect();
        if pending.len() >= policy.max_pending.max(1) {
            return None;
        }
        // While work is waiting on a person the board's attention belongs to
        // that work, not to a suggestion about the machine.
        if state
            .tickets
            .iter()
            .any(|ticket| !ticket.ended && ticket.attention.is_some())
        {
            return None;
        }
        let candidate = crate::explore::candidate(&state.watch, &pending, &state.explore, policy)?;
        let spec_for_log = candidate.spec.clone();
        let why_for_log = candidate.why.clone();
        let signal = crate::proactive::ProactiveSignal::explore_candidate(
            &candidate.spec.id,
            &candidate.spec.name,
            &candidate.spec.kind.to_string(),
            candidate.spec.limit,
            &candidate.why,
            now,
        );
        let signal_id = signal.id.clone();
        let active_ask = proactive.mode == crate::proactive::ProactiveMode::Active
            && proactive
                .category(crate::proactive::ProactiveCategory::Explore)
                .enabled;
        let decision = if active_ask {
            let decision = record_proactive_signal_locked(&mut state, &proactive, signal)?;
            if decision.verdict != crate::proactive::ProactiveVerdict::Act {
                // A candidate the gate refused still counts as this plugin's
                // evaluation for the interval, so a 2 Hz pass cannot fill the
                // audit log with the same suppressed signal.
                state.explore.last_at = now;
                return None;
            }
            Some(decision)
        } else {
            record_proactive_signal_locked(&mut state, &proactive, signal);
            None
        };
        let new = NewDecision::watch(candidate.spec.clone(), candidate.why);
        let id = new_decision_id(&new);
        if state.decisions.iter().any(|decision| decision.id == id) {
            return None;
        }
        state.decisions.push(DecisionRecord {
            id: id.clone(),
            kind: crate::decision::DecisionKind::ProposedWatch,
            ticket: String::new(),
            tool: candidate.spec.name.clone(),
            args_summary: candidate.spec.id.clone(),
            target: String::new(),
            risk: crate::decision::RiskTier::Low,
            why: new.why,
            state: DecisionState::Pending,
            at: now,
            spec: Some(candidate.spec.clone()),
            scope: crate::decision::ApprovalScope::Once,
            action: None,
            requires_explicit_confirmation: false,
        });
        trim_decisions(&mut state.decisions);
        state.explore.record_proposal(
            candidate.spec.id.clone(),
            id.clone(),
            candidate.spec.kind,
            candidate.spec.limit,
            now,
        );
        state.explore.last_at = now;
        if let Some(decision) = decision {
            state.proactive.record_action(&decision, now);
            if let Some(entry) = state
                .proactive_log
                .iter_mut()
                .rev()
                .find(|entry| entry.signal_id == signal_id)
            {
                entry.action = Some(crate::proactive::ProactiveAction::ProposeWatch {
                    spec: spec_for_log,
                    why: why_for_log,
                });
                entry.outcome = crate::proactive::ProactiveOutcome::Card(id.clone());
            }
        }
        Some(id)
    }

    /// The exploration plugin's memory, for persistence and for a test that has
    /// to see what it decided.
    pub fn explore_memory(&self) -> crate::explore::ExploreMemory {
        self.state.lock().explore.clone()
    }

    /// Propose a monitor: the card a person has to approve before it exists.
    ///
    /// The spec travels with the decision, so what the card shows is exactly
    /// what [`Supervisor::install_watch`] installs on approval. A spec that
    /// cannot be sampled is refused here instead of becoming a card that fails
    /// when answered.
    pub fn propose_watch(&self, spec: WatchSpec, why: impl Into<String>) -> Result<String, String> {
        let spec = spec.trimmed();
        spec.validate()?;
        if let Some(existing) = self.watch_item(&spec.id) {
            return Err(format!(
                "watch {} already exists ({}, {})",
                spec.id,
                existing.origin,
                existing.display_value()
            ));
        }
        {
            let state = self.state.lock();
            if let Some(open) = state.decisions.iter().find(|decision| {
                decision.state == crate::decision::DecisionState::Pending
                    && decision.kind == crate::decision::DecisionKind::ProposedWatch
                    && decision.args_summary == spec.id
            }) {
                if let Some(existing) = &open.spec {
                    if existing == &spec {
                        return Ok(open.id.clone());
                    }
                    return Err(format!(
                        "watch {} already has a different pending proposal",
                        spec.id
                    ));
                }
            }
        }
        Ok(self.request_decision(NewDecision::watch(spec, why)))
    }

    /// Install a monitor without a card.
    ///
    /// Only for the person's own words ("盯着 X"): they asked for it, so asking
    /// them to approve their own request would be bookkeeping. Everything a
    /// *model* proposes goes through [`Supervisor::propose_watch`], which cannot
    /// skip the card.
    pub fn enable_watch(&self, spec: WatchSpec, origin: WatchOrigin) -> Result<WatchItem, String> {
        let spec = spec.trimmed();
        spec.validate()?;
        if origin == WatchOrigin::Default {
            return Err("a default watch belongs to the sampler, not a caller".to_string());
        }
        let mut state = self.state.lock();
        // The person's own words overrule an earlier refusal and an earlier
        // removal: "I said no then" must not stop "I want it now".
        state.explore.forget(&spec.id);
        Self::install_watch(&mut state, &spec, origin)
    }

    /// Remove a monitor.
    ///
    /// A default signal would otherwise come back on the next sampling pass (the
    /// sampler owns it), so removing one is recorded in the exploration memory
    /// and [`Supervisor::seed_default_watches`] never restores it. One a person
    /// approved stays gone until they enable it again. Returns whether anything
    /// was removed.
    pub fn remove_watch(&self, id: &str) -> bool {
        let mut state = self.state.lock();
        let removed = state
            .watch
            .iter()
            .find(|item| item.id == id)
            .map(|item| (item.origin, item.spec()));
        let before = state.watch.len();
        state.watch.retain(|item| item.id != id);
        if before == state.watch.len() {
            return false;
        }
        state.proactive.pending_slow.retain(|signal| {
            !(signal.category == crate::proactive::ProactiveCategory::Watch && signal.subject == id)
        });
        if let Some((origin, spec)) = removed {
            match origin {
                WatchOrigin::Default => state.explore.mark_removed(&spec.id),
                // An approved or self-requested monitor the person drops is a
                // refusal of that line too: the plugin must not immediately
                // suggest back what was just switched off.
                _ => {
                    let at = now_secs();
                    state.explore.record_refusal(
                        &spec.id,
                        spec.kind,
                        spec.limit,
                        spec.above_is_bad_or_kind(),
                        at,
                    );
                }
            }
        }
        true
    }

    /// Record one shell command outcome for the `cmdfail` watch.
    ///
    /// Called for every command the person runs (through the daemon's
    /// `RecordCommand` request, or directly in-process). Failures of the
    /// supervisor's own workers do not count: the watch is about the machine and
    /// the person's shell, and a worker's failing test would drown the signal.
    pub fn record_command_outcome(&self, ok: bool) {
        self.state.lock().command_window.record(ok);
    }

    /// Percent of the recent shell commands that failed.
    pub fn command_failure_percent(&self) -> f64 {
        self.state.lock().command_window.percent_failed()
    }

    /// Rewrite a watch item's reaction line (`→已排入议程`).
    pub fn note_watch(&self, id: &str, note: impl Into<String>) -> bool {
        let mut state = self.state.lock();
        match state.watch.iter_mut().find(|item| item.id == id) {
            Some(item) => {
                item.note = note.into();
                true
            }
            None => false,
        }
    }

    /// Install an approved spec, keeping any readings the id already has.
    ///
    /// Re-approving the same id is a definition update, not a second row: the
    /// trend ring and the origin survive, which is what makes "tighten this
    /// threshold" not lose the history that justified it.
    pub(super) fn install_watch(
        state: &mut State,
        spec: &WatchSpec,
        origin: WatchOrigin,
    ) -> Result<WatchItem, String> {
        spec.validate()?;
        let spec = spec.resolved();
        let at = now_secs();
        match state.watch.iter_mut().find(|item| item.id == spec.id) {
            Some(item) => {
                item.apply_spec(&spec);
                item.origin = origin;
                item.at = at;
                Ok(item.clone())
            }
            None => {
                let item = WatchItem::define(&spec, origin, at);
                state.watch.push(item.clone());
                Ok(item)
            }
        }
    }
}
