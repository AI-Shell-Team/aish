use serde::{Deserialize, Serialize};
use std::time::Duration;

use aish_core::{OutputBlock, WorkerBlocks, WorkerOutput};

use crate::domain::Trigger;
use crate::TimerSpec;

/// Protocol version; a client against a mismatched daemon is refused early.
///
/// Bumped to 2 when `Delegate` started answering a structured handoff
/// (`decision` + `created` + `effect` + `tickets`) instead of a bare decision
/// string: the old payload cannot express "accepted, but nothing was queued",
/// so a client must never silently talk to a daemon that still sends it.
pub const PROTOCOL_VERSION: u32 = 2;

/// How long one request may take before the client gives up on it.
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Output tail lines carried per ticket in a View response.
pub const OUTPUT_TAIL_PER_TICKET: usize = 60;
/// Cap on total output tail lines across all rows in one View response.
pub const OUTPUT_TAIL_TOTAL: usize = 200;

/// Structured blocks carried per ticket in a View response.
///
/// Smaller than the ticket's own ring ([`aish_core::WORKER_BLOCK_LINES`]) for
/// the same reason the line tail is: a View is a glance, and the whole
/// transcript is available from the ring when somebody opens the detail.
pub const BLOCKS_PER_TICKET: usize = 120;

/// Cap on total blocks across all rows in one View response.
pub const BLOCKS_TOTAL: usize = 400;

// --- wire protocol -----------------------------------------------------------

/// One request line. `id` must be echoed by the response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", content = "args")]
pub enum Request {
    /// Handshake: check the daemon is there and speaks the same protocol.
    Ping,
    /// Submit a task trigger (content-addressed; duplicates are no-ops).
    Delegate { trigger: Trigger },
    /// Accept an already validated dependency graph atomically.
    AcceptPlan {
        thread: crate::domain::ThreadKey,
        goal: String,
        steps: Vec<crate::plan::PlanStep>,
    },
    /// Answer a worker's question.
    Answer { ticket: String, text: String },
    /// Send a worker that is still listening another message.
    ///
    /// Separate from [`Self::Answer`] because the two reach different things:
    /// an answer resumes a turn parked on a question, while this starts another
    /// turn in a session whose worker answered and stayed up. The reply says
    /// whether a worker took it — a follow-up that reached nobody must not be
    /// reported as delivered.
    Converse { ticket: String, text: String },
    /// Send the worker a message without an open question.
    Say { ticket: String, text: String },
    /// Retry a failed ticket.
    Retry { ticket: String },
    /// Accept finished work: end the ticket as reviewed.
    Accept { ticket: String },
    /// Stop a ticket.
    Stop { ticket: String },
    /// Start an independent session for `goal` in `thread`.
    ///
    /// A session *is* a ticket with a stable id (`crate::hub`), so this is a
    /// create with an explicit mandate rather than a trigger: a planner step
    /// has already been authorized by the person's request that produced it.
    CreateSession {
        thread: crate::domain::ThreadKey,
        goal: String,
        #[serde(default)]
        priority: u8,
    },
    /// Bring a session back with its result card as the next turn's input.
    ResumeSession { session: String },
    /// Stop a session's worker but leave it resumable.
    StopSession { session: String },
    /// Remove a session for good: cancel its turn, drop the ticket and its
    /// durable rows, leave no tombstone.
    ///
    /// Separate from [`Self::StopSession`] because the two are not degrees of
    /// one thing: a stop is undone by a resume, while a delete cannot be undone
    /// and frees the content-addressed id for the next identical request. The
    /// supervisor cancels a running turn before it removes anything, so a
    /// worker in flight cannot write into a row that no longer exists.
    DeleteSession { session: String },
    /// Read every session.
    Sessions,
    /// Answer an approval question: approve or deny it, and say how long the
    /// answer stands. `scope` defaulted so a client written before scopes
    /// existed still answers for one call.
    Decide {
        decision: String,
        approve: bool,
        #[serde(default)]
        scope: crate::decision::ApprovalScope,
    },
    /// Propose a monitor: raises a card and installs nothing until it is
    /// approved. The spec is validated on arrival, so a malformed proposal is a
    /// refusal rather than a card that fails when answered.
    ProposeWatch {
        spec: crate::watch::WatchSpec,
        #[serde(default)]
        why: String,
    },
    /// Remove a monitor by id.
    RemoveWatch { watch: String },
    /// Switch the exploration plugin on or off for this daemon's lifetime.
    ///
    /// A runtime switch, not a config edit: it can only narrow what the file
    /// allows, so `true` against a configured `false` is refused rather than
    /// silently overriding the person's file. The durable switch is
    /// `supervisor.explore.enabled`.
    Explore { enabled: bool },
    /// Record one shell command outcome, for the `cmdfail` watch. The shell is
    /// the only thing that sees the person's commands, so the rate has to come
    /// over the wire rather than from whatever the daemon happens to run.
    RecordCommand { ok: bool },
    /// Record the person's reaction to one proactive signal: `useful`,
    /// `not_useful`, `not_now`, `mute_category` or `unmute_category`.
    ProactiveFeedback { signal: String, kind: String },
    /// Debug/test entry point: inject one normalized proactive signal through
    /// the same gate as production signals. The daemon still applies all
    /// policy limits and approval rules.
    SimulateProactiveSignal {
        signal: crate::proactive::ProactiveSignal,
    },
    /// Undo an automatic decision within its undo window.
    Undo { auto: String },
    /// Register a periodic task.
    Schedule { timer: TimerSpec },
    /// Remove a periodic task.
    Unschedule { timer_id: String },
    /// Post a line in the supervisor's voice, durably.
    ///
    /// The shell's own notice ring is per-process: a verdict the panel reaches
    /// while reviewing finished work would vanish on restart, and in daemon mode
    /// the shell holds no supervisor state to post it with. `ticket` empty means
    /// a board-level line (`note_board`), otherwise a line about that ticket
    /// (`note_ticket`).
    Note {
        #[serde(default)]
        ticket: String,
        text: String,
    },
    /// The whole panel state.
    View,
    /// Drain, persist and exit.
    Shutdown,
}

