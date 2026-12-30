use super::super::*;

impl Supervisor {
    /// Raise a decision and get its id.
    ///
    /// The id is content-addressed per raising: a worker asking twice for the
    /// same command in the same ticket gets one question, not two, which is what
    /// keeps a retrying turn from flooding the panel with duplicates.
    pub fn request_decision(&self, new: NewDecision) -> String {
        let base = new_decision_id(&new);
        let mut state = self.state.lock();
        // Reuse the id only while the question is still open: a verdict belongs
        // to the one call it was asked for. Replaying an answered id would let a
        // HIGH approval granted for `kubectl delete` answer the same command
        // again on a later turn, and would make a denial permanent for the
        // ticket — neither is what "ask before this call" means. A closed
        // record therefore gets a fresh, sequenced id.
        if let Some(open) = state.decisions.iter().find(|decision| {
            decision.state == DecisionState::Pending && same_subject(&decision.id, &base)
        }) {
            // The same question is still open — at `base` or at one of its
            // occurrences: a retrying turn joins it rather than stacking a
            // second card.
            return open.id.clone();
        }
        let id = next_decision_id(&mut state, &base);
        let at = now_secs();
        state.decisions.push(DecisionRecord {
            id: id.clone(),
            kind: new
                .kind
                .unwrap_or(crate::decision::DecisionKind::DangerousTool),
            ticket: new.ticket,
            tool: new.tool,
            args_summary: new.args_summary,
            target: new.target,
            risk: new.risk.unwrap_or(crate::decision::RiskTier::Low),
            why: new.why,
            state: DecisionState::Pending,
            at,
            spec: new.spec,
            scope: crate::decision::ApprovalScope::Once,
            action: new.action,
            requires_explicit_confirmation: new.requires_explicit_confirmation,
        });
        trim_decisions(&mut state.decisions);
        id
    }

    /// Answer a pending decision for this call only.
    ///
    /// Answering twice is a refusal, not a silent second approval: the first
    /// answer is the one the worker acted on, and accepting a late `deny` would
    /// claim a stop that never happened.
    pub fn decide(&self, id: &str, approve: bool) -> Result<(), String> {
        self.decide_with_scope(id, approve, crate::decision::ApprovalScope::Once)
    }

