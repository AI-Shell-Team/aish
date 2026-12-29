//! Durable state: what survives a restart.
//!
//! The supervisor's job when the process dies is to lose as little as possible
//! and, more importantly, never to lose *decisions*. Three rules shape this
//! module:
//!
//! 1. **Save after every command**, not on a timer. A ticket that was accepted
//!    but not yet launched must come back as accepted-but-queued, because the
//!    person was already told it started.
//! 2. **Load is total.** A row that cannot be parsed is skipped with a warning
//!    rather than failing the shell: a corrupt entry must not make the
//!    supervisor unusable.
//! 3. **A failed read never authorises a write.** A *query* failure (a missing
//!    table, a locked database, a broken schema) is not the same thing as "no
//!    tickets": the partial state is a best-effort view, and writing it back
//!    would erase the decisions the person already made. [`Store::load`] keeps
//!    the total behaviour for callers that can live with a partial view, while
//!    [`Store::try_load`] reports the failure so a production start can abort.
//!    Once a load failed, [`Store::save`] refuses to run until a clean load
//!    clears the flag.
//! 4. **A delete removes rows, never marks them.** A store written by the
//!    abandoned soft-delete design (`ticket.deleted_at`) is purged when it is
//!    opened, because a row kept as a tombstone is a row the load would hand
//!    back as live work. See [`Location::open`]'s migration step.

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};

use crate::domain::{
    Assignment, AssignmentState, Basis, Mandate, Report, ReportState, Strength, ThreadKey, Ticket,
    TicketInput,
};

/// Everything worth keeping across a restart.
///
/// The new fields carry `serde(default)` so a document written before they
/// existed still loads: an upgrade must not lose a person's tickets because a
/// field appeared later.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Persisted {
    /// Tickets, in creation order.
    pub tickets: Vec<Ticket>,
    /// Effects that were queued but not yet dispatched, as `(kind, ticket)`.
    pub effects: Vec<(String, String)>,
    /// Timers the user registered; fire on the daemon's clock.
    pub timers: Vec<TimerSpec>,
    /// Approval questions and their answers, oldest first.
    #[serde(default)]
    pub decisions: Vec<crate::decision::Decision>,
    /// Monitored values as of the last sampling pass.
    #[serde(default)]
    pub watch: Vec<crate::watch::WatchItem>,
    /// The supervisor's own lines in the conversation, oldest first. Kept so a
    /// restart does not erase the conversation the person was reading.
    #[serde(default)]
    pub notices: Vec<crate::notice::Notice>,
    /// What the exploration plugin has proposed and been refused. Defaulted so a
    /// store written before the plugin existed loads with an empty memory, which
    /// is the same state a fresh daemon starts from.
    #[serde(default)]
    pub explore: crate::explore::ExploreMemory,
    /// Consecutive failures and the pause state per timer id. Defaulted so a
    /// store written before it loads every timer as healthy, which is what its
    /// past fires say nothing about.
    #[serde(default)]
    pub timer_health: std::collections::HashMap<String, TimerHealth>,
    /// Standing approvals given for one ticket. Defaulted so a store written
    /// before scopes existed loads with none — every past answer was once-only.
    #[serde(default)]
    pub grants: Vec<crate::decision::ApprovalGrant>,
    /// Proactive decision-plane runtime state. Defaulted so a store written
    /// before the proactive plane existed loads as an empty state.
    #[serde(default)]
    pub proactive_state: crate::proactive::ProactiveState,
    /// Proactive audit log, oldest first. Bounded by
    /// [`crate::proactive::PROACTIVE_LOG_KEEP`].
    #[serde(default)]
    pub proactive_log: Vec<crate::proactive::ProactiveLogEntry>,
    /// Bounded run history per timer id, oldest first.
    #[serde(default)]
    pub timer_runs: std::collections::BTreeMap<String, Vec<TimerRun>>,
    /// Lifetime completed-run totals per timer id. Kept apart from the bounded
    /// history so `runs` reports the real count.
    #[serde(default)]
    pub timer_run_totals: std::collections::BTreeMap<String, u64>,
}