/// One response line, `id` echoed from the request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub id: String,
    #[serde(flatten)]
    pub body: ResponseBody,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "ok")]
pub enum ResponseBody {
    /// The request succeeded.
    Yes {
        #[serde(default)]
        payload: serde_json::Value,
    },
    /// The request failed; `error` says why.
    No { error: String },
}

impl ResponseBody {
    pub fn yes(payload: serde_json::Value) -> Self {
        ResponseBody::Yes { payload }
    }
    pub fn no(error: impl Into<String>) -> Self {
        ResponseBody::No {
            error: error.into(),
        }
    }
}

/// Encode one request line.
pub fn encode_request(id: &str, request: &Request) -> Result<String, String> {
    let mut line = serde_json::to_string(request).map_err(|e| e.to_string())?;
    // The id travels outside the tagged enum so decode cannot confuse it with
    // an op name.
    line.push('\n');
    let mut envelope = serde_json::json!({ "id": id });
    envelope["req"] =
        serde_json::from_str::<serde_json::Value>(&line).map_err(|e| e.to_string())?;
    let mut out = serde_json::to_string(&envelope).map_err(|e| e.to_string())?;
    out.push('\n');
    Ok(out)
}

/// Decode one request line.
pub fn decode_request(line: &str) -> Result<(String, Request), String> {
    let value: serde_json::Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    let id = value
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or("request missing id")?
        .to_string();
    let req = value.get("req").ok_or("request missing req")?;
    let request: Request = serde_json::from_value(req.clone()).map_err(|e| e.to_string())?;
    Ok((id, request))
}

/// Encode one response line.
pub fn encode_response(id: &str, body: ResponseBody) -> Result<String, String> {
    let response = Response {
        id: id.to_string(),
        body,
    };
    let mut out = serde_json::to_string(&response).map_err(|e| e.to_string())?;
    out.push('\n');
    Ok(out)
}

/// Decode one response line.
pub fn decode_response(line: &str) -> Result<Response, String> {
    serde_json::from_str(line).map_err(|e| e.to_string())
}

