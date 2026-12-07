//! Durable archive of the supervisor's folded-away dialogue.
//!
//! The board contract (one ticket, one turn) requires the supervisor's conversation to be
//! compressed into a rolling summary at 60% of its budget *while* the
//! original words stay recoverable. This module is that archive: every turn a
//! compression removes from the context is appended here first, tagged with
//! the summary that replaced it, so the dialogue can be reconstructed round by
//! round.
//!
//! Two properties matter and both are enforced here:
//!
//! - **Nothing but the dialogue is stored.** Only `you`/`sup` turns are
//!   archived; worker output never reaches this table (§1.2).
//! - **A write either lands or the compression is refused.** The archive is
//!   the only copy left after the context drops the turns, so a failed write
//!   returns an error and [`crate::board_brain::Conversation`] keeps the
//!   turns in context instead.
//!
//! The table lives in the session database next to `ai_messages`, but is
//! separate from it: `/export` and `/report` read the shell's own transcript,
//! and the supervisor's dialogue is not part of that conversation.

use std::path::Path;
use std::sync::Arc;

use aish_session::SessionStore;
use parking_lot::Mutex;
use rusqlite::{params, OptionalExtension};

use crate::board_brain::ArchiveSink;
use crate::session_transcript::TranscriptSessionHandle;

/// Schema for the archive table.
///
/// `session_uuid` has no foreign key on purpose: the supervisor panel can be
/// opened before the session row is written, and a refused append would lose
/// a turn that the context has already dropped.
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS supervisor_dialogue (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_uuid TEXT NOT NULL,
    round        INTEGER NOT NULL,
    summary      TEXT NOT NULL,
    turn_index   INTEGER NOT NULL,
    speaker      TEXT NOT NULL,
    content      TEXT NOT NULL,
    created_at   TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_supervisor_dialogue_session
    ON supervisor_dialogue(session_uuid, seq);
"#;

/// One compression round, as archived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedRound {
    /// 1-based round number within the session.
    pub round: i64,
    /// The rolling summary this round produced.
    pub summary: String,
    /// The turns the round folded in, oldest first.
    pub turns: Vec<(String, String)>,
}

/// SQLite-backed [`ArchiveSink`] for the supervisor's compressed dialogue.
pub struct SupervisorArchive {
    /// Own connection: `rusqlite::Connection` is `Send` but not `Sync`, and
    /// the planner runs on the UI reactor while the shell keeps its own store.
    conn: Mutex<rusqlite::Connection>,
    /// The active session, retargeted by `/resume` and `/fork` so later
    /// rounds follow the conversation the person is looking at.
    session: TranscriptSessionHandle,
}

impl SupervisorArchive {
    /// Open the archive on the session database.
    ///
    /// Infallible at the call site, like the transcript recorder: a database
    /// that cannot be opened yields `None`, and the conversation then keeps
    /// its turns instead of compressing (see [`ArchiveSink`]).
    pub fn open(path: Option<&Path>, session: TranscriptSessionHandle) -> Option<Arc<Self>> {
        // `session_db_path` may be written with `~`, and `SessionStore::open`
        // does not expand it: expanding once here keeps the archive and the
        // transcript in the same file whatever the config says.
        let expanded = path.map(|path| {
            std::path::PathBuf::from(shellexpand::tilde(&path.to_string_lossy()).into_owned())
        });
        let conn = open_connection(expanded.as_deref())?;
        if let Err(error) = conn.execute_batch(SCHEMA) {
            tracing::warn!(%error, "supervisor archive cannot create its table");
            return None;
        }
        Some(Arc::new(Self {
            conn: Mutex::new(conn),
            session,
        }))
    }

