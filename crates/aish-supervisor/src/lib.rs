//! The supervisor: one place where tickets are created, advanced and ended.
//!
//! Every mutation goes through a command on this type, so there is exactly one
//! writer for each piece of state. Commands are synchronous and side-effect
//! free beyond their own fields: what the outside world should do becomes an
//! [`Effect`] on the queue, executed afterwards.
//!
//! The front end calls [`Supervisor::view`] and gets an immutable projection;
//! it never inspects the store.

pub mod acp;
pub mod agent_stream;
pub mod agents;
pub mod approvals;
pub mod card;
pub mod daemon;
pub mod decision;
pub mod domain;
pub mod engine;
pub mod escalate;
pub mod explore;
pub mod hub;
pub mod judge;
pub mod memory;
pub mod notice;
pub mod plan;
pub mod proactive;
pub mod process;
pub mod runtime;
pub mod scripted;
pub mod session;
pub mod stage;
pub mod store;
pub mod verify;
pub mod watch;
pub mod watchdog;
pub mod workdir;
pub mod worker_channel;

mod supervisor_ops;

use parking_lot::Mutex;
use std::time::{Duration, Instant};

use crate::decision::{Decision as DecisionRecord, DecisionState, NewDecision};
use crate::domain::{
    Assignment, AssignmentState, Basis, Decision, Mandate, Report, ReportState, Strength,
    ThreadKey, Ticket, TicketInput, Trigger,
};
use crate::engine::{decide, Effect, EffectQueue, Outcome, QueuedEffect};
use crate::session::SessionTable;
use crate::stage::{
    can_retry_in, dependency_detail, dependency_held, prereq_wait, prereqs_satisfied,
    ticket_stage_in, PersonAction, Stage,
};
use crate::watch::{WatchBreach, WatchItem, WatchOrigin, WatchSpec};

/// How many automatic retries a failed ticket gets before a person is asked.
///
/// `aish_config::SupervisorConfig::max_attempts` is the same number; the
/// supervisor crate cannot depend on the config crate (it is a leaf), so this
/// is the fallback and the config value governs when a caller installs it.
pub const DEFAULT_MAX_ATTEMPTS: u8 = 2;

/// Id prefix of the input a retry pushes for the *next* attempt.
///
/// It shares the `retry-` shape a person's press produces, so every test that
/// asks "did a person speak?" has to exclude it by this prefix rather than by
/// the shorter one (`has_person_input`, `waits_for_person`'s counterpart in
/// `retry_failed_within_budget`).
pub const AUTO_RETRY_PREFIX: &str = "retry-auto-";

/// Prefix of an input that continues a ticket instead of restarting it.
///
/// Both writers are `Supervisor::say`: a person's message from the board, and
/// the reviewer's hand-back (`board_review::apply`). One prefix because they are
/// one kind of turn — the next one answers work that already ran, and
/// [`Supervisor::take_inputs`] hands it the previous result for that.
pub const SAY_PREFIX: &str = "say-";

/// A ticket as the panel shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketRow {
    /// Stable id.
    pub id: String,
    /// One line.
    pub title: String,
    /// Derived stage.
    pub stage: Stage,
    /// Whether retry applies.
    pub retryable: bool,
    /// The latest report's summary, if any.
    pub detail: String,
    /// The question blocking it, if any.
    pub question: Option<String>,
    /// The thread its messages belong to, so the panel can address it.
    pub thread: String,
    /// Who ran the ticket's latest assignment: `aish`, an external agent's
    /// name, or empty when nothing has run yet.
    ///
    /// Which worker did the work is the first thing a person checks when a
    /// result looks wrong, so the panel shows it on the ticket's card.
    pub worker: String,
    /// The ticket's creating ask (its first input), the goal the worker was
    /// given. Shown in the detail zone so the report can be judged against
    /// what was actually asked.
    pub goal: String,
    /// Acceptance criteria the result must be checked against.
    pub acceptance: Vec<String>,
    /// Full bounded worker result body, kept separate from the one-line detail.
    pub review_body: String,
    /// Dispatch urgency; the queue starts higher numbers first. Zero for work
    /// nobody ranked, which keeps a plain request at the front of its own
    /// arrival order.
    pub priority: u8,
    /// Unix seconds the ticket started, so the detail zone can say how long
    /// the work has been going. `0` when the ticket never recorded one.
    pub started_at: u64,
    /// The prerequisite that will never deliver, when one is holding this
    /// ticket. Empty when nothing blocks it.
    ///
    /// The board shows it on the card so "why is this not running" is answered
    /// without opening the dependency's own row.
    pub blocked_by: String,
    /// Whether a prerequisite — not this ticket's own work — is what holds it.
    ///
    /// Such a row also reads as `Blocked`, which is right for the board and
    /// wrong for anything that acts on a *result*: the work never started, so
    /// there is no report to review, no card to accept, and the message a
    /// send-back would queue is dropped by `next_effect` because the launch can
    /// never run. The remedy belongs to the prerequisite's own ticket, which is
    /// why an autonomous reviewer must skip these rows instead of spending a
    /// round on them (`aish_shell::board_review`).
    pub dependency_held: bool,
    /// The prerequisites still in flight, in declaration order. Empty when the
    /// ticket is not held (or when every prerequisite already delivered).
    ///
    /// Separate from [`Self::blocked_by`] because the two answer different
    /// questions: `blocked_by` names a dependency that will *never* deliver,
    /// while this lists the ones still on their way. A board that only had the
    /// failed case could not draw "waiting on ②" for ordinary queued work.
    pub waiting_on: Vec<String>,
    /// Project directory named by the ticket's history; empty when none was
    /// requested. Display-only: it does not affect where the worker runs.
    pub workdir: String,
}

/// The whole panel state, as data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View {
    /// Tickets, needing-a-person first, then by insertion order.
    rows: Vec<TicketRow>,
    /// Effects waiting to run; non-zero means work is in flight.
    pending_effects: usize,
}

impl View {
    /// Assemble a view from its parts (the wire conversion uses this; the
    /// supervisor itself always builds one from live state).
    pub fn from_parts(rows: Vec<TicketRow>, pending_effects: usize) -> Self {
        Self {
            rows,
            pending_effects,
        }
    }

    /// The rows, in display order.
    pub fn rows(&self) -> &[TicketRow] {
        &self.rows
    }

    /// Rows that need a person.
    pub fn needing_person(&self) -> impl Iterator<Item = &TicketRow> {
        self.rows.iter().filter(|row| row.stage.needs_person())
    }

    /// How many tickets need a person.
    pub fn waiting_count(&self) -> usize {
        self.needing_person().count()
    }

