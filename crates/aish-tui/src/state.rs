//! The console's state machine: everything a frame paints, plus the selection,
//! scroll and overlay state the layout reads.
//!
//! Split from the layout (`view.rs`): the state owns *what is on screen*, the
//! layout owns *where*. The state never touches a `Screen` and the layout never
//! mutates the state; the frame loop is the only thing that connects them
//! (the board layout).
//!
//! Selection is anchored on ids, never row indexes: every snapshot can reorder
//! the side stack and drop cards out of the timeline, so an index would make a
//! cursor drift onto an unrelated row. Two anchors exist — `card_sel` inside
//! CHAT (only ever a pending card, §2.2) and `side_sel` inside SIDE (§3).

/// Who said a line in the CHAT timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Who {
    /// The person.
    #[default]
    You,
    /// The supervisor.
    Sup,
}

impl Who {
    /// The speaker column's label.
    pub fn label(self) -> &'static str {
        match self {
            Who::You => "you",
            Who::Sup => "sup",
        }
    }
}

/// Which approval a card asks for (§2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CardKind {
    /// A worker wants to run a risky tool.
    #[default]
    DangerousTool,
    /// The supervisor proposes a new watch item.
    ProposedWatch,
    /// The supervisor proposes a proactive action (open work, notify, ...).
    Proactive,
}

impl CardKind {
    /// The card's headline glyph.
    pub fn headline(self) -> &'static str {
        match self {
            CardKind::DangerousTool => "◆",
            CardKind::ProposedWatch => "◇",
            CardKind::Proactive => "◇",
        }
    }
}

/// Where a card stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CardState {
    /// Waiting for the person.
    #[default]
    Pending,
    /// The person answered and the panel is waiting for the shell to report it.
    ///
    /// A panel-owned state, never produced by the shell: `y`/`n` adopts the
    /// decision locally so a second press inside the 500 ms slow tick cannot
    /// answer the same card twice. The next snapshot replaces the card with its
    /// `Approved`/`Denied` verdict, and this state disappears with it.
    Submitted,
    /// Approved (a watch proposal: enabled).
    Approved,
    /// Denied (a watch proposal: ignored).
    Denied,
}

impl CardState {
    /// Whether the card still wants an answer.
    pub fn pending(self) -> bool {
        matches!(self, CardState::Pending)
    }

    /// Whether the person has answered, whatever the shell has reported back.
    pub fn answered(self) -> bool {
        !self.pending()
    }

    /// The verb the third row prints once decided.
    pub fn verdict(self, kind: CardKind) -> String {
        let key = match (kind, self) {
            (CardKind::DangerousTool, CardState::Approved) => "shell.board.card_verdict_approved",
            (CardKind::DangerousTool, CardState::Denied) => "shell.board.card_verdict_denied",
            (CardKind::ProposedWatch, CardState::Approved) => "shell.board.card_verdict_enabled",
            (CardKind::ProposedWatch, CardState::Denied) => "shell.board.card_verdict_ignored",
            (CardKind::Proactive, CardState::Approved) => "shell.board.card_verdict_approved",
            (CardKind::Proactive, CardState::Denied) => "shell.board.card_verdict_ignored",
            // `Submitted` is panel-owned: the shell has not reported a verdict
            // yet, so the row must not claim one.
            (_, CardState::Pending | CardState::Submitted) => return String::new(),
        };
        aish_i18n::t(key)
    }
}

/// One approval card in the CHAT timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionCard {
    /// Stable id: the key `decide()` takes and the selection anchor.
    pub id: String,
    /// What kind of approval this is.
    pub kind: CardKind,
    /// The session that asked (`s2`), or empty for a supervisor proposal.
    pub ticket: String,
    /// Risk label: `LOW`, `MED`, `HIGH`, or empty for a watch proposal.
    pub risk: String,
    /// The action or condition, one line.
    pub what: String,
    /// The justification (`为什么：…` / `依据：…`), already worded by the shell.
    pub why: String,
    /// Whether it is still pending.
    pub state: CardState,
    /// `HH:MM` of arrival.
    pub at: String,
    /// The proactive signal this card came from, when it is a proactive card.
    ///
    /// `None` for ordinary approval and watch-proposal cards, and for a
    /// proactive card whose originating signal could not be resolved.
    pub proactive_signal: Option<String>,
}

impl DecisionCard {
    /// The headline row: `◆ s2 HIGH  <what>` / `◇ watch?  <what>`.
    pub fn headline(&self) -> String {
        match self.kind {
            CardKind::DangerousTool => {
                let who = if self.ticket.is_empty() {
                    "sup"
                } else {
                    self.ticket.as_str()
                };
                let risk = if self.risk.is_empty() {
                    "—"
                } else {
                    self.risk.as_str()
                };
                format!("{} {who} {risk}  {}", self.kind.headline(), self.what)
            }
            CardKind::ProposedWatch => {
                format!("{} watch?  {}", self.kind.headline(), self.what)
            }
            CardKind::Proactive => {
                format!(
                    "{} {}  {}",
                    self.kind.headline(),
                    aish_i18n::t("shell.board.card_proactive_label"),
                    self.what
                )
            }
        }
    }

    /// The third row: the keys while pending, the verdict once decided.
    pub fn keys(&self) -> String {
        let key = match self.kind {
            CardKind::DangerousTool => "shell.board.card_keys_dangerous",
            CardKind::ProposedWatch => "shell.board.card_keys_watch",
            CardKind::Proactive => "shell.board.card_keys_proactive",
        };
        aish_i18n::t(key)
    }
}

/// One entry in the CHAT timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineItem {
    /// A message from the person or the supervisor.
    Message {
        /// Speaker.
        who: Who,
        /// The words.
        text: String,
        /// `HH:MM` of arrival.
        at: String,
    },
    /// An approval card, at the moment it arrived.
    Card(DecisionCard),
}

/// One scheduled task: future work the supervisor will start on its own.
///
/// The AUTO column's first half. A timer is not a verdict — nothing has run
/// yet — so it carries the three facts that decide whether to leave it alone:
/// what will run, how often, and how soon. `due_in` is a countdown, not a
/// clock time, because "23s" answers "is it about to fire" without the reader
/// subtracting two times in their head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleRow {
    /// Stable id, for `unschedule` and selection.
    pub id: String,
    /// The task text as registered, one line.
    pub task: String,
    /// `cmd` or `goal`: a literal command line, or an instruction.
    pub kind: ScheduleKind,
    /// The period as a person reads it (`30m`, `2h`), or the clock time of a
    /// one-shot (`17:00`).
    pub period: String,
    /// Whether this fires once at that clock time instead of repeating.
    pub once: bool,
    /// Seconds until the next fire.
    pub due_in: u64,
    /// The session the fired ticket belongs to (`s2`), empty when unknown.
    pub session: String,
}

impl ScheduleRow {
    /// The countdown as the row prints it: `due` once it is within a tick.
    ///
    /// A `0s` countdown reads as "not running" to anyone glancing at the
    /// board, so the last second says `due` instead — the same word the row
    /// would use if the fire were already in flight.
    pub fn countdown(&self) -> String {
        if self.due_in == 0 {
            "due".to_string()
        } else {
            period_label(self.due_in)
        }
    }
}

/// Seconds as a compact period label (`30s`, `5m`, `2h`, `3d`).
///
/// A local copy of `aish_supervisor::period_label` on purpose: `aish-tui` is a
/// leaf crate (it depends on nothing but crossterm/unicode-width/tracing), and
/// pulling in the supervisor just to format a number would make the console
/// unbuildable without a database. The two must agree, so both are unit
/// tested against the same cases.
fn period_label(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3_599 => format!("{}m", seconds / 60),
        3_600..=86_399 => format!("{}h", seconds / 3_600),
        _ => format!("{}d", seconds / 86_400),
    }
}

/// What a scheduled task's text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScheduleKind {
    /// A literal command line the worker must run verbatim.
    Command,
    /// An instruction the worker interprets. Default: every timer written
    /// before the kinds existed was one of these.
    #[default]
    Goal,
}

impl ScheduleKind {
    /// The one-word label the row prints.
    pub fn label(self) -> &'static str {
        match self {
            ScheduleKind::Command => "cmd",
            ScheduleKind::Goal => "goal",
        }
    }
}

/// One row of the AUTO column: scheduled future work.
///
/// The column used to carry a second half — the supervisor's automatic
/// verdicts — and a heading between them. It is gone: those rows were the
/// decisions the person had already delegated (LOW and MEDIUM are approved
/// without anyone being asked), so the half could never say anything the
/// policy had not been told to do, and the undo window it offered had always
/// expired by the time a row was on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoRow {
    /// A sub-heading, drawn as a rule with its own label.
    Heading(AutoHeading),
    /// A scheduled task.
    Schedule(ScheduleRow),
}

impl AutoRow {
    /// The selection anchor id, or `None` for a heading.
    ///
    /// Headings are not selectable: a cursor that can land on a label has a
    /// position where `u` and `⏎` mean nothing.
    pub fn id(&self) -> Option<&str> {
        match self {
            AutoRow::Heading(_) => None,
            AutoRow::Schedule(row) => Some(&row.id),
        }
    }
}

/// The AUTO column's sub-headings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoHeading {
    /// Future work: the timers a person registered.
    Schedule,
}

impl AutoHeading {
    /// The rule's label.
    pub fn label(self) -> &'static str {
        match self {
            AutoHeading::Schedule => "SCHEDULE",
        }
    }
}

/// Where one agenda item stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgendaState {
    /// Finished.
    Done,
    /// Running now.
    #[default]
    Run,
    /// Waiting, dependency unmet.
    Wait,
    /// Failed.
    Fail,
}

impl AgendaState {
    /// The one-cell glyph.
    pub fn glyph(self) -> char {
        match self {
            AgendaState::Done => '✓',
            AgendaState::Run => '▶',
            AgendaState::Wait => '○',
            AgendaState::Fail => '✗',
        }
    }

