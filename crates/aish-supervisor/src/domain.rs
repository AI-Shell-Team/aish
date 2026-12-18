//! Domain types for authorized work.
//!
//! The vocabulary adapts the one from the supervisor design:
//! dsh-superagent. Only concepts the work needs are here: a business need
//! becomes an attribute of one of these types rather than a new type.
//!
//! The one rule that shapes everything else: **a ticket's stage is derived,
//! never stored.** Storing it would let the store and the code disagree.

use std::fmt;

/// Who produced a trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Actor {
    /// The person at the keyboard.
    #[default]
    User,
    /// A background task reporting completion.
    Task,
    /// A sub-agent reporting back.
    Agent,
    /// The supervisor itself (a retry it scheduled).
    System,
}

impl Actor {
    /// Whether a person produced this.
    pub fn is_human(self) -> bool {
        matches!(self, Actor::User)
    }
}

/// What kind of event a trigger is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TriggerKind {
    /// The user asked for something.
    UserAsk,
    /// A background task finished.
    TaskDone,
    /// A sub-agent returned a result.
    AgentReport,
    /// A person answered a question the worker asked.
    UserAnswer,
    /// A timer the user registered fired. Authorized like a user ask: the
    /// person set it up on purpose, even though it fires while nobody types.
    Timer,
    /// The supervisor's proactive plane decided to open work. Always carried
    /// with `Actor::System` and an inferred mandate.
    Proactive,
}

/// One immutable event.
///
/// `id` is content-addressed by the caller so the same event can never create
/// two tickets; `intake` is the only path into the domain.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Trigger {
    /// Content-addressed id, stable across restarts.
    pub id: String,
    /// What happened.
    pub kind: TriggerKind,
    /// Who caused it.
    pub actor: Actor,
    /// The event's text, as the actor wrote it.
    pub text: String,
    /// The thread it belongs to (a conversation, a ticket's follow-ups).
    pub thread: ThreadKey,
    /// Acceptance criteria the requester stated for this event. Empty for a
    /// plain ask; a trigger that carries them must have them reach the
    /// ticket, because the judge and the review card check work against them.
    #[serde(default)]
    pub acceptance: Vec<String>,
    /// When it happened, in the caller's clock.
    pub at: u64,
}

impl Trigger {
    /// Whether a person produced this trigger.
    pub fn is_human(&self) -> bool {
        self.actor.is_human()
    }
}

/// Identity of a thread: triggers in time order share one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize)]
pub struct ThreadKey(pub String);

impl fmt::Display for ThreadKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How strong the basis for an authorization is.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum Strength {
    /// Derived from context; the work must stay small and in scope.
    Inferred,
    /// The person asked for it.
    Explicit,
}

/// Why a mandate exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Basis {
    /// The person asked directly.
    Direct,
    /// A follow-up on a thread that already has an open ticket.
    Followup,
    /// The supervisor's proactive policy opened the work; the mandate is
    /// always inferred and cannot broaden beyond the policy's request.
    Proactive,
}

/// What an accept grants. Immutable.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Mandate {
    /// How strong the basis is.
    pub strength: Strength,
    /// Why it was granted.
    pub basis: Basis,
    /// The scope the work may cover, as one line.
    pub scope: String,
}

impl Mandate {
    /// Whether this mandate allows acting beyond the literal request.
    pub fn allows_breadth(&self) -> bool {
        self.strength == Strength::Explicit
    }
}

/// The outcome of an evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Start work, with this mandate.
    Accept(Mandate),
    /// Do nothing, for this reason.
    Ignore(String),
    /// Stop the ticket this trigger belongs to.
    Stop(String),
}

/// A structured status report from a worker.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Report {
    /// What the worker is saying.
    pub state: ReportState,
    /// One line of detail.
    pub summary: String,
    /// A question that blocks progress, if any.
    ///
    /// Only a question here can move a ticket to `person/answer`; free text is
    /// never parsed for "is this a question".
    pub question: Option<String>,
    /// Whether this verdict came from the supervisor's own review of the
    /// worker's result, as opposed to the worker reporting its own trouble.
    ///
    /// The difference decides who acts next. Work that *ran and fell short* is
    /// worth retrying automatically, because the same instruction with the
    /// reviewer's reason attached may well succeed. Work that could not run at
    /// all has told the person something they may need to act on, and replaying
    /// it silently would hide that.
    pub reviewed: bool,
}