    /// How many tickets are still open.
    pub fn open_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|row| row.stage != Stage::Ended)
            .count()
    }

    /// How many effects are waiting to run.
    pub fn pending_effects(&self) -> usize {
        self.pending_effects
    }

    /// Whether anything is in flight, i.e. whether the UI should animate.
    pub fn is_busy(&self) -> bool {
        self.pending_effects > 0
            || self
                .rows
                .iter()
                .any(|row| matches!(row.stage, Stage::Working { queued: false }))
    }

    /// One-line status for a status bar.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.waiting_count() > 0 {
            parts.push(format!("{} needs you", self.waiting_count()));
        }
        if self.pending_effects > 0 {
            parts.push(format!("{} queued", self.pending_effects));
        }
        parts.join(" · ")
    }
}

/// Why an operation was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// No ticket with that id.
    UnknownTicket(String),
    /// The ticket is already over.
    AlreadyEnded(String),
    /// The action does not apply in this state.
    NotApplicable(&'static str),
}

impl std::fmt::Display for Refusal {
    /// One sentence a person can read, for CHAT and for the IPC error string.
    ///
    /// The daemon used to send `format!("{refusal:?}")` over the wire, so a
    /// spent relay budget surfaced as `NotApplicable("relay budget spent; …")`
    /// — a debug shape, not a sentence. Every command goes through that
    /// stringify, so the fix belongs here rather than in one request arm.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::UnknownTicket(id) => write!(f, "no such ticket: {id}"),
            Refusal::AlreadyEnded(id) => write!(f, "ticket {id} is already over"),
            Refusal::NotApplicable(reason) => write!(f, "{reason}"),
        }
    }
}

/// Maximum concurrent workers; one extra slot is reserved for the person.
pub use agents::{Agent, Availability, Consent, Failure, Readiness};
pub use escalate::{
    choose, choose_consenting, choose_with, delegation_clause, eligible, escalate,
    escalate_consenting, is_hard, plan, plan_consenting, plan_consenting_explained, plan_with,
    requested_agent, Choice, EscalatingExecutor, Plan,
};
pub use explore::{
    ExploreCandidate, ExploreControls, ExploreMemory, ExplorePolicy, ExploreRecord, ExploreRefusal,
};
pub use hub::{
    HubSession, SessionAction, SessionBatch, SessionLifecycle, SessionRefusal, SessionWait,
};
pub use plan::{parse_plan, parse_plan_detailed, parse_plan_with_known, PlanError, PlanStep};
pub use runtime::{Delivery, Executor, PassOutcome, Runtime};
pub use store::{period_label, Location, Persisted, Store, TimerKind, TimerSpec};
pub use verify::{parse_verdict, trust, Trust, Verdict};
pub use workdir::{with_working_directory_hint, working_directory_from_text};

pub const MAX_WORKERS: usize = 3;

/// Id prefix marking a decision the risk policy reached on its own.
///
/// Auto verdicts share the [`Decision`] list with human approvals so there is
/// one durable record of every gate, and the prefix is what tells them apart
/// without erasing the tool name a decision also has to carry.
pub const AUTO_ID_PREFIX: &str = "au-";

/// Id prefix marking the question an undo raises.
///
/// An undone automatic decision becomes a *person's* question, so it must not be
/// filed in the automatic column beside the record it is undoing.
pub const AUTO_UNDO_PREFIX: &str = "au-undo-";

/// How long an auto decision can still be undone, in seconds.
pub const AUTO_UNDO_WINDOW_SECS: u64 = 60;

/// How many auto decisions the panel keeps.
pub const AUTO_KEEP: usize = 50;

/// How many ended non-timer tickets stay on the board.
pub const TICKET_HISTORY_KEEP: usize = 100;

/// How many completed runs per timer are kept in history.
pub const TIMER_RUN_KEEP: usize = 50;

/// Maximum timer ids whose run history is retained before unregistered ids go.
const MAX_TIMER_RUN_KEYS: usize = 200;

/// Supervisor state, shared with the modules that implement its commands.
///
/// `hub` (session lifecycle) and `runtime` (dispatch) are separate files that
/// mutate the same state, so the fields the commands touch are crate-visible:
/// the alternative is a second lock or a copy, and both would let the state and
/// the code disagree.
#[derive(Debug)]
pub(crate) struct State {
    pub(crate) tickets: Vec<Ticket>,
    pub(crate) queue: EffectQueue,
    /// Tickets currently holding a worker slot.
    pub(crate) running: Vec<String>,
    /// Periodic tasks the user registered; the daemon fires them on schedule.
    timers: Vec<crate::store::TimerSpec>,
    /// Approval questions and their answers, oldest first.
    decisions: Vec<DecisionRecord>,
    /// When each pending question's live wait ends, in epoch seconds.
    ///
    /// A worker parked on an approval is not producing output, and the stall
    /// clock must not count that wait as silence — but only while somebody is
    /// actually waiting. The entry expires with the wait, so a question that
    /// timed out stops shielding the ticket from stall recovery.
    awaited_until: std::collections::HashMap<String, u64>,
    /// How many questions have ever been raised for each content-addressed
    /// subject. Kept apart from `decisions` on purpose: the history is trimmed,
    /// so a counter derived from the remaining rows would hand an id out a
    /// second time while a pending undo question still carries it.
    decision_epochs: std::collections::HashMap<String, u32>,
    /// Monitored values the daemon samples.
    watch: Vec<WatchItem>,
    /// The last few shell command outcomes, for the `cmdfail` watch. The shell
    /// is the only process that sees the person's commands, so the outcomes
    /// arrive through the same IPC as everything else and the rate is computed
    /// here, next to the watch it feeds.
    command_window: crate::watch::CommandWindow,
    /// The supervisor's own lines in the conversation, oldest first.
    notices: Vec<crate::notice::Notice>,
    /// What the exploration plugin has proposed, been refused, and which
    /// shipped signals a person removed. Lives with the rest of the durable
    /// state so a restart does not re-ask a question already answered.
    explore: crate::explore::ExploreMemory,
    /// Standing approvals a person gave for one ticket; see [`ApprovalGrant`].
    ///
    /// Kept here rather than in the ticket because the gate asks "is this call
    /// already allowed" without owning the ticket, and because a ticket that
    /// ends takes its grants with it.
    grants: Vec<crate::decision::ApprovalGrant>,
    /// Per-timer failure streak and pause flag; see [`TimerHealth`].
    ///
    /// Beside the timers because it is about the schedule: a fire that could
    /// not run, or a turn that failed, is the timer's problem to stop repeating,
    /// not the ticket's to carry.
    timer_health: std::collections::HashMap<String, crate::store::TimerHealth>,
    /// Bounded completed-run history per timer id.
    pub(crate) timer_runs: std::collections::BTreeMap<String, Vec<crate::store::TimerRun>>,
    /// Lifetime completed-run totals per timer id.
    pub(crate) timer_run_totals: std::collections::BTreeMap<String, u64>,
    /// Proactive decision-plane runtime state (dedupe, cooldown, caps).
    proactive: crate::proactive::ProactiveState,
    /// Bounded audit log of proactive evaluations, including silence.
    proactive_log: Vec<crate::proactive::ProactiveLogEntry>,
    /// The stop switch of each ticket's running turn.
    ///
    /// A worker blocked in an approval is parked on a condvar, not polling
    /// anything: without an entry here, `stop_session` could only mark the
    /// ticket and the worker would sit out the whole stall timeout before
    /// noticing. The runtime registers a turn's token when it dispatches and
    /// clears it when the turn returns, so a stop can signal the exact turn
    /// that is running.
    cancels: std::collections::HashMap<String, crate::runtime::CancelToken>,
    /// Timer ids consumed by the current turn of each ticket, recorded when
    /// the prompt is taken so a report is attributed only to timers that turn
    /// actually ran.
    turn_timer_inputs: std::collections::HashMap<String, Vec<String>>,
    /// Timer ids attributed to each ticket's most recent finished turn, so an
    /// explicit retry inherits only the failed turn's timer (never an earlier
    /// one behind an intervening person turn).
    last_turn_timers: std::collections::HashMap<String, Vec<String>>,
}

