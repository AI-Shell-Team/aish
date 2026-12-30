use super::*;

/// Why a round was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReviewKind {
    /// A ticket reported `ready`: its result card is waiting for review.
    Completed,
    /// A ticket reported `blocked` or `failed` and nobody has spoken since.
    Exception,
}

impl ReviewKind {
    /// The word the prompt and the event key use.
    pub fn as_str(self) -> &'static str {
        match self {
            ReviewKind::Completed => "completed",
            ReviewKind::Exception => "exception",
        }
    }

    /// One line for CHAT.
    pub fn label(self) -> &'static str {
        match self {
            ReviewKind::Completed => "完成",
            ReviewKind::Exception => "异常",
        }
    }
}

/// One thing the supervisor should look at on its own.
///
/// Built from a projected [`TicketRow`] only. That is the whole defence against
/// execution leaking into the supervisor's context: the row carries the ticket's
/// *report*, and a session's tool calls live in a different projection this
/// module never reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewEvent {
    /// Content-addressed: the same ticket with the same card is the same event.
    pub key: String,
    /// Why it is being reviewed.
    pub kind: ReviewKind,
    /// The ticket, as the board names it.
    pub ticket: String,
    /// One line naming the work.
    pub title: String,
    /// The ticket's goal, i.e. what the worker was asked to do.
    pub goal: String,
    /// The thread the ticket lives on, which is what a follow-up plan joins.
    pub thread: String,
    /// The result card: the report's own summary, bounded.
    pub card: String,
    /// Whether `card` is only part of the worker's report.
    ///
    /// Diagnostic only: it says the prompt received a cut view, never that the
    /// work was cut short, so no acceptance rule may depend on it. The
    /// saved-report exemption for a full-text criterion is unconditional
    /// precisely because a card length is not evidence about the work.
    pub card_truncated: bool,
    /// Acceptance criteria that must each be evidenced by the report.
    pub acceptance: Vec<String>,
    /// How many review hops away from a person's request this ticket is.
    pub generation: u8,
    /// Which review round this is for the ticket, counted from 1.
    ///
    /// The ledger spends rounds per ticket, and a handback produces a fresh card
    /// that is looked at again, so the same ticket can be reviewed more than
    /// once. The round decides how much patience is left: on the last round a
    /// reviewer must settle the card instead of handing it back a final time and
    /// leaving it for nobody.
    pub round: u8,
    /// The ticket's review-round cap; `round == max_rounds` is the last round.
    pub max_rounds: u8,
    /// Unix seconds when the board noticed.
    pub at: u64,
}

impl ReviewEvent {
    /// The event a row stands for, if it is something to review.
    ///
    /// `None` for every stage a review has no business acting on: a question is
    /// for the person, queued or running work is still moving, an ended ticket is
    /// over.
    pub fn for_row(row: &TicketRow, at: u64, generation: u8) -> Option<Self> {
        let kind = match row.stage {
            Stage::Person(PersonAction::Review) => ReviewKind::Completed,
            Stage::Person(PersonAction::Blocked | PersonAction::Failed) => ReviewKind::Exception,
            _ => return None,
        };
        // A row held by a prerequisite also reads as `Blocked`, and it is not
        // an exception: no worker ever ran, so there is no report to judge and
        // no card to hand back. Spending a round on it would burn the budget on
        // a question the prerequisite's own ticket has to answer — and a
        // send-back would queue a message `next_effect` then drops, because the
        // launch can never run.
        if row.dependency_held {
            return None;
        }
        let source = if row.review_body.is_empty() {
            &row.detail
        } else {
            &row.review_body
        };
        let card = bounded(source, MAX_CARD).to_string();
        // A card is a bounded view of the report, so "the tail is missing" is
        // normal and must not be read as "the worker produced nothing". Two cuts
        // can have happened: this one (`bounded`, which shortens the text) and
        // the producer's (`card::limit_bytes`, which appends an ellipsis while
        // staying at its byte cap). A report that merely ends with an ellipsis
        // is not a cut, so the ellipsis only counts when the body sits exactly
        // at the producer's cap.
        let card_truncated =
            card.len() < source.len() || (card.ends_with('…') && source.len() >= MAX_CARD);
        let acceptance = row
            .acceptance
            .iter()
            .map(|item| bounded(item, 500).to_string())
            .collect::<Vec<_>>();
        let title = bounded(row.title.trim(), MAX_TITLE).to_string();
        let goal = bounded(row.goal.trim(), MAX_CARD).to_string();
        Some(Self {
            key: event_key(&row.id, kind, &title, &card, &acceptance),
            kind,
            ticket: row.id.clone(),
            title,
            goal,
            thread: row.thread.clone(),
            card,
            card_truncated,
            acceptance,
            generation,
            // A caller that builds an event without a ledger (a test, an
            // integration point) gets the first round of the default ticket
            // cap, which is never the last round: the safe direction is to let
            // an unnumbered review hand back once and say why, rather than to
            // force an acceptance nobody judged.
            round: 1,
            max_rounds: MAX_ROUNDS_PER_TICKET,
            at,
        })
    }