/// The `View` projection as wire data. Built by hand rather than deriving
/// Serialize on the crate types: `Stage`/`TicketRow` live in a crate that
/// does not depend on serde, and the panel only needs flat fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ViewWire {
    pub rows: Vec<TicketRowWire>,
    pub pending_effects: usize,
    pub waiting_count: usize,
    pub open_count: usize,
    pub summary: String,
    /// Approval questions, oldest first. Defaulted for clients older than the
    /// field, which simply show no cards.
    #[serde(default)]
    pub decisions: Vec<DecisionWire>,
    /// Automatic approvals and denials, newest last, kept to the panel's cap.
    #[serde(default)]
    pub auto: Vec<AutoWire>,
    /// Scheduled future work: the timers a person registered, soonest first.
    ///
    /// Separate from [`Self::auto`] because they answer different questions —
    /// "what did the supervisor decide" versus "what will run next" — and the
    /// AUTO column shows both under their own sub-headings. Defaulted for
    /// clients older than the field, which then show only the verdicts.
    #[serde(default)]
    pub schedule: Vec<ScheduleWire>,
    /// Live worker sessions, in ticket order.
    #[serde(default)]
    pub sessions: Vec<SessionWire>,
    /// Monitored values, in the sampler's order.
    #[serde(default)]
    pub watch: Vec<WatchWire>,
    /// The supervisor's own lines, oldest first. Defaulted for clients older
    /// than the field, which then show only what the shell itself said.
    #[serde(default)]
    pub notices: Vec<crate::notice::Notice>,
    /// Every session with its durable lifecycle.
    ///
    /// Separate from [`Self::sessions`], which is the live-turn table: a
    /// session that is idle or done has no live row, and SESSIONS must still
    /// list it. This is the projection a create/query/resume/stop UI reads, and
    /// it comes in the same response so a caller needs one round trip per
    /// frame.
    #[serde(default)]
    pub hub: Vec<crate::hub::HubSession>,
    /// The exploration plugin's own state: whether it is on, what it has asked,
    /// and when it may ask again. Defaulted for clients older than the field.
    ///
    /// Read-only projection: the cards this plugin raises live in
    /// [`Self::decisions`] like every other card, and nothing here can install a
    /// monitor. A monitor exists only after a person answers a card.
    #[serde(default)]
    pub explore: ExploreWire,
    /// Read-only proactive-plane summary and recent audit rows. Defaulted so
    /// older clients simply do not show it.
    #[serde(default)]
    pub proactive: ProactiveWire,
    /// The worker ladder this daemon can dispatch on, in escalation order
    /// (`claude, omp, aish-exec, aish`).
    ///
    /// Carried over the wire because the daemon is the process that dispatches:
    /// in the default `supervisor.mode: auto` the shell has no ladder of its
    /// own, and a panel that drew the title bar from a probe it never took could
    /// only ever show an empty one. The string is
    /// [`EscalatingExecutor::backend_chain`](crate::escalate::EscalatingExecutor::backend_chain),
    /// which names only rungs a ticket would really reach, so the header cannot
    /// promise a worker the dispatcher would refuse.
    ///
    /// Empty for clients that predate the field, and for clients that fill the
    /// projection themselves (a test, a scripted harness).
    #[serde(default)]
    pub backends: String,
}

/// The proactive plane, as the board and slow judge read it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProactiveWire {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub categories_enabled: Vec<String>,
    #[serde(default)]
    pub pending_slow: usize,
    #[serde(default)]
    pub pending_digest: usize,
    #[serde(default)]
    pub followups: usize,
    #[serde(default)]
    pub feedback: usize,
    #[serde(default)]
    pub muted_categories: Vec<String>,
    /// Bounded recent proactive audit rows, oldest first.
    #[serde(default)]
    pub recent_log: Vec<crate::proactive::ProactiveLogEntry>,
    /// Grouped per-signal history, oldest signal update first.
    #[serde(default)]
    pub timeline: Vec<crate::proactive::ProactiveTimelineEntry>,
}

