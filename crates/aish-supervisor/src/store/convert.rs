use crate::domain::{AssignmentState, Basis, ReportState, Strength};

pub(super) struct TicketSeed {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) thread: String,
    pub(super) strength: String,
    pub(super) basis: String,
    pub(super) scope: String,
    pub(super) ended: bool,
    pub(super) attention: Option<String>,
    pub(super) prereqs: Vec<String>,
    pub(super) priority: u8,
    pub(super) acceptance: Vec<String>,
    pub(super) last_progress_at: u64,
    pub(super) started_at: u64,
    pub(super) attempts: u8,
    pub(super) card: Option<crate::card::ResultCard>,
    pub(super) conversing: bool,
    pub(super) origin: Option<crate::domain::ProactiveOrigin>,
    pub(super) direct_command_approved: bool,
}

pub(super) fn strength_name(strength: Strength) -> &'static str {
    match strength {
        Strength::Explicit => "explicit",
        Strength::Inferred => "inferred",
    }
}

pub(super) fn parse_strength(raw: &str) -> Strength {
    match raw {
        "explicit" => Strength::Explicit,
        _ => Strength::Inferred,
    }
}

pub(super) fn basis_name(basis: Basis) -> &'static str {
    match basis {
        Basis::Direct => "direct",
        Basis::Followup => "followup",
        Basis::Proactive => "proactive",
    }
}

pub(super) fn parse_basis(raw: &str) -> Basis {
    match raw {
        "direct" => Basis::Direct,
        "proactive" => Basis::Proactive,
        _ => Basis::Followup,
    }
}

pub(super) fn assignment_state_name(state: AssignmentState) -> &'static str {
    match state {
        AssignmentState::Pending => "pending",
        AssignmentState::Running => "running",
        AssignmentState::Interrupted => "interrupted",
        AssignmentState::Ended => "ended",
    }
}

pub(super) fn parse_assignment_state(raw: &str) -> AssignmentState {
    match raw {
        "running" => AssignmentState::Running,
        "interrupted" => AssignmentState::Interrupted,
        "ended" => AssignmentState::Ended,
        _ => AssignmentState::Pending,
    }
}

pub(super) fn report_state_name(state: ReportState) -> &'static str {
    match state {
        ReportState::Progress => "progress",
        ReportState::Waiting => "waiting",
        ReportState::Ready => "ready",
        ReportState::Blocked => "blocked",
        ReportState::Failed => "failed",
        ReportState::Dropped => "dropped",
    }
}

pub(super) fn parse_report_state(raw: &str) -> ReportState {
    match raw {
        "progress" => ReportState::Progress,
        "waiting" => ReportState::Waiting,
        "ready" => ReportState::Ready,
        "blocked" => ReportState::Blocked,
        "failed" => ReportState::Failed,
        _ => ReportState::Dropped,
    }
}
