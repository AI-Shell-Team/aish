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
