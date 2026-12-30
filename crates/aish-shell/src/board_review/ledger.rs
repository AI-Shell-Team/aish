use super::*;

/// What a review round may spend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Whether autonomous rounds run at all.
    ///
    /// The shell turns this off with `supervisor.autonomy: off`, which already
    /// means "nothing acts without a person": a board that kept planning on its
    /// own would contradict the setting.
    pub enabled: bool,
    /// Rounds for the whole panel session.
    pub max_rounds: u32,
    /// Rounds for one ticket.
    pub max_per_ticket: u8,
    /// Deepest review generation that still runs.
    pub max_generation: u8,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            enabled: true,
            max_rounds: MAX_ROUNDS_PER_SESSION,
            max_per_ticket: MAX_ROUNDS_PER_TICKET,
            max_generation: MAX_GENERATION,
        }
    }
}

/// What the shell has already reviewed, and what it may still review.
///
/// One ledger per panel session, owned by the panel's main thread. It is the only
/// mutable state here: everything else in this module is a pure function, so the
/// policy can be reasoned about and tested without a model or a socket.
#[derive(Debug, Default)]
pub struct ReviewLedger {
    /// `(event key, ticket)` for every round already spent, oldest first.
    ///
    /// The ticket is kept beside the key so the per-ticket cap is a scan of a
    /// bounded list instead of a second map that would have to be pruned
    /// separately.
    pub(crate) seen: VecDeque<(String, String)>,
    /// Review generation per ticket created by a review.
    generation: HashMap<String, u8>,
    /// Tickets whose generation was recorded, in insertion order, so the map can
    /// be bounded without losing the recursion guard for recent work.
    planted: VecDeque<String>,
    /// Rounds spent this session.
    rounds: u32,
    budget: Budget,
}

impl ReviewLedger {
    /// A ledger with the default budget.
    pub fn new() -> Self {
        Self::default()
    }

    /// A ledger that runs only when `enabled`, with the default caps.
    pub fn with_enabled(enabled: bool) -> Self {
        Self {
            budget: Budget {
                enabled,
                ..Budget::default()
            },
            ..Self::default()
        }
    }

    /// Replace the budget (tests and future configuration).
    pub fn set_budget(&mut self, budget: Budget) {
        self.budget = budget;
    }

    /// The budget in force.
    pub fn budget(&self) -> Budget {
        self.budget
    }

    /// Rounds spent so far.
    pub fn rounds(&self) -> u32 {
        self.rounds
    }

    /// Whether `key` was already spent.
    pub fn has_seen(&self, key: &str) -> bool {
        self.seen.iter().any(|(seen, _)| seen == key)
    }

    /// Rounds already spent on `ticket`.
    pub fn ticket_rounds(&self, ticket: &str) -> u8 {
        self.seen
            .iter()
            .filter(|(_, seen_ticket)| seen_ticket == ticket)
            .count()
            .min(usize::from(u8::MAX)) as u8
    }

    /// The review generation of `ticket`; `0` for work a person asked for.
    pub fn generation_of(&self, ticket: &str) -> u8 {
        self.generation.get(ticket).copied().unwrap_or(0)
    }

    /// Record the tickets one review created, so the chain has a depth.
    ///
    /// Called with the ids `accept_plan` returned: those steps are one hop further
    /// from the person than the ticket that produced them, and past
    /// [`Budget::max_generation`] they are reviewed by nobody but the person.
    pub fn note_created(&mut self, source: &str, created: &[String]) {
        let generation = self.generation_of(source).saturating_add(1);
        for id in created {
            if self.generation.insert(id.clone(), generation).is_none() {
                self.planted.push_back(id.clone());
            }
        }
        // Bound the map without losing the guard for recent work: the oldest
        // entry is the one whose descendants have long finished or been accepted.
        while self.generation.len() > SEEN_KEEP {
            let Some(oldest) = self.planted.pop_front() else {
                break;
            };
            self.generation.remove(&oldest);
        }
    }

    /// The next round to run, if any, marking it as spent.
    ///
    /// Rows arrive in display order (needs-a-person first), so the oldest
    /// waiting ticket is looked at first. Returning `Some` is also the
    /// reservation: a second call in the same tick cannot produce the same event,
    /// which is what makes the caller's `on_idle` safe to run at 2 Hz.
    pub fn next(&mut self, view: &View, at: u64) -> Option<ReviewEvent> {
        if !self.budget.enabled || self.rounds >= self.budget.max_rounds {
            return None;
        }
        for row in view.rows() {
            let generation = self.generation_of(&row.id);
            let (round, max_rounds) = self.round_for(&row.id);
            let Some(event) = ReviewEvent::for_row(row, at, generation)
                .map(|event| event.with_round(round, max_rounds))
            else {
                continue;
            };
            if self.allow(&event) {
                return Some(event);
            }
        }
        None
    }

