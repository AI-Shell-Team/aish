//! The supervisor's autonomous round: what it does when nobody types.
//!
//! The board's contract says the supervisor
//! plans, dispatches and checks, and that a person's only interface is the
//! conversation. A ticket that finishes therefore cannot simply sit on
//! `Person(Review)` until somebody notices: the supervisor reads its result card
//! and either accepts it or lays out what has to follow, including the order the
//! follow-ups have to run in.
//!
//! Three properties shape this module, and each one is enforced by a type or a
//! test rather than by convention:
//!
//! 1. **No executor tools.** A review round runs on a sub-session whose own
//!    tool set is asserted empty; the only spec allowed is the per-call
//!    control-plane [`REVIEW_TOOL`], which carries the verdict and executes
//!    nothing. A reviewer that could run something would be a second,
//!    unapproved worker — the exact thing the supervisor exists to prevent.
//! 2. **No execution in the context.** The round is handed an event built from
//!    the ticket's *report* (its result card), the agenda, the monitored values
//!    and the rolling dialogue — never a session row, a tool name, a tool
//!    argument or a line of worker output. [`ReviewEvent`] cannot even be
//!    constructed from that material: it is built from a [`TicketRow`], whose
//!    `detail` is a report summary.
//! 3. **Bounded and idempotent.** Every event is content-addressed from the
//!    ticket and its card, so the same finished card can never buy a second
//!    round. On top of that: a per-ticket cap, a per-session cap, and a
//!    generation cap. The last one is what stops recursion: a ticket created by
//!    a review is a *child* of it, and past [`MAX_GENERATION`] the chain stops by
//!    itself instead of adding work forever.
//!
//! A round's output goes through
//! [`parse_reply`](crate::board_brain::parse_reply), the same validator the
//! conversational path uses, so an autonomous round cannot dispatch a plan the
//! person's own turn would have refused. The one thing a round *cannot* do is
//! manage sessions: it has no sink command for one, so a `sessions` array is
//! reported as not run rather than dropped in silence or refused outright. That
//! covers `delete` too — the irreversible verb stays a person's decision, and
//! the report says explicitly that nothing was removed.

use std::collections::{HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};

use aish_llm::{
    ChatMessage, ContentBlock, FunctionSpec, LlmSession, MessageContent, ToolCall, ToolSpec,
};
use aish_supervisor::stage::{PersonAction, Stage};
use aish_supervisor::watch::WatchItem;
use aish_supervisor::{PlanStep, TicketRow, View};

use crate::board_brain::{one_shot, Reply};

/// Rounds one panel session may spend on autonomous review.
///
/// A board that keeps reviewing keeps billing, so the panel gets a fixed
/// allowance. When it is gone the board still works — finished tickets wait on a
/// person, which is the state the board had before this module existed.
pub const MAX_ROUNDS_PER_SESSION: u32 = 8;

/// Reviews one ticket may receive.
///
/// A ticket reports again after every follow-up the person or the supervisor
/// sends it, so this is what keeps one stubborn ticket from spending the whole
/// session's allowance on itself.
pub const MAX_ROUNDS_PER_TICKET: u8 = 2;

/// How many review generations may run before the chain stops.
///
/// Generation 0 is a ticket the person asked for. A ticket a review creates is
/// generation 1, and a review of *that* ticket produces generation 2. Past this
/// the chain ends and the remaining work is a person's: the alternative is a
/// board that invents its own backlog forever.
pub const MAX_GENERATION: u8 = 2;

/// How many content-addressed event keys are remembered for idempotence.
///
/// Bounded because the ledger lives as long as the panel does, and a long-lived
/// dashboard finishes a lot of cards. Two hundred and fifty-six is far more than
/// one screen's worth of history; forgetting an older key can at worst re-review
/// a card whose ticket is still on the board, which the per-ticket cap bounds.
pub const SEEN_KEEP: usize = 256;
/// Bytes of a result body that reach the review prompt.
const MAX_CARD: usize = 12 * 1024;
/// Bytes of agenda the review reads.
const MAX_AGENDA: usize = 2_000;
/// Bytes of monitored values the review reads.
const MAX_WATCH: usize = 800;
/// Bytes of the session list the review reads.
const MAX_SESSIONS: usize = 1_200;
/// How many sessions that list shows.
const MAX_SESSION_ROWS: usize = 16;
/// Bytes the per-turn `<state>` block may occupy after section degradation.
const MAX_STATE: usize = 10_000;
/// Longest ticket title echoed into the prompt.
const MAX_TITLE: usize = 200;
/// Most acceptance criteria one review may report on.
///
/// The same cap `board_brain` puts on a plan step's acceptance list, so a review
/// cannot be asked to check more than a plan would ever be allowed to state.
pub const MAX_CRITERIA: usize = 16;
/// Most follow-up steps a review may plan, matching the planner's cap.
const MAX_STEPS: usize = 16;

/// The review round's system prompt.
///
/// It reuses the conversational reply shape on purpose: one parser, one set of
/// limits, one meaning for `steps`. `accept` is the only addition, and it is the
/// question a finished card actually asks — is this work done, or does something
/// follow it?
const REVIEW_SYSTEM: &str = concat!(
    "You are the user's supervisor in an AI shell, reviewing finished or stuck work while nobody is typing. ",
    "You do not execute tools and you cannot see any worker's tool calls or output; you receive only its bounded final report. ",
    "Reply in the user's language. ",
    "When the review_reply tool is available, call it exactly once with the decision object; the JSON object below is only the fallback when that tool is unavailable. ",
    "Return exactly one JSON object: ",
    r#"{"message":"...","accept":true,"acceptance":[{"criterion":"...","met":true,"evidence":"..."}],"steps":[]}"#,
    ". ",
    "Set accept=true only when the report supports the ticket goal and every listed acceptance criterion. ",
    "Check each criterion individually against concrete details in the report; if any criterion is missing, ambiguous, unsupported or only self-asserted (including a criterion that merely says the result card claims success), accept=false and explain the missing evidence. Never infer a test passed or a file changed without report evidence. A test-pass claim needs the exact test command and pass/fail counts that are internally consistent. ",
    "Verifying the work is not your job: the worker already ran it, and your job is to read what it reported. If the report's evidence supports the goal and the criteria, accept. ",
    "Only evidence that is genuinely absent justifies a handback. A handback asks for exactly the missing evidence and nothing else: quote the criterion that lacks it and forbid re-running work the report already evidences. ",
    "When a summary must quote an upstream result, compare the original value and unit. A fresh sample is not evidence of an exact quote; reject mismatches or missing source evidence. ",
    "Cross-check the report's numbers against each other and against the ticket's own context: a value that contradicts the whole it belongs to (a memory usage larger than total memory, a percentage over 100) is not evidence, and accepting it fails the review. State the contradiction when rejecting. ",
    "A criterion phrased as a demand for full text is satisfied by a saved file plus the decisive lines — always, whether or not this card was cut: the report names the saved file (report.md or report.txt inside the ticket's work directory), a confirmed write receipt records that same file as successfully written, AND quotes the decisive lines beside it. Refuse if any of the three is absent, and say which — never because the card itself was short or cut. ",
    "`acceptance` must carry exactly one entry per criterion the ticket listed, in the ticket's order, quoting each criterion verbatim in `criterion`. An entry with met=false must name the absent evidence. A ticket with no listed criteria needs no acceptance array. ",
    "If no acceptance criteria are listed, judge only the stated goal conservatively. ",
    "When work is blocked or failed, accept=false and put the smallest unblocking step in steps. ",
    "Each step is ",
    r#"{"id":"stable-short-id","title":"short title","prompt":"worker instructions","depends_on":[],"priority":0,"acceptance":[]}"#,
    ". Express order among the new steps with depends_on; never depend on the ticket being reviewed, it is already being finished. ",
    "Every depends_on entry must be the id of a step in this same reply; an id from an earlier reply, a session id, an invented name or a ticket already on the Agenda is refused and the whole plan fails, so a follow-up that must wait for the reviewed work is written as an instruction in its prompt instead. ",
    "Never repeat work the report supports as done, never invent a step the report does not justify, and never claim anything has started. ",
    "A handback and a plan are alternatives, not a pair: when only some evidence is missing, hand the work back to the same ticket and add no steps — re-planning those gaps makes a second worker redo the same reading. Add steps only for work the result justifies beyond this ticket's own criteria. ",
    "The caller tells you which review round this is for the ticket, as round n of max. On the last round (n equals max) you must not hand back again: accept whatever the report evidences, and state any remaining doubt in `message` instead of another handback. ",
    "Do not include a `sessions` array: an autonomous review does not manage sessions, so any operation would be dropped — including `delete`, which is never performed without the person. Express follow-ups as steps instead. ",
    "Keep `message` to the verdict in one or two sentences; a reply that accepts the work may leave it empty, and never narrate an operation you did not include. ",
    "Do not include tool output or hidden reasoning.",
);

/// The instruction a review appends when the card is a turn-budget notice.
///
/// A worker that exhausted `supervisor.max_turns` produced no result to judge:
/// every criterion is necessarily unevidenced, so a review that demanded the
/// usual "name the absent evidence" would refuse the whole contract and hand
/// the identical task back. The observed loop was exactly that — the same
/// instruction re-sent until the ticket's review rounds were spent. The
/// directive narrows the judgement to what the partial report does support and
/// requires the handback to name only the criteria that remain.
const BUDGET_DEFERRAL: &str = "The worker ran out of its turn budget. Judge only whether the produced evidence (even partial) satisfies the criteria; do not demand a rerun. If partial evidence exists, accept=false must list exactly the missing criteria and the handback must narrow the task: quote which criteria remain and instruct the worker to produce only those.";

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
    /// Paths the worker's tools actually touched for the latest result.
    ///
    /// Display artifacts only; a read or a failed write can appear here, so a
    /// saved report counts only when [`Self::write_receipts`] names it.
    pub artifacts: Vec<String>,
    /// Confirmed successful write receipts for the latest result.
    ///
    /// A saved report counts only when one of these receipts names report.md or
    /// report.txt (and matches the path the card names); prose mentioning the
    /// name is not proof the file was written.
    pub write_receipts: Vec<String>,
    /// Effective project directory the ticket's history resolved to.
    pub workdir: Option<String>,
    /// Whether the ticket's report summary or retained card is a turn-budget
    /// notice.
    ///
    /// Kept separately from inspecting `card` because a retained result body may
    /// not repeat the budget summary that the ticket's `detail` carries.
    pub budget_notice: bool,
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
        let budget_notice = is_budget_notice(&row.detail) || is_budget_notice(&card);
        Some(Self {
            key: event_key(
                &row.id,
                kind,
                &title,
                &card,
                &acceptance,
                &row.write_receipts,
                row.workdir.as_deref(),
            ),
            kind,
            ticket: row.id.clone(),
            title,
            goal,
            thread: row.thread.clone(),
            card,
            card_truncated,
            acceptance,
            artifacts: row.artifacts.clone(),
            write_receipts: row.write_receipts.clone(),
            workdir: row.workdir.clone(),
            budget_notice,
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
        self.budget_notice || is_budget_notice(&self.card)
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
fn is_budget_notice(text: &str) -> bool {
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
fn event_key(
    ticket: &str,
    kind: ReviewKind,
    title: &str,
    card: &str,
    acceptance: &[String],
    write_receipts: &[String],
    workdir: Option<&str>,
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
    // Evidence identity includes the confirmed write receipt set (order-free)
    // and the resolved project directory: a new receipt or a changed workdir is
    // new evidence for the same card text.
    let mut receipts: Vec<&str> = write_receipts.iter().map(String::as_str).collect();
    receipts.sort_unstable();
    receipts.dedup();
    hasher.update(b"\x00receipts\x00");
    for receipt in receipts {
        hasher.update(receipt.as_bytes());
        hasher.update(b"\x00");
    }
    hasher.update(b"\x00workdir\x00");
    hasher.update(workdir.unwrap_or("").as_bytes());
    hasher.update(b"\x00");
    format!("rv-{}", &hasher.finalize().to_hex()[..12])
}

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
    seen: VecDeque<(String, String)>,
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

/// One acceptance criterion, as a review round judged it.
///
/// The verdict is per criterion, not just per ticket, because "every listed
/// acceptance criterion" is a claim about a list: a round that says `accept`
/// and a paragraph has not shown which items it checked, and the person has no
/// way to tell a fully verified result from one where the second requirement
/// was never read. Keeping them separate is what makes the CHAT line able to
/// name the missing one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CriterionVerdict {
    /// The criterion text, as the *ticket* stated it.
    ///
    /// Always taken from the event, never from the model: a reviewer that
    /// restated the criterion loosely could otherwise pass its own paraphrase.
    pub criterion: String,
    /// Whether the report evidences this criterion.
    pub met: bool,
    /// The concrete evidence, or what is missing. Bounded.
    pub evidence: String,
}

/// One review round's answer.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewReply {
    /// Whether the reviewed work is accepted as finished.
    ///
    /// Never trusted on its own when the ticket listed criteria: the round must
    /// also mark each one, see [`enforce_acceptance`].
    pub accept: bool,
    /// The supervisor's line, plus any follow-up steps, under the same limits
    /// the conversational path enforces.
    pub reply: Reply,
    /// One verdict per acceptance criterion, in the ticket's order.
    ///
    /// Empty for a ticket that listed none, and for a model that answered in the
    /// older shape — which [`enforce_acceptance`] then refuses to accept.
    pub criteria: Vec<CriterionVerdict>,
}

impl ReviewReply {
    /// The steps this round wants dispatched.
    pub fn steps(&self) -> &[PlanStep] {
        &self.reply.steps
    }

    /// The supervisor's line for CHAT, with the verdict in front.
    pub fn verdict_line(&self, event: &ReviewEvent, accepted: bool) -> String {
        let title = bounded_display(&event.title, MAX_TITLE_IN_LINE);
        let verdict = if accepted {
            format!("✓ 复盘通过：{title}")
        } else {
            format!("✗ 要求继续：{title}")
        };
        let message = self.reply.message.trim();
        if message.is_empty() {
            verdict
        } else {
            // One line, not a paragraph. A review message is model prose with no
            // length of its own; observed live, a single verdict filled five
            // wrapped rows of CHAT and pushed the rest of the round off screen.
            // The reasoning that matters is already in the card and the gaps; a
            // person reading CHAT needs the conclusion plus the first sentence.
            format!(
                "{verdict} — {}",
                bounded_display(message, MAX_VERDICT_MESSAGE)
            )
        }
    }
}

/// The three commands a review turns into.
///
/// A trait rather than a direct client call so the policy — accept, hand back,
/// or plan — can run against a real [`aish_supervisor::Supervisor`] in a test and
/// against the daemon in production, with no second copy of the decision.
pub trait ReviewSink {
    /// Accept finished work: end the ticket and release its dependents.
    fn accept(&self, ticket: &str) -> Result<(), String>;
    /// Hand the session an instruction and return it to a worker.
    fn send_back(&self, ticket: &str, text: &str) -> Result<(), String>;
    /// Dispatch follow-up steps; returns the ids actually created.
    fn plan(&self, thread: &str, goal: &str, steps: &[PlanStep]) -> Result<Vec<String>, String>;
}

/// What one review round did, in the order it did it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewOutcome {
    /// Whether the reviewed ticket was accepted.
    pub accepted: bool,
    /// Whether the ticket was handed back with an instruction.
    pub returned: bool,
    /// Follow-up tickets this round created.
    pub created: Vec<String>,
    /// Lines for CHAT, in the order they happened. The caller posts them as the
    /// supervisor; nothing here reaches the local ring on its own.
    pub lines: Vec<String>,
}

/// Carry out one review verdict.
///
/// Order matters and is the reason this is one function:
///
/// 1. Accepting ends the ticket, which is what releases the plan steps that
///    were waiting on it — so it happens before new steps are registered.
/// 2. Handing back is the alternative: a card that does not meet the goal (or
///    work that is stuck) goes back to the *same* session with the reviewer's
///    words, because a fresh ticket would start from nothing. On the ticket's
///    last round there is nothing to hand back *to* — the per-ticket cap is
///    spent, so the report a handback requests would never be judged — and the
///    round settles the card instead, naming what stayed unevidenced in CHAT.
/// 3. Only then are follow-ups planned, and their ids are recorded in the
///    ledger so the next generation has a depth.
///
/// A failed command does not stop the rest: a ticket that cannot be accepted
/// (somebody already ended it) must still not swallow the follow-ups the round
/// planned, and each failure is its own CHAT line.
pub fn apply(
    event: &ReviewEvent,
    reply: &ReviewReply,
    sink: &dyn ReviewSink,
    ledger: &mut ReviewLedger,
) -> ReviewOutcome {
    let mut outcome = ReviewOutcome::default();
    // The verdict is checked against the ticket's own criteria *before* anything
    // is acted on: `accept` is one bit about a whole report, and a ticket may
    // state several requirements. A round that marks one unmet — or that never
    // marked them at all — cannot end the ticket, whatever its `accept` said.
    let check = enforce_acceptance(event, reply);
    // The ticket's last round is the one where a handback has nowhere to go: the
    // ledger spends rounds per ticket, so the report a final handback would ask
    // for would never be judged and the card would sit on the board marked
    // "awaiting review" forever. The round settles on the evidence it has.
    //
    // Settling is not a blank cheque. It only overrides the verdict bit when
    // every one of the ticket's own criteria is marked met: then the card's
    // evidence is what decides, and the model's hesitation would otherwise keep
    // the card open with no round left to look at it again. A criterion that
    // stayed unevidenced, a card with no result (a budget notice), or a ticket
    // with no criteria at all — where the goal is the only judge and the model
    // is the only one who read it — is not settled this way; its doubts go to
    // the person in CHAT instead of into a message nobody will read.
    let last_round = event.is_last_round();
    let settles = last_round
        && !check.budget_exhausted
        && !event.acceptance.is_empty()
        && check.gaps.is_empty();
    let accepts = (check.accept || settles) && event.kind == ReviewKind::Completed;
    let refused_accept = reply.accept && !check.accept;
    if accepts {
        match sink.accept(&event.ticket) {
            Ok(()) => {
                outcome.accepted = true;
                // A title is the person's own sentence and can be 200 characters;
                // pasted into every verdict line it is what turns one CHAT row
                // into four. The summary keeps its room, the title is cut.
                outcome.lines.push(format!(
                    "✓ {} 完成：{}",
                    bounded_display(&event.title, MAX_TITLE_IN_LINE),
                    first_line(&event.card)
                ));
            }
            Err(error) => outcome
                .lines
                .push(format!("▲ {} 完成确认失败：{error}", event.title)),
        }
    } else if last_round {
        // Nothing may be handed back now: the ledger's per-ticket cap is spent,
        // so the requested report would never be judged. The doubt goes to CHAT
        // once, where the person can act on it, and the card stays on the board.
        let doubt = if check.gaps.is_empty() {
            reply.reply.message.trim().to_string()
        } else {
            let shown = check.gaps.join("；");
            if reply.reply.message.trim().is_empty() {
                shown
            } else {
                format!("{}；{shown}", reply.reply.message.trim())
            }
        };
        outcome.lines.extend(check.gap_line());
        outcome.lines.push(format!(
            "▲ {} 已是最后一轮复盘，不再回退：{}",
            event.title,
            bounded(&doubt, 500)
        ));
    } else if refused_accept {
        // The reviewer said the work is done, but the ticket's own criteria are
        // not evidenced. Accepting would end work nobody verified, so the gaps go
        // back to the *same* session as an instruction: the next turn carries the
        // previous report (`card::rework_input`), which is what lets the worker
        // quote evidence it already produced instead of redoing the work. The
        // CHAT line names the first gaps so a person can follow up. The round is
        // not refunded: it reached a verdict, and repeating it would only produce
        // the same one.
        outcome.lines.extend(check.gap_line());
        match sink.send_back(&event.ticket, &check.brief()) {
            Ok(()) => {
                outcome.returned = true;
                outcome.lines.push(format!(
                    "↶ {} 已要求补证据：{}",
                    event.title,
                    check.gaps.len()
                ));
            }
            Err(error) => outcome
                .lines
                .push(format!("▲ {} 补证据未交代：{error}", event.title)),
        }
    } else if check.budget_exhausted || !reply.reply.message.trim().is_empty() {
        // A budget-exhausted card is handed back with the narrowed brief, not
        // the model's words alone: the worker stopped for lack of turns, so
        // re-sending "do it again" would reproduce the same exhausted run. The
        // brief quotes the criteria that remain and forbids replaying finished
        // work; the reviewer's line stays in front so its reasoning survives.
        //
        // The handback happens even when the model wrote no message: a card
        // that only says "ran out of budget" still needs the narrowed
        // instruction, or the ticket sits on the board with nothing to run.
        let instruction = if check.budget_exhausted {
            let message = reply.reply.message.trim();
            if message.is_empty() {
                check.brief()
            } else {
                format!("{message}\n\n{}", check.brief())
            }
        } else {
            reply.reply.message.trim().to_string()
        };
        // A handback becomes the next turn's whole prompt, so anything the goal
        // said about *who* runs it must travel with it. Without this the
        // instruction that follows a refusal is only the reviewer's words, the
        // dispatcher finds no agent named in them, and the retry starts at the
        // top of the ladder — observed live: a ticket the person gave to omp was
        // re-dispatched to codex (which failed for want of an API key) and then
        // back to omp, three rungs for one follow-up.
        let instruction = match aish_supervisor::escalate::delegation_clause(&event.goal) {
            Some((_, clause)) if !instruction.contains(clause) => {
                format!("{clause}\n{instruction}")
            }
            _ => instruction,
        };
        match sink.send_back(&event.ticket, &instruction) {
            Ok(()) => {
                outcome.returned = true;
                let line = if check.budget_exhausted {
                    format!(
                        "↶ {} 轮次预算用尽，已缩小任务：{}",
                        event.title,
                        check.gaps.len()
                    )
                } else {
                    format!(
                        "↶ {} 已交代继续：{}",
                        event.title,
                        first_line(reply.reply.message.trim())
                    )
                };
                outcome.lines.push(line);
            }
            Err(error) => outcome
                .lines
                .push(format!("▲ {} 交代失败：{error}", event.title)),
        }
    }
    // A round that hands the ticket back must not *also* plan the same gaps as
    // new tickets. Observed live: one review answered `↶ 已交代继续` (the same
    // ticket takes the work back) and `→ 新增 1 项后续议程` in the same breath,
    // so every missing sentence spawned a fresh ticket that re-did the same
    // reading. Three levels of that chain ran on one `hello` task.
    //
    // The handback is the assignment: the ticket keeps its history and its
    // report, so quoting the evidence that already exists is cheapest there.
    // Follow-up steps are for work the result *justifies*, not for the gaps the
    // handback just named.
    if !reply.reply.steps.is_empty() && !outcome.returned {
        let goal = if event.goal.trim().is_empty() {
            event.title.clone()
        } else {
            event.goal.clone()
        };
        match sink.plan(&event.thread, &goal, &reply.reply.steps) {
            Ok(ids) => {
                ledger.note_created(&event.ticket, &ids);
                if ids.is_empty() {
                    // Every step already existed: a replayed plan, not a new
                    // one. Saying "created 0" would read as a failure.
                    outcome
                        .lines
                        .push(format!("→ {} 的后续议程已在板上", event.title));
                } else {
                    outcome
                        .lines
                        .push(format!("→ {} 新增 {} 项后续议程", event.title, ids.len()));
                }
                outcome.created = ids;
            }
            Err(error) => outcome
                .lines
                .push(format!("▲ {} 后续议程未提交：{error}", event.title)),
        }
    } else if !reply.reply.steps.is_empty() {
        // The steps were dropped because the same round handed the work back.
        // Saying so keeps a reply's prose from being the only account of what
        // happened: the person sees that the gaps went to the ticket itself
        // rather than to a second worker.
        outcome.lines.push(format!(
            "· {} 的 {} 项后续议程已并入本轮交代（同一工单继续，不另开工单）",
            event.title,
            reply.reply.steps.len()
        ));
    }
    // An autonomous round never manages sessions: the review sink has no
    // command for one, so running it is not possible and dropping it silently
    // would leave a board where the model believes it stopped something. The
    // line says which operations were not run, so a person can do them (or ask
    // the board to) instead of discovering the difference later.
    if !reply.reply.sessions.is_empty() {
        outcome.lines.push(sessions_not_run(&reply.reply.sessions));
    }
    // Anything else the reply asked for and did not get — a periodic task the
    // intent guard refused — is reported for the same reason: a reply's prose
    // must never be the only account of what happened.
    outcome.lines.extend(reply.reply.refused.iter().cloned());
    // The verdict line is only written when a verdict was reached: a replayed
    // round (the ticket was already accepted) or a refused command already has
    // its own `▲` line above, and a verdict there would claim a decision nobody
    // made.
    if outcome.accepted || outcome.returned {
        outcome
            .lines
            .push(reply.verdict_line(event, outcome.accepted));
    }
    if outcome.accepted && !check.criteria.is_empty() {
        // A passing verdict is only auditable if the person can see what each
        // criterion was checked against. Keep each line bounded: this is a
        // receipt for the criteria, not a second copy of the report. Rendering
        // the effective verdicts matters because a saved-report exemption can
        // accept a criterion the reviewer marked unmet.
        for (index, criterion) in check.criteria.iter().enumerate() {
            if !criterion.met {
                continue;
            }
            let evidence = criterion.evidence.trim();
            outcome.lines.push(format!(
                "· 验收 {}/{} ✓ {} — {}",
                index + 1,
                check.criteria.len(),
                bounded_display(criterion.criterion.trim(), 80),
                bounded_display(evidence, 140)
            ));
        }
    }
    // A round that reached no verdict at all — an exception the model did not
    // accept (it cannot) and did not answer, with no steps to follow up and no
    // refusal of its own to report — must still say something. Otherwise the
    // card simply stops being looked at (the ledger spent the event) and the
    // person is left with a stalled ticket and no line explaining it.
    if outcome.lines.is_empty()
        && !outcome.accepted
        && !outcome.returned
        && outcome.created.is_empty()
    {
        outcome.lines.push(format!(
            "▲ {} 的复盘没有结论，卡片留在板上等你处理",
            event.title
        ));
    }
    outcome
}

