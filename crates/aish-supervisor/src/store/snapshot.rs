use std::path::Path;

use rusqlite::params;

use super::convert::{assignment_state_name, basis_name, report_state_name, strength_name};
use super::model::{Persisted, TimerHistoryPayload};
use super::Store;

impl Store {
    /// Replace the stored state with `state`.
    ///
    /// A wholesale rewrite rather than incremental updates: the supervisor's
    /// state is small (tens of rows) and a full rewrite cannot drift from the
    /// in-memory truth the way a partial update can.
    ///
    /// The one exception is a store whose last read failed: rewriting then
    /// would replace rows this process never saw with the partial view it
    /// could recover, so the write is refused and the failure is reported. A
    /// caller that genuinely wants to start over must first get a clean
    /// [`Store::try_load`] (or use a fresh store).
    pub fn save(&self, state: &Persisted) -> Result<(), String> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let blocked = self.load_failure.lock().clone();
        if let Some(err) = blocked {
            return Err(format!(
                "refusing to overwrite a store that could not be read ({err}); \
                 the tickets and decisions on disk would be lost"
            ));
        }
        let conn = conn.lock();
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("begin: {e}"))?;
        tx.execute("DELETE FROM ticket", [])
            .map_err(|e| format!("clear tickets: {e}"))?;
        tx.execute("DELETE FROM assignment", [])
            .map_err(|e| format!("clear assignments: {e}"))?;
        tx.execute("DELETE FROM input", [])
            .map_err(|e| format!("clear inputs: {e}"))?;
        tx.execute("DELETE FROM effect", [])
            .map_err(|e| format!("clear effects: {e}"))?;

        for ticket in &state.tickets {
            let prereqs =
                serde_json::to_string(&ticket.prereqs).unwrap_or_else(|_| "[]".to_string());
            let acceptance =
                serde_json::to_string(&ticket.acceptance).unwrap_or_else(|_| "[]".to_string());
            let card = ticket
                .card
                .as_ref()
                .and_then(|card| serde_json::to_string(card).ok());
            let origin = ticket
                .origin
                .as_ref()
                .and_then(|origin| serde_json::to_string(origin).ok());
            tx.execute(
                "INSERT INTO ticket
                   (id, title, thread, strength, basis, scope, ended, attention,
                    prereqs, priority, acceptance, last_progress_at, started_at, attempts,
                    card, next_assignment, next_input, conversing, origin,
                    direct_command_approved)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
                params![
                    ticket.id,
                    ticket.title,
                    ticket.thread.0,
                    strength_name(ticket.mandate.strength),
                    basis_name(ticket.mandate.basis),
                    ticket.mandate.scope,
                    i64::from(ticket.ended),
                    ticket.attention,
                    prereqs,
                    i64::from(ticket.priority),
                    acceptance,
                    ticket.last_progress_at as i64,
                    ticket.started_at as i64,
                    i64::from(ticket.attempts),
                    card,
                    ticket.assignments.len() as i64,
                    ticket.inputs.len() as i64,
                    i64::from(ticket.conversing),
                    origin,
                    i64::from(ticket.direct_command_approved),
                ],
            )
            .map_err(|e| format!("insert ticket {}: {e}", ticket.id))?;

            for (seq, assignment) in ticket.assignments.iter().enumerate() {
                let (report_state, summary, question) = match &assignment.report {
                    Some(report) => (
                        Some(report_state_name(report.state)),
                        Some(report.summary.clone()),
                        report.question.clone(),
                    ),
                    None => (None, None, None),
                };
                tx.execute(
                    "INSERT INTO assignment
                       (ticket_id, seq, state, report_state, report_summary, report_question, worker)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        ticket.id,
                        seq as i64,
                        assignment_state_name(assignment.state),
                        report_state,
                        summary,
                        question,
                        assignment.worker,
                    ],
                )
                .map_err(|e| format!("insert assignment: {e}"))?;
            }

            for (seq, input) in ticket.inputs.iter().enumerate() {
                tx.execute(
                    "INSERT INTO input (ticket_id, seq, trigger_id, text, read)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        ticket.id,
                        seq as i64,
                        input.trigger_id,
                        input.text,
                        i64::from(input.read)
                    ],
                )
                .map_err(|e| format!("insert input: {e}"))?;
            }
        }

        for (kind, ticket_id) in &state.effects {
            tx.execute(
                "INSERT INTO effect (kind, ticket_id) VALUES (?1, ?2)",
                params![kind, ticket_id],
            )
            .map_err(|e| format!("insert effect: {e}"))?;
        }

        tx.execute("DELETE FROM timer", [])
            .map_err(|e| format!("clear timers: {e}"))?;
        for timer in &state.timers {
            let acceptance =
                serde_json::to_string(&timer.acceptance).unwrap_or_else(|_| "[]".to_string());
            tx.execute(
                "INSERT INTO timer (id, task, every_seconds, thread, next_due, kind, once, acceptance)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    timer.id,
                    timer.task,
                    timer.every_seconds as i64,
                    timer.thread,
                    timer.next_due as i64,
                    timer.kind.as_str(),
                    i64::from(timer.once),
                    acceptance,
                ],
            )
            .map_err(|e| format!("insert timer: {e}"))?;
        }

        // Decisions and watch items are stored as JSON payloads: they are
        // small, read whole, and never queried by field. One row per item keeps
        // a corrupt entry to itself instead of destroying its neighbours.
        tx.execute("DELETE FROM decision", [])
            .map_err(|e| format!("clear decisions: {e}"))?;
        for decision in &state.decisions {
            let payload = serde_json::to_string(decision)
                .map_err(|e| format!("encode decision {}: {e}", decision.id))?;
            tx.execute(
                "INSERT INTO decision (id, payload) VALUES (?1, ?2)",
                params![decision.id, payload],
            )
            .map_err(|e| format!("insert decision: {e}"))?;
        }

        tx.execute("DELETE FROM watch", [])
            .map_err(|e| format!("clear watch: {e}"))?;
        for item in &state.watch {
            let payload = serde_json::to_string(item)
                .map_err(|e| format!("encode watch {}: {e}", item.id))?;
            tx.execute(
                "INSERT INTO watch (id, payload) VALUES (?1, ?2)",
                params![item.id, payload],
            )
            .map_err(|e| format!("insert watch: {e}"))?;
        }

        // Notices are the supervisor's own history: appended in order, read
        // whole, never queried by field.
        tx.execute("DELETE FROM notice", [])
            .map_err(|e| format!("clear notices: {e}"))?;
        for notice in &state.notices {
            let payload = serde_json::to_string(notice)
                .map_err(|e| format!("encode notice {}: {e}", notice.id))?;
            tx.execute(
                "INSERT INTO notice (id, payload) VALUES (?1, ?2)",
                params![notice.id, payload],
            )
            .map_err(|e| format!("insert notice: {e}"))?;
        }

        // The exploration memory is one small document (proposals, refusals,
        // removed defaults) and is always read whole: a single row keeps it a
        // single transaction, and an unreadable payload costs the memory rather
        // than the board.
        tx.execute("DELETE FROM explore", [])
            .map_err(|e| format!("clear explore: {e}"))?;
        if !state.explore.is_empty() {
            let payload = serde_json::to_string(&state.explore)
                .map_err(|e| format!("encode explore memory: {e}"))?;
            tx.execute(
                "INSERT INTO explore (id, payload) VALUES (?1, ?2)",
                params!["memory", payload],
            )
            .map_err(|e| format!("insert explore memory: {e}"))?;
        }

        // Per-timer failure streaks: two integers each, read whole with the
        // rest. A store written before the table existed reads as all-healthy.
        tx.execute("DELETE FROM timer_health", [])
            .map_err(|e| format!("clear timer health: {e}"))?;
        for (id, health) in &state.timer_health {
            tx.execute(
                "INSERT INTO timer_health (id, failures, muted) VALUES (?1, ?2, ?3)",
                params![id, i64::from(health.failures), i64::from(health.muted)],
            )
            .map_err(|e| format!("insert timer health: {e}"))?;
        }

        // Standing approvals, oldest first: the cap trims them, and a ticket's
        // grants are removed when it is deleted, so this stays a short list.
        tx.execute("DELETE FROM approval_grant", [])
            .map_err(|e| format!("clear approval grants: {e}"))?;
        for grant in &state.grants {
            tx.execute(
                "INSERT INTO approval_grant (ticket, tool, target, at) VALUES (?1, ?2, ?3, ?4)",
                params![grant.ticket, grant.tool, grant.target, grant.at as i64],
            )
            .map_err(|e| format!("insert approval grant: {e}"))?;
        }

        tx.execute("DELETE FROM proactive_state", [])
            .map_err(|e| format!("clear proactive state: {e}"))?;
        if !state.proactive_state.is_empty() {
            let payload = serde_json::to_string(&state.proactive_state)
                .map_err(|e| format!("encode proactive state: {e}"))?;
            tx.execute(
                "INSERT INTO proactive_state (id, payload) VALUES (?1, ?2)",
                params!["state", payload],
            )
            .map_err(|e| format!("insert proactive state: {e}"))?;
        }

        tx.execute("DELETE FROM proactive_log", [])
            .map_err(|e| format!("clear proactive log: {e}"))?;
        for entry in &state.proactive_log {
            let payload = serde_json::to_string(entry)
                .map_err(|e| format!("encode proactive log {}: {e}", entry.seq))?;
            tx.execute(
                "INSERT INTO proactive_log (id, payload) VALUES (?1, ?2)",
                params![entry.signal_id, payload],
            )
            .map_err(|e| format!("insert proactive log: {e}"))?;
        }

        tx.execute("DELETE FROM timer_history", [])
            .map_err(|e| format!("clear timer history: {e}"))?;
        let payload = serde_json::to_string(&TimerHistoryPayload {
            runs: state.timer_runs.clone(),
            totals: state.timer_run_totals.clone(),
        })
        .map_err(|e| format!("encode timer history: {e}"))?;
        tx.execute(
            "INSERT INTO timer_history (id, payload) VALUES (?1, ?2)",
            params!["state", payload],
        )
        .map_err(|e| format!("insert timer history: {e}"))?;

        tx.commit().map_err(|e| format!("commit: {e}"))
    }

    /// Read the stored state.
    ///
    /// Total, as it has always been: a row that cannot be parsed is skipped
    /// with a warning, and a query that fails yields whatever tables could
    /// still be read. What is new is that the failure is *remembered*:
    /// [`Store::save`] then refuses to write the partial view back over rows
    /// this read never saw. A production start should use [`Store::try_load`]
    /// instead, so a broken store stops the daemon rather than emptying it.
    pub fn load(&self) -> Persisted {
        let (state, failure) = self.read();
        if let Some(err) = failure {
            tracing::warn!(
                %err,
                "supervisor store: partial load; saving is blocked until a clean read"
            );
        }
        state
    }

    /// Read the stored state, reporting database failures to the caller.
    ///
    /// Row-level corruption is still tolerated (an undecodable ticket, payload
    /// or card is skipped with a warning), because one bad row must not cost
    /// the rest. A failing *query* — a missing table, a locked or unreadable
    /// file, a schema the migration did not cover — is an error: it means the
    /// state is incomplete, and a caller that starts from an incomplete state
    /// would eventually erase the decisions the person already made. A
    /// successful read clears the blocked flag.
    pub fn try_load(&self) -> Result<Persisted, String> {
        let (state, failure) = self.read();
        match failure {
            Some(err) => Err(err),
            None => Ok(state),
        }
    }

    /// Read every table, reporting the failures alongside the state that could
    /// still be recovered.
    ///
    /// Both public entry points share this so `load` and `try_load` cannot
    /// disagree about what is recoverable. A memory store has nothing to read,
    /// which is not a failure.
    fn read(&self) -> (Persisted, Option<String>) {
        let mut state = Persisted::default();
        let mut failures: Vec<String> = Vec::new();
        self.read_into(&mut state, &mut failures);
        let failure = if failures.is_empty() {
            None
        } else {
            Some(failures.join("; "))
        };
        // The flag survives on every clone, so no handle can save a view it
        // never fully read.
        *self.load_failure.lock() = failure.clone();
        (state, failure)
    }

    /// Whether this store actually writes anything.
    pub fn is_durable(&self) -> bool {
        self.conn.is_some()
    }

    /// The file behind this store, if any.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}