/// Serialises [`Supervisor::save`] across every writer in the process.
///
/// A save is a snapshot followed by a write, and those two steps are not
/// atomic between threads: two callers can take their snapshots at different
/// times and land the writes in the opposite order, leaving an older snapshot
/// on disk. Both the daemon's request threads and its periodic pass loop save,
/// so the choke point is here, at the single funnel, rather than in a caller.
///
/// The lock is the outermost one: it is taken before the supervisor's state
/// lock (inside `export`) and before the store's connection lock (inside
/// `Store::save`), and nothing that already holds either one takes it.
static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The supervisor.
#[derive(Debug)]
pub struct Supervisor {
    pub(crate) state: Mutex<State>,
    /// Wakes an [`Supervisor::await_decision`] waiter when a decision is made.
    /// It lives beside the mutex, not inside it, because the wait has to
    /// release the state lock to whoever will answer.
    decide_cv: parking_lot::Condvar,
    /// Per-ticket watermark of the last observed line-output window. Lives
    /// here (not in `State`) because it is an observation of the outside
    /// world, not a fact about a ticket; see [`Supervisor::observe_output`].
    output_marks: crate::watchdog::OutputMarks,
    /// Per-ticket watermark of the last observed block window, the twin of
    /// [`Self::output_marks`]. The block ring is the second liveness signal;
    /// see [`Supervisor::observe_blocks`].
    block_marks: crate::watchdog::BlockMarks,
    /// Per-ticket loop tracks: the block ring's "the same call again" evidence.
    /// Beside the watermarks for the same reason — an observation of the
    /// worker's output, not a fact about the ticket.
    loop_marks: crate::watchdog::LoopMarks,
    /// Live worker sessions, shared with the executors that write them. Held as
    /// a handle (not inside `State`) because the workers update it on their own
    /// threads without a supervisor command behind every tool call.
    pub(crate) sessions: Mutex<SessionTable>,
    /// Which turn owns each ticket's session row, and whether the ticket may
    /// have one at all.
    ///
    /// A stopped ticket's worker may still be mid-turn and emit one last tool
    /// event; without this the event re-inserts the row, and the board shows a
    /// spinner for a session the person already closed. The same map is what
    /// lets a *legal* resume publish a fresh row: the generation is the only
    /// thing a writer is checked against, so reviving a ticket is a matter of
    /// moving the generation past every turn that already existed.
    session_generations: crate::session::GenerationSet,
    /// Tickets whose prerequisite result cards have already been handed to a
    /// worker. The cards are context for the *first* turn of a ticket, so
    /// injecting them on every `take_inputs` would repeat the same preamble
    /// after each follow-up message.
    ///
    /// Not persisted: after a restart a relaunched ticket gets its
    /// prerequisites' results again, which is exactly what the new worker needs.
    dependency_cards: Mutex<std::collections::HashSet<String>>,
    /// The re-dispatch budget and spacing, installed from config.
    retry_policy: Mutex<RetryPolicy>,
    /// The proactive policy installed by the host from config.
    proactive_policy: Mutex<crate::proactive::ProactivePolicy>,
}

/// How the supervisor budgets re-dispatches and spaces them out.
///
/// One value, set once from `supervisor:` config by both hosts, so the
/// in-process supervisor and the daemon cannot disagree about how many
/// attempts a ticket gets or how long the gap between them is. Keeping it in
/// `Supervisor` (not in each call site) is what makes the reviewed-failure
/// retry obey the same budget as the watchdog: the old code read a compiled-in
/// constant there and the configured number here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Re-dispatches a ticket may spend past its first attempt.
    max_attempts: u8,
    /// Seconds to wait after the first failure; each attempt doubles it.
    backoff_secs: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            backoff_secs: DEFAULT_RETRY_BACKOFF_SECS,
        }
    }
}

/// Longest backoff the doubling is allowed to reach, in seconds.
///
/// A cap rather than an unbounded product: with `max_attempts: 255` the naive
/// `2^attempts` overflows a `u64` and the "no delay" branch would fire, turning
/// the backoff into a hot loop. Five minutes is also the stall timeout, so a
/// retry never waits longer than a stall would take to notice.
pub const MAX_RETRY_BACKOFF_SECS: u64 = 300;

/// Default backoff after the first failure, in seconds.
pub const DEFAULT_RETRY_BACKOFF_SECS: u64 = 5;

impl RetryPolicy {
    /// A policy from the configured budget and backoff.
    pub fn new(max_attempts: u8, backoff_secs: u64) -> Self {
        Self {
            max_attempts,
            backoff_secs,
        }
    }

    /// The re-dispatch budget.
    pub fn max_attempts(self) -> u8 {
        self.max_attempts
    }

    /// How long to wait before the next turn, given how many attempts are
    /// already spent.
    ///
    /// Doubling, bounded: attempt 1 waits `backoff`, attempt 2 `2×backoff`, and
    /// everything past that the [`MAX_RETRY_BACKOFF_SECS`] ceiling. `attempts
    /// == 0` and `backoff == 0` both mean "no delay", which is what a config
    /// with the backoff switched off expects.
    pub fn delay_for(self, attempts: u8) -> std::time::Duration {
        if self.backoff_secs == 0 || attempts == 0 {
            return std::time::Duration::ZERO;
        }
        // `attempts` is a `u8`; shifting a u64 by 63 is defined, so the
        // saturation is the ceiling rather than a panic.
        let factor = 1u64
            .checked_shl(u32::from(attempts - 1))
            .unwrap_or(u64::MAX);
        let seconds = self
            .backoff_secs
            .saturating_mul(factor)
            .min(MAX_RETRY_BACKOFF_SECS);
        std::time::Duration::from_secs(seconds)
    }
}