/// The first line of `text`, bounded, for a one-line CHAT notice.
///
/// Characters, not bytes: a Chinese verdict line cut at 120 bytes would be 40
/// characters, which is not what "one line" means to the person reading it.
fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    let mut clipped: String = line.chars().take(120).collect();
    if line.chars().count() > 120 {
        clipped.push('…');
    }
    clipped
}

/// One line naming the session operations a review asked for and did not run.
///
/// A review round answers in the conversational shape, and the conversational
/// shape has `sessions`. Refusing the reply over it would throw away a verdict
/// that is otherwise valid, so the operations are dropped **loudly**: the line
/// names which verbs were ignored, so a person can repeat them from the board,
/// where every operation has a key.
///
/// A `delete` gets its own clause rather than sharing the list: it is the one
/// operation nothing undoes, and an autonomous round that tried it must read as
/// "nothing was removed" without the person having to reason from the verb
/// names.
fn sessions_not_run(batch: &aish_supervisor::hub::SessionBatch) -> String {
    if let Some(refusal) = &batch.refusal {
        return crate::board_brain::session_refusal_line(refusal);
    }
    let verbs: Vec<&str> = batch.actions.iter().map(|action| action.verb()).collect();
    let line = format!("▲ 复盘轮不执行会话操作，已忽略：{}", verbs.join(", "));
    if verbs.contains(&"delete") {
        return format!("{line}；没有删除任何会话");
    }
    line
}

/// The in-process sink: the supervisor's own commands.
///
/// Exists so a test can drive [`apply`] against the real state machine — real
/// ticket ids, real dependency release, real idempotence — instead of a stub
/// that agrees with whatever the test asserted.
impl ReviewSink for aish_supervisor::Supervisor {
    fn accept(&self, ticket: &str) -> Result<(), String> {
        // Fully qualified: the inherent method is what does the work, and naming
        // it keeps this impl's signature free to change without silently
        // recursing into itself.
        aish_supervisor::Supervisor::accept(self, ticket).map_err(|refusal| refusal.to_string())
    }

    fn send_back(&self, ticket: &str, text: &str) -> Result<(), String> {
        aish_supervisor::Supervisor::say(self, ticket, text).map_err(|refusal| refusal.to_string())
    }

    fn plan(&self, thread: &str, goal: &str, steps: &[PlanStep]) -> Result<Vec<String>, String> {
        let thread = aish_supervisor::domain::ThreadKey(thread.to_owned());
        Ok(aish_supervisor::Supervisor::accept_plan(
            self, &thread, goal, steps,
        ))
    }
}

/// Name of the control-plane tool the reviewer calls.
pub(crate) const REVIEW_TOOL: &str = "review_reply";

/// The review control-plane tool: one verdict object, the same fields the JSON
/// fallback accepts. `sessions` is deliberately absent — an autonomous review
/// manages no sessions, and the schema is the first place to say so.
pub(crate) fn review_tool() -> ToolSpec {
    let step = serde_json::json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "description": "Stable short id, unique in this reply."},
            "title": {"type": "string", "description": "One line shown on the board."},
            "prompt": {"type": "string", "description": "Self-contained worker instructions."},
            "depends_on": {"type": "array", "items": {"type": "string"}, "description": "Step ids in this same reply."},
            "priority": {"type": "integer", "minimum": 0, "maximum": 255},
            "acceptance": {"type": "array", "items": {"type": "string"}, "description": "Verifiable outcomes; each must be evidenced by the result card or a saved artifact."}
        },
        "required": ["id", "title", "prompt"]
    });
    let parameters = serde_json::json!({
        "type": "object",
        "properties": {
            "message": {"type": "string", "description": "One or two sentences of verdict; may be empty when accepting."},
            "accept": {"type": "boolean", "description": "True only when the report evidences the goal and every criterion."},
            "acceptance": {
                "type": "array",
                "maxItems": MAX_CRITERIA,
                "items": {
                    "type": "object",
                    "properties": {
                        "criterion": {"type": "string", "description": "The ticket's criterion, quoted verbatim."},
                        "met": {"type": "boolean"},
                        "evidence": {"type": "string", "description": "Concrete report evidence for this criterion."}
                    },
                    "required": ["criterion", "met"]
                }
            },
            "steps": {"type": "array", "maxItems": MAX_STEPS, "items": step}
        },
        "required": ["accept"]
    });
    ToolSpec {
        r#type: "function".into(),
        function: FunctionSpec {
            name: REVIEW_TOOL.into(),
            description: "Submit the single review verdict for this round. Call it once per review; do not also write the decision as prose.".into(),
            parameters,
        },
    }
}

/// Whether an error means the provider rejected the tool declaration, so the
/// same conversation can be retried with the JSON fallback.
///
/// Local copy of `board_brain::is_tool_rejection`, which is private to that
/// module. The rule is identical: a 400/422-shaped refusal that names tools.
fn is_tool_rejection(error: &str) -> bool {
    let text = error.to_ascii_lowercase();
    let bad_request = text.contains("400")
        || text.contains("422")
        || text.contains("bad request")
        || text.contains("invalid request");
    bad_request
        && (text.contains("tool")
            || text.contains("function")
            || text.contains("unknown field")
            || text.contains("additional properties"))
}

/// The assistant turn that asked for a tool, replayed before its result.
fn assistant_tool_message(call: &ToolCall) -> ChatMessage {
    ChatMessage {
        role: "assistant".into(),
        content: None,
        tool_calls: Some(vec![call.clone()]),
        tool_call_id: None,
        name: None,
        reasoning_content: None,
        cache_control: None,
    }
}

/// A structured tool error the model can repair against in the same round.
fn tool_error_message(call: &ToolCall, error: &str) -> ChatMessage {
    ChatMessage::tool_result(
        call.id.clone(),
        serde_json::json!({"ok": false, "error": error}).to_string(),
    )
}

/// Run one review round.
///
/// `history` is [`crate::board_brain::Conversation::history_messages`] taken
/// before the round's own line is recorded, so each turn keeps its speaker and
/// a compressed summary arrives as a versioned system message. The worker's
/// execution is not part of that history: the only material about the ticket is
/// `event.card`, and the only material about other work is the bounded result
/// card each [`aish_supervisor::hub::HubSession`] carries.
pub async fn review(
    base: &LlmSession,
    event: &ReviewEvent,
    history: &[ChatMessage],
    view: &View,
    watches: &[WatchItem],
    sessions: &[aish_supervisor::hub::HubSession],
    memory: &str,
) -> Result<ReviewReply, String> {
    let session = base.create_subsession();
    // A reviewer with tools would be a second worker nobody approved. The only
    // spec this round passes is the per-call control-plane verdict tool.
    if !session.tool_specs().is_empty() {
        return Err("review session unexpectedly has tools".into());
    }
    let mut messages = review_messages(event, history, view, watches, sessions, memory);
    let tool = review_tool();
    let mut with_tools = true;
    let mut tool_fallback_used = false;
    let mut repairs = 0usize;

    loop {
        let tools = if with_tools {
            Some(std::slice::from_ref(&tool) as &[ToolSpec])
        } else {
            None
        };
        let turn = match one_shot(&session, &messages, tools).await {
            Ok(turn) => turn,
            Err(error) if with_tools && !tool_fallback_used && is_tool_rejection(&error) => {
                tracing::warn!(%error, "review provider rejected tools; retrying with the JSON fallback");
                with_tools = false;
                tool_fallback_used = true;
                continue;
            }
            Err(error) => return Err(error),
        };

        let Some(call) = turn
            .tool_calls
            .iter()
            .find(|call| call.name == REVIEW_TOOL)
            .cloned()
        else {
            // No tool call is the legacy protocol: `parse_review` accepts one
            // JSON object or a `json` fence and refuses prose as a decision.
            return parse_review(&turn.text.unwrap_or_default());
        };

        let arguments_are_object = serde_json::from_str::<serde_json::Value>(&call.arguments)
            .ok()
            .is_some_and(|value| value.is_object());
        if !arguments_are_object {
            let error = "review tool arguments must be one JSON object with the verdict fields";
            if repairs < 1 {
                repairs += 1;
                messages.push(assistant_tool_message(&call));
                messages.push(tool_error_message(&call, error));
                continue;
            }
            return Err(error.into());
        }

        match parse_review(&call.arguments) {
            Ok(reply) => return Ok(reply),
            Err(error) if repairs < 1 => {
                tracing::warn!(%error, "review tool reply rejected; asking for a repair");
                repairs += 1;
                messages.push(assistant_tool_message(&call));
                messages.push(tool_error_message(&call, &error));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Validate one review reply.
///
/// The body is [`parse_reply`](crate::board_brain::parse_reply)'s job — one
/// validator, one set of limits, shared with the conversational path — and this
/// function only adds the one field a review has and a chat turn does not:
/// `accept`. It is read leniently (absent means "not accepted"), because the
/// safe direction for finished work is to leave the card on the board.
///
/// `accept = true` is what lets a terse verdict through: a round that decides
/// the work is done and says nothing else has still answered the question it was
/// asked, while a round with no verdict, no words and no steps has answered
/// nothing and stays an error.
///
/// Unlike a conversational turn, a review may **not** answer in prose: its
/// answer is a decision (`accept`), and prose carries none. Accepting on a
/// sentence would end a ticket nobody judged, and handing back on one would
/// invent an instruction the model never gave, so a body-less reply is refused
/// here rather than read as "not accepted".
pub fn parse_review(raw: &str) -> Result<ReviewReply, String> {
    let Some(body) = crate::board_brain::response_json_body(raw)? else {
        // No object at all. Unlike a conversational turn, a review may not
        // answer in prose — its answer is a decision, and a sentence carries
        // none — but a sentence that *wraps* an action is a different defect
        // and gets the conversational path's diagnostic: the model promised
        // structure and buried it, so the fix is the same one the chat path
        // names ("as the whole reply or inside one ```json block").
        if crate::board_brain::embeds_action(raw) {
            return Err(
                "supervisor response embeds a JSON action outside a json fence; return it as the whole reply or inside one ```json block, or send words only"
                    .into(),
            );
        }
        return Err("supervisor review reply has no JSON object".into());
    };
    #[derive(serde::Deserialize)]
    struct Verdict {
        #[serde(default)]
        accept: bool,
        /// One entry per acceptance criterion, in the ticket's order.
        ///
        /// Read leniently: an older model that does not send it produces an
        /// empty list, and [`enforce_acceptance`] then refuses to accept a
        /// ticket that listed criteria. Refusing loudly beats accepting on a
        /// guess, and it is the same direction the `accept` field defaults to.
        #[serde(default)]
        acceptance: Vec<serde_json::Value>,
    }
    // A body that was found (a bare object or a `json` fence) has promised to be
    // JSON, so a malformed one is an error here rather than something the
    // conversational path could accept as prose: "not accepted, and here is the
    // instruction" would hand a sentence the model never judged to the worker.
    // An *absent* `accept` is still the lenient read (`false`), which is what
    // keeps a card on the board.
    let verdict: Verdict = serde_json::from_str(body).map_err(|err| {
        format!(
            "invalid supervisor review object at line {}, column {}",
            err.line(),
            err.column()
        )
    })?;
    let accept = verdict.accept;
    let criteria = read_criteria(&verdict.acceptance)?;
    let reply = crate::board_brain::parse_reply_allowing(body, accept)?;
    Ok(ReviewReply {
        accept,
        reply,
        criteria,
    })
}

/// Read the per-criterion verdicts of a review reply.
///
/// The accepted shapes are one object per entry
/// (`{"criterion":"…","met":true,"evidence":"…"}`) or a bare `true`/`false`
/// paired with the ticket's own order (a model that only had to answer yes/no).
/// Anything else is a review that cannot be checked, which the caller treats as
/// a refusal to accept rather than as a pass.
fn read_criteria(values: &[serde_json::Value]) -> Result<Vec<CriterionVerdict>, String> {
    let mut out = Vec::with_capacity(values.len());
    for value in values.iter().take(MAX_CRITERIA) {
        match value {
            serde_json::Value::Bool(met) => out.push(CriterionVerdict {
                criterion: String::new(),
                met: *met,
                evidence: String::new(),
            }),
            serde_json::Value::Object(map) => {
                let text = |key: &str| {
                    map.get(key)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                };
                out.push(CriterionVerdict {
                    criterion: bounded(text("criterion"), 500).to_string(),
                    met: map
                        .get("met")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                    evidence: bounded(text("evidence"), 400).to_string(),
                });
            }
            other => {
                return Err(format!(
                    "supervisor review criterion is neither an object nor a boolean: {other}"
                ))
            }
        }
    }
    Ok(out)
}

/// Refuse an acceptance the criteria do not support.
///
/// The model's `accept` is one bit about a whole report, while the ticket's
/// contract may be a list. This is the join between them, and it is the only
/// place that decides a ticket may end:
///
/// * no criteria listed → the round's verdict stands, judged against the goal;
/// * criteria listed and none of them marked → the verdict cannot be checked,
///   so it does not end the ticket;
/// * criteria listed and any one unmet, unaccounted for, or marking a different
///   text than the ticket stated → not accepted, whatever `accept` said.
///
/// The criterion text is compared against the ticket's own, so a reviewer cannot
/// pass by answering a question it invented. A mismatch is reported rather than
/// silently repaired: the person reading CHAT should see that the check itself
/// was unsound.
pub fn enforce_acceptance(event: &ReviewEvent, reply: &ReviewReply) -> AcceptanceCheck {
    let budget_exhausted = event.card_is_budget_notice();
    // A turn-budget notice cannot complete a ticket: the worker stopped
    // mid-task. It may still have left a retained result body (when the summary
    // `detail` carries the notice), so the reviewer's per-criterion verdicts are
    // evaluated normally below and only the final acceptance bit is forced
    // false. A missing judgement or an unevidenced item still produces the
    // narrowed handback list.
    if event.acceptance.is_empty() {
        if budget_exhausted {
            let gaps = vec![format!("完成工单目标：{}", event.goal.trim())];
            return AcceptanceCheck {
                accept: false,
                gaps,
                budget_exhausted,
                criteria: reply.criteria.clone(),
            };
        }
        return AcceptanceCheck {
            accept: reply.accept,
            gaps: Vec::new(),
            budget_exhausted,
            criteria: reply.criteria.clone(),
        };
    }
    if reply.criteria.is_empty() {
        if budget_exhausted {
            let gaps = event
                .acceptance
                .iter()
                .enumerate()
                .map(|(index, item)| format!("第 {} 项：{}", index + 1, item.trim()))
                .collect();
            let criteria = event
                .acceptance
                .iter()
                .map(|item| CriterionVerdict {
                    criterion: item.clone(),
                    met: false,
                    evidence: "轮次预算用尽，未产出结果".to_string(),
                })
                .collect();
            return AcceptanceCheck {
                accept: false,
                gaps,
                budget_exhausted,
                criteria,
            };
        }
        return AcceptanceCheck {
            accept: false,
            gaps: vec![format!(
                "复盘没有逐条核对 {} 项验收标准",
                event.acceptance.len()
            )],
            budget_exhausted,
            criteria: event
                .acceptance
                .iter()
                .map(|item| CriterionVerdict {
                    criterion: item.clone(),
                    met: false,
                    evidence: "复盘没有逐条核对".to_string(),
                })
                .collect(),
        };
    }
    let mut gaps = Vec::new();
    let mut effective = Vec::with_capacity(event.acceptance.len());
    let mut all_met = true;
    // The ticket's list is the contract: verdicts for criteria it never
    // listed are the reviewer rewriting the acceptance, so they refuse the
    // close just like a paraphrased criterion does.
    if reply.criteria.len() > event.acceptance.len() {
        all_met = false;
        gaps.push(format!(
            "复盘核对了 {} 项，工单只列了 {} 项验收标准",
            reply.criteria.len(),
            event.acceptance.len()
        ));
    }
    for (index, expected) in event.acceptance.iter().enumerate() {
        let Some(judged) = reply.criteria.get(index) else {
            all_met = false;
            gaps.push(format!("第 {} 项未核对：{}", index + 1, expected.trim()));
            effective.push(CriterionVerdict {
                criterion: expected.clone(),
                met: false,
                evidence: "未核对".to_string(),
            });
            continue;
        };
        let stated = judged.criterion.trim();
        // An empty text is the boolean shape: position alone matched it to the
        // criterion, which is the only reading that keeps order meaningful.
        if !stated.is_empty() && !same_criterion(stated, expected) {
            all_met = false;
            gaps.push(format!(
                "第 {} 项核对的是另一条：{}（应为 {}）",
                index + 1,
                stated,
                expected.trim()
            ));
            effective.push(CriterionVerdict {
                criterion: expected.clone(),
                met: false,
                evidence: format!("核对的是另一条：{stated}"),
            });
            continue;
        }
        let evidence = judged.evidence.trim();
        // A criterion that asks for the report's full text can never be met
        // by the card the reviewer receives: the card is a bounded summary
        // on purpose, so demanding raw text inline would make the criterion
        // permanently unmet and hand the identical task back forever. The
        // evidence therefore lives where the worker put it — a saved report
        // file inside the ticket's work directory — and a path plus the
        // decisive lines in the card is the whole of what the criterion
        // asked for. The saved-report check applies before honoring either
        // value of the reviewer's bit: a positive verdict without a confirmed
        // receipt is still unsupported, and a negative verdict overruled by a
        // real saved report is accepted.
        //
        // The exemption is unconditional, not a concession for a cut card:
        // a short card is exactly where a reviewer has the least to judge
        // from, and the card's length was never evidence about the work.
        if wants_full_text(expected) {
            let saved =
                saved_report_finding(&event.card, &event.write_receipts, event.workdir.as_deref());
            match saved.state {
                SavedReport::PathAndLines => {
                    let note = format!("已接受落盘报告：{}", saved.describe());
                    let evidence = if evidence.is_empty() {
                        note
                    } else if evidence.contains("已接受落盘报告") {
                        evidence.to_string()
                    } else {
                        format!("{note}（{evidence}）")
                    };
                    effective.push(CriterionVerdict {
                        criterion: expected.clone(),
                        met: true,
                        evidence,
                    });
                    continue;
                }
                SavedReport::PathOnly => {
                    all_met = false;
                    gaps.push(format!(
                        "第 {} 项要求完整原文：报告给了落盘路径但没给关键行（在路径旁写出决定性的那几行即可）：{}",
                        index + 1,
                        expected.trim()
                    ));
                    effective.push(CriterionVerdict {
                        criterion: expected.clone(),
                        met: false,
                        evidence: evidence.to_string(),
                    });
                    continue;
                }
                SavedReport::None => {
                    all_met = false;
                    gaps.push(format!(
                        "第 {} 项要求完整原文：报告被截断，且未给出落盘路径（work 目录内 report.md 或 report.txt）与关键行：{}",
                        index + 1,
                        expected.trim()
                    ));
                    effective.push(CriterionVerdict {
                        criterion: expected.clone(),
                        met: false,
                        evidence: evidence.to_string(),
                    });
                    continue;
                }
            }
        }
        if judged.met {
            effective.push(CriterionVerdict {
                criterion: expected.clone(),
                met: true,
                evidence: evidence.to_string(),
            });
            continue;
        }
        all_met = false;
        gaps.push(if evidence.is_empty() {
            format!("第 {} 项未通过：{}", index + 1, expected.trim())
        } else {
            format!(
                "第 {} 项未通过：{}（{evidence}）",
                index + 1,
                expected.trim()
            )
        });
        effective.push(CriterionVerdict {
            criterion: expected.clone(),
            met: false,
            evidence: evidence.to_string(),
        });
    }
    // Verdicts for criteria the ticket never listed cannot be part of a valid
    // acceptance, but keep them in the effective list so a receipt never hides
    // a judge's answer about work outside the contract.
    for judged in reply.criteria.iter().skip(event.acceptance.len()) {
        effective.push(CriterionVerdict {
            criterion: judged.criterion.trim().to_string(),
            met: false,
            evidence: judged.evidence.trim().to_string(),
        });
    }
    let mut accept = reply.accept && all_met;
    if budget_exhausted {
        accept = false;
        // The retained body may evidence every listed criterion, but the worker
        // still ran out of budget: keep a goal gap so the card stays open and
        // the handback has a meaningful instruction instead of an empty list.
        if gaps.is_empty() {
            gaps.push(format!(
                "轮次预算用尽，尚未完成工单目标：{}",
                event.goal.trim()
            ));
        }
    }
    AcceptanceCheck {
        accept,
        gaps,
        budget_exhausted,
        criteria: effective,
    }
}

/// Whether a criterion asks for a report's full text rather than a result.
///
/// Three shapes occur in practice: an English criterion ("full command output
/// inline"), a Chinese one ("完整原文"), and a paraphrase of either. Matching
/// on the words the request is made of keeps the rule declarative — a report
/// that names a saved file is only excused when the criterion really did ask
/// for text nobody could fit in a bounded card.
fn wants_full_text(criterion: &str) -> bool {
    let lowered = criterion.to_lowercase();
    // Deliberately not a bare "inline": a criterion about an inline comment or
    // an inline constant is a code property, not a request for a whole report,
    // and excusing it would accept work nobody evidenced.
    const MARKERS: [&str; 12] = [
        "full output",
        "full text",
        "full command output",
        "entire output",
        "complete output",
        "output inline",
        "text inline",
        "verbatim",
        "完整原文",
        "完整输出",
        "完整日志",
        "全文",
    ];
    MARKERS.iter().any(|marker| lowered.contains(marker))
}

/// What a report says about the file it saved its full output to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SavedReport {
    /// The report names the file and quotes the decisive lines beside it.
    PathAndLines,
    /// The report names the file but quotes nothing from it.
    PathOnly,
    /// The report names no saved file at all.
    None,
}

/// Byte offset of `needle` in `haystack`, compared after lowercasing, without
/// ever indexing the original with an offset taken from a lowered copy.
///
/// `to_lowercase` can change a character's UTF-8 length (U+212A KELVIN SIGN is
/// three bytes and lowercases to a one-byte `k`), so a byte offset found in the
/// lowered string is not a valid boundary in the original and slicing there
/// panics. This walks the original by characters instead and folds only a
/// needle-length window at a time; the returned offset is always a char
/// boundary of `haystack`.
fn find_folded(haystack: &str, needle: &str) -> Option<usize> {
    let width = needle.chars().count();
    haystack.char_indices().find_map(|(index, _)| {
        haystack[index..]
            .chars()
            .take(width)
            .flat_map(char::to_lowercase)
            .eq(needle.chars())
            .then_some(index)
    })
}

/// Read the saved-report evidence out of a card and its tool receipts.
///
/// The convention is `report.md` / `report.txt` under the ticket's own work
/// directory (`Supervisor::ticket_dir`), and the rework brief tells the worker
/// to write it there (`card::rework_input`). A review cannot stat the file — a
/// round has no tools — so both the artifact receipt from the worker's tools
/// and the card's own text are checked: a report that merely mentions the name
/// in prose has not proven the file was written.
///
/// "Decisive lines" are the report's own words next to the path: any non-empty
/// content after the name on the same line or on the line immediately after a
/// bare path line. A bare path with nothing after it is
/// [`SavedReport::PathOnly`] — the file exists, but the card still does not say
/// what it proves.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SavedReportFinding {
    state: SavedReport,
    /// The artifact path the worker's tools wrote, when one matched.
    path: String,
    /// The decisive line beside the path in the card, when one was found.
    line: String,
}

impl SavedReportFinding {
    /// One bounded piece of evidence naming the saved report.
    fn describe(&self) -> String {
        let path = self.path.trim();
        let line = self.line.trim();
        if path.is_empty() {
            line.to_string()
        } else if line.is_empty() {
            path.to_string()
        } else {
            format!("{path} — {line}")
        }
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut depth = 0usize;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if depth > 0 {
                    out.pop();
                    depth = depth.saturating_sub(1);
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                out.push(component.as_os_str());
            }
            Component::Normal(part) => {
                out.push(part);
                depth += 1;
            }
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Resolve a path token lexically against `base` when it is relative.
///
/// No filesystem probes are made: a review has no tools, and `.`/`..` still have
/// to normalize so two spellings of the same path compare equal.
fn lexical_path(text: &str, base: Option<&Path>) -> PathBuf {
    let normalized = if text.contains('\\') {
        text.replace('\\', "/")
    } else {
        text.to_string()
    };
    let path = Path::new(&normalized);
    let joined = match base {
        Some(base) if path.is_relative() => base.join(path),
        _ => path.to_path_buf(),
    };
    normalize_lexical(&joined)
}

fn is_token_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '"' | '\''
                | '`'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '<'
                | '>'
                | ':'
                | ','
                | ';'
                | '='
                | '|'
                | '→'
                | '—'
                | '–'
                | '：'
                | '，'
                | '；'
                | '。'
                | '（'
                | '）'
                | '、'
        )
}

/// The path token containing the occurrence of a report name.
fn path_token_around(card: &str, start: usize, end: usize) -> &str {
    let mut token_start = start;
    for (index, ch) in card[..start].char_indices().rev() {
        if is_token_delimiter(ch) {
            break;
        }
        token_start = index;
    }
    let mut token_end = end;
    for (offset, ch) in card[end..].char_indices() {
        if is_token_delimiter(ch) {
            break;
        }
        token_end = end + offset + ch.len_utf8();
    }
    card[token_start..token_end].trim_end_matches(|ch: char| {
        matches!(
            ch,
            '.' | ',' | ';' | ':' | '!' | '?' | '。' | '，' | '；' | '：' | '！' | '？'
        )
    })
}

/// Trim the separators around a line of card text, preserving path starts such
/// as `/`, `./` and `~/`.
fn trim_evidence(text: &str) -> &str {
    let text = text.trim_start_matches(|ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                ':' | '：'
                    | ','
                    | '，'
                    | ';'
                    | '；'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '<'
                    | '>'
                    | '"'
                    | '\''
                    | '`'
                    | '|'
                    | '、'
            )
    });
    text.trim_end_matches(|ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                ':' | '：'
                    | ','
                    | '，'
                    | ';'
                    | '；'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '<'
                    | '>'
                    | '"'
                    | '\''
                    | '`'
                    | '|'
                    | '、'
                    | '。'
                    | '.'
                    | '!'
                    | '?'
                    | '！'
                    | '？'
            )
    })
}

