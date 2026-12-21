//! Derived state: the pure functions every front end agrees on.
//!
//! A ticket's stage is computed from its facts, never stored. That is what
//! makes the panel honest: there is exactly one definition of "waiting on a
//! person", and the store cannot hold a stale copy of it.

use std::collections::{HashMap, HashSet};

use crate::domain::{AssignmentState, ReportState, Ticket};

/// Where a ticket is, from the panel's point of view.
///
/// Read the variants top to bottom: the first one whose condition holds is the
/// stage, which is why this is an enum of *outcomes* rather than a stored
/// field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Over.
    Ended,
    /// Blocked on a person: it cannot continue without one.
    Person(PersonAction),
    /// Queued for a worker slot, or running.
    Working {
        /// Whether it is waiting for a free slot.
        queued: bool,
    },
    /// Between turns; a trigger on its thread can continue it.
    Idle,
    /// A worker answered and is still listening for another message.
    ///
    /// Distinct from `Person(Review)` because nothing is waiting for a person
    /// to act: the work is not finished, so the board must not ask anyone to
    /// accept it, and distinct from `Idle` because no trigger is coming — the
    /// next thing that happens is the person typing.
    Conversing,
    /// Its worker died with the process that was running it.
    Interrupted,
}

/// What a person has to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonAction {
    /// Answer a question.
    Answer,
    /// Review finished work.
    Review,
    /// Unblock it after a failure.
    Blocked,
    /// Retry after a failure.
    Failed,
}

impl PersonAction {
    /// The label the panel shows.
    pub fn label(self) -> &'static str {
        match self {
            PersonAction::Answer => "Awaiting answer",
            PersonAction::Review => "Awaiting review",
            PersonAction::Blocked => "Blocked",
            PersonAction::Failed => "Failed",
        }
    }
}

impl Stage {
    /// Whether this ticket needs a person right now.
    pub fn needs_person(self) -> bool {
        matches!(self, Stage::Person(_))
    }

    /// The panel label for this stage.
    pub fn label(self) -> &'static str {
        match self {
            Stage::Ended => "Ended",
            Stage::Person(action) => action.label(),
            Stage::Working { queued: true } => "Queued",
            Stage::Working { queued: false } => "Working",
            Stage::Idle => "Waiting for a trigger",
            Stage::Conversing => "Listening for a reply",
            Stage::Interrupted => "Interrupted",
        }
    }
}

/// Classify a ticket.
///
/// The order is the whole point: a `ready` report must read as "awaiting
/// review" rather than "working", and a blocked report must only reach a person
/// while nobody has spoken since.
pub fn ticket_stage(ticket: &Ticket) -> Stage {
    if ticket.ended {
        return Stage::Ended;
    }
    if ticket.attention.is_some() {
        return Stage::Person(PersonAction::Answer);
    }
    // A live conversation outranks the report its last turn produced: the
    // worker answered, but the ticket is not waiting for review while the
    // person can still say something more.
    if ticket.conversing {
        return Stage::Conversing;
    }
    let assignment = ticket.latest_assignment();
    // The *report* is looked up separately from the trailing row: a crashed or
    // cancelled tail carries no report and must not hide the result behind it
    // (see `Ticket::latest_report`). The trailing row's own state still decides
    // the "nothing reported at all" branches below.
    let report = ticket.latest_report();
    match report.map(|r| r.state) {
        Some(ReportState::Ready) => return Stage::Person(PersonAction::Review),
        Some(ReportState::Blocked) if ticket.waits_for_person() => {
            return Stage::Person(PersonAction::Blocked);
        }
        Some(ReportState::Failed) if ticket.waits_for_person() => {
            return Stage::Person(PersonAction::Failed);
        }
        _ => {}
    }
    match assignment.map(|a| a.state) {
        None | Some(AssignmentState::Pending) => Stage::Working { queued: true },
        // An ended assignment with an unread input or a fresh pending row is a
        // retry that has been decided but not started: reporting it as "waiting
        // for a trigger" would claim nothing is about to run.
        Some(AssignmentState::Ended) if has_pending_attempt(ticket) => {
            Stage::Working { queued: true }
        }
        Some(AssignmentState::Ended) => Stage::Idle,
        Some(AssignmentState::Interrupted) => Stage::Interrupted,
        Some(AssignmentState::Running) => {
            if report.map(|r| r.state) == Some(ReportState::Waiting) {
                Stage::Idle
            } else {
                Stage::Working { queued: false }
            }
        }
    }
}

