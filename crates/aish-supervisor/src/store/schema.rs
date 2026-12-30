use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};

use super::Store;

/// Where the supervisor's state lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// No persistence: the supervisor is a scratch pad.
    Memory,
    /// A SQLite file.
    File(PathBuf),
}

impl Location {
    /// The default file next to the session database.
    pub fn default_file() -> Self {
        let base = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
        Location::File(base.join("aish").join("supervisor.db"))
    }

    /// Open the store, creating the schema when needed.
    pub fn open(&self) -> Result<Store, String> {
        match self {
            Location::Memory => Ok(Store::memory()),
            Location::File(path) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("create {}: {e}", parent.display()))?;
                }
                let conn =
                    Connection::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
                init_schema(&conn)?;
                migrate_schema(&conn)?;
                // Owner-only, the rule `sessions.db` follows. This file holds
                // every ticket title, the worker prompts and the approval cards
                // — what the person asked for and what the board decided — so a
                // umask-derived 0644 leaves the board's whole history readable
                // by every account on the machine. Applied after the schema so
                // the mode also covers a file this call just created.
                restrict_store_permissions(path);
                Ok(Store {
                    conn: Some(std::sync::Arc::new(parking_lot::Mutex::new(conn))),
                    path: Some(path.clone()),
                    load_failure: std::sync::Arc::new(parking_lot::Mutex::new(None)),
                })
            }
        }
    }
}

/// Tighten the store and its sidecars to owner-only.
///
/// The sidecars matter as much as the file: `-wal` holds committed rows that
/// have not been checkpointed yet, so a 0600 database with a 0644 `-wal` still
/// leaks the same text. Best effort — a filesystem that refuses the chmod
/// leaves the store usable, which is why this only logs.
fn restrict_store_permissions(db_path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let mut candidates = vec![db_path.to_path_buf()];
    if let Some(name) = db_path.file_name().and_then(|n| n.to_str()) {
        let parent = db_path.parent().unwrap_or_else(|| Path::new("."));
        candidates.push(parent.join(format!("{name}-wal")));
        candidates.push(parent.join(format!("{name}-shm")));
        // The lease and spawn markers name the owning process and its socket;
        // they carry no conversation text, but they are private state all the
        // same and sit in the same directory.
        candidates.push(parent.join(format!("{name}.lease")));
        candidates.push(parent.join(format!("{name}.spawn")));
    }
    for path in candidates {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let mode = meta.permissions().mode();
        if mode & 0o077 == 0 {
            continue;
        }
        let mut perms = meta.permissions();
        perms.set_mode(0o600);
        if let Err(error) = std::fs::set_permissions(&path, perms) {
            tracing::warn!(
                path = %path.display(),
                %error,
                "cannot tighten supervisor store permissions"
            );
        }
    }
}

