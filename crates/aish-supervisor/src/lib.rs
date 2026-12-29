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
    fn apply_proactive_action(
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
    fn log_proactive_approval(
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

    fn receive_with_tickets_inner(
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
    fn launch_ready_dependents(state: &mut State) {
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
    fn record_timer_outcome_locked(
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
    fn install_watch(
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
mod tests {
    use super::*;
    use crate::domain::{Actor, ThreadKey, TriggerKind};
    use crate::engine::Outcome;

    fn ask(text: &str, thread: &str) -> Trigger {
        Trigger {
            id: format!("h-{text}"),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: text.to_string(),
            thread: ThreadKey(thread.to_string()),
            acceptance: Vec::new(),
            at: 0,
        }
    }

    #[test]
    fn a_mid_turn_say_is_taken_once_and_not_repeated_by_the_next_turn() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("deploy the api", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        // The turn's starting prompt is taken before the worker runs; only what
        // arrives after that is mid-turn.
        let _ = supervisor.take_inputs(&id);

        supervisor.say(&id, "use the staging key").expect("said");
        let says = supervisor.take_mid_turn_says(&id);
        assert_eq!(says.len(), 1, "the correction reaches the running turn");
        assert_eq!(says[0].1, "use the staging key");
        assert!(
            says[0].0.starts_with(SAY_PREFIX),
            "the take reports the input id, so a lost write can be put back"
        );
        assert!(
            supervisor.take_mid_turn_says(&id).is_empty(),
            "one message is delivered to one step, not every step"
        );

        // A turn that ended before the child drained the message makes it
        // unread again, in place, and queues the dispatch that the ended turn
        // consumed with its effect.
        while supervisor.next_effect().is_some() {}
        supervisor.restore_mid_turn_says(&id, &[says[0].0.clone()]);
        let effect = supervisor.next_effect().expect("a deliver is queued");
        assert!(matches!(
            effect.effect,
            crate::engine::Effect::Deliver { .. }
        ));
        assert_eq!(
            supervisor.take_mid_turn_says(&id),
            vec![(says[0].0.clone(), "use the staging key".to_string())],
            "an undelivered correction is unread again"
        );
        assert!(
            supervisor.take_inputs(&id).is_empty(),
            "a message the running turn took must not start another turn"
        );
    }

    #[test]
    fn a_ticket_with_unfinished_prereqs_cannot_take_a_slot() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("first", "dag"));
        supervisor.receive(&ask("second", "dag-2"));
        let view = supervisor.view();
        let ids: Vec<&str> = view.rows().iter().map(|r| r.id.as_str()).collect();
        let (first, second) = (ids[0], ids[1]);
        // second waits on first.
        supervisor.set_prereqs(second, vec![first.to_string()]);
        assert_eq!(supervisor.open_prereqs(second), vec![first.to_string()]);
        // first has no prereqs and can start.
        assert!(supervisor.assignment_started(first, false));
        // second is blocked: no slot, no failure.
        assert!(!supervisor.assignment_started(second, false));
        assert!(!supervisor.open_prereqs(second).is_empty());
        // first delivers what second needs.
        supervisor
            .report(first, report(ReportState::Ready, None))
            .expect("first finished");
        assert!(supervisor.open_prereqs(second).is_empty());
        // The gate now lets second through.
        assert!(supervisor.assignment_started(second, false));
    }

    /// Build a ticket graph: `("a", &[], 0)` is a root, `("b", &["a"], 3)` a
    /// step waiting on `a` with priority 3. Returns the ids in the given order.
    fn graph(supervisor: &Supervisor, steps: &[(&str, &[&str], u8)]) -> Vec<String> {
        let id = |name: &str| format!("tk-h-{name}");
        for (name, _, priority) in steps {
            supervisor.receive(&ask(name, name));
            supervisor.set_priority(&id(name), *priority);
        }
        for (name, prereqs, _) in steps {
            let prereqs = prereqs.iter().map(|dep| id(dep)).collect();
            supervisor.set_prereqs(&id(name), prereqs);
        }
        steps.iter().map(|(name, _, _)| id(name)).collect()
    }

    /// Take the launch for `ticket` and start it, as a pass would.
    fn graph_launch(supervisor: &Supervisor, ticket: &str) {
        assert_eq!(next_launch(supervisor).as_deref(), Some(ticket));
        assert!(supervisor.assignment_started(ticket, false));
    }

    fn next_launch(supervisor: &Supervisor) -> Option<String> {
        match supervisor.next_effect()?.effect {
            Effect::Launch { ticket_id } => Some(ticket_id),
            other => panic!("expected a launch, got {other:?}"),
        }
    }

    #[test]
    fn a_higher_priority_launch_is_taken_first() {
        let supervisor = Supervisor::new();
        let ids = graph(
            &supervisor,
            &[("low", &[], 1), ("high", &[], 9), ("middle", &[], 5)],
        );
        // Queue order is creation order; dispatch order is urgency order.
        assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[1].as_str()));
        assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[2].as_str()));
        assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[0].as_str()));
        assert!(next_launch(&supervisor).is_none());
    }

    #[test]
    fn equal_priority_launches_keep_creation_order() {
        let supervisor = Supervisor::new();
        let ids = graph(
            &supervisor,
            &[("first", &[], 4), ("second", &[], 4), ("third", &[], 4)],
        );
        assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[0].as_str()));
        assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[1].as_str()));
        assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[2].as_str()));
    }

    #[test]
    fn raising_a_priority_reorders_a_launch_that_is_already_queued() {
        let supervisor = Supervisor::new();
        let ids = graph(&supervisor, &[("old", &[], 0), ("new", &[], 1)]);
        supervisor.set_priority(&ids[0], 20);
        assert_eq!(
            next_launch(&supervisor).as_deref(),
            Some(ids[0].as_str()),
            "the queue is ranked when an effect is taken, not when enqueued"
        );
    }

    #[test]
    fn a_launch_whose_prerequisite_succeeded_is_offered_and_runs() {
        // The pipeline's second half: after upstream delivers, the dependent
        // becomes runnable without anyone touching it.
        let supervisor = Supervisor::new();
        let ids = graph(&supervisor, &[("up", &[], 0), ("down", &["up"], 0)]);
        graph_launch(&supervisor, &ids[0]);
        supervisor
            .report(&ids[0], report(ReportState::Ready, None))
            .expect("upstream delivered");

        assert_eq!(next_launch(&supervisor).as_deref(), Some(ids[1].as_str()));
        assert!(supervisor.assignment_started(&ids[1], false));
        let view = supervisor.view();
        let row = |id: &str| {
            view.rows()
                .iter()
                .find(|row| row.id == id)
                .expect("row")
                .clone()
        };
        assert!(row(&ids[1]).blocked_by.is_empty());
        assert_eq!(row(&ids[1]).stage, Stage::Working { queued: false });
    }

    #[test]
    fn a_held_ticket_does_not_keep_its_deliver_queued() {
        // A message to a ticket whose dependency died would sit in the queue
        // forever; it is dropped instead, and the input stays unread for the
        // run that eventually happens.
        let supervisor = Supervisor::new();
        let ids = graph(&supervisor, &[("up", &[], 0), ("down", &["up"], 0)]);
        let (up, down) = (ids[0].clone(), ids[1].clone());
        graph_launch(&supervisor, &up);
        supervisor
            .report(&up, report(ReportState::Failed, None))
            .expect("failed");
        supervisor.say(&down, "keep going").expect("said");
        assert_eq!(
            supervisor.view().pending_effects(),
            0,
            "an effect that can never run must not stay queued"
        );
        assert!(supervisor.next_effect().is_none());
    }

    #[test]
    fn a_deliver_is_not_preempted_by_a_newer_launch() {
        // A message to an existing worker must not wait behind fresh work.
        let supervisor = Supervisor::new();
        let ids = graph(&supervisor, &[("work", &[], 0)]);
        let _ = supervisor.next_effect();
        supervisor.say(&ids[0], "keep going").expect("said");
        supervisor.receive(&ask("urgent", "urgent"));
        supervisor.set_priority("tk-h-urgent", 255);

        let effect = supervisor.next_effect().expect("queued");
        assert_eq!(
            effect.effect.kind(),
            "deliver",
            "the deliver was queued first and belongs to live work"
        );
    }

    #[test]
    fn a_downstream_ticket_is_held_while_its_prereq_fails() {
        let supervisor = Supervisor::new();
        let ids = graph(&supervisor, &[("up", &[], 5), ("down", &["up"], 5)]);
        let (up, down) = (ids[0].clone(), ids[1].clone());

        // The root's launch is handed out; the dependent's stays queued but is
        // never offered while its prerequisite is in flight, so it cannot hold
        // up a pass or starve work that is ready.
        assert_eq!(next_launch(&supervisor).as_deref(), Some(up.as_str()));
        assert!(supervisor.assignment_started(&up, false));
        assert_eq!(
            next_launch(&supervisor),
            None,
            "a launch whose prerequisite is in flight must not be offered"
        );
        assert_eq!(supervisor.running_count(), 1, "only the root holds a slot");
        supervisor
            .report(&up, report(ReportState::Failed, None))
            .expect("upstream failed");

        let view = supervisor.view();
        let row = view
            .rows()
            .iter()
            .find(|row| row.id == down)
            .expect("downstream row");
        assert_eq!(
            row.stage,
            Stage::Person(PersonAction::Blocked),
            "a failed prerequisite must show as blocked, not queued"
        );
        assert!(
            row.detail.contains(&up),
            "the blocker is named: {}",
            row.detail
        );
        assert!(!row.retryable, "retry belongs to the blocker");
        assert!(
            supervisor.next_effect().is_none(),
            "a launch that can never run must not stay queued"
        );
    }

    #[test]
    fn retrying_a_failed_prereq_to_success_unblocks_the_downstream_ticket() {
        let supervisor = Supervisor::new();
        let ids = graph(&supervisor, &[("up", &[], 0), ("down", &["up"], 0)]);
        let (up, down) = (ids[0].clone(), ids[1].clone());
        while supervisor.next_effect().is_some() {}

        assert!(supervisor.assignment_started(&up, false));
        supervisor
            .report(&up, report(ReportState::Failed, None))
            .expect("upstream failed");
        assert_eq!(
            supervisor.retry(&down),
            Err(Refusal::NotApplicable("retry does not apply here")),
            "the downstream ticket cannot be retried past its blocker"
        );

        supervisor.retry(&up).expect("the blocker is retryable");
        // The retry queues a deliver for the blocker; run it, then report.
        while supervisor.next_effect().is_some() {}
        supervisor
            .report(&up, report(ReportState::Ready, None))
            .expect("upstream delivered");

        let view = supervisor.view();
        let row = view
            .rows()
            .iter()
            .find(|row| row.id == down)
            .expect("downstream row");
        assert_ne!(row.stage, Stage::Person(PersonAction::Blocked));
        let launch = next_launch(&supervisor).expect("downstream is launched");
        assert_eq!(launch, down);
    }

    #[test]
    fn a_stopped_prereq_blocks_downstream_but_a_crashed_one_does_not() {
        // A stopped ticket will never deliver. An interrupted one is being
        // re-dispatched, so its dependent must keep waiting.
        let supervisor = Supervisor::new();
        let ids = graph(&supervisor, &[("up", &[], 0), ("down", &["up"], 0)]);
        let (up, down) = (ids[0].clone(), ids[1].clone());
        while supervisor.next_effect().is_some() {}

        let tickets = supervisor.state.lock().tickets.clone();
        let down_ticket = tickets.iter().find(|t| t.id == down).unwrap();
        assert_eq!(
            crate::stage::blocked_by(down_ticket, &tickets),
            None,
            "an unfinished prerequisite blocks nothing yet"
        );

        let mut interrupted = tickets.clone();
        for ticket in &mut interrupted {
            if ticket.id == up {
                ticket.assignments = vec![Assignment {
                    id: "a-1".to_string(),
                    state: AssignmentState::Interrupted,
                    report: None,
                    worker: "aish".to_string(),
                }];
            }
        }
        let down_ticket = interrupted.iter().find(|t| t.id == down).unwrap();
        assert_eq!(
            crate::stage::blocked_by(down_ticket, &interrupted),
            None,
            "a crash-interrupted upstream is still on its way"
        );

        supervisor.stop(&up).expect("stopped");
        let tickets = supervisor.state.lock().tickets.clone();
        let down_ticket = tickets.iter().find(|t| t.id == down).unwrap();
        assert_eq!(
            crate::stage::blocked_by(down_ticket, &tickets),
            Some(up.clone()),
            "a stopped upstream can never deliver"
        );
    }

    #[test]
    fn a_dependency_cycle_reads_as_blocked_and_never_queues_forever() {
        let supervisor = Supervisor::new();
        let ids = graph(&supervisor, &[("a", &[], 0), ("b", &["a"], 0)]);
        let (a, b) = (ids[0].clone(), ids[1].clone());
        while supervisor.next_effect().is_some() {}
        // Close the loop: a waits on b, which waits on a.
        supervisor.set_prereqs(&a, vec![b.clone()]);

        let view = supervisor.view();
        let row = |id: &str| {
            view.rows()
                .iter()
                .find(|row| row.id == id)
                .expect("row")
                .clone()
        };
        for id in [&a, &b] {
            let row = row(id);
            assert_eq!(
                row.stage,
                Stage::Person(PersonAction::Blocked),
                "{id} sits on a cycle and can never run"
            );
            assert!(
                row.detail.contains("cycle"),
                "the reason is named: {}",
                row.detail
            );
            assert!(!row.retryable, "a cycle is not a retryable failure");
        }
        // Neither ticket is dispatched: the effect is refused, not deferred.
        assert!(!supervisor.assignment_started(&a, false));
        assert!(!supervisor.assignment_started(&b, false));
        assert!(supervisor.running_count() == 0);
    }

    #[test]
    fn a_long_dependency_chain_is_detected_without_recursion() {
        // The walk is iterative, so a chain deeper than the stack must still
        // terminate with an answer rather than overflowing.
        let supervisor = Supervisor::new();
        let names: Vec<String> = (0..500).map(|i| format!("n{i}")).collect();
        for name in &names {
            supervisor.receive(&ask(name, name));
        }
        let ids: Vec<String> = names.iter().map(|name| format!("tk-h-{name}")).collect();
        for window in ids.windows(2) {
            supervisor.set_prereqs(&window[1], vec![window[0].clone()]);
        }
        // Close the loop at the far end.
        supervisor.set_prereqs(&ids[0], vec![ids[ids.len() - 1].clone()]);

        let tickets = supervisor.state.lock().tickets.clone();
        for ticket in &tickets {
            assert!(
                crate::stage::dependency_cycle(ticket, &tickets).is_some(),
                "{} closes the cycle",
                ticket.id
            );
        }
        assert!(crate::stage::dependency_cycle(&tickets[0], &tickets).is_some());
    }

    #[test]
    fn an_independent_ticket_is_never_held_by_another_ticket_s_failure() {
        let supervisor = Supervisor::new();
        let ids = graph(&supervisor, &[("up", &[], 0), ("unrelated", &[], 0)]);
        while supervisor.next_effect().is_some() {}
        assert!(supervisor.assignment_started(&ids[0], false));
        supervisor
            .report(&ids[0], report(ReportState::Failed, None))
            .expect("failed");
        // The unrelated ticket was launched and is untouched by the failure.
        assert!(supervisor.assignment_started(&ids[1], false));
    }

    #[test]
    fn redeclaring_prereqs_replaces_the_list() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "t1"));
        supervisor.receive(&ask("b", "t2"));
        supervisor.receive(&ask("c", "t3"));
        let view = supervisor.view();
        let ids: Vec<&str> = view.rows().iter().map(|r| r.id.as_str()).collect();
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        supervisor.set_prereqs(c, vec![a.to_string()]);
        supervisor.set_prereqs(c, vec![b.to_string()]);
        assert_eq!(supervisor.open_prereqs(c), vec![b.to_string()]);
    }

    #[test]
    fn a_row_goal_is_the_ticket_creating_ask() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("rotate the tokens", "t1"));
        let view = supervisor.view();
        let row = &view.rows()[0];
        assert_eq!(row.goal, "rotate the tokens");
    }

    #[test]
    fn prereqs_survive_a_store_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = crate::store::Location::File(dir.path().join("t.db"))
            .open()
            .expect("store");
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "t1"));
        supervisor.receive(&ask("b", "t2"));
        let view = supervisor.view();
        let ids: Vec<&str> = view.rows().iter().map(|r| r.id.as_str()).collect();
        supervisor.set_prereqs(ids[1], vec![ids[0].to_string()]);
        store.save(&supervisor.export()).expect("saved");
        let restored = Supervisor::from_persisted(store.load());
        assert_eq!(restored.open_prereqs(ids[1]), vec![ids[0].to_string()]);
    }

    /// A save is snapshot-then-write, so two threads saving at once could land
    /// the writes in the opposite order and leave the older snapshot on disk.
    /// [`Supervisor::save`] serialises the pair: a save cannot finish while the
    /// choke point is held, so snapshots land in the order they were taken.
    #[test]
    fn a_save_cannot_overtake_the_snapshot_writer_ahead_of_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = crate::store::Location::File(dir.path().join("t.db"))
            .open()
            .expect("store");
        let supervisor = Arc::new(Supervisor::new());
        supervisor.receive(&ask("persist me", "t1"));

        // Stand in for a save that already took its snapshot and is writing.
        let held = SAVE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let saver = Arc::clone(&supervisor);
        let thread_store = store.clone();
        let handle = std::thread::spawn(move || {
            started_tx.send(()).expect("signal");
            let result = saver.save(&thread_store);
            done_tx.send(()).expect("signal");
            result
        });
        started_rx.recv().expect("thread started");
        assert!(
            done_rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "a save must not overtake the one holding the choke point"
        );

        drop(held);
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("save finished once the lock was released");
        handle.join().expect("thread").expect("saved");
        let restored = Supervisor::from_persisted(store.load());
        assert_eq!(
            restored.view().rows().len(),
            1,
            "the write landed after the snapshot was taken"
        );
    }

    /// F7.12: a ticket keeps the second it was created across a store round
    /// trip, so the elapsed line survives a daemon restart.
    #[test]
    fn started_at_survives_a_store_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = crate::store::Location::File(dir.path().join("t.db"))
            .open()
            .expect("store");
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("work", "t1"));
        let started = supervisor.view().rows()[0].started_at;
        assert!(started > 0, "creation stamps the clock");
        store.save(&supervisor.export()).expect("saved");
        let restored = Supervisor::from_persisted(store.load());
        assert_eq!(restored.view().rows()[0].started_at, started);
    }

    /// A store written before `started_at` existed backfills from the
    /// progress stamp instead of showing an epoch-wide elapsed line.
    #[test]
    fn a_ticket_without_a_started_at_backfills_from_progress() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.db");
        let store = crate::store::Location::File(path.clone())
            .open()
            .expect("store");
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("old", "t1"));
        store.save(&supervisor.export()).expect("saved");
        // Simulate an older schema: wipe the column's values back to 0.
        let conn = rusqlite::Connection::open(&path).expect("reopen");
        conn.execute_batch("UPDATE ticket SET started_at = 0;")
            .expect("wipe");
        drop(conn);
        let store = crate::store::Location::File(path)
            .open()
            .expect("reopen store");
        let restored = Supervisor::from_persisted(store.load());
        let view = restored.view();
        let row = &view.rows()[0];
        // The backfilled started_at equals the progress stamp, not 0.
        assert!(
            row.started_at > 0,
            "a wiped started_at must backfill from last_progress_at"
        );
    }

    fn report(state: ReportState, question: Option<&str>) -> Report {
        Report {
            state,
            summary: "did things".to_string(),
            question: question.map(str::to_string),
            reviewed: false,
        }
    }

    #[test]
    fn a_user_ask_creates_a_ticket_and_queues_a_launch() {
        let supervisor = Supervisor::new();
        let decision = supervisor.receive(&ask("fix the parser", "th1"));
        assert!(matches!(decision, Some(Decision::Accept(_))));

        let view = supervisor.view();
        assert_eq!(view.rows().len(), 1);
        assert_eq!(view.rows()[0].title, "fix the parser");
        assert_eq!(view.rows()[0].stage, Stage::Working { queued: true });

        let effect = supervisor.next_effect().expect("launch queued");
        assert_eq!(effect.effect.kind(), "launch");
    }

    #[test]
    fn a_second_ask_on_the_same_thread_joins_the_open_ticket() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("first", "th1"));
        supervisor.receive(&ask("second", "th1"));
        assert_eq!(
            supervisor.view().rows().len(),
            1,
            "work on one thread belongs to one ticket"
        );
    }

    #[test]
    fn a_background_task_without_a_ticket_starts_nothing() {
        let supervisor = Supervisor::new();
        let mut trigger = ask("done", "th9");
        trigger.kind = TriggerKind::TaskDone;
        trigger.actor = Actor::Task;
        let decision = supervisor.receive(&trigger);
        assert!(matches!(decision, Some(Decision::Ignore(_))));
        assert!(supervisor.view().rows().is_empty());
    }

    #[test]
    fn slots_are_bounded_and_a_person_gets_an_extra_one() {
        let supervisor = Supervisor::new();
        for i in 0..MAX_WORKERS {
            supervisor.receive(&ask(&format!("t{i}"), &format!("th{i}")));
            assert!(
                supervisor.assignment_started(&format!("tk-h-t{i}"), false),
                "slot {i} should be free"
            );
        }
        supervisor.receive(&ask("overflow", "thx"));
        assert!(
            !supervisor.assignment_started("tk-h-overflow", false),
            "the normal slots are full"
        );
        assert!(
            supervisor.assignment_started("tk-h-overflow", true),
            "a person must never be blocked by queued work"
        );
    }

    #[test]
    fn a_question_moves_the_ticket_to_awaiting_answer() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(&id, report(ReportState::Progress, Some("which file?")))
            .expect("report accepted");

        let view = supervisor.view();
        assert_eq!(view.rows()[0].stage, Stage::Person(PersonAction::Answer));
        assert_eq!(view.rows()[0].question.as_deref(), Some("which file?"));
        assert_eq!(view.waiting_count(), 1);
    }

    #[test]
    fn answering_clears_the_question_and_requeues_the_worker() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(&id, report(ReportState::Progress, Some("which file?")))
            .unwrap();
        let _ = supervisor.next_effect();

        supervisor.answer(&id, "parser.rs").expect("answered");
        assert!(supervisor.view().rows()[0].question.is_none());
        let effect = supervisor.next_effect().expect("deliver queued");
        assert_eq!(effect.effect.kind(), "deliver");
    }

    #[test]
    fn answering_without_a_question_is_refused() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        assert_eq!(
            supervisor.answer(&id, "x"),
            Err(Refusal::NotApplicable("no open question"))
        );
    }

    /// A worker that says it cannot continue is not running any more.
    ///
    /// The regression this pins: `ends_turn` listed only the handing-back
    /// reports, so `Failed` and `Blocked` left the assignment — and the worker
    /// slot — marked running. Three such failures filled `MAX_WORKERS` with
    /// tickets that hold nothing, no further work could be dispatched, and the
    /// row's own detail said the worker had already reported. A restart made it
    /// worse: `from_persisted` treats a persisted `Running` as a crash and
    /// re-dispatches a ticket whose agent chose to stop.
    #[test]
    fn a_worker_that_stops_is_not_left_holding_its_slot() {
        for state in [ReportState::Failed, ReportState::Blocked] {
            let supervisor = Supervisor::new();
            supervisor.receive(&ask("fix", "th1"));
            let id = supervisor.view().rows()[0].id.clone();
            supervisor.assignment_started(&id, false);
            assert_eq!(supervisor.running_count(), 1, "{state:?}: the turn began");

            supervisor
                .report(&id, report(state, None))
                .expect("report accepted");

            assert_eq!(
                supervisor.running_count(),
                0,
                "{state:?}: a worker that stopped must release its slot"
            );
            let assignment = &supervisor.state.lock().tickets[0].assignments[0];
            assert_eq!(
                assignment.state,
                AssignmentState::Ended,
                "{state:?}: the turn is over, not interrupted and not running"
            );
            assert_eq!(
                assignment.report.as_ref().map(|report| report.state),
                Some(state),
                "{state:?}: the report is still the record of how it ended"
            );
        }
    }

    /// A failure with retry budget left is re-dispatched, and the re-dispatch
    /// keeps the slot accounting honest rather than stacking a second holder.
    #[test]
    fn an_auto_retried_failure_leaves_one_attempt_at_a_time() {
        let supervisor = Supervisor::new();
        // No backoff: this test is about slot accounting, and the delay has its
        // own test below.
        supervisor.set_retry_policy(RetryPolicy::new(2, 0));
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.next_effect();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "the file was not created".to_string(),
                    question: None,
                    reviewed: true,
                },
            )
            .expect("report accepted");

        assert_eq!(
            supervisor.running_count(),
            0,
            "the failed turn released its slot before the retry was queued"
        );
        let deliver = std::iter::from_fn(|| supervisor.next_effect())
            .find(|queued| queued.effect.kind() == "deliver")
            .expect("a reviewed failure is re-dispatched");
        assert!(matches!(
            deliver.effect,
            Effect::Deliver { ref ticket_id } if *ticket_id == id
        ));
        assert!(
            supervisor.assignment_started(&id, false),
            "the retry takes its slot as any other turn would"
        );
        assert_eq!(supervisor.running_count(), 1, "exactly one holder");
    }

    /// A failure's own words are the row's detail, and the card survives.
    ///
    /// `report_by` builds a card for every turn that ended. Before `Failed`
    /// counted as one, a failed ticket had no card, so a person resuming the
    /// session was told "the previous turn produced no result card" even though
    /// the worker had said exactly why it stopped.
    #[test]
    fn a_failed_turn_keeps_its_reason_as_detail_and_as_card() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("deploy it", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "claude: not logged in".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("report accepted");

        let view = supervisor.view();
        let row = &view.rows()[0];
        assert_eq!(row.stage, Stage::Person(PersonAction::Failed));
        assert_eq!(row.detail, "claude: not logged in");
        assert!(row.retryable, "a failed ticket is the one a person retries");

        let card = supervisor
            .session(&id)
            .and_then(|session| session.card)
            .expect("a failed turn leaves a card");
        assert!(
            card.did.iter().any(|line| line.contains("not logged in")),
            "the worker's own reason is what the card carries: {card:?}"
        );
        let resumed = crate::hub::resume_input(Some(&card));
        assert!(
            resumed.contains("not logged in"),
            "a resume hands the failure on instead of claiming silence: {resumed}"
        );
    }

    /// Blocked is the worker's other "I cannot continue", and it reads as a
    /// person's problem without being rewritable into "finished".
    #[test]
    fn a_blocked_turn_reports_its_reason_and_stays_retryable() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("rotate the tokens", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Blocked,
                    summary: "the staging credentials are missing".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("report accepted");

        let view = supervisor.view();
        let row = &view.rows()[0];
        assert_eq!(row.stage, Stage::Person(PersonAction::Blocked));
        assert_eq!(row.detail, "the staging credentials are missing");
        assert!(row.retryable);
        assert_eq!(supervisor.running_count(), 0, "nothing is running any more");
    }

    /// The reserved slot belongs to the person, not to the supervisor's own
    /// re-dispatch.
    ///
    /// An auto-retry input is named `retry-auto-…`, which starts with the
    /// `retry-` prefix a person's press produces. Counting it as a person's
    /// message would let a repeatedly failing ticket occupy the one place that
    /// exists so typed work cannot queue behind machine work.
    #[test]
    fn the_reserved_slot_is_not_granted_to_an_automatic_retry() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("do work", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.next_effect();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "the file was not created".to_string(),
                    question: None,
                    reviewed: true,
                },
            )
            .expect("report accepted");

        let retry = supervisor.state.lock().tickets[0]
            .inputs
            .last()
            .cloned()
            .expect("the retry input");
        assert_eq!(
            retry.trigger_id,
            format!("{AUTO_RETRY_PREFIX}{id}-2"),
            "the auto retry is the input under test"
        );
        assert!(!retry.read);
        assert!(
            !supervisor.has_person_input(&id),
            "machine work must not take the person's reserved slot"
        );

        // A person's own retry does get it, which is the behaviour the
        // reserved slot exists for.
        if let Some(ticket) = supervisor
            .state
            .lock()
            .tickets
            .iter_mut()
            .find(|ticket| ticket.id == id)
        {
            ticket.inputs.push(TicketInput {
                trigger_id: format!("retry-{}", ticket.inputs.len() + 1),
                text: "retry".to_string(),
                read: false,
            });
        }
        assert!(supervisor.has_person_input(&id));
    }

    #[test]
    fn a_ready_report_waits_for_review_and_releases_the_slot() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        assert_eq!(supervisor.running_count(), 1);
        supervisor
            .report(&id, report(ReportState::Ready, None))
            .unwrap();
        assert_eq!(supervisor.running_count(), 0, "the turn ended");
        assert_eq!(
            supervisor.view().rows()[0].stage,
            Stage::Person(PersonAction::Review)
        );
    }
    #[test]
    fn delivery_keeps_full_result_body_separate_from_board_summary() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report_delivery(
                &id,
                Report {
                    state: ReportState::Ready,
                    summary: "Implemented parser fix".to_string(),
                    question: None,
                    reviewed: false,
                },
                "aish-exec",
                Some("Changed parser.rs. Tests: 18 passed.".to_string()),
            )
            .expect("delivery");

        let view = supervisor.view();
        let row = &view.rows()[0];
        assert_eq!(row.detail, "Implemented parser fix");
        assert_eq!(row.review_body, "Changed parser.rs. Tests: 18 passed.");
    }

    #[test]
    fn a_review_turn_does_not_rename_the_worker_that_did_the_work() {
        // Observed live: a ticket omp completed showed `aish` because the
        // review's handback appended a second assignment whose worker was the
        // reviewer. The board then pointed a person at the wrong agent's output.
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("print hello with omp", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report_by(
                &id,
                Report {
                    state: ReportState::Ready,
                    summary: "created and ran greet.sh".to_string(),
                    question: None,
                    reviewed: false,
                },
                "omp",
            )
            .expect("ready report");
        assert_eq!(
            supervisor.view().rows()[0].worker,
            "omp",
            "the report came from omp"
        );

        // The review hands the work back: a new turn starts with the reviewer's
        // own worker label, and it reports too.
        supervisor
            .say(&id, "quote the stdout line")
            .expect("handback");
        supervisor.assignment_started(&id, false);
        supervisor
            .report_by(
                &id,
                Report {
                    state: ReportState::Ready,
                    summary: "quoted it".to_string(),
                    question: None,
                    reviewed: false,
                },
                "aish",
            )
            .expect("second report");
        assert_eq!(
            supervisor.view().rows()[0].worker,
            "aish",
            "the newest report wins: the follow-up turn really was aish"
        );
    }

    #[test]
    fn a_failed_turn_says_why_in_chat() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("rotate the tokens", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report_by(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "worker ended with Fatal (category Some(\"llm\"))".to_string(),
                    question: None,
                    reviewed: false,
                },
                "aish",
            )
            .expect("failed report");

        // The row is `failed` and the card holds the reason, but neither is
        // CHAT: the supervisor's own line is what a person reads there.
        assert_eq!(
            supervisor.view().rows()[0].stage,
            Stage::Person(PersonAction::Failed)
        );
        let notices = supervisor.notices();
        assert_eq!(notices.len(), 1, "one line per ended turn: {notices:?}");
        assert_eq!(notices[0].ticket, id, "the line is about that ticket");
        assert!(
            notices[0].text.starts_with("✗ rotate the tokens 失败："),
            "{}",
            notices[0].text
        );
        assert!(
            notices[0].text.contains("category Some(\"llm\")"),
            "the executor's own diagnosis must survive: {}",
            notices[0].text
        );
    }

    #[test]
    fn a_reviewed_failure_the_supervisor_retries_is_not_announced_as_failed() {
        // The retry runs inside the report, so by the time the line would be
        // posted the row already reads `queued`: `✗ … 失败` beside it would
        // contradict the board. Only the failure nobody picked up speaks.
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("make the tests pass", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "tests still red".to_string(),
                    question: None,
                    reviewed: true,
                },
            )
            .expect("failed report");
        assert_eq!(
            supervisor.view().rows()[0].stage,
            Stage::Working { queued: true },
            "the retry is already scheduled"
        );
        assert!(
            supervisor.notices().is_empty(),
            "a re-dispatched failure is not a failure the person must act on: {:?}",
            supervisor.notices()
        );
    }

    #[test]
    fn a_working_report_says_nothing_in_chat() {
        // `Progress` is not news: posting one per streamed line would bury the
        // conversation the report is meant to inform.
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("long task", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(&id, report(ReportState::Progress, None))
            .unwrap();
        supervisor
            .report(&id, report(ReportState::Ready, None))
            .unwrap();
        assert!(
            supervisor.notices().is_empty(),
            "{:?}",
            supervisor.notices()
        );
    }

    #[test]
    fn a_blocked_ticket_can_be_retried_but_a_ready_one_cannot() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(&id, report(ReportState::Blocked, None))
            .unwrap();

        assert!(supervisor.view().rows()[0].retryable);
        supervisor.retry(&id).expect("retry accepted");
        let _ = supervisor.next_effect();

        supervisor
            .report(&id, report(ReportState::Ready, None))
            .unwrap();
        assert!(!supervisor.view().rows()[0].retryable);
        assert!(matches!(
            supervisor.retry(&id),
            Err(Refusal::NotApplicable(_))
        ));
    }

    #[test]
    fn stopping_ends_the_ticket_and_cancels_the_worker() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        let _ = supervisor.next_effect();

        supervisor.stop(&id).expect("stopped");
        assert_eq!(supervisor.view().rows()[0].stage, Stage::Ended);
        assert_eq!(supervisor.running_count(), 0);
        let effect = supervisor.next_effect().expect("cancel queued");
        assert_eq!(effect.effect.kind(), "cancel");
    }

    #[test]
    fn an_ended_ticket_rejects_further_reports() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.stop(&id).unwrap();
        assert_eq!(
            supervisor.report(&id, report(ReportState::Ready, None)),
            Err(Refusal::AlreadyEnded(id.clone()))
        );
    }

    #[test]
    fn rows_put_work_that_needs_a_person_first() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "th1"));
        supervisor.receive(&ask("b", "th2"));
        let ids: Vec<String> = supervisor
            .view()
            .rows()
            .iter()
            .map(|r| r.id.clone())
            .collect();
        // "b" is blocked on a person, "a" is merely queued.
        supervisor.assignment_started(&ids[1], false);
        supervisor
            .report(&ids[1], report(ReportState::Ready, None))
            .unwrap();

        let view = supervisor.view();
        assert!(view.rows()[0].stage.needs_person());
        assert_eq!(view.rows()[0].title, "b");
    }

    #[test]
    fn the_view_counts_only_open_work() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "th1"));
        supervisor.receive(&ask("b", "th2"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.stop(&id).unwrap();

        let view = supervisor.view();
        assert_eq!(view.open_count(), 1);
        assert_eq!(view.rows().len(), 2);
    }

    #[test]
    fn an_idle_supervisor_is_not_busy() {
        let supervisor = Supervisor::new();
        assert!(!supervisor.view().is_busy());
        let _ = supervisor.next_effect();
    }

    #[test]
    fn titles_are_one_line_and_bounded() {
        let long = "x".repeat(200);
        let supervisor = Supervisor::new();
        supervisor.receive(&ask(&format!("{long}\nsecond line"), "th1"));
        let view = supervisor.view();
        let title = view.rows()[0].title.clone();
        assert!(!title.contains('\n'));
        assert!(title.chars().count() <= 73, "{title}");
    }

    #[test]
    fn saying_something_reaches_the_existing_ticket_not_a_new_one() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix it", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.next_effect();

        supervisor.say(&id, "also rename it").expect("said");
        assert_eq!(
            supervisor.view().rows().len(),
            1,
            "a message must not create a second ticket"
        );
        let effect = supervisor.next_effect().expect("deliver queued");
        assert_eq!(effect.effect.kind(), "deliver");
        assert!(matches!(
            effect.effect,
            crate::engine::Effect::Deliver { ref ticket_id } if *ticket_id == id
        ));
    }

    #[test]
    fn saying_something_releases_a_blocked_ticket() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix it", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(&id, report(ReportState::Blocked, None))
            .unwrap();
        assert_eq!(
            supervisor.view().rows()[0].stage,
            Stage::Person(PersonAction::Blocked)
        );

        supervisor.say(&id, "here is the missing piece").unwrap();
        assert_ne!(
            supervisor.view().rows()[0].stage,
            Stage::Person(PersonAction::Blocked),
            "a person's message is what unblocks it"
        );
    }

    #[test]
    fn a_hand_back_to_a_finished_ticket_carries_its_last_report() {
        // The reviewer's rejection arrives as `say` (`board_review::apply`), and
        // the next turn is a fresh conversation: without the previous report in
        // the prompt, "the report lacks a return code" can only be answered by
        // running the command again.
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("report the host facts", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.next_effect();
        assert!(supervisor.assignment_started(&id, false));
        let first = supervisor.take_inputs(&id);
        assert_eq!(first, vec!["report the host facts".to_string()]);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Ready,
                    summary: "ran hostname and uptime successfully".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("ready report");

        supervisor
            .say(&id, "the report does not show the uptime load average")
            .expect("hand-back accepted");
        let inputs = supervisor.take_inputs(&id);
        assert_eq!(inputs.len(), 2, "one follow-up, one brief: {inputs:?}");
        assert_eq!(
            inputs[0],
            "the report does not show the uptime load average"
        );
        let brief = &inputs[1];
        assert!(
            brief.contains("ran hostname and uptime successfully"),
            "the brief must carry the previous report: {brief}"
        );
        assert!(brief.contains("amend the report"), "{brief}");
        assert!(
            brief.contains("Run a command or check again only when"),
            "{brief}"
        );
    }

    #[test]
    fn a_hand_back_lists_the_tickets_acceptance_criteria() {
        let supervisor = Supervisor::new();
        let thread = ThreadKey("rework-thread".to_string());
        let ids = supervisor.accept_plan(
            &thread,
            "goal",
            &[step("facts", "report the host facts", &[], 0)],
        );
        let id = ids[0].clone();
        let _ = supervisor.next_effect();
        assert!(supervisor.assignment_started(&id, false));
        let _ = supervisor.take_inputs(&id);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Ready,
                    summary: "collected facts".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("ready report");

        supervisor.say(&id, "prove each line").expect("said");
        let inputs = supervisor.take_inputs(&id);
        assert!(
            inputs[1].contains("facts is checked"),
            "the brief names the contract the report is judged against: {inputs:?}"
        );
    }

    #[test]
    fn a_retry_is_not_a_hand_back_and_carries_no_brief() {
        // A retry says the work fell short, so re-running it is the point: the
        // brief's "amend the report instead" instruction would be wrong there.
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("write the file", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.next_effect();
        assert!(supervisor.assignment_started(&id, false));
        let _ = supervisor.take_inputs(&id);
        supervisor
            .report(&id, report(ReportState::Failed, None))
            .expect("failed report");

        supervisor.retry(&id).expect("retry accepted");
        let inputs = supervisor.take_inputs(&id);
        assert_eq!(inputs, vec!["retry".to_string()], "{inputs:?}");
    }

    #[test]
    fn saying_something_to_an_ended_ticket_is_refused() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix it", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.stop(&id).unwrap();
        assert_eq!(
            supervisor.say(&id, "hello?"),
            Err(Refusal::AlreadyEnded(id))
        );
    }

    #[test]
    fn inputs_are_taken_once() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix it", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let first = supervisor.take_inputs(&id);
        assert!(!first.is_empty(), "the creating ask is an input");
        let second = supervisor.take_inputs(&id);
        assert!(second.is_empty(), "inputs are consumed, not replayed");
    }

    #[test]
    fn ticket_workdir_survives_consumed_inputs_and_later_overrides() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask(
            "调用 omp，工作目录：\"/tmp/my project\"，修复测试",
            "th-workdir",
        ));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.take_inputs(&id);
        assert_eq!(
            supervisor.ticket_workdir(&id),
            Some(std::path::PathBuf::from("/tmp/my project"))
        );

        supervisor
            .say(&id, "更正工作目录：/tmp/other")
            .expect("follow-up");
        assert_eq!(
            supervisor.ticket_workdir(&id),
            Some(std::path::PathBuf::from("/tmp/other")),
            "the newest explicit directory overrides the original"
        );
    }

    #[test]
    fn ticket_row_wire_carries_requested_workdir_and_defaults_when_absent() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask(
            "调用 omp，工作目录：\"/tmp/my project\"，修复测试",
            "th-workdir-wire",
        ));
        supervisor.receive(&ask("修复测试但不指定目录", "th-no-workdir"));
        let rows = supervisor.view().rows().to_vec();
        let with_hint = rows
            .iter()
            .find(|row| row.thread == "th-workdir-wire")
            .expect("row with workdir hint");
        let wire = crate::daemon::TicketRowWire::from(with_hint);
        assert_eq!(wire.workdir, "/tmp/my project");
        assert_eq!(
            supervisor.ticket_workdir(&with_hint.id),
            Some(std::path::PathBuf::from("/tmp/my project"))
        );

        // Old clients/daemons omit the field and decode to the empty string.
        let mut old = serde_json::to_value(&wire).expect("serialize row");
        old.as_object_mut().expect("row object").remove("workdir");
        let decoded: crate::daemon::TicketRowWire =
            serde_json::from_value(old).expect("deserialize old row");
        assert!(decoded.workdir.is_empty());

        let without_hint = rows
            .iter()
            .find(|row| row.thread == "th-no-workdir")
            .expect("row without workdir hint");
        assert!(without_hint.workdir.is_empty());
        assert_eq!(supervisor.ticket_workdir(&without_hint.id), None);
        assert!(crate::daemon::TicketRowWire::from(without_hint)
            .workdir
            .is_empty());
    }

    #[test]
    fn rows_expose_the_thread_for_panel_conversations() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix it", "th-abc"));
        assert_eq!(supervisor.view().rows()[0].thread, "th-abc");
    }

    #[test]
    fn each_ticket_gets_its_own_directory() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "th1"));
        supervisor.receive(&ask("b", "th2"));
        let ids: Vec<String> = supervisor
            .view()
            .rows()
            .iter()
            .map(|r| r.id.clone())
            .collect();

        let first = supervisor.ticket_dir(&ids[0], dir.path()).unwrap();
        let second = supervisor.ticket_dir(&ids[1], dir.path()).unwrap();
        assert_ne!(first, second, "two tickets must not share a directory");
        assert!(first.exists() && second.exists());
    }

    #[test]
    fn a_hostile_id_cannot_escape_the_work_root() {
        // Ticket ids derive from user text; one containing a path separator or
        // a parent reference must not write outside the root.
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new();
        let evil = supervisor
            .ticket_dir("../../etc/passwd", dir.path())
            .unwrap();
        assert!(
            evil.starts_with(dir.path()),
            "escaped the work root: {}",
            evil.display()
        );
        assert!(!evil.to_string_lossy().contains(".."));
    }

    #[test]
    fn an_effect_failing_transiently_stays_queued() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "th1"));
        let effect = supervisor.next_effect().expect("launch");
        supervisor.settle_effect(effect, Outcome::Transient);
        assert_eq!(supervisor.view().pending_effects(), 1);
    }

    #[test]
    fn a_person_action_is_reported_per_ticket() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        assert_eq!(
            supervisor.person_action(&id),
            None,
            "queued work needs nobody"
        );
        supervisor.assignment_started(&id, false);
        supervisor
            .report(&id, report(ReportState::Ready, None))
            .unwrap();
        assert_eq!(supervisor.person_action(&id), Some(PersonAction::Review));
        assert_eq!(supervisor.person_action("nope"), None);
    }

    fn trigger(id: &str, text: &str, thread: &str) -> Trigger {
        Trigger {
            id: id.to_string(),
            kind: crate::domain::TriggerKind::UserAsk,
            actor: crate::domain::Actor::User,
            text: text.to_string(),
            thread: ThreadKey(thread.to_string()),
            acceptance: Vec::new(),
            at: 0,
        }
    }

    #[test]
    fn the_same_request_is_a_duplicate_only_while_its_ticket_is_open() {
        let supervisor = Supervisor::new();
        let first = trigger("delegate-aaa", "do the thing", "t");
        supervisor.receive(&first);
        assert!(
            supervisor.open_ticket_carries(&first.thread, &first.id),
            "an open ticket carries the request"
        );

        // A different request on the same thread is a follow-up, not a duplicate.
        assert!(!supervisor.open_ticket_carries(&first.thread, "delegate-bbb"));

        // Once the ticket ends, the same request may be made again.
        let ticket = &supervisor.view().rows()[0].id.clone();
        supervisor.stop(ticket).expect("stop");
        assert!(
            !supervisor.open_ticket_carries(&first.thread, &first.id),
            "an ended ticket no longer claims the request"
        );
        supervisor.receive(&first);
        assert_eq!(
            supervisor.view().rows().len(),
            2,
            "a repeated request after the first ended starts a new ticket"
        );
    }

    #[test]
    fn a_fresh_trigger_reports_an_created_ticket() {
        let supervisor = Supervisor::new();
        let outcome = supervisor.receive_with_tickets(&trigger("delegate-aaa", "do it", "t"));
        assert_eq!(outcome.effect, IntakeEffect::Created);
        assert!(outcome.created());
        assert_eq!(outcome.tickets, vec!["tk-delegate-aaa".to_string()]);
        assert!(
            DelegateHandoff::from_outcome(&outcome).queued_work(),
            "a created ticket is work on the queue"
        );
        assert!(matches!(outcome.decision, Decision::Accept(_)));
    }

    #[test]
    fn a_followup_reports_the_ticket_it_joined() {
        let supervisor = Supervisor::new();
        supervisor.receive_with_tickets(&trigger("delegate-aaa", "first", "t"));
        let outcome = supervisor.receive_with_tickets(&trigger("delegate-bbb", "second", "t"));
        assert_eq!(outcome.effect, IntakeEffect::Followup);
        assert!(!outcome.created());
        assert_eq!(outcome.tickets, vec!["tk-delegate-aaa".to_string()]);
        assert!(
            DelegateHandoff::from_outcome(&outcome).queued_work(),
            "a delivered turn is work on the queue"
        );
    }

    #[test]
    fn the_same_text_under_a_new_id_reports_duplicate_without_queueing() {
        let supervisor = Supervisor::new();
        supervisor.receive_with_tickets(&trigger("delegate-aaa", "same words", "t"));
        let outcome = supervisor.receive_with_tickets(&trigger("delegate-bbb", "same words", "t"));
        assert_eq!(outcome.effect, IntakeEffect::Duplicate);
        assert!(!outcome.created());
        assert_eq!(outcome.tickets, vec!["tk-delegate-aaa".to_string()]);
        assert!(
            !DelegateHandoff::from_outcome(&outcome).queued_work(),
            "a duplicate queues nothing"
        );
        assert_eq!(supervisor.view().rows().len(), 1, "no second ticket");
    }

    #[test]
    fn a_refused_trigger_reports_ignored_and_touches_nothing() {
        let supervisor = Supervisor::new();
        let mut done = trigger("done-1", "a task finished", "t");
        done.kind = crate::domain::TriggerKind::TaskDone;
        let outcome = supervisor.receive_with_tickets(&done);
        assert_eq!(outcome.effect, IntakeEffect::Ignored);
        assert!(!outcome.created());
        assert!(outcome.tickets.is_empty());
        assert!(matches!(outcome.decision, Decision::Ignore(_)));
    }

    #[test]
    fn a_repeated_request_does_not_collide_with_the_finished_ticket_id() {
        let supervisor = Supervisor::new();
        let request = trigger("delegate-same", "same words", "t");
        supervisor.receive(&request);
        let first_id = supervisor.view().rows()[0].id.clone();
        supervisor.stop(&first_id).expect("stop");
        supervisor.receive(&request);
        let ids: Vec<String> = supervisor
            .view()
            .rows()
            .iter()
            .map(|r| r.id.clone())
            .collect();
        assert_eq!(ids.len(), 2, "both runs exist: {ids:?}");
        assert_ne!(ids[0], ids[1], "the second run needs its own id: {ids:?}");
    }

    /// A ticket whose *last* turn crashed before reporting is as unfinished as
    /// one whose turn was still running: nothing was delivered, so the reload
    /// must put its message back and relaunch it. Before this, such a ticket
    /// kept `read == true` on its input and no stage claimed it, so it sat on
    /// the board forever.
    #[test]
    fn an_unreported_interrupted_assignment_is_relaunched_on_reload() {
        use crate::domain::Assignment;

        let supervisor = Supervisor::new();
        let mut trigger = trigger("delegate-crash2", "finish the job", "t");
        trigger.id = "delegate-crash2".to_string();
        supervisor.receive(&trigger);
        let _ = supervisor.next_effect();
        let mut persisted = supervisor.export();
        persisted.effects.clear();
        for ticket in &mut persisted.tickets {
            // The turn that crashed had already consumed its message.
            for input in &mut ticket.inputs {
                input.read = true;
            }
            ticket.assignments = vec![Assignment {
                id: "a-1".to_string(),
                state: AssignmentState::Interrupted,
                report: None,
                worker: "aish".to_string(),
            }];
        }

        let restored = Supervisor::from_persisted(persisted);
        let view = restored.view();
        let row = &view.rows()[0];
        assert!(
            restored
                .take_inputs(&row.id)
                .iter()
                .any(|t| t == "finish the job"),
            "an interrupted turn that never reported must be deliverable again"
        );
    }

    /// The opposite case: a ticket a person stopped *after* it reported keeps
    /// its result and is not re-run behind their back.
    #[test]
    fn a_reported_ticket_is_not_relaunched_on_reload() {
        use crate::domain::{Assignment, Report, ReportState};

        let supervisor = Supervisor::new();
        let mut trigger = trigger("delegate-done", "finish the job", "t");
        trigger.id = "delegate-done".to_string();
        supervisor.receive(&trigger);
        let _ = supervisor.next_effect();
        let mut persisted = supervisor.export();
        persisted.effects.clear();
        for ticket in &mut persisted.tickets {
            for input in &mut ticket.inputs {
                input.read = true;
            }
            ticket.assignments = vec![Assignment {
                id: "a-1".to_string(),
                state: AssignmentState::Interrupted,
                report: Some(Report {
                    state: ReportState::Ready,
                    summary: "did it".to_string(),
                    question: None,
                    reviewed: false,
                }),
                worker: "aish".to_string(),
            }];
        }

        let restored = Supervisor::from_persisted(persisted);
        let view = restored.view();
        let row = &view.rows()[0];
        assert_eq!(
            row.stage,
            Stage::Person(supervisor_person_review()),
            "a stopped-but-reported ticket stays where a person can judge it"
        );
        assert!(
            restored.take_inputs(&row.id).is_empty(),
            "finished work must not be re-run on reload"
        );
    }

    fn supervisor_person_review() -> crate::stage::PersonAction {
        crate::stage::PersonAction::Review
    }

    #[test]
    fn a_running_assignment_restores_as_interrupted_and_is_relaunched() {
        use crate::domain::Assignment;

        let supervisor = Supervisor::new();
        let mut trigger = trigger("delegate-crash", "finish the job", "t");
        trigger.id = "delegate-crash".to_string();
        supervisor.receive(&trigger);
        // Take the launch so nothing else is queued, and pretend the worker
        // died with the process.
        let _ = supervisor.next_effect();
        let persisted = supervisor.export();
        let mut persisted = persisted;
        persisted.effects.clear();
        for ticket in &mut persisted.tickets {
            ticket.assignments = vec![Assignment {
                id: "a-1".to_string(),
                state: AssignmentState::Running,
                report: None,
                worker: "aish".to_string(),
            }];
        }

        let restored = Supervisor::from_persisted(persisted);
        let view = restored.view();
        let row = &view.rows()[0];
        assert_eq!(
            row.stage,
            Stage::Interrupted,
            "a dead worker must not read as working"
        );
        // The message is unread again, so the relaunch has something to run.
        assert!(
            restored
                .take_inputs(&row.id)
                .iter()
                .any(|t| t == "finish the job"),
            "the interrupted turn's input must be deliverable again"
        );
    }

    fn step(id: &str, prompt: &str, depends_on: &[&str], priority: u8) -> PlanStep {
        PlanStep {
            id: id.to_string(),
            title: format!("title of {id}"),
            prompt: prompt.to_string(),
            depends_on: depends_on.iter().map(|d| d.to_string()).collect(),
            priority,
            acceptance: vec![format!("{id} is checked")],
        }
    }

    #[test]
    fn accepting_a_plan_creates_one_ticket_per_step_with_its_edges() {
        let supervisor = Supervisor::new();
        let thread = ThreadKey("plan-thread".to_string());
        let steps = vec![
            step("scan", "scan the tree", &[], 2),
            step("fix", "fix what broke", &["scan"], 1),
            step("report", "write the report", &["fix"], 0),
        ];
        let ids = supervisor.accept_plan(&thread, "clean up the tree", &steps);
        assert_eq!(ids.len(), 3, "one ticket per step: {ids:?}");

        let view = supervisor.view();
        assert_eq!(view.rows().len(), 3);
        let row = |id: &str| view.rows().iter().find(|r| r.id == id).expect("row");
        assert_eq!(row(&ids[0]).title, "title of scan");
        assert_eq!(row(&ids[0]).goal, "scan the tree");
        assert_eq!(row(&ids[0]).thread, "plan-thread");
        // Edges point at the created ids of the declared dependencies.
        assert!(supervisor.open_prereqs(&ids[0]).is_empty());
        assert_eq!(supervisor.open_prereqs(&ids[1]), vec![ids[0].clone()]);
        assert_eq!(supervisor.open_prereqs(&ids[2]), vec![ids[1].clone()]);
    }

    #[test]
    fn only_the_roots_of_a_plan_are_launched() {
        let supervisor = Supervisor::new();
        let thread = ThreadKey("plan-thread".to_string());
        let steps = vec![
            step("a", "first", &[], 0),
            step("b", "second", &[], 0),
            step("c", "third", &["a", "b"], 0),
        ];
        let ids = supervisor.accept_plan(&thread, "goal", &steps);
        let mut launched = Vec::new();
        while let Some(effect) = supervisor.next_effect() {
            assert_eq!(effect.effect.kind(), "launch");
            if let crate::engine::Effect::Launch { ticket_id } = effect.effect {
                launched.push(ticket_id);
            }
        }
        assert_eq!(launched.len(), 2, "only roots start: {launched:?}");
        assert!(launched.contains(&ids[0]));
        assert!(launched.contains(&ids[1]));
        assert!(!launched.contains(&ids[2]));
    }

    #[test]
    fn a_plan_step_over_finished_work_is_launched_immediately() {
        // A prerequisite that already delivered its work is satisfied, so a
        // step depending on it is runnable the moment the plan is accepted. A
        // naive "launch only roots" would strand it with no effect at all.
        let supervisor = Supervisor::new();
        let thread = ThreadKey("plan-thread".to_string());
        let solo = vec![step("scan", "scan the tree", &[], 0)];
        let upstream = supervisor.accept_plan(&thread, "goal", &solo);
        while supervisor.next_effect().is_some() {}
        assert!(supervisor.assignment_started(&upstream[0], false));
        supervisor
            .report(&upstream[0], report(ReportState::Ready, None))
            .expect("upstream delivered");

        let follower = vec![step("fix", "fix what broke", &["scan"], 0)];
        let ids = supervisor.accept_plan(&thread, "goal", &follower);
        assert_eq!(ids.len(), 1, "the new step is created");
        let mut launched = Vec::new();
        while let Some(effect) = supervisor.next_effect() {
            if let crate::engine::Effect::Launch { ticket_id } = effect.effect {
                launched.push(ticket_id);
            }
        }
        assert_eq!(
            launched,
            vec![ids[0].clone()],
            "the step must be dispatched, not left stranded"
        );
        // And it really is not held: the slot is granted.
        assert!(supervisor.assignment_started(&ids[0], false));
    }

    #[test]
    fn re_accepting_the_same_plan_creates_nothing_new() {
        let supervisor = Supervisor::new();
        let thread = ThreadKey("plan-thread".to_string());
        let steps = vec![step("a", "first", &[], 0), step("b", "second", &["a"], 0)];
        let first = supervisor.accept_plan(&thread, "goal", &steps);
        while supervisor.next_effect().is_some() {}
        let second = supervisor.accept_plan(&thread, "goal", &steps);
        assert!(second.is_empty(), "the plan is already applied: {second:?}");
        assert_eq!(supervisor.view().rows().len(), first.len());

        // A different prompt for the same step id is different work.
        let changed = vec![step("a", "first, but differently", &[], 0)];
        let third = supervisor.accept_plan(&thread, "goal", &changed);
        assert_eq!(third.len(), 1);
        assert_ne!(third[0], first[0]);
    }

    #[test]
    fn a_plan_step_inherits_the_goals_delegation() {
        // The planner restates the goal as a bare task and drops who runs it;
        // the dispatcher reads the ticket text alone, so without the injection
        // "用 omp …" would run on the default rung and the instruction would be
        // silently lost.
        let supervisor = Supervisor::new();
        let thread = ThreadKey("delegated-plan".to_string());
        let steps = vec![step("fix", "修一下这个测试", &[], 0)];
        let ids = supervisor.accept_plan(&thread, "用 omp 修一下这个测试", &steps);
        assert_eq!(ids.len(), 1);

        let view = supervisor.view();
        let row = view.rows().iter().find(|r| r.id == ids[0]).expect("row");
        assert_eq!(row.goal, "用 omp\n修一下这个测试");
        assert_eq!(
            crate::escalate::requested_agent(&row.goal),
            Some(Agent::Omp)
        );
        // The injection is part of the prompt that is hashed, and it happens
        // before the hash, so a second submission of the same plan is still the
        // same plan: nothing new is created.
        while supervisor.next_effect().is_some() {}
        let again = supervisor.accept_plan(&thread, "用 omp 修一下这个测试", &steps);
        assert!(again.is_empty(), "re-applied plan added {again:?}");
    }

    #[test]
    fn a_step_that_names_its_own_agent_keeps_it() {
        // The planner may deliberately route one step elsewhere. Prepending the
        // goal's agent would put two names in one prompt and leave the
        // dispatcher picking the leftmost — the plan's own choice would lose.
        let supervisor = Supervisor::new();
        let thread = ThreadKey("split-plan".to_string());
        let steps = vec![
            step("fix", "use claude to fix the parser", &[], 0),
            step("test", "跑测试", &[], 0),
        ];
        let ids = supervisor.accept_plan(&thread, "用 omp 修解析器并跑测试", &steps);
        let view = supervisor.view();
        let goal = |id: &str| {
            view.rows()
                .iter()
                .find(|r| r.id == id)
                .expect("row")
                .goal
                .clone()
        };
        assert_eq!(goal(&ids[0]), "use claude to fix the parser");
        assert_eq!(
            crate::escalate::requested_agent(&goal(&ids[0])),
            Some(Agent::Claude)
        );
        // A step that names nobody still inherits the goal's instruction.
        assert_eq!(goal(&ids[1]), "用 omp\n跑测试");
    }

    #[test]
    fn a_plan_step_inherits_the_goals_working_directory() {
        let supervisor = Supervisor::new();
        let thread = ThreadKey("workdir-plan".to_string());
        let steps = vec![step("fix", "修复测试", &[], 0)];
        let ids = supervisor.accept_plan(
            &thread,
            "调用 omp，工作目录 /tmp/aish-project，修复测试",
            &steps,
        );
        assert_eq!(ids.len(), 1);
        let view = supervisor.view();
        let row = view.rows().iter().find(|r| r.id == ids[0]).expect("row");
        assert!(
            row.goal.contains("工作目录：\"/tmp/aish-project\""),
            "the plan step must carry the quoted project directory: {}",
            row.goal
        );
        // Steps that already name a working directory are not duplicated.
        let explicit = vec![step("fix", "调用 omp\n工作目录：\"/tmp/other\"", &[], 0)];
        let ids =
            supervisor.accept_plan(&thread, "调用 omp，工作目录 /tmp/aish-project", &explicit);
        let view = supervisor.view();
        let row = view.rows().iter().find(|r| r.id == ids[0]).expect("row");
        assert!(
            !row.goal.contains("工作目录：\"/tmp/aish-project\""),
            "{}",
            row.goal
        );
    }

    #[test]
    fn a_goal_without_a_delegation_leaves_prompts_untouched() {
        let supervisor = Supervisor::new();
        let thread = ThreadKey("plain-plan".to_string());
        let steps = vec![step("scan", "scan the tree", &[], 0)];
        let ids = supervisor.accept_plan(&thread, "clean up the tree", &steps);
        let view = supervisor.view();
        let row = view.rows().iter().find(|r| r.id == ids[0]).expect("row");
        assert_eq!(row.goal, "scan the tree");
        // A mention is not an instruction, so nothing is injected either.
        let ids = supervisor.accept_plan(
            &ThreadKey("mention-plan".to_string()),
            "the omp config is stale",
            &[step("scan", "scan the tree", &[], 0)],
        );
        let view = supervisor.view();
        let row = view.rows().iter().find(|r| r.id == ids[0]).expect("row");
        assert_eq!(row.goal, "scan the tree");
    }

    #[test]
    fn a_plan_step_may_depend_on_a_ticket_already_on_the_board() {
        // The planner is allowed to order new work behind existing Agenda
        // items, and those ids are not steps of this plan. Dropping the edge
        // would run the step before its prerequisite without a word.
        let supervisor = Supervisor::new();
        let upstream = supervisor.receive_with_tickets(&ask("seed", "seed-thread"));
        let existing = upstream.tickets[0].clone();
        assert!(supervisor.known_ticket_ids().contains(&existing));
        while supervisor.next_effect().is_some() {}

        let thread = ThreadKey("agenda-plan".to_string());
        let steps = vec![step("follow", "follow up", &[existing.as_str()], 0)];
        let ids = supervisor.accept_plan(&thread, "goal", &steps);
        assert_eq!(ids.len(), 1);
        assert_eq!(
            supervisor.open_prereqs(&ids[0]),
            vec![existing.clone()],
            "the Agenda edge must be kept"
        );
        // An edge naming nothing at all is still discarded, never invented.
        let steps = vec![step("orphan", "do it", &["tk-missing"], 0)];
        let ids = supervisor.accept_plan(&thread, "goal", &steps);
        assert_eq!(ids.len(), 1);
        assert!(supervisor.open_prereqs(&ids[0]).is_empty());
    }

    #[test]
    fn plan_priority_and_acceptance_survive_a_store_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = crate::store::Location::File(dir.path().join("t.db"))
            .open()
            .expect("store");
        let supervisor = Supervisor::new();
        let thread = ThreadKey("plan-thread".to_string());
        let steps = vec![step("a", "first", &[], 7), step("b", "second", &["a"], 3)];
        let ids = supervisor.accept_plan(&thread, "goal", &steps);
        store.save(&supervisor.export()).expect("saved");

        let restored = Supervisor::from_persisted(store.load());
        let persisted = restored.export();
        let by_id = |id: &str| {
            persisted
                .tickets
                .iter()
                .find(|ticket| ticket.id == id)
                .expect("ticket kept")
        };
        assert_eq!(by_id(&ids[0]).priority, 7);
        assert_eq!(by_id(&ids[0]).acceptance, vec!["a is checked".to_string()]);
        assert_eq!(by_id(&ids[1]).priority, 3);
        assert_eq!(by_id(&ids[1]).prereqs, vec![ids[0].clone()]);
    }

    #[test]
    fn accepting_finished_work_ends_the_ticket_and_releases_its_dependents() {
        use crate::plan::PlanStep;

        let supervisor = Supervisor::new();
        let thread = ThreadKey("plan-thread".to_string());
        supervisor.accept_plan(
            &thread,
            "ship it",
            &[
                PlanStep {
                    id: "a".to_string(),
                    title: "first".to_string(),
                    prompt: "do the first thing".to_string(),
                    depends_on: Vec::new(),
                    priority: 0,
                    acceptance: Vec::new(),
                },
                PlanStep {
                    id: "b".to_string(),
                    title: "second".to_string(),
                    prompt: "do the second thing".to_string(),
                    depends_on: vec!["a".to_string()],
                    priority: 0,
                    acceptance: Vec::new(),
                },
            ],
        );
        let ids: Vec<String> = supervisor
            .view()
            .rows()
            .iter()
            .map(|r| r.id.clone())
            .collect();
        assert_eq!(ids.len(), 2);
        // The root runs; the dependent is queued behind it.
        let launch = supervisor.next_effect().expect("a root launch");
        let root = match &launch.effect {
            crate::engine::Effect::Launch { ticket_id } => ticket_id.clone(),
            other => panic!("expected a launch, got {other:?}"),
        };
        supervisor
            .report(
                &root,
                Report {
                    state: ReportState::Ready,
                    summary: "done".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("report accepted");
        assert_eq!(
            supervisor.person_action(&root),
            Some(PersonAction::Review),
            "ready work waits for a person"
        );

        // Accepting ends it, and the dependent becomes launchable.
        supervisor.accept(&root).expect("accept");
        assert!(supervisor
            .view()
            .rows()
            .iter()
            .any(|r| r.id == root && r.stage == Stage::Ended));
        let mut launched = Vec::new();
        while let Some(effect) = supervisor.next_effect() {
            if let crate::engine::Effect::Launch { ticket_id } = effect.effect {
                launched.push(ticket_id);
            }
        }
        assert!(
            launched.iter().any(|id| id != &root),
            "the dependent must be launched after the root is accepted: {launched:?}"
        );
    }

    #[test]
    fn accepting_unfinished_work_is_refused() {
        let supervisor = Supervisor::new();
        supervisor.receive(&Trigger {
            id: "d-1".to_string(),
            kind: crate::domain::TriggerKind::UserAsk,
            actor: crate::domain::Actor::User,
            text: "work".to_string(),
            thread: ThreadKey("t".to_string()),
            acceptance: Vec::new(),
            at: 0,
        });
        let id = supervisor.view().rows()[0].id.clone();
        assert!(
            supervisor.accept(&id).is_err(),
            "there is nothing to review yet"
        );
    }

    #[test]
    fn first_downstream_dispatch_receives_a_bounded_prerequisite_result_card() {
        let supervisor = Supervisor::new();
        let thread = ThreadKey("handoff-thread".to_string());
        let steps = vec![
            step("source", "inspect", &[], 0),
            step("consumer", "use findings", &["source"], 0),
        ];
        let ids = supervisor.accept_plan(&thread, "goal", &steps);
        assert!(supervisor.assignment_started(&ids[0], false));
        supervisor.take_inputs(&ids[0]);
        supervisor
            .report(
                &ids[0],
                Report {
                    state: ReportState::Ready,
                    summary: "verified finding".into(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("upstream report");
        assert!(supervisor.assignment_started(&ids[1], false));
        let inputs = supervisor.take_inputs(&ids[1]);
        assert!(inputs[0].contains("[dependency result: title of source]"));
        assert!(inputs[0].contains("verified finding"));
        assert!(inputs.iter().any(|input| input == "use findings"));
        assert_eq!(supervisor.take_inputs(&ids[1]), Vec::<String>::new());
    }

    #[test]
    fn a_reviewed_failure_is_retried_with_the_reason_and_then_left_to_a_person() {
        let supervisor = Supervisor::new();
        supervisor.receive(&Trigger {
            id: "r-1".to_string(),
            kind: crate::domain::TriggerKind::UserAsk,
            actor: crate::domain::Actor::User,
            text: "do work".to_string(),
            thread: ThreadKey("r".to_string()),
            acceptance: Vec::new(),
            at: 0,
        });
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.next_effect();

        // A rejected review: the work ran and fell short.
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "the file was not created".to_string(),
                    question: None,
                    reviewed: true,
                },
            )
            .expect("report");
        let effects: Vec<String> = std::iter::from_fn(|| supervisor.next_effect())
            .map(|queued| format!("{:?}", queued.effect))
            .collect();
        assert!(
            effects.iter().any(|e| e.contains("Deliver")),
            "a reviewed failure must be re-dispatched instead of parked: {effects:?}"
        );
        let inputs = supervisor.take_inputs(&id);
        assert!(
            inputs
                .iter()
                .any(|text| text.contains("the file was not created")),
            "the retry must carry the reviewer's reason: {inputs:?}"
        );

        // The budget is finite: after DEFAULT_MAX_ATTEMPTS retries a reviewed
        // failure reaches a person instead of looping forever.
        let mut retried = 1;
        loop {
            supervisor
                .report(
                    &id,
                    Report {
                        state: ReportState::Failed,
                        summary: "still wrong".to_string(),
                        question: None,
                        reviewed: true,
                    },
                )
                .expect("report");
            let further: Vec<String> = std::iter::from_fn(|| supervisor.next_effect())
                .map(|queued| format!("{:?}", queued.effect))
                .collect();
            if !further.iter().any(|e| e.contains("Deliver")) {
                break;
            }
            retried += 1;
            assert!(
                retried <= i32::from(DEFAULT_MAX_ATTEMPTS),
                "the retry budget must run out: {retried} retries"
            );
        }
        assert_eq!(
            retried,
            i32::from(DEFAULT_MAX_ATTEMPTS),
            "the ticket gets exactly its configured retries"
        );
        assert_eq!(
            supervisor.person_action(&id),
            Some(PersonAction::Failed),
            "after the budget the ticket needs a person"
        );
    }

    /// A job that keeps failing stops firing instead of painting the board red
    /// every period.
    ///
    /// Five periods is the limit: the failed turn is one, and every fire that
    /// could not run behind it is another. The timer is paused with one line
    /// saying so, and registering the schedule again is what un-pauses it.
    #[test]
    fn a_timer_fire_carries_its_acceptance_criteria_to_the_ticket() {
        let supervisor = Supervisor::new();
        supervisor.schedule(TimerSpec {
            id: "tm-accept".to_string(),
            task: "check the deploy".to_string(),
            every_seconds: 60,
            thread: "th-accept".to_string(),
            next_due: 60,
            kind: crate::TimerKind::Goal,
            once: false,
            acceptance: vec!["the deploy check exits 0".to_string()],
        });
        assert_eq!(supervisor.fire_due_timers(60), 1);
        let view = supervisor.view();
        let row = &view.rows()[0];
        assert_eq!(row.acceptance, vec!["the deploy check exits 0".to_string()]);
    }

    #[test]
    fn a_later_trigger_merges_criteria_into_an_open_ticket_without_loosening_it() {
        let supervisor = Supervisor::new();
        let mut first = ask("check the deploy", "th-accept");
        first.acceptance = vec!["the deploy check exits 0".to_string()];
        supervisor.receive(&first);
        let id = supervisor.view().rows()[0].id.clone();

        let mut follow = ask("re-check the deploy after the config change", "th-accept");
        follow.id = "timer-merge-1".to_string();
        follow.kind = crate::domain::TriggerKind::Timer;
        follow.acceptance = vec!["the config diff is shown".to_string()];
        let outcome = supervisor.receive_with_tickets(&follow);
        assert_eq!(outcome.effect, IntakeEffect::Followup, "{outcome:?}");
        assert_eq!(outcome.tickets, vec![id.clone()]);

        let view = supervisor.view();
        let row = view.rows().iter().find(|row| row.id == id).expect("row");
        assert_eq!(
            row.acceptance,
            vec![
                "the deploy check exits 0".to_string(),
                "the config diff is shown".to_string()
            ],
            "existing criteria stay and new ones are appended: {:?}",
            row.acceptance
        );
    }

    #[test]
    fn a_timer_that_keeps_failing_is_paused_once() {
        let supervisor = Supervisor::new();
        let timer = || TimerSpec {
            id: "tm-nightly".to_string(),
            task: "run the nightly build".to_string(),
            every_seconds: 60,
            thread: "th-nightly".to_string(),
            next_due: 0,
            kind: crate::store::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        };
        supervisor.schedule(timer());
        assert_eq!(supervisor.fire_due_timers(60), 1, "the first fire runs");
        let id = supervisor.view().rows()[0].id.clone();
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "build broke".to_string(),
                    question: None,
                    reviewed: true,
                },
            )
            .expect("report");
        supervisor.record_timer_outcome(&id);

        // Four more fires cannot run behind the failed ticket; each is a
        // failed fire.
        let mut now = 60;
        for _ in 0..4 {
            now += 60;
            supervisor.fire_due_timers(now);
        }
        let paused: Vec<String> = supervisor
            .notices()
            .into_iter()
            .map(|notice| notice.text)
            .filter(|text| text.contains("已暂停"))
            .collect();
        assert_eq!(paused.len(), 1, "one line, not one per period: {paused:?}");
        assert!(paused[0].contains("nightly build"), "{}", paused[0]);

        // Paused means not fired, even when it is due.
        assert_eq!(supervisor.fire_due_timers(now + 60), 0);

        // Registering the same schedule again is the resume switch.
        let mut resumed = timer();
        resumed.next_due = now + 120;
        supervisor.schedule(resumed);
        assert!(
            !supervisor
                .state
                .lock()
                .timer_health
                .contains_key("tm-nightly"),
            "registering again clears the pause"
        );
        assert_eq!(supervisor.fire_due_timers(now + 120), 1);
    }

    /// A turn that worked clears the streak, so a timer that failed once and
    /// then succeeded is not one failure closer to being paused.
    #[test]
    fn a_working_timer_turn_resets_its_failure_streak() {
        let supervisor = Supervisor::new();
        supervisor.schedule(TimerSpec {
            id: "tm-1".to_string(),
            task: "collect the numbers".to_string(),
            every_seconds: 60,
            thread: "th-1".to_string(),
            next_due: 0,
            kind: crate::store::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        });
        supervisor.fire_due_timers(60);
        let id = supervisor.view().rows()[0].id.clone();
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "temporary".to_string(),
                    question: None,
                    reviewed: true,
                },
            )
            .expect("report");
        supervisor.record_timer_outcome(&id);
        assert_eq!(supervisor.state.lock().timer_health["tm-1"].failures, 1);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Ready,
                    summary: "done".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("report");
        supervisor.record_timer_outcome(&id);
        assert_eq!(supervisor.state.lock().timer_health["tm-1"].failures, 0);
    }

    #[test]
    fn a_direct_command_does_not_complete_over_an_unread_followup() {
        let supervisor = Supervisor::new();
        supervisor.schedule(TimerSpec {
            id: "tm-cmd".to_string(),
            task: "echo ok".to_string(),
            every_seconds: 60,
            thread: "th-cmd".to_string(),
            next_due: 0,
            kind: crate::TimerKind::Command,
            once: true,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(1), 1);
        let id = supervisor.view().rows()[0].id.clone();
        let (_, direct) = supervisor.take_turn_inputs(&id).expect("turn inputs");
        assert!(
            direct.is_some(),
            "the initial turn runs the literal command"
        );
        supervisor.say(&id, "also check the logs").expect("say");
        supervisor
            .report_delivery_from(
                &id,
                Report {
                    state: ReportState::Ready,
                    summary: "ok".to_string(),
                    question: None,
                    reviewed: false,
                },
                "shell",
                None,
                true,
            )
            .expect("report");
        let state = supervisor.state.lock();
        let ticket = state.tickets.iter().find(|t| t.id == id).expect("ticket");
        assert!(
            !ticket.ended,
            "an unread follow-up keeps the ticket open so its delivery is not dropped"
        );
    }

    #[test]
    fn a_retry_turn_keeps_the_timers_health_attribution() {
        let supervisor = Supervisor::new();
        supervisor.schedule(TimerSpec {
            id: "tm-retry".to_string(),
            task: "run the check".to_string(),
            every_seconds: 60,
            thread: "th-retry".to_string(),
            next_due: 0,
            kind: crate::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(1), 1);
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.take_inputs(&id);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "first try failed".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("report");
        supervisor.record_timer_outcome(&id);
        assert_eq!(supervisor.state.lock().timer_health["tm-retry"].failures, 1);

        supervisor.retry(&id).expect("retry queued");
        assert!(
            supervisor
                .take_inputs(&id)
                .iter()
                .any(|text| text.contains("retry") || text.contains("run the check")),
            "the retry input is consumed"
        );
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Ready,
                    summary: "retry worked".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("report");
        supervisor.record_timer_outcome(&id);
        assert_eq!(
            supervisor.state.lock().timer_health["tm-retry"].failures,
            0,
            "a successful retry clears the timer's failure streak"
        );
    }

    #[test]
    fn a_retry_does_not_inherit_a_timer_through_an_intervening_person_turn() {
        let supervisor = Supervisor::new();
        supervisor.schedule(TimerSpec {
            id: "tm-middle".to_string(),
            task: "check the timer work".to_string(),
            every_seconds: 60,
            thread: "th-middle".to_string(),
            next_due: 0,
            kind: crate::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(1), 1);
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.take_turn_inputs(&id);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "timer failed".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("report");
        supervisor.record_timer_outcome(&id);
        assert_eq!(
            supervisor.state.lock().timer_health["tm-middle"].failures,
            1
        );

        // A person's unrelated instruction fails on the same ticket.
        supervisor.say(&id, "do something unrelated").expect("say");
        let _ = supervisor.take_turn_inputs(&id);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "person turn failed".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("report");
        supervisor.record_timer_outcome(&id);

        // Retrying that person turn must not clear the timer's streak.
        supervisor.retry(&id).expect("retry queued");
        let _ = supervisor.take_turn_inputs(&id);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Ready,
                    summary: "retry worked".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("report");
        supervisor.record_timer_outcome(&id);
        assert_eq!(
            supervisor.state.lock().timer_health["tm-middle"].failures,
            1
        );
    }

    #[test]
    fn a_user_turn_ignores_an_unread_timer_input_until_its_own_turn_consumes_it() {
        let supervisor = Supervisor::new();
        supervisor.schedule(TimerSpec {
            id: "tm-attr".to_string(),
            task: "check the deploy".to_string(),
            every_seconds: 60,
            thread: "th-attr".to_string(),
            next_due: 0,
            kind: crate::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        });
        supervisor.receive(&ask("do the user work", "th-attr"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.take_inputs(&id);
        // The timer fires while the person's turn is still running; its input
        // sits unread behind that turn.
        assert_eq!(supervisor.fire_due_timers(1), 1);
        assert_eq!(supervisor.view().rows().len(), 1);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Ready,
                    summary: "user work done".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("report");
        supervisor.record_timer_outcome(&id);
        assert!(
            !supervisor.state.lock().timer_health.contains_key("tm-attr"),
            "the user's turn must not count the unread timer input"
        );

        assert!(
            supervisor
                .take_inputs(&id)
                .iter()
                .any(|text| text.contains("check the deploy")),
            "the timer input is consumed by the next turn"
        );
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "timer work failed".to_string(),
                    question: None,
                    reviewed: true,
                },
            )
            .expect("report");
        supervisor.record_timer_outcome(&id);
        assert_eq!(supervisor.state.lock().timer_health["tm-attr"].failures, 1);
    }

    /// A timer fire skipped behind a waiting ticket is a scheduled-task
    /// failure too: it must enter the proactive plane with the task text.
    #[test]
    fn a_skipped_timer_fire_emits_a_proactive_signal_with_its_task() {
        let supervisor = Supervisor::new();
        let mut categories = std::collections::BTreeMap::new();
        categories.insert(
            crate::proactive::ProactiveCategory::Timer,
            crate::proactive::CategoryPolicy {
                enabled: true,
                max_depth: crate::proactive::ProactiveDepth::Notify,
                cooldown_secs: 0,
                hourly_cap: 10,
                daily_cap: 10,
                allow_auto_ticket: false,
            },
        );
        supervisor.set_proactive_policy(crate::proactive::ProactivePolicy {
            mode: crate::proactive::ProactiveMode::Active,
            categories,
            quiet_hours: None,
            max_open_cards: 1,
            slow_judge: crate::proactive::SlowJudgePolicy {
                enabled: false,
                ..Default::default()
            },
            digest_window_secs: 0,
            digest_max_items: 8,
        });
        supervisor.schedule(TimerSpec {
            id: "tm-clean".to_string(),
            task: "clean old dumps".to_string(),
            every_seconds: 60,
            thread: "th-clean".to_string(),
            next_due: 60,
            kind: crate::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(60), 1);
        let id = supervisor.view().rows()[0].id.clone();
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "disk full".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("report");
        // The open failed ticket makes the next scheduled fire skip; that skip
        // must still reach the proactive plane with the task attached.
        assert_eq!(supervisor.fire_due_timers(120), 1);
        let entry = supervisor
            .proactive_log()
            .into_iter()
            .rev()
            .find(|entry| entry.category == crate::proactive::ProactiveCategory::Timer)
            .expect("timer proactive entry");
        assert!(
            entry
                .decision
                .evidence
                .iter()
                .any(|line| line.contains("clean old dumps")),
            "evidence must carry the timer task: {:?}",
            entry.decision.evidence
        );
        assert!(
            matches!(entry.outcome, crate::proactive::ProactiveOutcome::Notice(_)),
            "the timer notice should be posted through the proactive plane: {:?}",
            entry.outcome
        );
        assert!(
            supervisor
                .notices()
                .iter()
                .any(|notice| notice.id.starts_with("n-proactive-")
                    && notice.text.contains("clean old dumps")),
            "the proactive notice must name the scheduled task: {:?}",
            supervisor.notices()
        );
    }

    /// A one-shot timer is removed when it fires, but its failed outcome must
    /// still reach the proactive plane with the task read from the ticket.
    #[test]
    fn a_one_shot_timer_failure_still_emits_a_proactive_signal() {
        let supervisor = Supervisor::new();
        let mut categories = std::collections::BTreeMap::new();
        categories.insert(
            crate::proactive::ProactiveCategory::Timer,
            crate::proactive::CategoryPolicy {
                enabled: true,
                max_depth: crate::proactive::ProactiveDepth::Notify,
                cooldown_secs: 0,
                hourly_cap: 10,
                daily_cap: 10,
                allow_auto_ticket: false,
            },
        );
        supervisor.set_proactive_policy(crate::proactive::ProactivePolicy {
            mode: crate::proactive::ProactiveMode::Active,
            categories,
            quiet_hours: None,
            max_open_cards: 1,
            slow_judge: crate::proactive::SlowJudgePolicy {
                enabled: false,
                ..Default::default()
            },
            digest_window_secs: 0,
            digest_max_items: 8,
        });
        supervisor.schedule(TimerSpec {
            id: "tm-once".to_string(),
            task: "rotate the daily token".to_string(),
            every_seconds: 0,
            thread: "th-once".to_string(),
            next_due: 60,
            kind: crate::TimerKind::Goal,
            once: true,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(60), 1);
        assert!(supervisor.timers().is_empty(), "one-shot is spent");
        let id = supervisor.view().rows()[0].id.clone();
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "token endpoint refused".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("report");
        supervisor.record_timer_outcome(&id);
        let entry = supervisor
            .proactive_log()
            .into_iter()
            .rev()
            .find(|entry| entry.category == crate::proactive::ProactiveCategory::Timer)
            .expect("timer proactive entry");
        assert!(
            entry
                .decision
                .evidence
                .iter()
                .any(|line| line.contains("rotate the daily token")),
            "one-shot failure must carry the task: {:?}",
            entry.decision.evidence
        );
        assert!(
            matches!(entry.outcome, crate::proactive::ProactiveOutcome::Notice(_)),
            "one-shot failure should post a proactive notice: {:?}",
            entry.outcome
        );
    }

    /// A one-shot is spent by firing: it must not stay on the board promising
    /// a fire that will never come, and its past `next_due` must not make the
    /// next tick fire it again.
    #[test]
    fn a_one_shot_timer_fires_once_and_leaves_the_board() {
        let supervisor = Supervisor::new();
        supervisor.schedule(TimerSpec {
            id: "at-1".to_string(),
            task: "analyze /home/xzx/app/test".to_string(),
            every_seconds: 0,
            thread: "th".to_string(),
            next_due: 1_000,
            kind: crate::TimerKind::Goal,
            once: true,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(999), 0, "not due yet");
        assert_eq!(
            supervisor.fire_due_timers(1_000),
            1,
            "fires at its due time"
        );
        assert!(
            supervisor.timers().is_empty(),
            "the row is gone after firing"
        );
        assert_eq!(
            supervisor.fire_due_timers(1_001),
            0,
            "and never fires again"
        );
        assert_eq!(
            supervisor.fire_due_timers(9_999),
            0,
            "however late the tick"
        );
    }

    /// A tick that slept past the due time still creates exactly one ticket:
    /// the trigger id is anchored to the due slot, not to the tick.
    #[test]
    fn a_late_tick_still_makes_one_ticket_for_a_one_shot() {
        let supervisor = Supervisor::new();
        supervisor.schedule(TimerSpec {
            id: "at-2".to_string(),
            task: "one look".to_string(),
            every_seconds: 0,
            thread: "th".to_string(),
            next_due: 500,
            kind: crate::TimerKind::Goal,
            once: true,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(9_000), 1);
        let ids: Vec<String> = supervisor
            .state
            .lock()
            .tickets
            .iter()
            .map(|ticket| ticket.id.clone())
            .collect();
        assert_eq!(ids.len(), 1, "one ticket, not one per missed slot: {ids:?}");
        assert!(ids[0].contains("at-2"), "{ids:?}");
    }

    /// A periodic timer still behaves as it did: it advances instead of going
    /// away.
    #[test]
    fn a_periodic_timer_survives_its_fire() {
        let supervisor = Supervisor::new();
        supervisor.schedule(TimerSpec {
            id: "ev-1".to_string(),
            task: "check".to_string(),
            every_seconds: 60,
            thread: "th".to_string(),
            next_due: 60,
            kind: crate::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(60), 1);
        let timers = supervisor.timers();
        assert_eq!(timers.len(), 1, "a periodic timer stays");
        assert_eq!(timers[0].next_due, 120, "and moves to its next slot");
    }

    /// A timer fire must not stack work behind a ticket that is waiting on a
    /// person.
    ///
    /// The audit found the loop this pins: a blocked ticket's timer kept
    /// firing, each fire appended an input and a `deliver`, and the turn that
    /// started found nothing to run and reported "no input". The skip consumes
    /// the slot (the schedule still advances) and is announced once per
    /// waiting streak rather than every period.
    #[test]
    fn a_timer_skips_a_ticket_that_is_waiting_on_a_person() {
        let supervisor = Supervisor::new();
        supervisor.set_retry_policy(RetryPolicy::new(2, 0));
        supervisor.receive(&ask("rotate the token", "th"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.next_effect();
        assert!(supervisor.assignment_started(&id, false));

        // Spend the retry budget: every reviewed failure is re-dispatched until
        // `max_attempts`, and the last one leaves the ticket waiting.
        for _ in 0..3 {
            supervisor
                .report(
                    &id,
                    Report {
                        state: ReportState::Failed,
                        summary: "the file was not created".to_string(),
                        question: None,
                        reviewed: true,
                    },
                )
                .expect("report");
        }
        let ticket = supervisor
            .state
            .lock()
            .tickets
            .iter()
            .find(|ticket| ticket.id == id)
            .cloned()
            .expect("ticket");
        assert!(
            ticket.waits_for_person(),
            "the failure is handed to a person"
        );
        assert_eq!(
            ticket.attempts, 2,
            "the re-dispatch budget is spent before the timer fires"
        );
        let inputs_before = ticket.inputs.len();
        let assignments_before = ticket.assignments.len();
        // Drain whatever the retries queued so the assertion below sees only
        // what the timer decides.
        while supervisor.next_effect().is_some() {}

        supervisor.schedule(TimerSpec {
            id: "t1".to_string(),
            task: "check t1".to_string(),
            every_seconds: 10,
            thread: "th".to_string(),
            next_due: 100,
            kind: crate::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(100), 1, "the slot is consumed");

        let ticket = supervisor
            .state
            .lock()
            .tickets
            .iter()
            .find(|ticket| ticket.id == id)
            .cloned()
            .expect("ticket");
        assert_eq!(
            ticket.inputs.len(),
            inputs_before,
            "a skipped fire appends no input"
        );
        assert_eq!(
            ticket.assignments.len(),
            assignments_before,
            "a skipped fire starts no turn"
        );
        assert!(
            supervisor.next_effect().is_none(),
            "a skipped fire queues no deliver"
        );
        let notices: Vec<crate::notice::Notice> = supervisor
            .notices()
            .into_iter()
            .filter(|notice| notice.id.starts_with("n-timer-skip-"))
            .collect();
        assert_eq!(notices.len(), 1, "the skip is visible in CHAT: {notices:?}");
        assert!(
            notices[0].text.contains("跳过") && notices[0].text.contains("等待中"),
            "the line names the skip and the wait: {}",
            notices[0].text
        );

        // The same slot cannot speak twice: the id is the trigger's, and the
        // fire above used slot 10 (`100 / every_seconds`).
        supervisor.receive(&Trigger {
            id: "timer-t1-10".to_string(),
            kind: crate::domain::TriggerKind::Timer,
            actor: crate::domain::Actor::User,
            text: "check t1".to_string(),
            thread: ThreadKey("th".to_string()),
            acceptance: Vec::new(),
            at: 100,
        });
        assert_eq!(
            supervisor
                .notices()
                .iter()
                .filter(|notice| notice.id.starts_with("n-timer-skip-"))
                .count(),
            1,
            "a re-delivered slot is the same notice"
        );

        // A person's own message is what unblocks the ticket, so it must always
        // go through — the skip is scoped to timer fires.
        supervisor
            .say(&id, "try again with the new token")
            .expect("a person's message is accepted");
        assert!(
            supervisor.next_effect().is_some(),
            "the person's message queues the turn the timer could not"
        );
    }

    /// A blocked ticket's timer may skip many periods, but the same skip line
    /// must not repeat each time; the pause line carries the escalation.
    #[test]
    fn repeated_timer_skips_post_one_notice_until_paused() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("rotate the token", "th"));
        let id = supervisor.view().rows()[0].id.clone();
        while supervisor.next_effect().is_some() {}
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Blocked,
                    summary: "needs the vault password".to_string(),
                    question: Some("what is the vault password?".to_string()),
                    reviewed: false,
                },
            )
            .expect("report");
        supervisor.schedule(TimerSpec {
            id: "t-skip".to_string(),
            task: "check the rotation".to_string(),
            every_seconds: 10,
            thread: "th".to_string(),
            next_due: 100,
            kind: crate::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        });
        for step in 0..6 {
            let now = 100 + step * 10;
            if step < 5 {
                assert_eq!(supervisor.fire_due_timers(now), 1, "step {step}");
            } else {
                assert_eq!(
                    supervisor.fire_due_timers(now),
                    0,
                    "the fifth failure pauses the timer"
                );
            }
        }
        let notices = supervisor.notices();
        let skips = notices
            .iter()
            .filter(|notice| notice.id.starts_with("n-timer-skip-"))
            .count();
        assert_eq!(skips, 1, "one skip line per waiting streak: {notices:?}");
        let paused = notices
            .iter()
            .filter(|notice| notice.text.contains("已暂停"))
            .count();
        assert_eq!(paused, 1, "the pause still escalates once: {notices:?}");
    }

    /// A worker that reports `blocked` leaves the ticket waiting on a person
    /// without ever scheduling a retry, so the budget check alone would not
    /// catch it: `waits_for_person` is the condition that matters.
    #[test]
    fn a_timer_skips_a_ticket_whose_worker_reported_blocked() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("deploy the service", "deploy-th"));
        let id = supervisor.view().rows()[0].id.clone();
        while supervisor.next_effect().is_some() {}
        assert!(supervisor.assignment_started(&id, false));
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Blocked,
                    summary: "needs the vault password".to_string(),
                    question: Some("what is the vault password?".to_string()),
                    reviewed: false,
                },
            )
            .expect("report");
        assert_eq!(supervisor.person_action(&id), Some(PersonAction::Answer));

        let inputs_before = supervisor
            .state
            .lock()
            .tickets
            .iter()
            .find(|ticket| ticket.id == id)
            .map(|ticket| ticket.inputs.len())
            .expect("ticket");
        supervisor.schedule(TimerSpec {
            id: "t-deploy".to_string(),
            task: "check the deploy".to_string(),
            every_seconds: 30,
            thread: "deploy-th".to_string(),
            next_due: 90,
            kind: crate::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(90), 1);
        let inputs_after = supervisor
            .state
            .lock()
            .tickets
            .iter()
            .find(|ticket| ticket.id == id)
            .map(|ticket| ticket.inputs.len())
            .expect("ticket");
        assert_eq!(
            inputs_after, inputs_before,
            "a blocked ticket gets no timer input"
        );
        assert!(
            supervisor
                .notices()
                .iter()
                .any(|notice| notice.id == "n-timer-skip-timer-t-deploy-3"),
            "the skip names the slot that fired at 90s: {:?}",
            supervisor.notices()
        );
        // The schedule advanced: a skipped slot is not a paused timer.
        let timers = supervisor.timers();
        assert_eq!(timers[0].next_due, 120);
    }

    /// Dropping a dead effect must not swallow the unread work behind it.
    ///
    /// A downstream ticket whose prerequisite failed can never run its queued
    /// launch, so `next_effect` drops it. The input the launch would have run
    /// stays on the ticket; without a line the person sees work vanish with no
    /// explanation.
    #[test]
    fn dropping_dead_queued_work_says_so_in_chat() {
        let supervisor = Supervisor::new();
        let ids = graph(&supervisor, &[("up", &[], 0), ("down", &["up"], 0)]);
        let (up, down) = (ids[0].clone(), ids[1].clone());
        // `up` runs and fails for a reason nobody retries: `down` is doomed.
        assert_eq!(next_launch(&supervisor).as_deref(), Some(up.as_str()));
        assert!(supervisor.assignment_started(&up, false));
        supervisor
            .report(&up, report(ReportState::Failed, None))
            .expect("failed");

        let down_ticket = supervisor
            .state
            .lock()
            .tickets
            .iter()
            .find(|ticket| ticket.id == down)
            .cloned()
            .expect("downstream ticket");
        assert!(
            down_ticket.inputs.iter().any(|input| !input.read),
            "the downstream ticket still holds its creating ask"
        );

        // The queue holds `down`'s launch; taking the next effect purges it.
        while supervisor.next_effect().is_some() {}

        let notices = supervisor.notices();
        let dropped: Vec<&crate::notice::Notice> = notices
            .iter()
            .filter(|notice| notice.ticket == down)
            .collect();
        assert_eq!(
            dropped.len(),
            1,
            "the dropped work is reported once: {notices:?}"
        );
        assert!(
            dropped[0].text.contains("丢弃") && dropped[0].text.contains("不会运行"),
            "the line says the work was dropped and will not run: {}",
            dropped[0].text
        );
        assert!(
            dropped[0].text.contains("1 条"),
            "the line counts the unread inputs: {}",
            dropped[0].text
        );

        // A second purge of the same state is the same notice: enqueue another
        // dead effect for the same ticket and the line must not repeat.
        {
            let mut state = supervisor.state.lock();
            state.queue.enqueue(Effect::Deliver {
                ticket_id: down.clone(),
            });
        }
        while supervisor.next_effect().is_some() {}
        let again = supervisor
            .notices()
            .iter()
            .filter(|notice| notice.ticket == down)
            .count();
        assert_eq!(
            again, 1,
            "the notice id is the ticket and first unread input"
        );
    }

    #[test]
    fn a_worker_that_never_ran_is_not_retried_automatically() {
        let supervisor = Supervisor::new();
        supervisor.receive(&Trigger {
            id: "w-1".to_string(),
            kind: crate::domain::TriggerKind::UserAsk,
            actor: crate::domain::Actor::User,
            text: "do work".to_string(),
            thread: ThreadKey("w".to_string()),
            acceptance: Vec::new(),
            at: 0,
        });
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.next_effect();
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "every agent refused".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("report");
        let effects: Vec<String> = std::iter::from_fn(|| supervisor.next_effect())
            .map(|queued| format!("{:?}", queued.effect))
            .collect();
        assert!(
            !effects.iter().any(|e| e.contains("Deliver")),
            "a worker that never ran has told the person something actionable: {effects:?}"
        );
        assert_eq!(
            supervisor.person_action(&id),
            Some(PersonAction::Failed),
            "the person decides what to do about a worker that could not start"
        );
    }

    use std::sync::Arc;

    fn high_risk(ticket: &str) -> NewDecision {
        crate::decision::NewDecision::tool(ticket, "bash", crate::decision::RiskTier::High)
            .with_args("kubectl delete secret api-key -n stg")
            .why("destructive")
    }

    #[test]
    fn explicit_decision_never_creates_a_standing_grant() {
        let supervisor = Supervisor::new();
        let make = || {
            crate::decision::NewDecision::tool("tk-1", "bash", crate::decision::RiskTier::Medium)
                .with_args("sudo id")
                .why("sudo confirmation")
                .with_explicit_confirmation(true)
        };
        let decision = supervisor.request_decision(make());
        supervisor
            .decide_with_scope(&decision, true, crate::decision::ApprovalScope::Ticket)
            .expect("approve");
        let stored = supervisor.decision(&decision).expect("decision");
        assert_eq!(stored.scope, crate::decision::ApprovalScope::Once);
        assert!(
            !supervisor.approval_granted("tk-1", "bash", "sudo id"),
            "an explicit sudo confirmation must not become reusable"
        );

        let repeat = supervisor.request_decision(make());
        assert_ne!(repeat, decision, "a repeated request needs a fresh card");
        assert_eq!(
            supervisor.decision(&repeat).map(|d| d.state),
            Some(DecisionState::Pending)
        );
    }

    #[test]
    fn a_standing_grant_keys_on_the_lossless_target() {
        let supervisor = Supervisor::new();
        let decision = supervisor.request_decision(
            crate::decision::NewDecision::tool("tk-1", "bash", crate::decision::RiskTier::Medium)
                .with_args("touch 'a b'")
                .with_target("touch 'a  b'")
                .why("writes a file"),
        );
        supervisor
            .decide_with_scope(&decision, true, crate::decision::ApprovalScope::Ticket)
            .expect("approve");

        assert!(supervisor.approval_granted("tk-1", "bash", "touch 'a  b'"));
        assert!(
            !supervisor.approval_granted("tk-1", "bash", "touch 'a b'"),
            "a different command with the same display summary must ask again"
        );
    }

    #[test]
    fn explicit_decisions_distinguish_commands_with_the_same_summary() {
        let supervisor = Supervisor::new();
        let summary = "sudo echo aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa…";
        let make = |target: String| {
            crate::decision::NewDecision::tool("tk-1", "bash", crate::decision::RiskTier::Medium)
                .with_args(summary)
                .with_target(target)
                .why("sudo confirmation")
                .with_explicit_confirmation(true)
        };

        let first =
            supervisor.request_decision(make(format!("sudo echo {} tail-one", "a".repeat(130))));
        let second =
            supervisor.request_decision(make(format!("sudo echo {} tail-two", "a".repeat(130))));

        assert_ne!(
            first, second,
            "different full targets must not share an explicit card"
        );
        assert_eq!(supervisor.pending_decisions().len(), 2);
    }

    /// A ticket-scoped answer covers the same call and nothing else.
    #[test]
    fn a_ticket_scoped_approval_covers_only_that_call() {
        let supervisor = Supervisor::new();
        let decision = supervisor.request_decision(
            crate::decision::NewDecision::tool("tk-1", "bash", crate::decision::RiskTier::Medium)
                .with_args("cargo test --all")
                .why("runs a command"),
        );
        supervisor
            .decide_with_scope(&decision, true, crate::decision::ApprovalScope::Ticket)
            .expect("approve");
        assert!(supervisor.approval_granted("tk-1", "bash", "cargo test --all"));
        assert!(
            !supervisor.approval_granted("tk-2", "bash", "cargo test --all"),
            "another ticket asks again"
        );
        assert!(
            !supervisor.approval_granted("tk-1", "bash", "rm -rf /"),
            "another target asks again"
        );
        assert!(
            !supervisor.approval_granted("tk-1", "write_file", "cargo test --all"),
            "another tool asks again"
        );

        // A one-shot answer leaves no standing grant behind.
        let once = supervisor.request_decision(
            crate::decision::NewDecision::tool("tk-1", "bash", crate::decision::RiskTier::Medium)
                .with_args("ls")
                .why("lists files"),
        );
        supervisor.decide(&once, true).expect("approve");
        assert!(!supervisor.approval_granted("tk-1", "bash", "ls"));
    }

    #[test]
    fn a_decision_is_raised_pending_and_answered_once() {
        let supervisor = Supervisor::new();
        let id = supervisor.request_decision(high_risk("tk-1"));
        let decision = supervisor.decision(&id).expect("raised");
        assert_eq!(decision.state, DecisionState::Pending);
        assert_eq!(decision.tool, "bash");
        assert_eq!(decision.risk, crate::decision::RiskTier::High);
        assert_eq!(supervisor.pending_decisions().len(), 1);

        supervisor.decide(&id, true).expect("approve");
        assert_eq!(
            supervisor.decision(&id).map(|d| d.state),
            Some(DecisionState::Approved)
        );
        assert!(supervisor.pending_decisions().is_empty());
        // A second answer is refused rather than overwriting the first.
        assert!(supervisor.decide(&id, false).is_err());
        assert!(supervisor.decide("d-unknown", true).is_err());
    }

    #[test]
    fn an_answered_question_asked_again_is_a_new_decision() {
        let supervisor = Supervisor::new();
        let first = supervisor.request_decision(high_risk("tk-1"));
        supervisor.decide(&first, true).expect("approve");
        let second = supervisor.request_decision(high_risk("tk-1"));
        assert_ne!(
            first, second,
            "a verdict answers the call it was asked for, not the next one"
        );
        assert_eq!(
            supervisor.decision(&second).map(|d| d.state),
            Some(DecisionState::Pending),
            "the second call asks again instead of replaying the approval"
        );
        assert_eq!(supervisor.pending_decisions().len(), 1);
    }

    #[test]
    fn a_pending_occurrence_is_joined_not_multipled() {
        let supervisor = Supervisor::new();
        let first = supervisor.request_decision(high_risk("tk-1"));
        supervisor.decide(&first, false).expect("deny");
        let second = supervisor.request_decision(high_risk("tk-1"));
        assert_ne!(first, second, "a answered id is not reused");
        // The second question is still open: a third identical request joins
        // it instead of stacking `-2`.
        let third = supervisor.request_decision(high_risk("tk-1"));
        assert_eq!(second, third);
        assert_eq!(supervisor.pending_decisions().len(), 1);
    }

    #[test]
    fn approving_a_question_restarts_the_stall_clock() {
        let supervisor = Supervisor::new();
        supervisor.receive(&crate::domain::Trigger {
            id: "h-1".to_string(),
            kind: crate::domain::TriggerKind::UserAsk,
            actor: crate::domain::Actor::User,
            text: "rotate the token".to_string(),
            thread: crate::domain::ThreadKey("th-1".to_string()),
            acceptance: Vec::new(),
            at: 0,
        });
        let ticket = supervisor.view().rows()[0].id.clone();
        assert!(supervisor.assignment_started(&ticket, false));
        let before = supervisor
            .state
            .lock()
            .tickets
            .iter()
            .find(|t| t.id == ticket)
            .map(|t| t.last_progress_at)
            .expect("ticket");
        let id = supervisor.request_decision(high_risk(&ticket));
        std::thread::sleep(std::time::Duration::from_millis(1100));
        supervisor.decide(&id, true).expect("approve");
        let after = supervisor
            .state
            .lock()
            .tickets
            .iter()
            .find(|t| t.id == ticket)
            .map(|t| t.last_progress_at)
            .expect("ticket");
        assert!(
            after > before,
            "the wait ends where the stall clock must restart: {before} -> {after}"
        );
    }

    #[test]
    fn every_automatic_verdict_gets_its_own_audit_row() {
        let supervisor = Supervisor::new();
        let same = || {
            crate::decision::NewDecision::tool("tk-1", "bash", crate::decision::RiskTier::Medium)
                .with_args("ls -la")
        };
        let first =
            supervisor.record_auto_decision(same(), crate::decision::ApprovalOutcome::Approved);
        let second =
            supervisor.record_auto_decision(same(), crate::decision::ApprovalOutcome::Approved);
        assert_ne!(first, second, "a repeat approval is its own row");
        assert_eq!(
            supervisor.decisions().len(),
            2,
            "the AUTO column keeps both, with their own undo windows"
        );
    }

    #[test]
    fn the_same_question_asked_twice_is_one_decision() {
        let supervisor = Supervisor::new();
        let first = supervisor.request_decision(high_risk("tk-1"));
        let second = supervisor.request_decision(high_risk("tk-1"));
        assert_eq!(first, second);
        assert_eq!(supervisor.decisions().len(), 1);
        // A different ticket asking the same question is its own decision.
        let other = supervisor.request_decision(high_risk("tk-2"));
        assert_ne!(first, other);
        assert_eq!(supervisor.decisions().len(), 2);
    }

    #[test]
    fn awaiting_an_approved_decision_returns_when_it_is_answered() {
        let supervisor = Arc::new(Supervisor::new());
        let id = supervisor.request_decision(high_risk("tk-1"));
        let waiter = {
            let supervisor = Arc::clone(&supervisor);
            let id = id.clone();
            std::thread::spawn(move || supervisor.await_decision(&id, Duration::from_secs(5)))
        };
        std::thread::sleep(Duration::from_millis(20));
        supervisor.decide(&id, true).expect("approve");
        assert_eq!(waiter.join().expect("waiter"), DecisionState::Approved);
    }

    #[test]
    fn awaiting_a_denied_decision_reports_the_denial() {
        let supervisor = Arc::new(Supervisor::new());
        let id = supervisor.request_decision(high_risk("tk-1"));
        let waiter = {
            let supervisor = Arc::clone(&supervisor);
            let id = id.clone();
            std::thread::spawn(move || supervisor.await_decision(&id, Duration::from_secs(5)))
        };
        std::thread::sleep(Duration::from_millis(20));
        supervisor.decide(&id, false).expect("deny");
        assert_eq!(waiter.join().expect("waiter"), DecisionState::Denied);
    }

    #[test]
    fn awaiting_past_the_timeout_answers_denied() {
        let supervisor = Supervisor::new();
        let id = supervisor.request_decision(high_risk("tk-1"));
        let started = Instant::now();
        let state = supervisor.await_decision(&id, Duration::from_millis(50));
        assert_eq!(state, DecisionState::Denied);
        assert!(started.elapsed() >= Duration::from_millis(50));
        // The question itself is still open: a timeout answers the *worker*,
        // it does not fabricate a person's answer in the record.
        assert_eq!(
            supervisor.decision(&id).map(|d| d.state),
            Some(DecisionState::Pending)
        );
        // An unknown id is a refusal as well, never an accidental approval.
        assert_eq!(
            supervisor.await_decision("d-unknown", Duration::from_millis(1)),
            DecisionState::Denied
        );
    }

    #[test]
    fn an_auto_decision_is_undoable_only_inside_its_window() {
        let supervisor = Supervisor::new();
        let id = supervisor.record_auto_decision(
            high_risk("tk-1"),
            crate::decision::ApprovalOutcome::Approved,
        );
        assert!(id.starts_with(AUTO_ID_PREFIX));
        let raised = supervisor.decision(&id).expect("recorded").at;
        assert!(supervisor.auto_undoable(&id, raised + AUTO_UNDO_WINDOW_SECS));
        assert!(!supervisor.auto_undoable(&id, raised + AUTO_UNDO_WINDOW_SECS + 1));

        // A human-answered decision is not an automatic one.
        let manual = supervisor.request_decision(high_risk("tk-2"));
        supervisor.decide(&manual, true).expect("approve");
        assert!(!supervisor.auto_undoable(&manual, now_secs()));
        assert!(supervisor.undo_auto(&manual, now_secs()).is_err());
        assert!(supervisor
            .undo_auto(&id, raised + AUTO_UNDO_WINDOW_SECS + 1)
            .is_err());
        let undo = supervisor
            .undo_auto(&id, raised + 5)
            .expect("inside the window");
        assert_eq!(
            supervisor.decision(&undo).map(|d| d.state),
            Some(DecisionState::Pending)
        );
    }

    #[test]
    fn watch_values_and_decisions_survive_a_store_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = crate::store::Location::File(dir.path().join("t.db"))
            .open()
            .expect("store");
        let supervisor = Supervisor::new();
        let id = supervisor.request_decision(high_risk("tk-1"));
        supervisor.decide(&id, true).expect("approve");
        supervisor.record_auto_decision(
            crate::decision::NewDecision::tool("tk-1", "read_file", crate::decision::RiskTier::Low),
            crate::decision::ApprovalOutcome::Approved,
        );
        supervisor.set_watch(vec![crate::watch::WatchItem::sample(
            &crate::watch::WatchSpec::new(
                "disk",
                "disk",
                crate::watch::WatchKind::Disk,
                "%",
                90.0,
                true,
            ),
            50.0,
            5,
        )]);

        store.save(&supervisor.export()).expect("saved");
        let restored = Supervisor::from_persisted(store.load());
        let decisions = restored.decisions();
        assert_eq!(decisions.len(), 2);
        assert_eq!(
            decisions.iter().find(|d| d.id == id).map(|d| d.state),
            Some(DecisionState::Approved)
        );
        let watch = restored.watch();
        assert_eq!(watch.len(), 1);
        assert_eq!(watch[0].id, "disk");
        assert_eq!(watch[0].limit, 90.0);
        assert!(!watch[0].is_bad());
    }

    #[test]
    fn the_session_table_is_shared_through_the_supervisor() {
        let supervisor = Supervisor::new();
        let table = crate::session::new_table();
        supervisor.set_sessions(std::sync::Arc::clone(&table));
        crate::session::update(&table, "tk-1", "task", |row| {
            row.state = crate::session::SessionState::Running;
            row.ctx_percent = 17;
        });
        let rows = supervisor.session_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].ctx_percent, 17);
        // The handle the caller kept and the one the supervisor hands out are
        // the same table, so a writer on the executor side is visible here.
        let shared = supervisor.sessions();
        crate::session::update(&shared, "tk-1", "task", |row| row.ctx_percent = 33);
        assert_eq!(supervisor.session_rows()[0].ctx_percent, 33);
    }

    #[test]
    fn a_relay_queues_the_handoff_as_the_next_turn_and_spends_budget() {
        let supervisor = Arc::new(Supervisor::new());
        let table = crate::session::new_table();
        supervisor.set_sessions(std::sync::Arc::clone(&table));
        supervisor.receive(&ask("rotate the token", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        // The first turn is in flight, then hands off.
        assert!(supervisor.assignment_started(&id, false));
        let _ = supervisor.take_inputs(&id);

        supervisor
            .relay(&id, "step 1 done; step 2 needs the new secret")
            .expect("relay accepted");
        let texts = supervisor.take_inputs(&id);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("step 1 done; step 2 needs the new secret"));
        assert!(texts[0].contains("Do not repeat work"));
        // The handoff spends one from the budget and is recorded on the row
        // the board reads.
        let row = supervisor.session_rows().into_iter().next().expect("row");
        assert_eq!(row.relays, 1);
        assert!(row.handoff.is_some());
    }

    #[test]
    fn a_relay_past_the_budget_is_refused_not_looped() {
        let supervisor = Arc::new(Supervisor::new());
        let table = crate::session::new_table();
        supervisor.set_sessions(std::sync::Arc::clone(&table));
        supervisor.receive(&ask("fix it", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        // The first turn already took its prompt, so only a relay could queue
        // anything afterwards.
        assert!(supervisor.assignment_started(&id, false));
        let _ = supervisor.take_inputs(&id);
        crate::session::update(&table, &id, "fix it", |row| {
            row.relays = crate::card::MAX_RELAYS_PER_TICKET;
        });
        match supervisor.relay(&id, "still going") {
            Err(Refusal::NotApplicable(reason)) => {
                assert!(reason.contains("relay budget"), "{reason}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(
            supervisor.take_inputs(&id).is_empty(),
            "a refused relay must not queue a turn"
        );
    }

    #[test]
    fn a_relay_to_an_ended_ticket_is_refused() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix it", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.stop(&id).expect("stopped");
        assert_eq!(
            supervisor.relay(&id, "handoff"),
            Err(Refusal::AlreadyEnded(id.clone()))
        );
        assert_eq!(
            supervisor.relay("tk-missing", "handoff"),
            Err(Refusal::UnknownTicket("tk-missing".to_string()))
        );
    }

    #[test]
    fn an_ended_ticket_forgets_its_session_row() {
        // The SESSIONS column must not show a finished ticket forever. The row
        // existed for a turn, and the ticket has none left.
        let supervisor = Supervisor::new();
        let table = crate::session::new_table();
        supervisor.set_sessions(std::sync::Arc::clone(&table));
        supervisor.receive(&ask("fix it", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        crate::session::update(&table, &id, "fix it", |row| {
            row.state = crate::session::SessionState::Running
        });
        assert_eq!(supervisor.session_rows().len(), 1);
        supervisor.stop(&id).expect("stopped");
        assert!(
            supervisor.session_rows().is_empty(),
            "a stopped ticket keeps no session row"
        );
    }

    #[test]
    fn an_accepted_ticket_forgets_its_session_row() {
        let supervisor = Supervisor::new();
        let table = crate::session::new_table();
        supervisor.set_sessions(std::sync::Arc::clone(&table));
        supervisor.receive(&ask("fix it", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor
            .report(&id, report(ReportState::Ready, None))
            .expect("report");
        crate::session::update(&table, &id, "fix it", |row| row.ctx_percent = 91);
        supervisor.accept(&id).expect("accepted");
        assert!(supervisor.session_rows().is_empty());
    }

    #[test]
    fn a_refusal_reads_as_a_sentence() {
        // The daemon sends the IPC error with `Display`; a debug shape there is
        // what a person saw as `NotApplicable("relay budget …")`.
        assert_eq!(
            Refusal::NotApplicable("relay budget spent; this task needs a person").to_string(),
            "relay budget spent; this task needs a person"
        );
        assert_eq!(
            Refusal::UnknownTicket("tk-1".to_string()).to_string(),
            "no such ticket: tk-1"
        );
        assert_eq!(
            Refusal::AlreadyEnded("tk-1".to_string()).to_string(),
            "ticket tk-1 is already over"
        );
    }

    fn disk_spec(limit: f64) -> WatchSpec {
        WatchSpec::new(
            "disk",
            "disk /",
            crate::watch::WatchKind::Disk,
            "%",
            limit,
            true,
        )
    }

    fn reading(value: f64, at: u64) -> WatchItem {
        WatchItem::sample(&disk_spec(90.0), value, at)
    }

    #[test]
    fn a_proposed_watch_installs_nothing_until_it_is_approved() {
        let supervisor = Supervisor::new();
        let id = supervisor
            .propose_watch(disk_spec(70.0), "staging filled up twice this week")
            .expect("proposed");

        // The card exists and asks about the condition, with the spec attached.
        let card = supervisor.decision(&id).expect("card");
        assert_eq!(card.kind, crate::decision::DecisionKind::ProposedWatch);
        assert_eq!(card.state, DecisionState::Pending);
        assert_eq!(
            card.spec.as_ref().map(|spec| spec.limit),
            Some(70.0),
            "the card carries exactly what approval would install"
        );
        assert_eq!(card.tool, "disk /");
        // Pending is not installed: the board is still empty.
        assert!(
            supervisor.watch().is_empty(),
            "a proposal must not sample anything before approval"
        );

        // Denying leaves the board as it was.
        supervisor.decide(&id, false).expect("deny");
        assert!(supervisor.watch().is_empty(), "a denied watch never exists");
        assert_eq!(
            supervisor.decision(&id).map(|d| d.state),
            Some(DecisionState::Denied)
        );
    }

    #[test]
    fn approving_a_proposed_watch_is_what_installs_it() {
        let supervisor = Supervisor::new();
        let id = supervisor
            .propose_watch(disk_spec(70.0), "why not")
            .expect("proposed");
        supervisor.decide(&id, true).expect("approve");

        let watch = supervisor.watch();
        assert_eq!(watch.len(), 1);
        assert_eq!(watch[0].id, "disk");
        assert_eq!(
            watch[0].limit, 70.0,
            "the approved threshold is the one stored"
        );
        assert_eq!(watch[0].origin, WatchOrigin::Proposed);
        assert!(watch[0].is_pending(), "approved but not sampled yet");
        assert_eq!(watch[0].display_value(), "--");
    }

    #[test]
    fn a_proposal_that_cannot_be_sampled_is_refused_rather_than_shown() {
        let supervisor = Supervisor::new();
        let bad = WatchSpec::new(
            "has space",
            "x",
            crate::watch::WatchKind::Disk,
            "%",
            90.0,
            true,
        );
        assert!(supervisor.propose_watch(bad, "why").is_err());
        assert!(
            supervisor.decisions().is_empty(),
            "no card for a bad definition"
        );

        // The same id twice is one watch, not two rows.
        supervisor
            .propose_watch(disk_spec(70.0), "first")
            .expect("proposed");
        supervisor
            .decide(&supervisor.decisions()[0].id, true)
            .expect("approve");
        assert!(supervisor.propose_watch(disk_spec(80.0), "again").is_err());
        assert_eq!(supervisor.watch().len(), 1);
    }

    #[test]
    fn a_person_asking_to_watch_installs_it_without_a_card() {
        let supervisor = Supervisor::new();
        let item = supervisor
            .enable_watch(disk_spec(85.0), WatchOrigin::User)
            .expect("enabled");
        assert_eq!(item.origin, WatchOrigin::User);
        assert_eq!(supervisor.watch()[0].limit, 85.0);

        // Re-enabling tightens the definition and keeps nothing stale.
        supervisor
            .enable_watch(disk_spec(95.0), WatchOrigin::User)
            .expect("tightened");
        assert_eq!(supervisor.watch().len(), 1);
        assert_eq!(supervisor.watch()[0].limit, 95.0);

        // A caller cannot claim the sampler's own origin.
        assert!(supervisor
            .enable_watch(disk_spec(1.0), WatchOrigin::Default)
            .is_err());
    }

    #[test]
    fn sampling_folds_into_the_trend_ring_and_an_approved_watch_survives() {
        let supervisor = Supervisor::new();
        supervisor.set_watch(vec![reading(40.0, 1)]);
        supervisor.set_watch(vec![reading(41.0, 2)]);
        let watch = supervisor.watch();
        assert_eq!(watch[0].history, vec![40.0, 41.0]);
        assert_eq!(watch[0].value, 41.0);

        // A watch a person enabled is not erased by a pass that did not read it.
        supervisor
            .enable_watch(
                WatchSpec::for_kind("work", "work disk", crate::watch::WatchKind::WorkDisk, 85.0),
                WatchOrigin::User,
            )
            .expect("enabled");
        supervisor.set_watch(vec![reading(42.0, 3)]);
        let ids: Vec<String> = supervisor.watch().iter().map(|i| i.id.clone()).collect();
        assert_eq!(ids, ["disk", "work"]);

        // A default watch the sampler stopped reading disappears.
        supervisor.set_watch(Vec::new());
        let ids: Vec<String> = supervisor.watch().iter().map(|i| i.id.clone()).collect();
        assert_eq!(ids, ["work"]);
    }

    #[test]
    fn a_breach_is_reported_once_and_stamped_on_its_row() {
        let supervisor = Supervisor::new();
        supervisor.set_watch(vec![reading(50.0, 1)]);

        // Crossing the line posts a line and marks the row.
        let breaches = supervisor.apply_watch_samples(vec![reading(95.0, 2)]);
        assert_eq!(breaches.len(), 1);
        assert_eq!(breaches[0].id, "disk");
        supervisor.note_board(breaches[0].message());
        supervisor.note_watch(&breaches[0].id, "已提醒");
        assert_eq!(supervisor.watch()[0].note, "已提醒");
        let notices = supervisor.notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].text, "▲ disk / 超过 95%，阈值 90%");
        assert_eq!(notices[0].ticket, "", "a monitor line is about the board");

        // Still out of range: the second pass says nothing new.
        let breaches = supervisor.apply_watch_samples(vec![reading(96.0, 3)]);
        assert!(breaches.is_empty(), "a standing alarm is not repeated");
        assert_eq!(supervisor.notices().len(), 1);
    }

    #[test]
    fn the_command_window_feeds_the_failure_watch() {
        let supervisor = Supervisor::new();
        assert_eq!(supervisor.command_failure_percent(), 0.0);
        for ok in [true, false, false, false] {
            supervisor.record_command_outcome(ok);
        }
        assert_eq!(supervisor.command_failure_percent(), 75.0);
    }

    #[test]
    fn removing_a_watch_reports_whether_it_existed() {
        let supervisor = Supervisor::new();
        supervisor
            .enable_watch(disk_spec(70.0), WatchOrigin::User)
            .expect("enabled");
        assert!(supervisor.remove_watch("disk"));
        assert!(supervisor.watch().is_empty());
        assert!(!supervisor.remove_watch("disk"), "nothing left to remove");
    }

    #[test]
    fn the_conversation_survives_a_store_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = crate::store::Location::File(dir.path().join("t.db"))
            .open()
            .expect("store");
        let supervisor = Supervisor::new();
        supervisor.note_board("▲ disk 越界");
        supervisor.note_ticket("tk-1", "✓ s1 完成");
        store.save(&supervisor.export()).expect("saved");

        let restored = Supervisor::from_persisted(store.load());
        let texts: Vec<String> = restored
            .notices()
            .iter()
            .map(|notice| notice.text.clone())
            .collect();
        assert_eq!(texts, ["▲ disk 越界", "✓ s1 完成"]);
    }

    // -----------------------------------------------------------------------
    // Autonomous exploration
    // -----------------------------------------------------------------------

    /// A board with one disk signal carrying `history` as its trend.
    fn board_with(history: &[f64]) -> Vec<WatchItem> {
        let spec = WatchSpec::for_kind("disk", "disk /", crate::watch::WatchKind::Disk, 90.0);
        let mut item = WatchItem::sample(&spec, history[0], 1);
        for value in &history[1..] {
            item.push_sample(*value);
        }
        vec![item]
    }

    /// A board whose disk signal sits just short of its line.
    fn board_with_approach(times: usize) -> Vec<WatchItem> {
        let mut history = vec![84.0];
        history.extend(vec![86.0; times.saturating_sub(1)]);
        board_with(&history)
    }

    #[test]
    fn the_plugin_raises_one_card_and_installs_nothing() {
        let supervisor = Supervisor::new();
        supervisor.set_watch(board_with_approach(3));
        let policy = crate::explore::ExplorePolicy {
            recurrences: 2,
            interval_secs: 0,
            ..crate::explore::ExplorePolicy::default()
        };
        let decision = supervisor.explore(&policy, 100).expect("a card");
        let pending = supervisor.pending_decisions();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, decision);
        assert_eq!(
            pending[0].kind,
            crate::decision::DecisionKind::ProposedWatch
        );
        assert_eq!(pending[0].spec.as_ref().map(|s| s.limit), Some(86.0));
        // Nothing was installed: the board still holds only the default row.
        let ids: Vec<String> = supervisor.watch().into_iter().map(|w| w.id).collect();
        assert_eq!(ids, ["disk"], "a proposal is a card, never a monitor");
    }

    #[test]
    fn approving_the_card_installs_it_and_denying_it_does_not() {
        let supervisor = Supervisor::new();
        supervisor.set_watch(board_with_approach(3));
        let policy = crate::explore::ExplorePolicy {
            recurrences: 2,
            interval_secs: 0,
            ..crate::explore::ExplorePolicy::default()
        };
        let approved = supervisor.explore(&policy, 100).expect("a card");
        supervisor.decide(&approved, true).expect("approve");
        let item = supervisor.watch_item("disk-early-86").expect("installed");
        assert_eq!(item.origin, WatchOrigin::Proposed);
        assert_eq!(item.limit, 86.0);
        assert!(item.is_pending(), "not sampled yet");

        // The other direction: a fresh supervisor, a denied card, no row.
        let supervisor = Supervisor::new();
        supervisor.set_watch(board_with_approach(3));
        let denied = supervisor.explore(&policy, 100).expect("a card");
        supervisor.decide(&denied, false).expect("deny");
        assert!(supervisor.watch_item("disk-early-86").is_none());
        assert!(supervisor.explore_memory().blocks(&WatchSpec::for_kind(
            "disk-early-86",
            "disk early",
            crate::watch::WatchKind::Disk,
            86.0
        )));
    }

    #[test]
    fn watch_rows_order_by_planner_priority() {
        let supervisor = Supervisor::new();
        let mut low = WatchSpec::for_kind("low", "low", crate::watch::WatchKind::Disk, 90.0);
        low.priority = -2;
        let mut high = WatchSpec::for_kind("high", "high", crate::watch::WatchKind::Memory, 10.0);
        high.priority = 7;
        let normal = WatchSpec::for_kind("normal", "normal", crate::watch::WatchKind::Load, 8.0);
        supervisor
            .enable_watch(low, WatchOrigin::User)
            .expect("low watch");
        supervisor
            .enable_watch(normal, WatchOrigin::User)
            .expect("normal watch");
        supervisor
            .enable_watch(high, WatchOrigin::User)
            .expect("high watch");
        let ids: Vec<String> = supervisor.watch().into_iter().map(|item| item.id).collect();
        assert_eq!(ids, ["high", "normal", "low"]);
    }

    #[test]
    fn a_denied_proposal_is_not_raised_again_but_a_stricter_line_still_is() {
        let supervisor = Supervisor::new();
        supervisor.set_watch(board_with_approach(3));
        let policy = crate::explore::ExplorePolicy {
            recurrences: 2,
            interval_secs: 0,
            ..crate::explore::ExplorePolicy::default()
        };
        let denied = supervisor.explore(&policy, 100).expect("a card");
        assert_eq!(
            supervisor
                .decision(&denied)
                .and_then(|decision| decision.spec)
                .map(|spec| spec.limit),
            Some(86.0)
        );
        supervisor.decide(&denied, false).expect("deny");

        // Same evidence, next tick: nothing to say.
        assert!(supervisor.explore(&policy, 200).is_none());

        // A stricter line is a different question and may be asked: 82 alerts
        // earlier than the 86 the person turned down. Replacing the row (rather
        // than folding a sample into it) is what makes the window exact.
        assert!(supervisor.remove_watch("disk"));
        supervisor.set_watch(board_with(&[80.0, 82.0]));
        let stricter = supervisor.explore(&policy, 300).expect("a stricter line");
        assert_eq!(
            supervisor
                .decision(&stricter)
                .and_then(|decision| decision.spec)
                .map(|spec| spec.limit),
            Some(82.0)
        );
    }

    #[test]
    fn the_disabled_plugin_never_proposes() {
        let supervisor = Supervisor::new();
        supervisor.set_watch(board_with_approach(3));
        let policy = crate::explore::ExplorePolicy {
            enabled: false,
            recurrences: 2,
            interval_secs: 0,
            ..crate::explore::ExplorePolicy::default()
        };
        assert!(supervisor.explore(&policy, 100).is_none());
        assert!(supervisor.pending_decisions().is_empty());
    }

    #[test]
    fn an_unanswered_card_exhausts_the_pending_budget() {
        let supervisor = Supervisor::new();
        supervisor.set_watch(board_with_approach(3));
        let policy = crate::explore::ExplorePolicy {
            recurrences: 2,
            interval_secs: 0,
            max_pending: 1,
            ..crate::explore::ExplorePolicy::default()
        };
        assert!(supervisor.explore(&policy, 1_000).is_some());
        assert!(
            supervisor.explore(&policy, 1_001).is_none(),
            "one question at a time"
        );
    }

    #[test]
    fn the_interval_rate_limits_a_second_proposal_after_the_first_is_answered() {
        let supervisor = Supervisor::new();
        supervisor.set_watch(board_with_approach(3));
        let policy = crate::explore::ExplorePolicy {
            recurrences: 2,
            interval_secs: 600,
            max_pending: 4,
            // The refusal memory is off, so only the clock can explain silence.
            remember_refusals: false,
            ..crate::explore::ExplorePolicy::default()
        };
        let first = supervisor.explore(&policy, 1_000).expect("a card");
        supervisor.decide(&first, false).expect("deny");
        // New evidence, a line that has never been asked about: only the clock
        // can explain silence now. The row is dropped first because
        // `set_watch` folds a reading into the trend it already has, and this
        // window has to be exactly what the test says it is.
        assert!(supervisor.remove_watch("disk"));
        supervisor.set_watch(board_with(&[85.0, 87.0]));
        assert!(
            supervisor.explore(&policy, 1_100).is_none(),
            "too soon after the last proposal"
        );
        let second = supervisor.explore(&policy, 1_600).expect("a card");
        assert_eq!(
            supervisor
                .decision(&second)
                .and_then(|decision| decision.spec)
                .map(|spec| spec.limit),
            Some(87.0)
        );
    }

    #[test]
    fn a_ticket_waiting_on_a_person_silences_the_plugin() {
        let supervisor = Supervisor::new();
        supervisor.set_watch(board_with_approach(3));
        supervisor.receive(&ask("please fix the build", "t"));
        // Make the ticket `Waiting` with a question, i.e. person/answer.
        let id = supervisor.view().rows()[0].id.clone();
        supervisor
            .report_by(
                &id,
                crate::domain::Report {
                    state: crate::domain::ReportState::Waiting,
                    summary: String::new(),
                    question: Some("which branch?".to_string()),
                    reviewed: false,
                },
                "scripted",
            )
            .expect("report");
        assert_eq!(supervisor.person_action(&id), Some(PersonAction::Answer));
        let policy = crate::explore::ExplorePolicy {
            recurrences: 2,
            interval_secs: 0,
            ..crate::explore::ExplorePolicy::default()
        };
        assert!(
            supervisor.explore(&policy, 100).is_none(),
            "the board's attention belongs to the person's question"
        );
    }

    #[test]
    fn a_removed_default_is_never_reseeded() {
        let supervisor = Supervisor::new();
        let plan = || crate::watch::WatchPlan {
            specs: vec![
                WatchSpec::for_kind("disk", "disk /", crate::watch::WatchKind::Disk, 90.0),
                WatchSpec::for_kind("load", "load 1m", crate::watch::WatchKind::Load, 8.0),
            ],
            ..crate::watch::WatchPlan::default()
        };
        assert_eq!(supervisor.seed_default_watches(&plan()), 2);
        assert_eq!(
            supervisor.seed_default_watches(&plan()),
            0,
            "seeding is idempotent"
        );

        assert!(supervisor.remove_watch("disk"));
        assert!(supervisor.explore_memory().was_removed("disk"));
        assert_eq!(supervisor.seed_default_watches(&plan()), 0);
        assert!(supervisor.watch_item("disk").is_none());

        // The other signal is still there, and a manual enable overrules the
        // removal.
        assert!(supervisor.watch_item("load").is_some());
        supervisor
            .enable_watch(
                WatchSpec::for_kind("disk", "disk /", crate::watch::WatchKind::Disk, 90.0),
                WatchOrigin::User,
            )
            .expect("enable");
        assert!(!supervisor.explore_memory().was_removed("disk"));
    }

    #[test]
    fn a_config_threshold_replaces_the_persisted_default_and_keeps_its_history() {
        // A daemon restarted with a new `supervisor.watch` entry must apply the
        // new line to the row it already has: reseeding only when the board is
        // empty would leave the old threshold in the store forever.
        let supervisor = Supervisor::new();
        let plan = |limit: f64| crate::watch::WatchPlan {
            specs: vec![WatchSpec::for_kind(
                "disk",
                "disk /",
                crate::watch::WatchKind::Disk,
                limit,
            )],
            ..crate::watch::WatchPlan::default()
        };
        assert_eq!(supervisor.seed_default_watches(&plan(90.0)), 1);
        supervisor.set_watch(vec![WatchItem::sample(
            &WatchSpec::for_kind("disk", "disk /", crate::watch::WatchKind::Disk, 90.0),
            40.0,
            1,
        )]);

        assert_eq!(
            supervisor.seed_default_watches(&plan(95.0)),
            0,
            "an existing row is updated, not added"
        );
        let item = supervisor.watch_item("disk").expect("row");
        assert_eq!(item.limit, 95.0, "the config's line wins");
        assert_eq!(item.history, vec![40.0], "the trend survives the edit");
    }

    #[test]
    fn a_config_entry_switches_a_shipped_signal_off_without_remembering_it() {
        // `enabled: false` is the config's way to delete a default. Unlike a
        // row removed from the board, it is not a permanent refusal: dropping
        // the entry brings the signal back on the next start.
        let supervisor = Supervisor::new();
        let shipped = || {
            vec![
                WatchSpec::for_kind("disk", "disk /", crate::watch::WatchKind::Disk, 90.0),
                WatchSpec::for_kind("load", "load 1m", crate::watch::WatchKind::Load, 8.0),
            ]
        };
        assert_eq!(
            supervisor.seed_default_watches(&crate::watch::WatchPlan {
                specs: shipped(),
                ..crate::watch::WatchPlan::default()
            }),
            2
        );

        let off = crate::watch::WatchPlan {
            specs: vec![shipped()[1].clone()],
            disabled: vec!["disk".to_string()],
            explicit: vec!["disk".to_string()],
            problems: Vec::new(),
        };
        supervisor.seed_default_watches(&off);
        assert!(supervisor.watch_item("disk").is_none(), "switched off");
        assert!(!supervisor.explore_memory().was_removed("disk"));

        // The entry is gone from the config: the shipped signal returns.
        assert_eq!(
            supervisor.seed_default_watches(&crate::watch::WatchPlan {
                specs: shipped(),
                ..crate::watch::WatchPlan::default()
            }),
            1
        );
        assert!(supervisor.watch_item("disk").is_some());
    }

    #[test]
    fn seeding_refreshes_command_interval_and_priority_of_default_rows() {
        let supervisor = Supervisor::new();
        let mut spec =
            WatchSpec::for_kind("probe", "probe", crate::watch::WatchKind::Command, 10.0);
        spec.command = "printf 1".to_string();
        spec.interval_secs = 12;
        spec.priority = 3;
        let plan = crate::watch::WatchPlan {
            specs: vec![spec.clone()],
            ..crate::watch::WatchPlan::default()
        };
        assert_eq!(supervisor.seed_default_watches(&plan), 1);
        let item = supervisor.watch_item("probe").expect("seeded");
        assert_eq!(item.command, "printf 1");
        assert_eq!(item.interval_secs, 12);
        assert_eq!(item.priority, 3);

        spec.command = "printf 2".to_string();
        spec.interval_secs = 30;
        spec.priority = 9;
        supervisor.seed_default_watches(&crate::watch::WatchPlan {
            specs: vec![spec],
            ..crate::watch::WatchPlan::default()
        });
        let item = supervisor.watch_item("probe").expect("refreshed");
        assert_eq!(item.command, "printf 2");
        assert_eq!(item.interval_secs, 30);
        assert_eq!(item.priority, 9);
    }

    #[test]
    fn a_config_entry_overrules_a_row_deleted_from_the_board() {
        // Deleting the row is a decision made in the panel; naming the id in
        // the config is a later one, so the config wins.
        let supervisor = Supervisor::new();
        let plan = crate::watch::WatchPlan {
            specs: vec![WatchSpec::for_kind(
                "disk",
                "disk /",
                crate::watch::WatchKind::Disk,
                90.0,
            )],
            ..crate::watch::WatchPlan::default()
        };
        supervisor.seed_default_watches(&plan);
        assert!(supervisor.remove_watch("disk"));
        assert!(supervisor.explore_memory().was_removed("disk"));

        let explicit = crate::watch::WatchPlan {
            explicit: vec!["disk".to_string()],
            ..plan
        };
        assert_eq!(supervisor.seed_default_watches(&explicit), 1);
        assert!(supervisor.watch_item("disk").is_some());
        assert!(!supervisor.explore_memory().was_removed("disk"));
    }

    #[test]
    fn removing_an_approved_monitor_is_a_refusal_the_plugin_hears() {
        let supervisor = Supervisor::new();
        supervisor
            .enable_watch(
                WatchSpec::for_kind(
                    "disk-early-86",
                    "disk early",
                    crate::watch::WatchKind::Disk,
                    86.0,
                ),
                WatchOrigin::Proposed,
            )
            .expect("install");
        assert!(supervisor.remove_watch("disk-early-86"));
        assert!(supervisor.explore_memory().blocks(&WatchSpec::for_kind(
            "disk-early-86",
            "disk early",
            crate::watch::WatchKind::Disk,
            86.0
        )));
        assert!(!supervisor.explore_memory().was_removed("disk-early-86"));
    }

    #[test]
    fn the_explore_memory_survives_a_store_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = crate::store::Location::File(dir.path().join("t.db"))
            .open()
            .expect("store");
        let supervisor = Supervisor::new();
        supervisor.set_watch(board_with_approach(3));
        let policy = crate::explore::ExplorePolicy {
            recurrences: 2,
            interval_secs: 0,
            ..crate::explore::ExplorePolicy::default()
        };
        let card = supervisor.explore(&policy, 1_000).expect("a card");
        supervisor.decide(&card, false).expect("deny");
        supervisor.remove_watch("disk");
        store.save(&supervisor.export()).expect("saved");

        let restored = Supervisor::from_persisted(store.load());
        let memory = restored.explore_memory();
        assert_eq!(memory.last_at, 1_000);
        assert_eq!(memory.proposals.len(), 1);
        assert_eq!(memory.refusals.len(), 1);
        assert!(memory.was_removed("disk"));
        assert!(restored.watch().is_empty(), "the removal survived too");
    }

    // --- in-flight dedupe (one request, one turn) --------------------------

    /// The same request arriving twice on one thread is one delivery.
    ///
    /// A timer that fires the words a person already typed, a panel composer
    /// re-submitting a line: the second arrival used to push a second input and
    /// a second `deliver`, so the same work could run again the moment the
    /// first turn ended.
    #[test]
    fn the_same_request_on_one_thread_is_carried_once() {
        let supervisor = Supervisor::new();
        let thread = "delegate-sess";
        supervisor.receive(&ask("rotate the token", thread));
        let id = supervisor.view().rows()[0].id.clone();
        while supervisor.next_effect().is_some() {}

        // Same words, a different trigger id: a timer slot, a re-submitted line.
        let mut again = ask("rotate the token", thread);
        again.id = "timer-t-17".to_string();
        supervisor.receive(&again);

        let state = supervisor.state.lock();
        let ticket = state.tickets.iter().find(|t| t.id == id).expect("ticket");
        assert_eq!(
            ticket.inputs.len(),
            1,
            "the repeated request must not become a second input: {:?}",
            ticket.inputs
        );
        assert_eq!(
            state.queue.len(),
            0,
            "nothing to hand over: the request is already the open ticket's input"
        );
    }

    /// Equal text on a *different* thread is separate work and stays separate.
    ///
    /// The scope of "the same request" is one conversation: another thread is a
    /// different workspace with its own owner, and merging the two would
    /// silently swallow a task the person asked for elsewhere.
    #[test]
    fn the_same_words_on_another_thread_stay_separate_work() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("run the migration", "sess-a"));
        supervisor.receive(&ask("run the migration", "sess-b"));

        let view = supervisor.view();
        assert_eq!(
            view.rows().len(),
            2,
            "two conversations, two tickets: {:?}",
            view.rows().iter().map(|r| &r.id).collect::<Vec<_>>()
        );
        assert!(view.rows().iter().all(|row| !row.id.is_empty()));
    }

    /// Two hand-offs queued for one ticket collapse into one turn.
    ///
    /// A turn takes every unread input at once, so a second `deliver` beside an
    /// undelivered one would start a turn with nothing left to run and report
    /// "no input" — a result the board shows as real work.
    #[test]
    fn a_ticket_never_queues_two_hand_offs() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix the parser", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        while supervisor.next_effect().is_some() {}

        supervisor.say(&id, "one more thing").expect("said");
        supervisor.say(&id, "and another").expect("said");
        let state = supervisor.state.lock();
        assert_eq!(
            state
                .queue
                .iter()
                .filter(|q| q.effect.kind() == "deliver")
                .count(),
            1,
            "one pending hand-off carries both messages"
        );
        assert_eq!(
            state.tickets[0].inputs.len(),
            3,
            "both messages are kept for the turn"
        );
    }

    /// A plan step that names work already in flight on its thread reuses it.
    ///
    /// The step's prompt is the request; if a ticket on this plan's thread is
    /// already running that very line, starting a second worker on it would run
    /// the work twice in the same directory.
    #[test]
    fn a_plan_step_reuses_a_ticket_already_running_the_same_request() {
        let supervisor = Supervisor::new();
        let thread = ThreadKey("plan-thread".to_string());
        supervisor.receive(&ask("scan the tree", "plan-thread"));
        let delegated = supervisor.view().rows()[0].id.clone();
        while supervisor.next_effect().is_some() {}

        let mut plan_step = step("scan", "scan the tree", &[], 0);
        plan_step.acceptance.clear();
        let ids = supervisor.accept_plan(&thread, "clean up the tree", &[plan_step]);
        assert_eq!(
            ids,
            vec![delegated.clone()],
            "the step resolves to the ticket already doing it"
        );
        assert_eq!(
            supervisor.view().rows().len(),
            1,
            "no second ticket for the same request"
        );
        // The dispatch gate may queue one launch for it (it has no report yet),
        // but never two: one ticket, one worker.
        assert!(
            supervisor
                .state
                .lock()
                .queue
                .iter()
                .filter(|queued| {
                    queued.effect.kind() == "launch"
                        && matches!(&queued.effect, Effect::Launch { ticket_id } if *ticket_id == delegated)
                })
                .count()
                <= 1,
            "one launch per ticket"
        );
    }
    #[test]
    fn plan_steps_with_different_acceptance_contracts_are_not_merged() {
        let supervisor = Supervisor::new();
        let thread = ThreadKey("criteria-thread".into());
        let mut first = step("scan-a", "scan the tree", &[], 0);
        first.acceptance = vec!["include hidden files".into()];
        let mut second = step("scan-b", "scan the tree", &[], 0);
        second.acceptance = vec!["include generated files".into()];
        let ids = supervisor.accept_plan(&thread, "scan", &[first, second]);
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        assert_eq!(supervisor.view().rows().len(), 2);
    }
    #[test]
    fn plan_steps_with_the_same_acceptance_contract_are_reused() {
        let supervisor = Supervisor::new();
        let thread = ThreadKey("same-criteria-thread".into());
        let mut first = step("scan-a", "scan the tree", &[], 0);
        first.acceptance = vec!["include hidden files".into()];
        let mut second = step("scan-b", "scan the tree", &[], 0);
        second.acceptance = vec![" include   hidden files ".into()];
        let ids = supervisor.accept_plan(&thread, "scan", &[first, second]);
        assert_eq!(ids.len(), 1);
        assert_eq!(supervisor.view().rows().len(), 1);
    }
    #[test]
    fn plan_ticket_id_changes_when_acceptance_changes() {
        let thread = ThreadKey("criteria-id-thread".into());
        let mut first = step("same", "scan the tree", &[], 0);
        first.acceptance = vec!["include hidden files".into()];
        let mut second = first.clone();
        second.acceptance = vec!["include generated files".into()];
        assert_ne!(
            plan_ticket_id(&thread, &first),
            plan_ticket_id(&thread, &second)
        );
    }

    /// A plan step for another thread does not borrow this thread's ticket.
    #[test]
    fn a_plan_step_does_not_reuse_work_from_another_thread() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("scan the tree", "other-thread"));
        while supervisor.next_effect().is_some() {}

        let thread = ThreadKey("plan-thread".to_string());
        let ids = supervisor.accept_plan(&thread, "goal", &[step("scan", "scan the tree", &[], 0)]);
        assert_eq!(ids.len(), 1);
        assert_ne!(
            ids[0],
            supervisor.view().rows()[0].id,
            "another conversation's ticket is not this plan's step"
        );
        assert_eq!(supervisor.view().rows().len(), 2);
    }

    /// A session created for a goal already running on the thread attaches.
    #[test]
    fn a_session_for_a_goal_already_running_attaches_to_it() {
        let supervisor = Supervisor::new();
        let thread = ThreadKey("sess".to_string());
        supervisor.receive(&ask("audit the config", "sess"));
        let delegated = supervisor.view().rows()[0].id.clone();
        while supervisor.next_effect().is_some() {}

        let id = supervisor
            .create_session(&thread, "audit the config", 0)
            .expect("created");
        assert_eq!(
            id, delegated,
            "one request in one conversation is one session"
        );
        assert_eq!(supervisor.view().rows().len(), 1);
    }

    // --- retry budget and backoff ------------------------------------------

    /// The reviewed-failure retry spends the *configured* budget.
    ///
    /// The old code read a compiled-in constant, so `max_attempts: 5` in the
    /// file still stopped after two retries and the person was asked earlier
    /// than their configuration said.
    #[test]
    fn the_reviewed_retry_uses_the_configured_attempt_budget() {
        let supervisor = Supervisor::new();
        supervisor.set_retry_policy(RetryPolicy::new(5, 0));
        supervisor.receive(&ask("do work", "r"));
        let id = supervisor.view().rows()[0].id.clone();
        while supervisor.next_effect().is_some() {}

        let mut retries = 0;
        loop {
            supervisor
                .report(
                    &id,
                    Report {
                        state: ReportState::Failed,
                        summary: "still wrong".to_string(),
                        question: None,
                        reviewed: true,
                    },
                )
                .expect("report");
            let queued = std::iter::from_fn(|| supervisor.next_effect())
                .filter(|q| q.effect.kind() == "deliver")
                .count();
            if queued == 0 {
                break;
            }
            retries += 1;
            assert!(retries <= 5, "the configured budget is the ceiling");
        }
        assert_eq!(retries, 5, "five retries, as configured");
        assert_eq!(supervisor.person_action(&id), Some(PersonAction::Failed));
    }

    /// A zero backoff keeps the old behaviour: the retry is ready at once.
    #[test]
    fn a_zero_backoff_leaves_the_retry_immediately_ready() {
        let supervisor = Supervisor::new();
        supervisor.set_retry_policy(RetryPolicy::new(2, 0));
        supervisor.receive(&ask("do work", "b"));
        let id = supervisor.view().rows()[0].id.clone();
        while supervisor.next_effect().is_some() {}

        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "fell short".to_string(),
                    question: None,
                    reviewed: true,
                },
            )
            .expect("report");
        assert!(
            supervisor.assignment_started(&id, false),
            "with no backoff the retry takes its slot on the next dispatch"
        );
    }

    /// A backoff refuses dispatch until its moment, then lets it through.
    #[test]
    fn a_backoff_delays_the_retry_until_it_is_due() {
        let supervisor = Supervisor::new();
        // A long backoff so the test does not race the wall clock.
        supervisor.set_retry_policy(RetryPolicy::new(3, 600));
        supervisor.receive(&ask("do work", "d"));
        let id = supervisor.view().rows()[0].id.clone();
        while supervisor.next_effect().is_some() {}

        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Failed,
                    summary: "fell short".to_string(),
                    question: None,
                    reviewed: true,
                },
            )
            .expect("report");
        assert!(
            !supervisor.assignment_started(&id, false),
            "a turn inside its backoff must not be dispatched"
        );
        // The person's own action outranks the automatic delay.
        supervisor
            .say(&id, "try again now")
            .expect("a person's words are due now");
        assert!(
            supervisor.assignment_started(&id, false),
            "typing clears the automatic backoff"
        );
    }

    /// The doubling is bounded and never overflows, whatever the config says.
    #[test]
    fn the_backoff_doubles_and_saturates_at_the_ceiling() {
        let policy = RetryPolicy::new(2, 5);
        assert_eq!(policy.delay_for(0), std::time::Duration::ZERO);
        assert_eq!(policy.delay_for(1), std::time::Duration::from_secs(5));
        assert_eq!(policy.delay_for(2), std::time::Duration::from_secs(10));
        assert_eq!(policy.delay_for(3), std::time::Duration::from_secs(20));
        assert_eq!(
            policy.delay_for(u8::MAX),
            std::time::Duration::from_secs(MAX_RETRY_BACKOFF_SECS),
            "255 attempts asks for a factor no u64 holds; the ceiling answers"
        );
        assert_eq!(
            RetryPolicy::new(2, 0).delay_for(3),
            std::time::Duration::ZERO,
            "a switched-off backoff never delays"
        );
    }

    #[test]
    fn a_delegated_ask_keeps_the_acceptance_criteria_it_carried() {
        // The judge and the review card check work against the ticket's
        // acceptance. A requester who states criteria in the ask must have them
        // arrive on the ticket, not on the floor.
        let supervisor = Supervisor::new();
        let trigger = Trigger {
            id: "acceptance-1".to_string(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: "report the disk usage".to_string(),
            thread: ThreadKey("accept-th".to_string()),
            acceptance: vec![
                "every mount is listed".to_string(),
                "the output is a table".to_string(),
            ],
            at: 0,
        };
        assert!(supervisor.receive(&trigger).is_some());
        let id = supervisor.view().rows()[0].id.clone();
        assert_eq!(
            supervisor.view().rows()[0].acceptance,
            vec![
                "every mount is listed".to_string(),
                "the output is a table".to_string()
            ],
            "the board shows the contract"
        );
        let (scope, acceptance) = supervisor.ticket_mandate(&id).expect("ticket known");
        assert!(scope.contains("report the disk usage"), "{scope}");
        assert_eq!(
            acceptance,
            vec![
                "every mount is listed".to_string(),
                "the output is a table".to_string()
            ],
            "the judge receives the requester's own criteria"
        );
    }

    #[test]
    fn a_plain_ask_leaves_acceptance_empty() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("just do it", "plain-th"));
        let id = supervisor.view().rows()[0].id.clone();
        assert!(supervisor.view().rows()[0].acceptance.is_empty());
        let (_, acceptance) = supervisor.ticket_mandate(&id).expect("ticket known");
        assert!(acceptance.is_empty(), "an ask with no criteria states none");
    }

    #[test]
    fn a_follow_up_sharpening_the_criteria_reaches_the_judge() {
        // The first ask named no criteria; the person then states them on the
        // same thread. The open ticket adopts them so the judge and the review
        // card see the sharpened contract for the rest of the run.
        let supervisor = Supervisor::new();
        let first = Trigger {
            id: "criteria-1".to_string(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: "report the disk usage".to_string(),
            thread: ThreadKey("criteria-th".to_string()),
            acceptance: Vec::new(),
            at: 0,
        };
        supervisor.receive(&first);
        let id = supervisor.view().rows()[0].id.clone();
        assert!(supervisor.ticket_mandate(&id).unwrap().1.is_empty());

        let follow_up = Trigger {
            id: "criteria-2".to_string(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: "and show the inode count per mount".to_string(),
            thread: ThreadKey("criteria-th".to_string()),
            acceptance: vec!["each mount shows its inode count".to_string()],
            at: 1,
        };
        supervisor.receive(&follow_up);
        assert_eq!(
            supervisor.view().rows().len(),
            1,
            "a follow-up stays on the open ticket"
        );
        assert_eq!(
            supervisor.ticket_mandate(&id).unwrap().1,
            vec!["each mount shows its inode count".to_string()]
        );

        // Criteria already stated are never replaced by a later message; new
        // criteria are appended so the original promise cannot be loosened.
        let third = Trigger {
            id: "criteria-3".to_string(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: "also print a summary line".to_string(),
            thread: ThreadKey("criteria-th".to_string()),
            acceptance: vec!["something else entirely".to_string()],
            at: 2,
        };
        supervisor.receive(&third);
        assert_eq!(
            supervisor.ticket_mandate(&id).unwrap().1,
            vec![
                "each mount shows its inode count".to_string(),
                "something else entirely".to_string()
            ]
        );
    }

    #[test]
    fn approving_a_proactive_action_appends_the_applied_outcome() {
        use crate::proactive::{
            CategoryPolicy, ProactiveAction, ProactiveCategory, ProactiveDepth, ProactiveMode,
            ProactiveOutcome, ProactivePolicy, ProactiveSignal, ProactiveVerdict, SlowJudgePolicy,
        };
        use crate::watch::WatchBreach;

        let mut categories = std::collections::BTreeMap::new();
        categories.insert(
            ProactiveCategory::Watch,
            CategoryPolicy {
                enabled: true,
                max_depth: ProactiveDepth::Ask,
                cooldown_secs: 0,
                hourly_cap: 10,
                daily_cap: 20,
                allow_auto_ticket: false,
            },
        );
        let supervisor = Supervisor::new();
        supervisor.set_proactive_policy(ProactivePolicy {
            mode: ProactiveMode::Active,
            categories,
            quiet_hours: None,
            max_open_cards: 4,
            slow_judge: SlowJudgePolicy::default(),
            digest_window_secs: 0,
            digest_max_items: 8,
        });

        let breach = WatchBreach {
            id: "disk".to_string(),
            name: "disk usage".to_string(),
            value: "95%".to_string(),
            limit: "90%".to_string(),
            above: true,
        };
        let signal = ProactiveSignal::watch_breach(&breach, 1_700_000_000);
        let signal_id = signal.id.clone();
        let original = supervisor
            .observe_proactive_signal(signal)
            .expect("evaluated");
        assert_eq!(original.verdict, ProactiveVerdict::Act);
        assert_eq!(supervisor.proactive_log().len(), 1);

        let action = ProactiveAction::OpenTicket {
            signal_id: signal_id.clone(),
            category: ProactiveCategory::Watch,
            subject: "disk".to_string(),
            task: "clean cache".to_string(),
            acceptance: Vec::new(),
            chain_depth: 0,
            direct_command: false,
        };
        let card = supervisor.request_decision(NewDecision::proactive_action(
            action.clone(),
            "disk is full",
        ));
        supervisor.decide(&card, true).expect("approved");

        let log = supervisor.proactive_log();
        assert_eq!(log.len(), 2, "history stays append-only");
        assert!(
            matches!(&log[0].outcome, ProactiveOutcome::Notice(_)),
            "the initial observation is kept as its own row"
        );
        let latest = log.last().expect("approval row");
        assert_eq!(latest.signal_id, signal_id);
        assert_eq!(latest.category, ProactiveCategory::Watch);
        assert_eq!(latest.decision, original, "the original decision is kept");
        assert_eq!(latest.action, Some(action));
        assert!(
            matches!(&latest.outcome, ProactiveOutcome::Ticket(id) if id.starts_with("tk-")),
            "latest outcome records the opened ticket: {:?}",
            latest.outcome
        );
    }

    #[test]
    fn denying_a_proactive_action_leaves_the_log_unchanged() {
        use crate::proactive::{ProactiveAction, ProactiveCategory};

        let supervisor = Supervisor::new();
        let action = ProactiveAction::OpenTicket {
            signal_id: "ps-denied".to_string(),
            category: ProactiveCategory::Watch,
            subject: "disk".to_string(),
            task: "delete old logs".to_string(),
            acceptance: Vec::new(),
            chain_depth: 0,
            direct_command: false,
        };
        let card =
            supervisor.request_decision(NewDecision::proactive_action(action, "disk is full"));
        supervisor.decide(&card, false).expect("denied");
        assert!(supervisor.proactive_log().is_empty());
    }

    #[test]
    fn ending_a_timer_ticket_prunes_it_into_timer_history() {
        let supervisor = Supervisor::new();
        supervisor.schedule(TimerSpec {
            id: "tm-history".to_string(),
            task: "check deploy".to_string(),
            every_seconds: 60,
            thread: "th-history".to_string(),
            next_due: 60,
            kind: crate::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        });
        assert_eq!(supervisor.fire_due_timers(60), 1);
        while supervisor.next_effect().is_some() {}
        let (ticket_id, started_at) = {
            let mut state = supervisor.state.lock();
            let ticket = state.tickets.first_mut().expect("timer ticket");
            ticket.ended = true;
            let card = crate::card::ResultCard {
                body: "deploy finished\nmore detail".to_string(),
                ..Default::default()
            };
            ticket.card = Some(card);
            (ticket.id.clone(), ticket.started_at)
        };

        assert_eq!(supervisor.prune_history(1_234), 1);
        assert!(supervisor.view().rows().is_empty(), "ticket row is pruned");
        assert!(
            supervisor.sessions_overview().is_empty(),
            "session is pruned"
        );
        let runs = supervisor.timer_runs("tm-history");
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!(run.ticket_id, ticket_id);
        assert_eq!(run.title, "check deploy");
        assert_eq!(run.started_at, started_at);
        assert_eq!(run.ended_at, 1_234);
        assert_eq!(run.outcome, "done");
        assert_eq!(run.detail, "deploy finished");

        let exported = supervisor.export();
        assert_eq!(
            exported
                .timer_runs
                .get("tm-history")
                .cloned()
                .unwrap_or_default(),
            runs
        );
        let restored = Supervisor::from_persisted(exported);
        assert_eq!(restored.timer_runs("tm-history"), runs);
    }

    #[test]
    fn ended_non_timer_tickets_are_capped_by_retention_limit() {
        let supervisor = Supervisor::new();
        for index in 0..(TICKET_HISTORY_KEEP + 5) {
            supervisor.receive(&ask(&format!("task {index}"), &format!("th-load-{index}")));
        }
        {
            let mut state = supervisor.state.lock();
            state.queue.clear();
            for ticket in &mut state.tickets {
                ticket.ended = true;
            }
        }

        assert_eq!(supervisor.prune_history(1_000), 5);
        let state = supervisor.state.lock();
        assert_eq!(state.tickets.len(), TICKET_HISTORY_KEEP);
        let titles: Vec<&str> = state.tickets.iter().map(|t| t.title.as_str()).collect();
        assert!(titles.contains(&"task 5"), "newest kept: {titles:?}");
        assert!(!titles.contains(&"task 0"), "oldest dropped: {titles:?}");
        assert!(!titles.contains(&"task 4"), "oldest dropped: {titles:?}");
        assert!(titles.contains(&"task 104"));
    }

    #[test]
    fn timer_runs_per_timer_are_capped() {
        let supervisor = Supervisor::new();
        supervisor.schedule(TimerSpec {
            id: "tm-cap".to_string(),
            task: "periodic check".to_string(),
            every_seconds: 60,
            thread: "th-cap".to_string(),
            next_due: 60,
            kind: crate::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        });
        for step in 0..(TIMER_RUN_KEEP + 5) {
            let now = 60 * (step as u64 + 1);
            assert_eq!(supervisor.fire_due_timers(now), 1, "step {step}");
            while supervisor.next_effect().is_some() {}
            {
                let mut state = supervisor.state.lock();
                for ticket in &mut state.tickets {
                    ticket.ended = true;
                }
            }
            assert_eq!(supervisor.prune_history(now + 30), 1, "step {step}");
        }

        let runs = supervisor.timer_runs("tm-cap");
        assert_eq!(runs.len(), TIMER_RUN_KEEP);
        assert_eq!(runs.first().map(|run| run.ended_at), Some(60 * 6 + 30));
        assert_eq!(runs.last().map(|run| run.ended_at), Some(60 * 55 + 30));
    }

    #[test]
    fn ended_tickets_with_live_references_are_not_pruned() {
        let supervisor = Supervisor::new();
        for thread in ["t-prereq", "t-running", "t-queued", "t-free", "t-dependent"] {
            supervisor.receive(&ask(&format!("work {thread}"), thread));
        }
        while supervisor.next_effect().is_some() {}
        let ids: Vec<String> = {
            let state = supervisor.state.lock();
            state.tickets.iter().map(|t| t.id.clone()).collect()
        };
        let (prereq_id, running_id, queued_id, free_id, dependent_id) = (
            ids[0].clone(),
            ids[1].clone(),
            ids[2].clone(),
            ids[3].clone(),
            ids[4].clone(),
        );
        {
            let mut state = supervisor.state.lock();
            for ticket in &mut state.tickets {
                if ticket.id != dependent_id {
                    ticket.ended = true;
                }
            }
            let dependent = state
                .tickets
                .iter_mut()
                .find(|ticket| ticket.id == dependent_id)
                .expect("dependent ticket");
            dependent.prereqs = vec![prereq_id.clone()];
            state.running.push(running_id.clone());
            state.queue.enqueue(crate::engine::Effect::Deliver {
                ticket_id: queued_id.clone(),
            });
            for id in [&prereq_id, &running_id, &queued_id, &free_id] {
                let ticket = state
                    .tickets
                    .iter_mut()
                    .find(|ticket| &ticket.id == id)
                    .expect("timer ticket");
                ticket.inputs[0].trigger_id = "timer-tm-protect-1".to_string();
            }
        }

        assert_eq!(supervisor.prune_history(500), 1);
        let runs = supervisor.timer_runs("tm-protect");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].ticket_id, free_id);
        let state = supervisor.state.lock();
        let remaining: std::collections::HashSet<&str> = state
            .tickets
            .iter()
            .map(|ticket| ticket.id.as_str())
            .collect();
        assert!(!remaining.contains(free_id.as_str()));
        assert!(remaining.contains(prereq_id.as_str()));
        assert!(remaining.contains(running_id.as_str()));
        assert!(remaining.contains(queued_id.as_str()));
        assert!(remaining.contains(dependent_id.as_str()));
    }
}