impl ProactiveWire {
    /// Project the supervisor's live proactive state into the wire shape.
    pub fn from_supervisor(supervisor: &crate::Supervisor) -> Self {
        let policy = supervisor.proactive_policy();
        let state = supervisor.proactive_state();
        let mut recent_log = supervisor.proactive_log();
        let timeline = crate::proactive::timeline_from_log(&recent_log, 10);
        let keep = 10usize;
        if recent_log.len() > keep {
            recent_log.drain(..recent_log.len() - keep);
        }
        Self {
            mode: policy.mode.as_str().to_string(),
            categories_enabled: policy
                .categories
                .iter()
                .filter(|(_, category)| category.enabled)
                .map(|(category, _)| category.as_str().to_string())
                .collect(),
            pending_slow: state.pending_slow.len(),
            pending_digest: state.pending_digest.len(),
            followups: state.followups.len(),
            feedback: state.feedback.len(),
            muted_categories: state
                .muted_categories
                .iter()
                .map(|category| category.as_str().to_string())
                .collect(),
            recent_log,
            timeline,
        }
    }
}

/// The exploration plugin, as the panel reads it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ExploreWire {
    /// Whether new proposals are allowed right now.
    #[serde(default)]
    pub enabled: bool,
    /// How many monitors the plugin has proposed, in total.
    #[serde(default)]
    pub proposals: usize,
    /// How many lines the person has turned down.
    #[serde(default)]
    pub refusals: usize,
    /// Unix seconds of the most recent proposal (`0` for none).
    #[serde(default)]
    pub last_at: u64,
}

impl ExploreWire {
    /// The wire form of the memory plus the policy governing it.
    pub fn new(
        memory: &crate::explore::ExploreMemory,
        policy: &crate::explore::ExplorePolicy,
    ) -> Self {
        Self {
            enabled: policy.enabled,
            proposals: memory.proposals.len(),
            refusals: memory.refusals.len(),
            last_at: memory.last_at,
        }
    }
}

/// One approval card, as the panel shows it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DecisionWire {
    pub id: String,
    /// `dangerous_tool` or `proposed_watch`.
    pub kind: String,
    pub ticket: String,
    pub tool: String,
    pub args_summary: String,
    /// `low`, `medium` or `high`.
    pub risk: String,
    pub why: String,
    /// `pending`, `approved` or `denied`.
    pub state: String,
    pub at: u64,
    /// The monitor a `proposed_watch` card asks about, so the card can show the
    /// condition and its threshold instead of parsing them back out of `tool`.
    #[serde(default)]
    pub watch: Option<crate::watch::WatchSpec>,
    /// The action a `proactive_action` card would perform on approval.
    #[serde(default)]
    pub action: Option<crate::proactive::ProactiveAction>,
    /// True when this card requires a one-shot human decision and must not
    /// create a reusable ticket grant.
    #[serde(default)]
    pub requires_explicit_confirmation: bool,
}

impl From<&crate::decision::Decision> for DecisionWire {
    fn from(decision: &crate::decision::Decision) -> Self {
        Self {
            id: decision.id.clone(),
            kind: decision.kind.as_str().to_string(),
            ticket: decision.ticket.clone(),
            tool: decision.tool.clone(),
            args_summary: decision.args_summary.clone(),
            risk: decision.risk.as_str().to_string(),
            why: decision.why.clone(),
            state: decision.state.as_str().to_string(),
            at: decision.at,
            watch: decision.spec.clone(),
            action: decision.action.clone(),
            requires_explicit_confirmation: decision.requires_explicit_confirmation,
        }
    }
}

/// One automatic decision row.
///
/// `undoable` is computed by the daemon against its own clock: the panel cannot
/// decide it from `at` alone, because the undo window closes on the daemon's
/// time, not the client's.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AutoWire {
    pub id: String,
    pub ticket: String,
    pub tool: String,
    pub args_summary: String,
    pub risk: String,
    /// `approved` or `denied`.
    pub state: String,
    pub why: String,
    pub at: u64,
    /// Whether `u` still has something to undo for this row.
    pub undoable: bool,
}

