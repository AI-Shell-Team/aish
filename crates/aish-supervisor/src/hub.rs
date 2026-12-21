//! Sessions as first-class objects: create, query, resume, stop, delete.
//!
//! The board's SESSIONS column and the supervisor's dialogue both speak about
//! "a session" — independent work a supervisor started, each with a stable id
//! a person can come back to. A [ticket](crate::domain::Ticket) already *is*
//! that object: it has a content-addressed id, durable rows, an assignment
//! history and a result. So this module adds no second registry; it names the
//! lifecycle a ticket goes through when a person treats it as a session, and
//! derives every field from the ticket facts exactly once.
//!
//! Two rules are worth stating because each one is a bug this module exists to
//! prevent:
//!
//! 1. **The id is the session id.** No second namespace: a `s1` label on the
//!    board and a `tk-…` in the store resolve to the same object, so a resume
//!    cannot attach to "the wrong session".
//! 2. **Restoring hands over a card, never a transcript.** A resumed session
//!    starts from the previous result card (≤400 tokens). Execution detail
//!    never re-enters a worker's prompt, which is the same rule the board's
//!    context maintenance already follows (one ticket, one turn).
//!
//! Stopping and deleting answer different questions, and the difference is the
//! whole reason both exist:
//!
//! - **Stop** ([`crate::Supervisor::stop_session`]) cancels the running turn and
//!   keeps the session on the board as `idle`, resumable from its result card.
//!   Nothing is lost, so a person who stopped a mistaken turn can get back to
//!   it.
//! - **Delete** ([`crate::Supervisor::delete_session`]) removes the session for
//!   good: the ticket, its queued effects, its live row and its durable row all
//!   go, and **no tombstone is left behind**. A worker still running is
//!   cancelled first (the same signal a stop uses, plus `session::retire`
//!   rather than a fence, so a turn still unwinding from the cancelled call
//!   cannot recreate the row). A delete is therefore never undone: a later
//!   resume of that id is `UnknownTicket`, not a revival.
//!
//! The consequence of a hard delete is deliberate and has to be stated: because
//! ids are content-addressed ([`session_base_id`]), the next request that says
//! the same thing in the same conversation mints the **same** id again, and it
//! is a brand-new session with no memory of the deleted one. That is the
//! accepted trade for an explicit clean-up — the person asked for the row to be
//! gone — and it is why a model may only *delete by an id it was shown*, never
//! invent one, and why "stop" stays the non-destructive way out.

use crate::card::{card_token_budget, limit_tokens, ResultCard};
use crate::domain::{ReportState, ThreadKey, Ticket, TicketInput};
use crate::engine::Effect;
use crate::same_request;
use crate::stage::{ticket_stage_in, PersonAction, Stage};
use crate::Refusal;

/// Where a session is, from the point of view of the person who owns it.
///
/// Deliberately per *session*, not per hub: each row on the board has its own
/// state, and a hub-wide "mode" would have to be invented on top of these.
/// The display names are the wire names (`as_str`); the shell converts them
/// back with [`SessionLifecycle::parse`], so a mismatch is a refusal rather
/// than a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionLifecycle {
    /// A worker is running a turn.
    Running,
    /// Parked on a person *inside* a turn: a question, or finished work nobody
    /// has accepted yet. [`wait_of`] says which.
    ///
    /// A failure to unblock is `Failed`, not `Waiting`: the turn is over for a
    /// reason the worker could not fix, which the board must not read as
    /// "answer me and we continue".
    Waiting,
    /// Between turns; can be resumed.
    #[default]
    Idle,
    /// A worker answered and is still listening for another message.
    ///
    /// Neither `Waiting` nor `Idle`: nothing is waiting for a person to act,
    /// and no trigger is coming — the next thing that happens is the person
    /// typing. A separate lifecycle so the board can say so instead of asking
    /// someone to review work that is not finished.
    Conversing,
    /// Finished and accepted (or ended by a stop); resumable.
    Done,
    /// Could not finish and is not coming back without a person; resumable
    /// only because the person is the one who decides.
    Failed,
}

impl std::str::FromStr for SessionLifecycle {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "running" => Ok(SessionLifecycle::Running),
            "waiting" => Ok(SessionLifecycle::Waiting),
            "idle" => Ok(SessionLifecycle::Idle),
            "conversing" => Ok(SessionLifecycle::Conversing),
            "done" => Ok(SessionLifecycle::Done),
            "failed" => Ok(SessionLifecycle::Failed),
            other => Err(format!("unknown session lifecycle: {other}")),
        }
    }
}

impl SessionLifecycle {
    /// The wire name, shared by the IPC payload and the panel.
    ///
    /// `serde(rename_all = "lowercase")` on the enum is what makes the JSON
    /// form the same string: a payload that said `"Idle"` while the panel's
    /// parser expected `"idle"` would be a second vocabulary for one value.
    pub fn as_str(self) -> &'static str {
        match self {
            SessionLifecycle::Running => "running",
            SessionLifecycle::Waiting => "waiting",
            SessionLifecycle::Idle => "idle",
            SessionLifecycle::Conversing => "conversing",
            SessionLifecycle::Done => "done",
            SessionLifecycle::Failed => "failed",
        }
    }

    /// The lifecycle a wire name stands for.
    ///
    /// Named `parse` rather than `from_str` so it does not shadow the trait;
    /// [`std::str::FromStr`] is implemented beside it for callers that want
    /// `"...".parse()`.
    pub fn parse(text: &str) -> Option<Self> {
        text.trim().to_ascii_lowercase().parse().ok()
    }

    /// Whether a resume request may act on a session in this state.
    ///
    /// `Running` is refused because the work is already happening; `Waiting`
    /// is refused because the session is blocked on an answer, and silently
    /// restarting it would throw that question away. `Conversing` is refused for
    /// the same reason as `Running`: a worker is listening, and a resume would
    /// start a second one beside it.
    pub fn can_resume(self) -> bool {
        matches!(
            self,
            SessionLifecycle::Idle | SessionLifecycle::Done | SessionLifecycle::Failed
        )
    }
}

/// One session as the board and the dialogue see it.
///
/// Every field is copied out of the ticket (plus its live session row) so a
/// reader cannot accidentally mutate or hold the supervisor's lock. The card is
/// already bounded by [`crate::card`], which is the whole point of carrying it
/// instead of the report's raw summary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HubSession {
    /// Stable id: the ticket id, shared with the store and the board.
    pub id: String,
    /// One line naming the work.
    pub title: String,
    /// Derived lifecycle.
    pub lifecycle: SessionLifecycle,
    /// What a `Waiting` session is parked on; `None` for every other lifecycle.
    ///
    /// The board's row label and the revive refusal both need this: "waiting"
    /// alone cannot tell a question from finished work awaiting acceptance, and
    /// they are acted on with different keys.
    #[serde(default)]
    pub wait: Option<SessionWait>,
    /// The goal the worker was given, bounded.
    pub goal: String,
    /// Who ran it last: `aish`, `aish-exec`, an external agent's name, or
    /// empty when nothing has run yet.
    pub worker: String,
    /// The bounded result card of the last finished turn, if there is one.
    pub card: Option<ResultCard>,
    /// How many context relays this session has spent.
    pub relays: u8,
    /// How full the worker's context window is, in percent.
    pub ctx_percent: u8,
    /// Unix seconds of the last sign of life.
    pub updated_at: u64,
}

impl HubSession {
    /// The one-line summary a board row shows: the card's own words, cut to
    /// half the card budget so a list row never repeats a whole card.
    pub fn summary_line(&self) -> String {
        let Some(card) = &self.card else {
            return String::new();
        };
        limit_tokens(&card.one_line(), card_token_budget() / 2)
    }
}

/// What a `Waiting` session is parked on.
///
/// `Waiting` answers "is a person needed", which is right for the roster and
/// wrong for the row's label: a session parked on a *review* is finished work
/// nobody has accepted yet, while one parked on an `Answer` is blocked inside a
/// turn. They are also acted on differently — a review is accepted (`a`), an
/// answer is typed — so the vocabulary exists once, here, instead of each front
/// end re-deriving it from the ticket stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionWait {
    /// A worker asked a question and ended its turn on it.
    Answer,
    /// A worker reported finished work that nobody has accepted.
    Review,
}

impl SessionWait {
    /// The wire name, shared by the IPC payload and the panel.
    pub fn as_str(self) -> &'static str {
        match self {
            SessionWait::Answer => "answer",
            SessionWait::Review => "review",
        }
    }

    /// The wait a wire name stands for.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "answer" => Some(SessionWait::Answer),
            "review" => Some(SessionWait::Review),
            _ => None,
        }
    }
}

impl std::str::FromStr for SessionWait {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        SessionWait::parse(text).ok_or_else(|| format!("unknown session wait: {text}"))
    }
}

/// The lifecycle of `ticket`, given its neighbours (for dependency stages).
///
/// An ended ticket is normally `Done` — accepted work, or a stop the person
/// asked for. It is `Failed` when the reason it ended is a failure: the
/// watchdog retires a ticket it gave up on by setting `ended`, and its last
/// report says why. Reading that as `done` told the board a stalled session had
/// finished, which is the one claim a failed session must never make
/// (the board's stage rules).
pub fn lifecycle_of(ticket: &Ticket, tickets: &[Ticket]) -> SessionLifecycle {
    match ticket_stage_in(ticket, tickets) {
        Stage::Ended => match ticket.latest_report().map(|report| report.state) {
            Some(ReportState::Failed | ReportState::Blocked) => SessionLifecycle::Failed,
            _ => SessionLifecycle::Done,
        },
        Stage::Person(PersonAction::Answer | PersonAction::Review) => SessionLifecycle::Waiting,
        Stage::Person(PersonAction::Blocked | PersonAction::Failed) => SessionLifecycle::Failed,
        Stage::Working { queued: false } => SessionLifecycle::Running,
        Stage::Conversing => SessionLifecycle::Conversing,
        Stage::Working { queued: true } | Stage::Idle | Stage::Interrupted => {
            SessionLifecycle::Idle
        }
    }
}