    /// The state label.
    pub fn label(self) -> &'static str {
        match self {
            AgendaState::Done => "done",
            AgendaState::Run => "run",
            AgendaState::Wait => "wait",
            AgendaState::Fail => "fail",
        }
    }

    /// Whether the item is over.
    pub fn ended(self) -> bool {
        matches!(self, AgendaState::Done | AgendaState::Fail)
    }
}

/// One agenda row: a task the supervisor scheduled for itself.
#[derive(Debug, Clone, PartialEq)]
pub struct AgendaItem {
    /// Stable id, the selection anchor.
    pub id: String,
    /// The ordinal glyph (`①`, `②`, …), already chosen by the shell.
    pub n: String,
    /// The task title.
    pub title: String,
    /// The session that owns it, empty when unassigned.
    pub session: String,
    /// Lifecycle state.
    pub state: AgendaState,
    /// What it waits on (an ordinal or `s1 结果卡`), empty when nothing.
    pub dep: String,
    /// Dependency is already satisfied: draw `╰→` instead of `←`.
    pub dep_met: bool,
    /// Working progress as the shell sees it, `0.0..=1.0`. `None` draws the
    /// idle cursor instead of a real fill.
    pub progress: Option<f32>,
    /// Dispatch urgency. Zero (nobody ranked it) is never drawn: `[3]` before
    /// the title is how a ranked row explains why it outranks its neighbours.
    pub priority: u8,
}

/// A session's lifecycle, as the console shows it.
///
/// Mirrors `aish_supervisor::hub::SessionLifecycle` one-for-one: the board must
/// be able to show a finished session, or it would simply vanish from SESSIONS
/// and read as "never existed". `active()` draws the line between the two live
/// states and the three settled ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionState {
    /// Working.
    #[default]
    Running,
    /// Parked on a tool approval: the worker is blocked in preflight.
    Waiting,
    /// Parked on a question the worker ended its turn on.
    Answer,
    /// Finished work nobody has accepted yet.
    ///
    /// The three "a person is needed" states are separate because each asks for
    /// a different act: an approval is granted, a question is answered, and a
    /// review is accepted. Reading a `ready` report as an approval wait is what
    /// labelled every finished card `◆ 等审批` on a busy board.
    Review,
    /// A worker answered and is still listening for another message.
    ///
    /// Separate from `Review` because nothing is waiting for a person to act:
    /// the work is not finished, so asking someone to accept it would be wrong.
    /// Separate from `Running` because no turn is running — the next thing that
    /// happens is the person typing.
    Listening,
    /// Alive, no work.
    Idle,
    /// Finished and accepted (or ended by a stop); resumable.
    Done,
    /// Could not finish without a person; resumable because the person decides.
    Failed,
}

impl SessionState {
    /// Whether a worker is doing something right now.
    ///
    /// A settled session keeps its row, but it must not make the board look
    /// busy: the header's spinner, the frame cadence and the "live" count all
    /// read this.
    pub fn active(self) -> bool {
        matches!(
            self,
            SessionState::Running
                | SessionState::Waiting
                | SessionState::Answer
                | SessionState::Review
                // A listening worker is alive and must be stoppable: it has a
                // process behind it, and `x` is how a person ends a
                // conversation they no longer want. Leaving it out made the
                // hub refuse with "already ended" for a worker still running.
                | SessionState::Listening
        )
    }

    /// Whether the session's life is over, one way or another.
    pub fn settled(self) -> bool {
        matches!(self, SessionState::Done | SessionState::Failed)
    }

    /// Whether a person has to act on this row right now.
    ///
    /// The header's "needs you" count and the roster's summary both read it: a
    /// waiting or review row is the board asking something.
    pub fn needs_person(self) -> bool {
        matches!(
            self,
            SessionState::Waiting | SessionState::Answer | SessionState::Review
        )
    }

    /// The label the session column shows when it is not running a tool.
    ///
    /// This is the bare word: use [`SessionState::label_with`] for a row, which
    /// appends *what* is waiting. A `◆ 待验收` with no ticket says only that
    /// somebody owes an acceptance, not which finished work owes it.
    pub fn label(self) -> &'static str {
        match self {
            SessionState::Running => "running",
            SessionState::Waiting => "◆ 等审批",
            SessionState::Answer => "◆ 等回答",
            SessionState::Review => "◆ 待验收",
            // English like the other bare states (`running`, `idle`, `done`):
            // this one is new and has no established Chinese wording to match.
            SessionState::Listening => "listening",
            SessionState::Idle => "idle",
            SessionState::Done => "done",
            SessionState::Failed => "failed",
        }
    }

    /// The label a row shows, naming what it waits on: the parked tool, the
    /// question, or the ticket awaiting acceptance.
    ///
    /// One helper for all three "a person is needed" labels so the column, the
    /// hub's inspector and the shell's own wording cannot drift apart. The
    /// glyph stays first, which is what makes the column scannable without
    /// colour and what the glyph assertions test.
    pub fn label_with(self, what: &str) -> String {
        let what = what.trim();
        if what.is_empty() {
            self.label().to_string()
        } else {
            format!("{} · {what}", self.label())
        }
    }
}

/// One tool call a session made, as the second session row lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallRow {
    /// Tool name.
    pub name: String,
    /// `None` while running, `Some(ok)` once finished.
    pub ok: Option<bool>,
    /// `HH:MM` of the start.
    pub at: String,
}

/// The bounded result of the last finished turn, shown in the hub inspector.
///
/// The result card is the durable record of what a worker handed back; the
/// transcript ring may have rotated it away or never carried the closing prose
/// for an external agent. Keeping the card on the inspector row makes the full
/// report, its acceptance criteria and its artifacts reachable from the screen
/// a person actually opens for a finished session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionResult {
    /// The worker's bounded closing report.
    pub body: String,
    /// Acceptance criteria the report is judged against.
    pub acceptance: Vec<String>,
    /// Paths the worker's tools created or changed.
    pub artifacts: Vec<String>,
}

/// One session in the SESSIONS section.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRow {
    /// Session id (`s1`), the selection anchor.
    pub id: String,
    /// Backend name (`aish`, `claude`, …).
    pub backend: String,
    /// The agenda item it is working on, already abbreviated.
    pub task: String,
    /// Lifecycle.
    pub state: SessionState,
    /// Context window usage, `0.0..=1.0`.
    pub ctx_percent: f32,
    /// The latest tool calls, oldest first; at most three are drawn.
    pub tools: Vec<ToolCallRow>,
    /// The running tool's name, empty when no tool is in flight.
    pub tool: String,
    /// How long an idle session has been idle, already formatted (`4m`).
    pub idle: String,
}

impl SessionRow {
    /// The label this row prints for its lifecycle, naming what is waiting.
    ///
    /// A bare `◆ 待验收` says somebody owes an acceptance but not which work
    /// owes it, so a review row carries the work it is about — the agenda item
    /// it ran, which is what the person recognises. The ticket id would name
    /// the row, not the job: `tk-plan-3f2a…` does not tell anyone what to
    /// accept. One helper for all three "a person is needed" labels, so the
    /// column and the hub's inspector cannot drift apart.
    pub fn state_label(&self) -> String {
        match self.state {
            SessionState::Waiting | SessionState::Answer => self.state.label_with(&self.tool),
            SessionState::Review => {
                // The work is what a person recognises; the row's own id is
                // already in its identity column. A ticket with no title still
                // has to be identifiable, so the id is the fallback rather than
                // a bare label that names nothing.
                let work = if self.task.trim().is_empty() {
                    &self.id
                } else {
                    &self.task
                };
                self.state.label_with(work)
            }
            other => other.label().to_string(),
        }
    }
}

/// One watch item in the WATCH section.
#[derive(Debug, Clone, PartialEq)]
pub struct WatchRow {
    /// Stable id, the selection anchor.
    pub id: String,
    /// Display name (`disk /`).
    pub name: String,
    /// Current value, already rendered with its unit (`71%`).
    pub value: String,
    /// The newest samples, oldest first; eight are drawn.
    pub history: Vec<f32>,
    /// Whether the value is out of range.
    pub bad: bool,
    /// What the supervisor did about it, empty when in range.
    pub note: String,
    /// `HH:MM` of the last sample.
    pub at: String,
}

/// What the supervisor is doing right now.
///
/// The board's whole job while work is in flight is answering "what is
/// happening", so the title bar and CHAT name the phase instead of a single
/// `thinking` bit: waiting on the model for a plan, waiting on it while the
/// dialogue is compressed, waiting on it for an autonomous review, and a worker
/// turn actually running are four different waits, and a person deciding
/// whether to intervene needs to tell them apart.
///
/// Read top to bottom: the first phase whose condition holds wins, which is why
/// [`Phase::of`] takes the flags in that order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    /// Nothing in flight.
    #[default]
    Idle,
    /// A planner round is on the model.
    Planning,
    /// The dialogue is being folded into its rolling summary.
    Compressing,
    /// An autonomous review round is on the model.
    Reviewing,
    /// A worker turn is running.
    Running,
}

impl Phase {
    /// The phase the shell's flags describe.
    ///
    /// The order is the contract: a planner round outranks a compression only
    /// because a compression always hands its request to the planner, so the
    /// planner flag is the one that means "the person is waiting on an answer".
    pub fn of(planning: bool, compressing: bool, reviewing: bool, running: bool) -> Self {
        if planning {
            Phase::Planning
        } else if compressing {
            Phase::Compressing
        } else if reviewing {
            Phase::Reviewing
        } else if running {
            Phase::Running
        } else {
            Phase::Idle
        }
    }

    /// Whether the phase is something in flight.
    ///
    /// This is what the motion layer asks for a frame cadence and what the
    /// CHAT progress row keys off: a settled phase draws no row and asks for no
    /// frames.
    pub fn active(self) -> bool {
        !matches!(self, Phase::Idle)
    }

    /// The one-word label the title bar prints.
    pub fn label(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Planning => "planning",
            Phase::Compressing => "compressing",
            Phase::Reviewing => "reviewing",
            Phase::Running => "running",
        }
    }

    /// The sentence CHAT's progress row prints.
    ///
    /// Deliberately a statement about the *supervisor's* own work and never
    /// about what the model is thinking: the model's reasoning is not part of
    /// the board's contract (one ticket, one turn), and a row that quoted
    /// it would be the one place a private chain of thought reached the screen.
    pub fn progress(self) -> &'static str {
        match self {
            Phase::Idle => "",
            Phase::Planning => "正在规划下一步…",
            Phase::Compressing => "正在压缩对话…",
            Phase::Reviewing => "正在复盘已完成的工作…",
            Phase::Running => "会话正在执行…",
        }
    }
}

