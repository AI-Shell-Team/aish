use std::path::Path;

use super::super::*;
use super::{ask, temp_store};
use crate::Supervisor;

/// A connection to the same file, for damaging or reading it behind the
/// store's back.
fn raw(dir: &tempfile::TempDir) -> rusqlite::Connection {
    rusqlite::Connection::open(dir.path().join("supervisor.db")).unwrap()
}

/// A supervisor with one accepted ticket and one pending decision, so a
/// lost load is visible in more than one table.
fn seeded_store(dir: &tempfile::TempDir) -> (Store, crate::Persisted) {
    let store = temp_store(dir);
    let supervisor = Supervisor::new();
    supervisor.receive(&ask("fix the parser", "th1"));
    let mut persisted = supervisor.export();
    use crate::decision::{Decision, DecisionKind, DecisionState, RiskTier};
    persisted.decisions = vec![Decision {
        id: "d-keep".to_string(),
        kind: DecisionKind::DangerousTool,
        ticket: "tk-1".to_string(),
        tool: "bash".to_string(),
        args_summary: "rm -rf /tmp/x".to_string(),
        target: "rm -rf /tmp/x".to_string(),
        risk: RiskTier::High,
        why: "destructive".to_string(),
        state: DecisionState::Pending,
        at: 7,
        spec: None,
        scope: crate::decision::ApprovalScope::Once,
        action: None,
        requires_explicit_confirmation: false,
    }];
    persisted.timers = vec![TimerSpec {
        id: "t1".to_string(),
        task: "check the disk".to_string(),
        every_seconds: 60,
        thread: "th1".to_string(),
        next_due: 600,
        kind: TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    }];
    store.save(&persisted).expect("seeded");
    (store, persisted)
}

