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

use std::path::PathBuf;

use rusqlite::Connection;

mod convert;
mod model;
mod query;
mod schema;
mod snapshot;

#[cfg(test)]
mod tests;

pub use model::{
    is_direct_command_trigger, period_label, Persisted, TimerHealth, TimerKind, TimerRun,
    TimerSpec, PROACTIVE_COMMAND_TRIGGER_PREFIX, TIMER_COMMAND_TRIGGER_PREFIX,
};
pub use schema::Location;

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