/// The title bar's data.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Header {
    /// What the supervisor is doing right now.
    pub phase: Phase,
    /// Sessions currently doing something.
    pub sessions_live: usize,
    /// The session cap.
    pub sessions_max: usize,
    /// Pending approvals.
    pub needs_you: usize,
    /// Total automatic approvals so far.
    pub auto_total: usize,
    /// The supervisor's own context usage, percent.
    pub ctx_percent: u8,
    /// The backend ladder (`claude›aish›exec`), empty when unknown.
    pub backends: String,
    /// `HH:MM`.
    pub clock: String,
}

/// One bounded proactive audit-log row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProactiveDecision {
    /// Signal id feedback is addressed to.
    pub signal_id: String,
    /// Source category (`watch`, `explore`, `review`, `timer`).
    pub category: String,
    /// Gate verdict (`silent`, `wait`, `act`).
    pub verdict: String,
    /// Whether the gate verdict was silent; used for visual emphasis without
    /// re-parsing the wire label.
    pub silent: bool,
    /// Effective depth (`observe`, `notify`, `ask`, `act`).
    pub depth: String,
    /// What actually happened after the decision.
    pub outcome: String,
    /// Why the gate suppressed it, empty when it did not suppress.
    pub suppressed_by: String,
    /// Why the decision was taken, empty when the host did not report it.
    pub why: String,
    /// When the decision was recorded, formatted for the board.
    pub created_at: String,
}

/// How many recent proactive decisions the board keeps and draws.
pub const PROACTIVE_RECENT_LIMIT: usize = 10;

/// The proactive plane as the board reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProactiveView {
    /// Mode name (`legacy`, `shadow`, `active`).
    pub mode: String,
    /// Categories whose policy is enabled.
    pub categories_enabled: Vec<String>,
    /// Categories muted by feedback.
    pub muted_categories: Vec<String>,
    /// Work still queued behind the slow judge, the digest, follow-ups and feedback.
    pub pending_slow: usize,
    pub pending_digest: usize,
    pub followups: usize,
    /// Recent decisions, oldest first.
    pub recent_log: Vec<ProactiveDecision>,
}

impl ProactiveView {
    /// The bounded window of recent decisions the board may draw.
    pub fn recent(&self) -> &[ProactiveDecision] {
        let start = self.recent_log.len().saturating_sub(PROACTIVE_RECENT_LIMIT);
        &self.recent_log[start..]
    }
}

/// What feedback action the board sends for the selected proactive decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProactiveFeedbackKind {
    Useful,
    NotUseful,
    NotNow,
    MuteCategory,
    UnmuteCategory,
}

/// The proactive panel overlay's UI-owned selection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProactivePanel {
    /// The selected decision's signal id. `None` follows the newest decision.
    pub selected: Option<String>,
}

fn proactive_index(recent: &[ProactiveDecision], selected: Option<&str>) -> Option<usize> {
    match selected {
        Some(id) => recent.iter().rposition(|row| row.signal_id == id),
        None => recent.len().checked_sub(1),
    }
}

/// Everything the console paints, as plain data. Built by the shell's
/// `snapshot()`; the panel adds its own selection/scroll/draft on top.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    /// Title-bar fields.
    pub header: Header,
    /// CHAT: messages and cards in one timeline, oldest first.
    pub timeline: Vec<TimelineItem>,
    /// AUTO: scheduled future work, then the recent automatic verdicts.
    ///
    /// Newest last. One vector so the keyboard walks the column with one
    /// index; a heading row keeps the label out of the selection.
    pub auto: Vec<AutoRow>,
    /// AGENDA: open items plus the last two finished ones.
    pub agenda: Vec<AgendaItem>,
    /// Finished tickets the AGENDA list leaves out.
    ///
    /// The list keeps only the two most recently finished items so a long-lived
    /// board does not grow without end, but a person looking at four finished
    /// sessions and two AGENDA rows has no way to tell a hidden row from a
    /// missing one. The count is drawn in the section's tail.
    pub agenda_hidden: usize,
    /// SESSIONS.
    pub sessions: Vec<SessionRow>,
    /// WATCH.
    pub watch: Vec<WatchRow>,
    /// The proactive plane: summary, attention budgets and recent decisions.
    pub proactive: ProactiveView,
}

impl Snapshot {
    /// The pending cards, oldest first. What `[`/`]` cycle and `y`/`n` answer.
    pub fn pending(&self) -> impl Iterator<Item = &DecisionCard> {
        self.timeline.iter().filter_map(|item| match item {
            TimelineItem::Card(card) if card.state.pending() => Some(card),
            _ => None,
        })
    }

    /// The number of pending cards.
    pub fn pending_count(&self) -> usize {
        self.pending().count()
    }

    /// What the oldest pending card asks the person to decide.
    ///
    /// The cards are not the same question: a risky-tool card is an approval,
    /// while a proposed watch asks whether a monitor should be switched on. The
    /// CHAT tail used to call both "needs your approval", which told a person an
    /// approval was blocked when nothing was — the only card on the board was a
    /// watch proposal.
    pub fn pending_kind(&self) -> Option<CardKind> {
        self.pending().next().map(|card| card.kind)
    }

    /// One card by id, decided or not.
    pub fn card(&self, id: &str) -> Option<&DecisionCard> {
        self.timeline.iter().find_map(|item| match item {
            TimelineItem::Card(card) if card.id == id => Some(card),
            _ => None,
        })
    }

    /// Whether a worker is busy: one of the two conditions that keep the
    /// motion layer asking for frames.
    pub fn has_running(&self) -> bool {
        self.sessions
            .iter()
            .any(|s| s.state == SessionState::Running)
    }

    /// Whether the supervisor is thinking or a worker is busy.
    pub fn active(&self) -> bool {
        self.header.phase.active() || self.has_running()
    }
}

/// Which of the three panes has the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    /// The input row (default).
    #[default]
    Input,
    /// The CHAT timeline.
    Chat,
    /// The right-hand status stack.
    Side,
}

impl Focus {
    /// Every focus, in `Tab` order.
    pub const ALL: [Focus; 3] = [Focus::Input, Focus::Chat, Focus::Side];

    /// Next focus, wrapping.
    pub fn next(self) -> Self {
        let index = Self::ALL.iter().position(|f| *f == self).unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }

    /// Previous focus, wrapping.
    pub fn previous(self) -> Self {
        let index = Self::ALL.iter().position(|f| *f == self).unwrap_or(0);
        let last = Self::ALL.len().saturating_sub(1);
        Self::ALL[(index + last) % Self::ALL.len()]
    }

    /// The tag the key-hint row prints on the right.
    pub fn tag(self) -> &'static str {
        match self {
            Focus::Input => "INPUT",
            Focus::Chat => "CHAT",
            Focus::Side => "SIDE",
        }
    }
}

/// Which SIDE section a row belongs to, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Section {
    /// Automatic decisions.
    Auto,
    /// The agenda.
    Agenda,
    /// The sessions.
    Sessions,
    /// The watch items.
    Watch,
}

impl Section {
    /// Every section, in display order.
    pub const ALL: [Section; 4] = [
        Section::Auto,
        Section::Agenda,
        Section::Sessions,
        Section::Watch,
    ];

    /// The section's header label.
    pub fn label(self) -> &'static str {
        match self {
            Section::Auto => "AUTO",
            Section::Agenda => "AGENDA",
            Section::Sessions => "SESSIONS",
            Section::Watch => "WATCH",
        }
    }

    /// Position in display order.
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0)
    }
}

/// One selectable row in SIDE: the section it lives in plus its id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideItem {
    /// Owning section.
    pub section: Section,
    /// Row id.
    pub id: String,
}

/// One key-value row of a detail overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailLine {
    /// The key column.
    pub key: String,
    /// The value column.
    pub value: String,
    /// Whether the value is de-emphasised.
    pub dim: bool,
}

/// A detail overlay's content, built by the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detail {
    /// The overlay title.
    pub title: String,
    /// The rows, top to bottom.
    pub lines: Vec<DetailLine>,
}

impl Detail {
    /// Build one from `(key, value, dim)` triples.
    pub fn new(title: impl Into<String>, lines: Vec<(String, String, bool)>) -> Self {
        Self {
            title: title.into(),
            lines: lines
                .into_iter()
                .map(|(key, value, dim)| DetailLine { key, value, dim })
                .collect(),
        }
    }

    /// One row from plain strings.
    pub fn row(title: &str, lines: &[(&str, &str)]) -> Self {
        Self::new(
            title,
            lines
                .iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string(), false))
                .collect(),
        )
    }
}

