use crate::domain::Ticket;

/// Everything worth keeping across a restart.
///
/// The new fields carry `serde(default)` so a document written before they
/// existed still loads: an upgrade must not lose a person's tickets because a
/// field appeared later.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Persisted {
    /// Tickets, in creation order.
    pub tickets: Vec<Ticket>,
    /// Effects that were queued but not yet dispatched, as `(kind, ticket)`.
    pub effects: Vec<(String, String)>,
    /// Timers the user registered; fire on the daemon's clock.
    pub timers: Vec<TimerSpec>,
    /// Approval questions and their answers, oldest first.
    #[serde(default)]
    pub decisions: Vec<crate::decision::Decision>,
    /// Monitored values as of the last sampling pass.
    #[serde(default)]
    pub watch: Vec<crate::watch::WatchItem>,
    /// The supervisor's own lines in the conversation, oldest first. Kept so a
    /// restart does not erase the conversation the person was reading.
    #[serde(default)]
    pub notices: Vec<crate::notice::Notice>,
    /// What the exploration plugin has proposed and been refused. Defaulted so a
    /// store written before the plugin existed loads with an empty memory, which
    /// is the same state a fresh daemon starts from.
    #[serde(default)]
    pub explore: crate::explore::ExploreMemory,
    /// Consecutive failures and the pause state per timer id. Defaulted so a
    /// store written before it loads every timer as healthy, which is what its
    /// past fires say nothing about.
    #[serde(default)]
    pub timer_health: std::collections::HashMap<String, TimerHealth>,
    /// Standing approvals given for one ticket. Defaulted so a store written
    /// before scopes existed loads with none — every past answer was once-only.
    #[serde(default)]
    pub grants: Vec<crate::decision::ApprovalGrant>,
    /// Proactive decision-plane runtime state. Defaulted so a store written
    /// before the proactive plane existed loads as an empty state.
    #[serde(default)]
    pub proactive_state: crate::proactive::ProactiveState,
    /// Proactive audit log, oldest first. Bounded by
    /// [`crate::proactive::PROACTIVE_LOG_KEEP`].
    #[serde(default)]
    pub proactive_log: Vec<crate::proactive::ProactiveLogEntry>,
    /// Bounded run history per timer id, oldest first.
    #[serde(default)]
    pub timer_runs: std::collections::BTreeMap<String, Vec<TimerRun>>,
    /// Lifetime completed-run totals per timer id. Kept apart from the bounded
    /// history so `runs` reports the real count.
    #[serde(default)]
    pub timer_run_totals: std::collections::BTreeMap<String, u64>,
}

/// One completed run of a timer, kept after its ticket is pruned.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TimerRun {
    pub ticket_id: String,
    pub title: String,
    pub started_at: u64,
    pub ended_at: u64,
    pub outcome: String,
    pub detail: String,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct TimerHistoryPayload {
    #[serde(default)]
    pub(super) runs: std::collections::BTreeMap<String, Vec<TimerRun>>,
    #[serde(default)]
    pub(super) totals: std::collections::BTreeMap<String, u64>,
}

/// How one timer has been doing: failures in a row, and whether that paused it.
///
/// Kept beside the timer rather than inside [`TimerSpec`] so a timer's schedule
/// stays a fact the person registered, and "it has been failing" stays an
/// observation the supervisor made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TimerHealth {
    /// Fires or turns since the last successful turn, counted in a row.
    #[serde(default)]
    pub failures: u32,
    /// Set once the fatigue limit is reached. A muted timer is not fired at all
    /// until the person registers it again, which resets this.
    #[serde(default)]
    pub muted: bool,
}

/// What a timer's task text means.
///
/// The two kinds differ in *what the text is*, and that difference is the whole
/// reason the board can show them apart: a command is a literal line the
/// worker must run verbatim, while a goal is an instruction the worker
/// interprets. Neither kind authorizes anything on its own — a fired timer
/// becomes a ticket, and the ticket's worker still goes through the same
/// approval gate as work a person typed. A `Command` timer therefore cannot
/// turn `rm -rf /` into an unapproved execution: it makes the command
/// *explicit*, not *pre-approved*.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TimerKind {
    /// The task is a shell command line, run verbatim.
    Command,
    /// The task is an instruction for a worker. Default: every timer written
    /// before the kinds existed was one of these.
    #[default]
    Goal,
}