    /// Answer a pending decision, saying how long the answer stands.
    ///
    /// A [`ApprovalScope::Ticket`] approval also records a grant: the same tool
    /// on the same argument summary, for this ticket, will not ask again. That
    /// is what turns thirty file edits into one question — and the reason the
    /// grant is keyed on the target as well as the tool: "allow this ticket to
    /// run `cargo test`" must not also allow `rm -rf`.
    pub fn decide_with_scope(
        &self,
        id: &str,
        approve: bool,
        scope: crate::decision::ApprovalScope,
    ) -> Result<(), String> {
        let mut state = self.state.lock();
        let Some(decision) = state.decisions.iter_mut().find(|d| d.id == id) else {
            return Err(format!("unknown decision: {id}"));
        };
        if !decision.state.is_pending() {
            return Err(format!("decision {id} was already answered"));
        }
        let subject_ticket = decision.ticket.clone();
        let requires_explicit = decision.requires_explicit_confirmation;
        // A mandatory human confirmation is one-shot: even if a client sends a
        // ticket-wide scope, it is coerced to Once so it can never become a
        // reusable grant.
        let scope = if requires_explicit {
            crate::decision::ApprovalScope::Once
        } else {
            scope
        };
        decision.state = if approve {
            DecisionState::Approved
        } else {
            DecisionState::Denied
        };
        decision.scope = scope;
        // Taken before the borrow below ends: a ticket-scoped answer is the
        // grant, and the decision record keeps only the scope that was chosen.
        let grant = if approve
            && !requires_explicit
            && scope == crate::decision::ApprovalScope::Ticket
            && decision.kind == crate::decision::DecisionKind::DangerousTool
        {
            // The grant is keyed on the lossless target. Old records that
            // predate `target` fall back to the display summary.
            let target = if decision.target.is_empty() {
                decision.args_summary.clone()
            } else {
                decision.target.clone()
            };
            Some(crate::decision::ApprovalGrant {
                ticket: subject_ticket.clone(),
                tool: decision.tool.clone(),
                target,
                at: now_secs(),
            })
        } else {
            None
        };
        // A watch proposal is a promise: approving the card is what installs
        // the monitor, and denying it must leave the board exactly as it was.
        // Doing this here (rather than in the panel) is what makes the reply to
        // the daemon the only thing that matters.
        let proposal = if decision.kind == crate::decision::DecisionKind::ProposedWatch {
            decision.spec.clone()
        } else {
            None
        };
        let proactive_action =
            if approve && decision.kind == crate::decision::DecisionKind::ProactiveAction {
                decision.action.clone()
            } else {
                None
            };
        let watch_proactive_action =
            if decision.kind == crate::decision::DecisionKind::ProposedWatch {
                decision.action.clone()
            } else {
                None
            };
        if let Some(grant) = grant {
            state.grants.push(grant);
            // A grant is tiny; the cap keeps a long-lived board from growing a
            // list nobody reads. Oldest first: the newest answers are the ones
            // still being used.
            let excess = state.grants.len().saturating_sub(MAX_GRANTS);
            if excess > 0 {
                state.grants.drain(..excess);
            }
        }
        let install = if approve { proposal.clone() } else { None };
        if let Some(spec) = install {
            if let Err(err) = Self::install_watch(&mut state, &spec, WatchOrigin::Proposed) {
                // The card was approved but the definition is unusable: refuse
                // the whole answer rather than claim a monitor that is not
                // there. The card stays pending so the person can deny it.
                if let Some(entry) = state.decisions.iter_mut().find(|d| d.id == id) {
                    entry.state = DecisionState::Pending;
                }
                return Err(err);
            }
        }
        // An approval ends a wait, so the stall clock starts again here. Without
        // this the next watchdog pass compares the timeout against the moment
        // the question was raised and reaps the turn — which just received
        // permission to run a command — before that command produces output.
        if approve {
            let at = now_secs();
            if let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == subject_ticket) {
                ticket.last_progress_at = at;
            }
        }
        // A denial is an answer for good, so the exploration plugin has to hear
        // it here: a plugin that re-proposed the same line on the next pass
        // would make "no" mean "not right now". A person who enables the id by
        // hand overrules it again (see [`Supervisor::enable_watch`]).
        let refused = if approve { None } else { proposal };
        if let Some(spec) = refused {
            let at = now_secs();
            state.explore.record_refusal(
                &spec.id,
                spec.kind,
                spec.limit,
                spec.above_is_bad_or_kind(),
                at,
            );
        }
        drop(state);
        if let Some(action) = watch_proactive_action {
            let outcome = if approve {
                match &action {
                    crate::proactive::ProactiveAction::ProposeWatch { spec, .. } => {
                        crate::proactive::ProactiveOutcome::Applied(format!("watch {}", spec.id))
                    }
                    _ => crate::proactive::ProactiveOutcome::Logged,
                }
            } else {
                crate::proactive::ProactiveOutcome::Refused("denied".to_string())
            };
            self.log_proactive_approval(id, &action, outcome);
        }
        if let Some(action) = proactive_action {
            let outcome = self.apply_proactive_action(action.clone(), true);
            tracing::debug!(?outcome, "supervisor: proactive action applied");
            self.log_proactive_approval(id, &action, outcome);
        }
        self.decide_cv.notify_all();
        Ok(())
    }

    /// The decisions, oldest first.
    pub fn decisions(&self) -> Vec<DecisionRecord> {
        self.state.lock().decisions.clone()
    }

    /// The decisions still waiting for a person.
    pub fn pending_decisions(&self) -> Vec<DecisionRecord> {
        self.state
            .lock()
            .decisions
            .iter()
            .filter(|decision| decision.state.is_pending())
            .cloned()
            .collect()
    }

    /// One decision by id.
    pub fn decision(&self, id: &str) -> Option<DecisionRecord> {
        self.state
            .lock()
            .decisions
            .iter()
            .find(|decision| decision.id == id)
            .cloned()
    }

    /// Record a verdict the risk policy reached on its own, and return its id.
    ///
    /// These live in the same list as human approvals because both are gates a
    /// worker passed through, but their ids carry [`AUTO_ID_PREFIX`] so the panel
    /// can show them in their own column and offer the undo window.
    pub fn record_auto_decision(
        &self,
        new: NewDecision,
        outcome: crate::decision::ApprovalOutcome,
    ) -> String {
        // Every automatic verdict is its own audit row, even for a command the
        // ticket already ran: the AUTO column is the record of what was let
        // through and when, and the undo window is anchored to that moment.
        // Deduplicating by content hid repeat approvals and made a fresh one
        // look already expired.
        let mut state = self.state.lock();
        let id = next_decision_id(
            &mut state,
            &format!("{AUTO_ID_PREFIX}{}", new_decision_id(&new)),
        );
        state.decisions.push(DecisionRecord {
            id: id.clone(),
            kind: new
                .kind
                .unwrap_or(crate::decision::DecisionKind::DangerousTool),
            ticket: new.ticket,
            tool: new.tool,
            args_summary: new.args_summary,
            target: new.target,
            risk: new.risk.unwrap_or(crate::decision::RiskTier::Low),
            why: new.why,
            state: if outcome.is_approved() {
                DecisionState::Approved
            } else {
                DecisionState::Denied
            },
            at: now_secs(),
            spec: new.spec,
            scope: crate::decision::ApprovalScope::Once,
            action: new.action,
            requires_explicit_confirmation: false,
        });
        trim_decisions(&mut state.decisions);
        id
    }

    /// Whether an auto decision is still inside its undo window at `now`.
    pub fn auto_undoable(&self, id: &str, now: u64) -> bool {
        if !id.starts_with(AUTO_ID_PREFIX) {
            return false;
        }
        let state = self.state.lock();
        let Some(decision) = state.decisions.iter().find(|d| d.id == id) else {
            return false;
        };
        !decision.state.is_pending() && now.saturating_sub(decision.at) <= AUTO_UNDO_WINDOW_SECS
    }

    /// Undo an auto decision: hand it back to a person as a fresh question.
    ///
    /// The original record stays (it is the audit of what the worker already
    /// did); a `ProposedWatch`-kind question is raised beside it so the panel
    /// shows "this was automatic, and somebody disagreed".
    pub fn undo_auto(&self, id: &str, now: u64) -> Result<String, String> {
        let mut state = self.state.lock();
        let Some(decision) = state
            .decisions
            .iter()
            .find(|decision| decision.id == id)
            .cloned()
        else {
            return Err(format!("unknown auto decision: {id}"));
        };
        if !id.starts_with(AUTO_ID_PREFIX) {
            return Err(format!("{id} is not an automatic decision"));
        }
        if decision.state.is_pending() {
            return Err(format!("{id} is still pending"));
        }
        if now.saturating_sub(decision.at) > AUTO_UNDO_WINDOW_SECS {
            return Err(format!(
                "{id} is older than the {AUTO_UNDO_WINDOW_SECS}s undo window"
            ));
        }
        let undo_id = format!(
            "{AUTO_UNDO_PREFIX}{}",
            decision.id.trim_start_matches(AUTO_ID_PREFIX)
        );
        if state.decisions.iter().any(|d| d.id == undo_id) {
            return Ok(undo_id);
        }
        state.decisions.push(DecisionRecord {
            id: undo_id.clone(),
            kind: decision.kind,
            ticket: decision.ticket,
            tool: decision.tool,
            args_summary: decision.args_summary,
            target: decision.target,
            risk: decision.risk,
            why: format!("undo of {}", decision.id),
            state: DecisionState::Pending,
            at: now,
            spec: decision.spec,
            scope: decision.scope,
            action: decision.action,
            requires_explicit_confirmation: decision.requires_explicit_confirmation,
        });
        Ok(undo_id)
    }

    /// Post a line in the supervisor's voice.
    ///
    /// The only way text enters CHAT from the board's side: everything the panel
    /// shows as `sup` came through here, so "who said this" has one answer.
    pub fn post_notice(&self, notice: crate::notice::Notice) {
        post_notice_locked(&mut self.state.lock(), notice);
    }

    /// Post a one-line notice about a ticket.
    pub fn note_ticket(&self, ticket: &str, text: impl Into<String>) -> String {
        let at = now_secs();
        let id = format!("n-{ticket}-{at}-{}", self.state.lock().notices.len());
        self.post_notice(crate::notice::Notice::about(id.clone(), ticket, text, at));
        id
    }

    /// Post a one-line notice about the board itself (a monitor, a plan).
    pub fn note_board(&self, text: impl Into<String>) -> String {
        let at = now_secs();
        let id = format!("n-board-{at}-{}", self.state.lock().notices.len());
        self.post_notice(crate::notice::Notice::board(id.clone(), text, at));
        id
    }

    /// Whether a standing answer covers this call.
    ///
    /// Read by the approval gate before it asks: the person already said yes
    /// to this exact tool and target on this ticket.
    pub fn approval_granted(&self, ticket: &str, tool: &str, target: &str) -> bool {
        self.state
            .lock()
            .grants
            .iter()
            .any(|grant| grant.covers(ticket, tool, target))
    }

    /// The standing approvals, for a caller that shows or revokes them.
    pub fn grants(&self) -> Vec<crate::decision::ApprovalGrant> {
        self.state.lock().grants.clone()
    }

    /// The supervisor's lines, oldest first.
    pub fn notices(&self) -> Vec<crate::notice::Notice> {
        self.state.lock().notices.clone()
    }

    /// Answer a decision and wait for it, up to `timeout`.
    ///
    /// A timeout answers [`DecisionState::Denied`]: the worker asked to do
    /// something dangerous and nobody is at the keyboard, so not doing it is the
    /// only answer that cannot be wrong.
    ///
    /// A stop is an answer too. The worker is parked here with the state lock
    /// released, so the only way a person's stop can reach it is through
    /// [`Supervisor::stop_session`] waking this condvar — which it does after
    /// marking the ticket's turn cancelled. Without that, "stop" meant "wait
    /// out the whole stall timeout", and the panel showed a stopped session
    /// whose worker was still burning a model call.
    pub fn await_decision(&self, id: &str, timeout: Duration) -> DecisionState {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock();
        // Announce that somebody is waiting, so the watchdog reads the wait as
        // work rather than as a silent worker. The entry lives exactly as long
        // as this call: the state is removed below, whichever branch returns, so
        // a finished wait stops shielding the ticket immediately.
        state.awaited_until.insert(id.to_string(), 0);
        let outcome = loop {
            let ticket = match state.decisions.iter().find(|decision| decision.id == id) {
                Some(decision) if !decision.state.is_pending() => break decision.state,
                Some(decision) => decision.ticket.clone(),
                None => break DecisionState::Denied,
            };
            // A stop that landed before this waiter woke is not lost: the
            // token is checked on every pass, so a turn that was cancelled
            // while it was between the raise and the wait still returns now.
            if state
                .cancels
                .get(&ticket)
                .is_some_and(crate::runtime::CancelToken::is_cancelled)
            {
                break DecisionState::Denied;
            }
            let now = Instant::now();
            if now >= deadline {
                // The wait is over. The record stays `Pending` — a timeout
                // answers the worker, it does not fabricate a person's answer —
                // and the liveness marker is dropped on the way out, so the
                // ticket becomes eligible for stall recovery again.
                break DecisionState::Denied;
            }
            if self
                .decide_cv
                .wait_for(&mut state, deadline - now)
                .timed_out()
            {
                // The lock is held again here; the loop re-checks the record
                // because an answer may have landed in the same instant.
                continue;
            }
        };
        state.awaited_until.remove(id);
        outcome
    }

    /// Record an approval question that arrived already answered, for callers
    /// that gate on their own and only need the audit trail.
    pub fn record_decision(&self, decision: DecisionRecord) {
        let mut state = self.state.lock();
        if state
            .decisions
            .iter()
            .any(|existing| existing.id == decision.id)
        {
            return;
        }
        state.decisions.push(decision);
        trim_decisions(&mut state.decisions);
    }

    /// Drop one decision by id. Used when its ticket ended, so a question about
    /// work nobody is doing anymore does not sit in the panel forever.
    pub fn forget_decision(&self, id: &str) -> bool {
        let mut state = self.state.lock();
        let before = state.decisions.len();
        state.decisions.retain(|decision| decision.id != id);
        before != state.decisions.len()
    }
}