/// The whole panel state: shell data plus UI-owned fields.
#[derive(Debug, Clone, Default)]
pub struct Panel {
    /// The latest snapshot, with [`Panel::notes`] already appended. This is
    /// what the layout paints.
    pub snapshot: Snapshot,
    /// The last snapshot exactly as the shell produced it, without the panel's
    /// own lines. Change detection compares against this one: `snapshot` always
    /// differs once a note exists, so comparing it would repaint and duplicate
    /// the notes on every tick.
    pub base: Snapshot,
    /// Which pane has the keyboard.
    pub focus: Focus,
    /// SIDE selection anchor: the selected row id.
    pub side_sel: Option<String>,
    /// The section `side_sel` lives in, so a vanished row can fall back to the
    /// same section before leaving it.
    pub side_anchor: Option<Section>,
    /// The selected pending card's id. Never points at a decided card.
    pub card_sel: Option<String>,
    /// The input draft.
    pub draft: String,
    /// Cursor position, in `char`s into [`Panel::draft`].
    pub cursor: usize,
    /// CHAT scroll: rows scrolled up from the bottom. Zero follows the end.
    ///
    /// [`Panel::sync_chat`] writes back the scroll the frame actually painted,
    /// so a manual scroll always starts from what is on screen — a pinned card
    /// offsets the window while this value still describes the last frame.
    pub chat_scroll: u16,
    /// The largest meaningful [`Panel::chat_scroll`] for the last frame, so
    /// holding `↑` stops at the first message instead of banking hundreds of
    /// rows the user then has to scroll back through one press at a time.
    pub chat_max: u16,
    /// The row at the top of the last painted window.
    ///
    /// The timeline is rebuilt wholesale every snapshot and the shell's notice
    /// ring is capped, so a browsing window would slide under the cursor
    /// whenever a line is appended — and once the ring is full, a line is also
    /// dropped from the front, which no row count can see. Anchoring on the row
    /// itself keeps the line being read exactly where it is in both cases;
    /// [`Panel::sync_chat`] re-finds it after each rebuild.
    pub chat_anchor: Option<crate::view::ChatAnchor>,
    /// The user scrolled CHAT by hand: stop pinning the selected card (§3).
    pub free_scroll: bool,
    /// The selected card must be brought into view: set by `[`/`]` and by
    /// entering CHAT, cleared by scrolling by hand or by `End`/`G`.
    ///
    /// Deliberately *not* set when a snapshot merely re-anchors the selection
    /// onto the oldest pending card (§2.2): a card arriving must not move the
    /// view, and neither must one that was already there.
    pub card_pin: bool,
    /// The selected card is off screen, so `y`/`n` must not decide it blind.
    ///
    /// Written back by [`Panel::sync_chat`] from the frame that was painted:
    /// the keys act on what the person can actually see, not on what the
    /// snapshot happens to select.
    pub card_hidden: bool,
    /// The visible SIDE rows, in display order, as last drawn. The layout
    /// refreshes it every frame; keys read it to move the selection.
    pub side_items: Vec<SideItem>,
    /// The slot `side_sel` occupied in the previous [`Panel::side_items`], so a
    /// vanished row can hand the cursor to the one that took its place instead
    /// of snapping to the section's first row.
    pub side_lost: Option<usize>,
    /// Whether a pending stop confirmation is armed, and for which session.
    pub confirm_stop: Option<String>,
    /// Whether a pending unschedule confirmation is armed, and for which timer.
    ///
    /// A separate field from [`Self::confirm_stop`] because the two confirm
    /// different things on different row kinds: one stops a worker, the other
    /// removes a timer. Sharing one field would let a stop confirmation be
    /// satisfied by a schedule row, which is the kind of cross-wiring that
    /// deletes the wrong job.
    pub confirm_unschedule: Option<String>,
    /// Whether a pending hard delete is armed, and for which session.
    ///
    /// Its own field for the same reason [`Self::confirm_unschedule`] has one,
    /// and for a stronger one: `x` cancels work that can be resumed, while `d`
    /// destroys the session for good, so the key that confirms the gentle
    /// action must never confirm the destructive one.
    pub confirm_delete: Option<String>,
    /// The session an answer is being composed for (`a` on a `◆ 等回答` row).
    ///
    /// `Some` turns the composer into the answer box: Enter sends
    /// [`AppHooks::answer_session`], `Esc` closes it and restores the ordinary
    /// composer. Its own field, for the same cross-wiring reasons the confirm
    /// fields have one — an answer must never land on a session the person did
    /// not select.
    pub answering: Option<String>,
    /// The conversation draft parked while an answer is being composed.
    ///
    /// Empty unless [`Self::answering`] is `Some`. See [`Self::open_answer`].
    pub answer_draft: String,
    /// The cursor into [`Self::answer_draft`], parked with it.
    pub answer_cursor: usize,
    /// The agent the hub's dialog composer is talking to.
    ///
    /// `Some` turns the composer into the dialog box: Enter sends
    /// [`AppHooks::converse_session`], `Esc` closes it. Its own field rather
    /// than a reuse of [`Self::answering`] because the two mean different
    /// things — an answer replies to a question the worker is parked on, a
    /// follow-up starts another turn in a session that already answered — and a
    /// host that supports one may not support the other.
    pub conversing: Option<String>,
    /// The conversation draft parked while a dialog message is being composed.
    ///
    /// Empty unless [`Self::conversing`] is `Some`. See [`Self::open_converse`].
    pub converse_draft: String,
    /// The cursor into [`Self::converse_draft`], parked with it.
    pub converse_cursor: usize,
    /// The help overlay.
    pub help: bool,
    /// The detail overlay, if open.
    pub detail: Option<Detail>,
    /// How many rows the detail overlay is scrolled down by.
    pub detail_scroll: u16,
    /// The proactive panel overlay, when open.
    pub proactive_panel: Option<ProactivePanel>,
    /// The panel's own feedback line: what the last key that never reached the
    /// supervisor had to say (`没有选中的待审批卡（用 [ ] 选）`).
    ///
    /// Deliberately *not* a CHAT timeline entry. A snapshot replaces the
    /// timeline wholesale, so a line that only lived there would flash for one
    /// frame; keeping it in a side ring and re-appending it on every snapshot
    /// was the previous design, and it meant a hint from a minute ago was
    /// redrawn below lines that arrived after it — the timeline reordered
    /// itself, and the same hint could appear twice. A single transient row
    /// below the timeline has neither failure: it is always the newest thing
    /// because nothing else can be newer, and it cannot duplicate because there
    /// is exactly one of it.
    pub hint: Option<String>,
    /// When [`Panel::hint`] was set, so it can expire on its own.
    pub hint_at: Option<std::time::Instant>,
    /// The Agent Hub overlay, when open.
    ///
    /// `None` is the console; `Some` takes the whole screen and the keyboard
    /// (the hub surface). The roster is a projection of
    /// [`Panel::snapshot`], so the same slow tick that refreshes the board also
    /// refreshes the hub — there is no second data source.
    pub hub: Option<crate::hub::Hub>,
}

impl Panel {
    /// Replace the snapshot, keeping UI-owned state, and re-anchor the CHAT
    /// selection.
    ///
    /// The SIDE anchor is not touched here: `side_items` is the row list the
    /// last frame drew, so re-anchoring against it would move the cursor onto a
    /// row the new snapshot no longer has. The caller re-derives the list
    /// (which re-anchors the side) right after this.
    pub fn apply_snapshot(&mut self, fresh: Snapshot) {
        self.base = fresh.clone();
        self.snapshot = fresh;
        self.reanchor_cards();
        // A selected proactive signal that fell out of the bounded log must not
        // keep acting like it is still on screen: fall back to the newest row.
        if let Some(proactive) = self.proactive_panel.as_mut() {
            if let Some(id) = proactive.selected.as_deref() {
                if proactive_index(self.snapshot.proactive.recent(), Some(id)).is_none() {
                    proactive.selected = None;
                }
            }
        }
        // The hub's roster is a projection of the snapshot, so an agent that
        // vanished (or a filter that stopped matching) must hand the cursor to
        // a row that is still there before the next key reads it.
        if let Some(hub) = self.hub.as_mut() {
            hub.reanchor(&self.snapshot);
        }
    }

    /// Whether the person has already asked for anything.
    ///
    /// The first submission starts work; every later one is conversation. What
    /// counts is a message actually sent — the shell's own timeline. A hint is
    /// not a conversation, and neither is a card.
    pub fn has_conversation(&self) -> bool {
        self.base
            .timeline
            .iter()
            .any(|item| matches!(item, TimelineItem::Message { .. }))
    }

    /// Re-anchor both selections against the current snapshot.
    pub fn reanchor(&mut self) {
        self.reanchor_cards();
        self.reanchor_side();
    }

    /// Adopt a decision locally, before the shell reports it.
    ///
    /// `y`/`n` call `hooks.decide` and then re-anchor, but the re-anchor reads
    /// `self.snapshot`, which still lists the card as pending until the next
    /// slow tick. The selection therefore stayed on the card just answered, and
    /// a second press inside that window answered it again — two `decide` calls
    /// for one decision, the second silently overriding the first.
    ///
    /// Marking the card `Submitted` drops it out of [`Snapshot::pending`], so
    /// [`Self::reanchor_cards`] moves the cursor to the next card that still
    /// needs an answer and [`Self::selected_card`] can never return it again.
    /// `base` is left alone: it is the shell's own copy and the change detection
    /// on the slow tick compares against it.
    pub fn mark_submitted(&mut self, id: &str) {
        for item in &mut self.snapshot.timeline {
            if let TimelineItem::Card(card) = item {
                if card.id == id && card.state.pending() {
                    card.state = CardState::Submitted;
                }
            }
        }
    }

    /// CHAT: a decided or vanished card falls to the oldest pending one, and no
    /// pending cards means no selection (§2.2).
    pub fn reanchor_cards(&mut self) {
        let still_pending = self
            .card_sel
            .as_ref()
            .is_some_and(|id| self.snapshot.card(id).is_some_and(|c| c.state.pending()));
        if !still_pending {
            // A replacement selection does not inherit the previous card's pin.
            self.card_pin = false;
            self.card_sel = self.snapshot.pending().next().map(|c| c.id.clone());
        }
    }

    /// Re-anchor the SIDE selection: an id that survived stays selected; a
    /// vanished one moves to its neighbour in the same section — the row that
    /// slid into its slot, or the one above it when it was last — and only
    /// leaves the section when the section emptied (§3).
    pub fn reanchor_side(&mut self) {
        if self
            .side_sel
            .as_ref()
            .is_some_and(|id| self.side_items.iter().any(|item| &item.id == id))
        {
            return;
        }
        let wanted = self.side_anchor.unwrap_or(Section::Auto);
        // `side_lost` is the slot the cursor used to sit in; the row now at
        // that index is the natural replacement, which is what keeps `↓` on a
        // freshly-pushed AUTO row instead of jumping to the section's oldest.
        let replacement = self
            .side_lost
            .and_then(|index| {
                let at = index.min(self.side_items.len().saturating_sub(1));
                self.side_items
                    .get(at)
                    .filter(|item| item.section == wanted)
            })
            .or_else(|| self.side_items.iter().find(|item| item.section == wanted))
            .or_else(|| {
                self.side_items
                    .iter()
                    .find(|item| item.section.index() > wanted.index())
            })
            .or_else(|| self.side_items.first());
        self.side_sel = replacement.map(|item| item.id.clone());
        if let Some(item) = replacement {
            self.side_anchor = Some(item.section);
        }
    }

