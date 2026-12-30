use rusqlite::{params, Connection};

use super::convert::{
    parse_assignment_state, parse_basis, parse_report_state, parse_strength, TicketSeed,
};
use super::model::{Persisted, TimerHealth, TimerHistoryPayload, TimerSpec};
use super::Store;
use crate::domain::{Assignment, Mandate, Report, ThreadKey, Ticket, TicketInput};

impl Store {
    /// Fill `state` from the database, collecting every query failure.
    pub(super) fn read_into(&self, state: &mut Persisted, failures: &mut Vec<String>) {
        let Some(conn) = &self.conn else {
            return;
        };
        let conn = conn.lock();

        // The seeds are collected before the child tables are read: an open
        // statement borrowing `conn` would block the second query.
        match read_rows(
            &conn,
            "SELECT id, title, thread, strength, basis, scope, ended, attention, prereqs,
                    priority, acceptance, last_progress_at, started_at, attempts, card,
                    conversing, origin, direct_command_approved
             FROM ticket ORDER BY rowid",
            (),
            |row| {
                Ok(TicketSeed {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    thread: row.get(2)?,
                    strength: row.get(3)?,
                    basis: row.get(4)?,
                    scope: row.get(5)?,
                    ended: row.get::<_, i64>(6)? != 0,
                    attention: row.get(7)?,
                    prereqs: serde_json::from_str(&row.get::<_, String>(8)?).unwrap_or_default(),
                    priority: row.get::<_, i64>(9)?.clamp(0, i64::from(u8::MAX)) as u8,
                    acceptance: serde_json::from_str(&row.get::<_, String>(10)?)
                        .unwrap_or_default(),
                    last_progress_at: row.get::<_, i64>(11)?.max(0) as u64,
                    started_at: row.get::<_, i64>(12)?.max(0) as u64,
                    attempts: row.get::<_, i64>(13)?.clamp(0, i64::from(u8::MAX)) as u8,
                    // A card that cannot be decoded is dropped rather than
                    // refusing the whole load: the ticket is still resumable, it
                    // just has nothing to show for its last turn.
                    card: row
                        .get::<_, Option<String>>(14)?
                        .and_then(|payload| serde_json::from_str(&payload).ok()),
                    conversing: row.get::<_, i64>(15)? != 0,
                    origin: row
                        .get::<_, Option<String>>(16)?
                        .and_then(|payload| serde_json::from_str(&payload).ok()),
                    direct_command_approved: row.get::<_, i64>(17)? != 0,
                })
            },
        ) {
            Ok(seeds) => {
                for row in seeds {
                    state.tickets.push(Ticket {
                        id: row.id.clone(),
                        title: row.title,
                        thread: ThreadKey(row.thread),
                        mandate: Mandate {
                            strength: parse_strength(&row.strength),
                            basis: parse_basis(&row.basis),
                            scope: row.scope,
                        },
                        ended: row.ended,
                        prereqs: row.prereqs,
                        priority: row.priority,
                        acceptance: row.acceptance,
                        last_progress_at: row.last_progress_at,
                        // A store written before `started_at` backfills 0; the
                        // clock then starts from the ticket's own progress
                        // stamp so the elapsed line never reads negative or
                        // epoch-wide.
                        started_at: if row.started_at == 0 {
                            row.last_progress_at
                        } else {
                            row.started_at
                        },
                        attempts: row.attempts,
                        // A backoff is an in-memory scheduling hint, not a
                        // fact worth a column: after a restart the ticket is
                        // dispatched again as soon as a slot frees.
                        retry_at: 0,
                        attention: row.attention,
                        assignments: Vec::new(),
                        inputs: Vec::new(),
                        card: row.card,
                        conversing: row.conversing,
                        origin: row.origin,
                        direct_command_approved: row.direct_command_approved,
                    });
                }

                // Children are keyed by ticket id, so a failed read here is a
                // lost assignment list — and a lost assignment list written
                // back would erase the history. It is therefore a failure, not
                // an empty list.
                for ticket in &mut state.tickets {
                    let id = ticket.id.clone();
                    let what = format!("read assignments of {id}");
                    match load_assignments(&conn, &id) {
                        Ok(assignments) => ticket.assignments = assignments,
                        Err(err) => note_failure(failures, &what, err),
                    }
                    let what = format!("read inputs of {id}");
                    match load_inputs(&conn, &id) {
                        Ok(inputs) => ticket.inputs = inputs,
                        Err(err) => note_failure(failures, &what, err),
                    }
                }
            }
            Err(err) => note_failure(failures, "read tickets", err),
        }

        match read_rows(
            &conn,
            "SELECT kind, ticket_id FROM effect ORDER BY seq",
            (),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        ) {
            Ok(effects) => state.effects = effects,
            Err(err) => note_failure(failures, "read effects", err),
        }

        match read_rows(
            &conn,
            "SELECT id, task, every_seconds, thread, next_due, kind, once, acceptance FROM timer ORDER BY rowid",
            (),
            |row| {
                let acceptance = row
                    .get::<_, String>(7)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                    .unwrap_or_default();
                Ok(TimerSpec {
                    id: row.get(0)?,
                    task: row.get(1)?,
                    // Zero is the honest reading for a one-shot: it has no
                    // period, and every use of the field guards the division.
                    every_seconds: row.get::<_, i64>(2)?.max(0) as u64,
                    thread: row.get(3)?,
                    next_due: row.get::<_, i64>(4)?.max(0) as u64,
                    // An unreadable kind is a goal: the safe reading is "an
                    // instruction", never "run this line verbatim".
                    kind: row
                        .get::<_, String>(5)
                        .ok()
                        .and_then(|raw| raw.parse().ok())
                        .unwrap_or_default(),
                    once: row.get::<_, i64>(6).unwrap_or(0) != 0,
                    acceptance,
                })
            },
        ) {
            Ok(timers) => state.timers = timers,
            Err(err) => note_failure(failures, "read timers", err),
        }

        // A payload that cannot be decoded is skipped with its neighbours left
        // intact: losing one approval question must not lose the rest.
        match read_rows(
            &conn,
            "SELECT payload FROM decision ORDER BY rowid",
            (),
            |row| row.get::<_, String>(0),
        ) {
            Ok(payloads) => {
                for payload in payloads {
                    match serde_json::from_str(&payload) {
                        Ok(decision) => state.decisions.push(decision),
                        Err(err) => tracing::warn!(%err, "supervisor store: bad decision payload"),
                    }
                }
            }
            Err(err) => note_failure(failures, "read decisions", err),
        }

        match read_rows(
            &conn,
            "SELECT payload FROM watch ORDER BY rowid",
            (),
            |row| row.get::<_, String>(0),
        ) {
            Ok(payloads) => {
                for payload in payloads {
                    match serde_json::from_str(&payload) {
                        Ok(item) => state.watch.push(item),
                        Err(err) => tracing::warn!(%err, "supervisor store: bad watch payload"),
                    }
                }
            }
            Err(err) => note_failure(failures, "read watch", err),
        }

        match read_rows(
            &conn,
            "SELECT payload FROM notice ORDER BY seq",
            (),
            |row| row.get::<_, String>(0),
        ) {
            Ok(payloads) => {
                for payload in payloads {
                    match serde_json::from_str(&payload) {
                        Ok(notice) => state.notices.push(notice),
                        Err(err) => tracing::warn!(%err, "supervisor store: bad notice payload"),
                    }
                }
            }
            Err(err) => note_failure(failures, "read notices", err),
        }

        // One row, read whole. A payload that cannot be decoded is an empty
        // memory, which costs a re-proposal at worst; refusing the load would
        // cost the tickets. An absent row is simply a fresh memory.
        match read_rows(
            &conn,
            "SELECT id, failures, muted FROM timer_health",
            (),
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    TimerHealth {
                        failures: row.get::<_, i64>(1)?.clamp(0, i64::from(u32::MAX)) as u32,
                        muted: row.get::<_, i64>(2)? != 0,
                    },
                ))
            },
        ) {
            Ok(rows) => {
                for (id, health) in rows {
                    state.timer_health.insert(id, health);
                }
            }
            Err(err) => note_failure(failures, "read timer health", err),
        }

        match read_rows(
            &conn,
            "SELECT ticket, tool, target, at FROM approval_grant ORDER BY seq",
            (),
            |row| {
                Ok(crate::decision::ApprovalGrant {
                    ticket: row.get::<_, String>(0)?,
                    tool: row.get::<_, String>(1)?,
                    target: row.get::<_, String>(2)?,
                    at: row.get::<_, i64>(3)?.max(0) as u64,
                })
            },
        ) {
            Ok(grants) => state.grants = grants,
            Err(err) => note_failure(failures, "read approval grants", err),
        }

        match conn.query_row(
            "SELECT payload FROM explore WHERE id = 'memory'",
            (),
            |row| row.get::<_, String>(0),
        ) {
            Ok(payload) => match serde_json::from_str(&payload) {
                Ok(memory) => state.explore = memory,
                Err(err) => tracing::warn!(%err, "supervisor store: bad explore payload"),
            },
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(err) => note_failure(failures, "read explore memory", err.to_string()),
        }

        match conn.query_row(
            "SELECT payload FROM proactive_state WHERE id = 'state'",
            (),
            |row| row.get::<_, String>(0),
        ) {
            Ok(payload) => match serde_json::from_str(&payload) {
                Ok(proactive) => state.proactive_state = proactive,
                Err(err) => tracing::warn!(%err, "supervisor store: bad proactive state payload"),
            },
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(err) => note_failure(failures, "read proactive state", err.to_string()),
        }

        match read_rows(
            &conn,
            "SELECT payload FROM proactive_log ORDER BY seq",
            (),
            |row| row.get::<_, String>(0),
        ) {
            Ok(payloads) => {
                for payload in payloads {
                    match serde_json::from_str(&payload) {
                        Ok(entry) => state.proactive_log.push(entry),
                        Err(err) => {
                            tracing::warn!(%err, "supervisor store: bad proactive log payload")
                        }
                    }
                }
            }
            Err(err) => note_failure(failures, "read proactive log", err),
        }

        match conn.query_row(
            "SELECT payload FROM timer_history WHERE id = 'state'",
            (),
            |row| row.get::<_, String>(0),
        ) {
            Ok(payload) => match serde_json::from_str::<TimerHistoryPayload>(&payload) {
                Ok(history) => {
                    state.timer_runs = history.runs;
                    state.timer_run_totals = history.totals;
                }
                Err(err) => tracing::warn!(%err, "supervisor store: bad timer history payload"),
            },
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(err) => note_failure(failures, "read timer history", err.to_string()),
        }
    }
}