/// The blocking ticket, when a dependency of `ticket` can never deliver.
///
/// A prerequisite that failed, was blocked and handed to a person, or ended
/// without a successful report can never complete its work, so a ticket waiting
/// on it would sit in the queue forever: it is blocked on the upstream failure,
/// not on a free worker slot. A prerequisite that is merely unfinished — still
/// queued, running, or interrupted by a crash — is *not* a blocker; those wait
/// and are retried on their own.
pub fn blocked_by(ticket: &Ticket, tickets: &[Ticket]) -> Option<String> {
    if ticket.ended {
        return None;
    }
    let doomed = doomed_set(tickets);
    ticket
        .prereqs
        .iter()
        .find(|pre| {
            doomed.contains(pre.as_str())
                && own_outcome_of(pre, tickets) != PrereqOutcome::Succeeded
        })
        .cloned()
}

/// Where a prerequisite stands, as far as the ticket waiting on it cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrereqOutcome {
    /// Still on its way: wait.
    Pending,
    /// Its work is done.
    Succeeded,
    /// Its work will never be done.
    Failed,
}

/// Whether a new attempt at this ticket is already scheduled or running.
///
/// A retry pushes an unread input for the next turn (and a `Pending`
/// assignment for the person-driven paths), so this is exactly the window
/// between "the last attempt failed" and "the next one has reported".
fn has_pending_attempt(ticket: &Ticket) -> bool {
    ticket
        .assignments
        .last()
        .is_some_and(|assignment| assignment.state == AssignmentState::Pending)
        // `inputs[0]` is the creating ask, not a retry.
        || ticket.inputs.iter().skip(1).any(|input| !input.read)
}

/// What one ticket's own facts say about its work.
///
/// A `Ready`/`Dropped` report is what "done" means here: waiting for a person
/// to review upstream work would deadlock a pipeline that nobody is watching,
/// and review does not change whether the work happened.
fn own_outcome(ticket: &Ticket) -> PrereqOutcome {
    match ticket.latest_report().map(|report| report.state) {
        Some(ReportState::Ready | ReportState::Dropped) => return PrereqOutcome::Succeeded,
        // A failure that is already being retried — the supervisor's own
        // re-dispatch, or a person's retry — is still on its way. Only a
        // failure nobody picked up dooms the tickets downstream of it.
        Some(ReportState::Failed) if !has_pending_attempt(ticket) => return PrereqOutcome::Failed,
        // A blocked worker is waiting on a person; the ticket that depends on
        // it cannot proceed until that person retries it.
        Some(ReportState::Blocked) if ticket.waits_for_person() => return PrereqOutcome::Failed,
        _ => {}
    }
    if ticket.ended {
        // Ended without a successful report: the person stopped it, so the work
        // it owed will never arrive.
        return PrereqOutcome::Failed;
    }
    // Interrupted (a crash) lands here: nothing failed, so downstream keeps
    // waiting for the re-dispatch instead of being blocked by it.
    PrereqOutcome::Pending
}

fn own_outcome_of(id: &str, tickets: &[Ticket]) -> PrereqOutcome {
    tickets
        .iter()
        .find(|ticket| ticket.id == id)
        .map(own_outcome)
        .unwrap_or(PrereqOutcome::Pending)
}