/// Whether a line of text is only a path/filename reference rather than a
/// decisive result. A second mention of the report file must not be counted as
/// the quoted result line.
fn looks_like_path_only(text: &str) -> bool {
    let trimmed = trim_evidence(text);
    if trimmed.is_empty() {
        return false;
    }
    let mut tokens = trimmed.split_whitespace();
    let Some(token) = tokens.next() else {
        return false;
    };
    if tokens.next().is_some() {
        return false;
    }
    let lowered = token.to_lowercase();
    token.contains('/')
        || token.contains('\\')
        || lowered.starts_with("./")
        || lowered.starts_with("../")
        || lowered.starts_with('~')
        || lowered.ends_with("report.md")
        || lowered.ends_with("report.txt")
}

fn saved_report_finding(
    card: &str,
    write_receipts: &[String],
    workdir: Option<&str>,
) -> SavedReportFinding {
    const NAMES: [&str; 2] = ["report.md", "report.txt"];
    let workdir_path = workdir
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
        .map(|dir| lexical_path(dir, None));
    // A saved report is a file the worker's tools successfully wrote, and the
    // ticket workdir (when known) confines it. Display artifacts may include
    // reads or failed writes and are deliberately not consulted here.
    let mut receipts: Vec<(PathBuf, String)> = Vec::new();
    for raw in write_receipts {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let resolved = lexical_path(raw, workdir_path.as_deref());
        if let Some(dir) = &workdir_path {
            if !resolved.starts_with(dir) {
                continue;
            }
        }
        let Some(name) = resolved
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        if !NAMES.iter().any(|wanted| name.eq_ignore_ascii_case(wanted)) {
            continue;
        }
        receipts.push((resolved, name));
    }
    if receipts.is_empty() {
        return SavedReportFinding {
            state: SavedReport::None,
            path: String::new(),
            line: String::new(),
        };
    }
    let first_path = receipts[0].0.to_string_lossy().into_owned();
    let mut mentioned_without_lines = false;
    let mut identity_mismatch = false;
    let mut candidate: Option<(String, String)> = None;
    for name in NAMES {
        let mut search_from = 0usize;
        while let Some(found) = find_folded(&card[search_from..], name) {
            let start = search_from + found;
            let before = card[..start].chars().next_back();
            let after = &card[start + name.len()..];
            let after_first = after.chars().next();
            let standalone = !before
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
                && !after_first
                    .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
            if !standalone {
                search_from = start + name.len();
                continue;
            }
            let token = path_token_around(card, start, start + name.len());
            let lower_token = token.to_lowercase();
            let path_like = token.contains('/')
                || token.contains('\\')
                || lower_token.starts_with("./")
                || lower_token.starts_with("../")
                || lower_token.starts_with('~');
            let matched = if path_like {
                let resolved = lexical_path(token, workdir_path.as_deref());
                receipts.iter().position(|(path, _)| *path == resolved)
            } else {
                // A bare mention may be adjacent to non-ASCII prose (for
                // example a Kelvin sign before the filename); only ASCII
                // characters can form a different filename prefix here.
                let bare = token.trim_matches(|ch: char| !ch.is_ascii());
                receipts
                    .iter()
                    .position(|(_, basename)| basename.eq_ignore_ascii_case(bare))
            };
            let Some(matched_index) = matched else {
                if path_like {
                    identity_mismatch = true;
                }
                search_from = start + name.len();
                continue;
            };
            let matched_path = receipts[matched_index].0.to_string_lossy().into_owned();
            // Decisive lines live beside the path: a result on the same line,
            // or on the line immediately after a bare/path-only line.
            let (same_line, rest) = after.split_once('\n').unwrap_or((after, ""));
            let same_stripped = trim_evidence(same_line);
            let same_decisive = !same_stripped.is_empty() && !looks_like_path_only(same_line);
            let next_line = rest.lines().next().unwrap_or("");
            let next_stripped = trim_evidence(next_line);
            let next_decisive = !next_stripped.is_empty() && !looks_like_path_only(next_line);
            if same_decisive || next_decisive {
                if candidate.is_none() {
                    let raw = if same_decisive { same_line } else { next_line };
                    candidate = Some((matched_path, trim_evidence(raw).to_string()));
                }
            } else {
                mentioned_without_lines = true;
            }
            search_from = start + name.len();
        }
    }
    if identity_mismatch {
        return SavedReportFinding {
            state: SavedReport::None,
            path: String::new(),
            line: String::new(),
        };
    }
    if let Some((path, line)) = candidate {
        return SavedReportFinding {
            state: SavedReport::PathAndLines,
            path,
            line,
        };
    }
    SavedReportFinding {
        state: if mentioned_without_lines {
            SavedReport::PathOnly
        } else {
            SavedReport::None
        },
        path: first_path,
        line: String::new(),
    }
}

/// Whether a reviewer's restatement means the ticket's own criterion.
///
/// Compared after collapsing whitespace and ignoring a trailing full stop: a
/// model that copies a criterion usually adds nothing, and refusing an acceptance
/// over a period would train the person to ignore the refusal. Anything looser
/// (a paraphrase, a prefix) would let a reviewer pass itself.
fn same_criterion(stated: &str, expected: &str) -> bool {
    fn normalise(text: &str) -> String {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .trim_end_matches(['.', '。', ';', '；'])
            .to_lowercase()
    }
    normalise(stated) == normalise(expected)
}

/// The outcome of checking a verdict against the ticket's criteria.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptanceCheck {
    /// Whether the verdict may end the ticket.
    pub accept: bool,
    /// Why it may not, one sentence per criterion, in the ticket's order.
    pub gaps: Vec<String>,
    /// Whether the card being judged was a turn-budget notice rather than a
    /// result.
    ///
    /// A budget-exhausted card has no evidence for any criterion, so the
    /// handback must narrow the task instead of re-sending it: see
    /// [`Self::brief`].
    pub budget_exhausted: bool,
    /// Effective verdicts for the ticket's criteria, in order.
    ///
    /// A criterion the reviewer marked unmet can still be met here when the
    /// saved-report exemption applies; the receipt must show that effective
    /// status rather than the reviewer's raw bit.
    pub criteria: Vec<CriterionVerdict>,
}