impl TimerKind {
    /// The wire/config name.
    pub fn as_str(self) -> &'static str {
        match self {
            TimerKind::Command => "command",
            TimerKind::Goal => "goal",
        }
    }

    /// The one-word label the AUTO row prints.
    pub fn label(self) -> &'static str {
        match self {
            TimerKind::Command => "cmd",
            TimerKind::Goal => "goal",
        }
    }
}

impl std::str::FromStr for TimerKind {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "command" | "cmd" => Ok(TimerKind::Command),
            "goal" | "ai" => Ok(TimerKind::Goal),
            other => Err(format!("unknown timer kind: {other} (command|goal)")),
        }
    }
}

/// Trigger id prefix marking a literal command timer ticket, whose input is
/// executed directly by the runtime instead of through an LLM worker.
pub const TIMER_COMMAND_TRIGGER_PREFIX: &str = "timer-command-";

/// Trigger id prefix marking a proactive direct-command ticket, also executed
/// without an LLM worker.
pub const PROACTIVE_COMMAND_TRIGGER_PREFIX: &str = "proactive-command-";

/// Whether a ticket input trigger is a literal command executed by the runtime.
pub fn is_direct_command_trigger(trigger_id: &str) -> bool {
    trigger_id.starts_with(TIMER_COMMAND_TRIGGER_PREFIX)
        || trigger_id.starts_with(PROACTIVE_COMMAND_TRIGGER_PREFIX)
}

/// A periodic task the user registered. Content-addressed `id` makes re-registering
/// the same schedule a no-op, and the daemon's scheduler turns a due timer into
/// a `TriggerKind::Timer` fire.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TimerSpec {
    /// Content-addressed id (schedule + task text).
    pub id: String,
    /// The task text, fired as the trigger's text.
    pub task: String,
    /// Seconds between fires.
    pub every_seconds: u64,
    /// Thread the fired triggers belong to (the registration's session).
    pub thread: String,
    /// Next due time, in the daemon's clock (unix seconds).
    pub next_due: u64,
    /// What `task` is: a literal command or an instruction. Defaulted so a
    /// store written before the kinds existed loads as `Goal`, which is what
    /// every timer written then actually was.
    #[serde(default)]
    pub kind: TimerKind,
    /// Whether this fires once at `next_due` and is then gone.
    ///
    /// A periodic timer is the shape the first scheduler had, and a person
    /// asking for "今天 17 点" has no period at all: `every_seconds` is zero
    /// and ignored here. Defaulted so every stored row keeps its meaning.
    #[serde(default)]
    pub once: bool,
    /// Acceptance criteria the fired ticket is reviewed against.
    ///
    /// A timer ticket has no planner round at fire time, so without this the
    /// reviewer received an empty criterion list and could only judge the goal
    /// conservatively. Defaulted so stores and clients written before the
    /// field keep loading as "no criteria".
    #[serde(default)]
    pub acceptance: Vec<String>,
}

impl TimerSpec {
    /// The task as the fired ticket's title and input text.
    ///
    /// A `Goal` and a `Command` both hand over the person's own words. A
    /// command timer is executed directly by the runtime, without an LLM or
    /// aish-exec, so the literal command is both the title and the mandate.
    pub fn trigger_text(&self) -> String {
        self.task.clone()
    }

    /// The period as a person reads it (`30m`, `2h`, `1d`).
    pub fn period_label(&self) -> String {
        period_label(self.every_seconds)
    }
}

/// Seconds as a compact period label.
///
/// Whole units only, largest first: a 90 s timer reads `1m` rather than
/// `1.5m`, because the label sits in a fixed-width column and a fraction would
/// push the next column off the row.
pub fn period_label(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3_599 => format!("{}m", seconds / 60),
        3_600..=86_399 => format!("{}h", seconds / 3_600),
        _ => format!("{}d", seconds / 86_400),
    }
}
