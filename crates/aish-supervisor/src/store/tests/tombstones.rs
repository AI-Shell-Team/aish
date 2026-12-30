use super::super::*;
use super::temp_store;
use crate::domain::ThreadKey;
use crate::Supervisor;

/// A store written by the soft-delete design: `ticket.deleted_at` exists and
/// the tombstoned rows are still there.
fn tombstoned_store(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let path = dir.path().join("tombstoned.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE ticket (
                 id TEXT PRIMARY KEY,
                 title TEXT NOT NULL,
                 thread TEXT NOT NULL,
                 strength TEXT NOT NULL,
                 basis TEXT NOT NULL,
                 scope TEXT NOT NULL,
                 ended INTEGER NOT NULL,
                 attention TEXT,
                 prereqs TEXT NOT NULL DEFAULT '[]',
                 priority INTEGER NOT NULL DEFAULT 0,
                 acceptance TEXT NOT NULL DEFAULT '[]',
                 last_progress_at INTEGER NOT NULL DEFAULT 0,
                 attempts INTEGER NOT NULL DEFAULT 0,
                 card TEXT,
                 next_assignment INTEGER NOT NULL DEFAULT 0,
                 next_input INTEGER NOT NULL DEFAULT 0,
                 deleted_at TEXT
             );
             CREATE TABLE assignment (
                 ticket_id TEXT NOT NULL, seq INTEGER NOT NULL, state TEXT NOT NULL,
                 report_state TEXT, report_summary TEXT, report_question TEXT,
                 worker TEXT, PRIMARY KEY (ticket_id, seq));
             CREATE TABLE input (
                 ticket_id TEXT NOT NULL, seq INTEGER NOT NULL, trigger_id TEXT NOT NULL,
                 text TEXT NOT NULL, read INTEGER NOT NULL, PRIMARY KEY (ticket_id, seq));
             CREATE TABLE effect (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL,
                 ticket_id TEXT NOT NULL);
             INSERT INTO ticket (id, title, thread, strength, basis, scope, ended)
                 VALUES ('tk-live', 'live work', 't', 'explicit', 'direct', 'live work', 0);
             INSERT INTO ticket (id, title, thread, strength, basis, scope, ended, deleted_at)
                 VALUES ('tk-gone', 'deleted work', 't', 'explicit', 'direct',
                         'deleted work', 0, '2026-01-01T00:00:00Z');
             INSERT INTO assignment (ticket_id, seq, state) VALUES ('tk-gone', 0, 'ended');
             INSERT INTO input (ticket_id, seq, trigger_id, text, read)
                 VALUES ('tk-gone', 0, 'h-gone', 'deleted work', 1);
             INSERT INTO effect (kind, ticket_id) VALUES ('launch', 'tk-gone');",
        )
        .unwrap();
    }
    path
}

#[test]
fn a_tombstoned_session_is_purged_on_open_and_never_comes_back() {
    // Regression: a store written by the soft-delete design kept its deleted
    // sessions as rows with `deleted_at` set. Nothing read that column, so
    // the delete was invisible to the load — the session reappeared as live
    // work after a restart. Opening the store now removes the rows.
    let dir = tempfile::tempdir().unwrap();
    let path = tombstoned_store(&dir);
    let store = Location::File(path.clone()).open().expect("opens");
    let persisted = store.load();

    let ids: Vec<&str> = persisted.tickets.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["tk-live"], "only the live session is loaded");
    assert!(persisted.effects.is_empty(), "its queued launch is gone");
    assert!(persisted
        .tickets
        .iter()
        .all(|ticket| ticket.id != "tk-gone"));

    // The rows, not just the view, are gone: a later save cannot bring them
    // back, and the children have no orphan pointing at a deleted ticket.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let tickets: i64 = conn
        .query_row("SELECT COUNT(*) FROM ticket", (), |row| row.get(0))
        .unwrap();
    assert_eq!(tickets, 1);
    for table in ["assignment", "input", "effect"] {
        let orphans: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE ticket_id = 'tk-gone'"),
                (),
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0, "{table} rows of a purged ticket are removed");
    }

    // The revived board does not list it and cannot resume it.
    let restored = Supervisor::from_persisted(persisted);
    assert!(restored.session("tk-gone").is_none());
    assert!(matches!(
        restored.resume_session("tk-gone"),
        Err(crate::Refusal::UnknownTicket(_))
    ));
    assert!(restored.session("tk-live").is_some());
}

#[test]
fn a_tombstone_column_with_only_live_rows_is_dropped_and_keeps_them() {
    // A store that gained the column but never used it must not lose its
    // live sessions: only rows *carrying* the mark are removed.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("column-only.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE ticket (
                 id TEXT PRIMARY KEY,
                 title TEXT NOT NULL,
                 thread TEXT NOT NULL,
                 strength TEXT NOT NULL,
                 basis TEXT NOT NULL,
                 scope TEXT NOT NULL,
                 ended INTEGER NOT NULL,
                 attention TEXT,
                 prereqs TEXT NOT NULL DEFAULT '[]',
                 priority INTEGER NOT NULL DEFAULT 0,
                 acceptance TEXT NOT NULL DEFAULT '[]',
                 last_progress_at INTEGER NOT NULL DEFAULT 0,
                 attempts INTEGER NOT NULL DEFAULT 0,
                 card TEXT,
                 next_assignment INTEGER NOT NULL DEFAULT 0,
                 next_input INTEGER NOT NULL DEFAULT 0,
                 deleted_at TEXT DEFAULT NULL
             );
             INSERT INTO ticket (id, title, thread, strength, basis, scope, ended)
                 VALUES ('tk-1', 'still here', 't', 'explicit', 'direct', 'still here', 0);",
        )
        .unwrap();
    }
    let store = Location::File(path.clone()).open().expect("opens");
    let persisted = store.load();
    assert_eq!(persisted.tickets.len(), 1, "a live row is untouched");
    assert_eq!(persisted.tickets[0].id, "tk-1");
    // The column is gone from the schema too, so no writer can be tempted
    // to re-introduce the mark.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let columns: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(ticket)").unwrap();
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<String>, _>>()
            .unwrap();
        rows
    };
    assert!(
        !columns.iter().any(|column| column == "deleted_at"),
        "the tombstone column is dropped: {columns:?}"
    );
}

#[test]
fn a_store_without_the_tombstone_column_is_untouched_by_the_purge() {
    // The common path: a database written by the current code. The purge is
    // a no-op, and re-opening it repeatedly must not change anything.
    let dir = tempfile::tempdir().unwrap();
    let store = temp_store(&dir);
    let supervisor = Supervisor::new();
    let thread = ThreadKey("sess".to_string());
    let id = supervisor
        .create_session(&thread, "no tombstones", 0)
        .unwrap();
    store.save(&supervisor.export()).expect("saved");

    let reopened = Location::File(store.path().unwrap().to_path_buf())
        .open()
        .expect("reopens");
    let loaded = reopened.load();
    assert_eq!(loaded.tickets.len(), 1);
    assert_eq!(loaded.tickets[0].id, id);
}