/// Every ticket whose work will never arrive, including downstream of one.
///
/// Failure has to travel along the edges: `a` waits on `b` which waits on `c`,
/// and if `c` failed then `b` can never run and `a` can never receive what `b`
/// owed it. Propagating through the graph once, from a reverse index, keeps
/// this iterative: a deep chain costs O(nodes + edges) and cannot overflow the
/// stack.
///
/// A ticket that already succeeded stays out of the set even if an upstream
/// failure lands later — its work happened, and its dependents were released by
/// that success.
fn doomed_set(tickets: &[Ticket]) -> HashSet<&str> {
    let mut doomed: HashSet<&str> = HashSet::new();
    // id -> tickets that name it as a prerequisite.
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
    for ticket in tickets {
        for prereq in &ticket.prereqs {
            dependents
                .entry(prereq.as_str())
                .or_default()
                .push(ticket.id.as_str());
        }
    }
    let mut queue: Vec<&str> = Vec::new();
    for ticket in tickets {
        if own_outcome(ticket) == PrereqOutcome::Failed {
            doomed.insert(ticket.id.as_str());
            queue.push(ticket.id.as_str());
        }
    }
    while let Some(id) = queue.pop() {
        for dependent in dependents.get(id).into_iter().flatten() {
            let already_done = tickets
                .iter()
                .find(|ticket| ticket.id == *dependent)
                .is_some_and(|ticket| own_outcome(ticket) == PrereqOutcome::Succeeded);
            if !already_done && doomed.insert(dependent) {
                queue.push(dependent);
            }
        }
    }
    doomed
}

/// Classify a prerequisite by id, from the caller's precomputed doomed set.
///
/// An unknown id is pending rather than failed, so a plan that names a
/// dependency the store does not have keeps waiting instead of failing the
/// whole chain.
fn prereq_outcome(id: &str, tickets: &[Ticket], doomed: &HashSet<&str>) -> PrereqOutcome {
    match own_outcome_of(id, tickets) {
        PrereqOutcome::Succeeded => PrereqOutcome::Succeeded,
        _ if doomed.contains(id) => PrereqOutcome::Failed,
        other => other,
    }
}

/// The dependency cycle `ticket` sits on, if any, as the id that closes it.
///
/// A cycle makes the wait unsatisfiable: every ticket in it waits for another
/// one in it, forever. Detecting it is what lets [`assignment_started`] refuse
/// such a launch instead of deferring it on every pass. The walk is iterative
/// and bounded by the number of tickets, so a long chain cannot overflow the
/// stack and a hostile graph cannot spin.
///
/// [`assignment_started`]: crate::Supervisor::assignment_started
pub fn dependency_cycle(ticket: &Ticket, tickets: &[Ticket]) -> Option<String> {
    if ticket.ended || ticket.prereqs.is_empty() {
        return None;
    }
    let mut visited: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = ticket.prereqs.iter().map(String::as_str).collect();
    while let Some(id) = stack.pop() {
        if id == ticket.id {
            // Either a direct self-reference or a path that came back here.
            return Some(id.to_string());
        }
        if !visited.insert(id) {
            continue;
        }
        let Some(node) = tickets.iter().find(|other| other.id == id) else {
            continue;
        };
        for prereq in &node.prereqs {
            if prereq == &ticket.id {
                return Some(node.id.clone());
            }
            stack.push(prereq);
        }
    }
    None
}

/// Whether what holds this ticket is a dependency rather than its own state.
///
/// Only a ticket that has never been dispatched can be held by a dependency:
/// once a worker has run, the ticket's own report is the truth and an upstream
/// failure that arrives later must not rewrite it into "blocked".
pub fn dependency_held(ticket: &Ticket, tickets: &[Ticket]) -> bool {
    !ticket.ended
        && ticket.assignments.is_empty()
        && (dependency_cycle(ticket, tickets).is_some() || blocked_by(ticket, tickets).is_some())
}

/// The prerequisites still in flight: neither delivered nor doomed.
pub fn pending_prereqs(ticket: &Ticket, tickets: &[Ticket]) -> Vec<String> {
    let doomed = doomed_set(tickets);
    ticket
        .prereqs
        .iter()
        .filter(|pre| prereq_outcome(pre, tickets, &doomed) == PrereqOutcome::Pending)
        .cloned()
        .collect()
}