impl Default for Supervisor {
    fn default() -> Self {
        Self::new()
    }
}

/// What an intake did to the ticket list, as opposed to what it was allowed to do.
///
/// [`Decision`] answers the policy question ("may this trigger start work?").
/// It cannot answer the question a caller has to report ("did anything
/// happen?"): the same `Accept` covers a fresh ticket, a message delivered to
/// the ticket that already owns the thread, and a timer fire skipped because
/// the ticket is waiting on a person. Only the last two queue nothing, and
/// before this type existed a `/delegate` for either printed "delegated" and
/// the person had no way to see the request had been swallowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntakeEffect {
    /// The policy did not allow the trigger; nothing was touched.
    Ignored,
    /// A new ticket was minted (the only effect that creates work).
    Created,
    /// The text joined the open ticket on the thread as a new turn.
    Followup,
    /// The open ticket already carried this trigger or this request text;
    /// nothing was queued because the work is already there.
    Duplicate,
    /// A timer fired behind a ticket waiting on a person; the fire was
    /// consumed without stacking a turn that would find nothing to run.
    SkippedTimer,
    /// The trigger ended the thread's open ticket.
    Stopped,
}

impl IntakeEffect {
    /// Whether a new ticket exists because of this intake.
    pub fn created(self) -> bool {
        self == IntakeEffect::Created
    }
}

/// The full answer to one intake: the policy decision, what it did, and which
/// ticket ids it touched.
///
/// `tickets` is empty exactly when nothing was touched (`Ignored`), and carries
/// the existing ticket's id for `Duplicate`/`Followup`/`SkippedTimer`/`Stopped`
/// so a caller can name what its request landed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiveOutcome {
    /// What the policy said.
    pub decision: Decision,
    /// What that decision did in practice.
    pub effect: IntakeEffect,
    /// The ticket ids this intake created or touched.
    pub tickets: Vec<String>,
}

impl ReceiveOutcome {
    /// Whether a new ticket was created.
    pub fn created(&self) -> bool {
        self.effect.created()
    }
}

/// What one `Delegate` did, as the caller reads it.
///
/// The daemon payload used to be `{"decision": "<Debug string>"}` and nothing
/// else, which could not separate the three outcomes a person needs apart: a
/// new ticket, a message merged into an open one, and a request the gate
/// accepted and then swallowed (the ticket already carries it, or a timer fire
/// stepped aside for a waiting ticket). `created` is the fact a caller reports;
/// `effect` names the case when it is false, and `tickets` names what the
/// request landed on.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct DelegateHandoff {
    /// The policy decision's `Debug` shape (`Accept(Mandate { .. })`,
    /// `Ignore("not_a_request")`, `Stop(_)`), kept for diagnostics.
    #[serde(default)]
    pub decision: String,
    /// Whether this call minted a new ticket.
    #[serde(default)]
    pub created: bool,
    /// Which intake case this was: `created`, `followup`, `duplicate`,
    /// `skipped_timer`, `stopped` or `ignored`.
    #[serde(default)]
    pub effect: String,
    /// Ticket ids this call created or touched, empty when it touched none.
    #[serde(default)]
    pub tickets: Vec<String>,
    /// Whether the request put work on the queue: a new ticket, or a turn
    /// delivered to an open one.
    ///
    /// Carried explicitly rather than derived from [`Self::effect`] by the
    /// reader, so the wire has one spelling of the rule and a caller that only
    /// wants to know "is my line going to run?" never parses a string.
    #[serde(default)]
    pub queued: bool,
}

impl DelegateHandoff {
    /// A request the open ticket on the thread already carries.
    ///
    /// Reported with `created: false` beside the ticket that holds it: the
    /// *request* was accepted, it just merged into work that already exists.
    /// The old `No duplicate trigger` made a `/delegate` caller believe its
    /// request had failed while the work was in fact running.
    pub fn duplicate(ticket: &str) -> Self {
        Self {
            // The gate is not consulted on this path: the daemon already knows
            // an open ticket carries the request, so inventing a decision
            // string would claim a check it never ran. `effect` and `tickets`
            // are the answer.
            decision: String::new(),
            created: false,
            effect: "duplicate".to_string(),
            tickets: vec![ticket.to_string()],
            queued: false,
        }
    }

    /// The handoff for a completed intake.
    pub fn from_outcome(outcome: &ReceiveOutcome) -> Self {
        Self {
            decision: format!("{:?}", outcome.decision),
            created: outcome.created(),
            effect: match outcome.effect {
                IntakeEffect::Created => "created",
                IntakeEffect::Followup => "followup",
                IntakeEffect::Duplicate => "duplicate",
                IntakeEffect::SkippedTimer => "skipped_timer",
                IntakeEffect::Stopped => "stopped",
                IntakeEffect::Ignored => "ignored",
            }
            .to_string(),
            tickets: outcome.tickets.clone(),
            queued: matches!(
                outcome.effect,
                IntakeEffect::Created | IntakeEffect::Followup
            ),
        }
    }

    /// Whether this request will actually run: a new ticket, or a turn
    /// delivered to an open one.
    ///
    /// False for a duplicate, a skipped timer fire, a stop and a refusal — the
    /// four cases that queued nothing and used to be reported as success.
    pub fn queued_work(&self) -> bool {
        self.queued
    }

    /// The one ticket this handoff is about, when it is about exactly one.
    ///
    /// `/delegate` reports a single ticket id, and a handoff that created or
    /// touched one names it. An intake that touched none (or a daemon that
    /// answered an older payload) has no id to print.
    pub fn single_ticket(&self) -> Option<&str> {
        match self.tickets.as_slice() {
            [only] => Some(only.as_str()),
            _ => None,
        }
    }

    /// Read a handoff from a response payload.
    ///
    /// A daemon that predates this payload answers `{"decision": "…"}`, which
    /// decodes as `created: false` with no ticket — the conservative reading,
    /// so an old daemon can never make a caller announce a ticket it did not
    /// create.
    pub fn from_payload(payload: serde_json::Value) -> Self {
        serde_json::from_value(payload).unwrap_or_default()
    }
}