/// What a session parked by this lifecycle is waiting on.
///
/// `None` for every lifecycle that is not `Waiting`: the field exists to say
/// *what* a person has to do, and a settled or running session asks nothing.
/// The source is the same ticket stage [`lifecycle_of`] reads, so the two can
/// never disagree about whether there is a person in the loop.
pub fn wait_of(ticket: &Ticket, tickets: &[Ticket]) -> Option<SessionWait> {
    match ticket_stage_in(ticket, tickets) {
        Stage::Person(PersonAction::Answer) => Some(SessionWait::Answer),
        Stage::Person(PersonAction::Review) => Some(SessionWait::Review),
        _ => None,
    }
}

/// One session operation a supervisor may ask for in a dialogue turn.
///
/// A closed set: a model that wants to do something else gets a parse error,
/// not a guess. The shell executes the parsed actions through the same client
/// a person's key press uses, so both paths land in one supervisor command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionAction {
    /// Start an independent session for `goal`.
    Create {
        /// The work, as one instruction for the worker.
        goal: String,
    },
    /// Bring an ended or idle session back with its result card as context.
    Resume {
        /// Session id.
        id: String,
    },
    /// Cancel the running worker but keep the session resumable.
    Stop {
        /// Session id.
        id: String,
    },
    /// Remove the session for good: no tombstone, not resumable afterwards.
    ///
    /// Distinct from [`Self::Stop`] because the two are not degrees of the same
    /// thing: a stop is undone by a resume from the result card, while a delete
    /// takes the ticket, its durable row and its whole assignment history away
    /// and leaves nothing to resume. The supervisor cancels a running turn
    /// first (see [`crate::Supervisor::delete_session`]), so the row cannot be
    /// written after it is gone.
    Delete {
        /// Session id.
        id: String,
    },
    /// Read one session's record.
    Query {
        /// Session id.
        id: String,
    },
}

impl SessionAction {
    /// The action name, as the model writes it.
    pub fn verb(&self) -> &'static str {
        match self {
            SessionAction::Create { .. } => "create",
            SessionAction::Resume { .. } => "resume",
            SessionAction::Stop { .. } => "stop",
            SessionAction::Delete { .. } => "delete",
            SessionAction::Query { .. } => "query",
        }
    }
}

/// Longest goal text a planner action may carry, in characters.
///
/// Characters rather than bytes: a Chinese instruction says the same thing in
/// three bytes per character, so a byte budget would refuse it at a third of
/// the length an English one gets. Prompt *assembly* budgets stay in bytes
/// (they bound a request to a model); this one bounds what a person wrote.
pub const MAX_ACTION_GOAL: usize = 4_000;
/// Most actions one planner reply may carry.
pub const MAX_ACTIONS: usize = 8;
/// Longest accepted session id.
pub const MAX_ACTION_ID: usize = 128;

/// Why a reply's session batch was not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRefusal {
    /// The model asked for more operations than one turn may carry.
    ///
    /// The batch is refused **whole** rather than truncated: a cleanup that
    /// deletes eight of twelve sessions and leaves four is a board state
    /// nobody asked for, and the person has no way to tell which four
    /// survived. The refusal is reported, so the turn is not silent either.
    TooMany {
        /// How many operations the model wrote.
        requested: usize,
        /// The per-reply cap.
        limit: usize,
    },
    /// One operation in the batch could not be read.
    ///
    /// Refused whole for the same reason as [`Self::TooMany`]: a partial
    /// batch is a board state the person cannot reconstruct from the line they
    /// are shown. The reason names the actual defect, so the next turn can fix
    /// it instead of guessing.
    Malformed(String),
}

impl SessionRefusal {
    /// The defect in one English sentence, for a log or an IPC error.
    ///
    /// The wording for CHAT lives in the shell (`board_brain`), because this
    /// crate's errors are English by contract and the panel's timeline is not.
    /// What both share is the *fact*: nothing in this batch ran.
    pub fn detail(&self) -> String {
        match self {
            SessionRefusal::TooMany { requested, limit } => {
                format!("{requested} session operations exceed the per-turn limit of {limit}")
            }
            SessionRefusal::Malformed(reason) => format!("unreadable session operation: {reason}"),
        }
    }
}

/// The session operations one planner reply carries.
///
/// A batch rather than a bare list because "refused" is a third outcome
/// beside "ran" and "failed": the reply's message, plan, watch and schedule
/// still apply, and the shell reports the refusal in the same CHAT timeline
/// the individual outcomes use. Nothing here is ever dropped silently.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionBatch {
    /// Actions to run, in the order the model wrote them.
    pub actions: Vec<SessionAction>,
    /// Set when the batch was not accepted at all.
    pub refusal: Option<SessionRefusal>,
}

impl SessionBatch {
    /// Whether there is anything to run or to report.
    ///
    /// A refused batch is *not* empty: its refusal has to reach CHAT even
    /// though no action runs.
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty() && self.refusal.is_none()
    }
}

/// Parse the `sessions` array of a planner reply.
///
/// Validation is by shape and budget only: whether the named session exists or
/// may be resumed is decided by the supervisor command the action turns into,
/// because that is the only place with the live state. What is checked here is
/// everything a model can get wrong without the state — an unknown verb, a
/// missing id, an oversized goal, a malformed id.
///
/// An over-budget batch is *not* an error: it comes back refused and empty, so
/// the turn's words and plan are not thrown away with it (a planner that
/// listed twelve sessions used to make the whole reply unreadable, which read
/// to the person as the supervisor having answered nothing at all).
pub fn parse_session_actions(values: &[serde_json::Value]) -> SessionBatch {
    if values.len() > MAX_ACTIONS {
        return SessionBatch {
            actions: Vec::new(),
            refusal: Some(SessionRefusal::TooMany {
                requested: values.len(),
                limit: MAX_ACTIONS,
            }),
        };
    }
    let mut actions = Vec::with_capacity(values.len());
    for value in values {
        match parse_one(value) {
            Ok(action) => actions.push(action),
            // One unreadable operation refuses the batch it came in. Running
            // the readable half would delete some sessions and keep others for
            // reasons the person cannot see, so the whole list is reported back
            // unexecuted instead — the turn's message and plan are unaffected.
            Err(reason) => {
                return SessionBatch {
                    actions: Vec::new(),
                    refusal: Some(SessionRefusal::Malformed(reason)),
                };
            }
        }
    }
    SessionBatch {
        actions,
        refusal: None,
    }
}

/// One action object, or the reason it cannot be read.
fn parse_one(value: &serde_json::Value) -> Result<SessionAction, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "session action must be an object".to_string())?;
    let verb = object
        .get("action")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "session action missing action".to_string())?
        .trim()
        .to_ascii_lowercase();
    let id = object
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let goal = object
        .get("goal")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    match verb.as_str() {
        "create" => {
            if goal.is_empty() {
                return Err("create needs a goal".to_string());
            }
            if goal.chars().count() > MAX_ACTION_GOAL {
                return Err(format!(
                    "create goal is too long (max {MAX_ACTION_GOAL} characters)"
                ));
            }
            Ok(SessionAction::Create { goal })
        }
        "resume" | "stop" | "delete" | "query" => {
            check_id(&id)?;
            Ok(match verb.as_str() {
                "resume" => SessionAction::Resume { id },
                "stop" => SessionAction::Stop { id },
                // An explicit word for an irreversible act: `delete` is never
                // inferred from a stop, so a model that means "cancel this turn"
                // cannot remove the row by accident.
                "delete" => SessionAction::Delete { id },
                _ => SessionAction::Query { id },
            })
        }
        other => Err(format!("unknown session action: {other}")),
    }
}

/// Reject an id that cannot name a ticket.
///
/// Ticket ids are generated (`tk-…`), never typed by a model from free text, so
/// anything outside the id alphabet is a hallucination rather than a session.
fn check_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("session action needs an id".to_string());
    }
    if id.chars().count() > MAX_ACTION_ID {
        return Err("session id is too long".to_string());
    }
    if !id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(format!("not a session id: {id}"));
    }
    Ok(())
}

/// Prefix of every session id.
///
/// Shared by the id minter and the callers that must tell a session from an
/// ordinary ticket: a session is independent work, so a plan may not name one
/// as a prerequisite (the planner prompt lists sessions in their own section).
pub const SESSION_ID_PREFIX: &str = "tk-s-";

/// The base id of a session created from `goal` on `thread`.
///
/// Content-addressed so the same request in the same conversation always maps
/// to the same id — a replanned step attaches to the session that already
/// exists instead of starting a duplicate. Collisions with an existing ticket
/// are resolved by the caller with a numeric suffix, exactly like
/// [`crate::Supervisor::receive`] does.
pub fn session_base_id(thread: &ThreadKey, goal: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(thread.0.as_bytes());
    hasher.update(b"\x00");
    hasher.update(goal.trim().as_bytes());
    let digest = hasher.finalize();
    format!("{SESSION_ID_PREFIX}{}", &digest.to_hex()[..12])
}

/// The prompt a resumed session starts from.
///
/// A resume is not a replay: the new turn is told what the old one concluded
/// (its card) and that it must build on it rather than redo it. When there is
/// no card at all — a session stopped before its first report — the text says
/// so, because an empty "previous result" section would read as "nothing was
/// done" and invite a full restart.
pub fn resume_input(card: Option<&ResultCard>) -> String {
    let body = match card {
        Some(card) if !card.is_empty() => format!(
            "--- previous result ---\n{}\n--- end ---",
            card.handoff_text()
        ),
        _ => "(the previous turn produced no result card)".to_string(),
    };
    limit_tokens(
        &format!(
            "Resume this task in the same directory. Build on the previous result below; \
             do not redo work it reports as finished. Verify only what you must build on. \
             Open questions it lists are yours to resolve first.\n\n{body}"
        ),
        card_token_budget(),
    )
}

