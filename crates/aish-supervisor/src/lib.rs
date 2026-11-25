//! The supervisor: one place where tickets are created, advanced and ended.
//!
//! Every mutation goes through a command on this type, so there is exactly one
//! writer for each piece of state. Commands are synchronous and side-effect
//! free beyond their own fields: what the outside world should do becomes an
//! [`Effect`] on the queue, executed afterwards.
//!
//! The front end calls [`Supervisor::view`] and gets an immutable projection;
//! it never inspects the store.

pub mod agents;
pub mod daemon;
pub mod domain;
pub mod engine;
pub mod escalate;
pub mod runtime;
pub mod stage;
pub mod store;
pub mod verify;

use parking_lot::Mutex;

use crate::domain::{
    Assignment, AssignmentState, Basis, Decision, Mandate, Report, ReportState, Strength, Ticket,
    TicketInput, Trigger,
};
use crate::engine::{decide, Effect, EffectQueue, Outcome};
use crate::stage::{can_retry, ticket_stage, PersonAction, Stage};

/// A ticket as the panel shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketRow {
    /// Stable id.
    pub id: String,
    /// One line.
    pub title: String,
    /// Derived stage.
    pub stage: Stage,
    /// Whether retry applies.
    pub retryable: bool,
    /// The latest report's summary, if any.
    pub detail: String,
    /// The question blocking it, if any.
    pub question: Option<String>,
    /// The thread its messages belong to, so the panel can address it.
    pub thread: String,
    /// Who ran the ticket's latest assignment: `aish`, an external agent's
    /// name, or empty when nothing has run yet.
    ///
    /// Which worker did the work is the first thing a person checks when a
    /// result looks wrong, so the panel shows it on the ticket's card.
    pub worker: String,
    /// The ticket's creating ask (its first input), the goal the worker was
    /// given. Shown in the detail zone so the report can be judged against
    /// what was actually asked.
    pub goal: String,
}

/// The whole panel state, as data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View {
    /// Tickets, needing-a-person first, then by insertion order.
    rows: Vec<TicketRow>,
    /// Effects waiting to run; non-zero means work is in flight.
    pending_effects: usize,
}

impl View {
    /// Assemble a view from its parts (the wire conversion uses this; the
    /// supervisor itself always builds one from live state).
    pub fn from_parts(rows: Vec<TicketRow>, pending_effects: usize) -> Self {
        Self {
            rows,
            pending_effects,
        }
    }

    /// The rows, in display order.
    pub fn rows(&self) -> &[TicketRow] {
        &self.rows
    }

    /// Rows that need a person.
    pub fn needing_person(&self) -> impl Iterator<Item = &TicketRow> {
        self.rows.iter().filter(|row| row.stage.needs_person())
    }

    /// How many tickets need a person.
    pub fn waiting_count(&self) -> usize {
        self.needing_person().count()
    }

    /// How many tickets are still open.
    pub fn open_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|row| row.stage != Stage::Ended)
            .count()
    }

    /// How many effects are waiting to run.
    pub fn pending_effects(&self) -> usize {
        self.pending_effects
    }

    /// Whether anything is in flight, i.e. whether the UI should animate.
    pub fn is_busy(&self) -> bool {
        self.pending_effects > 0
            || self
                .rows
                .iter()
                .any(|row| matches!(row.stage, Stage::Working { queued: false }))
    }

    /// One-line status for a status bar.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.waiting_count() > 0 {
            parts.push(format!("{} needs you", self.waiting_count()));
        }
        if self.pending_effects > 0 {
            parts.push(format!("{} queued", self.pending_effects));
        }
        parts.join(" · ")
    }
}

/// Why an operation was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// No ticket with that id.
    UnknownTicket(String),
    /// The ticket is already over.
    AlreadyEnded(String),
    /// The action does not apply in this state.
    NotApplicable(&'static str),
}

/// Maximum concurrent workers; one extra slot is reserved for the person.
pub use agents::{Agent, Availability, Failure};
pub use escalate::{choose, escalate, is_hard, plan, Choice, EscalatingExecutor, Plan};
pub use runtime::{Delivery, Executor, PassOutcome, Runtime};
pub use store::{Location, Persisted, Store, TimerSpec};
pub use verify::{parse_verdict, trust, Trust, Verdict};

pub const MAX_WORKERS: usize = 3;

#[derive(Debug)]
struct State {
    tickets: Vec<Ticket>,
    queue: EffectQueue,
    /// Tickets currently holding a worker slot.
    running: Vec<String>,
    /// Periodic tasks the user registered; the daemon fires them on schedule.
    timers: Vec<crate::store::TimerSpec>,
}