/// Post a proactive notice immediately or queue it for the digest.
///
/// The caller holds the state lock.
fn notify_proactive_locked(
    state: &mut State,
    policy: &crate::proactive::ProactivePolicy,
    signal: &crate::proactive::ProactiveSignal,
    message: &str,
    now: u64,
) -> crate::proactive::ProactiveOutcome {
    if policy.digest_window_secs > 0 {
        let id = format!("pd-{}", signal.id);
        let already_queued = state
            .proactive
            .pending_digest
            .iter()
            .any(|item| item.id == id);
        if !already_queued {
            if state.proactive.pending_digest.len() >= crate::proactive::PROACTIVE_DIGEST_KEEP {
                return crate::proactive::ProactiveOutcome::Refused("digest_full".to_string());
            }
            state
                .proactive
                .pending_digest
                .push(crate::proactive::PendingDigest {
                    id,
                    signal_id: signal.id.clone(),
                    category: signal.category,
                    subject: signal.subject.clone(),
                    text: message.to_string(),
                    at: now,
                });
        }
        return crate::proactive::ProactiveOutcome::Digest;
    }
    let id = format!("n-proactive-{}", signal.id);
    post_notice_locked(
        state,
        crate::notice::Notice::board(id.clone(), message.to_string(), now),
    );
    if signal.category == crate::proactive::ProactiveCategory::Watch {
        if let Some(item) = state
            .watch
            .iter_mut()
            .find(|item| item.id == signal.subject)
        {
            item.note = "已提醒".to_string();
        }
    }
    crate::proactive::ProactiveOutcome::Notice(id)
}

fn push_proactive_log(
    state: &mut State,
    signal_id: String,
    category: crate::proactive::ProactiveCategory,
    decision: crate::proactive::ProactiveDecision,
    action: Option<crate::proactive::ProactiveAction>,
    outcome: crate::proactive::ProactiveOutcome,
    created_at: u64,
) {
    let seq = state
        .proactive_log
        .iter()
        .map(|entry| entry.seq)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    state
        .proactive_log
        .push(crate::proactive::ProactiveLogEntry {
            seq,
            signal_id,
            category,
            decision,
            action,
            outcome,
            created_at,
        });
    let excess = state
        .proactive_log
        .len()
        .saturating_sub(crate::proactive::PROACTIVE_LOG_KEEP);
    if excess > 0 {
        state.proactive_log.drain(..excess);
    }
}

/// Evaluate a proactive signal and append its decision to the audit log.
///
/// The caller holds the state lock and has already cloned the policy, so this
/// helper performs no locking and no IO.
fn record_proactive_signal_locked(
    state: &mut State,
    policy: &crate::proactive::ProactivePolicy,
    signal: crate::proactive::ProactiveSignal,
) -> Option<crate::proactive::ProactiveDecision> {
    if policy.mode == crate::proactive::ProactiveMode::Legacy {
        return None;
    }
    let now = if signal.observed_at == 0 {
        now_secs()
    } else {
        signal.observed_at
    };
    let open_cards = state
        .decisions
        .iter()
        .filter(|decision| decision.state.is_pending())
        .count();
    let mut decision =
        crate::proactive::evaluate(&signal, policy, &state.proactive, open_cards, now);
    if decision.verdict == crate::proactive::ProactiveVerdict::Act
        && decision.depth >= crate::proactive::ProactiveDepth::Ask
    {
        let thread = crate::domain::ThreadKey(format!("proactive:{}", signal.subject));
        if state
            .tickets
            .iter()
            .any(|ticket| !ticket.ended && ticket.thread == thread)
        {
            decision = crate::proactive::ProactiveDecision::suppressed(
                &signal,
                decision.depth,
                crate::proactive::SuppressionReason::OpenTicket,
                now,
            );
        }
    }
    state.proactive.last_evaluated_at = now;

    let signal_id = signal.id.clone();
    let category = signal.category;
    let mut outcome = crate::proactive::ProactiveOutcome::Logged;
    let mut action = None;
    let queue_slow = policy.mode == crate::proactive::ProactiveMode::Active
        && decision.verdict == crate::proactive::ProactiveVerdict::Act
        && policy.slow_judge.enabled
        && decision.depth >= crate::proactive::ProactiveDepth::Notify
        && category != crate::proactive::ProactiveCategory::Explore;
    if queue_slow {
        let hour_key = format!("slow:{}", now / 3600);
        let calls = state
            .proactive
            .slow_judge_calls
            .get(&hour_key)
            .copied()
            .unwrap_or(0);
        let queued = state.proactive.pending_slow.len() as u32;
        let used = calls.saturating_add(queued);
        let budget = policy.slow_judge.budget_per_hour;
        let already_pending = state
            .proactive
            .pending_slow
            .iter()
            .any(|queued| queued.id == signal_id);
        if already_pending {
            // Single-flight slow judge: the same signal must not fill the queue
            // (or burn the hourly budget) twice. A fresh crossing has a new
            // signal id even when the dedupe key matches, and must be judged
            // rather than discarded behind the older breach.
            let mut duplicate = decision.clone();
            duplicate.verdict = crate::proactive::ProactiveVerdict::Silent;
            duplicate.depth = crate::proactive::ProactiveDepth::Observe;
            duplicate.reason = "same signal already waiting for slow judge".to_string();
            duplicate.suppressed_by = Some(crate::proactive::SuppressionReason::DuplicateSignal);
            decision = duplicate;
            outcome = crate::proactive::ProactiveOutcome::Logged;
            state.proactive.mark_seen(&signal_id);
        } else if budget > 0 && used >= budget {
            outcome = crate::proactive::ProactiveOutcome::Refused("slow_judge_budget".to_string());
            state.proactive.mark_seen(&signal_id);
        } else if state.proactive.pending_slow.len() >= crate::proactive::SLOW_QUEUE_KEEP {
            outcome =
                crate::proactive::ProactiveOutcome::Refused("slow_judge_queue_full".to_string());
            state.proactive.mark_seen(&signal_id);
        } else {
            state.proactive.pending_slow.push(signal.clone());
            state.proactive.mark_seen(&signal_id);
            outcome = crate::proactive::ProactiveOutcome::Queued;
        }
    } else if policy.mode == crate::proactive::ProactiveMode::Active
        && decision.verdict == crate::proactive::ProactiveVerdict::Act
    {
        match decision.depth {
            crate::proactive::ProactiveDepth::Notify => {
                // A muted timer already produced its generic paused notice in
                // note_timer_failure; avoid posting a second line for it.
                let already_noticed = matches!(
                    (&signal.evidence, category),
                    (
                        crate::proactive::SignalEvidence::Timer { muted: true, .. },
                        crate::proactive::ProactiveCategory::Timer
                    )
                );
                if already_noticed {
                    state.proactive.mark_seen(&signal_id);
                } else {
                    let message = signal.evidence.notification();
                    outcome = notify_proactive_locked(state, policy, &signal, &message, now);
                    if matches!(outcome, crate::proactive::ProactiveOutcome::Refused(_)) {
                        state.proactive.mark_seen(&signal_id);
                    } else {
                        action = Some(crate::proactive::ProactiveAction::Notify { message });
                        state.proactive.record_action(&decision, now);
                    }
                }
            }
            crate::proactive::ProactiveDepth::Observe => {
                state.proactive.mark_seen(&signal_id);
            }
            crate::proactive::ProactiveDepth::Ask | crate::proactive::ProactiveDepth::Act => {
                // Explore builds its ProposedWatch card in `Supervisor::explore`;
                // other Ask/Act actions go through the slow-judge reply path.
            }
        }
    }

    push_proactive_log(
        state,
        signal_id,
        category,
        decision.clone(),
        action,
        outcome,
        now,
    );
    Some(decision)
}