/// Everything the hub needs from the supervisor's internals.
///
/// Kept as a small impl block on [`crate::Supervisor`] so the lifecycle
/// commands are one module rather than scattered across `lib.rs`: a reader who
/// asks "what can happen to a session" gets one file, and `lib.rs` keeps its
/// ticket/effect machinery.
impl crate::Supervisor {
    /// Every session the supervisor knows, newest last.
    pub fn sessions_overview(&self) -> Vec<crate::hub::HubSession> {
        self.prune_history(crate::now_secs());
        // Locks are taken one at a time, in the same order everywhere: the
        // live table first, then the state. Nesting them here would be the
        // only place that holds two, and one reversed call site is all a
        // deadlock needs.
        let table = self.sessions();
        let live: std::collections::HashMap<String, crate::session::SessionRow> =
            crate::session::snapshot(&table)
                .into_iter()
                .map(|row| (row.ticket.clone(), row))
                .collect();
        let state = self.state.lock();
        state
            .tickets
            .iter()
            .map(|ticket| {
                let row = live.get(&ticket.id);
                crate::hub::HubSession {
                    id: ticket.id.clone(),
                    title: ticket.title.clone(),
                    lifecycle: crate::hub::lifecycle_of(ticket, &state.tickets),
                    wait: crate::hub::wait_of(ticket, &state.tickets),
                    goal: ticket
                        .inputs
                        .first()
                        .map(|input| crate::card::limit_tokens(&input.text, 200))
                        .unwrap_or_default(),
                    worker: ticket
                        .assignments
                        .last()
                        .map(|assignment| assignment.worker.clone())
                        .unwrap_or_default(),
                    card: ticket.card.clone(),
                    relays: row.map(|row| row.relays).unwrap_or(0),
                    ctx_percent: row.map(|row| row.ctx_percent).unwrap_or(0),
                    updated_at: ticket.last_progress_at,
                }
            })
            .collect()
    }

    /// One session by id.
    pub fn session(&self, id: &str) -> Option<crate::hub::HubSession> {
        self.sessions_overview()
            .into_iter()
            .find(|session| session.id == id)
    }

    /// Start an independent session for `goal` in `thread`.
    ///
    /// Returns the new session's id. The id is content-addressed from the
    /// thread and the goal, so replanning the same request attaches to the
    /// session that already exists instead of starting a duplicate.
    pub fn create_session(
        &self,
        thread: &ThreadKey,
        goal: &str,
        priority: u8,
    ) -> Result<String, Refusal> {
        let goal = goal.trim();
        if goal.is_empty() {
            return Err(Refusal::NotApplicable("a session needs a goal"));
        }
        let base = crate::hub::session_base_id(thread, goal);
        let mut state = self.state.lock();
        // Re-planning the same request attaches to the session that already
        // carries it: one goal in one conversation is one session, whether it
        // is still running, finished or stopped.
        if state.tickets.iter().any(|ticket| ticket.id == base) {
            return Ok(base);
        }
        // The same request may also be in flight under another id — a
        // `/delegate` that started it, a timer that fired the person's own
        // words. That ticket is already doing this work in this conversation,
        // so the session attaches to it instead of starting a second worker on
        // the same instruction. The thread comparison is the scope test: equal
        // text on a different thread is a different workspace and a separate
        // task.
        if let Some(existing) = state.tickets.iter().find(|ticket| {
            !ticket.ended
                && &ticket.thread == thread
                && ticket
                    .inputs
                    .first()
                    .is_some_and(|input| same_request(&input.text, goal))
        }) {
            return Ok(existing.id.clone());
        }
        let id = base;
        state.tickets.push(Ticket {
            id: id.clone(),
            title: crate::title_from_text(goal),
            mandate: crate::explicit_mandate(goal),
            thread: thread.clone(),
            ended: false,
            prereqs: Vec::new(),
            priority,
            acceptance: Vec::new(),
            last_progress_at: 0,
            started_at: crate::watchdog::now_secs(),
            attempts: 0,
            retry_at: 0,
            attention: None,
            assignments: Vec::new(),
            inputs: vec![TicketInput {
                trigger_id: id.clone(),
                text: goal.to_string(),
                read: false,
            }],
            card: None,
            conversing: false,
            origin: None,
            direct_command_approved: false,
        });
        crate::launch_once(&mut state, &id);
        // An id is content-addressed, so the same goal in the same thread is the
        // same id — including the id of a session a person deleted earlier. The
        // delete retired that id so no late turn could write its row back; a
        // newly minted ticket legitimately owns it again, which is what `revive`
        // says (and it moves the generation past every turn that existed
        // before, so the deleted session's writers stay fenced out).
        crate::session::revive(&self.session_generations, &id);
        Ok(id)
    }

    /// Resume a session: hand its result card to a fresh turn.
    ///
    /// The card, not the transcript (§1.2 of the board spec). A session that
    /// never reported still resumes — with an explicit "no card" note, so the
    /// worker does not read silence as "nothing was done".
    pub fn resume_session(&self, id: &str) -> Result<String, Refusal> {
        let mut state = self.state.lock();
        let index = state
            .tickets
            .iter()
            .position(|ticket| ticket.id == id)
            .ok_or_else(|| Refusal::UnknownTicket(id.to_string()))?;
        let lifecycle = crate::hub::lifecycle_of(&state.tickets[index], &state.tickets);
        if !lifecycle.can_resume() {
            return Err(match lifecycle {
                crate::hub::SessionLifecycle::Running => {
                    Refusal::NotApplicable("it is running; stop it before resuming")
                }
                crate::hub::SessionLifecycle::Waiting => {
                    match crate::hub::wait_of(&state.tickets[index], &state.tickets) {
                        // A question is what the turn ended on; a review is work
                        // that already finished. Both refuse a resume, but for
                        // different reasons and with different remedies, so the
                        // sentence names which one it is.
                        Some(crate::hub::SessionWait::Review) => Refusal::NotApplicable(
                            "it is finished and waiting for acceptance, not for a resume",
                        ),
                        _ => {
                            Refusal::NotApplicable("it is waiting for an answer, not for a resume")
                        }
                    }
                }
                _ => Refusal::NotApplicable("this session cannot be resumed"),
            });
        }
        if state.running.contains(&state.tickets[index].id) {
            return Err(Refusal::NotApplicable("a worker still holds this session"));
        }
        {
            let ticket = &mut state.tickets[index];
            let card = ticket.card.clone();
            let seq = ticket.inputs.len() + 1;
            ticket.inputs.push(TicketInput {
                trigger_id: format!("resume-{id}-{seq}"),
                text: crate::hub::resume_input(card.as_ref()),
                read: false,
            });
            // A resume is a person's act, so it clears the stale `ended` flag
            // an accepted session carries: the work is open again on the same
            // id, which is what "resume" means to somebody looking at the
            // board.
            ticket.ended = false;
            ticket.attention = None;
            ticket.assignments.push(crate::domain::Assignment {
                id: format!("{id}-{}", ticket.assignments.len() + 1),
                state: crate::domain::AssignmentState::Pending,
                report: None,
                worker: String::new(),
            });
        }
        state.queue.enqueue(Effect::Deliver {
            ticket_id: id.to_string(),
        });
        // The ticket may have been retired by a stop, an accept or a delete —
        // the row that belonged to the turn before this one must not be the one
        // the resumed turn writes, and the resumed turn must be allowed to
        // publish at all. Reviving under the state lock keeps a dispatch from
        // starting the new turn between the two writes.
        crate::session::revive(&self.session_generations, id);
        Ok(id.to_string())
    }