/// The state a report carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ReportState {
    /// Still working.
    Progress,
    /// Turn ended; ready for the next input.
    Waiting,
    /// Finished; waiting for review.
    Ready,
    /// Cannot continue.
    Blocked,
    /// Failed.
    Failed,
    /// Found nothing to do.
    Dropped,
}

/// Assignment lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum AssignmentState {
    /// Created, not yet launched.
    #[default]
    Pending,
    /// A worker is running it.
    Running,
    /// The process died while this assignment was running.
    ///
    /// A restored `Running` assignment is a lie: nothing is running it any
    /// more. Naming the state lets the supervisor re-dispatch it instead of
    /// showing a ticket that works forever with no worker behind it.
    Interrupted,
    /// Over.
    Ended,
}

/// The binding of a ticket to one worker.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Assignment {
    /// Stable id.
    pub id: String,
    /// Lifecycle.
    pub state: AssignmentState,
    /// The most recent report.
    pub report: Option<Report>,
    /// Who ran it: `aish`, or an external agent's name.
    ///
    /// The panel shows this on the ticket's card, because which agent did the
    /// work is the first thing a person checks when a result looks wrong. Empty
    /// until a worker is chosen.
    pub worker: String,
}

/// Context delivered to a ticket.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TicketInput {
    /// The trigger that carries it.
    pub trigger_id: String,
    /// The text handed to the worker, as the actor wrote it.
    pub text: String,
    /// Whether a worker has taken it up.
    pub read: bool,
}

/// Provenance of a ticket opened by the proactive plane.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProactiveOrigin {
    /// The signal that justified this ticket.
    pub signal_id: String,
    /// The category policy that allowed it.
    pub category: crate::proactive::ProactiveCategory,
    /// How many proactive hops from a person's request this ticket is.
    #[serde(default)]
    pub chain_depth: u8,
}

/// A unit of authorized work.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Ticket {
    /// Stable id, derived from the accepting trigger.
    pub id: String,
    /// One-line title, taken from the trigger.
    pub title: String,
    /// Why it may be done.
    pub mandate: Mandate,
    /// The thread it lives on.
    pub thread: ThreadKey,
    /// Whether it is over.
    pub ended: bool,
    /// Ticket ids this one waits on. A ticket with unfinished prereqs stays
    /// queued without consuming a worker slot (same semantics as a `Later`,
    /// never counted as a failure). Empty for an independent ticket.
    pub prereqs: Vec<String>,
    /// Dispatch order among ready tickets: higher runs first.
    ///
    /// A person's own request and a planner's steps populate it; `0` is the
    /// default so tickets that never set one keep plain arrival order.
    pub priority: u8,
    /// Criteria the result must meet, as stated by whoever asked.
    ///
    /// Empty means the ask stated none, which is not the same as "anything
    /// passes": a checker with no criteria can only judge the ticket's goal.
    pub acceptance: Vec<String>,
    /// Unix seconds of the last sign of life: a dispatch, a report, or a new
    /// line of worker output.
    ///
    /// The watchdog reaps a ticket that is *working* (a live turn) while this
    /// timestamp is older than the configured stall timeout. `0` means nothing
    /// has been observed yet, which is never treated as a stall.
    pub last_progress_at: u64,
    /// Unix seconds of the moment the ticket was created.
    ///
    /// Unlike [`Self::last_progress_at`] this never moves: it is what "this
    /// ticket has been running for four minutes" is computed from, on the
    /// detail overlay's 耗时 line. Restored tickets keep it, so a restart does
    /// not restart the clock.
    #[serde(default)]
    pub started_at: u64,
    /// How many attempts this ticket has spent past its first one.
    ///
    /// Two things spend it: the watchdog's stall re-dispatch (see
    /// [`crate::watchdog`]) and the automatic retry of a reviewed failure. It
    /// is one budget on purpose — a ticket that keeps failing and a ticket that
    /// keeps wedging both mean "this is not working", and after `max_attempts`
    /// the ticket is failed and handed to a person instead of running forever.
    pub attempts: u8,
    /// Unix seconds before which no new turn may be dispatched.
    ///
    /// A re-dispatch is scheduled with a delay that grows with `attempts`, so a
    /// worker that failed on a transient cause is not restarted in the same
    /// millisecond it died: the effect stays queued and the dispatch gate
    /// refuses it until this moment. `0` means "no backoff".
    #[serde(default)]
    pub retry_at: u64,
    /// A question waiting for a person.
    pub attention: Option<String>,
    /// Its assignments, oldest first.
    pub assignments: Vec<Assignment>,
    /// Context handed to it.
    pub inputs: Vec<TicketInput>,
    /// The bounded result card of the last finished turn.
    ///
    /// The raw report summary is prose of arbitrary length; a session people
    /// revisit weeks later must not grow the store with it. The card is the
    /// durable record, and a restored ticket hands it to its worker instead of
    /// replaying a transcript (one ticket, one turn).
    #[serde(default)]
    pub card: Option<crate::card::ResultCard>,
    /// Whether a worker answered and is still listening for another message.
    ///
    /// A separate flag rather than a report state, because the ticket has *not*
    /// finished: nothing is waiting for review, and a `ready` report here would
    /// put the board into "accept this work" for a conversation that is still
    /// going. Cleared when the worker ends, when the idle timeout closes it, or
    /// when a person accepts the answer as the result.
    #[serde(default)]
    pub conversing: bool,
    /// Set when the proactive plane opened this ticket; `None` for person or
    /// planner work. Defaulted so old tickets load without an origin.
    #[serde(default)]
    pub origin: Option<ProactiveOrigin>,
    /// Whether a person approved this direct command (proactive ask card).
    /// A ticket is direct only when its creating input carries a direct-command
    /// trigger prefix; approval may pass a confirmation-required security
    /// decision, while High/blocked commands are still refused.
    #[serde(default)]
    pub direct_command_approved: bool,
}