impl AcceptanceCheck {
    /// The instruction a worker gets when its report does not evidence the
    /// ticket's criteria.
    ///
    /// Plain text, no CHAT glyph: it becomes a `say` input, and the next turn
    /// carries the previous report (`card::rework_input`), so the cheapest fix
    /// — quoting the evidence that already exists — is available without
    /// re-running anything. It names the criteria by their own words, so the
    /// worker is asked for exactly what the ticket asked for.
    ///
    /// A **budget-exhausted** card is the one case where "re-run it" is the
    /// wrong instruction: the worker stopped because it had no turns left, not
    /// because the work was wrong, so the brief narrows the task to the
    /// criteria that remain and forbids replaying the whole ticket.
    pub fn brief(&self) -> String {
        if self.budget_exhausted {
            return format!(
                "上一轮用尽了轮次预算，任务未完成。不要从头重做，也不要重跑已完成的部分：只补下面这些尚未满足的验收标准，产出最小证据即可（引用已有结果，必要时只跑一次缺失的检查）：\n{}",
                self.gaps
                    .iter()
                    .map(|gap| format!("- {gap}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
        format!(
            "复核未通过，报告缺以下证据。证据已在报告或已触及文件里时，只补报告；只有结果缺失、可能过期或被要求重验时才重新执行：\n{}",
            self.gaps
                .iter()
                .map(|gap| format!("- {gap}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    }

    /// One bounded CHAT line naming what is missing.
    ///
    /// The first few gaps are shown and the rest counted: a card with sixteen
    /// unmet criteria would otherwise push everything else out of CHAT, and the
    /// person only needs to know it failed and on what to start.
    pub fn gap_line(&self) -> Option<String> {
        if self.gaps.is_empty() {
            return None;
        }
        const SHOWN: usize = 3;
        let mut text = self
            .gaps
            .iter()
            .take(SHOWN)
            .cloned()
            .collect::<Vec<_>>()
            .join("；");
        if self.gaps.len() > SHOWN {
            text.push_str(&format!("；另 {} 项", self.gaps.len() - SHOWN));
        }
        Some(format!("▲ 验收未逐条通过：{}", bounded(&text, 500)))
    }
}

/// The conversation one review round sends.
///
/// Role separation is the point: the system prompt, then the dialogue exactly
/// as [`crate::board_brain::Conversation::history_messages`] produced it (its
/// rolling summary is a versioned system message, its turns are `user`/
/// `assistant`), then one final user turn whose two text blocks keep the
/// volatile `<state>` snapshot and the immutable `<review>` packet apart.
fn review_messages(
    event: &ReviewEvent,
    history: &[ChatMessage],
    view: &View,
    watches: &[WatchItem],
    sessions: &[aish_supervisor::hub::HubSession],
    memory: &str,
) -> Vec<ChatMessage> {
    let mut messages = Vec::with_capacity(history.len() + 2);
    messages.push(ChatMessage::system(REVIEW_SYSTEM));
    messages.extend_from_slice(history);
    let state = review_state(view, watches, sessions, memory);
    messages.push(ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::Blocks(vec![
            ContentBlock::Text {
                text: format!("<state>\n{state}\n</state>"),
            },
            ContentBlock::Text {
                text: format!("<review>\n{}\n</review>", review_packet(event)),
            },
        ])),
        tool_calls: None,
        tool_call_id: None,
        name: None,
        reasoning_content: None,
        cache_control: None,
    });
    messages
}

/// The per-turn live state: durable memory, the Agenda, the sessions and the
/// monitors, each under its own budget.
///
/// Degradation is deliberate and ordered: monitors are read-only context, then
/// the session list (which a review can only manage through the conversational
/// path anyway), then the Agenda rows lose their detail. Memory and the review
/// packet are never dropped — the packet is the question being answered.
fn review_state(
    view: &View,
    watches: &[WatchItem],
    sessions: &[aish_supervisor::hub::HubSession],
    memory: &str,
) -> String {
    let memory_body = crate::board_brain::memory_section(memory);
    let agenda_body = format!("Agenda and result summaries:\n{}", agenda(view));
    let sessions_body = format!(
        "Sessions (id, lifecycle, result card):\n{}",
        session_list(sessions)
    );
    let monitors_body = format!("Active monitors:\n{}", monitor_list(watches));
    degrade_review_state(view, memory_body, agenda_body, sessions_body, monitors_body)
}

/// Assemble the state blocks, dropping the least decision-relevant section
/// first until the whole block fits [`MAX_STATE`].
fn degrade_review_state(
    view: &View,
    memory_body: String,
    mut agenda_body: String,
    mut sessions_body: String,
    mut monitors_body: String,
) -> String {
    let mut total =
        memory_body.len() + agenda_body.len() + sessions_body.len() + monitors_body.len();

    if total > MAX_STATE {
        tracing::warn!(
            section = "monitors",
            dropped_bytes = monitors_body.len(),
            "review state section dropped to fit the prompt budget"
        );
        total = total.saturating_sub(monitors_body.len());
        monitors_body.clear();
    }
    if total > MAX_STATE {
        tracing::warn!(
            section = "sessions",
            dropped_bytes = sessions_body.len(),
            "review state section dropped to fit the prompt budget"
        );
        total = total.saturating_sub(sessions_body.len());
        sessions_body.clear();
    }
    if total > MAX_STATE {
        let brief = agenda_brief(view);
        if brief.len() < agenda_body.len() {
            tracing::warn!(
                section = "agenda detail",
                dropped_bytes = agenda_body.len() - brief.len(),
                "review state section dropped to fit the prompt budget"
            );
            agenda_body = brief;
        }
    }

    let mut out = String::new();
    for body in [&memory_body, &agenda_body, &sessions_body, &monitors_body] {
        if body.trim().is_empty() {
            continue;
        }
        out.push_str(body);
        if !body.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// The Agenda without result details, used only after the state overflows.
fn agenda_brief(view: &View) -> String {
    let mut out = String::from("Agenda and result summaries:\n");
    for row in view.rows().iter().take(32) {
        let line = format!(
            "{} [{}] {}\n",
            bounded(&row.id, 64),
            row.stage.label(),
            bounded(&row.title, 160),
        );
        if out.len() + line.len() > MAX_AGENDA {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// The review packet: the ticket's goal, its numbered criteria, the round and
/// the bounded result card. This is the one section never degraded.
fn review_packet(event: &ReviewEvent) -> String {
    let acceptance = event
        .acceptance
        .iter()
        .enumerate()
        .map(|(index, item)| format!("{}. {}", index + 1, bounded(item, 500)))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Autonomous review of {kind} work (nobody is typing).\n\
         Ticket: {ticket} — {title}\n\
         Goal it was given: {goal}\n\
         Acceptance criteria (each must be supported by the report):\n{acceptance}\n\
         Kind: {kind_label}\n\
         Review round: {round}/{max_rounds} for this ticket{last_round}\n\
         Confirmed files written: {write_receipts}\n\
         Other files the worker's tools touched (display only): {artifacts}\n\
         Bounded worker final report (not tool output):\n{card}\n\
         Decide whether the goal and every criterion are evidenced. If any criterion lacks concrete report evidence, reject and state which evidence is absent.{budget}",
        kind = event.kind.as_str(),
        kind_label = event.kind.label(),
        ticket = bounded(&event.ticket, 64),
        title = bounded(&event.title, MAX_TITLE),
        goal = bounded(&event.goal, MAX_CARD),
        write_receipts = if event.write_receipts.is_empty() {
            "(none recorded)".to_string()
        } else {
            bounded(&event.write_receipts.join(", "), MAX_CARD).to_string()
        },
        artifacts = if event.artifacts.is_empty() {
            "(none recorded)".to_string()
        } else {
            bounded(&event.artifacts.join(", "), MAX_CARD).to_string()
        },
        // The round is the caller's own cap, included so the reviewer can read
        // how much patience is left instead of inferring it. The last round is
        // named explicitly: a handback there would leave the card on the board
        // with no round left to judge its next report.
        round = event.round.max(1),
        max_rounds = event.max_rounds.max(1),
        last_round = if event.is_last_round() {
            " — this is the LAST round for this ticket"
        } else {
            ""
        },
        card = bounded(&event.card, MAX_CARD),
        // A budget-exhausted card is not a failed result: the worker stopped
        // because it had no turns left, so the round is told to judge the
        // partial evidence and narrow the handback instead of demanding a
        // rerun. Appended only for that shape, so an ordinary review is
        // byte-identical to a build without this clause.
        budget = if event.card_is_budget_notice() {
            format!("\n{BUDGET_DEFERRAL}")
        } else {
            String::new()
        },
    )
}

/// The agenda section: open rows plus the finished ones, oldest first.
fn agenda(view: &View) -> String {
    let mut out = String::new();
    for row in view.rows().iter().take(32) {
        let line = format!(
            "{} [{}] {} — {}\n",
            bounded(&row.id, 64),
            row.stage.label(),
            bounded(&row.title, 160),
            bounded(&row.detail, 300)
        );
        if out.len() + line.len() > MAX_AGENDA {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// The monitor section: name and current reading, nothing else.
fn monitor_list(watches: &[WatchItem]) -> String {
    let mut out = String::new();
    for watch in watches.iter().take(32) {
        let line = format!(
            "{} = {}{}\n",
            bounded(&watch.name, 100),
            watch.display_value(),
            if watch.is_bad() { " (over limit)" } else { "" }
        );
        if out.len() + line.len() > MAX_WATCH {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// The session section: id, lifecycle and the card's own one-line summary.
///
/// A review that wants to resume or stop work has to name a session that
/// exists, and the card is the only account of what each one produced. The
/// row's live half (tools, context) is deliberately absent: it is execution,
/// not a result.
fn session_list(sessions: &[aish_supervisor::hub::HubSession]) -> String {
    let mut out = String::new();
    for session in sessions.iter().take(MAX_SESSION_ROWS) {
        let summary = session.summary_line();
        let line = format!(
            "{} [{}]{}{}\n",
            bounded(&session.id, 128),
            session.lifecycle.as_str(),
            if session.title.is_empty() {
                String::new()
            } else {
                format!(" {}", bounded(&session.title, 120))
            },
            if summary.is_empty() {
                String::new()
            } else {
                format!(" — {summary}")
            },
        );
        if out.len() + line.len() > MAX_SESSIONS {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// How much of a review's own words reach the verdict line.
///
/// The verdict is a CHAT line, and a line that wraps five times pushes the rest
/// of the round off screen. The card holds the evidence; this keeps only the
/// conclusion's first sentence or so.
/// How much of a ticket's title a CHAT line repeats.
///
/// The title is the person's own request, often a whole sentence. A line that
/// repeats all of it leaves no room for the result it is reporting.
const MAX_TITLE_IN_LINE: usize = 60;

const MAX_VERDICT_MESSAGE: usize = 200;

fn bounded(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// [`bounded`] with an ellipsis, for text a person reads.
///
/// A hard cut reads as corruption rather than as a choice: a live board showed
/// `…创建一个 Python 脚本 sta` where the ticket said `stats.py`, and the missing
/// letters looked like a rendering fault. `bounded` stays for fields whose
/// length nobody sees (a card body fed to a model); anything painted in CHAT or
/// on the board uses this one.
fn bounded_display(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use aish_supervisor::card::ResultCard;
    use aish_supervisor::hub::{HubSession, SessionLifecycle};
    use aish_supervisor::watch::{WatchKind, WatchOrigin};

    fn row(id: &str, stage: Stage, detail: &str) -> TicketRow {
        TicketRow {
            id: id.to_string(),
            title: format!("task {id}"),
            stage,
            retryable: false,
            detail: detail.to_string(),
            question: None,
            thread: "t-1".to_string(),
            worker: "aish".to_string(),
            goal: format!("goal of {id}"),
            acceptance: Vec::new(),
            artifacts: Vec::new(),
            write_receipts: Vec::new(),
            workdir: None,
            review_body: detail.to_string(),
            priority: 0,
            started_at: 0,

            blocked_by: String::new(),
            dependency_held: false,
            waiting_on: Vec::new(),
        }
    }

    fn view(rows: Vec<TicketRow>) -> View {
        View::from_parts(rows, 0)
    }

    /// A review allowance spent to exactly the cap, the way a session that
    /// ran its rounds arrives at the exhaustion branch.
    fn spent_ledger(rounds: u32) -> ReviewLedger {
        let mut ledger = ReviewLedger::new();
        for n in 0..rounds {
            // Each filler card is a new result (fresh detail, so a fresh
            // content-addressed key), so each round spends until the
            // allowance is gone.
            let board = view(vec![completed(
                "tk-fill",
                &format!("filler result {n} that nobody needs judged twice"),
            )]);
            ledger.set_budget(crate::board_review::Budget {
                enabled: true,
                max_rounds: rounds,
                max_per_ticket: u8::MAX,
                max_generation: u8::MAX,
            });
            assert!(
                ledger.next(&board, 1).is_some(),
                "round {n} must be spendable"
            );
        }
        ledger
    }

    #[test]
    fn exhaustion_closes_budget_notices_but_keeps_real_results() {
        let ledger = spent_ledger(2);
        assert!(ledger.exhausted());

        let board = view(vec![
            // A card that says the worker ran out of turns: nothing to judge.
            completed(
                "tk-dead",
                "out of turn budget (the 60-turn budget): the work is incomplete",
            ),
            // A card with a real report: the person's call, whatever the budget.
            completed("tk-done", "rotated the token; 38/38 checks pass"),
        ]);
        let closable: Vec<String> = ledger
            .self_closable_on_exhaustion(&board)
            .iter()
            .map(|event| event.ticket.clone())
            .collect();
        assert_eq!(closable, vec!["tk-dead".to_string()], "{closable:?}");
    }

    #[test]
    fn a_live_allowance_closes_nothing() {
        // The sweep only runs once the session's rounds are spent: with
        // budget left, closing anything would be the reviewer overriding the
        // policy it exists to serve.
        let ledger = ReviewLedger::new();
        let board = view(vec![completed(
            "tk-dead",
            "out of turn budget (the 60-turn budget): the work is incomplete",
        )]);
        assert!(ledger.self_closable_on_exhaustion(&board).is_empty());
    }

    #[test]
    fn an_exhausted_ledger_closes_a_live_budget_notice_ticket() {
        // The real-supervisor shape: a worker burned its turns, the review
        // narrowed and re-ran it, and the card is another budget notice. The
        // sweep must name exactly that ticket so the caller can end it.
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "do the impossible", "th"));
        let live = supervisor.view().rows()[0].id.clone();
        supervisor
            .report(
                &live,
                Report {
                    state: ReportState::Blocked,
                    summary: "out of turn budget (the 60-turn budget): the work is incomplete"
                        .to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("blocked report accepted");

        let ledger = spent_ledger(2);
        let closable = ledger.self_closable_on_exhaustion(&supervisor.view());
        assert_eq!(
            closable
                .iter()
                .map(|e| e.ticket.as_str())
                .collect::<Vec<_>>(),
            vec![live.as_str()]
        );
    }

    fn completed(id: &str, detail: &str) -> TicketRow {
        row(id, Stage::Person(PersonAction::Review), detail)
    }

    fn failed(id: &str, detail: &str) -> TicketRow {
        row(id, Stage::Person(PersonAction::Failed), detail)
    }

    fn reply_with(accept: bool, criteria: Vec<CriterionVerdict>) -> ReviewReply {
        ReviewReply {
            accept,
            reply: Reply {
                message: String::new(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria,
        }
    }

    fn watch(name: &str, value: f64, limit: f64) -> WatchItem {
        WatchItem {
            id: format!("w-{name}"),
            name: name.to_string(),
            value,
            unit: "%".to_string(),
            limit,
            above_is_bad: true,
            history: vec![value],
            at: 1,
            origin: WatchOrigin::Default,
            kind: WatchKind::Disk,
            note: String::new(),
        }
    }

    #[test]
    fn a_finished_card_is_reviewed_and_a_question_is_not() {
        let board = view(vec![
            row("tk-ask", Stage::Person(PersonAction::Answer), "which file?"),
            completed("tk-done", "rotated the token"),
            row("tk-run", Stage::Working { queued: false }, "working"),
            row("tk-idle", Stage::Idle, "waiting"),
        ]);
        let mut ledger = ReviewLedger::new();
        let event = ledger.next(&board, 10).expect("the finished card");
        assert_eq!(event.ticket, "tk-done");
        assert_eq!(event.kind, ReviewKind::Completed);
        assert_eq!(event.card, "rotated the token");
        assert_eq!(event.goal, "goal of tk-done");
        assert_eq!(event.generation, 0);
        assert!(ledger.next(&board, 10).is_none(), "one round per tick");
    }

    #[test]
    fn the_same_card_is_never_reviewed_twice() {
        let board = view(vec![completed("tk-1", "did the thing")]);
        let mut ledger = ReviewLedger::new();
        assert!(ledger.next(&board, 1).is_some());
        // Same board, later tick: the key is content-addressed, so nothing is
        // re-run even though the ticket still waits for review.
        assert!(ledger.next(&board, 2).is_none());
        assert_eq!(ledger.rounds(), 1);
        assert_eq!(ledger.ticket_rounds("tk-1"), 1);
    }

    #[test]
    fn a_new_card_on_the_same_ticket_is_a_new_event() {
        let mut ledger = ReviewLedger::new();
        let first = view(vec![completed("tk-1", "wrote the file")]);
        let second = view(vec![completed("tk-1", "wrote the file and the test")]);
        assert!(ledger.next(&first, 1).is_some());
        let event = ledger.next(&second, 2).expect("second card differs");
        assert_eq!(event.ticket, "tk-1");
        assert_eq!(ledger.ticket_rounds("tk-1"), 2);
        // The per-ticket cap holds from here on, whatever the card says.
        let third = view(vec![completed("tk-1", "a third report")]);
        assert!(ledger.next(&third, 3).is_none(), "per-ticket cap");
    }

    #[test]
    fn the_session_budget_bounds_the_whole_board() {
        let mut ledger = ReviewLedger::new();
        ledger.set_budget(Budget {
            max_rounds: 2,
            ..Budget::default()
        });
        for n in 0..5 {
            let board = view(vec![completed(&format!("tk-{n}"), "done")]);
            let allowed = ledger.next(&board, 1).is_some();
            assert_eq!(allowed, n < 2, "round {n}");
        }
        assert_eq!(ledger.rounds(), 2);
    }

    #[test]
    fn a_recursive_chain_stops_at_the_generation_cap() {
        let mut ledger = ReviewLedger::new();
        // Generation 0: a person's own ask.
        assert!(ledger
            .next(&view(vec![completed("tk-root", "root done")]), 1)
            .is_some());
        // Its review creates one follow-up: generation 1.
        ledger.note_created("tk-root", &["tk-child".to_string()]);
        assert_eq!(ledger.generation_of("tk-child"), 1);
        assert!(ledger
            .next(&view(vec![completed("tk-child", "child done")]), 2)
            .is_some());
        // And that review creates generation 2, which is the last one that runs.
        ledger.note_created("tk-child", &["tk-grandchild".to_string()]);
        assert_eq!(ledger.generation_of("tk-grandchild"), 2);
        assert!(ledger
            .next(
                &view(vec![completed("tk-grandchild", "grandchild done")]),
                3
            )
            .is_some());
        // Generation 3 exists only if generation 2 produced it — which it cannot
        // review, so the chain has ended.
        ledger.note_created("tk-grandchild", &["tk-deep".to_string()]);
        assert!(ledger
            .next(&view(vec![completed("tk-deep", "deep done")]), 4)
            .is_none());
        assert_eq!(ledger.rounds(), 3);
    }

    #[test]
    fn a_blocked_ticket_is_an_exception_not_a_completion() {
        let board = view(vec![failed("tk-1", "the deploy failed: no credentials")]);
        let mut ledger = ReviewLedger::new();
        let event = ledger.next(&board, 1).expect("an exception is reviewed");
        assert_eq!(event.kind, ReviewKind::Exception);
        assert!(event.card.contains("no credentials"));
        assert_eq!(event.key.len(), "rv-".len() + 12);
    }

    /// A row a prerequisite holds is `Blocked` on the board, but it is not an
    /// exception: no worker ran, so there is no report to judge and a send-back
    /// would queue a message the next effect drops. Reviewing it would spend the
    /// budget on a question the prerequisite's own ticket has to answer.
    #[test]
    fn a_dependency_held_row_is_not_an_exception_to_review() {
        let mut held = row(
            "tk-held",
            Stage::Person(PersonAction::Blocked),
            "tk-up did not finish",
        );
        held.blocked_by = "tk-up".to_string();
        held.dependency_held = true;
        // The dependency's own ticket still reads as a reviewable exception.
        let upstream = failed("tk-up", "the deploy failed");
        let board = view(vec![held, upstream]);

        let mut ledger = ReviewLedger::new();
        let event = ledger.next(&board, 1).expect("the real exception");
        assert_eq!(event.ticket, "tk-up");
        assert!(
            ledger.next(&board, 2).is_none(),
            "the dependency-held row must never buy a round"
        );
        assert_eq!(ledger.ticket_rounds("tk-held"), 0);
        // Even with the budget raised, the held row stays out of reach: the
        // decision is structural, not a consequence of running out.
        let mut ledger = ReviewLedger::new();
        ledger.set_budget(Budget {
            max_rounds: u32::MAX,
            max_per_ticket: u8::MAX,
            ..Budget::default()
        });
        assert!(ledger.next(&board, 3).is_some(), "the upstream card");
        assert!(ledger.next(&board, 4).is_none(), "and nothing else");
    }

    /// Failures can retry, but only within the original budget.
    #[test]
    fn a_failed_review_may_retry_only_within_the_original_budget() {
        let board = view(vec![completed("tk-1", "did it")]);
        let mut ledger = ReviewLedger::new();
        let event = ledger.next(&board, 1).expect("the card");
        assert_eq!(ledger.rounds(), 1);
        ledger.refund(&event);
        assert_eq!(ledger.rounds(), 1);
        assert!(!ledger.has_seen(&event.key), "the card is open again");
        let retry = ledger.next(&board, 2).expect("the same card comes back");
        assert_eq!(retry.key, event.key);
        ledger.refund(&retry);
        assert_eq!(ledger.rounds(), 2);
        assert!(ledger.next(&board, 3).is_none());
    }

    #[test]
    fn a_refund_never_reopens_an_older_verdict() {
        let mut ledger = ReviewLedger::new();
        let first = ledger
            .next(&view(vec![completed("tk-1", "done")]), 1)
            .unwrap();
        let second = ledger
            .next(&view(vec![completed("tk-2", "done")]), 2)
            .expect("second card");
        assert_ne!(first.key, second.key);
        // Refunding the older event is a no-op: the newer round is the only one
        // that could have failed, and `poll_review` only ever refunds that one.
        ledger.refund(&first);
        assert_eq!(ledger.rounds(), 2);
        assert!(ledger.has_seen(&first.key));
        ledger.refund(&second);
        assert_eq!(ledger.rounds(), 2);
    }

    /// The allowance running out is a fact the person has to be told, and only
    /// while cards are still waiting: an exhausted ledger on an empty board is
    /// not news.
    #[test]
    fn exhaustion_is_reported_only_while_a_card_is_pending() {
        let mut ledger = ReviewLedger::new();
        ledger.set_budget(Budget {
            max_rounds: 1,
            ..Budget::default()
        });
        let board = view(vec![
            completed("tk-1", "done"),
            completed("tk-2", "also done"),
        ]);
        assert!(!ledger.exhausted(), "nothing spent yet");
        assert!(ledger.next(&board, 1).is_some());
        assert!(ledger.exhausted());
        assert!(ledger.has_pending(&board), "tk-2 is still waiting");
        // With a board that has no reviewable rows left, the switch is quiet.
        let quiet = view(vec![row(
            "tk-run",
            Stage::Working { queued: false },
            "working",
        )]);
        assert!(!ledger.has_pending(&quiet));
    }

    /// An acceptance is judged against the ticket's own criteria, not the
    /// reviewer's `accept` bit: one unmet item keeps the ticket open.
    #[test]
    fn an_acceptance_without_every_criterion_does_not_end_the_ticket() {
        let mut ticket = completed("tk-1", "wrote the test and it passes");
        ticket.acceptance = vec![
            "the test file exists".to_string(),
            "the test passes in CI".to_string(),
        ];
        ticket.review_body = "created tests/parser.rs and ran it locally".to_string();
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");

        // The reviewer says accept, but only marks the first criterion.
        let reply = ReviewReply {
            accept: true,
            reply: Reply {
                message: "done".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: vec![
                CriterionVerdict {
                    criterion: "the test file exists".to_string(),
                    met: true,
                    evidence: "tests/parser.rs".to_string(),
                },
                CriterionVerdict {
                    criterion: "the test passes in CI".to_string(),
                    met: false,
                    evidence: "no CI run in the report".to_string(),
                },
            ],
        };
        let check = enforce_acceptance(&event, &reply);
        assert!(!check.accept, "one unmet criterion blocks acceptance");
        assert!(check.gap_line().expect("a line").contains("CI"));

        // Against the real supervisor, with a ticket that really carries the
        // two criteria: acceptance comes from a plan step (the only producer),
        // so a hand-made row would test a state the supervisor never has.
        let supervisor = Supervisor::new();
        let thread = aish_supervisor::domain::ThreadKey("th".to_string());
        let mut step = step("write", "write the parser test", &[]);
        step.acceptance = vec![
            "the test file exists".to_string(),
            "the test passes in CI".to_string(),
        ];
        let created = supervisor.accept_plan(&thread, "write the test", &[step]);
        let live = created[0].clone();
        finish(&supervisor, &live, "wrote it");
        let live_event = ReviewEvent::for_row(
            supervisor
                .view()
                .rows()
                .iter()
                .find(|row| row.id == live)
                .expect("row"),
            1,
            0,
        )
        .expect("event");
        assert_eq!(live_event.acceptance, ticket.acceptance);
        let mut ledger = ReviewLedger::new();
        let outcome = apply(&live_event, &reply, &supervisor, &mut ledger);
        assert!(!outcome.accepted, "an unevidenced acceptance ends nothing");
        assert!(
            outcome.returned,
            "the gaps go back to the same session, not to a person: {:?}",
            outcome.lines
        );
        assert!(
            outcome
                .lines
                .iter()
                .any(|line| line.contains("验收未逐条通过") && line.contains("CI")),
            "{:?}",
            outcome.lines
        );
        // The instruction the worker receives names the missing criterion, so
        // the next turn can supply it from evidence it already has.
        let queued = supervisor.take_inputs(&live).join("\n");
        assert!(queued.contains("the test passes in CI"), "{queued}");
        assert_ne!(
            supervisor
                .view()
                .rows()
                .iter()
                .find(|row| row.id == live)
                .expect("row")
                .stage,
            Stage::Ended,
            "the card stays on the board"
        );
    }

    /// Answering every criterion lets the verdict through, and an unchanged
    /// acceptance contract is what the ticket stated — a reviewer cannot pass by
    /// paraphrasing the requirement it was asked to check.
    #[test]
    fn a_fully_evidenced_acceptance_is_honoured_and_a_paraphrase_is_not() {
        let mut ticket = completed("tk-1", "checks passed");
        ticket.acceptance = vec!["the parser test passes".to_string()];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");

        let mut reply = ReviewReply {
            accept: true,
            reply: Reply {
                message: "done".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: vec![CriterionVerdict {
                // Copied verbatim, with a trailing full stop: still the same.
                criterion: "the parser test passes.".to_string(),
                met: true,
                evidence: "cargo test: 38 passed".to_string(),
            }],
        };
        assert!(enforce_acceptance(&event, &reply).accept);

        // A paraphrase of the criterion is not the criterion: the reviewer
        // restated it, so there is no proof it checked the asked-for one.
        reply.criteria[0].criterion = "the tests are green".to_string();
        let check = enforce_acceptance(&event, &reply);
        assert!(!check.accept);
        assert!(check.gaps[0].contains("另一条"), "{:?}", check.gaps);

        // A verdict for a criterion the ticket never listed is the reviewer
        // rewriting the acceptance: the count must match the contract.
        reply.criteria[0].criterion = "the parser test passes".to_string();
        reply.criteria.push(CriterionVerdict {
            criterion: "an extra standard nobody asked for".to_string(),
            met: true,
            evidence: "invented".to_string(),
        });
        let check = enforce_acceptance(&event, &reply);
        assert!(!check.accept, "surplus verdicts must refuse the close");
        assert!(check.gaps[0].contains("只列了 1 项"), "{:?}", check.gaps);
    }

    /// A ticket with no listed criteria is judged on its `accept` alone: there
    /// is nothing to check item by item, and demanding one would refuse every
    /// simple request.
    #[test]
    fn a_ticket_without_criteria_trusts_the_verdict() {
        let event = ReviewEvent::for_row(&completed("tk-1", "did it"), 1, 0).expect("event");
        let reply = ReviewReply {
            accept: true,
            reply: Reply {
                message: String::new(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: Vec::new(),
        };
        assert!(enforce_acceptance(&event, &reply).accept);
    }

    /// A review that claims acceptance without checking any criterion cannot
    /// end the ticket: "every criterion is met" is a claim about a list, and an
    /// empty list is no evidence at all.
    #[test]
    fn an_acceptance_that_checked_nothing_does_not_end_the_ticket() {
        let mut ticket = completed("tk-1", "did it");
        ticket.acceptance = vec!["the report names the commit".to_string()];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        let reply = ReviewReply {
            accept: true,
            reply: Reply {
                message: "looks done".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: Vec::new(),
        };
        let check = enforce_acceptance(&event, &reply);
        assert!(!check.accept);
        assert!(
            check.gap_line().unwrap().contains("逐条核对"),
            "{:?}",
            check.gaps
        );
    }

    /// A card is a bounded view of the report, so a criterion that asks for the
    /// full text is met by the saved report file plus the decisive lines. The
    /// cut itself must never be the refusal reason.
    #[test]
    fn a_truncated_card_is_satisfied_by_a_saved_report_path_and_its_decisive_lines() {
        let mut ticket = completed("tk-1", "ran the suite");
        ticket.review_body = format!(
            "report.md: 38 passed; 0 failed\n{}",
            "detail line\n".repeat(MAX_CARD)
        );
        ticket.write_receipts = vec!["/tmp/work/report.md".to_string()];
        ticket.acceptance = vec!["the full command output is quoted inline".to_string()];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        assert!(event.card_truncated, "the card must be cut for this case");
        assert!(event.card.contains("report.md"), "{}", event.card);

        let reply = ReviewReply {
            accept: true,
            reply: Reply {
                message: "done".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: vec![CriterionVerdict {
                criterion: "the full command output is quoted inline".to_string(),
                // The reviewer marks it unmet *because the card is cut*; the
                // saved path and the decisive lines are what the criterion
                // actually asked for.
                met: false,
                evidence: "saved report: report.md — 38 passed; 0 failed".to_string(),
            }],
        };
        let check = enforce_acceptance(&event, &reply);
        assert!(
            check.accept,
            "a saved report path plus decisive lines satisfies a full-text criterion: {:?}",
            check.gaps
        );
        assert!(check.gaps.is_empty(), "{:?}", check.gaps);

        // The effective verdict is what the person sees in CHAT: the reviewer
        // marked the criterion unmet, so a receipt built from the raw verdict
        // would silently omit the criterion that was just accepted.
        struct Sink {
            accept: Result<(), String>,
        }
        impl ReviewSink for Sink {
            fn accept(&self, _ticket: &str) -> Result<(), String> {
                self.accept.clone()
            }
            fn send_back(&self, _ticket: &str, _text: &str) -> Result<(), String> {
                Ok(())
            }
            fn plan(
                &self,
                _thread: &str,
                _goal: &str,
                _steps: &[PlanStep],
            ) -> Result<Vec<String>, String> {
                Ok(Vec::new())
            }
        }
        let reply = ReviewReply {
            criteria: vec![CriterionVerdict {
                criterion: "the full command output is quoted inline".to_string(),
                met: false,
                evidence: String::new(),
            }],
            ..reply
        };
        let mut ledger = ReviewLedger::new();
        let outcome = apply(&event, &reply, &Sink { accept: Ok(()) }, &mut ledger);
        assert!(outcome.accepted, "lines: {:?}", outcome.lines);
        let receipt = outcome
            .lines
            .iter()
            .find(|line| line.contains("验收 1/1 ✓"))
            .unwrap_or_else(|| {
                panic!(
                    "the accepted criterion needs a receipt: {:?}",
                    outcome.lines
                )
            });
        assert!(
            receipt.contains("the full command output is quoted inline"),
            "{receipt}"
        );
        assert!(receipt.contains("已接受落盘报告"), "{receipt}");
        assert!(receipt.contains("/tmp/work/report.md"), "{receipt}");
        assert!(receipt.contains("38 passed; 0 failed"), "{receipt}");

        let mut ledger = ReviewLedger::new();
        let refused = apply(
            &event,
            &reply,
            &Sink {
                accept: Err("ticket already ended".to_string()),
            },
            &mut ledger,
        );
        assert!(!refused.accepted, "a failed accept ends nothing");
        assert!(
            !refused.lines.iter().any(|line| line.contains("验收 1/1")),
            "receipts belong only to an accepted ticket: {:?}",
            refused.lines
        );
    }

    /// The same criterion with no saved file is still refused, and the gap names
    /// what is missing rather than the card's length.
    #[test]
    fn a_truncated_card_without_a_saved_report_names_the_missing_evidence() {
        let mut ticket = completed("tk-1", "ran the suite");
        ticket.review_body = "detail line\n".repeat(MAX_CARD);
        ticket.acceptance = vec!["the full command output is quoted inline".to_string()];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        assert!(event.card_truncated);

        let reply = ReviewReply {
            accept: true,
            reply: Reply {
                message: "done".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: vec![CriterionVerdict {
                criterion: "the full command output is quoted inline".to_string(),
                met: false,
                evidence: "the output is not in the report".to_string(),
            }],
        };
        let check = enforce_acceptance(&event, &reply);
        assert!(!check.accept, "no saved file, no acceptance");
        let gap = check.gaps.join("\n");
        assert!(gap.contains("关键行"), "{gap}");
        assert!(gap.contains("report.md"), "{gap}");
        assert!(
            gap.contains("the full command output is quoted inline"),
            "the gap names the criterion: {gap}"
        );
    }

    /// A path with nothing after it is still short of evidence: the file exists,
    /// but the card does not say what it proves.
    #[test]
    fn a_saved_report_path_without_decisive_lines_is_refused() {
        let mut ticket = completed("tk-1", "ran the suite");
        // The visible prefix ends exactly on the file name, with the rest of the
        // report cut away: the path is named but no line of evidence follows it.
        let pad = MAX_CARD - "report.md".len() - 1;
        ticket.review_body = format!(
            "{}\nreport.md{}",
            "x".repeat(pad),
            "tail\n".repeat(MAX_CARD)
        );
        ticket.write_receipts = vec!["/tmp/work/report.md".to_string()];
        ticket.acceptance = vec!["the full command output is quoted inline".to_string()];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        assert!(event.card_truncated);
        assert!(event.card.ends_with("report.md"), "{}", event.card);

        let reply = ReviewReply {
            accept: true,
            reply: Reply {
                message: "done".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: vec![CriterionVerdict {
                criterion: "the full command output is quoted inline".to_string(),
                met: false,
                evidence: String::new(),
            }],
        };
        let check = enforce_acceptance(&event, &reply);
        assert!(!check.accept, "a bare path proves nothing yet");
        assert!(
            check.gaps[0].contains("关键行"),
            "the gap asks for the decisive lines: {:?}",
            check.gaps
        );
    }

    /// U+212A KELVIN SIGN is three bytes and lowercases to a one-byte `k`, so a
    /// byte offset found in a lowered copy of the card is not a boundary in the
    /// original: slicing there panicked. The saved-report scan must locate the
    /// name by characters in the original text.
    #[test]
    fn a_kelvin_sign_before_the_saved_report_name_does_not_break_the_scan() {
        let kelvins = "\u{212A}".repeat(7);
        let with_lines = format!("{kelvins}report.md: 38 passed; 0 failed");
        let receipt = vec!["/tmp/x/report.md".to_string()];
        assert_eq!(
            saved_report_finding(&with_lines, &receipt, None).state,
            SavedReport::PathAndLines,
            "the decisive line after the name must still be found"
        );
        let bare = format!("{kelvins}\nreport.txt");
        assert_eq!(
            saved_report_finding(&bare, &["/tmp/x/report.txt".to_string()], None).state,
            SavedReport::PathOnly,
            "nothing follows the name, so there is no evidence"
        );
        assert_eq!(
            saved_report_finding(&with_lines, &[], None).state,
            SavedReport::None,
            "prose mentioning report.md without a tool receipt proves nothing"
        );
    }

    /// A short card is judged by the same rule as a cut one: the saved-file
    /// exemption is about the card being a bounded summary, not about it being
    /// clipped. A reviewer that only excused a truncated card made a short
    /// report — the observed one was 775 bytes — permanently unacceptable.
    #[test]
    fn a_short_card_is_judged_by_the_saved_report_rule() {
        let mut ticket = completed("tk-1", "ran the suite");
        ticket.review_body = "report.md: 38 passed".to_string();
        ticket.write_receipts = vec!["report.md".to_string()];
        ticket.acceptance = vec!["the full command output is quoted inline".to_string()];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        assert!(!event.card_truncated, "the card fits whole");

        let reply = ReviewReply {
            accept: true,
            reply: Reply {
                message: "done".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: vec![CriterionVerdict {
                criterion: "the full command output is quoted inline".to_string(),
                met: false,
                evidence: "report.md".to_string(),
            }],
        };
        let check = enforce_acceptance(&event, &reply);
        assert!(
            check.accept,
            "a named report plus a decisive line satisfies the criterion on a short card: {:?}",
            check.gaps
        );
        assert!(check.gaps.is_empty(), "{:?}", check.gaps);
    }

    #[test]
    fn a_positive_full_text_verdict_without_a_write_receipt_is_rejected() {
        let mut ticket = completed("tk-1", "ran the suite");
        ticket.review_body = "report.md: 38 passed; 0 failed".to_string();
        // A display artifact is not a confirmed write receipt.
        ticket.artifacts = vec!["/workspace/report.md".to_string()];
        ticket.acceptance = vec!["the full command output is quoted inline".to_string()];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        let reply = reply_with(
            true,
            vec![CriterionVerdict {
                criterion: "the full command output is quoted inline".to_string(),
                met: true,
                evidence: "report.md has it".to_string(),
            }],
        );
        let check = enforce_acceptance(&event, &reply);
        assert!(
            !check.accept,
            "a positive bit cannot replace a write receipt"
        );
        assert!(!check.criteria[0].met);
        assert!(
            check.gaps.iter().any(|gap| gap.contains("完整原文")),
            "{:?}",
            check.gaps
        );
    }

    #[test]
    fn a_budget_notice_with_a_retained_body_keeps_evidenced_criteria() {
        let mut ticket = completed(
            "tk-budget-body",
            "out of turn budget (the 60-turn budget): the work is incomplete",
        );
        // The retained result body does not repeat the budget summary, so the
        // notice must be recognized from `detail` as well.
        ticket.review_body = "report.md: 38 passed; 0 failed\n".to_string();
        ticket.write_receipts = vec!["/tmp/work/report.md".to_string()];
        ticket.workdir = Some("/tmp/work".to_string());
        ticket.acceptance = vec![
            "the full command output is quoted inline".to_string(),
            "the docs mention the new flag".to_string(),
        ];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        assert!(event.card_is_budget_notice());
        let reply = reply_with(
            true,
            vec![
                CriterionVerdict {
                    criterion: "the full command output is quoted inline".to_string(),
                    met: true,
                    evidence: "38 passed; 0 failed".to_string(),
                },
                CriterionVerdict {
                    criterion: "the docs mention the new flag".to_string(),
                    met: false,
                    evidence: "no doc edit in the body".to_string(),
                },
            ],
        );
        let check = enforce_acceptance(&event, &reply);
        assert!(!check.accept, "a budget notice never ends the ticket");
        assert!(check.budget_exhausted);
        assert!(
            check.criteria[0].met,
            "the retained saved-report evidence stays effective: {:?}",
            check.criteria
        );
        assert!(
            check.criteria[0].evidence.contains("已接受落盘报告"),
            "{}",
            check.criteria[0].evidence
        );
        assert!(!check.criteria[1].met);
        assert_eq!(check.gaps.len(), 1, "{:?}", check.gaps);
        assert!(
            check.gaps[0].contains("the docs mention the new flag"),
            "{:?}",
            check.gaps
        );

        // When every listed criterion is evidenced but the worker still spent
        // its budget, a goal/budget gap keeps the card from closing silently.
        let all_met = reply_with(
            true,
            vec![
                CriterionVerdict {
                    criterion: "the full command output is quoted inline".to_string(),
                    met: true,
                    evidence: "38 passed; 0 failed".to_string(),
                },
                CriterionVerdict {
                    criterion: "the docs mention the new flag".to_string(),
                    met: true,
                    evidence: "docs updated".to_string(),
                },
            ],
        );
        let check = enforce_acceptance(&event, &all_met);
        assert!(!check.accept);
        assert_eq!(check.gaps.len(), 1, "{:?}", check.gaps);
        assert!(
            check.gaps[0].contains("轮次预算用尽")
                && check.gaps[0].contains("goal of tk-budget-body"),
            "{:?}",
            check.gaps
        );
    }

    #[test]
    fn saved_report_identity_uses_the_named_path_and_ticket_workdir() {
        assert_eq!(
            saved_report_finding(
                "see /work/b/report.md: 38 passed",
                &["/work/a/report.md".to_string()],
                None
            )
            .state,
            SavedReport::None,
            "a different absolute path is not the receipted file"
        );

        let relative_receipt = vec!["report.md".to_string()];
        assert_eq!(
            saved_report_finding("report.md: 38 passed", &relative_receipt, Some("/tmp/work"))
                .state,
            SavedReport::PathAndLines
        );
        let finding = saved_report_finding(
            "./report.md: 38 passed",
            &relative_receipt,
            Some("/tmp/work"),
        );
        assert_eq!(finding.state, SavedReport::PathAndLines);
        assert_eq!(finding.path, "/tmp/work/report.md");
        assert_eq!(
            saved_report_finding(
                "report.md: 38 passed",
                &["/tmp/other/report.md".to_string()],
                Some("/tmp/work")
            )
            .state,
            SavedReport::None,
            "a receipt outside the ticket workdir is rejected"
        );
        assert_eq!(
            saved_report_finding(
                "/tmp/work/sub/../report.md: 38 passed",
                &relative_receipt,
                Some("/tmp/work")
            )
            .state,
            SavedReport::PathAndLines,
            "lexical normalization resolves .. without touching the filesystem"
        );
    }

    #[test]
    fn saved_report_evidence_leads_the_reviewers_objection() {
        let mut ticket = completed("tk-1", "ran the suite");
        ticket.review_body = "report.md: 38 passed; 0 failed".to_string();
        ticket.write_receipts = vec!["/tmp/work/report.md".to_string()];
        ticket.workdir = Some("/tmp/work".to_string());
        ticket.acceptance = vec!["the full command output is quoted inline".to_string()];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        let objection = "the reviewer is sceptical ".repeat(20);
        let reply = reply_with(
            true,
            vec![CriterionVerdict {
                criterion: "the full command output is quoted inline".to_string(),
                met: false,
                evidence: objection.clone(),
            }],
        );
        let check = enforce_acceptance(&event, &reply);
        assert!(check.accept, "{:?}", check.gaps);
        let evidence = &check.criteria[0].evidence;
        assert!(evidence.starts_with("已接受落盘报告："), "{evidence}");
        assert!(evidence.contains("/tmp/work/report.md"), "{evidence}");
        assert!(evidence.contains("38 passed; 0 failed"), "{evidence}");
        assert!(evidence.contains(objection.trim()), "{evidence}");
        let shown = bounded_display(evidence, 140);
        assert!(shown.contains("已接受落盘报告："), "{shown}");
        assert!(shown.contains("/tmp/work/report.md"), "{shown}");
        assert!(shown.contains("38 passed; 0 failed"), "{shown}");
    }

    #[test]
    fn a_second_report_filename_is_not_a_decisive_result_line() {
        let receipt = vec!["/tmp/sv/hello/report.md".to_string()];
        let with_result = "did: probed\nreport.md: /tmp/sv/hello/report.md\n`ls -la` → 3 entries\n";
        let finding = saved_report_finding(with_result, &receipt, Some("/tmp/sv/hello"));
        assert_eq!(finding.state, SavedReport::PathAndLines);
        assert!(finding.line.contains("ls -la"), "{}", finding.line);
        assert_ne!(finding.line, "/tmp/sv/hello/report.md");

        let without_result = "did: probed\nreport.md: /tmp/sv/hello/report.md\n";
        assert_ne!(
            saved_report_finding(without_result, &receipt, Some("/tmp/sv/hello")).state,
            SavedReport::PathAndLines,
            "the path reference alone is not a decisive result line"
        );
    }

    /// Prose mentioning a report file is not a saved-file receipt: without a
    /// tool artifact the full-text criterion stays unmet.
    #[test]
    fn prose_mentioning_a_report_is_not_a_saved_file_receipt() {
        let mut ticket = completed("tk-1", "ran the suite");
        ticket.review_body =
            "I documented the output in report.md with decisive lines.".to_string();
        // Display artifacts are not write receipts: a path merely touched by a
        // tool cannot satisfy the saved-report rule on its own.
        ticket.artifacts = vec!["/tmp/work/report.md".to_string()];
        ticket.acceptance = vec!["the full command output is quoted inline".to_string()];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");

        let reply = ReviewReply {
            accept: true,
            reply: Reply {
                message: "done".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: vec![CriterionVerdict {
                criterion: "the full command output is quoted inline".to_string(),
                met: false,
                evidence: "see report.md".to_string(),
            }],
        };
        let check = enforce_acceptance(&event, &reply);
        assert!(
            !check.accept,
            "a prose mention without a tool receipt must not pass: {:?}",
            check.gaps
        );
        assert!(
            check.gaps.iter().any(|gap| gap.contains("报告")),
            "{:?}",
            check.gaps
        );
    }

    /// The incident's shape, as a pure behavioural check: a ~700-byte result
    /// card for a criterion that demands the verbatim `ls -la` output. The card
    /// names `report.md` and carries one decisive line, which is exactly what
    /// the bounded channel can hold, so the criterion is met — before the
    /// unconditional exemption this returned "not accepted" and handed the same
    /// task back until the round budget died.
    #[test]
    fn a_700_byte_card_meets_a_demand_for_the_raw_ls_output() {
        let mut ticket = completed("tk-1", "probed the environment");
        let mut body = String::from(
            "did: probed the environment with omp.\n\
             report.md: /tmp/sv/hello/report.md\n\
             `ls -la` → 3 entries, python3 3.12.4, gcc -fopenmp compile OK (return_code 0)\n",
        );
        while body.len() < 700 {
            body.push_str("filled line of report prose\n");
        }
        ticket.review_body = body;
        ticket.write_receipts = vec!["/tmp/sv/hello/report.md".to_string()];
        ticket.acceptance = vec!["inline the full output of ls -la".to_string()];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        assert!(!event.card_truncated, "700 bytes fit the card whole");
        assert!(event.card.len() >= 700, "{}", event.card.len());

        let reply = ReviewReply {
            accept: true,
            reply: Reply {
                message: "evidence is in report.md".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: vec![CriterionVerdict {
                criterion: "inline the full output of ls -la".to_string(),
                met: false,
                evidence: "the full output is in report.md".to_string(),
            }],
        };
        let check = enforce_acceptance(&event, &reply);
        assert!(
            check.accept,
            "report.md plus a decisive line satisfies an inline-output criterion: {:?}",
            check.gaps
        );
    }

    /// Judging a finished card is reading evidence, not re-verifying the work:
    /// the incident's round kept demanding proof of work the report already
    /// described. The prompt has to say both halves — accept what is evidenced,
    /// and ask only for what is genuinely absent when handing back.
    #[test]
    fn the_review_prompt_judges_evidence_instead_of_reverifying() {
        assert!(
            REVIEW_SYSTEM.contains("Verifying the work is not your job"),
            "{REVIEW_SYSTEM}"
        );
        assert!(
            REVIEW_SYSTEM
                .contains("If the report's evidence supports the goal and the criteria, accept"),
            "{REVIEW_SYSTEM}"
        );
        assert!(
            REVIEW_SYSTEM.contains("Only evidence that is genuinely absent justifies a handback"),
            "{REVIEW_SYSTEM}"
        );
        assert!(
            REVIEW_SYSTEM.contains("quote the criterion that lacks it and forbid re-running work the report already evidences"),
            "{REVIEW_SYSTEM}"
        );
    }

    /// The system prompt states the convention the check enforces, unconditionally
    /// — a model reading only the prompt must not think the exemption is a
    /// concession for a cut card.
    #[test]
    fn the_review_prompt_states_the_saved_report_convention() {
        assert!(
            REVIEW_SYSTEM.contains("always, whether or not this card was cut"),
            "{REVIEW_SYSTEM}"
        );
        assert!(REVIEW_SYSTEM.contains("report.md"), "{REVIEW_SYSTEM}");
        assert!(REVIEW_SYSTEM.contains("report.txt"), "{REVIEW_SYSTEM}");
    }

    #[test]
    fn the_review_prompt_separates_confirmed_receipts_from_display_artifacts() {
        let mut ticket = completed("tk-1", "wrote it");
        ticket.write_receipts = vec!["/tmp/work/report.md".to_string()];
        ticket.artifacts = vec!["/tmp/work/read-only.txt".to_string()];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        let board = view(vec![ticket]);
        let prompt = review_text(&event, &[], &board, &[], &[], "");
        assert!(
            prompt.contains("Confirmed files written: /tmp/work/report.md"),
            "{prompt}"
        );
        assert!(
            prompt.contains(
                "Other files the worker's tools touched (display only): /tmp/work/read-only.txt"
            ),
            "{prompt}"
        );
    }

    /// A review is told when it may no longer hand back: the ticket's last round
    /// has no next round to read a further report, so the round must settle the
    /// card and leave the doubts in `message`.
    #[test]
    fn the_review_prompt_states_the_last_round_rule() {
        assert!(
            REVIEW_SYSTEM.contains("On the last round (n equals max) you must not hand back again"),
            "{REVIEW_SYSTEM}"
        );
        assert!(
            REVIEW_SYSTEM.contains("state any remaining doubt in `message`"),
            "{REVIEW_SYSTEM}"
        );
    }

    /// The round numbers the packet states come from the event, and the last
    /// round is flagged so the model cannot miss it.
    #[test]
    fn the_review_prompt_carries_the_round_and_flags_the_last_one() {
        let board = view(vec![completed("tk-1", "did it")]);
        let first = ReviewEvent::for_row(&board.rows()[0], 1, 0)
            .expect("event")
            .with_round(1, 2);
        let prompt = review_text(&first, &[], &board, &[], &[], "");
        assert!(
            prompt.contains("Review round: 1/2 for this ticket"),
            "{prompt}"
        );
        assert!(!prompt.contains("LAST round"), "{prompt}");

        let last = first.clone().with_round(2, 2);
        assert!(last.is_last_round());
        let prompt = review_text(&last, &[], &board, &[], &[], "");
        assert!(
            prompt.contains("Review round: 2/2 for this ticket"),
            "{prompt}"
        );
        assert!(
            prompt.contains("this is the LAST round for this ticket"),
            "{prompt}"
        );
    }

    /// A round that never reached a verdict (a provider that failed) is
    /// refunded; the retry is not the ticket's last round just because an
    /// attempt was charged.
    #[test]
    fn a_refunded_round_does_not_consume_the_tickets_patience() {
        let mut ledger = ReviewLedger::new();
        let board = view(vec![completed("tk-1", "first result")]);
        let first = ledger.next(&board, 1).expect("first round");
        assert_eq!((first.round, first.max_rounds), (1, 2));
        ledger.refund(&first);
        let retry = ledger.next(&board, 2).expect("the same card again");
        assert_eq!(retry.key, first.key);
        assert_eq!(
            (retry.round, retry.max_rounds),
            (1, 2),
            "a refunded attempt judged nothing, so patience is intact"
        );
        assert!(!retry.is_last_round());
    }

    /// The ledger is where the round numbers come from: the second event for one
    /// ticket is its second round, and the cap is the ledger's own.
    #[test]
    fn the_ledger_numbers_the_rounds_of_one_ticket() {
        let mut ledger = ReviewLedger::new();
        ledger.set_budget(Budget {
            max_per_ticket: 3,
            ..Budget::default()
        });
        let first = ledger
            .next(&view(vec![completed("tk-1", "first result")]), 1)
            .expect("the first round");
        assert_eq!((first.round, first.max_rounds), (1, 3));
        assert!(!first.is_last_round());
        // A handback produces a new card for the same ticket: that is round two.
        let second = ledger
            .next(&view(vec![completed("tk-1", "second result")]), 2)
            .expect("the second round");
        assert_eq!((second.round, second.max_rounds), (2, 3));
        let third = ledger
            .next(&view(vec![completed("tk-1", "third result")]), 3)
            .expect("the third round");
        assert_eq!((third.round, third.max_rounds), (3, 3));
        assert!(third.is_last_round());
        assert!(ledger
            .next(&view(vec![completed("tk-1", "fourth result")]), 4)
            .is_none());
    }

    #[test]
    fn the_budget_switch_stops_every_round() {
        let board = view(vec![completed("tk-1", "done")]);
        let mut ledger = ReviewLedger::with_enabled(false);
        assert!(ledger.next(&board, 1).is_none());
        assert_eq!(ledger.rounds(), 0);
        ledger.set_budget(Budget {
            enabled: true,
            ..Budget::default()
        });
        assert!(ledger.next(&board, 2).is_some());
    }

    fn hub_session(id: &str, title: &str, lifecycle: SessionLifecycle) -> HubSession {
        HubSession {
            id: id.to_string(),
            title: title.to_string(),
            lifecycle,
            wait: None,
            goal: format!("goal of {id}"),
            worker: "aish".to_string(),
            card: Some(ResultCard::from_turn("rotated the token", Vec::new(), None)),
            relays: 0,
            ctx_percent: 12,
            updated_at: 5,
        }
    }

    fn message_text(message: &ChatMessage) -> String {
        message
            .content
            .as_ref()
            .and_then(|content| content.to_text())
            .unwrap_or_default()
    }

    fn review_text(
        event: &ReviewEvent,
        history: &[ChatMessage],
        view: &View,
        watches: &[WatchItem],
        sessions: &[HubSession],
        memory: &str,
    ) -> String {
        let messages = review_messages(event, history, view, watches, sessions, memory);
        let last = messages.last().expect("the final user turn");
        assert_eq!(last.role, "user");
        message_text(last)
    }

    /// The transport form is `[system, ...history..., user]`, with each recorded
    /// turn keeping its speaker and the summary remaining a system message.
    #[test]
    fn review_messages_keep_system_history_and_user_roles_separate() {
        let board = view(vec![completed("tk-1", "did it")]);
        let event = ReviewEvent::for_row(&board.rows()[0], 1, 0).expect("event");
        let history = vec![
            ChatMessage::system(
                "<rolling-summary version=\"1\">\nrotated earlier\n</rolling-summary>",
            ),
            ChatMessage::user("rotate the token"),
            ChatMessage::assistant("done"),
        ];
        let messages = review_messages(&event, &history, &board, &[], &[], "");
        assert_eq!(messages.len(), 5, "system + three history turns + user");
        assert_eq!(messages[0].role, "system");
        assert_eq!(message_text(&messages[0]), REVIEW_SYSTEM);
        assert_eq!(messages[1].role, "system");
        assert!(message_text(&messages[1]).contains("version=\"1\""));
        assert_eq!(messages[2].role, "user");
        assert_eq!(message_text(&messages[2]), "rotate the token");
        assert_eq!(messages[3].role, "assistant");
        assert_eq!(message_text(&messages[3]), "done");
        assert_eq!(messages[4].role, "user");
        let last = message_text(&messages[4]);
        assert!(last.contains("<state>"), "{last}");
        assert!(last.contains("<review>"), "{last}");
        assert!(
            last.contains("Autonomous review of completed work"),
            "{last}"
        );
    }

    /// The schema, not prose, owns the verdict's field names and caps.
    #[test]
    fn the_review_tool_schema_names_the_verdict_and_caps_steps() {
        let tool = review_tool();
        assert_eq!(tool.r#type, "function");
        assert_eq!(tool.function.name, REVIEW_TOOL);
        assert_eq!(tool.function.name, "review_reply");
        assert!(tool.function.description.contains("once"));
        let parameters = &tool.function.parameters;
        assert_eq!(parameters["required"], serde_json::json!(["accept"]));
        assert_eq!(parameters["properties"]["accept"]["type"], "boolean");
        assert!(
            parameters["properties"].get("sessions").is_none(),
            "a review manages no sessions"
        );
        let acceptance = &parameters["properties"]["acceptance"]["items"]["properties"];
        assert!(acceptance.get("criterion").is_some());
        assert!(acceptance.get("met").is_some());
        assert!(acceptance.get("evidence").is_some());
        assert_eq!(parameters["properties"]["steps"]["maxItems"], 16);
        let step = &parameters["properties"]["steps"]["items"];
        assert_eq!(
            step["required"],
            serde_json::json!(["id", "title", "prompt"])
        );
        assert!(step["properties"].get("depends_on").is_some());
        assert!(REVIEW_SYSTEM.contains("call it exactly once"));
    }

    /// A tool call's arguments go through the same validator as the text
    /// fallback; the HTTP-level tool round belongs to the provider test.
    #[test]
    fn a_review_tool_call_payload_parses_through_the_shared_validator() {
        let call = ToolCall {
            id: "call-1".into(),
            name: REVIEW_TOOL.into(),
            arguments: serde_json::json!({
                "message": "done",
                "accept": true,
                "acceptance": [{
                    "criterion": "rotated the token",
                    "met": true,
                    "evidence": "token rotated in the report"
                }],
                "steps": []
            })
            .to_string(),
            provider_metadata: None,
        };
        assert_eq!(call.name, REVIEW_TOOL);
        let reply = parse_review(&call.arguments).expect("valid verdict");
        assert!(reply.accept);
        assert_eq!(reply.reply.message, "done");
        assert_eq!(reply.criteria.len(), 1);
        assert!(reply.criteria[0].met);

        let broken = ToolCall {
            arguments: "{\"accept\":".into(),
            ..call
        };
        assert!(parse_review(&broken.arguments).is_err());
    }

    /// State degradation happens in a fixed order — monitors, sessions, then
    /// Agenda detail — and never touches the review packet, which is a
    /// separate text block.
    #[test]
    fn state_degradation_drops_monitors_before_the_review_packet() {
        let board = view(vec![completed("tk-1", "rotated the token")]);
        let event = ReviewEvent::for_row(&board.rows()[0], 1, 0).expect("event");
        let agenda_body = format!("Agenda and result summaries:\n{}", agenda(&board));
        let sessions_body = format!(
            "Sessions (id, lifecycle, result card):\n{}\n",
            "s".repeat(1_000)
        );
        let monitors_body = format!("Active monitors:\n{}\n", "w".repeat(1_500));

        let state = degrade_review_state(
            &board,
            "m".repeat(8_000),
            agenda_body.clone(),
            sessions_body.clone(),
            monitors_body.clone(),
        );
        assert!(state.contains("Agenda and result summaries"), "{state}");
        assert!(
            state.contains("Sessions (id, lifecycle, result card)"),
            "{state}"
        );
        assert!(!state.contains("Active monitors"), "{state}");

        let state = degrade_review_state(
            &board,
            "m".repeat(9_000),
            agenda_body,
            sessions_body.clone(),
            monitors_body.clone(),
        );
        assert!(
            !state.contains("Sessions (id, lifecycle, result card)"),
            "{state}"
        );
        assert!(state.contains("Agenda and result summaries"), "{state}");

        let mut agenda_detail = String::from("Agenda and result summaries:\n");
        agenda_detail.push_str(&"d".repeat(2_000));
        let state = degrade_review_state(
            &board,
            "m".repeat(9_500),
            agenda_detail,
            sessions_body,
            monitors_body,
        );
        assert!(
            !state.contains(&"d".repeat(1_000)),
            "Agenda detail is dropped last: {state}"
        );
        assert!(state.contains("Agenda and result summaries"), "{state}");

        // The packet is a sibling block and survives every state cut.
        let messages = review_messages(&event, &[], &board, &[], &[], "");
        let packet = message_text(messages.last().expect("user"));
        assert!(packet.contains("<review>"), "{packet}");
        assert!(packet.contains("Bounded worker final report"), "{packet}");
    }

    #[test]
    fn the_prompt_carries_the_card_agenda_monitors_and_session_cards() {
        let board = view(vec![
            completed("tk-1", "edited src/deploy.yaml and rotated the token"),
            row(
                "tk-2",
                Stage::Working { queued: false },
                "running the tests",
            ),
        ]);
        // Generation 0: a ticket the person asked for.
        let event = ReviewEvent::for_row(board.rows().first().expect("row"), 7, 0).expect("event");
        let watches = vec![watch("disk /", 95.0, 90.0), watch("load", 1.0, 8.0)];
        let sessions = vec![
            hub_session("tk-1", "rotate token", SessionLifecycle::Idle),
            hub_session("tk-2", "run tests", SessionLifecycle::Running),
        ];
        let history = vec![
            ChatMessage::user("rotate the token"),
            ChatMessage::assistant("on it"),
        ];
        let messages = review_messages(&event, &history, &board, &watches, &sessions, "");
        assert_eq!(messages.len(), 4, "system + two history turns + user");
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[1].role, "user");
        assert_eq!(message_text(&messages[1]), "rotate the token");
        assert_eq!(messages[2].role, "assistant");
        assert_eq!(message_text(&messages[2]), "on it");

        let prompt = message_text(messages.last().expect("user"));
        assert!(prompt.contains("edited src/deploy.yaml"), "{prompt}");
        assert!(prompt.contains("tk-2 [Working]"), "agenda: {prompt}");
        assert!(prompt.contains("disk / = 95% (over limit)"), "{prompt}");
        assert!(
            prompt.contains("tk-2 [running] run tests"),
            "sessions: {prompt}"
        );
        assert!(!prompt.contains("tool_calls"));
        assert!(!prompt.contains("bash_exec"));
        assert!(!prompt.contains("ctx_percent"));
    }

    #[test]
    fn review_prompt_contains_full_report_and_each_acceptance_criterion() {
        let mut ticket = completed("tk-evidence", "short card");
        ticket.review_body = "summary line\nconclusion-table-marker: checks passed".into();
        ticket.acceptance = vec!["the conclusion table is present".into()];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        let prompt = review_text(&event, &[], &view(vec![ticket]), &[], &[], "");
        assert!(prompt.contains("conclusion-table-marker: checks passed"));
        assert!(prompt.contains("1. the conclusion table is present"));
        assert!(REVIEW_SYSTEM.contains("every listed acceptance criterion"));
        assert!(REVIEW_SYSTEM.contains("cannot see any worker's tool calls"));
    }

    #[test]
    fn the_review_prompt_states_the_legal_depends_on_targets() {
        // The review path parses with the strict rule (`parse_review` has no
        // Agenda ids to offer), so the prompt may name **one** id space. An
        // advisory "reference its Agenda ticket id" is a retry trap: the model
        // follows it, the strict parser refuses the round, and the same advice
        // is read back until the retry budget is gone.
        assert!(
            REVIEW_SYSTEM
                .contains("Every depends_on entry must be the id of a step in this same reply"),
            "{REVIEW_SYSTEM}"
        );
        assert!(
            REVIEW_SYSTEM
                .contains("a ticket already on the Agenda is refused and the whole plan fails"),
            "{REVIEW_SYSTEM}"
        );
        // And the advice for "this must run after the reviewed work" is prose in
        // the prompt, which is the only ordering the strict path can honour.
        assert!(
            REVIEW_SYSTEM.contains("written as an instruction in its prompt instead"),
            "{REVIEW_SYSTEM}"
        );
        // The pre-existing rule stays: the reviewed ticket is not a target.
        assert!(
            REVIEW_SYSTEM.contains("never depend on the ticket being reviewed"),
            "{REVIEW_SYSTEM}"
        );
    }

    #[test]
    fn a_review_prompt_carries_the_memory_section_only_when_it_has_one() {
        let board = view(vec![completed("tk-1", "edited src/deploy.yaml")]);
        let event = ReviewEvent::for_row(&board.rows()[0], 1, 0).expect("event");
        let without = review_text(&event, &[], &board, &[], &[], "");
        assert!(
            !without.contains(aish_supervisor::memory::SECTION_HEADER),
            "{without}"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = aish_supervisor::memory::SupervisorMemory::at(
            dir.path()
                .join(aish_supervisor::memory::SUPERVISOR_MEMORY_FILE),
            aish_security::secret::SecretScanner::new(&[]),
        )
        .expect("store");
        memory
            .remember(
                aish_supervisor::memory::MemoryKind::Preference,
                "prefers short diffs",
                aish_supervisor::memory::MemorySource::Person,
                None,
                None,
            )
            .expect("remember");
        let block = memory.context_block(aish_supervisor::memory::CONTEXT_BLOCK_BYTES);
        let messages = review_messages(&event, &[], &board, &[], &[], &block);
        let last = messages.last().expect("user turn");
        let with = message_text(last);
        assert_eq!(with.matches("<supervisor-memory>").count(), 1, "{with}");
        let memory_at = with.find(aish_supervisor::memory::SECTION_HEADER).unwrap();
        let agenda = with.find("Agenda and result summaries").unwrap();
        let review = with.find("<review>").unwrap();
        assert!(memory_at < agenda && agenda < review, "{with}");
        let Some(MessageContent::Blocks(blocks)) = &last.content else {
            panic!("the final turn must carry separate state and review blocks");
        };
        assert_eq!(blocks.len(), 2);
        assert!(matches!(
            &blocks[0],
            ContentBlock::Text { text } if text.starts_with("<state>")
        ));
        assert!(matches!(
            &blocks[1],
            ContentBlock::Text { text } if text.starts_with("<review>")
        ));
    }

    #[test]
    fn the_review_prompt_is_bounded() {
        let board = view(
            (0..40)
                .map(|n| {
                    row(
                        &format!("tk-{n}"),
                        Stage::Person(PersonAction::Review),
                        &"long card ".repeat(400),
                    )
                })
                .collect(),
        );
        let event = ReviewEvent::for_row(&board.rows()[0], 1, 0).expect("event");
        let watches: Vec<_> = (0..40)
            .map(|_| watch(&"name ".repeat(40), 1.0, 2.0))
            .collect();
        let sessions: Vec<_> = (0..40)
            .map(|n| {
                hub_session(
                    &format!("tk-{n}"),
                    &"title ".repeat(40),
                    SessionLifecycle::Idle,
                )
            })
            .collect();
        // The dialogue is role-separated and sent as its own turn; its size is
        // the conversation's own budget, not this round's.
        let history = vec![ChatMessage::user("x".repeat(20_000))];
        let messages = review_messages(&event, &history, &board, &watches, &sessions, "");
        assert_eq!(messages[1].role, "user", "history keeps its role");
        assert_eq!(message_text(&messages[1]).len(), 20_000);

        let text = message_text(messages.last().expect("user"));
        let state = text
            .split_once("<state>\n")
            .and_then(|(_, rest)| rest.split_once("\n</state>"))
            .map(|(state, _)| state)
            .expect("a state block");
        assert!(state.len() <= MAX_STATE, "state {} bytes", state.len());
        assert!(
            text.contains("Bounded worker final report"),
            "the packet survives the cut"
        );
        assert!(text.contains("Active monitors"));
        assert!(text.contains("<review>"));
    }

    #[test]
    fn a_review_reply_keeps_plan_dependencies() {
        let raw = concat!(
            r#"{"message":"follow-up planned","accept":true,"steps":["#,
            r#"{"id":"a","title":"back up","prompt":"copy the token file","depends_on":[],"priority":1,"acceptance":[]},"#,
            r#"{"id":"b","title":"rotate","prompt":"rotate the token","depends_on":["a"],"priority":1,"acceptance":["staging healthy"]}"#,
            r#"]}"#
        );
        let reply = parse_review(raw).expect("valid reply");
        assert!(
            parse_review(&format!("Planned.\n```json\n{raw}\n```"))
                .unwrap()
                .accept
        );
        assert!(reply.accept);
        assert_eq!(reply.reply.message, "follow-up planned");
        assert_eq!(reply.steps().len(), 2);
        assert_eq!(reply.steps()[1].depends_on, vec!["a".to_string()]);
        assert_eq!(
            reply.steps()[1].acceptance,
            vec!["staging healthy".to_string()]
        );
    }

    #[test]
    fn a_review_without_accept_is_not_an_acceptance() {
        let raw = r#"{"message":"let me think","steps":[]}"#;
        let reply = parse_review(raw).expect("valid reply");
        assert!(!reply.accept, "absent accept must not finish work");
    }

    /// A card that only reports a spent turn budget is not a result. The round
    /// must not accept it, and the handback must narrow the task instead of
    /// re-sending it: quote the criteria that remain, and never ask for the
    /// whole ticket again.
    #[test]
    fn a_budget_exhausted_card_hands_back_a_narrowed_task() {
        let mut ticket = completed(
            "tk-budget",
            "out of turn budget (the 60-turn budget): the work is incomplete; last: analyzing crate 3",
        );
        ticket.acceptance = vec![
            "the parser test passes".to_string(),
            "the docs mention the new flag".to_string(),
        ];
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        assert!(event.card_is_budget_notice());

        // The model, seeing only a budget notice, says "not accepted" with no
        // per-criterion verdicts. That is a verdict about a report that does
        // not exist, so the check must still produce the narrowed list.
        let reply = ReviewReply {
            accept: false,
            reply: Reply {
                message: "the worker ran out of turns".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: Vec::new(),
        };
        let check = enforce_acceptance(&event, &reply);
        assert!(!check.accept, "a budget notice never ends a ticket");
        assert!(check.budget_exhausted);
        assert_eq!(check.gaps.len(), 2, "{:?}", check.gaps);
        assert!(
            check.gaps[0].contains("the parser test passes"),
            "{:?}",
            check.gaps
        );
        assert!(
            check.gaps[1].contains("the docs mention the new flag"),
            "{:?}",
            check.gaps
        );

        let brief = check.brief();
        // The brief quotes each criterion verbatim...
        assert!(brief.contains("the parser test passes"), "{brief}");
        assert!(brief.contains("the docs mention the new flag"), "{brief}");
        // ...and forbids replaying the whole ticket.
        assert!(brief.contains("不要从头重做"), "{brief}");
        assert!(brief.contains("只补"), "{brief}");
        assert!(
            !brief.contains("重新执行全部") && !brief.contains("重跑整个工单"),
            "the handback must not ask for a full rerun: {brief}"
        );

        // Against the real supervisor: the ticket stays open and the queued
        // input is the narrowed brief, not the model's sentence alone.
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "write the parser test", "th"));
        let live = supervisor.view().rows()[0].id.clone();
        supervisor
            .report(
                &live,
                Report {
                    state: ReportState::Blocked,
                    summary: "out of turn budget (the 60-turn budget): the work is incomplete; last: analyzing crate 3".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("blocked report accepted");
        let live_event = ReviewEvent::for_row(
            supervisor
                .view()
                .rows()
                .iter()
                .find(|row| row.id == live)
                .expect("row"),
            1,
            0,
        )
        .expect("event");
        assert!(live_event.card_is_budget_notice());
        let mut ledger = ReviewLedger::new();
        let outcome = apply(&live_event, &reply, &supervisor, &mut ledger);
        assert!(!outcome.accepted, "a spent budget is never accepted");
        assert!(outcome.returned, "lines: {:?}", outcome.lines);
        assert!(
            outcome
                .lines
                .iter()
                .any(|line| line.contains("轮次预算用尽")),
            "{:?}",
            outcome.lines
        );
        let queued = supervisor.take_inputs(&live).join("\n");
        assert!(queued.contains("the worker ran out of turns"), "{queued}");
        assert!(queued.contains("不要从头重做"), "{queued}");
        assert_ne!(
            supervisor
                .view()
                .rows()
                .iter()
                .find(|row| row.id == live)
                .expect("row")
                .stage,
            Stage::Ended,
            "the ticket stays open for the narrowed work"
        );
    }

    /// A ticket that listed no criteria is narrowed to its goal: the budget
    /// notice is still not an acceptance, and the handback still says what to
    /// produce.
    #[test]
    fn a_budget_exhausted_card_without_criteria_narrows_to_the_goal() {
        let ticket = completed(
            "tk-budget",
            "out of turn budget (the 60-turn budget): the work is incomplete",
        );
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        let reply = ReviewReply {
            accept: true,
            reply: Reply {
                message: String::new(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: Vec::new(),
        };
        let check = enforce_acceptance(&event, &reply);
        assert!(!check.accept, "a budget notice is never accepted");
        assert!(check.budget_exhausted);
        assert_eq!(check.gaps.len(), 1);
        assert!(
            check.gaps[0].contains("goal of tk-budget"),
            "{:?}",
            check.gaps
        );
        assert!(check.brief().contains("goal of tk-budget"));
    }

    /// An ordinary report that mentions an incomplete *feature* is a result,
    /// not a budget notice: the degradation must not fire on the word alone.
    #[test]
    fn a_report_about_an_incomplete_feature_is_not_a_budget_notice() {
        let ticket = completed(
            "tk-feature",
            "implemented the retry path; the streaming feature is incomplete by design",
        );
        let event = ReviewEvent::for_row(&ticket, 1, 0).expect("event");
        assert!(!event.card_is_budget_notice());
    }

    /// The review prompt carries the deferral clause only for a budget notice,
    /// so an ordinary review is byte-identical to a build without it.
    #[test]
    fn the_budget_deferral_clause_is_added_only_for_a_budget_notice() {
        let ordinary = view(vec![completed("tk-1", "rotated the token")]);
        let event = ReviewEvent::for_row(&ordinary.rows()[0], 1, 0).expect("event");
        let prompt = review_text(&event, &[], &ordinary, &[], &[], "");
        assert!(!prompt.contains(BUDGET_DEFERRAL), "{prompt}");

        let spent = view(vec![completed(
            "tk-2",
            "out of turn budget (the 60-turn budget): the work is incomplete",
        )]);
        let event = ReviewEvent::for_row(&spent.rows()[0], 1, 0).expect("event");
        let prompt = review_text(&event, &[], &spent, &[], &[], "");
        assert!(prompt.contains(BUDGET_DEFERRAL), "{prompt}");
        assert!(prompt.contains("do not demand a rerun"), "{prompt}");
    }

    #[test]
    fn the_shared_validator_still_applies_to_a_review() {
        // Unknown dependency: a plan the chat path would refuse must not be
        // dispatchable from an autonomous round either.
        let unknown = r#"{"message":"x","accept":true,"steps":[{"id":"a","title":"t","prompt":"p","depends_on":["nope"],"priority":0,"acceptance":[]}]}"#;
        let error = parse_review(unknown).unwrap_err();
        // The refusal names the offending edge, so the model reading it back can
        // repair the plan instead of repeating the reference.
        assert!(error.contains("depends on \"nope\""), "{error}");
        assert!(error.contains("Agenda"), "{error}");
        // A terse acceptance is an answer: the verdict is the content, and the
        // board writes its own completion line from the card.
        let terse =
            parse_review(r#"{"message":"","accept":true}"#).expect("a verdict alone counts");
        assert!(terse.accept);
        assert!(terse.reply.message.is_empty());
        // A round with no verdict, no words and nothing to do is not an answer.
        assert!(
            parse_review(r#"{"message":"","accept":false}"#).is_err(),
            "a rejection must say what to do instead"
        );
        // Not JSON at all. A review's answer is a decision, so prose — however
        // confident — carries none: a conversational turn may answer in words,
        // a review may not.
        let error = parse_review("I think it is done").unwrap_err();
        assert!(error.contains("no JSON object"), "{error}");
        assert!(parse_review("看起来完成了，可以接受。").is_err());
        // A `json` fence that holds prose has found a body and promised an
        // object, so it is a malformed review rather than a sentence: reading
        // it as a rejection would hand the worker words the model never gave.
        let fenced = parse_review("verdict\n```json\nlooks done to me\n```").unwrap_err();
        assert!(
            fenced.contains("invalid supervisor review object"),
            "{fenced}"
        );
        // A prose plan wrapped in a sentence is refused for the same reason the
        // conversational path refuses it: it is work the round did not submit.
        let wrapped = parse_review(
            r#"I would plan {"steps":[{"id":"a","title":"t","prompt":"p","depends_on":[],"priority":0,"acceptance":[]}]}"#,
        )
        .unwrap_err();
        assert!(wrapped.contains("embeds a JSON action"), "{wrapped}");
    }

    #[test]
    fn a_review_that_asks_for_session_work_does_not_run_it_silently() {
        // The review shape is the conversational shape, so a model may emit
        // `sessions`. A review sink has no session command: the operations are
        // dropped, and the round says so instead of leaving a board where the
        // model believes it stopped — or worse, deleted — something. An
        // autonomous round must never be able to remove a session, which is
        // why a `delete` here is reported as not run rather than honoured.
        let raw = r#"{"message":"clean up","accept":true,"sessions":[
            {"action":"stop","id":"tk-s-old"},
            {"action":"delete","id":"tk-s-gone"}]}"#;
        let reply = parse_review(raw).expect("valid reply");
        assert_eq!(reply.reply.sessions.actions.len(), 2);
        let has_delete = reply
            .reply
            .sessions
            .actions
            .iter()
            .any(|action| action.verb() == "delete");
        assert!(has_delete, "a delete must reach the sink as a delete");

        let board = view(vec![completed("tk-1", "did the thing")]);
        let mut ledger = ReviewLedger::new();
        let event = ledger.next(&board, 1).expect("an event");
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "do it", "th"));
        let outcome = apply(&event, &reply, &supervisor, &mut ledger);
        assert!(
            outcome
                .lines
                .iter()
                .any(|line| line.contains("不执行会话操作")),
            "{:?}",
            outcome.lines
        );
        // The line names the verb, so a person can see the removal was ignored
        // and repeat it from the board, where every operation has a key.
        assert!(
            outcome.lines.iter().any(|line| line.contains("delete")),
            "{:?}",
            outcome.lines
        );
        // A delete gets an explicit "nothing was removed" clause: it is the one
        // operation no later action can undo on the person's behalf.
        assert!(
            outcome
                .lines
                .iter()
                .any(|line| line.contains("没有删除任何会话")),
            "{:?}",
            outcome.lines
        );
    }

    #[test]
    fn a_handback_carries_the_goals_delegation_clause() {
        // Live regression: the person said `用 omp …`; the review handed the
        // work back with only its own words, the dispatcher found no agent in
        // them, and the retry started at the top of the ladder — codex failed on
        // a missing API key before omp got the follow-up.
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "用 omp 在 /tmp/x 写 hi.sh", "th"));
        let live = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.next_effect();
        supervisor
            .report(
                &live,
                Report {
                    state: ReportState::Ready,
                    summary: "created hi.sh".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("ready report");

        let board = supervisor.view();
        let mut ledger = ReviewLedger::new();
        let event = ledger.next(&board, 1).expect("an event");
        assert_eq!(event.goal, "用 omp 在 /tmp/x 写 hi.sh");
        let reply = parse_review(
            r#"{"message":"缺 stdout 原文，请补上","accept":false,"acceptance":[],"steps":[]}"#,
        )
        .expect("valid reply");
        apply(&event, &reply, &supervisor, &mut ledger);

        // The instruction the next turn will receive must still name omp.
        let queued = supervisor.take_inputs(&live);
        assert!(
            queued.iter().any(|text| text.contains("用 omp")),
            "the handback must keep the goal's delegation: {queued:?}"
        );
    }

    #[test]
    fn a_handback_does_not_also_plan_the_same_gaps() {
        // Observed live: one round answered `↶ 已交代继续` and `→ 新增 1 项后续
        // 议程`, so the missing sentence was handed back to the ticket *and*
        // queued as a fresh ticket that re-read the same report. Three such
        // levels ran on one `hello` task.
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "print hello", "th"));
        let live = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.next_effect();
        supervisor
            .report(
                &live,
                Report {
                    state: ReportState::Ready,
                    summary: "printed hello; see report.md".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("ready report accepted");

        let board = supervisor.view();
        let mut ledger = ReviewLedger::new();
        let event = ledger.next(&board, 1).expect("an event");
        let reply = parse_review(
            r#"{"message":"quote the time line beside the path","accept":false,"acceptance":[],"steps":[{"id":"s1","title":"quote it","prompt":"quote the time line","depends_on":[],"priority":0,"acceptance":[]}]}"#,
        )
        .expect("valid reply");
        let before = supervisor.view().rows().len();
        let outcome = apply(&event, &reply, &supervisor, &mut ledger);

        assert!(outcome.returned, "the ticket takes the work back");
        assert!(
            outcome.created.is_empty(),
            "a handback must not also create tickets: {:?}",
            outcome.created
        );
        assert_eq!(
            supervisor.view().rows().len(),
            before,
            "no new ticket may appear when the same round hands the work back"
        );
        // The dropped steps are still accounted for, so the reply's prose is
        // never the only record of what happened.
        assert!(
            outcome
                .lines
                .iter()
                .any(|line| line.contains("已并入本轮交代")),
            "{:?}",
            outcome.lines
        );
    }

    #[test]
    fn an_accepting_round_may_still_plan_follow_up_work() {
        // The other half of the rule: a plan is not forbidden, only made
        // exclusive with a handback. Work the result genuinely justifies still
        // reaches the board.
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "print hello", "th"));
        let live = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.next_effect();
        supervisor
            .report(
                &live,
                Report {
                    state: ReportState::Ready,
                    summary: "printed hello".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("ready report accepted");

        let board = supervisor.view();
        let mut ledger = ReviewLedger::new();
        let event = ledger.next(&board, 1).expect("an event");
        let reply = parse_review(
            r#"{"message":"done","accept":true,"acceptance":[],"steps":[{"id":"s1","title":"now a real follow-up","prompt":"write the README","depends_on":[],"priority":0,"acceptance":[]}]}"#,
        )
        .expect("valid reply");
        let outcome = apply(&event, &reply, &supervisor, &mut ledger);
        assert!(outcome.accepted, "the finished work is accepted");
        assert_eq!(outcome.created.len(), 1, "{:?}", outcome.lines);
    }

    #[test]
    fn a_review_reports_a_schedule_it_did_not_register() {
        let raw = r#"{"message":"check the CI","accept":true,"schedule":{"every":"30m","task":"check the CI"}}"#;
        let reply = parse_review(raw).expect("valid reply");
        assert!(reply.reply.schedule.is_none());
        assert_eq!(reply.reply.refused.len(), 1);
        let board = view(vec![completed("tk-1", "did it")]);
        let mut ledger = ReviewLedger::new();
        let event = ledger.next(&board, 1).expect("an event");
        let outcome = apply(&event, &reply, &Supervisor::new(), &mut ledger);
        assert!(
            outcome
                .lines
                .iter()
                .any(|line| line.contains("未注册定时任务")),
            "{:?}",
            outcome.lines
        );
    }

    #[test]
    fn the_review_prompt_states_the_rules_the_validator_enforces() {
        // The prompt and the code have to agree: a review that asked for
        // `sessions` would be reported as ignored (the sink has no command for
        // one), so the prompt tells the model not to send them.
        assert!(
            REVIEW_SYSTEM.contains("Do not include a `sessions` array"),
            "{REVIEW_SYSTEM}"
        );
        // A review must also be told the irreversible verb is never its call,
        // because the parser accepts `delete` syntactically and only the sink
        // refuses it: prompt and sink have to agree.
        let delete_clause = "including `delete`, which is never performed without the person";
        assert!(REVIEW_SYSTEM.contains(delete_clause), "{REVIEW_SYSTEM}");
        assert!(
            REVIEW_SYSTEM.contains("may leave it empty"),
            "{REVIEW_SYSTEM}"
        );
    }

    #[test]
    fn the_review_prompt_requires_cross_evidence_consistency() {
        // A report can be internally contradictory (a memory usage larger than
        // total memory, a percentage over 100) and still read as evidence for a
        // single criterion. The prompt has to say that such a value is not
        // evidence, otherwise a review accepts work the person would reject.
        assert!(
            REVIEW_SYSTEM.contains("Cross-check the report's numbers against each other"),
            "{REVIEW_SYSTEM}"
        );
        assert!(
            REVIEW_SYSTEM.contains("is not evidence, and accepting it fails the review"),
            "{REVIEW_SYSTEM}"
        );
        assert!(
            REVIEW_SYSTEM.contains("State the contradiction when rejecting"),
            "{REVIEW_SYSTEM}"
        );
    }

    #[test]
    fn the_ledger_forgets_the_oldest_keys_but_stays_bounded() {
        let mut ledger = ReviewLedger::new();
        ledger.set_budget(Budget {
            max_rounds: u32::MAX,
            max_per_ticket: u8::MAX,
            ..Budget::default()
        });
        for n in 0..(SEEN_KEEP + 10) {
            let board = view(vec![completed(&format!("tk-{n}"), "done")]);
            assert!(ledger.next(&board, 1).is_some());
        }
        assert_eq!(ledger.rounds() as usize, SEEN_KEEP + 10);
        assert!(ledger.seen.len() <= SEEN_KEEP);
        // The newest key survives; the oldest ten fell out of the ring.
        let newest = format!("tk-{}", SEEN_KEEP + 9);
        assert!(ledger.has_seen(&event_key(
            &newest,
            ReviewKind::Completed,
            &format!("task {newest}"),
            "done",
            &[],
            &[],
            None,
        )));
        assert!(!ledger.has_seen(&event_key(
            "tk-0",
            ReviewKind::Completed,
            "task tk-0",
            "done",
            &[],
            &[],
            None,
        )));
    }
    #[test]
    fn changing_acceptance_changes_the_review_event_key() {
        let first = event_key(
            "tk-review",
            ReviewKind::Completed,
            "task",
            "done",
            &["writes tests".to_string()],
            &[],
            None,
        );
        let second = event_key(
            "tk-review",
            ReviewKind::Completed,
            "task",
            "done",
            &["updates docs".to_string()],
            &[],
            None,
        );
        assert_ne!(first, second);
    }

    #[test]
    fn changing_write_receipts_changes_the_review_event_key_without_order_sensitivity() {
        let base = completed("tk-review", "done");
        let mut first = base.clone();
        first.write_receipts = vec!["/tmp/work/report.md".to_string()];
        let mut second = base.clone();
        second.write_receipts = vec!["/tmp/work/other.md".to_string()];
        let first_key = ReviewEvent::for_row(&first, 1, 0).expect("event").key;
        let second_key = ReviewEvent::for_row(&second, 1, 0).expect("event").key;
        assert_ne!(
            first_key, second_key,
            "different confirmed receipts are different evidence"
        );

        let mut reordered = base.clone();
        reordered.write_receipts = vec![
            "/tmp/work/b.md".to_string(),
            "/tmp/work/report.md".to_string(),
            "/tmp/work/b.md".to_string(),
        ];
        let mut canonical = base.clone();
        canonical.write_receipts = vec![
            "/tmp/work/report.md".to_string(),
            "/tmp/work/b.md".to_string(),
        ];
        assert_eq!(
            ReviewEvent::for_row(&reordered, 1, 0).expect("event").key,
            ReviewEvent::for_row(&canonical, 1, 0).expect("event").key,
            "receipt order and duplicates must not change evidence identity"
        );

        let mut moved = first.clone();
        moved.workdir = Some("/tmp/work".to_string());
        assert_ne!(
            first_key,
            ReviewEvent::for_row(&moved, 1, 0).expect("event").key,
            "a changed resolved workdir is different evidence"
        );
    }

    // --- against the real supervisor state machine ---------------------------
    //
    // These drive `apply` through `impl ReviewSink for Supervisor`, i.e. the same
    // `accept`/`say`/`accept_plan` a panel key press reaches. What they assert is
    // what the shipped binary does: ticket ids, dependency release, and the fact
    // that a second review of one card changes nothing.

    use aish_supervisor::domain::{Actor, Report, ReportState, ThreadKey, Trigger, TriggerKind};
    use aish_supervisor::Supervisor;

    fn trigger(id: &str, text: &str, thread: &str) -> Trigger {
        Trigger {
            id: id.to_string(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: text.to_string(),
            thread: ThreadKey(thread.to_string()),
            acceptance: Vec::new(),
            at: 0,
        }
    }

    /// Run the ticket to `ready` with `summary`, as a worker turn would.
    ///
    /// The queued launch is drained first, exactly as the runtime does before a
    /// turn starts: otherwise "an effect is queued" would also be true for work
    /// that was never picked up, and the assertions about a hand-back could not
    /// tell the two apart.
    fn finish(supervisor: &Supervisor, ticket: &str, summary: &str) {
        while supervisor.next_effect().is_some() {}
        assert!(
            supervisor.assignment_started(ticket, false),
            "a slot must be free for {ticket}"
        );
        supervisor
            .report(
                ticket,
                Report {
                    state: ReportState::Ready,
                    summary: summary.to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("ready report accepted");
    }

    fn accept_reply(message: &str, steps: Vec<PlanStep>) -> ReviewReply {
        ReviewReply {
            accept: true,
            reply: Reply {
                message: message.to_string(),
                steps,
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: Vec::new(),
        }
    }

    fn step(id: &str, prompt: &str, depends_on: &[&str]) -> PlanStep {
        PlanStep {
            id: id.to_string(),
            title: format!("step {id}"),
            prompt: prompt.to_string(),
            depends_on: depends_on.iter().map(|dep| (*dep).to_string()).collect(),
            priority: 1,
            acceptance: Vec::new(),
        }
    }

    #[test]
    fn an_accepted_review_ends_the_ticket_and_releases_its_dependents() {
        let supervisor = Supervisor::new();
        // Two different threads: a second request on the same thread is a
        // follow-up on the same ticket, which is not what a dependency needs.
        supervisor.receive(&trigger("h1", "first", "th-1"));
        supervisor.receive(&trigger("h2", "second", "th-2"));
        let rows = supervisor.view().rows().to_vec();
        let (first, second) = (rows[0].id.clone(), rows[1].id.clone());
        supervisor.set_prereqs(&second, vec![first.clone()]);
        finish(&supervisor, &first, "did the first thing");

        let event = ReviewEvent::for_row(
            supervisor
                .view()
                .rows()
                .iter()
                .find(|row| row.id == first)
                .expect("first is a row"),
            1,
            0,
        )
        .expect("it reported ready");
        assert_eq!(event.kind, ReviewKind::Completed);
        let mut ledger = ReviewLedger::new();
        let outcome = apply(
            &event,
            &accept_reply("done", Vec::new()),
            &supervisor,
            &mut ledger,
        );

        assert!(outcome.accepted, "lines: {:?}", outcome.lines);
        assert!(outcome.created.is_empty());
        let view = supervisor.view();
        assert!(
            view.rows()
                .iter()
                .find(|row| row.id == first)
                .expect("row")
                .stage
                == Stage::Ended,
            "an accepted ticket is over"
        );
        assert!(
            !view
                .rows()
                .iter()
                .find(|row| row.id == second)
                .expect("row")
                .waiting_on
                .contains(&first),
            "the dependent is released: {:?}",
            view.rows()
        );
    }

    #[test]
    fn an_accepted_review_shows_each_criterion_evidence_line() {
        let supervisor = Supervisor::new();
        supervisor.receive(&Trigger {
            acceptance: vec!["the parser test passes".to_string()],
            ..trigger("h1", "fix parser", "th-evidence")
        });
        let ticket = supervisor.view().rows()[0].id.clone();
        finish(
            &supervisor,
            &ticket,
            "parser tests pass: 38 passed / 0 failed",
        );
        let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0).expect("event");
        let reply = ReviewReply {
            accept: true,
            reply: Reply {
                message: "done".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: vec![CriterionVerdict {
                criterion: "the parser test passes".to_string(),
                met: true,
                evidence: "cargo test: 38 passed / 0 failed".to_string(),
            }],
        };
        let mut ledger = ReviewLedger::new();
        let outcome = apply(&event, &reply, &supervisor, &mut ledger);
        assert!(outcome.accepted, "lines: {:?}", outcome.lines);
        assert!(
            outcome.lines.iter().any(|line| line.contains("验收 1/1 ✓")
                && line.contains("the parser test passes")
                && line.contains("cargo test: 38 passed / 0 failed")),
            "accepted review must show per-criterion evidence: {:?}",
            outcome.lines
        );
    }

    #[test]
    fn a_rejected_review_returns_the_session_and_keeps_the_ticket_open() {
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "write the test", "th"));
        let ticket = supervisor.view().rows()[0].id.clone();
        finish(&supervisor, &ticket, "wrote a helper instead of the test");

        let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0).expect("ready");
        let reply = ReviewReply {
            accept: false,
            reply: Reply {
                message: "the ask was a test, not a helper".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: Vec::new(),
        };
        let mut ledger = ReviewLedger::new();
        let outcome = apply(&event, &reply, &supervisor, &mut ledger);
        assert!(!outcome.accepted);
        assert!(outcome.returned, "lines: {:?}", outcome.lines);
        let row = supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.id == ticket)
            .expect("row")
            .clone();
        assert_ne!(row.stage, Stage::Ended);
        // `say` delivered the instruction: the effect is queued and the input
        // is there, which is what "back to a worker" means.
        assert!(
            supervisor.next_effect().is_some(),
            "a delivery must be queued for the hand-back"
        );
        assert!(outcome.lines.iter().any(|line| line.starts_with('↶')));
    }

    #[test]
    fn a_follow_up_plan_keeps_its_dependencies_and_records_its_generation() {
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "rotate the token", "th"));
        let ticket = supervisor.view().rows()[0].id.clone();
        finish(&supervisor, &ticket, "rotated staging only");

        let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0).expect("ready");
        let steps = vec![
            step("backup", "copy the token file", &[]),
            step("rotate", "rotate the token", &["backup"]),
        ];
        let mut ledger = ReviewLedger::new();
        let outcome = apply(
            &event,
            &accept_reply("staging done, prod left", steps),
            &supervisor,
            &mut ledger,
        );

        assert!(outcome.accepted);
        assert_eq!(outcome.created.len(), 2, "both steps are new tickets");
        let view = supervisor.view();
        let rotate = view
            .rows()
            .iter()
            .find(|row| row.title == "step rotate" || row.id == outcome.created[1])
            .expect("the dependent step exists");
        assert_eq!(
            rotate.waiting_on,
            vec![outcome.created[0].clone()],
            "the edge survived"
        );
        // Generation: the new tickets are one hop from the reviewed one.
        assert_eq!(ledger.generation_of(&outcome.created[0]), 1);
        assert_eq!(ledger.generation_of(&outcome.created[1]), 1);
    }

    #[test]
    fn replaying_one_review_creates_no_second_ticket() {
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "rotate the token", "th"));
        let ticket = supervisor.view().rows()[0].id.clone();
        finish(&supervisor, &ticket, "rotated staging");

        let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0).expect("ready");
        let steps = vec![step("verify", "check the health endpoint", &[])];
        let reply = accept_reply("now verify", steps.clone());
        let mut ledger = ReviewLedger::new();
        let first = apply(&event, &reply, &supervisor, &mut ledger);
        assert_eq!(first.created.len(), 1);

        // The same review again — a replayed round, a restarted panel: the ids
        // are content-addressed, so nothing new appears.
        let second = apply(&event, &reply, &supervisor, &mut ledger);
        assert!(second.created.is_empty(), "replayed plan creates nothing");
        assert!(second.lines.iter().any(|line| line.contains("已在板上")));
        assert_eq!(supervisor.view().rows().len(), 2, "ticket + one follow-up");
    }

    #[test]
    fn a_finished_ticket_is_reviewed_once_per_card_across_ticks() {
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "do the thing", "th"));
        let ticket = supervisor.view().rows()[0].id.clone();
        finish(&supervisor, &ticket, "did the thing");

        let mut ledger = ReviewLedger::new();
        let first = ledger.next(&supervisor.view(), 10).expect("a round is due");
        assert_eq!(first.ticket, ticket);
        // The panel ticks at 2 Hz; every later tick sees the same card.
        for at in 11..20 {
            assert!(
                ledger.next(&supervisor.view(), at).is_none(),
                "tick {at} must not start a second round"
            );
        }
        assert_eq!(ledger.rounds(), 1);
    }

    #[test]
    fn a_second_report_on_the_same_ticket_earns_its_own_round_within_the_cap() {
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "do the thing", "th"));
        let ticket = supervisor.view().rows()[0].id.clone();
        finish(&supervisor, &ticket, "did the thing");
        let mut ledger = ReviewLedger::new();
        let first = ledger.next(&supervisor.view(), 1).expect("first card");
        assert_eq!(first.kind, ReviewKind::Completed);

        // Rejected and handed back; the worker reports again with new words.
        let reply = ReviewReply {
            accept: false,
            reply: Reply {
                message: "not enough".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: Vec::new(),
        };
        apply(&first, &reply, &supervisor, &mut ledger);
        let _ = supervisor.next_effect();
        finish(&supervisor, &ticket, "did the thing and the test");

        let second = ledger
            .next(&supervisor.view(), 2)
            .expect("a new card is a new round");
        assert_eq!(second.ticket, ticket);
        assert_ne!(second.key, first.key);
        // The cap holds: a third card on this ticket is a person's problem.
        assert_eq!(ledger.ticket_rounds(&ticket), 2);
        // The second card is the ticket's LAST round: a further report would
        // have no round left to judge it, so the round neither hands back nor
        // pretends to accept — it reports the unevidenced work in CHAT, where
        // the person can act on a ticket with no rounds left.
        assert!(second.is_last_round());
        let settled = apply(&second, &reply, &supervisor, &mut ledger);
        assert!(
            !settled.accepted,
            "no criteria were evidenced: {:?}",
            settled.lines
        );
        assert!(!settled.returned, "lines: {:?}", settled.lines);
        assert!(
            settled.lines.iter().any(|line| line.contains("最后一轮")),
            "the person is told the rounds are gone: {:?}",
            settled.lines
        );
        assert_ne!(
            supervisor
                .view()
                .rows()
                .iter()
                .find(|row| row.id == ticket)
                .expect("row")
                .stage,
            Stage::Ended,
            "un-accepted work is not ended on a last-round doubt"
        );
        assert!(
            ledger.next(&supervisor.view(), 3).is_none(),
            "per-ticket cap stops a further review"
        );
    }

    /// A last round whose criteria are all evidenced accepts the work even if
    /// the model's verdict bit says no: the evidence is what the ticket asked
    /// for, and there is no further round in which to change the answer. One
    /// round earlier the same verdict keeps the ticket open.
    #[test]
    fn a_last_round_accepts_fully_evidenced_work_despite_a_negative_verdict() {
        let supervisor = Supervisor::new();
        supervisor.receive(&Trigger {
            acceptance: vec!["the token file is rewritten".to_string()],
            ..trigger("h1", "rotate the token", "th")
        });
        let ticket = supervisor.view().rows()[0].id.clone();
        finish(
            &supervisor,
            &ticket,
            "src/deploy.yaml now carries the new token",
        );

        let reply = ReviewReply {
            accept: false,
            reply: Reply {
                message: "I am not fully sure".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: vec![CriterionVerdict {
                criterion: "the token file is rewritten".to_string(),
                met: true,
                evidence: "src/deploy.yaml now carries the new token".to_string(),
            }],
        };
        let mut ledger = ReviewLedger::new();
        let live = ledger.next(&supervisor.view(), 1).expect("first round");
        assert!(!live.is_last_round());
        assert_eq!(
            live.acceptance,
            vec!["the token file is rewritten".to_string()]
        );
        let outcome = apply(&live, &reply, &supervisor, &mut ledger);
        assert!(!outcome.accepted, "{:?}", outcome.lines);
        assert!(outcome.returned, "lines: {:?}", outcome.lines);
        let _ = supervisor.next_effect();

        // The worker reports again — a new card, since the content-addressed
        // key covers the report text — with the same evidence; the ticket's
        // last round must not hand it back a third time.
        finish(
            &supervisor,
            &ticket,
            "confirmation: src/deploy.yaml now carries the new token",
        );
        let last = ledger.next(&supervisor.view(), 2).expect("last round");
        assert!(last.is_last_round());
        let settled = apply(&last, &reply, &supervisor, &mut ledger);
        assert!(
            settled.accepted,
            "the last round accepts what the report evidences: {:?}",
            settled.lines
        );
    }

    /// A criterion that stays unevidenced is handed back while rounds remain,
    /// and settled with its gaps named in CHAT on the ticket's last round: a
    /// handback there would ask for a report nobody would read.
    #[test]
    fn a_last_round_names_the_gaps_in_chat_instead_of_handing_back() {
        let supervisor = Supervisor::new();
        supervisor.receive(&Trigger {
            acceptance: vec!["the report states the return code".to_string()],
            ..trigger("h1", "probe the toolchain", "th")
        });
        let ticket = supervisor.view().rows()[0].id.clone();
        finish(
            &supervisor,
            &ticket,
            "probed the toolchain and saved the log",
        );

        let mut ledger = ReviewLedger::new();
        let first = ledger.next(&supervisor.view(), 1).expect("first round");
        assert!(!first.is_last_round(), "two rounds per ticket by default");
        assert_eq!(
            first.acceptance,
            vec!["the report states the return code".to_string()],
            "the ticket's own criterion reaches the round"
        );
        let reply = ReviewReply {
            accept: false,
            reply: Reply {
                message: "no return code in the report".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: vec![CriterionVerdict {
                criterion: "the report states the return code".to_string(),
                met: false,
                evidence: "the report names the log but no return code".to_string(),
            }],
        };
        // While a round remains, the same verdict still reaches the worker.
        let first_outcome = apply(&first, &reply, &supervisor, &mut ledger);
        assert!(first_outcome.returned, "lines: {:?}", first_outcome.lines);
        let _ = supervisor.next_effect();

        // The worker reports again without the missing evidence.
        finish(&supervisor, &ticket, "probed the toolchain again");
        let last = ledger.next(&supervisor.view(), 2).expect("last round");
        assert!(last.is_last_round());
        let outcome = apply(&last, &reply, &supervisor, &mut ledger);
        assert!(!outcome.returned, "lines: {:?}", outcome.lines);
        assert!(
            outcome.lines.iter().any(|line| line.contains("最后一轮")),
            "the person is told why it settled: {:?}",
            outcome.lines
        );
        assert!(
            outcome
                .lines
                .iter()
                .any(|line| line.contains("return code")),
            "and which criterion stayed unevidenced: {:?}",
            outcome.lines
        );
    }

    #[test]
    fn a_blocked_ticket_is_never_accepted_by_a_review() {
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "deploy it", "th"));
        let ticket = supervisor.view().rows()[0].id.clone();
        assert!(supervisor.assignment_started(&ticket, false));
        supervisor
            .report(
                &ticket,
                Report {
                    state: ReportState::Failed,
                    summary: "no credentials".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("failed report accepted");

        let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0).expect("exception");
        assert_eq!(event.kind, ReviewKind::Exception);
        let mut ledger = ReviewLedger::new();
        // Even a reply that says `accept` cannot finish stuck work: an exception
        // is a person's to close, and `accept` on it would be refused anyway.
        let outcome = apply(
            &event,
            &accept_reply("looks fine", Vec::new()),
            &supervisor,
            &mut ledger,
        );
        assert!(!outcome.accepted);
        assert!(
            supervisor
                .view()
                .rows()
                .iter()
                .all(|row| row.stage != Stage::Ended),
            "nothing ended"
        );
    }

    /// Settling is for finished work whose criteria are all evidenced. Stuck
    /// work on its last round is not accepted: ending a failure would hide it,
    /// so the doubt goes to CHAT like any other last-round uncertainty.
    #[test]
    fn a_last_round_does_not_accept_stuck_work() {
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "deploy it", "th"));
        let ticket = supervisor.view().rows()[0].id.clone();
        assert!(supervisor.assignment_started(&ticket, false));
        supervisor
            .report(
                &ticket,
                Report {
                    state: ReportState::Failed,
                    summary: "no credentials".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("failed report accepted");

        let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0)
            .expect("exception")
            .with_round(2, 2);
        assert!(event.is_last_round());
        let mut ledger = ReviewLedger::new();
        let outcome = apply(
            &event,
            &accept_reply("looks fine", Vec::new()),
            &supervisor,
            &mut ledger,
        );
        assert!(!outcome.accepted, "lines: {:?}", outcome.lines);
        assert!(!outcome.returned, "lines: {:?}", outcome.lines);
        assert!(
            outcome.lines.iter().any(|line| line.contains("最后一轮")),
            "the person is told the rounds are gone: {:?}",
            outcome.lines
        );
        assert!(
            supervisor
                .view()
                .rows()
                .iter()
                .all(|row| row.stage != Stage::Ended),
            "nothing ended"
        );
    }

    /// A ticket with no listed criteria is judged on the model's goal reading
    /// alone, so a last round cannot settle it: the person is the only other one
    /// who knows what the goal meant.
    #[test]
    fn a_last_round_does_not_settle_a_ticket_without_criteria() {
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "do the thing", "th"));
        let ticket = supervisor.view().rows()[0].id.clone();
        finish(&supervisor, &ticket, "did something");
        let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0)
            .expect("ready")
            .with_round(2, 2);
        assert!(event.acceptance.is_empty());
        let mut ledger = ReviewLedger::new();
        let reply = ReviewReply {
            accept: false,
            reply: Reply {
                message: "this is not what was asked".to_string(),
                steps: Vec::new(),
                watch: None,
                sessions: Default::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: Vec::new(),
        };
        let outcome = apply(&event, &reply, &supervisor, &mut ledger);
        assert!(!outcome.accepted, "lines: {:?}", outcome.lines);
        assert!(!outcome.returned, "lines: {:?}", outcome.lines);
        assert!(
            outcome
                .lines
                .iter()
                .any(|line| line.contains("not what was asked")),
            "the doubt survives in CHAT: {:?}",
            outcome.lines
        );
    }

    #[test]
    fn the_ledger_bounds_a_chain_that_keeps_creating_work() {
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "root task", "th"));
        let root = supervisor.view().rows()[0].id.clone();
        finish(&supervisor, &root, "root done");

        let mut ledger = ReviewLedger::new();
        ledger.set_budget(Budget {
            max_rounds: u32::MAX,
            max_per_ticket: u8::MAX,
            max_generation: 1,
            ..Budget::default()
        });
        // Generation 0 reviews and adds one step.
        let event = ledger.next(&supervisor.view(), 1).expect("root is due");
        assert_eq!(event.generation, 0);
        let created = apply(
            &event,
            &accept_reply("one more", vec![step("a", "do a", &[])]),
            &supervisor,
            &mut ledger,
        )
        .created;
        assert_eq!(created.len(), 1);

        // Generation 1 is reviewed and adds another: generation 2.
        let child = created[0].clone();
        finish(&supervisor, &child, "a done");
        let event = ledger.next(&supervisor.view(), 2).expect("child is due");
        assert_eq!(event.generation, 1);
        let created = apply(
            &event,
            &accept_reply("and more", vec![step("b", "do b", &[])]),
            &supervisor,
            &mut ledger,
        )
        .created;
        assert_eq!(created.len(), 1);

        // Generation 2 is past `max_generation`, so it waits for a person: the
        // chain has a fixed depth instead of inventing work forever.
        let grandchild = created[0].clone();
        finish(&supervisor, &grandchild, "b done");
        assert!(
            ledger.next(&supervisor.view(), 3).is_none(),
            "generation 2 is over the cap"
        );
        assert_eq!(ledger.generation_of(&grandchild), 2);
    }

    #[test]
    fn the_mandate_of_a_follow_up_is_the_reviewed_goal() {
        // A step created by a review belongs to the same request: its mandate
        // scope is the reviewed ticket's goal, so the approval policy judges it
        // against what the person actually asked for rather than against the
        // reviewer's prompt.
        let supervisor = Supervisor::new();
        supervisor.receive(&trigger("h1", "rotate the staging token", "th"));
        let ticket = supervisor.view().rows()[0].id.clone();
        finish(&supervisor, &ticket, "rotated staging");
        let event = ReviewEvent::for_row(&supervisor.view().rows()[0], 1, 0).expect("ready");
        assert_eq!(event.goal, "rotate the staging token");
        let mut ledger = ReviewLedger::new();
        let outcome = apply(
            &event,
            &accept_reply("verify", vec![step("verify", "check health", &[])]),
            &supervisor,
            &mut ledger,
        );
        assert_eq!(outcome.created.len(), 1);
        let follow_up = supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.id == outcome.created[0])
            .expect("the follow-up row")
            .clone();
        assert_eq!(follow_up.goal, "check health");
        assert_eq!(follow_up.thread, "th", "same thread as the reviewed work");
    }
}

#[cfg(test)]
mod verdict_length_tests {
    use super::*;

    /// A review's prose must not turn one verdict into a wall of CHAT.
    ///
    /// Observed live: a single `复盘通过` line wrapped five rows, pushing the
    /// round it described off screen.
    #[test]
    fn a_long_verdict_message_is_bounded_to_one_short_line() {
        let thesis = "报告已给出路径与结论，".repeat(40);
        let reply = ReviewReply {
            accept: true,
            reply: Reply {
                message: thesis,
                steps: Vec::new(),
                watch: None,
                sessions: aish_supervisor::hub::SessionBatch::default(),
                schedule: None,
                unschedule: Vec::new(),
                refused: Vec::new(),
                ignored_deps: Vec::new(),
            },
            criteria: Vec::new(),
        };
        let event = ReviewEvent {
            key: "k".to_string(),
            kind: ReviewKind::Completed,
            ticket: "tk-1".to_string(),
            title: "do the thing".to_string(),
            goal: "do the thing".to_string(),
            thread: "th".to_string(),
            card: "did it".to_string(),
            card_truncated: false,
            acceptance: Vec::new(),
            artifacts: Vec::new(),
            write_receipts: Vec::new(),
            workdir: None,
            budget_notice: false,
            generation: 0,
            at: 1,
            round: 1,
            max_rounds: 2,
        };
        let line = reply.verdict_line(&event, true);
        assert!(
            line.len() <= 300,
            "the verdict line must stay short, got {} bytes: {line}",
            line.len()
        );
        assert!(line.contains("复盘通过"), "{line}");
    }
}