/// One scheduled task, as the AUTO column shows it.
///
/// A timer is *future work*, not a verdict: it says what will fire, how often,
/// and when next — the three things a person needs to decide whether to leave
/// it alone. `due_in` is computed against the daemon's clock for the same
/// reason `AutoWire::undoable` is: the client's clock may be a different one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduleWire {
    pub id: String,
    /// The task text as registered.
    pub task: String,
    /// `command` or `goal`.
    pub kind: String,
    /// The period as a person reads it (`30m`).
    pub period: String,
    /// Seconds until the next fire; `0` when it is due now.
    pub due_in: u64,
    /// The session the fired ticket belongs to, as a display label.
    pub thread: String,
    /// Whether this fires once and is then gone. Defaulted so a client older
    /// than the field reads every row as the periodic timer it was.
    #[serde(default)]
    pub once: bool,
    /// How many times this timer has run. Defaulted for older clients.
    #[serde(default)]
    pub runs: usize,
    /// The detail of the most recent run, or empty when it never ran.
    /// Defaulted for older clients.
    #[serde(default)]
    pub last_run: String,
}

/// One live session row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionWire {
    pub ticket: String,
    pub worker: String,
    pub task: String,
    /// `running`, `waiting` or `idle`.
    ///
    /// Kept as the live-turn state the panel already paints; the durable
    /// lifecycle is [`Self::lifecycle`]. They answer different questions — "is
    /// a turn running right now" versus "where is this session in its life" —
    /// and a session with no live row has no turn state at all, so collapsing
    /// them would lose one of the two.
    pub state: String,
    /// The durable lifecycle: `running` / `waiting` / `idle` / `done` /
    /// `failed` ([`crate::hub::SessionLifecycle`]).
    #[serde(default)]
    pub lifecycle: String,
    /// One line of the session's result card, or empty when no turn has
    /// finished. Bounded to half the card budget, so a list row never repeats
    /// a whole card.
    #[serde(default)]
    pub card: String,
    pub ctx_percent: u8,
    /// The approval the session is parked on, one line. Defaulted for clients
    /// older than the field.
    #[serde(default)]
    pub approval: Option<String>,
    /// How many handoffs this ticket has already spent. A count, not the
    /// handoff text: that summary belongs to the supervisor and the successor
    /// session, and the board only needs to know the relay happened.
    #[serde(default)]
    pub relays: u8,
    pub tools: Vec<ToolCallWire>,
    /// The files this session created or changed, in order.
    ///
    /// Defaulted so a client older than the field still parses, and so a daemon
    /// older than it simply sends none.
    #[serde(default)]
    pub artifacts: Vec<String>,
}

/// One tool call a session made.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCallWire {
    pub name: String,
    /// One line of arguments, as the SESSIONS row shows it. Defaulted for
    /// clients older than the field, which then show the name alone.
    #[serde(default)]
    pub target: String,
    /// `None` while the call is still running.
    #[serde(default)]
    pub ok: Option<bool>,
    pub at: u64,
}

impl From<&crate::session::SessionRow> for SessionWire {
    fn from(row: &crate::session::SessionRow) -> Self {
        Self {
            ticket: row.ticket.clone(),
            worker: row.worker.clone(),
            task: row.task.clone(),
            state: row.state.as_str().to_string(),
            // Filled by `ViewWire::with_live`, which has the ticket set; a bare
            // row cannot answer "where is this session in its life".
            lifecycle: String::new(),
            card: String::new(),
            ctx_percent: row.ctx_percent,
            approval: row.approval.clone(),
            relays: row.relays,
            tools: row
                .tools
                .iter()
                .map(|call| ToolCallWire {
                    name: call.name.clone(),
                    target: call.target.clone(),
                    ok: call.ok,
                    at: call.at,
                })
                .collect(),
            artifacts: row.artifacts.clone(),
        }
    }
}