    /// Select the oldest pending card and stop free-scrolling, so the card is
    /// in view. Called when CHAT takes focus (§3: entering CHAT lands on the
    /// oldest pending card unless one is already selected).
    pub fn focus_chat(&mut self) {
        self.focus = Focus::Chat;
        self.confirm_stop = None;
        self.confirm_delete = None;
        if self.selected_card().is_none() {
            self.card_sel = self.snapshot.pending().next().map(|c| c.id.clone());
        }
        self.follow_chat();
        // Entering CHAT is the person asking to see the card, so the selection
        // is brought into view. Nothing else pins it: a card arriving on its own
        // must not move the window (§2.2).
        self.card_pin = self.card_sel.is_some();
    }

    /// Cycle the card selection among pending cards, oldest to newest and
    /// wrapping. `delta` is `-1` for `[` and `+1` for `]`.
    ///
    /// Wrapping leaves free scroll so the card can be brought into view.
    pub fn step_card(&mut self, delta: isize) {
        let ids: Vec<String> = self.snapshot.pending().map(|c| c.id.clone()).collect();
        if ids.is_empty() {
            self.card_sel = None;
            return;
        }
        let current = self
            .card_sel
            .as_ref()
            .and_then(|sel| ids.iter().position(|id| id == sel));
        let next = match current {
            Some(index) => (index as isize + delta).rem_euclid(ids.len() as isize) as usize,
            None => {
                if delta > 0 {
                    0
                } else {
                    ids.len() - 1
                }
            }
        };
        self.card_sel = Some(ids[next].clone());
        // Bringing a card into view means leaving free scroll.
        self.follow_chat();
        self.card_pin = true;
    }

    /// The selected pending card, if any.
    pub fn selected_card(&self) -> Option<&DecisionCard> {
        let card = self.snapshot.card(self.card_sel.as_ref()?)?;
        card.state.pending().then_some(card)
    }