/// Whether a queued effect can still run.
///
/// An effect aimed at a ticket that is over, or whose dependency can never
/// deliver, will be refused by `assignment_started` forever. Counting it as
/// "queued" is the lie that makes a board animate for work that is not coming.
fn effect_is_runnable(queued: &QueuedEffect, tickets: &[Ticket]) -> bool {
    let ticket_id = match &queued.effect {
        Effect::Launch { ticket_id } | Effect::Deliver { ticket_id } => ticket_id,
        // A stop always reaches the worker, whatever state the ticket is in.
        Effect::Cancel { .. } => return true,
    };
    tickets
        .iter()
        .find(|ticket| &ticket.id == ticket_id)
        .is_some_and(|ticket| !ticket.ended && !dependency_held(ticket, tickets))
}

/// Project directory named by a ticket's history, if any.
///
/// Pure counterpart of [`Supervisor::ticket_workdir`]: inputs are scanned
/// newest to oldest, with the mandate scope as the last fallback.
fn ticket_workdir_in(ticket: &crate::domain::Ticket) -> Option<std::path::PathBuf> {
    for input in ticket.inputs.iter().rev() {
        if let Some(dir) = crate::workdir::working_directory_from_text(&input.text) {
            return Some(dir);
        }
    }
    crate::workdir::working_directory_from_text(&ticket.mandate.scope)
}

/// Make an id safe to use as a single path component.
///
/// Ticket ids come from trigger ids, which come from user text; a `/` or `..`
/// in one would otherwise escape the work root.
fn sanitize_for_path(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "ticket".to_string()
    } else {
        trimmed
    }
}

/// A stable ticket id derived from the accepting trigger.
fn ticket_id(trigger: &Trigger) -> String {
    format!("tk-{}", trigger.id)
}

/// Queue a launch unless one is already waiting for the ticket.
///
/// A reaping watchdog, a dependency gate and a restored assignment can each
/// decide that the same ticket needs a worker. Two queued launches would take
/// two slots and run the same input twice — the duplicate dispatch the board
/// must never produce — so only the first one is kept.
pub(crate) fn launch_once(state: &mut State, ticket_id: &str) {
    if state.queue.carries(ticket_id, "launch") {
        return;
    }
    state.queue.enqueue(Effect::Launch {
        ticket_id: ticket_id.to_string(),
    });
}

/// Queue one hand-off to a ticket's worker, unless one is already waiting.
///
/// Every path that gives a ticket new input ends here: a message, an answer, a
/// relay, a retry. A worker turn takes every unread input at once, so a second
/// `deliver` beside an undelivered one starts a turn that finds nothing to run
/// and reports "no input" — a report the board shows as work nobody asked for.
/// The dedupe is on the queue, not on the input list: once the effect is taken
/// for dispatch, the next input legitimately queues its own.
pub(crate) fn deliver_once(state: &mut State, ticket_id: &str) {
    if state.queue.carries(ticket_id, "deliver") {
        return;
    }
    state.queue.enqueue(Effect::Deliver {
        ticket_id: ticket_id.to_string(),
    });
}

/// Post a line while the caller already holds the state lock.
///
/// [`Supervisor::post_notice`] is the public door; the paths that must speak
/// while they are inside a state mutation (`next_effect`'s dead-effect purge,
/// the timer skip) use this so they do not deadlock on a second `state.lock()`.
/// Idempotence is per id, exactly as the public door: a line already posted is
/// not posted twice.
fn post_notice_locked(state: &mut State, notice: crate::notice::Notice) {
    if state
        .notices
        .iter()
        .any(|existing| existing.id == notice.id)
    {
        return;
    }
    state.notices.push(notice);
    crate::notice::trim(&mut state.notices);
}

/// The literal command this turn should run directly, chosen from the ticket's
/// unread inputs. A person's message goes to the executor; only an initial
/// direct-command input or an explicit/automatic retry executes literally.
fn direct_command_in(ticket: &Ticket) -> Option<String> {
    if !ticket
        .inputs
        .first()
        .is_some_and(|input| crate::store::is_direct_command_trigger(&input.trigger_id))
    {
        return None;
    }
    let unread: Vec<&crate::domain::TicketInput> =
        ticket.inputs.iter().filter(|input| !input.read).collect();
    if unread
        .iter()
        .any(|input| input.trigger_id.starts_with(SAY_PREFIX))
    {
        return None;
    }
    if let Some(direct) = unread
        .iter()
        .rev()
        .find(|input| crate::store::is_direct_command_trigger(&input.trigger_id))
    {
        return (!direct.text.trim().is_empty()).then(|| direct.text.trim().to_string());
    }
    if unread
        .iter()
        .any(|input| input.trigger_id.starts_with("retry-"))
    {
        return ticket
            .inputs
            .iter()
            .rev()
            .find(|input| crate::store::is_direct_command_trigger(&input.trigger_id))
            .map(|input| input.text.trim().to_string())
            .filter(|command| !command.is_empty());
    }
    None
}

/// The timer id a timer fire trigger names (`timer-{id}-{slot}` or
/// `timer-command-{id}-{slot}`).
fn timer_id_from_trigger(trigger_id: &str) -> Option<&str> {
    let rest = trigger_id
        .strip_prefix(crate::store::TIMER_COMMAND_TRIGGER_PREFIX)
        .or_else(|| trigger_id.strip_prefix("timer-"))?;
    let (timer_id, slot) = rest.rsplit_once('-')?;
    if timer_id.is_empty() || slot.is_empty() || !slot.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    Some(timer_id)
}

