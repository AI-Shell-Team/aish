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