impl Ticket {
    /// The most recent assignment, if any.
    pub fn latest_assignment(&self) -> Option<&Assignment> {
        self.assignments.last()
    }

    /// The most recent report, if any.
    ///
    /// A trailing row is authoritative only while it is *live*: a running or
    /// pending assignment has not reported yet, and reading past it would hand
    /// a review the previous turn's result as though it were this one.
    ///
    /// Any other trailing row that carries no report — a crashed turn, a
    /// persona-cancelled one — must not hide the last real result behind it.
    /// It used to: a ticket with `[ended/ready, interrupted/no-report]` read as
    /// "no report at all", staged as `Interrupted`, and could never be accepted
    /// or reviewed, even though its work was finished and its card was on the
    /// board. Scanning back past that row is what lets the finished work be
    /// judged (a crash is not a verdict).
    pub fn latest_report(&self) -> Option<&Report> {
        let live = self.assignments.last().is_some_and(|assignment| {
            matches!(
                assignment.state,
                AssignmentState::Running | AssignmentState::Pending
            )
        });
        if live {
            return self.latest_assignment().and_then(|a| a.report.as_ref());
        }
        self.assignments
            .iter()
            .rev()
            .find_map(|a| a.report.as_ref())
    }

    /// Whether a report is waiting on a person and nobody has spoken since.
    ///
    /// A person's message returns the ticket to the worker, which is what makes
    /// `blocked`/`failed` recoverable without a "restart" command. The input
    /// that created the ticket is *not* such a message: it is the task, not a
    /// follow-up, so it is skipped by index rather than counted.
    pub fn waits_for_person(&self) -> bool {
        let Some(report) = self.latest_report() else {
            return false;
        };
        if !matches!(report.state, ReportState::Blocked | ReportState::Failed) {
            return false;
        }
        // `inputs[0]` is the creating ask; anything after it is a follow-up.
        !self.inputs.iter().skip(1).any(|input| !input.read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trigger() -> Trigger {
        Trigger {
            id: "t-1".to_string(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: "ship the report".to_string(),
            thread: ThreadKey("th".to_string()),
            acceptance: vec!["the return code is shown".to_string()],
            at: 7,
        }
    }

    #[test]
    fn a_trigger_carries_its_acceptance_criteria_on_the_wire() {
        let json = serde_json::to_value(trigger()).expect("serializes");
        assert_eq!(
            json["acceptance"],
            serde_json::json!(["the return code is shown"])
        );
    }

    #[test]
    fn a_trigger_without_acceptance_still_deserializes() {
        // Clients older than the field send no `acceptance` key; a missing one
        // must mean "the ask stated no criteria", not a decode error.
        let json = serde_json::json!({
            "id": "t-2",
            "kind": "UserAsk",
            "actor": "User",
            "text": "ship it",
            "thread": "th",
            "at": 3,
        });
        let decoded: Trigger = serde_json::from_value(json).expect("decodes");
        assert!(decoded.acceptance.is_empty());
        assert_eq!(decoded.id, "t-2");
    }

    #[test]
    fn acceptance_round_trips_through_serde() {
        let decoded: Trigger =
            serde_json::from_str(&serde_json::to_string(&trigger()).unwrap()).expect("decodes");
        assert_eq!(decoded, trigger());
    }
}