/// The supervisor.
#[derive(Debug)]
pub struct Supervisor {
    state: Mutex<State>,
}

impl Default for Supervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl Supervisor {
    /// An empty supervisor.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                tickets: Vec::new(),
                queue: EffectQueue::new(),
                running: Vec::new(),
                timers: Vec::new(),
            }),
        }
    }

    /// Take in a trigger: decide, and create a ticket when accepted.
    ///
    /// Returns the accepted decision, or `None` when the trigger was ignored.
    /// Accepting the same trigger twice is prevented by the caller's
    /// content-addressed id; this method is otherwise idempotent per id.
    pub fn receive(&self, trigger: &Trigger) -> Option<Decision> {
        let mut state = self.state.lock();
        let has_open = state
            .tickets
            .iter()
            .any(|ticket| ticket.thread == trigger.thread && !ticket.ended);

        let decision = decide(trigger, has_open);
        match &decision {
            Decision::Accept(mandate) => {
                // A follow-up on an open ticket is delivered to it instead of
                // creating a second one: the ticket already owns the thread.
                if let Some(index) = state
                    .tickets
                    .iter()
                    .position(|t| t.thread == trigger.thread && !t.ended)
                {
                    let already_seen = state.tickets[index]
                        .inputs
                        .iter()
                        .any(|i| i.trigger_id == trigger.id);
                    if !already_seen {
                        let id = state.tickets[index].id.clone();
                        state.tickets[index].inputs.push(TicketInput {
                            trigger_id: trigger.id.clone(),
                            text: trigger.text.clone(),
                            read: false,
                        });
                        state.queue.enqueue(Effect::Deliver { ticket_id: id });
                    }
                } else {
                    let mandate = mandate.clone();
                    let ticket = Ticket {
                        id: ticket_id(trigger),
                        title: title_of(trigger),
                        mandate,
                        thread: trigger.thread.clone(),
                        ended: false,
                        prereqs: Vec::new(),
                        attention: None,
                        assignments: Vec::new(),
                        // The ask that created the ticket is its first input:
                        // the worker needs the request itself, not just a
                        // title, and `take_inputs` is the only way it gets it.
                        inputs: vec![TicketInput {
                            trigger_id: trigger.id.clone(),
                            text: trigger.text.clone(),
                            read: false,
                        }],
                    };
                    let id = ticket.id.clone();
                    state.tickets.push(ticket);
                    state.queue.enqueue(Effect::Launch { ticket_id: id });
                }
            }
            Decision::Stop(_) => {
                if let Some(index) = state
                    .tickets
                    .iter()
                    .position(|t| t.thread == trigger.thread && !t.ended)
                {
                    let ticket = &mut state.tickets[index];
                    ticket.ended = true;
                    let id = ticket.id.clone();
                    state.queue.enqueue(Effect::Cancel { ticket_id: id });
                }
            }
            Decision::Ignore(_) => {}
        }
        Some(decision)
    }

    /// Take in a person's message addressed at an existing ticket.
    ///
    /// This is the panel's "talk to this worker" path: the message reaches the
    /// ticket that already owns the thread instead of starting new work, which
    /// is what keeps a conversation in one place.
    pub fn say(&self, ticket_id: &str, text: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        let index = state
            .tickets
            .iter()
            .position(|t| t.id == ticket_id)
            .ok_or_else(|| Refusal::UnknownTicket(ticket_id.to_string()))?;
        if state.tickets[index].ended {
            return Err(Refusal::AlreadyEnded(ticket_id.to_string()));
        }
        let trigger_id = format!("say-{ticket_id}-{}", state.tickets[index].inputs.len() + 1);
        state.tickets[index].inputs.push(TicketInput {
            trigger_id,
            text: text.to_string(),
            read: false,
        });
        // A person's message releases a blocked or failed ticket, as it does
        // in the execution document: they are the one who can unblock it.
        state.tickets[index].attention = None;
        state.queue.enqueue(Effect::Deliver {
            ticket_id: ticket_id.to_string(),
        });
        Ok(())
    }

    /// Record that a worker took the slot and started.
    ///
    /// Returns `false` when no slot was free; the caller then leaves the
    /// launch queued (`Outcome::Later`) rather than treating it as a failure.
    pub fn assignment_started(&self, ticket_id: &str, by_person: bool) -> bool {
        let mut state = self.state.lock();
        let limit = MAX_WORKERS + usize::from(by_person);
        if state.running.len() >= limit {
            return false;
        }
        // A ticket with unfinished prerequisites stays queued: returning false
        // defers the effect without consuming a slot or counting a failure,
        // the same semantics a `Later` retry has. The effect stays at the head
        // of the queue, so the ticket launches the moment its prereqs end.
        let blocked = state.tickets.iter().any(|ticket| {
            ticket.id == ticket_id
                && ticket.prereqs.iter().any(|pre| {
                    state
                        .tickets
                        .iter()
                        .any(|other| &other.id == pre && !other.ended)
                })
        });
        if blocked {
            return false;
        }
        let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == ticket_id) else {
            return false;
        };
        ticket.assignments.push(Assignment {
            id: format!("{ticket_id}-{}", ticket.assignments.len() + 1),
            state: AssignmentState::Running,
            report: None,
            worker: String::new(),
        });
        state.running.push(ticket_id.to_string());
        true
    }

    /// Record a worker's structured report.
    ///
    /// `question` is the only way a ticket reaches "awaiting answer"; the
    /// summary is never parsed for intent.
    pub fn report(&self, ticket_id: &str, report: Report) -> Result<(), Refusal> {
        self.report_by(ticket_id, report, "")
    }

    /// Record a report together with the worker that produced it.
    ///
    /// The worker's name travels with the report because the executor is the
    /// only thing that knows it, and the panel shows it on the ticket's card:
    /// "why is this result wrong" is answered by who ran it. An empty name
    /// leaves whatever the assignment already recorded.
    pub fn report_by(&self, ticket_id: &str, report: Report, worker: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        let ticket = state
            .tickets
            .iter_mut()
            .find(|t| t.id == ticket_id)
            .ok_or_else(|| Refusal::UnknownTicket(ticket_id.to_string()))?;
        if ticket.ended {
            return Err(Refusal::AlreadyEnded(ticket_id.to_string()));
        }
        let question = report.question.clone();
        let ends_turn = matches!(
            report.state,
            ReportState::Waiting | ReportState::Ready | ReportState::Dropped
        );
        if let Some(assignment) = ticket.assignments.last_mut() {
            assignment.report = Some(report);
            if !worker.is_empty() {
                assignment.worker = worker.to_string();
            }
            if ends_turn {
                assignment.state = AssignmentState::Ended;
            }
        } else {
            ticket.assignments.push(Assignment {
                id: format!("{ticket_id}-1"),
                state: if ends_turn {
                    AssignmentState::Ended
                } else {
                    AssignmentState::Running
                },
                report: Some(report),
                worker: worker.to_string(),
            });
        }
        // An answered question clears the attention; a new one sets it.
        ticket.attention = question;
        // A turn that ended releases its worker slot for the next ticket.
        if ends_turn {
            state.running.retain(|id| id != ticket_id);
        }
        Ok(())
    }

    /// Answer an open question and hand the ticket back to a worker.
    pub fn answer(&self, ticket_id: &str, answer: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        let ticket = state
            .tickets
            .iter_mut()
            .find(|t| t.id == ticket_id)
            .ok_or_else(|| Refusal::UnknownTicket(ticket_id.to_string()))?;
        if ticket.ended {
            return Err(Refusal::AlreadyEnded(ticket_id.to_string()));
        }
        if ticket.attention.take().is_none() {
            return Err(Refusal::NotApplicable("no open question"));
        }
        ticket.inputs.push(TicketInput {
            trigger_id: format!("answer-{}", ticket.inputs.len() + 1),
            text: answer.to_string(),
            read: false,
        });
        ticket.assignments.push(Assignment {
            id: format!("{ticket_id}-{}", ticket.assignments.len() + 1),
            state: AssignmentState::Pending,
            report: None,
            worker: String::new(),
        });
        let id = ticket.id.clone();
        state.queue.enqueue(Effect::Deliver { ticket_id: id });
        Ok(())
    }

    /// Retry a ticket that is stuck on a person.
    pub fn retry(&self, ticket_id: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        let ticket = state
            .tickets
            .iter_mut()
            .find(|t| t.id == ticket_id)
            .ok_or_else(|| Refusal::UnknownTicket(ticket_id.to_string()))?;
        if !can_retry(ticket) {
            return Err(Refusal::NotApplicable("retry does not apply here"));
        }
        ticket.inputs.push(TicketInput {
            trigger_id: format!("retry-{}", ticket.inputs.len() + 1),
            text: "retry".to_string(),
            read: false,
        });
        ticket.attention = None;
        ticket.assignments.push(Assignment {
            id: format!("{ticket_id}-{}", ticket.assignments.len() + 1),
            state: AssignmentState::Pending,
            report: None,
            worker: String::new(),
        });
        let id = ticket.id.clone();
        state.queue.enqueue(Effect::Deliver { ticket_id: id });
        Ok(())
    }

    /// Stop a ticket for good. Only a person may do this.
    pub fn stop(&self, ticket_id: &str) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        let ticket = state
            .tickets
            .iter_mut()
            .find(|t| t.id == ticket_id)
            .ok_or_else(|| Refusal::UnknownTicket(ticket_id.to_string()))?;
        if ticket.ended {
            return Err(Refusal::AlreadyEnded(ticket_id.to_string()));
        }
        ticket.ended = true;
        ticket.attention = None;
        let id = ticket.id.clone();
        state.running.retain(|running| running != &id);
        state.queue.enqueue(Effect::Cancel { ticket_id: id });
        Ok(())
    }

    /// Take the next effect to run, if any.
    pub fn next_effect(&self) -> Option<crate::engine::QueuedEffect> {
        self.state.lock().queue.take_next()
    }

    /// Settle an effect after an attempt.
    pub fn settle_effect(&self, effect: crate::engine::QueuedEffect, outcome: Outcome) {
        self.state.lock().queue.settle(effect, outcome);
    }

    /// The panel projection.
    pub fn view(&self) -> View {
        let state = self.state.lock();
        let mut rows: Vec<TicketRow> = state
            .tickets
            .iter()
            .map(|ticket| TicketRow {
                id: ticket.id.clone(),
                title: ticket.title.clone(),
                stage: ticket_stage(ticket),
                retryable: can_retry(ticket),
                detail: ticket
                    .latest_report()
                    .map(|r| r.summary.clone())
                    .unwrap_or_default(),
                question: ticket.attention.clone(),
                thread: ticket.thread.0.clone(),
                worker: ticket
                    .assignments
                    .last()
                    .map(|a| a.worker.clone())
                    .unwrap_or_default(),
                goal: ticket
                    .inputs
                    .first()
                    .map(|input| input.text.clone())
                    .unwrap_or_default(),
            })
            .collect();
        // Needs-a-person first, then open work, then ended: the panel answers
        // "does anything need me" before anything else.
        rows.sort_by_key(|row| match row.stage {
            Stage::Person(_) => 0,
            Stage::Working { .. } => 1,
            Stage::Idle => 2,
            Stage::Ended => 3,
        });
        View {
            rows,
            pending_effects: state.queue.len(),
        }
    }

    /// Where a ticket's worker should run.
    ///
    /// Each ticket gets its own directory under the work root, so two workers
    /// cannot overwrite each other's files. The directory is created lazily:
    /// a ticket that never runs leaves nothing behind.
    pub fn ticket_dir(
        &self,
        ticket_id: &str,
        work_root: &std::path::Path,
    ) -> std::io::Result<std::path::PathBuf> {
        let dir = work_root.join(sanitize_for_path(ticket_id));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Unread inputs for a ticket, in order.
    ///
    /// The runtime turns these into the worker's prompt; the supervisor itself
    /// never renders text.
    pub fn take_inputs(&self, ticket_id: &str) -> Vec<String> {
        let mut state = self.state.lock();
        let Some(ticket) = state.tickets.iter_mut().find(|t| t.id == ticket_id) else {
            return Vec::new();
        };
        let texts: Vec<String> = ticket
            .inputs
            .iter()
            .filter(|input| !input.read)
            .map(|input| input.text.clone())
            .collect();
        for input in &mut ticket.inputs {
            if !input.read {
                input.read = true;
            }
        }
        texts
    }

    /// Snapshot the whole state for persistence.
    pub fn export(&self) -> Persisted {
        let state = self.state.lock();
        Persisted {
            tickets: state.tickets.clone(),
            effects: state
                .queue
                .iter()
                .map(|queued| {
                    let (kind, ticket_id) = match &queued.effect {
                        crate::engine::Effect::Launch { ticket_id } => ("launch", ticket_id),
                        crate::engine::Effect::Deliver { ticket_id } => ("deliver", ticket_id),
                        crate::engine::Effect::Cancel { ticket_id } => ("cancel", ticket_id),
                    };
                    (kind.to_string(), ticket_id.clone())
                })
                .collect(),
            timers: state.timers.clone(),
        }
    }

    /// Declare ticket dependencies: `ticket` waits on `prereqs` before its
    /// worker may start. Idempotent — re-declaring replaces the list.
    ///
    /// This is the DAG half of the supervisor: a plan (a person's own order,
    /// or a planner's) turns one request into several tickets with edges, and
    /// the dispatch gate (see `assignment_started`) holds each one queued
    /// until its prerequisites have ended.
    pub fn set_prereqs(&self, ticket: &str, prereqs: Vec<String>) {
        let mut state = self.state.lock();
        if let Some(entry) = state.tickets.iter_mut().find(|t| t.id == ticket) {
            entry.prereqs = prereqs;
        }
    }

    /// The open (not ended) ids a ticket waits on.
    pub fn open_prereqs(&self, ticket: &str) -> Vec<String> {
        let state = self.state.lock();
        let Some(entry) = state.tickets.iter().find(|t| t.id == ticket) else {
            return Vec::new();
        };
        entry
            .prereqs
            .iter()
            .filter(|pre| {
                state
                    .tickets
                    .iter()
                    .any(|other| &other.id == *pre && !other.ended)
            })
            .cloned()
            .collect()
    }

    /// Register a periodic task. Re-registering the same id updates the
    /// schedule in place (and resets its clock) instead of duplicating.
    pub fn schedule(&self, timer: TimerSpec) {
        let mut state = self.state.lock();
        if let Some(existing) = state.timers.iter_mut().find(|t| t.id == timer.id) {
            *existing = timer;
        } else {
            state.timers.push(timer);
        }
    }

    /// Remove a timer by id. Unknown ids are fine: unscheduling twice is not
    /// an error, it is idempotence.
    pub fn unschedule(&self, timer_id: &str) {
        let mut state = self.state.lock();
        state.timers.retain(|timer| timer.id != timer_id);
    }

    /// The registered timers, for the daemon's scheduler.
    pub fn timers(&self) -> Vec<TimerSpec> {
        self.state.lock().timers.clone()
    }

    /// Fire every timer whose `next_due` has passed: turn it into a
    /// `TriggerKind::Timer` receive and push its next due time out. The
    /// trigger id embeds the due slot, so a fire is content-addressed per slot
    /// and a crash between fire and re-save cannot double-create the ticket.
    pub fn fire_due_timers(&self, now: u64) -> usize {
        let due: Vec<TimerSpec> = {
            let state = self.state.lock();
            state
                .timers
                .iter()
                .filter(|timer| timer.next_due <= now)
                .cloned()
                .collect()
        };
        let mut fired = 0;
        for timer in due {
            // Slot id: how many whole periods have elapsed keeps a fire
            // content-addressed even if the daemon slept past several slots.
            let slot = now / timer.every_seconds.max(1);
            let trigger = Trigger {
                id: format!("timer-{}-{}", timer.id, slot),
                kind: crate::domain::TriggerKind::Timer,
                actor: crate::domain::Actor::User,
                text: timer.task.clone(),
                thread: crate::domain::ThreadKey(timer.thread.clone()),
                at: now,
            };
            self.receive(&trigger);
            {
                let mut state = self.state.lock();
                if let Some(entry) = state.timers.iter_mut().find(|t| t.id == timer.id) {
                    entry.next_due = (slot + 1) * entry.every_seconds.max(1);
                }
            }
            fired += 1;
        }
        fired
    }

    /// Rebuild a supervisor from persisted state.
    ///
    /// Queued effects are re-enqueued in their original order, so a launch that
    /// never ran is attempted again rather than forgotten.
    pub fn from_persisted(persisted: Persisted) -> Self {
        let supervisor = Self::new();
        let mut state = supervisor.state.lock();
        state.tickets = persisted.tickets;
        state.timers = persisted.timers;
        for (kind, ticket_id) in persisted.effects {
            let effect = match kind.as_str() {
                "deliver" => crate::engine::Effect::Deliver { ticket_id },
                "cancel" => crate::engine::Effect::Cancel { ticket_id },
                _ => crate::engine::Effect::Launch { ticket_id },
            };
            state.queue.enqueue(effect);
        }
        drop(state);
        supervisor
    }

    /// Persist the current state, if a store is configured.
    pub fn save(&self, store: &Store) -> Result<(), String> {
        store.save(&self.export())
    }

    /// Number of live worker slots.
    pub fn running_count(&self) -> usize {
        self.state.lock().running.len()
    }

    /// The person-action a row offers, if it needs one.
    pub fn person_action(&self, ticket_id: &str) -> Option<PersonAction> {
        let state = self.state.lock();
        let ticket = state.tickets.iter().find(|t| t.id == ticket_id)?;
        match ticket_stage(ticket) {
            Stage::Person(action) => Some(action),
            _ => None,
        }
    }
}