    /// Name which review round of the ticket's cap this is.
    ///
    /// The ledger spends rounds per ticket, so it is the only place that knows
    /// how much patience is left; the numbers travel on the event so the review
    /// prompt and its tests read one source.
    pub fn with_round(mut self, round: u8, max_rounds: u8) -> Self {
        self.round = round.max(1);
        self.max_rounds = max_rounds.max(1);
        self
    }

    /// Whether this is the last round the ticket may spend.
    ///
    /// On the last round a handback has nowhere to go: the ledger's per-ticket
    /// cap is spent, so the card would sit on the board with nobody left to
    /// judge its next report. The review prompt therefore settles it instead.
    pub fn is_last_round(&self) -> bool {
        self.round >= self.max_rounds
    }

    /// Whether the card is only a turn-budget notice rather than a result.
    ///
    /// A worker that ran out of model turns reports `Blocked` with
    /// [`aish_llm::INCOMPLETE_SUMMARY_TAG`] in front of the sentence, and the
    /// board keeps that sentence as the ticket's `detail`. Such a card carries
    /// no evidence at all — every criterion is necessarily unevidenced — so a
    /// review that judged it like a finished report would refuse every item and
    /// hand the identical task back, which is the loop this branch exists to
    /// break. Recognising the shape lets the round say "narrow it" instead.
    ///
    /// The check is on the text because the report summary is all a review
    /// receives; `is_incomplete_summary` is the same predicate the HUD uses to
    /// word its reminder, so the two front ends agree on what "ran out of
    /// budget" looks like.
    pub fn card_is_budget_notice(&self) -> bool {
        is_budget_notice(&self.card)
    }
}

/// Whether `text` is (or contains) a turn-budget notice.
///
/// Two spellings reach the board: the shared summary line
/// ([`aish_llm::INCOMPLETE_SUMMARY_TAG`], "out of turn budget …") and a
/// worker's own sentence that says the work is "incomplete". Both mean the
/// same thing to a review — there is no result to judge — so both are
/// recognised, and the match is case-insensitive because a report may quote
/// the phrase mid-sentence.
pub(crate) fn is_budget_notice(text: &str) -> bool {
    if aish_llm::is_incomplete_summary(text) {
        return true;
    }
    // A report may quote the phrase mid-sentence, so the tag alone is not
    // enough. Only the card's *first line* is the summary the board keeps, and
    // a budget notice always names the budget there ("out of turn budget (the
    // N-turn budget): the work is incomplete"). Requiring both words keeps a
    // report about an incomplete *feature* — a real result — from being read as
    // a spent budget.
    let first = text.lines().map(str::trim).find(|line| !line.is_empty());
    let Some(first) = first else {
        return false;
    };
    let lowered = first.to_lowercase();
    lowered.contains("out of turn budget")
        || (lowered.contains("incomplete")
            && ["budget", "turn", "轮次", "预算"]
                .iter()
                .any(|word| lowered.contains(word)))
}

/// The content-addressed key of one event.
///
/// The card is part of the key, not just the ticket: a ticket that reports again
/// after a follow-up is a *new* result and deserves its own look, while the same
/// card seen twice is the same question and must not be asked again.
pub(crate) fn event_key(
    ticket: &str,
    kind: ReviewKind,
    title: &str,
    card: &str,
    acceptance: &[String],
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(ticket.as_bytes());
    hasher.update(b"\x00");
    hasher.update(kind.as_str().as_bytes());
    hasher.update(b"\x00");
    hasher.update(title.as_bytes());
    hasher.update(b"\x00");
    hasher.update(card.as_bytes());
    hasher.update(b"\x00acceptance\x00");
    for criterion in acceptance {
        hasher.update(criterion.as_bytes());
        hasher.update(b"\x00");
    }
    format!("rv-{}", &hasher.finalize().to_hex()[..12])
}