    /// Which round of the ticket's cap the next event is, and the cap itself.
    ///
    /// Rounds count *verdicts*, not attempts: a refunded round (a provider that
    /// never answered) cleared its key, so it did not judge the card and must
    /// not eat the ticket's patience. The attempt itself stays charged against
    /// the session and per-ticket caps through `ticket_rounds`, which is a
    /// different question — how much work the board may spend, not how much
    /// patience the ticket has left.
    fn round_for(&self, ticket: &str) -> (u8, u8) {
        let verdicts = self
            .seen
            .iter()
            .filter(|(key, seen_ticket)| !key.is_empty() && seen_ticket == ticket)
            .count()
            .min(usize::from(u8::MAX)) as u8;
        (
            verdicts.saturating_add(1),
            self.budget.max_per_ticket.max(1),
        )
    }

    /// Release the latest failed event for retry without erasing its attempt charge.
    pub fn refund(&mut self, event: &ReviewEvent) {
        if self.seen.back().is_none_or(|(key, _)| key != &event.key) {
            return;
        }
        if let Some((key, _)) = self.seen.back_mut() {
            key.clear();
        }
    }

    /// Whether the session allowance is gone.
    ///
    /// The caller uses this to say *why* a finished card is still sitting on the
    /// board: "no rounds left" and "nothing to review" look identical from the
    /// panel otherwise, and only one of them needs a person.
    pub fn exhausted(&self) -> bool {
        self.budget.enabled && self.rounds >= self.budget.max_rounds
    }

    /// Whether `view` still has a card this ledger would act on if it had budget.
    ///
    /// Answered without reserving anything, so a caller can decide whether the
    /// exhaustion is worth reporting at all. A board whose remaining rows are
    /// questions or running work is not waiting on a review.
    pub fn has_pending(&self, view: &View) -> bool {
        self.pending_events(view).next().is_some()
    }

    /// The cards `view` still holds that a review would act on with budget.
    ///
    /// Answers without reserving anything. The exhaustion path uses this to
    /// tell a *budget-notice* card (nothing to judge, no person value) from a
    /// real result: the first is board litter the supervisor can close itself,
    /// the second is the person's call.
    pub fn pending_events<'v>(&'v self, view: &'v View) -> impl Iterator<Item = ReviewEvent> + 'v {
        view.rows()
            .iter()
            .filter_map(move |row| {
                let (round, max_rounds) = self.round_for(&row.id);
                ReviewEvent::for_row(row, 0, self.generation_of(&row.id))
                    .map(|event| event.with_round(round, max_rounds))
            })
            .filter(move |event| !self.has_seen(&event.key))
    }

    /// The cards the supervisor should close on its own once the review
    /// allowance is spent: unfinished cards that carry no result.
    ///
    /// A `out of turn budget …` card has nothing a person could judge — the
    /// review round already narrowed and re-ran the work as far as its budgets
    /// allow, and a retry from the person would reproduce the same exhausted
    /// run. Ending those tickets is the board finishing its own account; a
    /// card with real evidence stays for the person, whatever the budget says.
    pub fn self_closable_on_exhaustion(&self, view: &View) -> Vec<ReviewEvent> {
        if !self.exhausted() {
            return Vec::new();
        }
        self.pending_events(view)
            .filter(|event| event.card_is_budget_notice())
            .collect()
    }

    /// Whether `event` fits every cap, recording it when it does.
    fn allow(&mut self, event: &ReviewEvent) -> bool {
        if !self.budget.enabled {
            return false;
        }
        if self.has_seen(&event.key) {
            return false;
        }
        if event.generation > self.budget.max_generation {
            return false;
        }
        if self.ticket_rounds(&event.ticket) >= self.budget.max_per_ticket {
            return false;
        }
        if self.rounds >= self.budget.max_rounds {
            return false;
        }
        self.rounds = self.rounds.saturating_add(1);
        self.seen
            .push_back((event.key.clone(), event.ticket.clone()));
        while self.seen.len() > SEEN_KEEP {
            self.seen.pop_front();
        }
        true
    }
}
