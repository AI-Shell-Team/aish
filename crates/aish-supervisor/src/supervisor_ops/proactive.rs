use super::super::*;

impl Supervisor {
    /// An empty supervisor.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                tickets: Vec::new(),
                queue: EffectQueue::new(),
                running: Vec::new(),
                timers: Vec::new(),
                decisions: Vec::new(),
                decision_epochs: std::collections::HashMap::new(),
                awaited_until: std::collections::HashMap::new(),
                watch: Vec::new(),
                command_window: crate::watch::CommandWindow::new(),
                notices: Vec::new(),
                explore: crate::explore::ExploreMemory::default(),
                timer_health: std::collections::HashMap::new(),
                timer_runs: std::collections::BTreeMap::new(),
                timer_run_totals: std::collections::BTreeMap::new(),
                grants: Vec::new(),
                proactive: crate::proactive::ProactiveState::default(),
                proactive_log: Vec::new(),
                cancels: std::collections::HashMap::new(),
                turn_timer_inputs: std::collections::HashMap::new(),
                last_turn_timers: std::collections::HashMap::new(),
            }),
            decide_cv: parking_lot::Condvar::new(),
            output_marks: Default::default(),
            block_marks: Default::default(),
            loop_marks: Default::default(),
            sessions: Mutex::new(std::sync::Arc::new(Mutex::new(
                std::collections::BTreeMap::new(),
            ))),
            session_generations: crate::session::new_generations(),
            dependency_cards: Mutex::new(std::collections::HashSet::new()),
            retry_policy: Mutex::new(RetryPolicy::default()),
            proactive_policy: Mutex::new(crate::proactive::ProactivePolicy::default()),
        }
    }

    /// Install the configured re-dispatch budget and backoff.
    ///
    /// Called by each host once at start from `supervisor.max_attempts` and
    /// `supervisor.retry_backoff_secs`, so every retry path — the watchdog and
    /// the reviewed-failure retry — spends one budget. A supervisor nobody
    /// configured keeps [`RetryPolicy::default`], which is the same pair the
    /// config defaults produce.
    pub fn set_retry_policy(&self, policy: RetryPolicy) {
        *self.retry_policy.lock() = policy;
    }

    /// The installed policy.
    pub fn retry_policy(&self) -> RetryPolicy {
        *self.retry_policy.lock()
    }

    /// Install the proactive policy from the host's configuration.
    pub fn set_proactive_policy(&self, policy: crate::proactive::ProactivePolicy) {
        *self.proactive_policy.lock() = policy;
    }

    /// The installed proactive policy.
    pub fn proactive_policy(&self) -> crate::proactive::ProactivePolicy {
        self.proactive_policy.lock().clone()
    }

    /// Observe one proactive signal, recording the decision in the audit log.
    ///
    /// `legacy` mode does nothing. `shadow` evaluates and records only; `active`
    /// currently records the same way until the daemon wires the action layer.
    /// The returned decision is `None` solely in legacy mode.
    pub fn observe_proactive_signal(
        &self,
        signal: crate::proactive::ProactiveSignal,
    ) -> Option<crate::proactive::ProactiveDecision> {
        let policy = self.proactive_policy();
        let mut state = self.state.lock();
        record_proactive_signal_locked(&mut state, &policy, signal)
    }

    /// The bounded proactive audit log, oldest first.
    pub fn proactive_log(&self) -> Vec<crate::proactive::ProactiveLogEntry> {
        self.state.lock().proactive_log.clone()
    }

    /// The persisted proactive runtime state.
    pub fn proactive_state(&self) -> crate::proactive::ProactiveState {
        self.state.lock().proactive.clone()
    }

    /// Record the person's reaction to one proactive decision.
    ///
    /// Feedback is addressed by the signal id the decision log carries, so a
    /// caller can react to a notice or a card without knowing the category.
    /// `not_now` snoozes that dedupe key; `not_useful` stretches the category's
    /// cooldown; `mute_category` suppresses it until unmuted or config changes.
    pub fn record_proactive_feedback(
        &self,
        signal_id: &str,
        kind: crate::proactive::ProactiveFeedbackKind,
    ) -> Result<(), String> {
        use crate::proactive::{
            ProactiveFeedback, ProactiveFeedbackKind, PROACTIVE_FEEDBACK_KEEP,
            PROACTIVE_SNOOZE_SECS,
        };
        let mut state = self.state.lock();
        let Some(entry) = state
            .proactive_log
            .iter()
            .rev()
            .find(|entry| entry.signal_id == signal_id)
        else {
            return Err(format!("unknown proactive signal: {signal_id}"));
        };
        let category = entry.category;
        let dedupe_key = entry.decision.dedupe_key.clone();
        let subject = dedupe_key
            .split_once(':')
            .map(|(_, subject)| subject.to_string())
            .unwrap_or_else(|| entry.signal_id.clone());
        let now = now_secs();
        state.proactive.feedback.push(ProactiveFeedback {
            signal_id: signal_id.to_string(),
            category,
            subject,
            kind,
            at: now,
        });
        let excess = state
            .proactive
            .feedback
            .len()
            .saturating_sub(PROACTIVE_FEEDBACK_KEEP);
        if excess > 0 {
            state.proactive.feedback.drain(..excess);
        }
        match kind {
            ProactiveFeedbackKind::Useful => {
                state
                    .proactive
                    .feedback_streaks
                    .insert(category.as_str().to_string(), 0);
            }
            ProactiveFeedbackKind::NotUseful => {
                let streak = state
                    .proactive
                    .feedback_streaks
                    .entry(category.as_str().to_string())
                    .or_insert(0);
                *streak = streak.saturating_add(1);
            }
            ProactiveFeedbackKind::NotNow => {
                state
                    .proactive
                    .snooze_until
                    .insert(dedupe_key, now.saturating_add(PROACTIVE_SNOOZE_SECS));
            }
            ProactiveFeedbackKind::MuteCategory => {
                if !state.proactive.muted_categories.contains(&category) {
                    state.proactive.muted_categories.push(category);
                }
            }
            ProactiveFeedbackKind::UnmuteCategory => {
                state
                    .proactive
                    .muted_categories
                    .retain(|muted| *muted != category);
                let prefix = format!("{}:", category.as_str());
                state
                    .proactive
                    .snooze_until
                    .retain(|key, _| !key.starts_with(&prefix));
            }
        }
        state.proactive.snooze_until.retain(|_, until| *until > now);
        Ok(())
    }

    /// The recorded proactive feedback rows, oldest first.
    pub fn proactive_feedback(&self) -> Vec<crate::proactive::ProactiveFeedback> {
        self.state.lock().proactive.feedback.clone()
    }

    /// Flush queued proactive notices into one digest notice when due.
    ///
    /// A zero `digest_window_secs` flushes immediately (useful after the
    /// policy changed); otherwise the batch waits until the oldest item is old
    /// enough or the pending count reaches `digest_max_items`.
    pub fn flush_proactive_digest(&self, now: u64) -> Option<String> {
        use crate::proactive::{PendingDigest, ProactiveCategory};
        let policy = self.proactive_policy();
        if policy.mode != crate::proactive::ProactiveMode::Active {
            return None;
        }
        if let Some(quiet) = policy.quiet_hours {
            if quiet.contains(now) {
                return None;
            }
        }
        let max_items = if policy.digest_max_items == 0 {
            8
        } else {
            policy
                .digest_max_items
                .min(crate::proactive::PROACTIVE_DIGEST_KEEP)
        };
        let mut state = self.state.lock();
        if state.proactive.pending_digest.is_empty() {
            return None;
        }
        let pending: Vec<PendingDigest> = std::mem::take(&mut state.proactive.pending_digest);
        let items: Vec<PendingDigest> = pending
            .into_iter()
            .filter(|item| {
                let category = policy.category(item.category);
                let dedupe_key = format!("{}:{}", item.category.as_str(), item.subject);
                let muted = state.proactive.muted_categories.contains(&item.category);
                let snoozed = state
                    .proactive
                    .snooze_until
                    .get(&dedupe_key)
                    .is_some_and(|until| now < *until);
                category.enabled && !muted && !snoozed
            })
            .collect();
        if items.is_empty() {
            return None;
        }
        let oldest = items.iter().map(|item| item.at).min().unwrap_or(now);
        if policy.digest_window_secs > 0
            && now.saturating_sub(oldest) < policy.digest_window_secs
            && items.len() < max_items
        {
            state.proactive.pending_digest = items;
            return None;
        }
        let lines = items
            .iter()
            .map(|item| format!("- {}", item.text))
            .collect::<Vec<_>>()
            .join("\n");
        let body = format!("▲ 主动摘要（{} 条）\n{lines}", items.len());
        let id = format!("n-proactive-digest-{}", items[0].id);
        post_notice_locked(
            &mut state,
            crate::notice::Notice::board(id.clone(), body, now),
        );
        for item in &items {
            if item.category == ProactiveCategory::Watch {
                if let Some(watch) = state.watch.iter_mut().find(|w| w.id == item.subject) {
                    watch.note = "已提醒".to_string();
                }
            }
        }
        Some(id)
    }

    /// Schedule a bounded internal recheck of an earlier signal.
    ///
    /// This is not a user timer: it is never listed under Scheduled tasks,
    /// must be requested by active proactive policy, and is capped in count,
    /// checks and delay. The signal is re-evaluated through the normal gate
    /// when due.
    pub fn schedule_proactive_followup(
        &self,
        signal: crate::proactive::ProactiveSignal,
        due_at: u64,
        interval_secs: u64,
        max_checks: u32,
        expires_at: u64,
    ) -> Result<String, String> {
        use crate::proactive::{
            ProactiveFollowup, ProactiveMode, PROACTIVE_FOLLOWUP_MAX_CHECKS,
            PROACTIVE_FOLLOWUP_MAX_DELAY_SECS,
        };
        const MAX_PENDING_FOLLOWUPS: usize = 8;
        let policy = self.proactive_policy();
        if policy.mode != ProactiveMode::Active {
            return Err("proactive mode is not active".into());
        }
        if !policy.category(signal.category).enabled {
            return Err("proactive category is disabled".into());
        }
        let now = now_secs();
        if due_at <= now {
            return Err("followup due time must be in the future".into());
        }
        if due_at.saturating_sub(now) > PROACTIVE_FOLLOWUP_MAX_DELAY_SECS {
            return Err("followup delay exceeds maximum".into());
        }
        let interval_secs = interval_secs.min(PROACTIVE_FOLLOWUP_MAX_DELAY_SECS);
        let max_checks = max_checks.clamp(1, PROACTIVE_FOLLOWUP_MAX_CHECKS);
        let expires_at = if expires_at == 0 {
            due_at.saturating_add(PROACTIVE_FOLLOWUP_MAX_DELAY_SECS)
        } else {
            expires_at.min(due_at.saturating_add(PROACTIVE_FOLLOWUP_MAX_DELAY_SECS))
        };
        let id = format!("pf-{}-{}", signal.id, due_at);
        let mut state = self.state.lock();
        if state.proactive.followups.iter().any(|item| item.id == id) {
            return Ok(id);
        }
        if state.proactive.followups.len() >= MAX_PENDING_FOLLOWUPS {
            return Err("too many pending followups".into());
        }
        state.proactive.followups.push(ProactiveFollowup {
            id: id.clone(),
            signal,
            due_at,
            interval_secs,
            max_checks,
            attempts: 0,
            expires_at,
        });
        Ok(id)
    }

    /// Re-evaluate every due internal follow-up. Returns how many fired.
    pub fn fire_due_followups(&self, now: u64) -> usize {
        use crate::proactive::{ProactiveFollowup, ProactiveSignal, SignalEvidence};
        let mut state = self.state.lock();
        let mut due = Vec::new();
        let mut keep = Vec::new();
        for followup in std::mem::take(&mut state.proactive.followups) {
            if followup.expires_at != 0 && now >= followup.expires_at {
                continue;
            }
            if followup.due_at > now {
                keep.push(followup);
                continue;
            }
            if followup.attempts >= followup.max_checks {
                continue;
            }
            let attempts = followup.attempts + 1;
            // Rebuild from current state so a recheck never acts on a stale
            // reading. Categories without a current-state source are dropped.
            let signal = match (&followup.signal.evidence, followup.signal.category) {
                (SignalEvidence::Watch { .. }, crate::proactive::ProactiveCategory::Watch) => state
                    .watch
                    .iter()
                    .find(|item| item.id == followup.signal.subject && item.is_bad())
                    .map(|item| {
                        let breach = crate::watch::WatchBreach {
                            id: item.id.clone(),
                            name: item.name.clone(),
                            value: item.display_value(),
                            limit: item.display_limit(),
                            above: item.above_is_bad,
                        };
                        ProactiveSignal::watch_breach(&breach, now)
                    }),
                (SignalEvidence::Timer { .. }, crate::proactive::ProactiveCategory::Timer) => state
                    .timer_health
                    .get(&followup.signal.subject)
                    .filter(|health| health.failures > 0)
                    .map(|health| {
                        let task = state
                            .timers
                            .iter()
                            .find(|timer| timer.id == followup.signal.subject)
                            .map(|timer| timer.task.as_str())
                            .unwrap_or("");
                        ProactiveSignal::timer_health(&followup.signal.subject, task, health, now)
                    }),
                _ => None,
            };
            let Some(signal) = signal else {
                continue;
            };
            if attempts < followup.max_checks && followup.interval_secs > 0 {
                let next_due = now.saturating_add(followup.interval_secs);
                if followup.expires_at == 0 || next_due < followup.expires_at {
                    keep.push(ProactiveFollowup {
                        due_at: next_due,
                        attempts,
                        ..followup
                    });
                }
            }
            due.push(signal);
        }
        state.proactive.followups = keep;
        drop(state);
        let mut fired = 0;
        for signal in due {
            self.observe_proactive_signal(signal);
            fired += 1;
        }
        fired
    }

    /// Take in a proactive ticket request produced by an accepted decision.
    ///
    /// This is the only way the proactive plane opens work. It checks the
    /// category policy, the chain-depth cap and idempotence before handing a
    /// `TriggerKind::Proactive` trigger to the normal intake path. The ticket's
    /// mandate is always `Inferred + Proactive`; a proactive decision can never
    /// widen a person's request.
    pub fn receive_proactive(
        &self,
        request: &crate::proactive::ProactiveTicketRequest,
    ) -> ReceiveOutcome {
        self.receive_proactive_inner(request, false, false)
    }

    fn receive_proactive_inner(
        &self,
        request: &crate::proactive::ProactiveTicketRequest,
        approved: bool,
        direct_command: bool,
    ) -> ReceiveOutcome {
        use crate::proactive::{ProactiveDepth, ProactiveMode, PROACTIVE_MAX_CHAIN_DEPTH};
        let ignore = |reason: &str| ReceiveOutcome {
            decision: crate::domain::Decision::Ignore(reason.to_string()),
            effect: IntakeEffect::Ignored,
            tickets: Vec::new(),
        };
        let policy = self.proactive_policy();
        if policy.mode != ProactiveMode::Active {
            return ignore("proactive_mode_not_active");
        }
        let category = policy.category(request.category);
        if !category.enabled {
            return ignore("proactive_action_not_allowed");
        }
        if approved {
            if category.max_depth < ProactiveDepth::Ask {
                return ignore("proactive_action_not_allowed");
            }
        } else if !category.allow_auto_ticket || category.max_depth < ProactiveDepth::Act {
            return ignore("proactive_action_not_allowed");
        }
        if request.chain_depth >= PROACTIVE_MAX_CHAIN_DEPTH {
            return ignore("proactive_chain_depth");
        }
        if request.task.trim().is_empty() {
            return ignore("proactive_empty_task");
        }
        let trigger_id = if direct_command {
            format!(
                "{}{}",
                crate::store::PROACTIVE_COMMAND_TRIGGER_PREFIX,
                request.signal_id
            )
        } else {
            format!("proactive-{}", request.signal_id)
        };
        let thread = crate::domain::ThreadKey(format!("proactive:{}", request.subject));
        {
            let state = self.state.lock();
            if let Some(ticket) = state.tickets.iter().find(|ticket| {
                ticket
                    .inputs
                    .iter()
                    .any(|input| input.trigger_id == trigger_id)
            }) {
                return ReceiveOutcome {
                    decision: crate::domain::Decision::Ignore("duplicate_proactive".to_string()),
                    effect: IntakeEffect::Duplicate,
                    tickets: vec![ticket.id.clone()],
                };
            }
            if let Some(ticket) = state
                .tickets
                .iter()
                .find(|ticket| !ticket.ended && ticket.thread == thread)
            {
                return ReceiveOutcome {
                    decision: crate::domain::Decision::Ignore("open_proactive_ticket".to_string()),
                    effect: IntakeEffect::Duplicate,
                    tickets: vec![ticket.id.clone()],
                };
            }
        }
        let trigger = crate::domain::Trigger {
            id: trigger_id,
            kind: crate::domain::TriggerKind::Proactive,
            actor: crate::domain::Actor::System,
            text: request.task.clone(),
            thread: thread.clone(),
            acceptance: request.acceptance.clone(),
            at: now_secs(),
        };
        let origin = crate::domain::ProactiveOrigin {
            signal_id: request.signal_id.clone(),
            category: request.category,
            chain_depth: request.chain_depth.saturating_add(1),
        };
        self.receive_with_tickets_inner(&trigger, Some(origin), direct_command && approved)
    }

    /// Apply one proactive action.
    pub(super) fn apply_proactive_action(
        &self,
        action: crate::proactive::ProactiveAction,
        approved: bool,
    ) -> crate::proactive::ProactiveOutcome {
        use crate::proactive::{ProactiveAction, ProactiveOutcome, ProactiveTicketRequest};
        match action {
            ProactiveAction::Notify { message } => {
                let id = self.note_board(message);
                ProactiveOutcome::Notice(id)
            }
            ProactiveAction::ProposeWatch { spec, why: _ } => {
                match self.enable_watch(spec, WatchOrigin::Proposed) {
                    Ok(item) => ProactiveOutcome::Applied(format!("watch {}", item.id)),
                    Err(err) => ProactiveOutcome::Refused(err),
                }
            }
            ProactiveAction::OpenTicket {
                signal_id,
                category,
                subject,
                task,
                acceptance,
                chain_depth,
                direct_command,
            } => {
                let request = ProactiveTicketRequest {
                    signal_id,
                    category,
                    subject,
                    task,
                    acceptance,
                    chain_depth,
                };
                let outcome = self.receive_proactive_inner(&request, approved, direct_command);
                Self::proactive_ticket_outcome(outcome)
            }
        }
    }

    /// Map a proactive intake outcome to the action outcome shown on the card.
    fn proactive_ticket_outcome(
        outcome: crate::ReceiveOutcome,
    ) -> crate::proactive::ProactiveOutcome {
        if outcome.created() {
            outcome
                .tickets
                .first()
                .cloned()
                .map(crate::proactive::ProactiveOutcome::Ticket)
                .unwrap_or_else(|| {
                    crate::proactive::ProactiveOutcome::Refused("no ticket id".to_string())
                })
        } else {
            let reason = match outcome.decision {
                crate::domain::Decision::Ignore(reason) => reason,
                crate::domain::Decision::Accept(_) => "not_created".to_string(),
                crate::domain::Decision::Stop(reason) => reason,
            };
            crate::proactive::ProactiveOutcome::Refused(reason)
        }
    }

    /// Append the outcome of an approved proactive-action card to the audit
    /// log under the originating signal, without disturbing older rows.
    pub(super) fn log_proactive_approval(
        &self,
        decision_id: &str,
        action: &crate::proactive::ProactiveAction,
        outcome: crate::proactive::ProactiveOutcome,
    ) {
        use crate::proactive::{
            ProactiveAction, ProactiveDecision, ProactiveDepth, ProactiveOutcome, ProactiveVerdict,
        };
        let mut state = self.state.lock();
        let origin = {
            let log = &state.proactive_log;
            log.iter()
                .rev()
                .find(|entry| matches!(&entry.outcome, ProactiveOutcome::Card(id) if id == decision_id))
                .or_else(|| {
                    log.iter().rev().find(|entry| match action {
                        ProactiveAction::OpenTicket { signal_id, .. } => {
                            &entry.signal_id == signal_id
                        }
                        ProactiveAction::Notify { .. } | ProactiveAction::ProposeWatch { .. } => {
                            entry.action.as_ref() == Some(action)
                        }
                    })
                })
                .cloned()
        };
        let now = now_secs();
        let (signal_id, category, decision) = match origin {
            Some(entry) => (entry.signal_id, entry.category, entry.decision),
            None => match action {
                ProactiveAction::OpenTicket {
                    signal_id,
                    category,
                    ..
                } => (
                    signal_id.clone(),
                    *category,
                    ProactiveDecision {
                        signal_id: signal_id.clone(),
                        category: *category,
                        verdict: ProactiveVerdict::Act,
                        depth: ProactiveDepth::Ask,
                        reason: "已批准处理卡".to_string(),
                        evidence: Vec::new(),
                        dedupe_key: String::new(),
                        suppressed_by: None,
                        evaluated_at: now,
                        next_check_at: 0,
                        expires_at: 0,
                    },
                ),
                ProactiveAction::Notify { .. } | ProactiveAction::ProposeWatch { .. } => return,
            },
        };
        push_proactive_log(
            &mut state,
            signal_id,
            category,
            decision,
            Some(action.clone()),
            outcome,
            now,
        );
    }

    /// The first signal waiting for the optional slow planner.
    ///
    /// Single-flight is the host's job; this returns the oldest pending signal
    /// and counts one slow-judge call against the hourly budget. The signal
    /// stays queued until its reply is applied or failed, so a daemon restart
    /// retries rather than loses it.
    pub fn begin_proactive_candidate(
        &self,
    ) -> Option<(
        crate::proactive::ProactiveSignal,
        crate::proactive::ProactivePolicy,
    )> {
        use crate::proactive::ProactiveMode;
        let policy = self.proactive_policy();
        if policy.mode != ProactiveMode::Active || !policy.slow_judge.enabled {
            return None;
        }
        let now = now_secs();
        let hour_key = format!("slow:{}", now / 3600);
        let mut state = self.state.lock();
        let signal = state.proactive.pending_slow.first().cloned()?;
        let used = state
            .proactive
            .slow_judge_calls
            .get(&hour_key)
            .copied()
            .unwrap_or(0);
        if policy.slow_judge.budget_per_hour > 0 && used >= policy.slow_judge.budget_per_hour {
            return None;
        }
        *state
            .proactive
            .slow_judge_calls
            .entry(hour_key)
            .or_insert(0) += 1;
        let current_hour = now / 3600;
        state.proactive.slow_judge_calls.retain(|key, _| {
            key.strip_prefix("slow:")
                .and_then(|hour| hour.parse::<u64>().ok())
                .is_some_and(|hour| hour >= current_hour.saturating_sub(1))
        });
        Some((signal, policy))
    }

    /// Apply one validated slow-planner reply for `signal_id`.
    ///
    /// The reply is clamped to the category policy (max depth and auto-ticket
    /// permission); an `act` the policy forbids becomes an `ask` card or a
    /// plain observation instead of opening work. Every resulting action still
    /// goes through the normal decision/ticket/approval paths.
    pub fn apply_proactive_reply(
        &self,
        signal_id: &str,
        reply: &crate::proactive::ProactiveReply,
    ) -> crate::proactive::ProactiveOutcome {
        use crate::proactive::{
            ProactiveAction, ProactiveDecision, ProactiveDepth, ProactiveOutcome, ProactiveVerdict,
            PROACTIVE_FOLLOWUP_MAX_CHECKS, PROACTIVE_FOLLOWUP_MAX_DELAY_SECS,
        };
        let policy = self.proactive_policy();
        let now = now_secs();
        let (signal, chain_depth, stale_watch) = {
            let mut state = self.state.lock();
            let Some(index) = state
                .proactive
                .pending_slow
                .iter()
                .position(|queued| queued.id == signal_id)
            else {
                return ProactiveOutcome::Refused("unknown_signal".to_string());
            };
            let signal = state.proactive.pending_slow.remove(index);
            // The watch must still be in breach and still measure with the
            // definition the signal was raised against. Removal paths clear
            // `pending_slow` (see `remove_watch` and `seed_default_watches`),
            // so a missing row here is a synthetic/never-boarded signal rather
            // than a watch that was just withdrawn.
            let stale_watch = signal.category == crate::proactive::ProactiveCategory::Watch
                && state
                    .watch
                    .iter()
                    .find(|item| item.id == signal.subject)
                    .is_some_and(|item| {
                        let (limit, above) = match &signal.evidence {
                            crate::proactive::SignalEvidence::Watch { limit, above, .. } => {
                                (Some(limit), Some(*above))
                            }
                            _ => (None, None),
                        };
                        !item.is_bad()
                            || limit.is_some_and(|expected| item.display_limit() != *expected)
                            || above.is_some_and(|expected| item.above_is_bad != expected)
                    });
            let chain_depth = state
                .tickets
                .iter()
                .find(|ticket| ticket.id == signal.subject)
                .and_then(|ticket| ticket.origin.as_ref())
                .map(|origin| origin.chain_depth)
                .unwrap_or(0);
            (signal, chain_depth, stale_watch)
        };
        if stale_watch {
            let decision = ProactiveDecision {
                signal_id: signal.id.clone(),
                category: signal.category,
                verdict: ProactiveVerdict::Silent,
                depth: ProactiveDepth::Observe,
                reason: "watch recovered or was removed before the decision settled".to_string(),
                evidence: signal.evidence.summary(),
                dedupe_key: signal.dedupe_key(),
                suppressed_by: None,
                evaluated_at: now,
                next_check_at: 0,
                expires_at: 0,
            };
            return self.finish_proactive_reply(
                &signal,
                &decision,
                None,
                ProactiveOutcome::Refused("stale_watch".to_string()),
                false,
            );
        }
        let category_policy = policy.category(signal.category);
        let mut depth = reply.depth.min(category_policy.max_depth);
        if depth == ProactiveDepth::Act && !category_policy.allow_auto_ticket {
            depth = ProactiveDepth::Ask.min(category_policy.max_depth);
        }
        // The model's dedupe key is advisory only: every cooldown, snooze and
        // feedback lookup must use the canonical category:subject key so a
        // different string in the reply cannot bypass suppression.
        let dedupe_key = signal.dedupe_key();
        let decision = ProactiveDecision {
            signal_id: signal.id.clone(),
            category: signal.category,
            verdict: reply.verdict,
            depth,
            reason: reply.rationale.clone(),
            evidence: reply.evidence.clone(),
            dedupe_key: dedupe_key.clone(),
            suppressed_by: None,
            evaluated_at: now,
            next_check_at: reply.next_check_at,
            expires_at: reply.expires_at,
        };

        if reply.verdict == ProactiveVerdict::Wait {
            if reply.next_check_at > now
                && (reply.expires_at == 0 || reply.next_check_at < reply.expires_at)
            {
                let due = reply
                    .next_check_at
                    .min(now.saturating_add(PROACTIVE_FOLLOWUP_MAX_DELAY_SECS));
                let can_schedule = {
                    let state = self.state.lock();
                    state
                        .proactive
                        .followup_counts
                        .get(&dedupe_key)
                        .copied()
                        .unwrap_or(0)
                        < PROACTIVE_FOLLOWUP_MAX_CHECKS
                };
                if can_schedule
                    && self
                        .schedule_proactive_followup(signal.clone(), due, 0, 1, reply.expires_at)
                        .is_ok()
                {
                    let mut state = self.state.lock();
                    let count = state
                        .proactive
                        .followup_counts
                        .entry(dedupe_key.clone())
                        .or_insert(0);
                    *count = count.saturating_add(1);
                }
            }
            return self.finish_proactive_reply(
                &signal,
                &decision,
                None,
                ProactiveOutcome::Logged,
                false,
            );
        }
        if reply.verdict != ProactiveVerdict::Act || depth == ProactiveDepth::Observe {
            return self.finish_proactive_reply(
                &signal,
                &decision,
                None,
                ProactiveOutcome::Logged,
                false,
            );
        }
        if reply.expires_at != 0 && now >= reply.expires_at {
            let mut expired = decision.clone();
            expired.verdict = ProactiveVerdict::Silent;
            expired.reason = "reply expired".to_string();
            return self.finish_proactive_reply(
                &signal,
                &expired,
                None,
                ProactiveOutcome::Refused("expired".to_string()),
                false,
            );
        }
        let suppression = {
            let state = self.state.lock();
            // Only actions that will actually raise a card are capped by the
            // open-card budget; an auto-executed ticket/command does not add one.
            let open_cards = if depth == ProactiveDepth::Ask || reply.watch.is_some() {
                state
                    .decisions
                    .iter()
                    .filter(|decision| decision.state.is_pending())
                    .count()
            } else {
                0
            };
            let thread = crate::domain::ThreadKey(format!("proactive:{}", signal.subject));
            crate::proactive::action_suppression(
                &signal,
                &policy,
                &state.proactive,
                depth,
                open_cards,
                now,
            )
            .or_else(|| {
                if depth >= ProactiveDepth::Ask
                    && state
                        .tickets
                        .iter()
                        .any(|ticket| !ticket.ended && ticket.thread == thread)
                {
                    Some(crate::proactive::SuppressionReason::OpenTicket)
                } else {
                    None
                }
            })
        };
        if let Some(reason) = suppression {
            let mut suppressed = decision.clone();
            suppressed.verdict = ProactiveVerdict::Silent;
            suppressed.reason = format!("{reason:?}");
            suppressed.suppressed_by = Some(reason);
            return self.finish_proactive_reply(
                &signal,
                &suppressed,
                None,
                ProactiveOutcome::Logged,
                false,
            );
        }
        if let Some(watch) = &reply.watch {
            if depth < ProactiveDepth::Ask {
                return self.finish_proactive_reply(
                    &signal,
                    &decision,
                    None,
                    ProactiveOutcome::Refused("watch_requires_ask_depth".to_string()),
                    false,
                );
            }
            let action = crate::proactive::ProactiveAction::ProposeWatch {
                spec: watch.spec.clone(),
                why: watch.why.clone(),
            };
            return match self.propose_watch(watch.spec.clone(), watch.why.clone()) {
                Ok(id) => {
                    // Remember the proactive source on the approval card so a
                    // later yes/no appends the applied/denied outcome to the
                    // originating signal's audit log.
                    {
                        let mut state = self.state.lock();
                        if let Some(record) =
                            state.decisions.iter_mut().find(|record| record.id == id)
                        {
                            // A reused pending card keeps the action/audit
                            // attribution of the signal that created it.
                            if record.spec.as_ref() == Some(&watch.spec) && record.action.is_none()
                            {
                                record.action = Some(action.clone());
                            }
                        }
                    }
                    self.finish_proactive_reply(
                        &signal,
                        &decision,
                        Some(action),
                        ProactiveOutcome::Card(id),
                        true,
                    )
                }
                Err(error) => self.finish_proactive_reply(
                    &signal,
                    &decision,
                    None,
                    ProactiveOutcome::Refused(error),
                    false,
                ),
            };
        }
        if depth == ProactiveDepth::Notify {
            let message = if reply.message.trim().is_empty() {
                signal.evidence.notification()
            } else {
                reply.message.clone()
            };
            // A muted timer already posted the generic paused-timer notice;
            // do not double-post it through the proactive path.
            let timer_already_noticed = matches!(
                (&signal.evidence, signal.category),
                (
                    crate::proactive::SignalEvidence::Timer { muted: true, .. },
                    crate::proactive::ProactiveCategory::Timer
                )
            ) && {
                let state = self.state.lock();
                state
                    .notices
                    .iter()
                    .any(|notice| notice.id == format!("n-timer-muted-{}", signal.subject))
            };
            if timer_already_noticed {
                let mut duplicate = decision.clone();
                duplicate.verdict = ProactiveVerdict::Silent;
                duplicate.reason = "timer_paused_notice_exists".to_string();
                duplicate.suppressed_by =
                    Some(crate::proactive::SuppressionReason::DuplicateSignal);
                return self.finish_proactive_reply(
                    &signal,
                    &duplicate,
                    None,
                    ProactiveOutcome::Logged,
                    false,
                );
            }
            let outcome = {
                let mut state = self.state.lock();
                notify_proactive_locked(&mut state, &policy, &signal, &message, now)
            };
            let refused = matches!(outcome, ProactiveOutcome::Refused(_));
            let action = (!refused).then_some(ProactiveAction::Notify { message });
            return self.finish_proactive_reply(&signal, &decision, action, outcome, !refused);
        }

        let direct_command = reply.task.is_none()
            && reply
                .command
                .as_deref()
                .is_some_and(|command| !command.trim().is_empty());
        let task = reply
            .task
            .as_deref()
            .map(str::trim)
            .filter(|task| !task.is_empty())
            .or_else(|| {
                reply
                    .command
                    .as_deref()
                    .map(str::trim)
                    .filter(|command| !command.is_empty())
            });
        let Some(task) = task else {
            return self.finish_proactive_reply(
                &signal,
                &decision,
                None,
                ProactiveOutcome::Refused("missing_task".to_string()),
                false,
            );
        };
        let action = ProactiveAction::OpenTicket {
            signal_id: signal.id.clone(),
            category: signal.category,
            subject: signal.subject.clone(),
            task: task.to_string(),
            acceptance: if direct_command {
                Vec::new()
            } else {
                reply.acceptance.clone()
            },
            chain_depth,
            direct_command,
        };
        let outcome = if depth == ProactiveDepth::Ask {
            let id = self.request_decision(NewDecision::proactive_action(
                action.clone(),
                reply.rationale.clone(),
            ));
            ProactiveOutcome::Card(id)
        } else {
            self.apply_proactive_action(action.clone(), false)
        };
        let acted = !matches!(
            outcome,
            ProactiveOutcome::Refused(_) | ProactiveOutcome::Logged
        );
        self.finish_proactive_reply(&signal, &decision, Some(action), outcome, acted)
    }

    /// Drop a pending slow-judge signal after a model failure.
    pub fn fail_proactive_candidate(&self, signal_id: &str, error: &str) {
        use crate::proactive::{
            ProactiveDecision, ProactiveDepth, ProactiveOutcome, ProactiveVerdict,
        };
        let mut state = self.state.lock();
        let Some(index) = state
            .proactive
            .pending_slow
            .iter()
            .position(|queued| queued.id == signal_id)
        else {
            return;
        };
        let signal = state.proactive.pending_slow.remove(index);
        let now = now_secs();
        let decision = ProactiveDecision {
            signal_id: signal.id.clone(),
            category: signal.category,
            verdict: ProactiveVerdict::Silent,
            depth: ProactiveDepth::Observe,
            reason: format!("slow judge failed: {}", aish_core::one_line(error, 200)),
            evidence: signal.evidence.summary(),
            dedupe_key: signal.dedupe_key(),
            suppressed_by: None,
            evaluated_at: now,
            next_check_at: 0,
            expires_at: 0,
        };
        state.proactive.mark_seen(&signal.id);
        push_proactive_log(
            &mut state,
            signal.id.clone(),
            signal.category,
            decision,
            None,
            ProactiveOutcome::Refused(error.to_string()),
            now,
        );
    }

    fn finish_proactive_reply(
        &self,
        signal: &crate::proactive::ProactiveSignal,
        decision: &crate::proactive::ProactiveDecision,
        action: Option<crate::proactive::ProactiveAction>,
        outcome: crate::proactive::ProactiveOutcome,
        record_action: bool,
    ) -> crate::proactive::ProactiveOutcome {
        let mut state = self.state.lock();
        if record_action {
            state
                .proactive
                .record_action(decision, decision.evaluated_at);
        } else {
            state.proactive.mark_seen(&signal.id);
        }
        if signal.category == crate::proactive::ProactiveCategory::Watch
            && matches!(
                &action,
                Some(crate::proactive::ProactiveAction::Notify { .. })
            )
            && matches!(&outcome, crate::proactive::ProactiveOutcome::Notice(_))
        {
            if let Some(item) = state
                .watch
                .iter_mut()
                .find(|item| item.id == signal.subject)
            {
                item.note = "已提醒".to_string();
            }
        }
        push_proactive_log(
            &mut state,
            signal.id.clone(),
            signal.category,
            decision.clone(),
            action,
            outcome.clone(),
            decision.evaluated_at,
        );
        outcome
    }
}
