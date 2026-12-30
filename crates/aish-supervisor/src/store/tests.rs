use super::*;
use crate::domain::{Actor, ThreadKey, Trigger, TriggerKind};

mod failures;
mod roundtrip;
mod tombstones;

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
