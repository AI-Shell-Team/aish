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

use aish_llm::{ChatMessage, ContentBlock, FunctionSpec, LlmSession, MessageContent, ToolSpec};
use aish_supervisor::stage::{PersonAction, Stage};
use aish_supervisor::watch::WatchItem;
use aish_supervisor::{PlanStep, TicketRow, View};

use crate::board_brain::Reply;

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
    "You have the final say on acceptance: set accept=true when the report supports the ticket goal and the work is complete. ",
    "Acceptance criteria are a checklist for your judgement, not a mechanical per-item gate: check each criterion against the report, and accept the work when it is complete even if wording differs, evidence lives in a saved report, or a minor reporting detail is missing. ",
    "Never infer a test passed or a file changed without report evidence. A test-pass claim needs the exact test command and pass/fail counts that are internally consistent. ",
    "Verifying the work is not your job: the worker already ran it, and your job is to read what it reported. If the report's evidence supports the goal and every listed acceptance criterion, accept. ",
    "Only evidence that is genuinely absent justifies a handback. A handback asks for exactly the missing evidence and nothing else: quote the criterion that lacks it and forbid re-running work the report already evidences. ",
    "When a summary must quote an upstream result, compare the original value and unit. A fresh sample is not evidence of an exact quote; reject mismatches or missing source evidence. ",
    "Cross-check the report's numbers against each other and against the ticket's own context: a value that contradicts the whole it belongs to (a memory usage larger than total memory, a percentage over 100) is not evidence, and accepting it fails the review. State the contradiction when rejecting. ",
    "A criterion phrased as a demand for full text is satisfied by a saved file plus the decisive lines — always, whether or not this card was cut: the report names the saved file (report.md or report.txt inside the ticket's work directory) AND quotes the decisive lines beside it. Refuse only when one of the two is absent, and say which — never because the card itself was short or cut. ",
    "`acceptance` is advisory: list each criterion you checked with met/evidence; exact quoting is optional and your accept decision is authoritative, not a per-item mechanical gate. A ticket with no listed criteria needs no acceptance array. ",
    "If no acceptance criteria are listed, judge only the stated goal conservatively. ",
    "When work is blocked or failed, accept=false and put the smallest unblocking instruction in `message`; do not add steps to reject work. ",
    "Each step is ",
    r#"{"id":"stable-short-id","title":"short title","prompt":"worker instructions","depends_on":[],"priority":0,"acceptance":[]}"#,
    ". Express order among the new steps with depends_on; never depend on the ticket being reviewed, it is already being finished. ",
    "Every depends_on entry must be the id of a step in this same reply; an id from an earlier reply, a session id, an invented name or a ticket already on the Agenda is refused and the whole plan fails, so a follow-up that must wait for the reviewed work is written as an instruction in its prompt instead. ",
    "Never repeat work the report supports as done, never invent a step the report does not justify, and never claim anything has started. ",
    "A handback and a plan are alternatives, not a pair: when the work is not accepted, hand it back to the same ticket and add no steps — follow-up steps are allowed only when accept=true and the result justifies work beyond this ticket. ",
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

mod acceptance;
mod event;
mod ledger;
mod parse;
mod reviewer;
mod verdict;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod verdict_length_tests;

pub use self::acceptance::{enforce_acceptance, AcceptanceCheck};
pub use self::event::{ReviewEvent, ReviewKind};
pub use self::ledger::{Budget, ReviewLedger};
pub use self::parse::parse_review;
pub use self::reviewer::review;
pub use self::verdict::{
    accept_review_on, apply, review_criteria_lines, CriterionVerdict, ReviewOutcome, ReviewReply,
    ReviewSink,
};

#[cfg(test)]
pub(crate) use self::acceptance::{saved_report_evidence, SavedReport};
#[cfg(test)]
pub(crate) use self::event::event_key;
#[cfg(test)]
pub(crate) use self::reviewer::{
    agenda, degrade_review_state, review_messages, review_tool, REVIEW_TOOL,
};
pub(crate) use self::reviewer::{bounded, bounded_display, MAX_TITLE_IN_LINE, MAX_VERDICT_MESSAGE};