fn init_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ticket (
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
             started_at INTEGER NOT NULL DEFAULT 0,
             attempts INTEGER NOT NULL DEFAULT 0,
             card TEXT,
             conversing INTEGER NOT NULL DEFAULT 0,
             origin TEXT,
             direct_command_approved INTEGER NOT NULL DEFAULT 0,
             next_assignment INTEGER NOT NULL DEFAULT 0,
             next_input INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS assignment (
             ticket_id TEXT NOT NULL,
             seq INTEGER NOT NULL,
             state TEXT NOT NULL,
             report_state TEXT,
             report_summary TEXT,
             report_question TEXT,
             worker TEXT,
             PRIMARY KEY (ticket_id, seq)
         );
         CREATE TABLE IF NOT EXISTS input (
             ticket_id TEXT NOT NULL,
             seq INTEGER NOT NULL,
             trigger_id TEXT NOT NULL,
             text TEXT NOT NULL,
             read INTEGER NOT NULL,
             PRIMARY KEY (ticket_id, seq)
         );
         CREATE TABLE IF NOT EXISTS effect (
             seq INTEGER PRIMARY KEY AUTOINCREMENT,
             kind TEXT NOT NULL,
             ticket_id TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS timer (
             id TEXT PRIMARY KEY,
             task TEXT NOT NULL,
             every_seconds INTEGER NOT NULL,
             thread TEXT NOT NULL,
             next_due INTEGER NOT NULL,
             kind TEXT NOT NULL DEFAULT 'goal',
             once INTEGER NOT NULL DEFAULT 0,
             acceptance TEXT NOT NULL DEFAULT '[]'
         );
         CREATE TABLE IF NOT EXISTS decision (
             id TEXT PRIMARY KEY,
             payload TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS watch (
             id TEXT PRIMARY KEY,
             payload TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS notice (
             seq INTEGER PRIMARY KEY AUTOINCREMENT,
             id TEXT NOT NULL,
             payload TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS explore (
             id TEXT PRIMARY KEY,
             payload TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS timer_health (
             id TEXT PRIMARY KEY,
             failures INTEGER NOT NULL,
             muted INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS approval_grant (
             seq INTEGER PRIMARY KEY AUTOINCREMENT,
             ticket TEXT NOT NULL,
             tool TEXT NOT NULL,
             target TEXT NOT NULL,
             at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS proactive_log (
             seq INTEGER PRIMARY KEY AUTOINCREMENT,
             id TEXT NOT NULL,
             payload TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS proactive_state (
             id TEXT PRIMARY KEY,
             payload TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS timer_history (
             id TEXT PRIMARY KEY,
             payload TEXT NOT NULL
         );",
    )
    .map_err(|e| format!("create schema: {e}"))
}

/// Bring a store written by an older binary up to the current schema.
///
/// `CREATE TABLE IF NOT EXISTS` cannot add a column to an existing table, so
/// the `worker` column (added when worker attribution landed) is missing from
/// stores created before it. Column additions are checked by name and applied
/// with `ALTER TABLE`; deleting the db would lose ticket history.
fn migrate_schema(conn: &Connection) -> Result<(), String> {
    let mut have_worker = false;
    {
        let mut stmt = conn
            .prepare("PRAGMA table_info(assignment)")
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let name: String = row.get(1).map_err(|e| e.to_string())?;
            if name == "worker" {
                have_worker = true;
            }
        }
    }
    if !have_worker {
        conn.execute_batch("ALTER TABLE assignment ADD COLUMN worker TEXT;")
            .map_err(|e| format!("add worker column: {e}"))?;
    }
    // Columns added after the first release. Each is checked by name and added
    // with `ALTER TABLE`, because `CREATE TABLE IF NOT EXISTS` cannot widen a
    // table that already exists.
    let added: [(&str, &str); 10] = [
        (
            "prereqs",
            "ALTER TABLE ticket ADD COLUMN prereqs TEXT NOT NULL DEFAULT '[]';",
        ),
        (
            "priority",
            "ALTER TABLE ticket ADD COLUMN priority INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "acceptance",
            "ALTER TABLE ticket ADD COLUMN acceptance TEXT NOT NULL DEFAULT '[]';",
        ),
        (
            "last_progress_at",
            "ALTER TABLE ticket ADD COLUMN last_progress_at INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "started_at",
            "ALTER TABLE ticket ADD COLUMN started_at INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "attempts",
            "ALTER TABLE ticket ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;",
        ),
        // The result card replaces the raw report text as a session's durable
        // record. Nullable on purpose: a store written before it has none, and
        // a NULL card is an honest "no card yet".
        ("card", "ALTER TABLE ticket ADD COLUMN card TEXT;"),
        // Whether a worker answered and is still listening. `0` for every store
        // written before it, which is the safe reading: a restored ticket is not
        // in a conversation until a worker says it is.
        (
            "conversing",
            "ALTER TABLE ticket ADD COLUMN conversing INTEGER NOT NULL DEFAULT 0;",
        ),
        // Proactive provenance is nullable: a ticket created by a person or a
        // planner has no origin, which is also what a pre-proactive store means.
        ("origin", "ALTER TABLE ticket ADD COLUMN origin TEXT;"),
        // Explicit approval for a direct-command ticket; false for older rows.
        (
            "direct_command_approved",
            "ALTER TABLE ticket ADD COLUMN direct_command_approved INTEGER NOT NULL DEFAULT 0;",
        ),
    ];
    let existing = ticket_columns(conn)?;
    for (name, statement) in added {
        if !existing.iter().any(|column| column == name) {
            conn.execute_batch(statement)
                .map_err(|e| format!("add {name} column: {e}"))?;
        }
    }
    // The timer table predates the command/goal split, so a store written
    // before it has no `kind` column and every row is a goal — which is what
    // the default backfills. Checked by name because `CREATE TABLE IF NOT
    // EXISTS` cannot widen a table that already exists.
    let timer_columns = table_columns(conn, "timer")?;
    if !timer_columns.is_empty() && !timer_columns.iter().any(|column| column == "kind") {
        conn.execute_batch("ALTER TABLE timer ADD COLUMN kind TEXT NOT NULL DEFAULT 'goal';")
            .map_err(|e| format!("add timer.kind column: {e}"))?;
    }
    // A periodic timer is what every row written before this column was, so
    // the default is the whole migration.
    if !timer_columns.is_empty() && !timer_columns.iter().any(|column| column == "once") {
        conn.execute_batch("ALTER TABLE timer ADD COLUMN once INTEGER NOT NULL DEFAULT 0;")
            .map_err(|e| format!("add timer.once column: {e}"))?;
    }
    // Scheduled tickets carry the planner's acceptance criteria from here so
    // review has a contract; an old store backfills an empty list.
    if !timer_columns.is_empty() && !timer_columns.iter().any(|column| column == "acceptance") {
        conn.execute_batch("ALTER TABLE timer ADD COLUMN acceptance TEXT NOT NULL DEFAULT '[]';")
            .map_err(|e| format!("add timer.acceptance column: {e}"))?;
    }
    purge_tombstones(conn)?;
    Ok(())
}

/// Remove the tombstones a soft-delete store left behind, and the column that
/// recorded them.
///
/// An earlier design deleted a session by stamping `deleted_at` on its ticket
/// row instead of removing it. That is invisible to every current reader: the
/// load does not select the column, so a tombstoned ticket came back as a live
/// session on the next start — the deleted work reappeared and could be
/// resumed. A delete is permanent now, so the rows carrying that mark are
/// *data* to remove, not schema to tidy: this runs during the open, before
/// anything can read them, and drops their child rows (assignments, inputs,
/// queued effects) with them so no orphan is left pointing at a ticket that is
/// gone.
///
/// The column itself is dropped too, so the schema cannot tempt a future writer
/// into re-introducing the mark. A database that never had the column — every
/// store written by the current code — is untouched, and the statement is a
/// no-op on it.
fn purge_tombstones(conn: &Connection) -> Result<(), String> {
    if !ticket_columns(conn)?
        .iter()
        .any(|column| column == "deleted_at")
    {
        return Ok(());
    }
    // The ids are collected first and the deletes then name them one by one:
    // deleting from a table by a subquery over the same table is exactly the
    // statement whose meaning a future reader would have to re-derive.
    let tombstoned: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT id FROM ticket
                 WHERE deleted_at IS NOT NULL
                   AND CAST(deleted_at AS TEXT) NOT IN ('', '0')",
            )
            .map_err(|e| format!("read tombstoned tickets: {e}"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| format!("read tombstoned tickets: {e}"))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()
            .map_err(|e| format!("read tombstoned tickets: {e}"))?
    };
    if !tombstoned.is_empty() {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("begin tombstone purge: {e}"))?;
        for table in ["assignment", "input", "effect"] {
            let statement = format!("DELETE FROM {table} WHERE ticket_id = ?1");
            for id in &tombstoned {
                tx.execute(&statement, params![id])
                    .map_err(|e| format!("purge {table} tombstones: {e}"))?;
            }
        }
        for id in &tombstoned {
            tx.execute("DELETE FROM ticket WHERE id = ?1", params![id])
                .map_err(|e| format!("purge ticket tombstones: {e}"))?;
        }
        tx.commit()
            .map_err(|e| format!("commit tombstone purge: {e}"))?;
        tracing::info!(
            "supervisor store: dropped {} tombstoned session(s)",
            tombstoned.len()
        );
    }
    // The rows are what mattered; a SQLite too old to drop a column leaves a
    // column no reader selects and every writer names around, which is
    // harmless. Failing the open over it would cost the board for cosmetics.
    // The column goes even when no row carried it: leaving it would keep the
    // soft-delete shape available to a future writer.
    if let Err(err) = conn.execute_batch("ALTER TABLE ticket DROP COLUMN deleted_at;") {
        tracing::warn!(%err, "supervisor store: could not drop the deleted_at column");
    }
    Ok(())
}

/// The column names currently on `table`.
///
/// An absent table yields an empty list rather than an error: a store created
/// before a table existed must still migrate the tables it does have.
fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    let mut names = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        names.push(row.get::<_, String>(1).map_err(|e| e.to_string())?);
    }
    Ok(names)
}

/// The column names currently on the `ticket` table.
fn ticket_columns(conn: &Connection) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(ticket)")
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    let mut names = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        names.push(row.get::<_, String>(1).map_err(|e| e.to_string())?);
    }
    Ok(names)
}