/// Why a fired timer must not hand its work to `ticket`, if it must not.
///
/// A ticket that is waiting on a person cannot run a turn: its last report was
/// `blocked`/`failed` and nobody has spoken since. A timer fire is machine
/// work, so appending it would mark the ticket as "someone spoke" — the person
/// would never be asked — and start a turn whose only content is work they have
/// not unblocked. That is the exact loop the audit found: a blocked ticket
/// re-fired every period, each round reporting "no input to run".
///
/// A retry already scheduled is the same case from the other side. The
/// re-dispatch is queued and backing off, so a timer input would either run
/// ahead of it or stack behind it; the fire waits for the retry to have its
/// turn. The caller still advances `next_due`, so a skipped slot is a skipped
/// fire, not a paused timer.
/// Fires or failed turns in a row that pause a timer.
///
/// Five periods is the point where a person has seen the same failure a
/// workday's worth of times and nobody has acted on it. The timer stops there
/// and says so once, instead of painting the board red every period and
/// spending a model call to do it.
pub const TIMER_FATIGUE_LIMIT: u32 = 5;

/// First line of the ticket's result card, bounded for a run summary.
fn timer_run_detail(ticket: &Ticket) -> String {
    let line = ticket
        .card
        .as_ref()
        .map(|card| card.body.as_str())
        .and_then(|body| body.lines().map(str::trim).find(|line| !line.is_empty()))
        .filter(|line| !line.is_empty())
        .unwrap_or(ticket.title.as_str());
    let mut detail: String = line.chars().take(120).collect();
    if line.chars().count() > 120 {
        detail.pop();
        detail.push('…');
    }
    // Keep reviewer criterion verdicts with the archived run: the ticket is
    // pruned after acceptance, and the timer history is the durable record.
    let criteria: Vec<String> = ticket
        .card
        .as_ref()
        .map(|card| {
            card.acceptance
                .iter()
                .map(|criterion| criterion.trim().to_string())
                .filter(|criterion| !criterion.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if !criteria.is_empty() {
        let joined = criteria.join(" · ");
        let clipped: String = joined.chars().take(240).collect();
        detail.push_str(" — ");
        detail.push_str(&clipped);
    }
    detail
}

/// The timer that created a ticket, derived from its creating input's trigger
/// id (`timer-{id}-{slot}` or `timer-command-{id}-{slot}`).
fn timer_origin_of(ticket: &Ticket) -> Option<String> {
    let trigger_id = ticket.inputs.first()?.trigger_id.as_str();
    timer_id_from_trigger(trigger_id).map(str::to_string)
}

/// Prune ended ticket history under the state lock.
///
/// Registered timers keep their run history indefinitely; unregistered timer
/// ids (one-shots, removed timers) are only dropped once the map exceeds
/// [`MAX_TIMER_RUN_KEYS`], oldest last run first.
fn prune_history_locked(state: &mut State, now: u64) -> usize {
    let mut protected: std::collections::HashSet<String> = std::collections::HashSet::new();
    for id in &state.running {
        protected.insert(id.clone());
    }
    for ticket in &state.tickets {
        if !ticket.ended {
            for prereq in &ticket.prereqs {
                protected.insert(prereq.clone());
            }
        }
    }
    for ticket in &state.tickets {
        if ticket.ended
            && (state.queue.carries(&ticket.id, "launch")
                || state.queue.carries(&ticket.id, "deliver")
                || state.queue.carries(&ticket.id, "cancel"))
        {
            protected.insert(ticket.id.clone());
        }
    }

    let mut drop_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut new_runs: Vec<(String, crate::store::TimerRun)> = Vec::new();
    let mut eligible_non_timer: Vec<String> = Vec::new();
    let mut pruned = 0usize;
    for ticket in &state.tickets {
        if !ticket.ended || protected.contains(&ticket.id) {
            continue;
        }
        if let Some(timer_id) = timer_origin_of(ticket) {
            let outcome = match ticket.latest_report().map(|report| report.state) {
                Some(ReportState::Failed | ReportState::Blocked) => "failed",
                Some(ReportState::Ready) => "done",
                // A stopped/cancelled ticket with no card never produced a
                // result and is not a `done` run.
                _ if ticket.card.is_some() => "done",
                _ => "stopped",
            };
            new_runs.push((
                timer_id,
                crate::store::TimerRun {
                    ticket_id: ticket.id.clone(),
                    title: ticket.title.clone(),
                    started_at: ticket.started_at,
                    ended_at: now,
                    outcome: outcome.to_string(),
                    detail: timer_run_detail(ticket),
                },
            ));
            drop_ids.insert(ticket.id.clone());
            pruned += 1;
        } else {
            eligible_non_timer.push(ticket.id.clone());
        }
    }

    let excess = eligible_non_timer.len().saturating_sub(TICKET_HISTORY_KEEP);
    for id in eligible_non_timer.into_iter().take(excess) {
        drop_ids.insert(id);
        pruned += 1;
    }

    for (timer_id, run) in new_runs {
        let runs = state.timer_runs.entry(timer_id.clone()).or_default();
        runs.push(run);
        if runs.len() > TIMER_RUN_KEEP {
            let excess = runs.len() - TIMER_RUN_KEEP;
            runs.drain(..excess);
        }
        *state.timer_run_totals.entry(timer_id).or_insert(0) += 1;
    }
    if !drop_ids.is_empty() {
        state
            .tickets
            .retain(|ticket| !drop_ids.contains(&ticket.id));
    }

    if state.timer_runs.len() > MAX_TIMER_RUN_KEYS {
        let registered: std::collections::HashSet<&str> =
            state.timers.iter().map(|timer| timer.id.as_str()).collect();
        let mut unregistered: Vec<(u64, String)> = state
            .timer_runs
            .iter()
            .filter(|(id, _)| !registered.contains(id.as_str()))
            .map(|(id, runs)| (runs.last().map(|run| run.ended_at).unwrap_or(0), id.clone()))
            .collect();
        unregistered.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        let mut total = state.timer_runs.len();
        for (_, id) in unregistered {
            if total <= MAX_TIMER_RUN_KEYS {
                break;
            }
            state.timer_runs.remove(&id);
            state.timer_run_totals.remove(&id);
            total -= 1;
        }
    }

    pruned
}

/// Count one failed fire or turn for `timer`, pausing it at the limit.
///
/// Returns the notice text when this call muted it, so the caller can log; the
/// notice is posted here because it is the same fact as the counter.
fn note_timer_failure(state: &mut State, timer_id: &str, task: &str, at: u64) -> Option<String> {
    let health = state.timer_health.entry(timer_id.to_string()).or_default();
    health.failures = health.failures.saturating_add(1);
    if health.failures < TIMER_FATIGUE_LIMIT || health.muted {
        return None;
    }
    health.muted = true;
    let line = timer_paused_line(task, health.failures);
    post_notice_locked(
        state,
        crate::notice::Notice::board(format!("n-timer-muted-{timer_id}"), line.clone(), at),
    );
    Some(line)
}

/// The line a paused timer leaves in CHAT.
fn timer_paused_line(task: &str, failures: u32) -> String {
    let task = aish_core::one_line(task, 60);
    format!("⏸ 定时任务连续 {failures} 次没有跑成，已暂停：{task}（重新 /schedule 可恢复）")
}

fn timer_skip_reason(ticket: &Ticket, now: u64) -> Option<&'static str> {
    if ticket.ended {
        return None;
    }
    if ticket.waits_for_person() || ticket.retry_at > now {
        return Some("retry/backoff");
    }
    None
}

/// Whether two texts are the same request.
///
/// Compared after trimming and after collapsing runs of ASCII whitespace, so a
/// composer that re-submits a line with a trailing blank or a shell that quotes
/// the text differently is still recognised as the same ask. Case is preserved:
/// "Fix the parser" and "fix the parser" can be different instructions, and
/// merging them would silently drop one.
pub(crate) fn same_request(left: &str, right: &str) -> bool {
    fn normalise(text: &str) -> String {
        text.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
    }
    normalise(left) == normalise(right)
}
fn same_acceptance(left: &[String], right: &[String]) -> bool {
    fn normalize(items: &[String]) -> Vec<String> {
        items
            .iter()
            .map(|item| item.split_ascii_whitespace().collect::<Vec<_>>().join(" "))
            .collect()
    }
    normalize(left) == normalize(right)
}

/// One line naming the work.
fn title_of(trigger: &Trigger) -> String {
    title_from_text(&trigger.text)
}

/// One line naming the work, from any text.
pub(crate) fn title_from_text(text: &str) -> String {
    let text = text.trim();
    let first = text.lines().next().unwrap_or("").trim();
    let mut title: String = first.chars().take(72).collect();
    if first.chars().count() > 72 {
        title.push('…');
    }
    if title.is_empty() {
        "untitled work".to_string()
    } else {
        title
    }
}

/// Prepend the goal's delegation clause to a step prompt that names nobody.
///
/// The dispatcher reads ticket text to choose a worker, so a step whose text
/// says nothing about who runs it would lose the goal's instruction on the
/// split. A step that already names an agent keeps its own wording: the planner
/// may deliberately send one step elsewhere, and two names in one prompt is the
/// ambiguity this avoids.
fn inject_delegation(clause: &str, prompt: &str) -> String {
    if crate::escalate::requested_agent(prompt).is_some() {
        return prompt.to_string();
    }
    // A blank step would otherwise become a clause with no task: the worker
    // would be told who runs it and never what to do.
    if prompt.trim().is_empty() {
        return prompt.to_string();
    }
    format!("{clause}\n{prompt}")
}

/// A stable ticket id for one plan step.
///
/// Content-addressed by thread, step id, prompt and acceptance contract.
pub fn plan_ticket_id(thread: &ThreadKey, step: &PlanStep) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(thread.0.as_bytes());
    hasher.update(b"\x00");
    hasher.update(step.id.as_bytes());
    hasher.update(b"\x00");
    hasher.update(step.prompt.trim().as_bytes());
    hasher.update(b"\x00acceptance\x00");
    for criterion in &step.acceptance {
        hasher.update(criterion.trim().as_bytes());
        hasher.update(b"\x00");
    }
    let digest = hasher.finalize();
    format!("tk-plan-{}", &digest.to_hex()[..12])
}

/// Build a mandate for tests and callers that need one directly.
pub fn explicit_mandate(scope: &str) -> Mandate {
    Mandate {
        strength: Strength::Explicit,
        basis: Basis::Direct,
        scope: scope.to_string(),
    }
}

/// Most standing approvals kept. The oldest are dropped first; a person who
/// has granted more than this is not reading the cards anyway, and the cap is
/// what keeps the list from growing with every edited file.
const MAX_GRANTS: usize = 200;

/// Now, in unix seconds.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// A stable id for a newly raised decision.
///
/// Content-addressed by what is being asked: the same tool with the same
/// arguments for the same ticket is one question, no matter how many times a
/// retrying turn asks it.
fn new_decision_id(new: &NewDecision) -> String {
    let kind = new
        .kind
        .unwrap_or(crate::decision::DecisionKind::DangerousTool);
    let mut hasher = blake3::Hasher::new();
    hasher.update(kind.as_str().as_bytes());
    hasher.update(b"\x00");
    hasher.update(new.ticket.as_bytes());
    hasher.update(b"\x00");
    hasher.update(new.tool.as_bytes());
    hasher.update(b"\x00");
    hasher.update(new.args_summary.as_bytes());
    hasher.update(b"\x00");
    hasher.update(new.target.as_bytes());
    hasher.update(b"\x00");
    hasher.update(&[u8::from(new.requires_explicit_confirmation)]);
    let digest = hasher.finalize();
    format!("d-{}", &digest.to_hex()[..12])
}

/// Whether `id` names a question about `base`'s subject, at any occurrence.
///
/// `base` is the content-addressed id (`d-…` or `au-d-…`); a repeat question is
/// `base-<n>`. Nothing else may start with `base-`, so the check is exact.
fn same_subject(id: &str, base: &str) -> bool {
    id == base
        || id
            .strip_prefix(base)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// A decision id for a new occurrence of `base`'s subject.
///
/// The first question keeps the content-addressed id so a retrying turn joins
/// it; every later question gets `base-1`, `base-2`, … from a counter that
/// outlives the decision history. Deriving the number from the rows instead
/// would recycle an id once the answered ones were trimmed, and a pending undo
/// question still names the old id.
fn next_decision_id(state: &mut State, base: &str) -> String {
    let epoch = {
        let entry = state.decision_epochs.entry(base.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    };
    if epoch == 1 && !state.decisions.iter().any(|decision| decision.id == base) {
        return base.to_string();
    }
    let mut seq = epoch;
    loop {
        let candidate = format!("{base}-{seq}");
        if !state
            .decisions
            .iter()
            .any(|decision| decision.id == candidate)
        {
            return candidate;
        }
        seq = seq.saturating_add(1);
    }
}

/// Keep the decision list bounded.
///
/// Human questions are kept while pending regardless of count (they are what
/// somebody still has to answer), and answered ones are capped oldest-first so
/// a long-running daemon does not grow its store forever.
fn trim_decisions(decisions: &mut Vec<DecisionRecord>) {
    let answered = decisions
        .iter()
        .filter(|decision| !decision.state.is_pending())
        .count();
    if answered <= AUTO_KEEP {
        return;
    }
    let mut excess = answered - AUTO_KEEP;
    decisions.retain(|decision| {
        if excess == 0 || decision.state.is_pending() {
            return true;
        }
        excess -= 1;
        false
    });
}

#[cfg(test)]
mod tests;