/// One completed run of a timer, kept after its ticket is pruned.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TimerRun {
    pub ticket_id: String,
    pub title: String,
    pub started_at: u64,
    pub ended_at: u64,
    pub outcome: String,
    pub detail: String,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct TimerHistoryPayload {
    #[serde(default)]
    runs: std::collections::BTreeMap<String, Vec<TimerRun>>,
    #[serde(default)]
    totals: std::collections::BTreeMap<String, u64>,
}

/// How one timer has been doing: failures in a row, and whether that paused it.
///
/// Kept beside the timer rather than inside [`TimerSpec`] so a timer's schedule
/// stays a fact the person registered, and "it has been failing" stays an
/// observation the supervisor made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TimerHealth {
    /// Fires or turns since the last successful turn, counted in a row.
    #[serde(default)]
    pub failures: u32,
    /// Set once the fatigue limit is reached. A muted timer is not fired at all
    /// until the person registers it again, which resets this.
    #[serde(default)]
    pub muted: bool,
}

/// What a timer's task text means.
///
/// The two kinds differ in *what the text is*, and that difference is the whole
/// reason the board can show them apart: a command is a literal line the
/// worker must run verbatim, while a goal is an instruction the worker
/// interprets. Neither kind authorizes anything on its own — a fired timer
/// becomes a ticket, and the ticket's worker still goes through the same
/// approval gate as work a person typed. A `Command` timer therefore cannot
/// turn `rm -rf /` into an unapproved execution: it makes the command
/// *explicit*, not *pre-approved*.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TimerKind {
    /// The task is a shell command line, run verbatim.
    Command,
    /// The task is an instruction for a worker. Default: every timer written
    /// before the kinds existed was one of these.
    #[default]
    Goal,
}

impl TimerKind {
    /// The wire/config name.
    pub fn as_str(self) -> &'static str {
        match self {
            TimerKind::Command => "command",
            TimerKind::Goal => "goal",
        }
    }

    /// The one-word label the AUTO row prints.
    pub fn label(self) -> &'static str {
        match self {
            TimerKind::Command => "cmd",
            TimerKind::Goal => "goal",
        }
    }
}

impl std::str::FromStr for TimerKind {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "command" | "cmd" => Ok(TimerKind::Command),
            "goal" | "ai" => Ok(TimerKind::Goal),
            other => Err(format!("unknown timer kind: {other} (command|goal)")),
        }
    }
}

/// Trigger id prefix marking a literal command timer ticket, whose input is
/// executed directly by the runtime instead of through an LLM worker.
pub const TIMER_COMMAND_TRIGGER_PREFIX: &str = "timer-command-";

/// Trigger id prefix marking a proactive direct-command ticket, also executed
/// without an LLM worker.
pub const PROACTIVE_COMMAND_TRIGGER_PREFIX: &str = "proactive-command-";

/// Whether a ticket input trigger is a literal command executed by the runtime.
pub fn is_direct_command_trigger(trigger_id: &str) -> bool {
    trigger_id.starts_with(TIMER_COMMAND_TRIGGER_PREFIX)
        || trigger_id.starts_with(PROACTIVE_COMMAND_TRIGGER_PREFIX)
}