/// Make an id safe to use as a single path component.
///
/// Ticket ids come from trigger ids, which come from user text; a `/` or `..`
/// in one would otherwise escape the work root.
fn sanitize_for_path(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "ticket".to_string()
    } else {
        trimmed
    }
}

/// A stable ticket id derived from the accepting trigger.
fn ticket_id(trigger: &Trigger) -> String {
    format!("tk-{}", trigger.id)
}

/// One line naming the work.
fn title_of(trigger: &Trigger) -> String {
    let text = trigger.text.trim();
    let first = text.lines().next().unwrap_or("").trim();
    let mut title: String = first.chars().take(72).collect();
    if first.chars().count() > 72 {
        title.push('…');
    }
    if title.is_empty() {
        "untitled work".to_string()
    } else {
        title
    }
}

/// Build a mandate for tests and callers that need one directly.
pub fn explicit_mandate(scope: &str) -> Mandate {
    Mandate {
        strength: Strength::Explicit,
        basis: Basis::Direct,
        scope: scope.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Actor, ThreadKey, TriggerKind};
    use crate::engine::Outcome;

    fn ask(text: &str, thread: &str) -> Trigger {
        Trigger {
            id: format!("h-{text}"),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: text.to_string(),
            thread: ThreadKey(thread.to_string()),
            at: 0,
        }
    }

    #[test]
    fn a_ticket_with_unfinished_prereqs_cannot_take_a_slot() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("first", "dag"));
        supervisor.receive(&ask("second", "dag-2"));
        let view = supervisor.view();
        let ids: Vec<&str> = view.rows().iter().map(|r| r.id.as_str()).collect();
        let (first, second) = (ids[0], ids[1]);
        // second waits on first.
        supervisor.set_prereqs(second, vec![first.to_string()]);
        assert_eq!(supervisor.open_prereqs(second), vec![first.to_string()]);
        // first has no prereqs and can start.
        assert!(supervisor.assignment_started(first, false));
        // second is blocked: no slot, no failure.
        assert!(!supervisor.assignment_started(second, false));
        assert!(!supervisor.open_prereqs(second).is_empty());
        // first ends (as a completed report would).
        let _ = supervisor.stop(first);
        assert!(supervisor.open_prereqs(second).is_empty());
        // The gate now lets second through.
        assert!(supervisor.assignment_started(second, false));
    }

    #[test]
    fn redeclaring_prereqs_replaces_the_list() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "t1"));
        supervisor.receive(&ask("b", "t2"));
        supervisor.receive(&ask("c", "t3"));
        let view = supervisor.view();
        let ids: Vec<&str> = view.rows().iter().map(|r| r.id.as_str()).collect();
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        supervisor.set_prereqs(c, vec![a.to_string()]);
        supervisor.set_prereqs(c, vec![b.to_string()]);
        assert_eq!(supervisor.open_prereqs(c), vec![b.to_string()]);
    }

    #[test]
    fn a_row_goal_is_the_ticket_creating_ask() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("rotate the tokens", "t1"));
        let view = supervisor.view();
        let row = &view.rows()[0];
        assert_eq!(row.goal, "rotate the tokens");
    }

    #[test]
    fn prereqs_survive_a_store_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = crate::store::Location::File(dir.path().join("t.db"))
            .open()
            .expect("store");
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "t1"));
        supervisor.receive(&ask("b", "t2"));
        let view = supervisor.view();
        let ids: Vec<&str> = view.rows().iter().map(|r| r.id.as_str()).collect();
        supervisor.set_prereqs(ids[1], vec![ids[0].to_string()]);
        store.save(&supervisor.export()).expect("saved");
        let restored = Supervisor::from_persisted(store.load());
        assert_eq!(restored.open_prereqs(ids[1]), vec![ids[0].to_string()]);
    }

    fn report(state: ReportState, question: Option<&str>) -> Report {
        Report {
            state,
            summary: "did things".to_string(),
            question: question.map(str::to_string),
        }
    }

    #[test]
    fn a_user_ask_creates_a_ticket_and_queues_a_launch() {
        let supervisor = Supervisor::new();
        let decision = supervisor.receive(&ask("fix the parser", "th1"));
        assert!(matches!(decision, Some(Decision::Accept(_))));

        let view = supervisor.view();
        assert_eq!(view.rows().len(), 1);
        assert_eq!(view.rows()[0].title, "fix the parser");
        assert_eq!(view.rows()[0].stage, Stage::Working { queued: true });

        let effect = supervisor.next_effect().expect("launch queued");
        assert_eq!(effect.effect.kind(), "launch");
    }

    #[test]
    fn a_second_ask_on_the_same_thread_joins_the_open_ticket() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("first", "th1"));
        supervisor.receive(&ask("second", "th1"));
        assert_eq!(
            supervisor.view().rows().len(),
            1,
            "work on one thread belongs to one ticket"
        );
    }

    #[test]
    fn a_background_task_without_a_ticket_starts_nothing() {
        let supervisor = Supervisor::new();
        let mut trigger = ask("done", "th9");
        trigger.kind = TriggerKind::TaskDone;
        trigger.actor = Actor::Task;
        let decision = supervisor.receive(&trigger);
        assert!(matches!(decision, Some(Decision::Ignore(_))));
        assert!(supervisor.view().rows().is_empty());
    }

    #[test]
    fn slots_are_bounded_and_a_person_gets_an_extra_one() {
        let supervisor = Supervisor::new();
        for i in 0..MAX_WORKERS {
            supervisor.receive(&ask(&format!("t{i}"), &format!("th{i}")));
            assert!(
                supervisor.assignment_started(&format!("tk-h-t{i}"), false),
                "slot {i} should be free"
            );
        }
        supervisor.receive(&ask("overflow", "thx"));
        assert!(
            !supervisor.assignment_started("tk-h-overflow", false),
            "the normal slots are full"
        );
        assert!(
            supervisor.assignment_started("tk-h-overflow", true),
            "a person must never be blocked by queued work"
        );
    }

    #[test]
    fn a_question_moves_the_ticket_to_awaiting_answer() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(&id, report(ReportState::Progress, Some("which file?")))
            .expect("report accepted");

        let view = supervisor.view();
        assert_eq!(view.rows()[0].stage, Stage::Person(PersonAction::Answer));
        assert_eq!(view.rows()[0].question.as_deref(), Some("which file?"));
        assert_eq!(view.waiting_count(), 1);
    }

    #[test]
    fn answering_clears_the_question_and_requeues_the_worker() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(&id, report(ReportState::Progress, Some("which file?")))
            .unwrap();
        let _ = supervisor.next_effect();

        supervisor.answer(&id, "parser.rs").expect("answered");
        assert!(supervisor.view().rows()[0].question.is_none());
        let effect = supervisor.next_effect().expect("deliver queued");
        assert_eq!(effect.effect.kind(), "deliver");
    }

    #[test]
    fn answering_without_a_question_is_refused() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        assert_eq!(
            supervisor.answer(&id, "x"),
            Err(Refusal::NotApplicable("no open question"))
        );
    }

    #[test]
    fn a_ready_report_waits_for_review_and_releases_the_slot() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        assert_eq!(supervisor.running_count(), 1);
        supervisor
            .report(&id, report(ReportState::Ready, None))
            .unwrap();
        assert_eq!(supervisor.running_count(), 0, "the turn ended");
        assert_eq!(
            supervisor.view().rows()[0].stage,
            Stage::Person(PersonAction::Review)
        );
    }

    #[test]
    fn a_blocked_ticket_can_be_retried_but_a_ready_one_cannot() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(&id, report(ReportState::Blocked, None))
            .unwrap();

        assert!(supervisor.view().rows()[0].retryable);
        supervisor.retry(&id).expect("retry accepted");
        let _ = supervisor.next_effect();

        supervisor
            .report(&id, report(ReportState::Ready, None))
            .unwrap();
        assert!(!supervisor.view().rows()[0].retryable);
        assert!(matches!(
            supervisor.retry(&id),
            Err(Refusal::NotApplicable(_))
        ));
    }

    #[test]
    fn stopping_ends_the_ticket_and_cancels_the_worker() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        let _ = supervisor.next_effect();

        supervisor.stop(&id).expect("stopped");
        assert_eq!(supervisor.view().rows()[0].stage, Stage::Ended);
        assert_eq!(supervisor.running_count(), 0);
        let effect = supervisor.next_effect().expect("cancel queued");
        assert_eq!(effect.effect.kind(), "cancel");
    }

    #[test]
    fn an_ended_ticket_rejects_further_reports() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.stop(&id).unwrap();
        assert_eq!(
            supervisor.report(&id, report(ReportState::Ready, None)),
            Err(Refusal::AlreadyEnded(id.clone()))
        );
    }

    #[test]
    fn rows_put_work_that_needs_a_person_first() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "th1"));
        supervisor.receive(&ask("b", "th2"));
        let ids: Vec<String> = supervisor
            .view()
            .rows()
            .iter()
            .map(|r| r.id.clone())
            .collect();
        // "b" is blocked on a person, "a" is merely queued.
        supervisor.assignment_started(&ids[1], false);
        supervisor
            .report(&ids[1], report(ReportState::Ready, None))
            .unwrap();

        let view = supervisor.view();
        assert!(view.rows()[0].stage.needs_person());
        assert_eq!(view.rows()[0].title, "b");
    }

    #[test]
    fn the_view_counts_only_open_work() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "th1"));
        supervisor.receive(&ask("b", "th2"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.stop(&id).unwrap();

        let view = supervisor.view();
        assert_eq!(view.open_count(), 1);
        assert_eq!(view.rows().len(), 2);
    }

    #[test]
    fn an_idle_supervisor_is_not_busy() {
        let supervisor = Supervisor::new();
        assert!(!supervisor.view().is_busy());
        let _ = supervisor.next_effect();
    }

    #[test]
    fn titles_are_one_line_and_bounded() {
        let long = "x".repeat(200);
        let supervisor = Supervisor::new();
        supervisor.receive(&ask(&format!("{long}\nsecond line"), "th1"));
        let view = supervisor.view();
        let title = view.rows()[0].title.clone();
        assert!(!title.contains('\n'));
        assert!(title.chars().count() <= 73, "{title}");
    }

    #[test]
    fn saying_something_reaches_the_existing_ticket_not_a_new_one() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix it", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let _ = supervisor.next_effect();

        supervisor.say(&id, "also rename it").expect("said");
        assert_eq!(
            supervisor.view().rows().len(),
            1,
            "a message must not create a second ticket"
        );
        let effect = supervisor.next_effect().expect("deliver queued");
        assert_eq!(effect.effect.kind(), "deliver");
        assert!(matches!(
            effect.effect,
            crate::engine::Effect::Deliver { ref ticket_id } if *ticket_id == id
        ));
    }

    #[test]
    fn saying_something_releases_a_blocked_ticket() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix it", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(&id, report(ReportState::Blocked, None))
            .unwrap();
        assert_eq!(
            supervisor.view().rows()[0].stage,
            Stage::Person(PersonAction::Blocked)
        );

        supervisor.say(&id, "here is the missing piece").unwrap();
        assert_ne!(
            supervisor.view().rows()[0].stage,
            Stage::Person(PersonAction::Blocked),
            "a person's message is what unblocks it"
        );
    }

    #[test]
    fn saying_something_to_an_ended_ticket_is_refused() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix it", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.stop(&id).unwrap();
        assert_eq!(
            supervisor.say(&id, "hello?"),
            Err(Refusal::AlreadyEnded(id))
        );
    }

    #[test]
    fn inputs_are_taken_once() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix it", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        let first = supervisor.take_inputs(&id);
        assert!(!first.is_empty(), "the creating ask is an input");
        let second = supervisor.take_inputs(&id);
        assert!(second.is_empty(), "inputs are consumed, not replayed");
    }

    #[test]
    fn rows_expose_the_thread_for_panel_conversations() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix it", "th-abc"));
        assert_eq!(supervisor.view().rows()[0].thread, "th-abc");
    }

    #[test]
    fn each_ticket_gets_its_own_directory() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "th1"));
        supervisor.receive(&ask("b", "th2"));
        let ids: Vec<String> = supervisor
            .view()
            .rows()
            .iter()
            .map(|r| r.id.clone())
            .collect();

        let first = supervisor.ticket_dir(&ids[0], dir.path()).unwrap();
        let second = supervisor.ticket_dir(&ids[1], dir.path()).unwrap();
        assert_ne!(first, second, "two tickets must not share a directory");
        assert!(first.exists() && second.exists());
    }

    #[test]
    fn a_hostile_id_cannot_escape_the_work_root() {
        // Ticket ids derive from user text; one containing a path separator or
        // a parent reference must not write outside the root.
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new();
        let evil = supervisor
            .ticket_dir("../../etc/passwd", dir.path())
            .unwrap();
        assert!(
            evil.starts_with(dir.path()),
            "escaped the work root: {}",
            evil.display()
        );
        assert!(!evil.to_string_lossy().contains(".."));
    }

    #[test]
    fn an_effect_failing_transiently_stays_queued() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "th1"));
        let effect = supervisor.next_effect().expect("launch");
        supervisor.settle_effect(effect, Outcome::Transient);
        assert_eq!(supervisor.view().pending_effects(), 1);
    }

    #[test]
    fn a_person_action_is_reported_per_ticket() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("a", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        assert_eq!(
            supervisor.person_action(&id),
            None,
            "queued work needs nobody"
        );
        supervisor.assignment_started(&id, false);
        supervisor
            .report(&id, report(ReportState::Ready, None))
            .unwrap();
        assert_eq!(supervisor.person_action(&id), Some(PersonAction::Review));
        assert_eq!(supervisor.person_action("nope"), None);
    }
}