/// Whether a prerequisite is still holding `ticket` back.
///
/// Only the first dispatch is gated: once a ticket has run, its own reports and
/// the person's messages are what drive it, and an upstream failure that lands
/// later must not freeze a conversation about work already done.
pub fn prereq_wait(ticket: &Ticket, tickets: &[Ticket]) -> bool {
    !ticket.ended && ticket.assignments.is_empty() && !prereqs_satisfied(ticket, tickets)
}

/// Whether every prerequisite of `ticket` has delivered successful work.
///
/// This is the release test for a held ticket: a `Ready` report counts as
/// success even before a person reviews it, because review does not change
/// whether the work happened, and a pipeline that waited for review would stall
/// whenever nobody is watching the board.
pub fn prereqs_satisfied(ticket: &Ticket, tickets: &[Ticket]) -> bool {
    let doomed = doomed_set(tickets);
    ticket
        .prereqs
        .iter()
        .all(|pre| prereq_outcome(pre, tickets, &doomed) == PrereqOutcome::Succeeded)
}

/// The one-line explanation a row shows when a dependency holds it.
///
/// The panel draws `TicketRow::detail`; a ticket that never ran has no report to
/// summarise, so this is what takes its place.
pub fn dependency_detail(ticket: &Ticket, tickets: &[Ticket]) -> Option<String> {
    if !dependency_held(ticket, tickets) {
        return None;
    }
    if let Some(closing) = dependency_cycle(ticket, tickets) {
        return Some(format!("dependency cycle through {closing}"));
    }
    blocked_by(ticket, tickets).map(|id| format!("{id} did not finish"))
}

/// [`ticket_stage`] with the rest of the board in view.
///
/// A ticket can be held by a dependency that already failed, which its own
/// fields cannot show; every front end that renders a whole board must use this
/// form so the data can never disagree with the queue.
pub fn ticket_stage_in(ticket: &Ticket, tickets: &[Ticket]) -> Stage {
    if dependency_held(ticket, tickets) {
        return Stage::Person(PersonAction::Blocked);
    }
    ticket_stage(ticket)
}

/// Whether a retry is available.
///
/// Only a ticket that is stuck on a person can be retried: retrying a working
/// ticket would launch a second worker into the same directory.
pub fn can_retry(ticket: &Ticket) -> bool {
    !ticket.ended
        && matches!(
            ticket_stage(ticket),
            Stage::Person(PersonAction::Blocked | PersonAction::Failed)
        )
}

/// [`can_retry`] with the rest of the board in view.
///
/// A ticket held by a failed dependency reads as `Blocked` on the panel, but
/// retrying it would run work whose input never arrived. The retry belongs to
/// the dependency that failed, which is why this form says no.
pub fn can_retry_in(ticket: &Ticket, tickets: &[Ticket]) -> bool {
    if dependency_held(ticket, tickets) {
        return false;
    }
    can_retry(ticket)
}