/// One monitored value row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WatchWire {
    pub id: String,
    pub name: String,
    pub value: f64,
    pub unit: String,
    pub limit: f64,
    pub above_is_bad: bool,
    pub history: Vec<f64>,
    pub at: u64,
    /// Whether the latest sample is past the threshold.
    pub bad: bool,
    /// `default`, `user` or `proposed`. Defaulted for clients older than the
    /// field, which then read every row as a machine signal.
    #[serde(default)]
    pub origin: String,
    /// What the watch measures. Defaulted so a row written before the field
    /// existed decodes as the disk signal; an unknown kind is a decode error
    /// rather than a silently-wrong reading, because the set is closed.
    #[serde(default)]
    pub kind: crate::watch::WatchKind,
    /// What the supervisor did about the last breach, empty when nothing was
    /// done. Defaulted for clients older than the field.
    #[serde(default)]
    pub note: String,
    /// Whether the sampler has ever read it, i.e. the pane shows `--`.
    #[serde(default)]
    pub pending: bool,
    /// The value already rendered with its unit (`71%`, `--`), so every client
    /// formats a watch the same way.
    #[serde(default)]
    pub display: String,
    /// The latest custom probe failed or timed out; `value` stays finite.
    #[serde(default)]
    pub failed: bool,
    /// Custom command definition; empty for built-in kinds.
    #[serde(default)]
    pub command: String,
    /// Custom command cadence in seconds; 0 for built-in kinds.
    #[serde(default)]
    pub interval_secs: u64,
    /// Panel ordering weight.
    #[serde(default)]
    pub priority: i32,
}

impl From<&crate::watch::WatchItem> for WatchWire {
    fn from(item: &crate::watch::WatchItem) -> Self {
        Self {
            id: item.id.clone(),
            name: item.name.clone(),
            value: item.value,
            unit: item.unit.clone(),
            limit: item.limit,
            above_is_bad: item.above_is_bad,
            history: item.history.clone(),
            at: item.at,
            bad: item.is_bad(),
            origin: item.origin.as_str().to_string(),
            kind: item.kind,
            note: item.note.clone(),
            pending: item.is_pending(),
            display: item.display_value(),
            failed: item.failed,
            command: item.command.clone(),
            interval_secs: item.interval_secs,
            priority: item.priority,
        }
    }
}

/// Per-ticket output tail carried by the View wire, newest last.
///
/// The output ring lives in the daemon process (the same ring the workers
/// write through the executor), so the panel reads it from the wire instead
/// of whichever process ran a given turn.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TicketRowWire {
    pub id: String,
    pub title: String,
    pub stage: String,
    pub retryable: bool,
    pub detail: String,
    pub question: Option<String>,
    pub thread: String,
    pub worker: String,
    /// The ticket's creating ask, as the detail zone shows it.
    #[serde(default)]
    pub goal: String,
    /// Project directory named by the ticket's history; empty when none.
    #[serde(default)]
    pub workdir: String,
    /// Acceptance contract for this ticket.
    #[serde(default)]
    pub acceptance: Vec<String>,
    /// Bounded full result text consumed by the reviewer.
    #[serde(default)]
    pub review_body: String,
    /// Dispatch urgency, so the board can show why one card outranks another.
    /// Defaulted for clients older than the field.
    #[serde(default)]
    pub priority: u8,
    /// Unix seconds the ticket started; the detail zone's 耗时 line reads it.
    /// Defaulted for clients older than the field.
    #[serde(default)]
    pub started_at: u64,
    /// The prerequisite that will never deliver, when one holds this ticket.
    #[serde(default)]
    pub blocked_by: String,
    /// Whether a prerequisite (not this ticket's own work) is what holds it.
    ///
    /// Defaulted to `false` for clients older than the field: an unknown row is
    /// treated as its own work, which keeps the reviewer's behaviour unchanged
    /// against an old daemon instead of silently skipping real finished cards.
    #[serde(default)]
    pub dependency_held: bool,
    /// The prerequisites still in flight, in declaration order. Defaulted for
    /// clients older than the field, which show no dependency arrow.
    #[serde(default)]
    pub waiting_on: Vec<String>,
    /// Recent worker output lines (tail of the shared ring); empty when the
    /// ticket has produced no output yet.
    #[serde(default)]
    pub output_tail: Vec<String>,
    /// Recent structured blocks (tail of the shared block ring), oldest first.
    ///
    /// The twin of [`Self::output_tail`] for the inspector's transcript. An
    /// older daemon omits the field and an older client ignores it, so the two
    /// stay compatible in both directions.
    #[serde(default)]
    pub blocks_tail: Vec<OutputBlock>,
}

