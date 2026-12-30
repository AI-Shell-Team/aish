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

pub(super) fn proactive_index(
    recent: &[ProactiveDecision],
    selected: Option<&str>,
) -> Option<usize> {
    match selected {
        Some(id) => recent.iter().rposition(|row| row.signal_id == id),
        None => recent.len().checked_sub(1),
    }
}