/// Collect every row of `sql` that decodes.
///
/// A row whose columns cannot be read is skipped with a warning, because one
/// corrupt row must not cost its neighbours; a *statement* failure is returned
/// so the caller can tell "no rows" from "could not look".
fn read_rows<T, F, P>(conn: &Connection, sql: &str, binds: P, map: F) -> Result<Vec<T>, String>
where
    F: Fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    P: rusqlite::Params,
{
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let mut rows = stmt.query(binds).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        match map(row) {
            Ok(value) => out.push(value),
            Err(err) => tracing::warn!(%err, "supervisor store: skipping unreadable row"),
        }
    }
    Ok(out)
}

/// Record one query failure, naming the table so the message says which part
/// of the state is missing.
fn note_failure(failures: &mut Vec<String>, what: &str, err: String) {
    failures.push(format!("{what}: {err}"));
}

fn load_assignments(conn: &Connection, ticket_id: &str) -> Result<Vec<Assignment>, String> {
    let rows = read_rows(
        conn,
        "SELECT seq, state, report_state, report_summary, report_question, worker
         FROM assignment WHERE ticket_id = ?1 ORDER BY seq",
        params![ticket_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        },
    )?;
    Ok(rows
        .into_iter()
        .map(
            |(seq, state, report_state, summary, question, worker)| Assignment {
                id: format!("{ticket_id}-{}", seq + 1),
                state: parse_assignment_state(&state),
                report: report_state.map(|state| Report {
                    state: parse_report_state(&state),
                    summary: summary.unwrap_or_default(),
                    question,
                    // Reviews are not persisted separately: a restored ticket
                    // is re-dispatched by the watchdog, which decides afresh.
                    reviewed: false,
                }),
                worker: worker.unwrap_or_default(),
            },
        )
        .collect())
}

fn load_inputs(conn: &Connection, ticket_id: &str) -> Result<Vec<TicketInput>, String> {
    read_rows(
        conn,
        "SELECT trigger_id, text, read FROM input WHERE ticket_id = ?1 ORDER BY seq",
        params![ticket_id],
        |row| {
            Ok(TicketInput {
                trigger_id: row.get(0)?,
                text: row.get(1)?,
                read: row.get::<_, i64>(2)? != 0,
            })
        },
    )
}