    /// Stop a session's worker but leave the session resumable.
    ///
    /// Different from [`crate::Supervisor::stop`], which *ends* the ticket: a
    /// stop here signals the running turn and drops whatever follow-up was
    /// queued, and the session stays on the board as `Idle`.
    pub fn stop_session(&self, id: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        let index = state
            .tickets
            .iter()
            .position(|ticket| ticket.id == id)
            .ok_or_else(|| Refusal::UnknownTicket(id.to_string()))?;
        let lifecycle = crate::hub::lifecycle_of(&state.tickets[index], &state.tickets);
        // `done` is the ordinary ended state, but a session the watchdog ended
        // reads `failed` and is still over: the guard is the ticket's own flag,
        // so "stop" never resolves into a stop of work that no longer exists.
        if state.tickets[index].ended || lifecycle == crate::hub::SessionLifecycle::Done {
            return Err(Refusal::AlreadyEnded(id.to_string()));
        }
        // The worker keeps its assignment row (the Cancel effect is about to
        // reach it); what a stop changes is that nothing new is handed to it.
        state.running.retain(|running| running != id);
        state.queue.retain(|queued| match &queued.effect {
            Effect::Launch { ticket_id } | Effect::Deliver { ticket_id } => ticket_id != id,
            Effect::Cancel { .. } => true,
        });
        if let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == id) {
            // A turn that was in flight is interrupted, not ended: the session
            // must read as "no worker" so a resume is allowed, while ending it
            // would claim the work finished.
            if let Some(assignment) = ticket.assignments.last_mut() {
                if assignment.state == crate::domain::AssignmentState::Running {
                    assignment.state = crate::domain::AssignmentState::Interrupted;
                }
            }
            ticket.attention = None;
            // A stop ends the conversation as well as the turn: the worker is
            // being killed, so a ticket left marked `conversing` would keep
            // reading as "listening" for a process that is gone.
            ticket.conversing = false;
            ticket.attempts = 0;
            // A person's stop is a reset: the backoff decided for the turn
            // that just ended must not delay the resume they ask for next.
            ticket.retry_at = 0;
            // Any input nobody read yet is dropped: it was meant for the turn
            // that just stopped, and handing it to the *next* resume would run
            // a stale instruction the person never confirmed.
            ticket.inputs.retain(|input| input.read);
        }
        state.queue.enqueue(Effect::Cancel {
            ticket_id: id.to_string(),
        });
        // Signal the turn *now* rather than waiting for the next pass to reach
        // the queued cancel. A worker blocked in an approval holds no lock the
        // pass could take, and a pass that is itself inside another ticket's
        // synchronous turn would never reach the effect — which is how "stop"
        // came to mean "stop at some point in the future, if at all". The
        // queued effect stays as the fallback for a turn that has not
        // registered a token yet (it is dispatched between this write and the
        // worker's first poll).
        //
        // Cloned out and fired after the lock is released: `cancel` runs the
        // turn's listeners (a session token, a child's channel, a process
        // handle), and any of them that reached back into the supervisor would
        // deadlock under this lock.
        let token = state.cancels.get(id).cloned();
        drop(state);
        // Wake every approval waiter: a worker parked on a decision has to
        // re-check the token above and return `Denied` instead of sitting out
        // the stall timeout.
        self.decide_cv.notify_all();
        if let Some(token) = token {
            token.cancel();
        }
        // A stop keeps the session (it is resumable), so its row stays — but the
        // turn that was running must not write into it any more, and the row must
        // stop claiming a spinner or a parked approval. One call does both, in one
        // critical section: fencing alone would leave a row claiming work, parking
        // alone would let the still-cancelling turn write it again.
        crate::session::fence(&self.sessions(), &self.session_generations, id);
        // A stopped turn is not evidence about the next one.
        self.forget_loop(id);
        Ok(())
    }

    /// Remove a session for good: the one operation with no way back.
    ///
    /// Different from [`Self::stop_session`], and the difference is the whole
    /// reason both exist: a stop cancels the turn and keeps the session on the
    /// board, resumable from its result card, while a delete takes the ticket,
    /// its queued effects, its live row and its durable row away and leaves
    /// **no tombstone**. Afterwards the id is simply unknown — a resume or a
    /// second delete is [`Refusal::UnknownTicket`], never a revival.
    ///
    /// A running turn is cancelled **first**, through the same channels a stop
    /// uses (the turn's own token, the queued `Cancel` effect that reaches the
    /// runtime's process handle, the decision condvar), so nothing can write
    /// back into a session that no longer exists. The row is *retired* rather
    /// than merely removed for the same reason: a worker still unwinding from
    /// the cancelled turn holds a token from before this call, and retirement
    /// is what turns its late write into a no-op instead of a resurrection.
    ///
    /// Two consequences are deliberate:
    ///
    /// * A pending approval card raised by this session is dropped with it. It
    ///   asks a person to authorize work in a session that is gone, and
    ///   answering it would only write a verdict nobody can act on. Answered
    ///   records stay: they are the audit of gates that really happened.
    /// * The edge is dropped from every session that waited on this one, and
    ///   the released sessions are launched if they are otherwise ready. The
    ///   alternative — leaving the edge — is worse than it looks: a
    ///   prerequisite id that resolves to no ticket is `Pending` forever
    ///   (`stage`), so its dependents would sit on the board claiming
    ///   `Queued` with no effect that could ever run them, which is the
    ///   "queued forever" the dispatch gate exists to prevent. A released
    ///   session runs without the deleted session's result card; that is
    ///   honest, because the card it would have waited for no longer exists.
    pub fn delete_session(&self, id: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        if !state.tickets.iter().any(|ticket| ticket.id == id) {
            return Err(Refusal::UnknownTicket(id.to_string()));
        }
        // Cancel before forgetting, in the same order a stop uses: the worker
        // keeps running until its token says otherwise, and this id is about
        // to stop existing underneath it.
        //
        // Whether a turn can still be in flight is read *before* the ticket
        // goes: an idle session needs no cancel, and queueing one anyway would
        // leave a `Cancel` the board counts as pending work for a session that
        // does not exist.
        let in_flight =
            state.running.iter().any(|running| running == id) || state.cancels.contains_key(id);
        state.running.retain(|running| running != id);
        // Every effect aimed at the session goes, a cancel included: one is
        // re-queued below, and only when there is something left to stop. A
        // stale cancel kept from an earlier stop would otherwise be counted as
        // pending work for an id that no longer exists.
        state.queue.retain(|queued| match &queued.effect {
            Effect::Launch { ticket_id }
            | Effect::Deliver { ticket_id }
            | Effect::Cancel { ticket_id } => ticket_id != id,
        });
        // The turn's stop switch leaves the map with its ticket; it is fired
        // after the lock is released, because `cancel` runs the turn's
        // listeners (the worker's channel, its child process handle) and any of
        // them that reached back into the supervisor would deadlock.
        let token = state.cancels.remove(id);
        // A cancel effect is needed only for the window where a slot is taken
        // but the turn has not registered its switch yet (a dispatch runs
        // between the two). Once a token exists, firing it reaches every stop
        // channel the worker has — including the process handle — so queueing
        // an effect as well would leave the board animating for an id that is
        // already gone.
        if in_flight && token.is_none() {
            state.queue.enqueue(Effect::Cancel {
                ticket_id: id.to_string(),
            });
        }
        state
            .decisions
            .retain(|decision| decision.ticket != id || !decision.state.is_pending());
        // The edge is dropped before the ticket is: a prerequisite that no
        // longer resolves would hold its dependents `Pending` for the life of
        // the store.
        for ticket in &mut state.tickets {
            ticket.prereqs.retain(|prereq| prereq != id);
        }
        state.tickets.retain(|ticket| ticket.id != id);
        // Whatever waited only on this session is now runnable (or at least no
        // longer pinned by an id that cannot answer). Queued under the state
        // lock so a pass cannot start a turn between the removal and this call.
        Self::launch_ready_dependents(&mut state);
        // Retired, not fenced: the generation moves past every token handed out
        // so far *and* the ticket may no longer own a row, so a worker still
        // unwinding from the cancelled turn cannot recreate it. Done before the
        // state lock is released — `state → generation → table` is the order
        // `relay` already takes — because a create that re-mints this
        // content-addressed id is the later decision: it must not revive the id
        // and then have this retire fence it out again.
        crate::session::retire(&self.sessions(), &self.session_generations, id);
        drop(state);
        self.decide_cv.notify_all();
        if let Some(token) = token {
            token.cancel();
        }
        self.dependency_cards.lock().remove(id);
        self.output_marks.lock().remove(id);
        self.block_marks.lock().remove(id);
        self.forget_loop(id);
        // A ticket's standing answers die with it: a recreated id must not
        // inherit authority it was never given.
        self.state.lock().grants.retain(|grant| grant.ticket != id);
        Ok(())
    }

    /// Record the result card a worker handed back for `ticket`.
    ///
    /// The card is the durable record (`Ticket::card`); the report summary
    /// stays for the current session's CHAT line. Merging them at the source is
    /// what keeps "what did this session do" answerable without replaying
    /// prose.
    pub fn record_card(&self, ticket_id: &str, card: crate::card::ResultCard) {
        let mut state = self.state.lock();
        if let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == ticket_id) {
            if !card.is_empty() {
                ticket.card = Some(card);
            }
        }
    }

    /// The stage check shared by `accept` and atomic review acceptance.
    pub(crate) fn require_review_stage_locked(
        state: &crate::State,
        ticket_id: &str,
    ) -> Result<(), crate::Refusal> {
        let ticket = state
            .tickets
            .iter()
            .find(|t| t.id == ticket_id)
            .ok_or_else(|| crate::Refusal::UnknownTicket(ticket_id.to_string()))?;
        if ticket.ended {
            return Err(crate::Refusal::AlreadyEnded(ticket_id.to_string()));
        }
        let stage = crate::stage::ticket_stage_in(ticket, &state.tickets);
        if !matches!(
            stage,
            crate::stage::Stage::Person(crate::stage::PersonAction::Review)
        ) {
            return Err(crate::Refusal::NotApplicable(
                "only finished work can be accepted",
            ));
        }
        Ok(())
    }

    /// Mark a reviewed ticket accepted and release its dependents.
    pub(crate) fn finish_accept_locked(state: &mut crate::State, ticket_id: &str) {
        if let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == ticket_id) {
            ticket.ended = true;
            ticket.attention = None;
        }
        state.running.retain(|running| running != ticket_id);
        Self::launch_ready_dependents(state);
    }

    /// Atomically verify the review card still matches the reviewed event,
    /// attach the per-criterion verdicts, and accept the ticket.
    ///
    /// A delayed review must not write verdicts onto a newer report's card or
    /// accept work the person has since replaced with a follow-up turn.
    pub fn accept_review_with_criteria(
        &self,
        ticket_id: &str,
        expected_card: &str,
        expected_card_truncated: bool,
        expected_acceptance: &[String],
        card_acceptance: Vec<String>,
    ) -> Result<(), crate::Refusal> {
        let mut state = self.state.lock();
        Self::require_review_stage_locked(&state, ticket_id)?;
        {
            let ticket = state
                .tickets
                .iter_mut()
                .find(|t| t.id == ticket_id)
                .ok_or_else(|| crate::Refusal::UnknownTicket(ticket_id.to_string()))?;
            // Review events carry criteria bounded to 500 UTF-8 bytes for the
            // prompt; compare under the same bound so an unchanged long
            // criterion is not reported as stale.
            let criteria_match =
                ticket.acceptance.len() == expected_acceptance.len()
                    && ticket.acceptance.iter().zip(expected_acceptance).all(
                        |(current, expected)| {
                            let bounded = if current.len() <= 500 {
                                current.as_str()
                            } else {
                                let mut end = 500;
                                while !current.is_char_boundary(end) {
                                    end -= 1;
                                }
                                &current[..end]
                            };
                            bounded == expected
                        },
                    );
            if !criteria_match {
                return Err(crate::Refusal::NotApplicable(
                    "the review event is stale (criteria changed)",
                ));
            }
            let source = ticket
                .card
                .as_ref()
                .map(|card| card.body.as_str())
                .filter(|body| !body.is_empty())
                .or_else(|| ticket.latest_report().map(|report| report.summary.as_str()))
                .unwrap_or("");
            let current = source == expected_card
                || (expected_card_truncated && source.starts_with(expected_card));
            if !current {
                return Err(crate::Refusal::NotApplicable(
                    "the review event is stale (report changed)",
                ));
            }
            if !card_acceptance.is_empty() {
                let Some(card) = ticket.card.as_mut() else {
                    return Err(crate::Refusal::NotApplicable(
                        "the review card is no longer available",
                    ));
                };
                card.acceptance = card_acceptance;
            }
        }
        Self::finish_accept_locked(&mut state, ticket_id);
        drop(state);
        crate::session::retire(&self.sessions(), &self.session_generations, ticket_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        Actor, Assignment, AssignmentState, Basis, Mandate, Report, ReportState, Strength,
        TicketInput, Trigger, TriggerKind,
    };

    fn ticket(id: &str) -> Ticket {
        Ticket {
            id: id.to_string(),
            title: "do the thing".to_string(),
            mandate: Mandate {
                strength: Strength::Explicit,
                basis: Basis::Direct,
                scope: "do the thing".to_string(),
            },
            thread: ThreadKey("t".to_string()),
            ended: false,
            prereqs: Vec::new(),
            priority: 0,
            acceptance: Vec::new(),
            last_progress_at: 0,
            started_at: crate::watchdog::now_secs(),
            attempts: 0,
            retry_at: 0,
            attention: None,
            assignments: Vec::new(),
            inputs: vec![TicketInput {
                trigger_id: format!("h-{id}"),
                text: "do the thing".to_string(),
                read: false,
            }],
            card: None,
            conversing: false,
            origin: None,
            direct_command_approved: false,
        }
    }

    fn reported(mut ticket: Ticket, state: ReportState) -> Ticket {
        ticket.assignments.push(Assignment {
            id: format!("{}-1", ticket.id),
            state: AssignmentState::Ended,
            report: Some(Report {
                state,
                summary: "did it".to_string(),
                question: None,
                reviewed: false,
            }),
            worker: "aish-exec".to_string(),
        });
        ticket
    }

    #[test]
    fn a_queued_ticket_reads_as_idle_and_a_running_one_as_running() {
        let fresh = ticket("tk-1");
        assert_eq!(lifecycle_of(&fresh, &[]), SessionLifecycle::Idle);
        let mut running = ticket("tk-2");
        running.assignments.push(Assignment {
            id: "tk-2-1".to_string(),
            state: AssignmentState::Running,
            report: None,
            worker: String::new(),
        });
        assert_eq!(lifecycle_of(&running, &[]), SessionLifecycle::Running);
    }

    #[test]
    fn a_waiting_question_is_waiting_and_an_unblocked_failure_is_failed() {
        let mut asked = ticket("tk-3");
        asked.attention = Some("which branch?".to_string());
        assert_eq!(lifecycle_of(&asked, &[]), SessionLifecycle::Waiting);

        let blocked = reported(ticket("tk-4"), ReportState::Blocked);
        assert_eq!(lifecycle_of(&blocked, &[]), SessionLifecycle::Failed);
    }

    #[test]
    fn a_ready_report_is_waiting_for_review_not_running() {
        let ready = reported(ticket("tk-5"), ReportState::Ready);
        assert_eq!(lifecycle_of(&ready, &[]), SessionLifecycle::Waiting);
    }

    #[test]
    fn an_accepted_session_is_done_and_still_resumable() {
        let mut done = reported(ticket("tk-6"), ReportState::Ready);
        done.ended = true;
        assert_eq!(lifecycle_of(&done, &[]), SessionLifecycle::Done);
        assert!(SessionLifecycle::Done.can_resume());
    }

    #[test]
    fn an_ended_ticket_reads_failed_when_the_reason_it_ended_was_a_failure() {
        // The watchdog retires a ticket by setting `ended` and recording the
        // report that says why. Reading that as `done` told the board a stalled
        // session had finished.
        let mut stalled = reported(ticket("tk-7"), ReportState::Failed);
        stalled.ended = true;
        assert_eq!(lifecycle_of(&stalled, &[]), SessionLifecycle::Failed);
        assert!(SessionLifecycle::Failed.can_resume());

        // A stop the person asked for leaves the last report alone, so it is
        // still a `done` session.
        let mut stopped = reported(ticket("tk-8"), ReportState::Ready);
        stopped.ended = true;
        assert_eq!(lifecycle_of(&stopped, &[]), SessionLifecycle::Done);
    }

    /// The hub says *what* a waiting session waits on, so the board and the
    /// resume refusal can tell finished work from a question inside a turn.
    #[test]
    fn a_waiting_session_names_what_it_waits_on() {
        let mut asked = ticket("tk-ask");
        asked.attention = Some("which branch?".to_string());
        assert_eq!(wait_of(&asked, &[]), Some(SessionWait::Answer));

        let ready = reported(ticket("tk-review"), ReportState::Ready);
        assert_eq!(wait_of(&ready, &[]), Some(SessionWait::Review));

        // Every other lifecycle asks nothing, so there is nothing to name.
        for state in [
            ReportState::Progress,
            ReportState::Waiting,
            ReportState::Dropped,
        ] {
            assert_eq!(wait_of(&reported(ticket("tk-q"), state), &[]), None);
        }
        assert_eq!(wait_of(&ticket("tk-fresh"), &[]), None);
    }

    /// A review and a question must not produce the same refusal: only one of
    /// them can be continued by typing.
    #[test]
    fn resuming_a_review_is_refused_for_its_own_reason() {
        let supervisor = crate::Supervisor::new();
        supervisor.receive(&Trigger {
            id: "h1".to_string(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: "do the thing".to_string(),
            thread: ThreadKey("th".to_string()),
            acceptance: Vec::new(),
            at: 0,
        });
        let id = supervisor.view().rows()[0].id.clone();
        while supervisor.next_effect().is_some() {}
        supervisor
            .assignment_started(&id, false)
            .then_some(())
            .expect("a slot");
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Ready,
                    summary: "did it".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("ready report");

        let refusal = supervisor.resume_session(&id).unwrap_err();
        let text = refusal.to_string();
        assert!(
            text.contains("acceptance"),
            "a review names acceptance, not an answer: {text}"
        );

        // And a question names the answer, so the two messages stay distinct.
        let other = crate::Supervisor::new();
        other.receive(&Trigger {
            id: "h2".to_string(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: "solve it".to_string(),
            thread: ThreadKey("th-2".to_string()),
            acceptance: Vec::new(),
            at: 0,
        });
        let qid = other.view().rows()[0].id.clone();
        while other.next_effect().is_some() {}
        other.assignment_started(&qid, false);
        other
            .report(
                &qid,
                Report {
                    state: ReportState::Waiting,
                    summary: "which branch?".to_string(),
                    question: Some("which branch?".to_string()),
                    reviewed: false,
                },
            )
            .expect("waiting report");
        let asked = other.resume_session(&qid).unwrap_err().to_string();
        assert!(asked.contains("answer"), "{asked}");
        assert_ne!(asked, text);
    }

    #[test]
    fn only_settled_sessions_may_be_resumed() {
        // A running turn is already happening and a waiting one is parked on a
        // question a silent restart would throw away; both are refused.
        assert!(!SessionLifecycle::Running.can_resume());
        assert!(!SessionLifecycle::Waiting.can_resume());
    }

    #[test]
    fn the_json_form_of_a_lifecycle_is_its_as_str_name() {
        // The IPC payload and the panel's parser share one vocabulary: serde's
        // lowercase rename and `as_str` must never disagree, or a daemon would
        // send "Idle" to a shell that compares against "idle".
        for state in [
            SessionLifecycle::Running,
            SessionLifecycle::Waiting,
            SessionLifecycle::Idle,
            SessionLifecycle::Done,
            SessionLifecycle::Failed,
        ] {
            let json = serde_json::to_value(state).unwrap();
            assert_eq!(json, serde_json::json!(state.as_str()));
            assert_eq!(
                serde_json::from_value::<SessionLifecycle>(json).unwrap(),
                state
            );
        }
    }

    #[test]
    fn lifecycles_round_trip_through_their_wire_names() {
        for state in [
            SessionLifecycle::Running,
            SessionLifecycle::Waiting,
            SessionLifecycle::Idle,
            SessionLifecycle::Done,
            SessionLifecycle::Failed,
        ] {
            assert_eq!(SessionLifecycle::parse(state.as_str()), Some(state));
            assert_eq!(state.as_str().parse::<SessionLifecycle>(), Ok(state));
        }
        assert_eq!(SessionLifecycle::parse("sleeping"), None);
    }

    #[test]
    fn the_same_goal_in_the_same_thread_hashes_to_one_id() {
        let thread = ThreadKey("sess-1".to_string());
        assert_eq!(
            session_base_id(&thread, "fix the parser"),
            session_base_id(&thread, "  fix the parser  ")
        );
        assert_ne!(
            session_base_id(&thread, "fix the parser"),
            session_base_id(&ThreadKey("sess-2".to_string()), "fix the parser")
        );
    }

    #[test]
    fn actions_parse_for_every_verb_and_reject_the_rest() {
        let values = serde_json::json!([
            {"action": "create", "goal": "do it"},
            {"action": "Resume", "id": "tk-1"},
            {"action": "stop", "id": "tk-2"},
            {"action": "query", "id": "tk-3"},
            {"action": "Delete", "id": "tk-4"}
        ]);
        let values = values.as_array().unwrap().clone();
        let batch = parse_session_actions(&values);
        assert_eq!(batch.refusal, None);
        let actions = batch.actions;
        assert_eq!(
            actions[0],
            SessionAction::Create {
                goal: "do it".into()
            }
        );
        assert_eq!(actions[1], SessionAction::Resume { id: "tk-1".into() });
        assert_eq!(actions[2], SessionAction::Stop { id: "tk-2".into() });
        assert_eq!(actions[3], SessionAction::Query { id: "tk-3".into() });
        // `delete` is a verb of its own, not a stop: the irreversibility is the
        // model's explicit choice, and the verb name is the wire form a person
        // reads back in the CHAT line.
        assert_eq!(actions[4], SessionAction::Delete { id: "tk-4".into() });
        assert_eq!(actions[4].verb(), "delete");

        // Every defect refuses the batch whole: the readable half of a list
        // must never run while the rest is dropped, because the person cannot
        // tell which operations took effect from the line they are shown.
        for broken in [
            serde_json::json!({"action": "explode", "id": "tk-1"}),
            serde_json::json!({"action": "resume"}),
            serde_json::json!({"action": "delete"}),
            serde_json::json!({"action": "delete", "id": "tk 1; rm -rf /"}),
            serde_json::json!({"action": "create", "goal": ""}),
            serde_json::json!({"action": "stop", "id": "tk 1; rm -rf /"}),
            serde_json::json!("resume tk-1"),
        ] {
            let batch = parse_session_actions(std::slice::from_ref(&broken));
            assert!(batch.actions.is_empty(), "nothing runs for {broken}");
            assert!(
                matches!(batch.refusal, Some(SessionRefusal::Malformed(_))),
                "{broken}"
            );
        }
        // A refused batch still names a reason in one CHAT line.
        let detail = parse_session_actions(&[serde_json::json!({"action": "explode"})])
            .refusal
            .expect("refused")
            .detail();
        assert!(detail.contains("unreadable"), "{detail}");
    }

    #[test]
    fn an_over_budget_batch_is_refused_whole_and_reported() {
        let too_many: Vec<_> = (0..MAX_ACTIONS + 1)
            .map(|_| serde_json::json!({"action": "query", "id": "tk-1"}))
            .collect();
        let batch = parse_session_actions(&too_many);
        assert!(
            batch.actions.is_empty(),
            "a truncated clean-up would leave a board nobody asked for"
        );
        assert_eq!(
            batch.refusal,
            Some(SessionRefusal::TooMany {
                requested: MAX_ACTIONS + 1,
                limit: MAX_ACTIONS
            })
        );
        assert!(!batch.is_empty(), "the refusal must reach CHAT");
        let detail = batch.refusal.unwrap().detail();
        assert!(detail.contains(&MAX_ACTIONS.to_string()), "{detail}");
        assert!(detail.contains("exceed"), "{detail}");
        // Exactly at the cap is still accepted.
        let at_cap: Vec<_> = (0..MAX_ACTIONS)
            .map(|_| serde_json::json!({"action": "query", "id": "tk-1"}))
            .collect();
        let batch = parse_session_actions(&at_cap);
        assert_eq!(batch.actions.len(), MAX_ACTIONS);
        assert_eq!(batch.refusal, None);
    }

    #[test]
    fn a_create_goal_is_bounded_in_characters_not_bytes() {
        // A Chinese goal is three bytes per character: a byte budget would
        // refuse it at a third of the length an English goal gets, which is a
        // refusal the person cannot explain from what they typed.
        let cjk = "修".repeat(MAX_ACTION_GOAL);
        assert_eq!(cjk.chars().count(), MAX_ACTION_GOAL);
        assert!(
            cjk.len() > MAX_ACTION_GOAL * 2,
            "the bytes really do differ"
        );
        let batch = parse_session_actions(&[serde_json::json!({
            "action": "create",
            "goal": cjk,
        })]);
        assert_eq!(batch.refusal, None, "at the character limit is allowed");
        assert_eq!(batch.actions.len(), 1);

        let over = "修".repeat(MAX_ACTION_GOAL + 1);
        let batch = parse_session_actions(&[serde_json::json!({
            "action": "create",
            "goal": over,
        })]);
        assert!(batch.actions.is_empty());
        assert!(
            matches!(&batch.refusal, Some(SessionRefusal::Malformed(why)) if why.contains("too long")),
            "{:?}",
            batch.refusal
        );
    }

    #[test]
    fn a_resume_prompt_carries_the_card_and_never_the_raw_summary() {
        let card = ResultCard {
            body: "changed the parser".to_string(),
            acceptance: Vec::new(),
            did: vec!["changed the parser".to_string()],
            artifacts: vec!["src/parse.rs".to_string()],
            open_questions: vec!["keep the old AST?".to_string()],
        };
        let prompt = resume_input(Some(&card));
        assert!(prompt.contains("changed the parser"), "{prompt}");
        assert!(prompt.contains("keep the old AST?"), "{prompt}");
        assert!(prompt.contains("do not redo work"), "{prompt}");
        assert!(crate::card::fits_tokens(
            &prompt,
            crate::card::card_token_budget()
        ));
    }

    #[test]
    fn a_resume_without_a_card_says_so_instead_of_inviting_a_restart() {
        let prompt = resume_input(None);
        assert!(prompt.contains("produced no result card"), "{prompt}");
        assert!(crate::card::fits_tokens(
            &prompt,
            crate::card::card_token_budget()
        ));
    }

    // --- supervisor commands ------------------------------------------------

    use crate::domain::ReportState as HubReportState;

    fn supervisor() -> crate::Supervisor {
        crate::Supervisor::new()
    }

    fn thread() -> ThreadKey {
        ThreadKey("sess".to_string())
    }

    #[test]
    fn creating_a_session_makes_one_ticket_with_a_stable_id_and_a_launch() {
        let supervisor = supervisor();
        let id = supervisor
            .create_session(&thread(), "fix the parser", 0)
            .expect("created");
        // Content-addressed: the same goal in the same thread is the same
        // session, so a repeated planner turn attaches instead of duplicating.
        assert_eq!(
            id,
            supervisor
                .create_session(&thread(), "fix the parser", 0)
                .unwrap()
        );
        assert_eq!(supervisor.sessions_overview().len(), 1);
        let session = supervisor.session(&id).expect("listed");
        assert_eq!(session.title, "fix the parser");
        assert_eq!(session.lifecycle, SessionLifecycle::Idle);
        assert_eq!(session.goal, "fix the parser");
        // A launch is queued: creating a session starts it, it does not wait
        // for another command.
        assert_eq!(supervisor.view().pending_effects(), 1);
    }

    #[test]
    fn a_session_goal_cannot_be_empty() {
        let supervisor = supervisor();
        assert!(supervisor.create_session(&thread(), "   ", 0).is_err());
    }

    #[test]
    fn a_finished_session_leaves_a_card_that_a_resume_hands_to_the_next_turn() {
        let supervisor = supervisor();
        let id = supervisor.create_session(&thread(), "fix it", 0).unwrap();
        assert!(supervisor.assignment_started(&id, false));
        supervisor
            .report(
                &id,
                Report {
                    state: HubReportState::Ready,
                    summary: "edited src/parse.rs and added a test".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("reported");

        let card = supervisor.session(&id).and_then(|s| s.card).expect("card");
        assert!(card.did.iter().any(|line| line.contains("src/parse.rs")));
        assert!(crate::card::fits_tokens(
            &card.one_line(),
            crate::card::card_token_budget()
        ));

        // Review the finished work, then resume it: the new turn's input is the
        // card, never the transcript.
        supervisor.accept(&id).expect("accepted");
        let resumed = supervisor.resume_session(&id).expect("resumed");
        assert_eq!(resumed, id);
        let inputs = supervisor.take_inputs(&id);
        let joined = inputs.join("\n");
        assert!(joined.contains("edited src/parse.rs"), "{joined}");
        assert!(joined.contains("do not redo work"), "{joined}");
        assert_eq!(
            supervisor.session(&id).unwrap().lifecycle,
            SessionLifecycle::Idle
        );
    }

    #[test]
    fn resuming_a_running_or_waiting_session_is_refused() {
        let supervisor = supervisor();
        let running = supervisor.create_session(&thread(), "run it", 0).unwrap();
        assert!(supervisor.assignment_started(&running, false));
        supervisor
            .report(
                &running,
                Report {
                    state: HubReportState::Progress,
                    summary: "still going".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .unwrap();
        match supervisor.resume_session(&running) {
            Err(Refusal::NotApplicable(reason)) => assert!(reason.contains("running")),
            other => panic!("expected a refusal, got {other:?}"),
        }

        let waiting = supervisor
            .create_session(&thread(), "ask something", 0)
            .unwrap();
        assert!(supervisor.assignment_started(&waiting, false));
        supervisor
            .report(
                &waiting,
                Report {
                    state: HubReportState::Blocked,
                    summary: "which branch".to_string(),
                    question: Some("which branch?".to_string()),
                    reviewed: false,
                },
            )
            .unwrap();
        match supervisor.resume_session(&waiting) {
            Err(Refusal::NotApplicable(reason)) => {
                assert!(reason.contains("waiting"), "{reason}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_late_tool_event_after_stop_cannot_bring_the_row_back() {
        // The stop generation gap: a worker that was told to stop can still
        // emit one last tool event. Writing it must not resurrect the row the
        // stop dropped, and the *resumed* turn must be the one that publishes
        // the next row — not the stopped turn.
        let supervisor = supervisor();
        let table = crate::session::new_table();
        supervisor.set_sessions(std::sync::Arc::clone(&table));
        let id = supervisor.create_session(&thread(), "long job", 0).unwrap();
        assert!(supervisor.assignment_started(&id, false));

        // The turn that was running when the person pressed stop.
        let stopped_turn = supervisor.turn_token(&id);
        stopped_turn.edit("long job", |row| {
            row.state = crate::session::SessionState::Running
        });
        assert_eq!(supervisor.session_rows().len(), 1);

        supervisor.stop_session(&id).expect("stopped");
        // The row stays (the session is resumable) but reads as idle: no
        // spinner, no parked approval.
        let row = supervisor.session_rows().into_iter().next().expect("row");
        assert_eq!(row.state, crate::session::SessionState::Idle);
        assert!(row.approval.is_none());

        // The cancelled worker's last event arrives after the stop.
        stopped_turn.edit("", |row| {
            row.state = crate::session::SessionState::Running;
            row.record_tool("bash", "rm -rf build", None, 9);
        });
        let row = supervisor.session_rows().into_iter().next().expect("row");
        assert_eq!(
            row.state,
            crate::session::SessionState::Idle,
            "a stopped turn must not publish a running row"
        );
        assert!(row.tools.is_empty(), "nor a tool call it never finished");

        // A legal resume opens a fresh turn, which may publish again.
        supervisor.resume_session(&id).expect("resumed");
        let resumed_turn = supervisor.turn_token(&id);
        assert!(resumed_turn.is_live(), "a resumed turn can write");
        resumed_turn.edit("", |row| row.state = crate::session::SessionState::Running);
        assert_eq!(
            supervisor.session_rows()[0].state,
            crate::session::SessionState::Running
        );
        // And the stopped turn is still fenced out of it.
        stopped_turn.edit("", |row| row.state = crate::session::SessionState::Waiting);
        assert_eq!(
            supervisor.session_rows()[0].state,
            crate::session::SessionState::Running
        );
    }

    #[test]
    fn accepting_a_session_retires_its_row_for_good() {
        let supervisor = supervisor();
        let table = crate::session::new_table();
        supervisor.set_sessions(std::sync::Arc::clone(&table));
        let id = supervisor
            .create_session(&thread(), "review me", 0)
            .unwrap();
        assert!(supervisor.assignment_started(&id, false));
        let turn = supervisor.turn_token(&id);
        turn.edit("review me", |row| {
            row.state = crate::session::SessionState::Running
        });
        supervisor
            .report(
                &id,
                Report {
                    state: HubReportState::Ready,
                    summary: "did it".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .expect("reported");

        supervisor.accept(&id).expect("accepted");
        assert!(
            supervisor.session_rows().is_empty(),
            "an accepted ticket keeps no session row"
        );
        // A tool event that was in flight when the accept landed is stale.
        turn.edit("", |row| {
            row.state = crate::session::SessionState::Running;
            row.record_tool("bash", "ls", None, 1);
        });
        assert!(
            supervisor.session_rows().is_empty(),
            "a late event must not resurrect an accepted session"
        );
    }

    #[test]
    fn stopping_a_session_cancels_its_worker_and_keeps_it_resumable() {
        let supervisor = supervisor();
        let id = supervisor.create_session(&thread(), "long job", 0).unwrap();
        assert!(supervisor.assignment_started(&id, false));
        supervisor
            .report(
                &id,
                Report {
                    state: HubReportState::Progress,
                    summary: "working".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .unwrap();
        // A follow-up queued behind the live turn must not survive the stop: it
        // was meant for a turn nobody wants any more.
        supervisor.say(&id, "also rename the module").expect("said");

        supervisor.stop_session(&id).expect("stopped");
        // The session is not over: it is idle and a resume is allowed.
        assert_eq!(
            supervisor.session(&id).unwrap().lifecycle,
            SessionLifecycle::Idle
        );
        let view = supervisor.view();
        let row = view.rows().iter().find(|row| row.id == id).expect("row");
        assert!(!matches!(row.stage, Stage::Ended), "{:?}", row.stage);
        // And a resume works.
        assert!(supervisor.resume_session(&id).is_ok());
    }

    #[test]
    fn a_session_the_watchdog_failed_reads_failed_and_refuses_a_stop() {
        // The watchdog ends a ticket by setting `ended` itself and recording a
        // `failed` report. That must read `failed` (not `done`), must stay
        // resumable, and must refuse a stop because there is no live turn left
        // — the guard is the ticket's `ended` flag, not the derived lifecycle.
        let supervisor = std::sync::Arc::new(supervisor());
        let id = supervisor
            .create_session(&thread(), "never answers", 0)
            .unwrap();
        assert!(supervisor.assignment_started(&id, false));
        {
            let mut state = supervisor.state.lock();
            let ticket = state.tickets.iter_mut().find(|t| t.id == id).unwrap();
            ticket.ended = true;
            let assignment = ticket.assignments.last_mut().unwrap();
            assignment.state = AssignmentState::Ended;
            assignment.report = Some(Report {
                state: ReportState::Failed,
                summary: "stalled: no worker output for 301s; failed after 1 attempts".to_string(),
                question: None,
                reviewed: false,
            });
            // A retired ticket's slot is released, as `reap_stalled` does.
            state.running.retain(|running| running != &id);
        }
        assert_eq!(
            supervisor.session(&id).unwrap().lifecycle,
            SessionLifecycle::Failed
        );
        assert!(matches!(
            supervisor.stop_session(&id),
            Err(Refusal::AlreadyEnded(_))
        ));
        assert!(supervisor.resume_session(&id).is_ok());
    }

    #[test]
    fn a_stop_reaches_a_worker_parked_on_an_approval() {
        // The defect this covers: a worker blocked in an approval waits on a
        // condvar, so a stop that only marked the ticket left it sitting out
        // the whole stall timeout while the panel said "stopped". The stop must
        // wake the waiter and answer `Denied`.
        let supervisor = std::sync::Arc::new(supervisor());
        let id = supervisor
            .create_session(&thread(), "risky job", 0)
            .unwrap();
        assert!(supervisor.assignment_started(&id, false));
        // The turn registers its stop switch the way the runtime does.
        let cancel = crate::runtime::CancelToken::new();
        supervisor.register_cancel(&id, cancel.clone());
        let decision = supervisor.request_decision(
            crate::decision::NewDecision::tool(&id, "bash", crate::decision::RiskTier::High)
                .with_args("rm -rf /tmp/x")
                .why("destructive"),
        );
        let waiter = {
            let supervisor = std::sync::Arc::clone(&supervisor);
            let decision = decision.clone();
            std::thread::spawn(move || {
                supervisor.await_decision(&decision, std::time::Duration::from_secs(300))
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            supervisor
                .decision(&decision)
                .is_some_and(|d| d.state.is_pending()),
            "the approval must still be open before the stop"
        );

        supervisor.stop_session(&id).expect("stopped");
        // Denied, not the 300 s timeout: the waiter was woken by the stop.
        assert_eq!(
            waiter.join().expect("waiter"),
            crate::decision::DecisionState::Denied
        );
        assert!(
            cancel.is_cancelled(),
            "the turn's own token must be signalled too"
        );

        // A released turn drops its switch; a later stop has nothing to signal.
        supervisor.release_cancel(&id, &cancel);
        assert!(!supervisor.state.lock().cancels.contains_key(&id));
    }

    /// A session stop runs the turn's listeners, not only the flag.
    ///
    /// The flag is what a polling loop sees; the listener is what an executor
    /// registers to cancel a session token or kill a child. A stop that only
    /// set the flag left a worker inside a blocking call untouched — the exact
    /// "shows stopped, still working" defect — so this pins that the listener
    /// has already run by the time `stop_session` returns.
    #[test]
    fn a_session_stop_runs_the_turns_cancel_listeners() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let supervisor = supervisor();
        let id = supervisor.create_session(&thread(), "long job", 0).unwrap();
        assert!(supervisor.assignment_started(&id, false));
        let cancel = crate::runtime::CancelToken::new();
        let fired = std::sync::Arc::new(AtomicUsize::new(0));
        {
            let fired = std::sync::Arc::clone(&fired);
            cancel.on_cancel(std::sync::Arc::new(move || {
                fired.fetch_add(1, Ordering::SeqCst);
            }));
        }
        supervisor.register_cancel(&id, cancel.clone());

        supervisor.stop_session(&id).expect("stopped");

        assert_eq!(
            fired.load(Ordering::SeqCst),
            1,
            "the listener must run as part of the stop, not at the next poll"
        );
        assert!(cancel.is_cancelled(), "the flag is set as well");
    }

    #[test]
    fn releasing_a_cancel_does_not_erase_a_newer_turns_switch() {
        // A watchdog relaunch can register a new token for the same ticket
        // before the old turn returns; the old turn's release must not remove
        // the switch the new turn depends on.
        let supervisor = supervisor();
        let id = supervisor
            .create_session(&thread(), "relaunched", 0)
            .unwrap();
        let old = crate::runtime::CancelToken::new();
        let new = crate::runtime::CancelToken::new();
        supervisor.register_cancel(&id, old.clone());
        supervisor.register_cancel(&id, new.clone());
        supervisor.release_cancel(&id, &old);
        assert!(
            supervisor.state.lock().cancels.contains_key(&id),
            "the newer turn's switch must survive the old turn's release"
        );
        supervisor.release_cancel(&id, &new);
        assert!(!supervisor.state.lock().cancels.contains_key(&id));
    }

    #[test]
    fn a_query_lists_every_session_and_unknown_ids_are_absent() {
        let supervisor = supervisor();
        let id = supervisor.create_session(&thread(), "visible", 0).unwrap();
        let listed = supervisor.sessions_overview();
        assert!(listed.iter().any(|s| s.id == id));
        assert!(supervisor.session("tk-none").is_none());
    }

    #[test]
    fn the_same_goal_after_a_stop_attaches_to_the_same_session() {
        // A stopped session keeps its id: re-planning the same request must
        // hand back the session that already carries it, not mint a duplicate.
        let supervisor = supervisor();
        let id = supervisor
            .create_session(&thread(), "throwaway work", 0)
            .unwrap();
        assert!(supervisor.assignment_started(&id, false));
        supervisor.stop_session(&id).expect("stopped");
        let again = supervisor
            .create_session(&thread(), "throwaway work", 0)
            .expect("attached");
        assert_eq!(again, id);
        assert_eq!(
            supervisor.session(&again).unwrap().lifecycle,
            SessionLifecycle::Idle
        );
    }

    #[test]
    fn record_card_does_not_overwrite_a_real_card_with_an_empty_one() {
        let supervisor = supervisor();
        let id = supervisor.create_session(&thread(), "carded", 0).unwrap();
        supervisor.record_card(&id, ResultCard::default());
        assert!(supervisor.session(&id).unwrap().card.is_none());
        supervisor.record_card(
            &id,
            ResultCard {
                body: "did it".to_string(),
                acceptance: Vec::new(),
                did: vec!["did it".to_string()],
                artifacts: Vec::new(),
                open_questions: Vec::new(),
            },
        );
        assert!(supervisor.session(&id).unwrap().card.is_some());
    }

    #[test]
    fn deleting_a_session_removes_it_for_good() {
        // The whole point of a hard delete: nothing of the session is left to
        // come back, and the id is unknown rather than revived.
        let supervisor = supervisor();
        let keep = supervisor.create_session(&thread(), "keep me", 0).unwrap();
        let gone = supervisor
            .create_session(&thread(), "throw me away", 0)
            .unwrap();

        supervisor.delete_session(&gone).expect("deleted");

        let listed = supervisor.sessions_overview();
        assert_eq!(listed.len(), 1, "only the untouched session is left");
        assert_eq!(listed[0].id, keep, "an unrelated session is not touched");
        assert!(supervisor.session(&gone).is_none());
        // Not resumable, and deleting twice is the same refusal: the id is
        // gone, not marked.
        assert_eq!(
            supervisor.resume_session(&gone),
            Err(Refusal::UnknownTicket(gone.clone()))
        );
        assert_eq!(
            supervisor.delete_session(&gone),
            Err(Refusal::UnknownTicket(gone.clone()))
        );
        // No effect of that ticket survives the delete.
        let queues = supervisor.state.lock();
        assert!(
            !queues.queue.iter().any(|queued| match &queued.effect {
                Effect::Launch { ticket_id } | Effect::Deliver { ticket_id } => {
                    ticket_id == &gone
                }
                Effect::Cancel { .. } => false,
            }),
            "the deleted session's queued work is dropped"
        );
    }

    #[test]
    fn deleting_an_unknown_session_is_a_refusal() {
        let supervisor = supervisor();
        assert_eq!(
            supervisor.delete_session("tk-nope"),
            Err(Refusal::UnknownTicket("tk-nope".to_string()))
        );
    }

    #[test]
    fn deleting_a_running_session_cancels_its_worker_first() {
        // A delete must stop the work before it forgets the session: a worker
        // that kept running would be writing into a ticket that no longer
        // exists, and its slot would never be released.
        let supervisor = supervisor();
        let table = crate::session::new_table();
        supervisor.set_sessions(std::sync::Arc::clone(&table));
        let id = supervisor.create_session(&thread(), "long job", 0).unwrap();
        assert!(supervisor.assignment_started(&id, false));
        let turn = supervisor.turn_token(&id);
        turn.edit("long job", |row| {
            row.state = crate::session::SessionState::Running
        });
        let cancel = crate::runtime::CancelToken::new();
        supervisor.register_cancel(&id, cancel.clone());

        supervisor.delete_session(&id).expect("deleted");

        assert!(cancel.is_cancelled(), "the running turn was signalled");
        assert!(
            !supervisor.state.lock().cancels.contains_key(&id),
            "and its stop switch went with the ticket"
        );
        assert!(
            !supervisor.state.lock().queue.iter().any(|queued| {
                matches!(&queued.effect, Effect::Cancel { ticket_id } if ticket_id == &id)
            }),
            "a signalled turn needs no queued cancel: that is why the id can go"
        );
        assert!(
            supervisor.session_rows().is_empty(),
            "the live row is gone with the session"
        );
        assert!(!supervisor.state.lock().running.contains(&id));

        // The cancelled turn's last event cannot bring the row back.
        turn.edit("", |row| {
            row.state = crate::session::SessionState::Running;
            row.record_tool("bash", "rm -rf build", None, 9);
        });
        assert!(
            supervisor.session_rows().is_empty(),
            "a deleted session's late event publishes nothing"
        );
    }

    #[test]
    fn deleting_a_dispatched_session_without_its_switch_queues_a_cancel() {
        // The dispatch window: the slot is taken but the turn has not
        // registered its stop switch yet. Only the queued `Cancel` reaches it,
        // so the delete has to leave one behind.
        let supervisor = supervisor();
        let id = supervisor
            .create_session(&thread(), "just dispatched", 0)
            .unwrap();
        assert!(supervisor.assignment_started(&id, false));
        assert!(
            !supervisor.state.lock().cancels.contains_key(&id),
            "no turn has registered a switch yet"
        );

        supervisor.delete_session(&id).expect("deleted");

        assert!(
            supervisor.state.lock().queue.iter().any(|queued| {
                matches!(&queued.effect, Effect::Cancel { ticket_id } if ticket_id == &id)
            }),
            "the worker that has not polled a token is stopped through the queue"
        );
        // And that effect is never persisted: it names an id the board no
        // longer has.
        assert!(!supervisor
            .export()
            .effects
            .iter()
            .any(|(_, ticket)| ticket == &id));
    }

    #[test]
    fn a_deleted_session_stays_deleted_after_a_restart() {
        // No tombstone means the durable row is simply gone: a restart must not
        // resurrect it from a marker, and the sessions around it must survive.
        let dir = tempfile::tempdir().expect("tempdir");
        let store = crate::store::Location::File(dir.path().join("supervisor.db"))
            .open()
            .expect("store opens");
        let supervisor = supervisor();
        let keep = supervisor.create_session(&thread(), "keep me", 0).unwrap();
        let gone = supervisor
            .create_session(&thread(), "throw me away", 0)
            .unwrap();
        assert!(supervisor.assignment_started(&gone, false));
        supervisor.delete_session(&gone).expect("deleted");
        store.save(&supervisor.export()).expect("saved");

        let restored = crate::Supervisor::from_persisted(store.load());
        assert!(
            restored.session(&gone).is_none(),
            "not back after a restart"
        );
        assert!(restored.session(&keep).is_some(), "its neighbour survived");
        assert_eq!(
            restored.resume_session(&gone),
            Err(Refusal::UnknownTicket(gone.clone()))
        );
        // Nothing durable names the deleted id — not even the cancel the delete
        // queued for the running process, which does not survive a restart.
        let queued = supervisor.export().effects;
        assert!(
            !queued.iter().any(|(_, ticket)| ticket == &gone),
            "no effect of the deleted session is persisted: {queued:?}"
        );
    }

    #[test]
    fn deleting_a_prerequisite_releases_its_dependents() {
        // A prerequisite id that resolves to nothing is `Pending` forever, so a
        // dependent would sit on the board with nothing that could release it.
        let supervisor = supervisor();
        let upstream = supervisor.create_session(&thread(), "first", 0).unwrap();
        let downstream = supervisor.create_session(&thread(), "second", 0).unwrap();
        supervisor.set_prereqs(&downstream, vec![upstream.clone()]);

        supervisor.delete_session(&upstream).expect("deleted");

        assert!(
            supervisor.open_prereqs(&downstream).is_empty(),
            "the dangling edge was dropped"
        );
        {
            let state = supervisor.state.lock();
            assert!(
                !state
                    .tickets
                    .iter()
                    .find(|ticket| ticket.id == downstream)
                    .expect("dependent still there")
                    .prereqs
                    .contains(&upstream),
                "the dependent no longer names the deleted session"
            );
        }
        // And it is dispatchable: the gate it was waiting on is gone rather
        // than permanently pending.
        assert!(
            supervisor.assignment_started(&downstream, false),
            "the released dependent can run"
        );
    }

    #[test]
    fn deleting_a_session_drops_its_open_approval_but_keeps_the_audit() {
        // A pending card asks a person to authorize work in a session that no
        // longer exists; an answered one is the record of a gate that really
        // happened and stays.
        let supervisor = supervisor();
        let id = supervisor
            .create_session(&thread(), "risky job", 0)
            .unwrap();
        let pending = supervisor.request_decision(
            crate::decision::NewDecision::tool(&id, "bash", crate::decision::RiskTier::High)
                .with_args("rm -rf /tmp/x")
                .why("destructive"),
        );
        let answered = supervisor.request_decision(
            crate::decision::NewDecision::tool(&id, "bash", crate::decision::RiskTier::Medium)
                .with_args("make clean")
                .why("bounded"),
        );
        supervisor.decide(&answered, true).expect("answered");
        assert_eq!(supervisor.pending_decisions().len(), 1);

        supervisor.delete_session(&id).expect("deleted");

        assert!(
            supervisor.decision(&pending).is_none(),
            "the unanswerable card left with its session"
        );
        assert!(
            supervisor
                .decision(&answered)
                .is_some_and(|decision| !decision.is_pending()),
            "the audit of an answered gate is kept"
        );
        assert!(supervisor.pending_decisions().is_empty());
    }

    #[test]
    fn deleting_a_session_forgets_its_bookkeeping() {
        // Three caches keyed by ticket id: the prerequisite-card budget and the
        // two output watermarks (line ring and block ring). All are small, but
        // a content-addressed id is re-minted by the same request, so a leftover
        // entry would make the new session skip its prerequisite cards and its
        // first progress stamp.
        let supervisor = supervisor();
        let id = supervisor.create_session(&thread(), "bookkept", 0).unwrap();
        supervisor.dependency_cards.lock().insert(id.clone());
        supervisor
            .output_marks
            .lock()
            .insert(id.clone(), crate::watchdog::OutputMark::default());
        supervisor
            .block_marks
            .lock()
            .insert(id.clone(), crate::watchdog::BlockMark::default());

        supervisor.delete_session(&id).expect("deleted");

        assert!(!supervisor.dependency_cards.lock().contains(&id));
        assert!(!supervisor.output_marks.lock().contains_key(&id));
        assert!(!supervisor.block_marks.lock().contains_key(&id));
    }

    #[test]
    fn an_idle_session_is_deleted_without_a_cancel() {
        // A session nobody is running has nothing to stop. Queueing a cancel
        // anyway would leave the board counting one pending effect for an id
        // that no longer exists.
        let supervisor = supervisor();
        let id = supervisor
            .create_session(&thread(), "never started", 0)
            .unwrap();
        // Drain the create's launch so only the delete's own effects remain.
        let _ = supervisor.next_effect();
        assert!(supervisor.state.lock().queue.iter().next().is_none());

        supervisor.delete_session(&id).expect("deleted");

        assert!(
            supervisor.state.lock().queue.iter().next().is_none(),
            "an idle delete queues nothing"
        );
        assert_eq!(supervisor.view().pending_effects(), 0);
    }

    #[test]
    fn the_same_request_after_a_delete_mints_a_fresh_session_under_the_same_id() {
        // The documented price of a hard delete: ids are content-addressed, so
        // the next identical request is the same id again — a new session with
        // no memory of the deleted one, and one that may publish a row (the
        // delete retired the id, so a plain mint would stay permanently fenced).
        let supervisor = supervisor();
        let table = crate::session::new_table();
        supervisor.set_sessions(std::sync::Arc::clone(&table));
        let id = supervisor.create_session(&thread(), "same job", 0).unwrap();
        assert!(supervisor.assignment_started(&id, false));
        let turn = supervisor.turn_token(&id);
        turn.edit("same job", |row| {
            row.state = crate::session::SessionState::Running
        });
        supervisor.delete_session(&id).expect("deleted");
        assert!(supervisor.session_rows().is_empty());

        let again = supervisor
            .create_session(&thread(), "same job", 0)
            .expect("minted again");
        assert_eq!(
            again, id,
            "content-addressed: the same request, the same id"
        );
        // The new session starts from nothing: no card, no assignment history.
        let session = supervisor.session(&again).expect("listed again");
        assert!(session.card.is_none(), "the deleted session's card is gone");
        assert_eq!(session.lifecycle, SessionLifecycle::Idle);
        assert!(supervisor.assignment_started(&again, false));

        // Its turn can publish a row: the delete's retirement did not outlive
        // the id being minted again.
        let fresh = supervisor.turn_token(&again);
        fresh.edit("same job", |row| {
            row.state = crate::session::SessionState::Running
        });
        assert_eq!(
            supervisor.session_rows().len(),
            1,
            "the new session's turn owns a row"
        );
        // The deleted session's old turn is still fenced out of it.
        turn.edit("", |row| row.state = crate::session::SessionState::Waiting);
        assert_eq!(
            supervisor.session_rows()[0].state,
            crate::session::SessionState::Running
        );
    }
}