    /// How many rounds the active session has archived.
    pub fn round_count(&self) -> Result<i64, String> {
        let session = self.session.current();
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT COALESCE(MAX(round), 0) FROM supervisor_dialogue WHERE session_uuid = ?1",
            params![session],
            |row| row.get(0),
        )
        .map_err(|e| format!("failed to read supervisor archive: {e}"))
    }

    /// Every archived round of the active session, oldest first.
    ///
    /// This is the traceability path: the context keeps only the summary, so
    /// the original words are recovered here, round by round.
    pub fn rounds(&self) -> Result<Vec<ArchivedRound>, String> {
        let session = self.session.current();
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT round, summary, turn_index, speaker, content
                 FROM supervisor_dialogue
                 WHERE session_uuid = ?1
                 ORDER BY round ASC, turn_index ASC",
            )
            .map_err(|e| format!("failed to prepare supervisor archive read: {e}"))?;
        let rows = stmt
            .query_map(params![session], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(|e| format!("failed to read supervisor archive: {e}"))?;
        let mut rounds: Vec<ArchivedRound> = Vec::new();
        for row in rows {
            let (round, summary, _index, speaker, content) =
                row.map_err(|e| format!("failed to read supervisor archive row: {e}"))?;
            match rounds.last_mut() {
                Some(last) if last.round == round => last.turns.push((speaker, content)),
                _ => rounds.push(ArchivedRound {
                    round,
                    summary,
                    turns: vec![(speaker, content)],
                }),
            }
        }
        Ok(rounds)
    }

    /// The archive as one appendix for a person asking "what did we say
    /// before you summarized it".
    pub fn transcript(&self) -> Result<String, String> {
        let mut out = String::new();
        for round in self.rounds()? {
            out.push_str(&format!("## round {}\n", round.round));
            out.push_str(&format!("summary: {}\n", round.summary));
            for (speaker, text) in round.turns {
                out.push_str(&format!("{speaker}: {text}\n"));
            }
            out.push('\n');
        }
        Ok(out)
    }
}