    /// Move the SIDE selection by `delta` rows across section boundaries.
    pub fn step_side(&mut self, delta: isize) {
        if self.side_items.is_empty() {
            self.side_sel = None;
            return;
        }
        let current = self
            .side_sel
            .as_ref()
            .and_then(|id| self.side_items.iter().position(|item| &item.id == id))
            .unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, self.side_items.len() as isize - 1) as usize;
        self.select_side(next);
    }

    /// Select the SIDE row at `index`, remembering its section as the anchor.
    fn select_side(&mut self, index: usize) {
        let Some(item) = self.side_items.get(index) else {
            return;
        };
        self.side_sel = Some(item.id.clone());
        self.side_anchor = Some(item.section);
    }

    /// Move the SIDE selection to the first row of the previous / next
    /// non-empty section. `delta` is `-1` for `PgUp`, `+1` for `PgDn`.
    pub fn step_side_section(&mut self, delta: isize) {
        if self.side_items.is_empty() {
            self.side_sel = None;
            return;
        }
        let current = self
            .side_sel
            .as_ref()
            .and_then(|id| self.side_items.iter().position(|item| &item.id == id))
            .unwrap_or(0);
        let section = self.side_items[current].section;
        let distinct: Vec<Section> = {
            let mut seen: Vec<Section> = Vec::new();
            for item in &self.side_items {
                if !seen.contains(&item.section) {
                    seen.push(item.section);
                }
            }
            seen
        };
        let at = distinct.iter().position(|s| *s == section).unwrap_or(0) as isize;
        let next = (at + delta).clamp(0, distinct.len() as isize - 1) as usize;
        let target = distinct[next];
        if let Some(index) = self
            .side_items
            .iter()
            .position(|item| item.section == target)
        {
            self.select_side(index);
        }
    }

    /// The selected SIDE item, if any.
    pub fn selected_side(&self) -> Option<&SideItem> {
        let id = self.side_sel.as_ref()?;
        self.side_items.iter().find(|item| &item.id == id)
    }

    /// Open the proactive panel overlay, replacing any other overlay.
    pub fn open_proactive(&mut self) {
        self.help = false;
        self.detail = None;
        self.detail_scroll = 0;
        self.proactive_panel = Some(ProactivePanel::default());
    }

    /// Index of the selected proactive decision in the bounded recent slice.
    ///
    /// `None` when the panel is closed or there are no decisions.
    pub fn selected_proactive_index(&self) -> Option<usize> {
        let panel = self.proactive_panel.as_ref()?;
        proactive_index(self.snapshot.proactive.recent(), panel.selected.as_deref())
    }

    /// The selected proactive decision, falling back to the newest one.
    pub fn selected_proactive(&self) -> Option<&ProactiveDecision> {
        let index = self.selected_proactive_index()?;
        self.snapshot.proactive.recent().get(index)
    }

    /// Move the proactive selection by `delta` decisions, clamped at the ends.
    pub fn step_proactive(&mut self, delta: isize) {
        let Some(panel) = self.proactive_panel.as_mut() else {
            return;
        };
        let recent = self.snapshot.proactive.recent();
        if recent.is_empty() {
            panel.selected = None;
            return;
        }
        let current =
            proactive_index(recent, panel.selected.as_deref()).unwrap_or(recent.len() - 1);
        let next = (current as isize + delta).clamp(0, recent.len() as isize - 1) as usize;
        panel.selected = if next + 1 == recent.len() {
            None
        } else {
            Some(recent[next].signal_id.clone())
        };
    }

    /// Scroll CHAT up (positive) or down, leaving free scroll either way.
    ///
    /// The delta is applied to the scroll the last frame painted, not to the
    /// anchor: a pinned card offsets the window while the anchor is still zero,
    /// so reading the anchor would make the first `↑` jump the view by the pin
    /// offset instead of moving one row.
    pub fn scroll_chat(&mut self, delta: i32) {
        let next = i32::from(self.chat_scroll) + delta;
        let max = i32::from(self.chat_max);
        self.chat_scroll = next.clamp(0, max) as u16;
        // Scrolling back to the newest row resumes following it: a person who
        // returned to the bottom wants the live end, not a frozen view.
        self.free_scroll = self.chat_scroll > 0;
        // A hand scroll is the person taking the window: the card no longer
        // pulls it, and `y`/`n` answer only what is actually on screen.
        self.card_pin = false;
        self.card_hidden = false;
        // The anchor describes the frame this scroll replaces. The next paint
        // records the row the new scroll lands on, so the drift correction is
        // never measured against a position the person already left.
        self.chat_anchor = None;
    }

    /// Snap CHAT back to the newest row and resume following it.
    pub fn follow_chat(&mut self) {
        self.chat_scroll = 0;
        self.free_scroll = false;
        self.card_pin = false;
        self.card_hidden = false;
        self.chat_anchor = None;
    }

    /// Adopt the scroll the frame actually painted, and remember whether the
    /// selected card made it into the window.
    ///
    /// The layout is the only thing that knows where the window ended up: a
    /// pinned card offsets it, a browsing window moves with the timeline's
    /// growth, and the clamp against `max_scroll` is the layout's. The keys act
    /// on this, not on the anchor they last wrote, so `↑` starts from the row on
    /// screen instead of jumping by the pin offset, and `y`/`n` answer only a
    /// card the person can see.
    ///
    /// The anchor is only recorded while browsing: a window that follows the end
    /// has no row to hold still, and pinning one would freeze it on the next
    /// append.
    pub(crate) fn sync_chat(&mut self, painted: &crate::view::ChatWindow) {
        self.chat_scroll = painted.scrolled;
        self.chat_max = painted.max_scroll;
        self.card_hidden = painted.card_hidden;
        self.chat_anchor = if self.free_scroll {
            painted.anchor.clone()
        } else {
            None
        };
    }

    /// Type one character at the cursor.
    pub fn insert_char(&mut self, ch: char) {
        let at = self.byte_index(self.cursor);
        self.draft.insert(at, ch);
        self.cursor += 1;
    }

    /// Open the answer composer for `id`, parking the conversation draft.
    ///
    /// The composer used to type straight into [`Self::draft`], which made the
    /// answer and the conversation share one buffer. Two things followed: `Tab`
    /// walked the focus away mid-answer and the ordinary INPUT `Esc` then
    /// cleared the half-typed words, and coming back to SIDE and pressing Enter
    /// sent whatever had since been typed into INPUT as the answer.
    ///
    /// While the composer is open, [`Self::draft`] *is* the answer: every edit
    /// primitive and the input row keep working unchanged. The conversation's
    /// words wait in `answer_draft` and come back on [`Self::close_answer`].
    pub fn open_answer(&mut self, id: &str) {
        if self.answering.is_some() {
            return;
        }
        self.answering = Some(id.to_string());
        // Park the conversation's words; the composer starts empty.
        std::mem::swap(&mut self.draft, &mut self.answer_draft);
        std::mem::swap(&mut self.cursor, &mut self.answer_cursor);
    }

    /// Take the answer the composer holds, leaving the composer empty.
    ///
    /// `None` for a blank answer: an empty Enter must not reach the worker.
    pub fn take_answer(&mut self) -> Option<String> {
        if self.draft.trim().is_empty() {
            self.draft.clear();
            self.cursor = 0;
            return None;
        }
        self.cursor = 0;
        Some(std::mem::take(&mut self.draft))
    }

    /// Close the answer composer and restore the conversation draft.
    ///
    /// The answer words are dropped: the caller has already sent them, or
    /// abandoned them. What comes back is exactly what was parked, so a
    /// half-typed conversation line survives an answer round trip.
    pub fn close_answer(&mut self) {
        if self.answering.is_none() {
            return;
        }
        self.answering = None;
        self.draft.clear();
        self.cursor = 0;
        std::mem::swap(&mut self.draft, &mut self.answer_draft);
        std::mem::swap(&mut self.cursor, &mut self.answer_cursor);
    }

    /// Open the dialog composer for `id`, parking the conversation draft.
    ///
    /// The same swap [`Self::open_answer`] uses, so every editing primitive and
    /// the input row work unchanged while the composer is open. Its own pair of
    /// parked fields because an answer and a follow-up are different actions on
    /// different sessions, and one must never satisfy the other.
    pub fn open_converse(&mut self, id: &str) {
        if self.conversing.is_some() {
            return;
        }
        self.conversing = Some(id.to_string());
        std::mem::swap(&mut self.draft, &mut self.converse_draft);
        std::mem::swap(&mut self.cursor, &mut self.converse_cursor);
    }

    /// Take the dialog message the composer holds, leaving the composer empty.
    ///
    /// `None` for a blank message: an empty Enter must not reach the worker.
    pub fn take_converse(&mut self) -> Option<String> {
        if self.draft.trim().is_empty() {
            self.draft.clear();
            self.cursor = 0;
            return None;
        }
        self.cursor = 0;
        Some(std::mem::take(&mut self.draft))
    }

    /// Close the dialog composer and restore the conversation draft.
    pub fn close_converse(&mut self) {
        if self.conversing.is_none() {
            return;
        }
        self.conversing = None;
        self.draft.clear();
        self.cursor = 0;
        std::mem::swap(&mut self.draft, &mut self.converse_draft);
        std::mem::swap(&mut self.cursor, &mut self.converse_cursor);
    }

    /// Delete the character before the cursor.
    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let at = self.byte_index(self.cursor - 1);
        self.draft.remove(at);
        self.cursor -= 1;
    }

    /// Delete the character under the cursor.
    pub fn delete_forward(&mut self) {
        if self.cursor >= self.char_len() {
            return;
        }
        let at = self.byte_index(self.cursor);
        self.draft.remove(at);
    }

    /// Move the cursor left / right, clamped.
    pub fn move_cursor(&mut self, delta: isize) {
        let len = self.char_len() as isize;
        self.cursor = (self.cursor as isize + delta).clamp(0, len) as usize;
    }

    /// Cursor to the start / end of the draft.
    pub fn jump_cursor(&mut self, end: bool) {
        self.cursor = if end { self.char_len() } else { 0 };
    }

    /// `Ctrl+U`: drop everything before the cursor.
    pub fn kill_to_start(&mut self) {
        let at = self.byte_index(self.cursor);
        self.draft.replace_range(..at, "");
        self.cursor = 0;
    }

    /// `Ctrl+W`: drop the word before the cursor.
    pub fn kill_word(&mut self) {
        let before: String = self.draft.chars().take(self.cursor).collect();
        let trimmed = before.trim_end();
        let keep = match trimmed.rfind(char::is_whitespace) {
            Some(index) => trimmed[..index].chars().count() + 1,
            None => 0,
        };
        let start = self.byte_index(keep);
        let end = self.byte_index(self.cursor);
        self.draft.replace_range(start..end, "");
        self.cursor = keep;
    }

    /// Feed one key into the composer as an edit, without the submit side
    /// effects `input_key` has: used by the answer composer, where Enter means
    /// "send the answer", not "send the conversation".
    pub fn insert_or_edit(&mut self, key: crate::app::Key) {
        match key {
            crate::app::Key::Char(ch) => self.insert_char(ch),
            crate::app::Key::Left => self.move_cursor(-1),
            crate::app::Key::Right => self.move_cursor(1),
            crate::app::Key::Home => self.jump_cursor(false),
            crate::app::Key::End => self.jump_cursor(true),
            crate::app::Key::Backspace => self.backspace(),
            crate::app::Key::Delete => self.delete_forward(),
            crate::app::Key::KillToStart => self.kill_to_start(),
            crate::app::Key::KillWord => self.kill_word(),
            _ => {}
        }
    }

    /// Take the draft, leaving it empty. `None` when the draft is blank: an
    /// empty Enter must not reach the supervisor.
    pub fn take_draft(&mut self) -> Option<String> {
        if self.draft.trim().is_empty() {
            self.draft.clear();
            self.cursor = 0;
            return None;
        }
        self.cursor = 0;
        Some(std::mem::take(&mut self.draft))
    }

    /// The draft split at the cursor: `(before, at, after)`.
    pub fn draft_at_cursor(&self) -> (String, Option<char>, String) {
        let chars: Vec<char> = self.draft.chars().collect();
        let before: String = chars.iter().take(self.cursor).collect();
        let at = chars.get(self.cursor).copied();
        let after: String = chars.iter().skip(self.cursor + 1).collect();
        (before, at, after)
    }

    /// Number of `char`s in the draft.
    pub fn char_len(&self) -> usize {
        self.draft.chars().count()
    }

    /// Byte index of the `char` index, saturating at the end.
    fn byte_index(&self, char_index: usize) -> usize {
        self.draft
            .char_indices()
            .nth(char_index)
            .map(|(at, _)| at)
            .unwrap_or(self.draft.len())
    }

    /// Whether an overlay owns the keyboard.
    pub fn overlay_open(&self) -> bool {
        self.help || self.detail.is_some() || self.proactive_panel.is_some() || self.hub.is_some()
    }

    /// Close every overlay.
    pub fn close_overlays(&mut self) {
        self.help = false;
        self.detail = None;
        self.detail_scroll = 0;
        self.proactive_panel = None;
        self.hub = None;
    }

    /// Show one feedback line under the timeline.
    ///
    /// One line at a time on purpose: the hint answers the key that was just
    /// pressed, and the next key supersedes it. An empty line clears it.
    pub fn say(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            self.hint = None;
            self.hint_at = None;
            return;
        }
        self.hint = Some(text);
        self.hint_at = Some(std::time::Instant::now());
    }

    /// Drop the hint once it has been on screen long enough to read.
    ///
    /// Returns whether anything was cleared, so the caller can repaint. A hint
    /// that outlives its key reads as a permanent message and crowds the
    /// timeline.
    pub fn expire_hint(&mut self, ttl: std::time::Duration) -> bool {
        if self.hint_at.is_none_or(|at| at.elapsed() < ttl) {
            return false;
        }
        self.hint = None;
        self.hint_at = None;
        true
    }

    /// Every selectable SIDE row, rebuilt by the layout each frame.
    pub fn set_side_items(&mut self, items: Vec<SideItem>) {
        // Where the cursor sits now, in the list about to be replaced. This is
        // the only moment both lists exist, so the neighbour lookup has to be
        // prepared here.
        self.side_lost = self
            .side_sel
            .as_ref()
            .and_then(|id| self.side_items.iter().position(|item| &item.id == id));
        self.side_items = items;
        self.reanchor_side();
        self.side_lost = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{ChatAnchor, ChatWindow};

    fn card(id: &str, state: CardState) -> TimelineItem {
        TimelineItem::Card(DecisionCard {
            id: id.to_string(),
            kind: CardKind::DangerousTool,
            ticket: "s1".to_string(),
            risk: "HIGH".to_string(),
            what: format!("action {id}"),
            why: "because".to_string(),
            state,
            at: "12:00".to_string(),
            proactive_signal: None,
        })
    }

    fn snapshot(cards: Vec<TimelineItem>) -> Snapshot {
        Snapshot {
            timeline: cards,
            ..Snapshot::default()
        }
    }

    fn items(rows: &[(Section, &str)]) -> Vec<SideItem> {
        rows.iter()
            .map(|(section, id)| SideItem {
                section: *section,
                id: (*id).to_string(),
            })
            .collect()
    }

    #[test]
    fn tab_cycles_input_chat_side_and_back() {
        assert_eq!(Focus::Input.next(), Focus::Chat);
        assert_eq!(Focus::Chat.next(), Focus::Side);
        assert_eq!(Focus::Side.next(), Focus::Input);
        assert_eq!(Focus::Input.previous(), Focus::Side);
        assert_eq!(Focus::Side.previous(), Focus::Chat);
        assert_eq!(Focus::Chat.previous(), Focus::Input);
        assert_eq!(Focus::default(), Focus::Input);
    }

    #[test]
    fn a_decided_card_reanchors_to_the_oldest_pending_one() {
        let mut panel = Panel::default();
        panel.apply_snapshot(snapshot(vec![
            card("a", CardState::Pending),
            card("b", CardState::Pending),
        ]));
        assert_eq!(panel.card_sel.as_deref(), Some("a"));

        // `a` is decided: the anchor must fall to `b`, not to nothing.
        panel.apply_snapshot(snapshot(vec![
            card("a", CardState::Approved),
            card("b", CardState::Pending),
        ]));
        assert_eq!(panel.card_sel.as_deref(), Some("b"));

        // No pending cards left: no selection at all (§2.2).
        panel.apply_snapshot(snapshot(vec![
            card("a", CardState::Approved),
            card("b", CardState::Denied),
        ]));
        assert_eq!(panel.card_sel, None);
    }

    #[test]
    fn a_snapshot_keeps_the_side_selection_and_rederiving_the_list_moves_it() {
        let mut panel = Panel::default();
        panel.set_side_items(items(&[
            (Section::Auto, "a1"),
            (Section::Sessions, "s1"),
            (Section::Sessions, "s2"),
        ]));
        panel.side_sel = Some("s2".to_string());
        panel.side_anchor = Some(Section::Sessions);

        // A snapshot alone must not move the cursor: the row list still
        // describes the previous frame.
        panel.apply_snapshot(Snapshot::default());
        assert_eq!(panel.side_sel.as_deref(), Some("s2"));

        // Re-deriving the list is what re-anchors it: s2 is gone, SESSIONS
        // still has a row, so the cursor lands there.
        panel.set_side_items(items(&[(Section::Watch, "w1"), (Section::Sessions, "s1")]));
        assert_eq!(panel.side_sel.as_deref(), Some("s1"));

        panel.set_side_items(items(&[(Section::Watch, "w1")]));
        assert_eq!(panel.side_sel.as_deref(), Some("w1"), "its section emptied");
    }

    #[test]
    fn proactive_card_strings_follow_the_locale() {
        aish_i18n::set_locale("en-US");
        let proactive = DecisionCard {
            id: "d1".to_string(),
            kind: CardKind::Proactive,
            ticket: String::new(),
            risk: String::new(),
            what: "restart nginx".to_string(),
            why: String::new(),
            state: CardState::Pending,
            at: "14:05".to_string(),
            proactive_signal: Some("sig-1".to_string()),
        };
        let keys = proactive.keys();
        for expected in ["approve", "ignore", "useful", "later", "mute", "detail"] {
            assert!(
                keys.contains(expected),
                "keys {keys:?} missing {expected:?}"
            );
        }
        assert!(
            !keys.contains('批') && !keys.contains('详'),
            "proactive card keys leaked Chinese in en-US: {keys:?}"
        );
        let headline = proactive.headline();
        assert!(headline.contains("proactive"), "{headline:?}");
        assert!(
            !headline.contains('主'),
            "proactive card headline leaked Chinese in en-US: {headline:?}"
        );
        assert_eq!(CardState::Approved.verdict(CardKind::Proactive), "Approved");
        assert_eq!(CardState::Denied.verdict(CardKind::Proactive), "Ignored");
        assert_eq!(
            CardState::Approved.verdict(CardKind::ProposedWatch),
            "Enabled"
        );
        assert_eq!(
            CardState::Denied.verdict(CardKind::ProposedWatch),
            "Ignored"
        );
        aish_i18n::set_locale("en-US");
    }

    #[test]
    fn card_stepping_cycles_only_pending_cards() {
        let mut panel = Panel::default();
        panel.apply_snapshot(snapshot(vec![
            card("a", CardState::Approved),
            card("b", CardState::Pending),
            card("c", CardState::Denied),
            card("d", CardState::Pending),
        ]));
        assert_eq!(panel.card_sel.as_deref(), Some("b"));
        panel.step_card(1);
        assert_eq!(panel.card_sel.as_deref(), Some("d"));
        panel.step_card(1);
        assert_eq!(panel.card_sel.as_deref(), Some("b"), "wraps to the oldest");
        panel.step_card(-1);
        assert_eq!(panel.card_sel.as_deref(), Some("d"), "wraps backwards");
    }

    #[test]
    fn an_empty_side_list_clears_the_side_selection() {
        let mut panel = Panel::default();
        panel.set_side_items(items(&[(Section::Auto, "a1")]));
        assert_eq!(panel.side_sel.as_deref(), Some("a1"));
        panel.set_side_items(Vec::new());
        assert_eq!(panel.side_sel, None);
        panel.step_side(1); // must not panic
        assert_eq!(panel.side_sel, None);
    }

    #[test]
    fn a_vanished_side_row_moves_to_its_section_then_the_next_one() {
        let mut panel = Panel::default();
        panel.set_side_items(items(&[
            (Section::Auto, "a1"),
            (Section::Agenda, "g1"),
            (Section::Agenda, "g2"),
        ]));
        panel.side_sel = Some("g2".to_string());
        panel.side_anchor = Some(Section::Agenda);

        // g2 is gone but the section is not: land in AGENDA.
        panel.set_side_items(items(&[(Section::Auto, "a1"), (Section::Agenda, "g1")]));
        assert_eq!(panel.side_sel.as_deref(), Some("g1"));

        // AGENDA empties: fall to the next non-empty section.
        panel.side_sel = Some("g1".to_string());
        panel.side_anchor = Some(Section::Agenda);
        panel.set_side_items(items(&[(Section::Auto, "a1"), (Section::Watch, "w1")]));
        assert_eq!(panel.side_sel.as_deref(), Some("w1"));
    }

    #[test]
    fn side_stepping_crosses_section_boundaries_and_pages_by_section() {
        let mut panel = Panel::default();
        panel.set_side_items(items(&[
            (Section::Auto, "a1"),
            (Section::Agenda, "g1"),
            (Section::Sessions, "s1"),
            (Section::Watch, "w1"),
        ]));
        assert_eq!(panel.side_sel.as_deref(), Some("a1"));
        panel.step_side(1);
        assert_eq!(panel.side_sel.as_deref(), Some("g1"));
        panel.step_side_section(1);
        assert_eq!(panel.side_sel.as_deref(), Some("s1"));
        panel.step_side_section(1);
        assert_eq!(panel.side_sel.as_deref(), Some("w1"));
        panel.step_side_section(1);
        assert_eq!(panel.side_sel.as_deref(), Some("w1"), "clamps at the end");
        panel.step_side_section(-1);
        assert_eq!(panel.side_sel.as_deref(), Some("s1"));
        panel.step_side_section(-1);
        assert_eq!(panel.side_sel.as_deref(), Some("g1"));
        panel.step_side_section(-1);
        assert_eq!(panel.side_sel.as_deref(), Some("a1"));
        panel.step_side_section(-1);
        assert_eq!(panel.side_sel.as_deref(), Some("a1"), "clamps at the start");
    }

    #[test]
    fn an_empty_enter_keeps_the_composer_open_with_its_draft() {
        let mut panel = Panel::default();
        panel.insert_char(' ');
        assert_eq!(panel.take_draft(), None, "blank drafts are not submitted");
        assert!(panel.draft.is_empty());
        panel.insert_char('h');
        assert_eq!(panel.take_draft().as_deref(), Some("h"));
        assert!(panel.draft.is_empty(), "a submitted draft is consumed");
        assert_eq!(panel.cursor, 0);
    }

    #[test]
    fn editing_operates_at_the_cursor() {
        let mut panel = Panel::default();
        for ch in "helo".chars() {
            panel.insert_char(ch);
        }
        panel.move_cursor(-1);
        panel.insert_char('l');
        assert_eq!(panel.draft, "hello");
        assert_eq!(panel.char_len(), 5);
        panel.jump_cursor(true);
        panel.delete_forward();
        assert_eq!(panel.draft, "hello", "forward delete at the end is a no-op");
        panel.jump_cursor(false);
        panel.delete_forward();
        assert_eq!(
            panel.draft, "ello",
            "forward delete at the start drops one char"
        );
        panel.backspace();
        assert_eq!(panel.draft, "ello", "backspace at the start is a no-op");
        panel.jump_cursor(true);
        panel.backspace();
        assert_eq!(panel.draft, "ell");
    }

    #[test]
    fn kill_word_and_kill_to_start_match_readline() {
        let mut panel = Panel::default();
        for ch in "rotate the token".chars() {
            panel.insert_char(ch);
        }
        panel.kill_word();
        assert_eq!(panel.draft, "rotate the ");
        panel.kill_to_start();
        assert_eq!(panel.draft, "");
        assert_eq!(panel.cursor, 0);
    }

    #[test]
    fn draft_at_cursor_splits_around_the_character() {
        let mut panel = Panel::default();
        for ch in "abc".chars() {
            panel.insert_char(ch);
        }
        panel.move_cursor(-1);
        let (before, at, after) = panel.draft_at_cursor();
        assert_eq!(before, "ab");
        assert_eq!(at, Some('c'));
        assert_eq!(after, "");
    }

    /// Every lifecycle state the hub can report must be representable, and the
    /// live/settled split drives the header count and the frame cadence.
    #[test]
    fn every_hub_lifecycle_state_is_representable() {
        // The wire names from `aish_supervisor::hub::SessionLifecycle::as_str`.
        for (state, wire) in [
            (SessionState::Running, "running"),
            (SessionState::Waiting, "approval"),
            (SessionState::Answer, "answer"),
            (SessionState::Review, "review"),
            (SessionState::Idle, "idle"),
            (SessionState::Done, "done"),
            (SessionState::Failed, "failed"),
        ] {
            assert!(!state.label().is_empty(), "{wire} has no label");
        }
        // Only a session a worker is actually inside counts as live: a settled
        // row must not make the board look busy.
        assert!(SessionState::Running.active());
        for asking in [
            SessionState::Waiting,
            SessionState::Answer,
            SessionState::Review,
        ] {
            assert!(asking.active(), "{asking:?} is still the board asking");
        }
        for settled in [SessionState::Idle, SessionState::Done, SessionState::Failed] {
            assert!(!settled.active(), "{} is not live", settled.label());
        }
        assert!(SessionState::Done.settled());
        assert!(SessionState::Failed.settled());
        assert!(!SessionState::Idle.settled(), "idle is resumable, not over");
    }

    /// A wait and a review both need a person, but they are not the same
    /// question: one is answered inside a turn, the other accepts finished
    /// work. The board used to label both `◆ 等审批`, which told the person an
    /// approval was owed for a `ready` report.
    #[test]
    fn a_review_is_not_an_approval_wait() {
        assert!(SessionState::Waiting.needs_person());
        assert!(SessionState::Answer.needs_person());
        assert!(SessionState::Review.needs_person());
        // Three different acts, three different words: a grant, an answer, an
        // acceptance. Any pair sharing a label is the defect this test exists for.
        let asking = [
            SessionState::Waiting.label(),
            SessionState::Answer.label(),
            SessionState::Review.label(),
        ];
        for (index, left) in asking.iter().enumerate() {
            for right in &asking[index + 1..] {
                assert_ne!(left, right, "two waiting states share a label");
            }
        }
        assert!(SessionState::Review.label().contains("验收"));
        for quiet in [
            SessionState::Running,
            SessionState::Idle,
            SessionState::Done,
            SessionState::Failed,
        ] {
            assert!(!quiet.needs_person(), "{} asks nobody", quiet.label());
        }
    }

    /// A review row must name the work waiting on the person, and still start
    /// with the `◆` glyph the column scans for. The bare word said only that
    /// somebody owed an acceptance.
    #[test]
    fn a_review_row_label_names_the_work_and_keeps_the_glyph() {
        let row = SessionRow {
            id: "s5".to_string(),
            backend: "aish".to_string(),
            task: "⑤ deploy".to_string(),
            state: SessionState::Review,
            ctx_percent: 0.5,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        };
        let label = row.state_label();
        assert!(label.starts_with('◆'), "the glyph leads: {label:?}");
        assert!(label.contains("待验收"), "{label:?}");
        assert!(label.contains("deploy"), "names the work: {label:?}");

        // Every other lifecycle keeps its bare word: only a wait owes an
        // explanation of *what* it waits on.
        let bare = SessionRow {
            state: SessionState::Running,
            ..row.clone()
        };
        assert_eq!(bare.state_label(), "running");
        let idle = SessionRow {
            state: SessionState::Idle,
            ..row
        };
        assert_eq!(idle.state_label(), "idle");
    }

    /// A label never ends in a bare separator: a wait with no tool name says
    /// its state alone, and a review with no task title falls back to the row
    /// id so it is still identifiable.
    #[test]
    fn a_wait_with_nothing_to_name_keeps_a_usable_label() {
        let row = SessionRow {
            id: "s1".to_string(),
            backend: "aish".to_string(),
            task: String::new(),
            state: SessionState::Review,
            ctx_percent: 0.0,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        };
        assert_eq!(row.state_label(), "◆ 待验收 · s1");
        let waiting = SessionRow {
            state: SessionState::Waiting,
            ..row
        };
        assert_eq!(waiting.state_label(), "◆ 等审批");
        let answered = SessionRow {
            state: SessionState::Answer,
            tool: "  ".to_string(),
            ..waiting
        };
        assert_eq!(answered.state_label(), "◆ 等回答");
    }

    /// A vanished row hands the cursor to the row that slid into its slot, not
    /// to the oldest row of the section (§3: 同段相邻条目).
    #[test]
    fn a_vanished_side_row_hands_the_cursor_to_its_neighbour() {
        let mut panel = Panel::default();
        panel.set_side_items(items(&[
            (Section::Auto, "a1"),
            (Section::Auto, "a2"),
            (Section::Auto, "a3"),
            (Section::Sessions, "s1"),
        ]));
        panel.side_sel = Some("a2".to_string());
        panel.side_anchor = Some(Section::Auto);
        // `a2` disappears: `a3` now occupies its slot and takes the cursor.
        panel.set_side_items(items(&[
            (Section::Auto, "a1"),
            (Section::Auto, "a3"),
            (Section::Sessions, "s1"),
        ]));
        assert_eq!(panel.side_sel.as_deref(), Some("a3"));

        // The last row of a section vanishes: step up to the one above it.
        panel.side_sel = Some("a3".to_string());
        panel.side_anchor = Some(Section::Auto);
        panel.set_side_items(items(&[(Section::Auto, "a1"), (Section::Sessions, "s1")]));
        assert_eq!(panel.side_sel.as_deref(), Some("a1"), "no neighbour below");
    }

    /// A `ChatWindow` as the layout would report it.
    fn window(total: usize, scrolled: u16, max_scroll: u16, card_hidden: bool) -> ChatWindow {
        ChatWindow {
            total,
            scrolled,
            max_scroll,
            card_hidden,
            anchor: None,
        }
    }

    /// A manual scroll starts from the row that is on screen, not from the
    /// anchor: a pinned card offsets the window while `chat_scroll` is still
    /// zero, so reading the anchor would jump the view by the pin offset.
    #[test]
    fn a_manual_scroll_starts_from_the_painted_row() {
        let mut panel = Panel::default();
        // The layout painted a window 7 rows up from the bottom.
        panel.sync_chat(&window(100, 7, 70, false));
        assert_eq!(panel.chat_scroll, 7, "the painted scroll is adopted");
        panel.scroll_chat(1);
        assert_eq!(
            panel.chat_scroll, 8,
            "one press moves one row from the view"
        );
        assert!(panel.free_scroll);
        panel.scroll_chat(-1);
        assert_eq!(panel.chat_scroll, 7);
    }

    /// The layout is the authority on where the window ended up: the state
    /// adopts its scroll, bound and visibility wholesale, so the next key acts
    /// on the frame that was painted rather than on a stale anchor.
    #[test]
    fn the_painted_window_is_adopted_wholesale() {
        let mut panel = Panel::default();
        panel.sync_chat(&window(100, 7, 70, true));
        assert_eq!(panel.chat_scroll, 7);
        assert_eq!(panel.chat_max, 70);
        assert!(panel.card_hidden);
        // A later frame that shrank the timeline and brought the card back into
        // view must be adopted too, including the smaller bound.
        panel.sync_chat(&window(40, 3, 10, false));
        assert_eq!(panel.chat_scroll, 3);
        assert_eq!(panel.chat_max, 10);
        assert!(!panel.card_hidden);
    }

    /// The anchor is only recorded while browsing: a window that follows the
    /// end has no row to hold still, and pinning one would freeze it on the
    /// next append.
    #[test]
    fn the_anchor_is_recorded_only_while_browsing() {
        let mut panel = Panel::default();
        let anchor = ChatAnchor {
            text: "line 7".to_string(),
            card_row: 0,
            index: 7,
        };
        let mut painted = window(100, 0, 70, false);
        painted.anchor = Some(anchor.clone());
        panel.sync_chat(&painted);
        assert!(
            panel.chat_anchor.is_none(),
            "following the end must not pin a row"
        );

        panel.chat_scroll = 7;
        panel.free_scroll = true;
        panel.sync_chat(&painted);
        assert_eq!(panel.chat_anchor.as_ref(), Some(&anchor));
    }

    /// `End`/`G` and a hand scroll both clear the card pin, so neither the
    /// selected card nor a stale pin can move a window the person set.
    #[test]
    fn following_and_scrolling_clear_the_card_pin() {
        let mut panel = Panel {
            card_pin: true,
            ..Panel::default()
        };
        panel.follow_chat();
        assert!(!panel.card_pin);
        panel.card_pin = true;
        panel.scroll_chat(1);
        assert!(!panel.card_pin);
    }

    /// Entering CHAT and stepping the card are the two things that may bring a
    /// card into view; a snapshot re-anchoring the selection is not.
    #[test]
    fn only_asking_for_a_card_pins_it() {
        let mut panel = Panel::default();
        panel.apply_snapshot(snapshot(vec![card("a", CardState::Pending)]));
        assert_eq!(panel.card_sel.as_deref(), Some("a"));
        assert!(!panel.card_pin, "a card arriving must not move the view");

        panel.focus_chat();
        assert!(panel.card_pin, "entering CHAT asks to see the card");

        panel.follow_chat();
        assert!(!panel.card_pin);
        panel.step_card(1);
        assert!(panel.card_pin, "stepping asks to see the next card");

        panel.apply_snapshot(snapshot(vec![card("b", CardState::Pending)]));
        assert_eq!(panel.card_sel.as_deref(), Some("b"));
        assert!(!panel.card_pin, "a replacement must not inherit the pin");
    }

    /// `y`/`n` must not decide a card the person cannot see: the visibility is
    /// the frame's, written back after painting, not a guess from the anchor.
    #[test]
    fn the_card_visibility_follows_the_painted_frame() {
        let mut panel = Panel::default();
        panel.sync_chat(&window(100, 7, 70, true));
        assert!(panel.card_hidden, "an off-screen card is not answerable");
        panel.sync_chat(&window(100, 7, 70, false));
        assert!(!panel.card_hidden);
        // A hand scroll re-derives it from the next frame, so the stale flag
        // must not linger and block a card that is now on screen.
        panel.sync_chat(&window(100, 7, 70, true));
        panel.scroll_chat(1);
        assert!(!panel.card_hidden, "the next frame decides visibility");
    }

    fn proactive_row(id: &str) -> ProactiveDecision {
        ProactiveDecision {
            signal_id: id.to_string(),
            category: "watch".to_string(),
            verdict: "act".to_string(),
            silent: false,
            depth: "notify".to_string(),
            outcome: "logged".to_string(),
            suppressed_by: String::new(),
            why: String::new(),
            created_at: "12:00".to_string(),
        }
    }

    fn proactive_snapshot(ids: &[&str]) -> Snapshot {
        Snapshot {
            proactive: ProactiveView {
                mode: "active".to_string(),
                recent_log: ids.iter().map(|id| proactive_row(id)).collect(),
                ..ProactiveView::default()
            },
            ..Snapshot::default()
        }
    }

    #[test]
    fn proactive_recent_is_bounded_to_the_last_ten() {
        let ids: Vec<String> = (0..15).map(|n| format!("sig-{n}")).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let snapshot = proactive_snapshot(&refs);
        let recent = snapshot.proactive.recent();
        assert_eq!(recent.len(), PROACTIVE_RECENT_LIMIT);
        assert_eq!(recent.first().unwrap().signal_id, "sig-5");
        assert_eq!(recent.last().unwrap().signal_id, "sig-14");
    }

    #[test]
    fn proactive_selection_follows_the_newest_and_steps() {
        let mut panel = Panel::default();
        panel.apply_snapshot(proactive_snapshot(&["a", "b", "c"]));
        panel.open_proactive();
        assert!(panel.overlay_open());
        assert_eq!(
            panel.selected_proactive().map(|row| row.signal_id.as_str()),
            Some("c"),
            "opening selects the newest decision"
        );
        panel.step_proactive(-1);
        assert_eq!(
            panel.selected_proactive().map(|row| row.signal_id.as_str()),
            Some("b")
        );
        panel.step_proactive(-1);
        panel.step_proactive(-1);
        assert_eq!(
            panel.selected_proactive().map(|row| row.signal_id.as_str()),
            Some("a"),
            "stepping clamps at the oldest decision"
        );
        panel.step_proactive(1);
        panel.step_proactive(5);
        assert_eq!(
            panel.selected_proactive().map(|row| row.signal_id.as_str()),
            Some("c"),
            "stepping clamps at the newest decision"
        );

        // The selected row is gone from the next snapshot: the panel follows
        // the newest row instead of keeping a stale selection.
        panel.step_proactive(-1);
        panel.apply_snapshot(proactive_snapshot(&["d", "e"]));
        assert_eq!(
            panel.selected_proactive().map(|row| row.signal_id.as_str()),
            Some("e")
        );
    }

    #[test]
    fn an_empty_proactive_log_selects_nothing() {
        let mut panel = Panel::default();
        panel.apply_snapshot(proactive_snapshot(&[]));
        panel.open_proactive();
        assert!(panel.selected_proactive().is_none());
        assert!(panel.selected_proactive_index().is_none());
        panel.step_proactive(1);
        assert!(panel.selected_proactive().is_none());
        panel.close_overlays();
        assert!(!panel.overlay_open());
        assert!(panel.proactive_panel.is_none());
    }
}