impl ViewWire {
    pub fn from(view: &crate::View) -> Self {
        Self::from_with_output(view, &Default::default(), &Default::default())
    }

    /// Build the wire projection with output tails read from the shared ring.
    ///
    /// Each row carries up to [`OUTPUT_TAIL_PER_TICKET`] lines; the total is
    /// capped at [`OUTPUT_TAIL_TOTAL`] lines across rows so a View response
    /// stays small even with many active tickets. `blocks` is the structured
    /// twin, capped independently by [`BLOCKS_PER_TICKET`]/[`BLOCKS_TOTAL`].
    pub fn from_with_output(
        view: &crate::View,
        output: &WorkerOutput,
        blocks: &WorkerBlocks,
    ) -> Self {
        let mut total = 0usize;
        let mut block_total = 0usize;
        let rows = view
            .rows()
            .iter()
            .map(|row| {
                let mut wire = TicketRowWire::from(row);
                if total < OUTPUT_TAIL_TOTAL {
                    let guard = output.lock();
                    let budget = (OUTPUT_TAIL_PER_TICKET).min(OUTPUT_TAIL_TOTAL - total);
                    if let Some(ring) = guard.get(&row.id) {
                        let skip = ring.len().saturating_sub(budget);
                        let lines: Vec<String> = ring.iter().skip(skip).cloned().collect();
                        total += lines.len();
                        wire.output_tail = lines;
                    }
                }
                if block_total < BLOCKS_TOTAL {
                    let guard = blocks.lock();
                    let budget = (BLOCKS_PER_TICKET).min(BLOCKS_TOTAL - block_total);
                    if let Some(ring) = guard.get(&row.id) {
                        let skip = ring.len().saturating_sub(budget);
                        let tail: Vec<OutputBlock> = ring.iter().skip(skip).cloned().collect();
                        block_total += tail.len();
                        wire.blocks_tail = tail;
                    }
                }
                wire
            })
            .collect();
        Self {
            rows,
            pending_effects: view.pending_effects(),
            waiting_count: view.waiting_count(),
            open_count: view.open_count(),
            summary: view.summary(),
            ..Self::default()
        }
    }