#[test]
fn a_failed_read_is_reported_rather_than_looking_empty() {
    // Regression: a query failure used to yield "no tickets", and the next
    // save then deleted the rows the read never saw — losing accepted
    // tickets and unanswered decisions across a restart.
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = seeded_store(&dir);
    let before = {
        let conn = raw(&dir);
        (
            conn.query_row("SELECT COUNT(*) FROM ticket", (), |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            conn.query_row("SELECT COUNT(*) FROM effect", (), |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            conn.query_row("SELECT COUNT(*) FROM timer", (), |row| row.get::<_, i64>(0))
                .unwrap(),
        )
    };
    assert_eq!(before.0, 1, "the seed has a ticket");
    raw(&dir)
        .execute_batch("DROP TABLE decision;")
        .expect("decision table removed to simulate a broken store");

    let err = store.try_load().expect_err("a missing table is a failure");
    assert!(err.contains("decision"), "the error names the table: {err}");

    // The total interface still hands over what it could read...
    let partial = store.load();
    assert_eq!(partial.tickets.len(), 1, "tickets before the failure load");
    assert!(partial.decisions.is_empty());

    // ...but that partial view may not be written back.
    let err = store
        .save(&Persisted::default())
        .expect_err("a save after a failed read must be refused");
    assert!(
        err.contains("refusing"),
        "the refusal explains itself: {err}"
    );

    // The rows on disk are untouched.
    let conn = raw(&dir);
    let tickets: i64 = conn
        .query_row("SELECT COUNT(*) FROM ticket", (), |row| row.get(0))
        .unwrap();
    assert_eq!(
        tickets, before.0,
        "the ticket row survived the refused save"
    );
    let effects: i64 = conn
        .query_row("SELECT COUNT(*) FROM effect", (), |row| row.get(0))
        .unwrap();
    assert_eq!(effects, before.1, "the queued effect survived");
    let timers: i64 = conn
        .query_row("SELECT COUNT(*) FROM timer", (), |row| row.get(0))
        .unwrap();
    assert_eq!(timers, before.2, "the timer rows survived");
    let title: String = conn
        .query_row("SELECT title FROM ticket", (), |row| row.get(0))
        .unwrap();
    assert_eq!(
        title, "fix the parser",
        "the ticket is byte-for-byte intact"
    );
}

#[test]
fn a_clean_read_clears_the_block() {
    let dir = tempfile::tempdir().unwrap();
    let (store, persisted) = seeded_store(&dir);
    raw(&dir)
        .execute_batch("DROP TABLE watch;")
        .expect("watch table removed");
    assert!(store.try_load().is_err());
    assert!(store.save(&persisted).is_err());

    // Repairing the schema makes the store usable again: the read sees
    // every table, so the partial-view hazard is gone.
    raw(&dir)
        .execute_batch("CREATE TABLE watch (id TEXT PRIMARY KEY, payload TEXT NOT NULL);")
        .expect("watch table restored");
    let loaded = store.try_load().expect("a repaired store loads");
    assert_eq!(loaded.tickets.len(), 1);
    assert_eq!(loaded.decisions.len(), 1);
    store
        .save(&persisted)
        .expect("saving works after a clean read");
}

#[test]
fn the_block_is_shared_between_clones() {
    // Every clone points at the same file, so a clone that read a broken
    // schema must stop its siblings from rewriting the rows it missed.
    let dir = tempfile::tempdir().unwrap();
    let (store, persisted) = seeded_store(&dir);
    let sibling = store.clone();
    raw(&dir)
        .execute_batch("DROP TABLE notice;")
        .expect("notice table removed");
    assert!(store.try_load().is_err());
    assert!(
        sibling.save(&persisted).is_err(),
        "the block is not per clone"
    );
}

#[test]
fn every_table_read_failure_fails_closed() {
    // Fail closed for *every* table, not just the ones that hold tickets: a
    // missing `timer`, `decision`, `watch`, `notice`, `explore` or `effect`
    // table used to read as "nothing stored", and the next save then
    // deleted rows the read never saw.
    for table in [
        "ticket",
        "assignment",
        "input",
        "effect",
        "timer",
        "decision",
        "watch",
        "notice",
        "explore",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (store, persisted) = seeded_store(&dir);
        raw(&dir)
            .execute_batch(&format!("DROP TABLE {table};"))
            .expect("table dropped");

        let err = store
            .try_load()
            .expect_err(&format!("a missing {table} table must be reported"));
        assert!(
            err.contains(table),
            "the error names what could not be read: {err}"
        );

        // The legacy total interface keeps its contract: no panic, and it
        // hands over whatever tables still answered. Only losing the
        // `ticket` table itself can hide a ticket.
        let partial = store.load();
        let expected = if table == "ticket" {
            0
        } else {
            persisted.tickets.len()
        };
        assert_eq!(
            partial.tickets.len(),
            expected,
            "the partial view is exactly the readable part"
        );

        // The partial view may not be written back, which is the actual fix.
        assert!(
            store.save(&persisted).is_err(),
            "a save after a failed {table} read must be refused"
        );
    }
}

#[test]
fn the_legacy_load_keeps_serving_a_partial_view_but_blocks_writes() {
    // Explicit decision on the old behaviour: `load()` stays total so a
    // front end that only reads can still show the tickets it does have,
    // but it is no longer a licence to save. The two halves are asserted
    // together because the bug was exactly their combination.
    let dir = tempfile::tempdir().unwrap();
    let (store, persisted) = seeded_store(&dir);
    raw(&dir)
        .execute_batch("DROP TABLE timer;")
        .expect("timer table removed");

    let partial = store.load();
    assert_eq!(
        partial.tickets.len(),
        persisted.tickets.len(),
        "the readable tables are still served"
    );
    assert_eq!(partial.decisions, persisted.decisions);
    assert_eq!(persisted.timers.len(), 1, "the seed has a timer to lose");
    assert!(partial.timers.is_empty(), "the unreadable table is empty");

    assert!(
        store.save(&Persisted::default()).is_err(),
        "the partial view is explicitly not a basis for a rewrite"
    );
}

#[test]
fn a_corrupt_row_is_still_skipped_without_blocking_saves() {
    // Row-level tolerance is unchanged: one undecodable payload costs that
    // payload and nothing else, and does not look like a broken store.
    let dir = tempfile::tempdir().unwrap();
    let (store, persisted) = seeded_store(&dir);
    raw(&dir)
        .execute(
            "INSERT INTO decision (id, payload) VALUES ('d-bad', '{not json')",
            (),
        )
        .expect("corrupt row written");

    let loaded = store.try_load().expect("a bad row is not a failed load");
    assert_eq!(
        loaded.decisions, persisted.decisions,
        "the good row survives"
    );
    store
        .save(&persisted)
        .expect("a corrupt row does not block saving");
    assert_eq!(store.try_load().unwrap().decisions, persisted.decisions);
}

#[test]
fn an_unreadable_ticket_row_is_skipped_row_by_row() {
    // A blob where the title's text belongs cannot be decoded into a
    // ticket; the neighbour is kept, matching the documented row-level
    // behaviour.
    let dir = tempfile::tempdir().unwrap();
    let (store, persisted) = seeded_store(&dir);
    raw(&dir)
        .execute_batch(
            "INSERT INTO ticket (id, title, thread, strength, basis, scope, ended, attention,
                                 prereqs, priority, acceptance, last_progress_at, attempts,
                                 card, next_assignment, next_input)
             VALUES ('tk-bad', x'00ff', 'th', 'explicit', 'direct', 's', 0, NULL,
                     '[]', 0, '[]', 0, 0, NULL, 0, 0);",
        )
        .expect("corrupt ticket written");

    let loaded = store.try_load().expect("row-level tolerance is preserved");
    assert_eq!(
        loaded.tickets.len(),
        1,
        "only the readable ticket comes back"
    );
    assert_eq!(loaded.tickets[0].id, persisted.tickets[0].id);
}

#[test]
fn opening_a_store_tightens_it_and_its_sidecars_to_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("supervisor.db");
    // A file an older build (or the process umask) created world-readable:
    // it holds every ticket title, worker prompt and approval card.
    std::fs::write(&path, b"").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    for suffix in ["-wal", "-shm"] {
        let side = dir.path().join(format!("supervisor.db{suffix}"));
        std::fs::write(&side, b"").unwrap();
        std::fs::set_permissions(&side, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    let _store = Location::File(path.clone()).open().expect("opens");

    let mode = |p: &Path| std::fs::metadata(p).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600, "database");
    for suffix in ["-wal", "-shm"] {
        let side = dir.path().join(format!("supervisor.db{suffix}"));
        assert_eq!(mode(&side), 0o600, "{suffix}: a WAL holds the same rows");
    }
}

#[test]
fn a_command_timer_uses_the_literal_command_as_trigger_text() {
    let mut timer = TimerSpec {
        id: "timer-command".to_string(),
        task: "printf 42".to_string(),
        every_seconds: 60,
        thread: "s".to_string(),
        next_due: 0,
        kind: TimerKind::Command,
        once: false,
        acceptance: Vec::new(),
    };
    assert_eq!(timer.trigger_text(), "printf 42");
    timer.acceptance = vec!["exit code is 0".to_string()];
    assert_eq!(timer.trigger_text(), "printf 42");
}

#[test]
fn timer_history_survives_a_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store = temp_store(&dir);
    let run = TimerRun {
        ticket_id: "tk-round".to_string(),
        title: "round trip".to_string(),
        started_at: 10,
        ended_at: 20,
        outcome: "failed".to_string(),
        detail: "first line".to_string(),
    };
    let mut persisted = Persisted::default();
    persisted
        .timer_runs
        .insert("tm-round".to_string(), vec![run]);
    store.save(&persisted).expect("saved");
    let loaded = store.load();
    assert_eq!(loaded.timer_runs, persisted.timer_runs);

    store.save(&Persisted::default()).expect("saved empty");
    let loaded = store.load();
    assert!(loaded.timer_runs.is_empty());

    {
        let conn = rusqlite::Connection::open(dir.path().join("supervisor.db")).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO timer_history (id, payload) VALUES ('state', '{bad')",
            [],
        )
        .unwrap();
    }
    let loaded = store.load();
    assert!(loaded.timer_runs.is_empty());
}
