use crate::card::{card_token_budget, limit_tokens, ResultCard};
use crate::domain::{ReportState, ThreadKey, Ticket};
use crate::stage::{ticket_stage_in, PersonAction, Stage};

use super::session::{SessionLifecycle, SessionWait};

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