/// A periodic task the user registered. Content-addressed `id` makes re-registering
/// the same schedule a no-op, and the daemon's scheduler turns a due timer into
/// a `TriggerKind::Timer` fire.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TimerSpec {
    /// Content-addressed id (schedule + task text).
    pub id: String,
    /// The task text, fired as the trigger's text.
    pub task: String,
    /// Seconds between fires.
    pub every_seconds: u64,
    /// Thread the fired triggers belong to (the registration's session).
    pub thread: String,
    /// Next due time, in the daemon's clock (unix seconds).
    pub next_due: u64,
    /// What `task` is: a literal command or an instruction. Defaulted so a
    /// store written before the kinds existed loads as `Goal`, which is what
    /// every timer written then actually was.
    #[serde(default)]
    pub kind: TimerKind,
    /// Whether this fires once at `next_due` and is then gone.
    ///
    /// A periodic timer is the shape the first scheduler had, and a person
    /// asking for "今天 17 点" has no period at all: `every_seconds` is zero
    /// and ignored here. Defaulted so every stored row keeps its meaning.
    #[serde(default)]
    pub once: bool,
    /// Acceptance criteria the fired ticket is reviewed against.
    ///
    /// A timer ticket has no planner round at fire time, so without this the
    /// reviewer received an empty criterion list and could only judge the goal
    /// conservatively. Defaulted so stores and clients written before the
    /// field keep loading as "no criteria".
    #[serde(default)]
    pub acceptance: Vec<String>,
}

impl TimerSpec {
    /// The task as the fired ticket's title and input text.
    ///
    /// A `Goal` and a `Command` both hand over the person's own words. A
    /// command timer is executed directly by the runtime, without an LLM or
    /// aish-exec, so the literal command is both the title and the mandate.
    pub fn trigger_text(&self) -> String {
        self.task.clone()
    }

    /// The period as a person reads it (`30m`, `2h`, `1d`).
    pub fn period_label(&self) -> String {
        period_label(self.every_seconds)
    }
}

/// Seconds as a compact period label.
///
/// Whole units only, largest first: a 90 s timer reads `1m` rather than
/// `1.5m`, because the label sits in a fixed-width column and a fraction would
/// push the next column off the row.
pub fn period_label(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3_599 => format!("{}m", seconds / 60),
        3_600..=86_399 => format!("{}h", seconds / 3_600),
        _ => format!("{}d", seconds / 86_400),
    }
}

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

/// A handle to the durable store.
/// Shareable handle. `rusqlite::Connection` is not `Sync`, so the connection
/// sits behind a mutex; saving is a short transaction and never holds the lock
/// across a worker turn.
#[derive(Clone)]
pub struct Store {
    conn: Option<std::sync::Arc<parking_lot::Mutex<Connection>>>,
    path: Option<PathBuf>,
    /// The last read failure, if the most recent load did not fully succeed.
    ///
    /// Shared between clones because every handle points at the same file: a
    /// clone that read a broken schema must not let its sibling overwrite the
    /// rows it never saw. Cleared only by a load that reads every table.
    load_failure: std::sync::Arc<parking_lot::Mutex<Option<String>>>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").field("path", &self.path).finish()
    }
}