    /// Attach the live halves of the board: approval cards, automatic decisions,
    /// worker sessions and monitored values.
    ///
    /// Split from the ticket projection because they come from different places
    /// — decisions and watch values live in the supervisor's state, sessions in
    /// the table its executors write — and a caller that only wants the ticket
    /// rows (a test, a client written before the fields existed) keeps working
    /// with an empty tail.
    pub fn with_live(mut self, supervisor: &crate::Supervisor, now: u64) -> Self {
        // The AUTO column holds verdicts already reached, not open questions:
        // a pending item is somebody's to answer, so it belongs to CHAT.
        let (auto, human): (Vec<_>, Vec<_>) = supervisor
            .decisions()
            .into_iter()
            .partition(|decision| is_auto_decision(decision) && !decision.is_pending());
        self.decisions = human.iter().map(DecisionWire::from).collect();
        // The panel shows the most recent automatic decisions and no more: a
        // daemon that has been up for days accumulates thousands of them, and
        // the columns are fixed-height anyway.
        let start = auto.len().saturating_sub(crate::AUTO_KEEP);
        self.auto = auto[start..]
            .iter()
            .map(|decision| AutoWire {
                id: decision.id.clone(),
                ticket: decision.ticket.clone(),
                tool: decision.tool.clone(),
                args_summary: decision.args_summary.clone(),
                risk: decision.risk.as_str().to_string(),
                state: decision.state.as_str().to_string(),
                why: decision.why.clone(),
                at: decision.at,
                undoable: supervisor.auto_undoable(&decision.id, now),
            })
            .collect();
        // The live table says what each running worker is doing; the ticket set
        // says where the session is in its life. Both are needed, and a session
        // that has no live row (an idle or ended one) must still be listed —
        // otherwise it would vanish from the board the moment its worker
        // stopped.
        let overview: std::collections::HashMap<String, crate::hub::HubSession> = supervisor
            .sessions_overview()
            .into_iter()
            .map(|session| (session.id.clone(), session))
            .collect();
        let mut rows: Vec<SessionWire> = crate::session::snapshot(&supervisor.sessions())
            .iter()
            .map(|row| {
                let mut wire = SessionWire::from(row);
                if let Some(session) = overview.get(&row.ticket) {
                    wire.lifecycle = session.lifecycle.as_str().to_string();
                    wire.card = session.summary_line();
                }
                wire
            })
            .collect();
        // Sessions with no live row are appended in ticket order: an idle or
        // ended session a person can still select, resume or read.
        for session in supervisor.sessions_overview() {
            if rows.iter().any(|row| row.ticket == session.id) {
                continue;
            }
            rows.push(SessionWire {
                ticket: session.id.clone(),
                worker: session.worker.clone(),
                task: session.title.clone(),
                state: crate::session::SessionState::Idle.as_str().to_string(),
                lifecycle: session.lifecycle.as_str().to_string(),
                card: session.summary_line(),
                ctx_percent: session.ctx_percent,
                approval: None,
                relays: session.relays,
                tools: Vec::new(),
                // A session with no live row still produced what it produced:
                // the hub keeps the card, and the artifacts belong with it.
                artifacts: Vec::new(),
            });
        }
        self.sessions = rows;
        self.watch = supervisor.watch().iter().map(WatchWire::from).collect();
        // Future work, soonest first. `due_in` is measured on the daemon's
        // clock: the panel's machine may be a different one, and a row that
        // said "in 3s" against the wrong clock would be a lie the person
        // cannot check.
        self.schedule = supervisor
            .scheduled()
            .into_iter()
            .map(|timer| {
                let runs = supervisor.timer_runs(&timer.id);
                ScheduleWire {
                    id: timer.id.clone(),
                    task: timer.task.clone(),
                    kind: timer.kind.as_str().to_string(),
                    period: timer.period_label(),
                    due_in: timer.next_due.saturating_sub(now),
                    thread: timer.thread.clone(),
                    once: timer.once,
                    runs: supervisor.timer_run_count(&timer.id),
                    last_run: runs
                        .last()
                        .map(|run| run.detail.clone())
                        .unwrap_or_default(),
                }
            })
            .collect();
        self.hub = supervisor.sessions_overview();
        // The supervisor's lines travel with the projection: in daemon mode
        // CHAT has no other source, so leaving them here would mean the panel
        // shows a conversation with only the person's half in it.
        self.notices = supervisor.notices();
        self
    }
}

/// Whether a decision was reached by the risk policy rather than by a person.
///
/// Auto decisions are marked by their id prefix (the panel needs the real tool
/// name in `tool`, so that field cannot double as the marker); `tool == "auto"`
/// is accepted as well so a decision recorded by an older caller still lands in
/// the automatic column instead of appearing as an unanswered card.
pub fn is_auto_decision(decision: &crate::decision::Decision) -> bool {
    if decision.id.starts_with(crate::AUTO_UNDO_PREFIX) {
        return false;
    }
    decision.id.starts_with(crate::AUTO_ID_PREFIX) || decision.tool == "auto"
}

impl From<&crate::TicketRow> for TicketRowWire {
    fn from(row: &crate::TicketRow) -> Self {
        Self {
            id: row.id.clone(),
            title: row.title.clone(),
            stage: format!("{:?}", row.stage),
            retryable: row.retryable,
            detail: row.detail.clone(),
            question: row.question.clone(),
            thread: row.thread.clone(),
            worker: row.worker.clone(),
            goal: row.goal.clone(),
            workdir: row.workdir.clone(),
            acceptance: row.acceptance.clone(),
            review_body: row.review_body.clone(),
            priority: row.priority,
            started_at: row.started_at,
            blocked_by: row.blocked_by.clone(),
            dependency_held: row.dependency_held,
            waiting_on: row.waiting_on.clone(),
            output_tail: Vec::new(),
            blocks_tail: Vec::new(),
        }
    }
}