impl ArchiveSink for SupervisorArchive {
    fn archive(&self, summary: &str, turns: &[(String, String)]) -> Result<(), String> {
        if turns.is_empty() {
            return Ok(());
        }
        let session = self.session.current();
        let now = chrono::Utc::now().to_rfc3339();
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction()
            .map_err(|e| format!("failed to begin supervisor archive write: {e}"))?;
        // Idempotent per call: a replayed install must not duplicate rows, so
        // the last round is compared turn by turn — the same summary and the
        // same words in the same order is the round already on disk. Round
        // numbers are derived here rather than by the caller, so two writers
        // cannot mint the same number.
        // `MAX()` over an empty set is one NULL row, so the column reads as
        // `Option<i64>`; `optional()` only covers "no row".
        let last_round: Option<i64> = tx
            .query_row(
                "SELECT MAX(round) FROM supervisor_dialogue WHERE session_uuid = ?1",
                params![session],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()
            .map_err(|e| format!("failed to read the last supervisor archive round: {e}"))?
            .flatten();
        if let Some(last_round) = last_round {
            let mut stmt = tx
                .prepare(
                    "SELECT summary, speaker, content FROM supervisor_dialogue
                     WHERE session_uuid = ?1 AND round = ?2
                     ORDER BY turn_index ASC",
                )
                .map_err(|e| format!("failed to prepare supervisor archive replay check: {e}"))?;
            let previous: Vec<(String, String, String)> = stmt
                .query_map(params![session, last_round], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map_err(|e| format!("failed to read the last supervisor archive round: {e}"))?
                .collect::<Result<_, _>>()
                .map_err(|e| format!("failed to read the last supervisor archive row: {e}"))?;
            let same = previous.len() == turns.len()
                && previous.iter().zip(turns.iter()).all(
                    |((previous_summary, speaker, content), (turn_speaker, text))| {
                        previous_summary == summary && speaker == turn_speaker && content == text
                    },
                );
            if same {
                return Ok(());
            }
        }
        let round: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(round), 0) + 1 FROM supervisor_dialogue WHERE session_uuid = ?1",
                params![session],
                |row| row.get(0),
            )
            .map_err(|e| format!("failed to number supervisor archive round: {e}"))?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO supervisor_dialogue
                        (session_uuid, round, summary, turn_index, speaker, content, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .map_err(|e| format!("failed to prepare supervisor archive write: {e}"))?;
            for (index, (speaker, text)) in turns.iter().enumerate() {
                stmt.execute(params![
                    session,
                    round,
                    summary,
                    index as i64,
                    speaker,
                    text,
                    now
                ])
                .map_err(|e| format!("failed to write supervisor archive: {e}"))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("failed to commit supervisor archive write: {e}"))
    }
}

/// Open the session database for the archive.
///
/// The path rules are [`SessionStore`]'s: opening through it creates the
/// directory, applies the schema and tightens the file to owner-only, and
/// doing it first means the archive can never land in a different file from
/// the transcript (a database holding conversation text must stay private).
/// The store is then dropped and a direct connection kept, because the
/// archive writes from the panel's thread and `rusqlite::Connection` is
/// `Send` but not `Sync`.
fn open_connection(path: Option<&Path>) -> Option<rusqlite::Connection> {
    if let Err(error) = SessionStore::open(path) {
        tracing::warn!(%error, "supervisor archive cannot open the session database");
        return None;
    }
    let db_path = match path {
        Some(path) => path.to_path_buf(),
        None => dirs::data_local_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
            .join("aish")
            .join("sessions.db"),
    };
    match rusqlite::Connection::open(&db_path) {
        Ok(conn) => {
            if let Err(error) =
                conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")
            {
                tracing::warn!(%error, "supervisor archive could not configure its connection");
                return None;
            }
            Some(conn)
        }
        Err(error) => {
            tracing::warn!(%error, "supervisor archive cannot open its connection");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_archive(dir: &tempfile::TempDir) -> (Arc<SupervisorArchive>, TranscriptSessionHandle) {
        let path = dir.path().join("sessions.db");
        let handle = TranscriptSessionHandle::new("sess-1".to_string());
        let archive = SupervisorArchive::open(Some(path.as_path()), handle.clone()).expect("opens");
        (archive, handle)
    }

    fn turns(count: usize) -> Vec<(String, String)> {
        (0..count)
            .map(|n| ("you".to_string(), format!("request-{n}")))
            .collect()
    }

    #[test]
    fn archive_round_trips_the_folded_turns() {
        let dir = tempfile::tempdir().unwrap();
        let (archive, _session) = open_archive(&dir);
        archive.archive("first summary", &turns(3)).unwrap();
        archive
            .archive(
                "second summary",
                &[("sup".to_string(), "the reply".to_string())],
            )
            .unwrap();
        assert_eq!(archive.round_count().unwrap(), 2);
        let rounds = archive.rounds().unwrap();
        assert_eq!(rounds.len(), 2);
        assert_eq!(rounds[0].round, 1);
        assert_eq!(rounds[0].summary, "first summary");
        assert_eq!(rounds[0].turns.len(), 3);
        assert_eq!(rounds[0].turns[0].1, "request-0");
        assert_eq!(rounds[1].summary, "second summary");
        assert_eq!(
            rounds[1].turns,
            vec![("sup".to_string(), "the reply".to_string())]
        );
        let transcript = archive.transcript().unwrap();
        assert!(transcript.contains("## round 1"));
        assert!(transcript.contains("you: request-2"));
    }

    #[test]
    fn archive_follows_the_active_session() {
        let dir = tempfile::tempdir().unwrap();
        let (archive, session) = open_archive(&dir);
        archive.archive("first", &turns(1)).unwrap();
        session.set("sess-2".to_string());
        assert_eq!(archive.round_count().unwrap(), 0);
        archive.archive("second", &turns(2)).unwrap();
        assert_eq!(archive.rounds().unwrap()[0].round, 1);
        session.set("sess-1".to_string());
        let rounds = archive.rounds().unwrap();
        assert_eq!(rounds.len(), 1);
        assert_eq!(rounds[0].summary, "first");
    }

    #[test]
    fn empty_rounds_are_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let (archive, _session) = open_archive(&dir);
        archive.archive("summary", &[]).unwrap();
        assert_eq!(archive.round_count().unwrap(), 0);
    }

    #[test]
    fn archive_survives_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let handle = TranscriptSessionHandle::new("sess-1".to_string());
        {
            let archive = SupervisorArchive::open(Some(path.as_path()), handle.clone()).unwrap();
            archive.archive("kept", &turns(2)).unwrap();
        }
        let reopened = SupervisorArchive::open(Some(path.as_path()), handle).unwrap();
        assert_eq!(reopened.rounds().unwrap()[0].summary, "kept");
    }

    #[cfg(unix)]
    #[test]
    fn database_stays_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let _archive = SupervisorArchive::open(
            Some(path.as_path()),
            TranscriptSessionHandle::new("s".to_string()),
        )
        .unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "session database must stay private");
    }
}