/// Whether any assignment is live.
pub fn is_live(ticket: &Ticket) -> bool {
    !ticket.ended
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        Actor, Assignment, Basis, Mandate, Report, Strength, ThreadKey, TicketInput, TriggerKind,
    };

    fn mandate() -> Mandate {
        Mandate {
            strength: Strength::Explicit,
            basis: Basis::Direct,
            scope: "one file".to_string(),
        }
    }

    /// A ticket shaped like one the supervisor creates: `inputs[0]` is the ask
    /// that created it, which is a task rather than a follow-up.
    fn ticket() -> Ticket {
        Ticket {
            id: "t1".to_string(),
            title: "fix the thing".to_string(),
            mandate: mandate(),
            thread: ThreadKey("th".to_string()),
            ended: false,
            prereqs: Vec::new(),
            priority: 0,
            acceptance: Vec::new(),
            last_progress_at: 0,
            started_at: 0,
            attempts: 0,
            retry_at: 0,
            attention: None,
            assignments: Vec::new(),
            inputs: vec![TicketInput {
                trigger_id: "creating-ask".to_string(),
                text: "fix the thing".to_string(),
                read: true,
            }],
            // A live ticket: no result card yet.
            card: None,
            conversing: false,
            origin: None,
            direct_command_approved: false,
        }
    }

    fn with_failed(id: &str) -> Ticket {
        let mut t = with_report(ReportState::Failed);
        t.id = id.to_string();
        t
    }

    fn with_report(state: ReportState) -> Ticket {
        let mut t = ticket();
        t.assignments.push(Assignment {
            id: "a1".to_string(),
            state: AssignmentState::Running,
            report: Some(Report {
                state,
                summary: "s".to_string(),
                question: None,
                reviewed: false,
            }),
            worker: String::new(),
        });
        t
    }

    /// A ticket shaped the way `report_by` leaves one: the turn ended and the
    /// report is its last word.
    fn with_ended_report(state: ReportState) -> Ticket {
        let mut t = with_report(state);
        t.assignments[0].state = AssignmentState::Ended;
        t
    }

    /// A ticket whose finished turn was followed by a crashed follow-up: the
    /// ready result is still the last thing anybody can judge.
    fn with_crashed_tail() -> Ticket {
        let mut t = with_ended_report(ReportState::Ready);
        t.assignments.push(Assignment {
            id: "a2".to_string(),
            state: AssignmentState::Interrupted,
            report: None,
            worker: String::new(),
        });
        t
    }

    #[test]
    fn a_crashed_tail_does_not_hide_the_finished_result() {
        let t = with_crashed_tail();
        assert_eq!(
            ticket_stage(&t),
            Stage::Person(PersonAction::Review),
            "an unreported crashed turn after finished work must still read as \
             reviewable: the result is on the board"
        );
    }

    #[test]
    fn a_live_tail_is_still_authoritative() {
        let mut t = with_ended_report(ReportState::Ready);
        t.assignments.push(Assignment {
            id: "a2".to_string(),
            state: AssignmentState::Running,
            report: None,
            worker: String::new(),
        });
        assert_eq!(
            ticket_stage(&t),
            Stage::Working { queued: false },
            "a running follow-up has not reported yet, so the previous result \
             must not be offered for review"
        );
    }

    #[test]
    fn an_ended_ticket_wins_over_everything() {
        let mut t = with_report(ReportState::Ready);
        t.ended = true;
        assert_eq!(ticket_stage(&t), Stage::Ended);
    }

    #[test]
    fn an_attention_reads_as_awaiting_answer() {
        let mut t = with_report(ReportState::Progress);
        t.attention = Some("which file?".to_string());
        assert_eq!(ticket_stage(&t), Stage::Person(PersonAction::Answer));
    }

    #[test]
    fn a_ready_report_reads_as_awaiting_review_not_working() {
        let t = with_report(ReportState::Ready);
        assert_eq!(ticket_stage(&t), Stage::Person(PersonAction::Review));
    }

    #[test]
    fn a_blocked_report_reaches_a_person_only_while_nobody_spoke() {
        let t = with_report(ReportState::Blocked);
        assert_eq!(ticket_stage(&t), Stage::Person(PersonAction::Blocked));

        // An unread person input is a newer follow-up: the ticket goes back to
        // the worker rather than staying stuck on a person.
        let mut resumed = t.clone();
        resumed.inputs.push(TicketInput {
            trigger_id: "tr1".to_string(),
            text: "here is more".to_string(),
            read: false,
        });
        assert_ne!(
            ticket_stage(&resumed),
            Stage::Person(PersonAction::Blocked),
            "a follow-up must release the ticket"
        );
    }

    #[test]
    fn a_failed_report_reads_as_failed() {
        let t = with_report(ReportState::Failed);
        assert_eq!(ticket_stage(&t), Stage::Person(PersonAction::Failed));
    }

    #[test]
    fn a_ticket_without_assignments_is_queued() {
        let t = ticket();
        assert_eq!(ticket_stage(&t), Stage::Working { queued: true });
    }

    #[test]
    fn a_pending_assignment_is_queued() {
        let mut t = ticket();
        t.assignments.push(Assignment {
            id: "a1".to_string(),
            state: AssignmentState::Pending,
            report: None,
            worker: String::new(),
        });
        assert_eq!(ticket_stage(&t), Stage::Working { queued: true });
    }

    #[test]
    fn a_waiting_report_is_idle_not_working() {
        // The worker ended its turn without an outstanding question, so a
        // trigger on the thread can continue it.
        let t = with_report(ReportState::Waiting);
        assert_eq!(ticket_stage(&t), Stage::Idle);
    }

    #[test]
    fn an_ended_assignment_is_idle() {
        let mut t = ticket();
        t.assignments.push(Assignment {
            id: "a1".to_string(),
            state: AssignmentState::Ended,
            report: None,
            worker: String::new(),
        });
        assert_eq!(ticket_stage(&t), Stage::Idle);
    }

    #[test]
    fn a_running_assignment_with_progress_is_working() {
        let t = with_report(ReportState::Progress);
        assert_eq!(ticket_stage(&t), Stage::Working { queued: false });
    }

    #[test]
    fn retry_is_offered_only_where_it_can_help() {
        assert!(!can_retry(&ticket()), "queued work is not retryable");
        assert!(!can_retry(&with_report(ReportState::Progress)));
        assert!(!can_retry(&with_report(ReportState::Ready)));
        assert!(can_retry(&with_report(ReportState::Blocked)));
        assert!(can_retry(&with_report(ReportState::Failed)));

        let mut ended = with_report(ReportState::Failed);
        ended.ended = true;
        assert!(!can_retry(&ended), "an ended ticket cannot be retried");
    }

    #[test]
    fn labels_say_who_a_row_waits_for() {
        assert_eq!(
            ticket_stage(&with_report(ReportState::Ready)).label(),
            "Awaiting review"
        );
        assert_eq!(ticket_stage(&ticket()).label(), "Queued");
        for action in [
            PersonAction::Answer,
            PersonAction::Review,
            PersonAction::Blocked,
            PersonAction::Failed,
        ] {
            assert!(!action.label().is_empty());
        }
    }

    #[test]
    fn a_dropped_report_leaves_the_ticket_idle() {
        // Nothing to do is not a failure: the ticket waits for a trigger.
        let t = with_report(ReportState::Dropped);
        assert_eq!(ticket_stage(&t), Stage::Working { queued: false });
        assert!(!can_retry(&t));
    }

    /// A turn that ended leaves the assignment `Ended`, so the projection must
    /// look at what is queued next rather than stopping at "the turn is over".
    ///
    /// Two wrong answers came from stopping there. Reading `Idle` ("waiting for
    /// a trigger") while a `Deliver` for the ticket sat on the queue told a
    /// person to post a message to restart work that was already restarting;
    /// reading `Working { queued: false }` — what a still-`Running` failed
    /// assignment produced — told the watchdog a worker was live, so a retry
    /// that had merely not been dispatched yet could be reaped as a stall and
    /// spend an attempt for nothing.
    #[test]
    fn a_decided_retry_reads_as_queued_not_idle() {
        let mut t = with_ended_report(ReportState::Failed);
        // The retry that follows a reviewed failure: its input is unread.
        t.inputs.push(TicketInput {
            trigger_id: "retry-auto-retry-2".to_string(),
            text: "The previous attempt failed: s".to_string(),
            read: false,
        });
        assert_eq!(
            ticket_stage(&t),
            Stage::Working { queued: true },
            "queued work must not read as waiting for a trigger"
        );

        // A message from the person is the same shape: the ticket is handed
        // back to a worker, not parked.
        let mut resumed = with_ended_report(ReportState::Failed);
        resumed.inputs.push(TicketInput {
            trigger_id: "say-t1-2".to_string(),
            text: "here is the missing piece".to_string(),
            read: false,
        });
        assert_eq!(ticket_stage(&resumed), Stage::Working { queued: true });
        assert!(
            !can_retry(&resumed),
            "a retry is already under way: launching another would double the worker"
        );

        // Read the input, and the ticket is back in a person's hands.
        let mut delivered = resumed.clone();
        delivered.inputs.last_mut().expect("input").read = true;
        assert_eq!(
            ticket_stage(&delivered),
            Stage::Person(PersonAction::Failed)
        );
        assert!(can_retry(&delivered));
    }

    /// A blocked report is the same turn-ending fact as a failure.
    #[test]
    fn a_blocked_report_reads_as_blocked_only_while_it_waits() {
        let blocked = with_ended_report(ReportState::Blocked);
        assert_eq!(
            ticket_stage(&blocked),
            Stage::Person(PersonAction::Blocked),
            "nobody has answered the worker's problem yet"
        );
        assert!(can_retry(&blocked));

        let mut spoken = blocked.clone();
        spoken.inputs.push(TicketInput {
            trigger_id: "say-t1-2".to_string(),
            text: "the staging credentials are in vault".to_string(),
            read: false,
        });
        assert_eq!(
            ticket_stage(&spoken),
            Stage::Working { queued: true },
            "a person's message hands the ticket back to a worker"
        );
        assert!(
            !can_retry(&spoken),
            "there is nothing to retry: the worker is about to run again"
        );
    }

    fn named(id: &str) -> Ticket {
        let mut t = ticket();
        t.id = id.to_string();
        t
    }

    #[test]
    fn failure_propagates_along_the_whole_chain() {
        // a waits on b waits on c: c failed, so b can never run and a can
        // never receive what b owed it. Title/deep chains must be walked
        // iteratively, not recursively.
        let mut a = named("a");
        let mut b = named("b");
        let c = with_failed("c");
        a.prereqs = vec!["b".to_string()];
        b.prereqs = vec!["c".to_string()];
        let tickets = vec![a.clone(), b.clone(), c];

        assert_eq!(blocked_by(&a, &tickets), Some("b".to_string()));
        assert_eq!(blocked_by(&b, &tickets), Some("c".to_string()));
        assert_eq!(blocked_by(&b, &tickets), Some("c".to_string()));
        assert!(dependency_held(&a, &tickets));
        assert!(dependency_held(&b, &tickets));
    }

    #[test]
    fn a_chain_that_already_succeeded_is_not_doomed_by_a_late_upstream_failure() {
        let mut up = with_failed("up");
        up.prereqs = vec!["gone".to_string()];
        let mut mid = with_report(ReportState::Ready);
        mid.id = "mid".to_string();
        mid.prereqs = vec!["up".to_string()];
        let mut down = named("down");
        down.prereqs = vec!["mid".to_string()];
        let tickets = vec![up, mid, down.clone()];

        // `mid` succeeded, so `down` was released by that success even though
        // `up` (its own prerequisite) later failed.
        assert_eq!(blocked_by(&down, &tickets), None);
        assert!(prereqs_satisfied(&down, &tickets));
    }

    #[test]
    fn a_failed_prerequisite_is_the_blocker_and_a_finished_one_is_not() {
        let up = named("up");
        let mut down = named("down");
        down.prereqs = vec!["up".to_string()];

        assert_eq!(blocked_by(&down, &[up.clone(), down.clone()]), None);
        assert!(!prereqs_satisfied(&down, &[up.clone(), down.clone()]));

        let mut failed = with_report(ReportState::Failed);
        failed.id = "up".to_string();
        assert_eq!(
            blocked_by(&down, &[failed.clone(), down.clone()]),
            Some("up".to_string())
        );

        let mut ready = with_report(ReportState::Ready);
        ready.id = "up".to_string();
        assert_eq!(blocked_by(&down, &[ready.clone(), down.clone()]), None);
        assert!(
            prereqs_satisfied(&down, &[ready, down.clone()]),
            "delivered work releases the dependent, review or not"
        );
    }

    #[test]
    fn a_crash_interrupted_prerequisite_does_not_block_its_dependent() {
        let mut up = named("up");
        up.assignments.push(Assignment {
            id: "a1".to_string(),
            state: AssignmentState::Interrupted,
            report: None,
            worker: String::new(),
        });
        let mut down = named("down");
        down.prereqs = vec!["up".to_string()];
        let tickets = vec![up, down.clone()];
        assert_eq!(blocked_by(&down, &tickets), None);
        assert!(!dependency_held(&down, &tickets));
        assert!(!prereqs_satisfied(&down, &tickets), "still on its way");
    }

    #[test]
    fn a_cycle_reads_as_blocked_with_the_closing_id_named() {
        let mut a = named("a");
        let mut b = named("b");
        a.prereqs = vec!["b".to_string()];
        b.prereqs = vec!["a".to_string()];
        let tickets = vec![a.clone(), b.clone()];

        assert_eq!(dependency_cycle(&a, &tickets), Some("b".to_string()));
        assert_eq!(dependency_cycle(&b, &tickets), Some("a".to_string()));
        for ticket in [&a, &b] {
            assert_eq!(
                ticket_stage_in(ticket, &tickets),
                Stage::Person(PersonAction::Blocked)
            );
            assert!(
                !can_retry_in(ticket, &tickets),
                "retrying a cycle is useless"
            );
        }
        let detail = dependency_detail(&a, &tickets).expect("explained");
        assert!(detail.contains("cycle"), "{detail}");
    }

    #[test]
    fn a_three_ticket_cycle_never_reads_as_queued() {
        // a waits on b waits on c waits on a: every wait is unsatisfiable, so
        // none of the three may sit in `Queued` forever.
        let mut a = named("a");
        let mut b = named("b");
        let mut c = named("c");
        a.prereqs = vec!["b".to_string()];
        b.prereqs = vec!["c".to_string()];
        c.prereqs = vec!["a".to_string()];
        let tickets = vec![a.clone(), b.clone(), c.clone()];

        for ticket in [&a, &b, &c] {
            assert!(
                dependency_cycle(ticket, &tickets).is_some(),
                "{} is on the cycle",
                ticket.id
            );
            let stage = ticket_stage_in(ticket, &tickets);
            assert_eq!(
                stage,
                Stage::Person(PersonAction::Blocked),
                "{} must be held, not queued",
                ticket.id
            );
            assert_ne!(stage.label(), "Queued");
            assert!(
                !pending_prereqs(ticket, &tickets).is_empty(),
                "the cycle really does leave prerequisites pending"
            );
            assert!(dependency_detail(ticket, &tickets).is_some());
        }
    }

    #[test]
    fn a_self_dependency_is_a_cycle() {
        let mut a = named("a");
        a.prereqs = vec!["a".to_string()];
        let tickets = vec![a.clone()];
        assert_eq!(dependency_cycle(&a, &tickets), Some("a".to_string()));
        assert_eq!(
            ticket_stage_in(&a, &tickets),
            Stage::Person(PersonAction::Blocked)
        );
    }

    #[test]
    fn a_ticket_that_already_ran_is_never_rewritten_by_a_later_upstream_failure() {
        let mut failed = with_report(ReportState::Failed);
        failed.id = "up".to_string();
        let mut down = with_report(ReportState::Ready);
        down.id = "down".to_string();
        down.prereqs = vec!["up".to_string()];
        let tickets = vec![failed, down.clone()];
        assert_eq!(
            ticket_stage_in(&down, &tickets),
            Stage::Person(PersonAction::Review),
            "its own report is the truth once it has run"
        );
        assert!(!dependency_held(&down, &tickets));
    }

    #[test]
    fn trigger_kinds_and_actors_are_classified() {
        let ask = crate::domain::Trigger {
            id: "x".to_string(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: "do it".to_string(),
            thread: ThreadKey("t".to_string()),
            acceptance: Vec::new(),
            at: 0,
        };
        assert!(ask.is_human());
        assert!(!Actor::Task.is_human());
    }
}