impl Store {
    /// A store that writes nothing, for callers that need a [`Store`] but do
    /// not own durability.
    ///
    /// The daemon's `store` field is not optional because persistence is not
    /// optional in production: a scratch store makes that type honest for
    /// tests and for a caller that deliberately wants no disk. It reads as
    /// empty, which is not a read failure, and saves as a no-op, so a fixture
    /// built on it can exercise the same code paths as a real store without a
    /// tempdir.
    pub fn memory() -> Self {
        Store {
            conn: None,
            path: None,
            load_failure: std::sync::Arc::new(parking_lot::Mutex::new(None)),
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

    /// Fill `state` from the database, collecting every query failure.
    fn read_into(&self, state: &mut Persisted, failures: &mut Vec<String>) {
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

    /// Whether this store actually writes anything.
    pub fn is_durable(&self) -> bool {
        self.conn.is_some()
    }

    /// The file behind this store, if any.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

struct TicketSeed {
    id: String,
    title: String,
    thread: String,
    strength: String,
    basis: String,
    scope: String,
    ended: bool,
    attention: Option<String>,
    prereqs: Vec<String>,
    priority: u8,
    acceptance: Vec<String>,
    last_progress_at: u64,
    started_at: u64,
    attempts: u8,
    card: Option<crate::card::ResultCard>,
    conversing: bool,
    origin: Option<crate::domain::ProactiveOrigin>,
    direct_command_approved: bool,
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

fn strength_name(strength: Strength) -> &'static str {
    match strength {
        Strength::Explicit => "explicit",
        Strength::Inferred => "inferred",
    }
}

fn parse_strength(raw: &str) -> Strength {
    match raw {
        "explicit" => Strength::Explicit,
        _ => Strength::Inferred,
    }
}

fn basis_name(basis: Basis) -> &'static str {
    match basis {
        Basis::Direct => "direct",
        Basis::Followup => "followup",
        Basis::Proactive => "proactive",
    }
}

fn parse_basis(raw: &str) -> Basis {
    match raw {
        "direct" => Basis::Direct,
        "proactive" => Basis::Proactive,
        _ => Basis::Followup,
    }
}

fn assignment_state_name(state: AssignmentState) -> &'static str {
    match state {
        AssignmentState::Pending => "pending",
        AssignmentState::Running => "running",
        AssignmentState::Interrupted => "interrupted",
        AssignmentState::Ended => "ended",
    }
}

fn parse_assignment_state(raw: &str) -> AssignmentState {
    match raw {
        "running" => AssignmentState::Running,
        "interrupted" => AssignmentState::Interrupted,
        "ended" => AssignmentState::Ended,
        _ => AssignmentState::Pending,
    }
}

fn report_state_name(state: ReportState) -> &'static str {
    match state {
        ReportState::Progress => "progress",
        ReportState::Waiting => "waiting",
        ReportState::Ready => "ready",
        ReportState::Blocked => "blocked",
        ReportState::Failed => "failed",
        ReportState::Dropped => "dropped",
    }
}

fn parse_report_state(raw: &str) -> ReportState {
    match raw {
        "progress" => ReportState::Progress,
        "waiting" => ReportState::Waiting,
        "ready" => ReportState::Ready,
        "blocked" => ReportState::Blocked,
        "failed" => ReportState::Failed,
        _ => ReportState::Dropped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Actor, Trigger, TriggerKind};
    use crate::Supervisor;

    fn ask(text: &str, thread: &str) -> Trigger {
        Trigger {
            id: format!("h-{text}"),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: text.to_string(),
            thread: ThreadKey(thread.to_string()),
            acceptance: Vec::new(),
            at: 0,
        }
    }

    /// A store in a temporary file, so the real SQLite path is exercised.
    fn temp_store(dir: &tempfile::TempDir) -> Store {
        Location::File(dir.path().join("supervisor.db"))
            .open()
            .expect("store opens")
    }

    #[test]
    fn a_memory_store_is_durable_silently() {
        let store = Location::Memory.open().expect("memory opens");
        assert!(!store.is_durable());
        store.save(&Persisted::default()).expect("save is a no-op");
        assert!(store.load().tickets.is_empty());
        // A memory store has nothing to read, which is not a read failure: the
        // production entry point must not refuse to start on it.
        let loaded = store.try_load().expect("nothing to read is not a failure");
        assert!(loaded.tickets.is_empty());
    }

    #[test]
    fn a_store_without_the_worker_column_is_migrated_on_open() {
        // Regression: stores written before worker attribution lack the
        // `worker` column; opening them must ALTER it in, not fail every save.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE ticket (
                     id TEXT PRIMARY KEY, title TEXT NOT NULL, thread TEXT NOT NULL,
                     strength TEXT NOT NULL, basis TEXT NOT NULL, scope TEXT NOT NULL,
                     ended INTEGER NOT NULL, attention TEXT,
                     next_assignment INTEGER NOT NULL DEFAULT 0,
                     next_input INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE assignment (
                     ticket_id TEXT NOT NULL, seq INTEGER NOT NULL, state TEXT NOT NULL,
                     report_state TEXT, report_summary TEXT, report_question TEXT,
                     PRIMARY KEY (ticket_id, seq));
                 CREATE TABLE input (
                     ticket_id TEXT NOT NULL, seq INTEGER NOT NULL, trigger_id TEXT,
                     text TEXT NOT NULL, read INTEGER NOT NULL,
                     PRIMARY KEY (ticket_id, seq));
                 CREATE TABLE effect (
                     seq INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT, ticket_id TEXT);",
            )
            .unwrap();
        }
        // Opening an old store migrates it in place.
        let store = Location::File(path.clone())
            .open()
            .expect("old store opens");
        // And the save that used to fail now works.
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix the parser", "th1"));
        store
            .save(&supervisor.export())
            .expect("save after migration");
        assert_eq!(store.load().tickets.len(), 1);
    }

    #[test]
    fn tickets_survive_a_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix the parser", "th1"));

        let store = temp_store(&dir);
        store.save(&supervisor.export()).expect("saved");
        let loaded = store.load();

        assert_eq!(loaded.tickets.len(), 1);
        assert_eq!(loaded.tickets[0].title, "fix the parser");
        assert_eq!(loaded.tickets[0].mandate.strength, Strength::Explicit);
        assert_eq!(loaded.tickets[0].mandate.basis, Basis::Direct);
        assert_eq!(loaded.tickets[0].inputs.len(), 1);
        assert_eq!(loaded.tickets[0].inputs[0].text, "fix the parser");
    }

    #[test]
    fn watchdog_progress_and_attempts_survive_a_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("slow work", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        assert!(supervisor.assignment_started(&id, false));
        // One stall: the reaper stamps the clock and spends an attempt.
        let last = supervisor
            .export()
            .tickets
            .iter()
            .find(|ticket| ticket.id == id)
            .expect("ticket exported")
            .last_progress_at;
        assert!(last > 0, "a dispatch stamps progress");
        assert_eq!(
            supervisor.reap_stalled(last + 10, std::time::Duration::from_secs(5), 2),
            vec![id.clone()]
        );

        let store = temp_store(&dir);
        store.save(&supervisor.export()).expect("saved");
        let loaded = store.load();
        let ticket = &loaded.tickets[0];
        assert_eq!(ticket.attempts, 1, "the retry budget is durable");
        assert!(ticket.last_progress_at > 0);
        assert!(
            ticket
                .latest_report()
                .is_some_and(|report| report.summary.contains("stalled")),
            "the stall report is durable too"
        );
    }

    #[test]
    fn reports_and_attention_survive() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Progress,
                    summary: "halfway".to_string(),
                    question: Some("which file?".to_string()),
                    reviewed: false,
                },
            )
            .unwrap();

        let store = temp_store(&dir);
        store.save(&supervisor.export()).unwrap();
        let loaded = store.load();

        let ticket = &loaded.tickets[0];
        assert_eq!(ticket.attention.as_deref(), Some("which file?"));
        let report = ticket.latest_report().expect("report kept");
        assert_eq!(report.summary, "halfway");
        assert_eq!(report.question.as_deref(), Some("which file?"));
    }

    #[test]
    fn a_queued_effect_survives_so_work_is_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));

        let store = temp_store(&dir);
        store.save(&supervisor.export()).unwrap();
        let loaded = store.load();

        assert_eq!(
            loaded.effects.len(),
            1,
            "the launch decision must outlive the process"
        );
        assert_eq!(loaded.effects[0].0, "launch");
    }

    #[test]
    fn a_report_that_ends_the_turn_is_persisted_as_ended() {
        // The panel showed "running" forever because the assignment row kept
        // its pre-report state.
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);

        let store = temp_store(&dir);
        store.save(&supervisor.export()).unwrap();
        // A save before the report must show a running assignment.
        assert_eq!(
            store.load().tickets[0].assignments[0].state,
            AssignmentState::Running
        );

        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Ready,
                    summary: "done".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .unwrap();
        store.save(&supervisor.export()).unwrap();

        let loaded = store.load();
        let assignment = &loaded.tickets[0].assignments[0];
        assert_eq!(assignment.state, AssignmentState::Ended);
        assert_eq!(
            assignment.report.as_ref().map(|r| r.state),
            Some(ReportState::Ready)
        );
        assert_eq!(assignment.report.as_ref().unwrap().summary, "done");
    }

    #[test]
    fn a_restored_supervisor_keeps_its_stage() {
        // The point of persistence: a restart must not resurrect finished work
        // as if it were queued again, nor lose a blocked ticket's state.
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));
        let id = supervisor.view().rows()[0].id.clone();
        supervisor.assignment_started(&id, false);
        supervisor
            .report(
                &id,
                Report {
                    state: ReportState::Ready,
                    summary: "all done".to_string(),
                    question: None,
                    reviewed: false,
                },
            )
            .unwrap();

        let store = temp_store(&dir);
        store.save(&supervisor.export()).unwrap();

        let restored = Supervisor::from_persisted(store.load());
        let view = restored.view();
        assert_eq!(view.rows()[0].stage.label(), "Awaiting review");
        assert_eq!(view.rows()[0].detail, "all done");
    }

    #[test]
    fn saving_twice_does_not_duplicate_rows() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("fix", "th1"));

        let store = temp_store(&dir);
        store.save(&supervisor.export()).unwrap();
        store.save(&supervisor.export()).unwrap();

        assert_eq!(store.load().tickets.len(), 1);
    }

    #[test]
    fn the_database_file_is_created_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/supervisor.db");
        let store = Location::File(path.clone()).open().expect("opens");
        assert!(store.is_durable());
        assert_eq!(store.path(), Some(path.as_path()));
        assert!(path.exists(), "the file must exist after opening");
    }

    #[test]
    fn an_interrupted_assignment_survives_a_round_trip() {
        use crate::domain::{Assignment, AssignmentState};

        let supervisor = crate::Supervisor::new();
        let trigger = crate::Trigger {
            id: "delegate-crash".to_string(),
            kind: crate::domain::TriggerKind::UserAsk,
            actor: crate::domain::Actor::User,
            text: "finish the job".to_string(),
            thread: crate::domain::ThreadKey("t".to_string()),
            acceptance: Vec::new(),
            at: 0,
        };
        supervisor.receive(&trigger);
        let _ = supervisor.next_effect();
        let mut persisted = supervisor.export();
        persisted.effects.clear();
        for ticket in &mut persisted.tickets {
            ticket.assignments = vec![Assignment {
                id: "a-1".to_string(),
                state: AssignmentState::Interrupted,
                report: None,
                worker: "aish".to_string(),
            }];
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Location::File(dir.path().join("supervisor.db"))
            .open()
            .expect("file store");
        store.save(&persisted).expect("save");
        let loaded = store.load();
        let assignment = &loaded.tickets[0].assignments[0];
        assert_eq!(
            assignment.state,
            AssignmentState::Interrupted,
            "the interrupted state must not decay into running on reload"
        );
    }

    #[test]
    fn decisions_and_watch_survive_the_store_round_trip() {
        use crate::decision::{Decision, DecisionKind, DecisionState, RiskTier};
        use crate::watch::WatchItem;

        let dir = tempfile::tempdir().unwrap();
        let store = temp_store(&dir);
        let supervisor = Supervisor::new();
        let mut persisted = supervisor.export();
        persisted.decisions = vec![Decision {
            id: "d-1".to_string(),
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
        let mut watch = WatchItem::sample(
            &crate::watch::WatchSpec::new(
                "disk",
                "disk",
                crate::watch::WatchKind::Disk,
                "%",
                90.0,
                true,
            ),
            91.0,
            9,
        );
        watch.push_sample(93.0);
        persisted.watch = vec![watch];
        persisted.notices = vec![crate::notice::Notice::board("n-1", "disk 越界", 10)];
        persisted.timer_health.insert(
            "tm-1".to_string(),
            TimerHealth {
                failures: 4,
                muted: false,
            },
        );
        persisted.grants = vec![crate::decision::ApprovalGrant {
            ticket: "tk-1".to_string(),
            tool: "bash".to_string(),
            target: "cargo test --all".to_string(),
            at: 11,
        }];

        store.save(&persisted).expect("saved");
        let loaded = store.load();
        assert_eq!(loaded.decisions, persisted.decisions);
        assert_eq!(loaded.watch, persisted.watch);
        assert!(loaded.watch[0].is_bad());
        assert_eq!(loaded.watch[0].history, vec![91.0, 93.0]);
        assert_eq!(
            loaded.notices, persisted.notices,
            "the conversation survives"
        );
        assert_eq!(
            loaded.timer_health, persisted.timer_health,
            "a failure streak survives a restart"
        );
        assert_eq!(
            loaded.grants, persisted.grants,
            "a standing approval survives a restart"
        );
    }

    #[test]
    fn a_document_written_before_decisions_existed_still_loads() {
        // The upgrade path: `Persisted` gained `decisions` and `watch`, and a
        // JSON document from the previous build has neither. Loading must keep
        // the tickets and default the new fields, not refuse the file.
        let old = r#"{
            "tickets": [{
                "id": "tk-old",
                "title": "old work",
                "mandate": {"strength": "Explicit", "basis": "Direct", "scope": "old work"},
                "thread": "th-1",
                "ended": false,
                "prereqs": [],
                "priority": 0,
                "acceptance": [],
                "last_progress_at": 0,
                "attempts": 0,
                "attention": null,
                "assignments": [],
                "inputs": []
            }],
            "effects": [["launch", "tk-old"]],
            "timers": []
        }"#;
        let loaded: Persisted = serde_json::from_str(old).expect("old document loads");
        assert_eq!(loaded.tickets.len(), 1);
        assert_eq!(loaded.tickets[0].id, "tk-old");
        assert_eq!(
            loaded.effects,
            vec![("launch".to_string(), "tk-old".to_string())]
        );
        assert!(loaded.decisions.is_empty());
        assert!(loaded.watch.is_empty());
        // The result card defaults to "no card yet", which is the honest
        // reading of a document written before it existed.
        assert!(loaded.tickets[0].card.is_none());
    }

    #[test]
    fn a_result_card_survives_a_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let store = temp_store(&dir);
        let supervisor = Supervisor::new();
        let thread = ThreadKey("sess".to_string());
        let id = supervisor.create_session(&thread, "ship it", 0).unwrap();
        supervisor.record_card(
            &id,
            crate::card::ResultCard {
                body: "wrote the parser".to_string(),
                acceptance: Vec::new(),
                did: vec!["wrote the parser".to_string()],
                artifacts: vec!["src/parse.rs".to_string()],
                open_questions: Vec::new(),
            },
        );
        store.save(&supervisor.export()).expect("saved");

        let restored = Supervisor::from_persisted(store.load());
        let session = restored.session(&id).expect("still listed");
        let card = session.card.expect("card kept");
        assert_eq!(card.artifacts, vec!["src/parse.rs".to_string()]);
        assert_eq!(
            session.lifecycle,
            crate::hub::SessionLifecycle::Idle,
            "a session with no live turn reads as idle"
        );
    }

    #[test]
    fn a_store_written_before_the_card_columns_is_migrated_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old-lifecycle.db");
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
                     next_assignment INTEGER NOT NULL DEFAULT 0,
                     next_input INTEGER NOT NULL DEFAULT 0
                 );",
            )
            .unwrap();
        }
        let store = Location::File(path).open().expect("migrated");
        let persisted = store.load();
        assert!(persisted.tickets.is_empty());
        // The new column exists, so a ticket with a card can be written into
        // the upgraded file.
        let supervisor = Supervisor::new();
        let thread = ThreadKey("sess".to_string());
        let id = supervisor.create_session(&thread, "migrated", 0).unwrap();
        supervisor.record_card(
            &id,
            crate::card::ResultCard {
                body: "migrated".to_string(),
                acceptance: Vec::new(),
                did: vec!["migrated".to_string()],
                artifacts: Vec::new(),
                open_questions: Vec::new(),
            },
        );
        store
            .save(&supervisor.export())
            .expect("saved into the upgraded store");
        let restored = Supervisor::from_persisted(store.load());
        assert!(restored.session(&id).unwrap().card.is_some());
    }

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
}
