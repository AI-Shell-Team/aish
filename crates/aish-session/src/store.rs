use std::path::Path;

use chrono::Utc;
use rusqlite::params;
use tracing::debug;
use uuid::Uuid;

use aish_core::{AishError, AuditEvent, AuditEventType, AuditSink, MemoryType, Result};

use crate::models::{
    AuditEventRecord, AuditQuery, HistoryEntry, LiveSessionHint, SessionContextMessage,
    SessionRecord, SessionStateSnapshot,
};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    session_uuid         TEXT PRIMARY KEY,
    created_at           TEXT NOT NULL,
    model                TEXT NOT NULL,
    api_base             TEXT,
    run_user             TEXT,
    state                TEXT DEFAULT '{}',
    parent_session_uuid  TEXT,
    branch_point_message_id INTEGER
);

CREATE TABLE IF NOT EXISTS history (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    session_uuid  TEXT NOT NULL,
    command       TEXT NOT NULL,
    source        TEXT NOT NULL,
    returncode    INTEGER,
    stdout        TEXT,
    stderr        TEXT,
    created_at    TEXT NOT NULL,
    FOREIGN KEY (session_uuid) REFERENCES sessions(session_uuid)
);

CREATE INDEX IF NOT EXISTS idx_history_session ON history(session_uuid);

CREATE TABLE IF NOT EXISTS ai_messages (
    seq           INTEGER PRIMARY KEY AUTOINCREMENT,
    session_uuid  TEXT NOT NULL,
    role          TEXT NOT NULL,
    content       TEXT NOT NULL,
    memory_type   TEXT NOT NULL DEFAULT 'llm',
    extra         TEXT,
    created_at    TEXT NOT NULL
);
-- No FOREIGN KEY on session_uuid: the transcript is an append-only safety
-- net written by a separate SQLite connection before the session row may
-- exist; a rejected append would permanently lose that turn from /export.
-- Referential cleanup stays explicit in delete_session().

CREATE INDEX IF NOT EXISTS idx_ai_messages_session ON ai_messages(session_uuid, seq);
CREATE INDEX IF NOT EXISTS idx_history_created ON history(created_at);

CREATE TABLE IF NOT EXISTS audit_events (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    ts            TEXT NOT NULL,
    session_uuid  TEXT,
    user          TEXT,
    host          TEXT,
    event_type    TEXT NOT NULL,
    command       TEXT,
    source        TEXT,
    return_code   INTEGER,
    ai_tool       TEXT,
    ai_args       TEXT,
    ai_result     TEXT,
    decision      TEXT,
    user_choice   TEXT,
    matched_rule  TEXT,
    risk_level    TEXT,
    duration_ms   INTEGER,
    outcome       TEXT
);

CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit_events(ts);
CREATE INDEX IF NOT EXISTS idx_audit_user ON audit_events(user);
CREATE INDEX IF NOT EXISTS idx_audit_host ON audit_events(host);
CREATE INDEX IF NOT EXISTS idx_audit_event_type ON audit_events(event_type);
CREATE INDEX IF NOT EXISTS idx_audit_session_ts
    ON audit_events(session_uuid, ts DESC);
"#;

/// SQLite-backed store for sessions and command history.
pub struct SessionStore {
    conn: rusqlite::Connection,
}

impl SessionStore {
    /// Open (or create) the session database.
    ///
    /// When `path` is `None` the default location
    /// `~/.local/share/aish/sessions.db` is used.
    pub fn open(path: Option<&Path>) -> Result<Self> {
        let db_path = match path {
            Some(p) => p.to_path_buf(),
            None => {
                let base =
                    dirs::data_local_dir().unwrap_or_else(|| Path::new("/tmp").to_path_buf());
                base.join("aish").join("sessions.db")
            }
        };

        // Ensure parent directory exists.
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                AishError::Session(format!("failed to create session db directory: {e}"))
            })?;
        }

        let conn = rusqlite::Connection::open(&db_path).map_err(|e| {
            AishError::Session(format!("failed to open session db at {:?}: {e}", db_path))
        })?;

        // The database holds conversation snapshots (including tool outputs
        // and command arguments) and audit events; SQLite creates it with
        // the process umask (typically 0644). Tighten to owner-only, also
        // covering pre-existing files from older builds and the WAL/SHM
        // siblings SQLite creates at runtime.
        restrict_db_permissions(&db_path);

        // Enable WAL for better concurrent read performance.
        conn.execute_batch("PRAGMA journal_mode=WAL;")
            .map_err(|e| AishError::Session(format!("failed to enable WAL mode: {e}")))?;

        // Set busy timeout so concurrent writes from separate connections
        // (e.g. SessionStore + AuditStore on the same file) retry instead of
        // failing immediately with SQLITE_BUSY.
        conn.execute_batch("PRAGMA busy_timeout=5000;")
            .map_err(|e| AishError::Session(format!("failed to set busy_timeout: {e}")))?;

        // Create tables.
        conn.execute_batch(SCHEMA)
            .map_err(|e| AishError::Session(format!("failed to create schema: {e}")))?;
        // Apply additive migrations for databases created by older builds.
        migrate_schema(&conn)?;

        debug!(path = ?db_path, "opened session store");

        Ok(Self { conn })
    }

    /// Create a session with a caller-provided UUID (used by daemon-mode
    /// shells so the persisted row matches the PTY session id). If the UUID
    /// already exists (e.g. nested shells sharing an inherited id), a fresh
    /// random UUID is generated instead so transcript rows are not merged
    /// into a foreign session. Empty or whitespace-only ids (e.g. missing
    /// AISH_SESSION_ID in standalone mode) are rejected the same way so a
    /// blank session_uuid row is never persisted.
    pub fn create_session_with_uuid(
        &self,
        uuid: &str,
        model: &str,
        api_base: Option<&str>,
    ) -> Result<SessionRecord> {
        if uuid.trim().is_empty() || self.get_session(uuid)?.is_some() {
            return self.create_session(model, api_base);
        }

        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let state = serde_json::to_value(SessionStateSnapshot {
            updated_at: Some(now),
            ..SessionStateSnapshot::default()
        })?;
        let state_str = serde_json::to_string(&state)?;
        let user = std::env::var("USER").ok();

        self.conn
            .execute(
                "INSERT INTO sessions (session_uuid, created_at, model, api_base, run_user, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![uuid, now_str, model, api_base, user, state_str],
            )
            .map_err(|e| AishError::Session(format!("failed to insert session: {e}")))?;

        Ok(SessionRecord {
            session_uuid: uuid.to_string(),
            created_at: now,
            model: model.to_string(),
            api_base: api_base.map(|s| s.to_string()),
            run_user: user,
            state,
            parent_session_uuid: None,
            branch_point_message_id: None,
        })
    }

    /// Create a new session and persist it.
    pub fn create_session(&self, model: &str, api_base: Option<&str>) -> Result<SessionRecord> {
        let uuid = Uuid::new_v4().to_string();
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let state = serde_json::to_value(SessionStateSnapshot {
            updated_at: Some(now),
            ..SessionStateSnapshot::default()
        })?;
        let state_str = serde_json::to_string(&state)?;
        let user = std::env::var("USER").ok();

        self.conn
            .execute(
                "INSERT INTO sessions (session_uuid, created_at, model, api_base, run_user, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![uuid, now_str, model, api_base, user, state_str],
            )
            .map_err(|e| AishError::Session(format!("failed to insert session: {e}")))?;

        Ok(SessionRecord {
            session_uuid: uuid,
            created_at: now,
            model: model.to_string(),
            api_base: api_base.map(|s| s.to_string()),
            run_user: user,
            state,
            parent_session_uuid: None,
            branch_point_message_id: None,
        })
    }

    /// Update the persisted state snapshot for a session.
    pub fn update_session_state(&self, uuid: &str, snapshot: &SessionStateSnapshot) -> Result<()> {
        let state_str = serde_json::to_string(snapshot)?;
        let updated = self
            .conn
            .execute(
                "UPDATE sessions SET state = ?2 WHERE session_uuid = ?1",
                params![uuid, state_str],
            )
            .map_err(|e| AishError::Session(format!("failed to update session state: {e}")))?;

        if updated == 0 {
            return Err(AishError::Session(format!(
                "session not found for state update: {uuid}"
            )));
        }

        Ok(())
    }

    /// Delete a session and its command history.
    pub fn delete_session(&self, uuid: &str) -> Result<()> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| AishError::Session(format!("failed to start delete transaction: {e}")))?;

        tx.execute("DELETE FROM history WHERE session_uuid = ?1", params![uuid])
            .map_err(|e| AishError::Session(format!("failed to delete session history: {e}")))?;
        tx.execute(
            "DELETE FROM ai_messages WHERE session_uuid = ?1",
            params![uuid],
        )
        .map_err(|e| AishError::Session(format!("failed to delete session ai messages: {e}")))?;
        // Reparent any children so deleting a forked parent does not orphan
        // them out of session_roots()/list_children(); they resurface as roots.
        // Clear branch_point_message_id too — it references the parent's now-
        // deleted history, so a promoted root must not carry a dangling branch.
        tx.execute(
            "UPDATE sessions
                SET parent_session_uuid = NULL, branch_point_message_id = NULL
              WHERE parent_session_uuid = ?1",
            params![uuid],
        )
        .map_err(|e| AishError::Session(format!("failed to reparent child sessions: {e}")))?;
        tx.execute(
            "DELETE FROM sessions WHERE session_uuid = ?1",
            params![uuid],
        )
        .map_err(|e| AishError::Session(format!("failed to delete session: {e}")))?;
        tx.commit()
            .map_err(|e| AishError::Session(format!("failed to commit session delete: {e}")))?;
        Ok(())
    }

    /// Retrieve a session by its UUID.
    pub fn get_session(&self, uuid: &str) -> Result<Option<SessionRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_uuid, created_at, model, api_base, run_user, state,
                        parent_session_uuid, branch_point_message_id
             FROM sessions WHERE session_uuid = ?1",
            )
            .map_err(|e| AishError::Session(format!("failed to prepare get_session: {e}")))?;

        let result = stmt.query_row(params![uuid], row_to_session_record);

        match result {
            Ok(record) => Ok(Some(record)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(AishError::Session(format!("failed to query session: {e}"))),
        }
    }

    /// Best-effort display context for a live PTY session: the latest saved
    /// cwd and the last user input. Missing rows/history yield empty fields.
    pub fn live_session_hint(&self, session_uuid: &str) -> LiveSessionHint {
        let cwd = self
            .get_session(session_uuid)
            .ok()
            .flatten()
            .and_then(|record| record.state_snapshot().cwd)
            .filter(|cwd| !cwd.trim().is_empty());
        let last_input = self
            .get_history(session_uuid, 1)
            .ok()
            .and_then(|entries| entries.into_iter().next())
            .map(|entry| entry.command)
            .filter(|command| !command.trim().is_empty());
        LiveSessionHint { cwd, last_input }
    }

    /// List the most recent sessions, ordered by last state update descending.
    pub fn list_sessions(&self, limit: usize) -> Result<Vec<SessionRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_uuid, created_at, model, api_base, run_user, state,
                        parent_session_uuid, branch_point_message_id
             FROM sessions",
            )
            .map_err(|e| AishError::Session(format!("failed to prepare list_sessions: {e}")))?;

        let rows = stmt
            .query_map([], row_to_session_record)
            .map_err(|e| AishError::Session(format!("failed to query sessions: {e}")))?;

        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(
                row.map_err(|e| AishError::Session(format!("failed to read session row: {e}")))?,
            );
        }

        sessions.sort_by(|a, b| {
            let a_updated = a.state_snapshot().updated_at.unwrap_or(a.created_at);
            let b_updated = b.state_snapshot().updated_at.unwrap_or(b.created_at);
            b_updated.cmp(&a_updated)
        });
        sessions.truncate(limit);

        Ok(sessions)
    }
    /// Fork a new session from an existing one.
    ///
    /// The new session copies the parent's persisted `state` snapshot plus its
    /// `model`/`api_base`/`run_user` metadata, and records `parent_uuid` plus
    /// the optional `branch_point_message_id` (the history row at which the
    /// branch diverges). The fork's `created_at` is the current time.
    pub fn fork_session(
        &self,
        parent_uuid: &str,
        branch_point_message_id: Option<i64>,
        new_uuid: &str,
    ) -> Result<SessionRecord> {
        let parent = self.get_session(parent_uuid)?.ok_or_else(|| {
            AishError::Session(format!("parent session not found: {parent_uuid}"))
        })?;

        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let state_str = serde_json::to_string(&parent.state)?;

        // Insert the child and copy its transcript in one transaction: a
        // fork that silently lost its transcript would make `/export` fall
        // back to the compacted snapshot and drop earlier turns (issue #530).
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| AishError::Session(format!("failed to start fork transaction: {e}")))?;
        tx.execute(
            "INSERT INTO sessions
                (session_uuid, created_at, model, api_base, run_user, state,
                 parent_session_uuid, branch_point_message_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                new_uuid,
                now_str,
                parent.model,
                parent.api_base,
                parent.run_user,
                state_str,
                parent_uuid,
                branch_point_message_id,
            ],
        )
        .map_err(|e| AishError::Session(format!("failed to fork session: {e}")))?;
        // The fork must export the conversation up to its branch point, so
        // copy the parent's append-only AI transcript too.
        self.copy_ai_messages_tx(&tx, parent_uuid, new_uuid)
            .map_err(|e| AishError::Session(format!("failed to copy fork transcript: {e}")))?;
        tx.commit()
            .map_err(|e| AishError::Session(format!("failed to commit fork: {e}")))?;
        Ok(SessionRecord {
            session_uuid: new_uuid.to_string(),
            created_at: now,
            model: parent.model,
            api_base: parent.api_base,
            run_user: parent.run_user,
            state: parent.state,
            parent_session_uuid: Some(parent_uuid.to_string()),
            branch_point_message_id,
        })
    }

    /// List the direct child sessions forked from `parent_uuid`, oldest first.
    pub fn list_children(&self, parent_uuid: &str) -> Result<Vec<SessionRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_uuid, created_at, model, api_base, run_user, state,
                        parent_session_uuid, branch_point_message_id
                 FROM sessions WHERE parent_session_uuid = ?1
                 ORDER BY created_at ASC",
            )
            .map_err(|e| AishError::Session(format!("failed to prepare list_children: {e}")))?;

        let rows = stmt
            .query_map(params![parent_uuid], row_to_session_record)
            .map_err(|e| AishError::Session(format!("failed to query children: {e}")))?;

        let mut children = Vec::new();
        for row in rows {
            children.push(
                row.map_err(|e| AishError::Session(format!("failed to read child row: {e}")))?,
            );
        }
        Ok(children)
    }

    /// List all root sessions (those without a parent), newest first.
    pub fn session_roots(&self) -> Result<Vec<SessionRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_uuid, created_at, model, api_base, run_user, state,
                        parent_session_uuid, branch_point_message_id
                 FROM sessions WHERE parent_session_uuid IS NULL
                 ORDER BY created_at DESC",
            )
            .map_err(|e| AishError::Session(format!("failed to prepare session_roots: {e}")))?;

        let rows = stmt
            .query_map([], row_to_session_record)
            .map_err(|e| AishError::Session(format!("failed to query session roots: {e}")))?;

        let mut roots = Vec::new();
        for row in rows {
            roots.push(
                row.map_err(|e| AishError::Session(format!("failed to read root row: {e}")))?,
            );
        }
        Ok(roots)
    }

    /// Add a command history entry and return its row id.
    pub fn add_history_entry(&self, entry: &HistoryEntry) -> Result<i64> {
        let now_str = entry.created_at.to_rfc3339();

        self.conn.execute(
            "INSERT INTO history (session_uuid, command, source, returncode, stdout, stderr, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                entry.session_uuid,
                entry.command,
                entry.source,
                entry.returncode,
                entry.stdout,
                entry.stderr,
                now_str,
            ],
        ).map_err(|e| AishError::Session(
            format!("failed to insert history entry: {e}")
        ))?;

        if let Err(error) = self.touch_session(&entry.session_uuid, entry.created_at) {
            tracing::warn!(
                session_uuid = %entry.session_uuid,
                %error,
                "history row inserted but failed to update session timestamp"
            );
        }

        Ok(self.conn.last_insert_rowid())
    }

    fn touch_session(&self, uuid: &str, updated_at: chrono::DateTime<chrono::Utc>) -> Result<()> {
        if let Some(record) = self.get_session(uuid)? {
            let mut snapshot = record.state_snapshot();
            snapshot.updated_at = Some(updated_at);
            self.update_session_state(uuid, &snapshot)?;
        }
        Ok(())
    }

    /// Retrieve command history for a session, newest first.
    pub fn get_history(&self, session_uuid: &str, limit: usize) -> Result<Vec<HistoryEntry>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, session_uuid, command, source, returncode, stdout, stderr, created_at
             FROM history WHERE session_uuid = ?1
             ORDER BY created_at DESC LIMIT ?2",
            )
            .map_err(|e| AishError::Session(format!("failed to prepare get_history: {e}")))?;

        let rows = stmt
            .query_map(params![session_uuid, limit], |row| {
                Ok(HistoryEntry {
                    id: row.get(0)?,
                    session_uuid: row.get(1)?,
                    command: row.get(2)?,
                    source: row.get(3)?,
                    returncode: row.get(4)?,
                    stdout: row.get(5)?,
                    stderr: row.get(6)?,
                    created_at: parse_datetime(&row.get::<_, String>(7)?),
                })
            })
            .map_err(|e| AishError::Session(format!("failed to query history: {e}")))?;

        let mut entries = Vec::new();
        for row in rows {
            entries.push(
                row.map_err(|e| AishError::Session(format!("failed to read history row: {e}")))?,
            );
        }

        Ok(entries)
    }

    // -----------------------------------------------------------------
    // Append-only AI transcript (issue #530)
    // -----------------------------------------------------------------

    /// Append one message to a session's append-only AI transcript.
    ///
    /// Unlike `update_session_state`, which overwrites the compacted
    /// context snapshot, rows here are never rewritten — compaction and
    /// context trimming must not affect this log, so `/export` can always
    /// recover the full conversation.
    ///
    /// `extra` carries the optional round-trip fields (`name`,
    /// `tool_call_id`, `tool_calls`, `reasoning_content`) as a JSON object;
    /// pass `None` for plain user/assistant turns.
    pub fn append_ai_message(
        &self,
        session_uuid: &str,
        message: &SessionContextMessage,
    ) -> Result<i64> {
        append_ai_message_on(&self.conn, session_uuid, message, &Utc::now().to_rfc3339())
    }

    /// Atomically append completed tool-round messages to the AI transcript
    /// and persist the updated context snapshot (issue #748).
    ///
    /// The foreground process can be terminated by SIGHUP/SIGKILL while it
    /// waits for the next model reply. Completed tool evidence must therefore
    /// be durable before that await: both `ai_messages` and
    /// `sessions.state.context_messages_snapshot` are updated in one
    /// transaction so a crash can never recover only half of the evidence.
    /// Existing state fields (`cwd`, `summary_preview`, etc.) are preserved.
    pub fn record_turn_checkpoint(
        &self,
        session_uuid: &str,
        new_messages: &[SessionContextMessage],
        context_messages: &[SessionContextMessage],
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.unchecked_transaction().map_err(|e| {
            AishError::Session(format!("failed to start turn checkpoint transaction: {e}"))
        })?;

        for message in new_messages {
            append_ai_message_on(&tx, session_uuid, message, &now)?;
        }

        let state_json: Option<String> = match tx.query_row(
            "SELECT state FROM sessions WHERE session_uuid = ?1",
            params![session_uuid],
            |row| row.get(0),
        ) {
            Ok(state) => state,
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => {
                return Err(AishError::Session(format!(
                    "failed to read session state for checkpoint: {e}"
                )))
            }
        };
        let Some(state_json) = state_json else {
            return Err(AishError::Session(format!(
                "session not found for turn checkpoint: {session_uuid}"
            )));
        };
        let mut state: serde_json::Value =
            serde_json::from_str(&state_json).unwrap_or_else(|_| serde_json::json!({}));
        if !state.is_object() {
            state = serde_json::json!({});
        }
        state["context_messages_snapshot"] = serde_json::to_value(context_messages)?;
        state["updated_at"] = serde_json::Value::String(now);
        tx.execute(
            "UPDATE sessions SET state = ?2 WHERE session_uuid = ?1",
            params![session_uuid, serde_json::to_string(&state)?],
        )
        .map_err(|e| AishError::Session(format!("failed to update turn checkpoint state: {e}")))?;
        tx.commit().map_err(|e| {
            AishError::Session(format!("failed to commit turn checkpoint transaction: {e}"))
        })?;
        Ok(())
    }

    /// Read a session's full AI transcript in append order (oldest first).
    pub fn get_ai_messages(&self, session_uuid: &str) -> Result<Vec<SessionContextMessage>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT role, content, memory_type, extra
                 FROM ai_messages WHERE session_uuid = ?1 ORDER BY seq ASC",
            )
            .map_err(|e| AishError::Session(format!("failed to prepare get_ai_messages: {e}")))?;

        let rows = stmt
            .query_map(params![session_uuid], |row| {
                let extra_json: Option<String> = row.get(3)?;
                let extra: serde_json::Value = extra_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or(serde_json::Value::Null);
                Ok(SessionContextMessage {
                    role: row.get(0)?,
                    content: row.get(1)?,
                    memory_type: parse_memory_type(&row.get::<_, String>(2)?),
                    name: extra
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .map(String::from),
                    tool_call_id: extra
                        .get("tool_call_id")
                        .and_then(serde_json::Value::as_str)
                        .map(String::from),
                    tool_calls: extra
                        .get("tool_calls")
                        .cloned()
                        .and_then(|v| serde_json::from_value(v).ok()),
                    reasoning_content: extra
                        .get("reasoning_content")
                        .and_then(serde_json::Value::as_str)
                        .map(String::from),
                })
            })
            .map_err(|e| AishError::Session(format!("failed to query ai messages: {e}")))?;

        let mut messages = Vec::new();
        for row in rows {
            messages.push(
                row.map_err(|e| AishError::Session(format!("failed to read ai message row: {e}")))?,
            );
        }
        Ok(messages)
    }

    /// Copy the parent's AI transcript into a forked session (issue #530:
    /// a fork must export the conversation up to its branch point).
    pub fn copy_ai_messages(&self, from_session: &str, to_session: &str) -> Result<usize> {
        self.copy_ai_messages_tx(&self.conn, from_session, to_session)
    }

    /// Transaction-aware core of [`Self::copy_ai_messages`]; `&Connection`
    /// derefs from both the raw connection and an in-progress transaction,
    /// so fork can run the copy in the same transaction as the child insert.
    fn copy_ai_messages_tx<T: rusqlite::types::ToSql>(
        &self,
        conn: &rusqlite::Connection,
        from_session: T,
        to_session: T,
    ) -> Result<usize> {
        let updated = conn
            .execute(
                "INSERT INTO ai_messages
                    (session_uuid, role, content, memory_type, extra, created_at)
                 SELECT ?2, role, content, memory_type, extra, created_at
                   FROM ai_messages WHERE session_uuid = ?1",
                rusqlite::params![from_session, to_session],
            )
            .map_err(|e| AishError::Session(format!("failed to copy ai messages: {e}")))?;
        Ok(updated)
    }

    /// Close the database connection gracefully.
    pub fn close(self) -> Result<()> {
        self.conn
            .close()
            .map_err(|(_, e)| AishError::Session(format!("failed to close session db: {e}")))
    }

    // -----------------------------------------------------------------
    // Audit events
    // -----------------------------------------------------------------

    /// Persist a single audit event and return its row id.
    pub fn add_audit_event(&self, event: &AuditEvent) -> Result<i64> {
        let ts_str = event.timestamp.to_rfc3339();
        self.conn
            .execute(
                "INSERT INTO audit_events
                 (ts, session_uuid, user, host, event_type,
                  command, source, return_code,
                  ai_tool, ai_args, ai_result,
                  decision, user_choice, matched_rule, risk_level,
                  duration_ms, outcome)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![
                    ts_str,
                    event.session_uuid,
                    event.user,
                    event.host,
                    event.event_type.to_string(),
                    event.command,
                    event.source,
                    event.return_code,
                    event.ai_tool,
                    event.ai_args,
                    event.ai_result,
                    event.decision,
                    event.user_choice,
                    event.matched_rule,
                    event.risk_level,
                    event.duration_ms,
                    event.outcome,
                ],
            )
            .map_err(|e| AishError::Session(format!("failed to insert audit event: {e}")))?;

        Ok(self.conn.last_insert_rowid())
    }

    /// Query audit events with optional filters, newest first.
    pub fn query_audit_events(&self, query: &AuditQuery) -> Result<Vec<AuditEventRecord>> {
        let mut sql = String::from(
            "SELECT id, ts, session_uuid, user, host, event_type,
                    command, source, return_code,
                    ai_tool, ai_args, ai_result,
                    decision, user_choice, matched_rule, risk_level,
                    duration_ms, outcome
             FROM audit_events WHERE 1=1",
        );
        let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

        if let Some(ref user) = query.user {
            sql.push_str(" AND user = ?");
            params_vec.push(Box::new(user.clone()));
        }
        if let Some(ref host) = query.host {
            sql.push_str(" AND host = ?");
            params_vec.push(Box::new(host.clone()));
        }
        if let Some(ref event_type) = query.event_type {
            sql.push_str(" AND event_type = ?");
            params_vec.push(Box::new(event_type.to_string()));
        }
        if let Some(since) = query.since {
            sql.push_str(" AND ts >= ?");
            params_vec.push(Box::new(since.to_rfc3339()));
        }
        if let Some(until) = query.until {
            sql.push_str(" AND ts <= ?");
            params_vec.push(Box::new(until.to_rfc3339()));
        }
        if let Some(ref session_uuid) = query.session_uuid {
            sql.push_str(" AND session_uuid = ?");
            params_vec.push(Box::new(session_uuid.clone()));
        }

        sql.push_str(" ORDER BY ts DESC LIMIT ?");
        params_vec.push(Box::new(query.limit as i64));

        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| AishError::Session(format!("failed to prepare audit query: {e}")))?;

        let param_refs: Vec<&dyn rusqlite::ToSql> = params_vec.iter().map(|p| p.as_ref()).collect();

        let rows = stmt
            .query_map(param_refs.as_slice(), |row| {
                Ok(AuditEventRecord {
                    id: row.get(0)?,
                    ts: parse_datetime(&row.get::<_, String>(1)?),
                    session_uuid: row.get(2)?,
                    user: row.get(3)?,
                    host: row.get(4)?,
                    event_type: {
                        let raw = row.get::<_, String>(5)?;
                        raw.parse().unwrap_or_else(|_| {
                            tracing::warn!(raw = %raw, "unknown audit event_type in db, falling back to Command");
                            AuditEventType::Command
                        })
                    },
                    command: row.get(6)?,
                    source: row.get(7)?,
                    return_code: row.get(8)?,
                    ai_tool: row.get(9)?,
                    ai_args: row.get(10)?,
                    ai_result: row.get(11)?,
                    decision: row.get(12)?,
                    user_choice: row.get(13)?,
                    matched_rule: row.get(14)?,
                    risk_level: row.get(15)?,
                    duration_ms: row.get(16)?,
                    outcome: row.get(17)?,
                })
            })
            .map_err(|e| AishError::Session(format!("failed to query audit events: {e}")))?;

        let mut events = Vec::new();
        for row in rows {
            events.push(
                row.map_err(|e| AishError::Session(format!("failed to read audit row: {e}")))?,
            );
        }
        Ok(events)
    }
}

/// Thin wrapper that makes [`SessionStore`] usable as a thread-safe
/// [`AuditSink`].  Opens a **separate** SQLite connection to the same
/// database file — WAL mode allows multiple connections safely.
pub struct AuditStore(std::sync::Mutex<SessionStore>);

impl AuditStore {
    /// Open a dedicated connection for audit writes.
    pub fn open(path: Option<&Path>) -> Result<Self> {
        let store = SessionStore::open(path)?;
        Ok(Self(std::sync::Mutex::new(store)))
    }

    /// Query audit events (delegates to the inner [`SessionStore`]).
    pub fn query(&self, q: &AuditQuery) -> Result<Vec<AuditEventRecord>> {
        let guard = self
            .0
            .lock()
            .map_err(|e| AishError::Session(format!("audit store lock poisoned: {e}")))?;
        guard.query_audit_events(q)
    }
}

impl AuditSink for AuditStore {
    fn record(&self, event: AuditEvent) {
        let store = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = store.add_audit_event(&event) {
            tracing::warn!(%e, "failed to write audit event");
        }
    }
}
/// Serialize a `MemoryType` to the stable lowercase tag stored in the
/// `ai_messages.memory_type` column.
fn memory_type_str(memory_type: &MemoryType) -> &'static str {
    match memory_type {
        MemoryType::Llm => "llm",
        MemoryType::Shell => "shell",
        MemoryType::Knowledge => "knowledge",
    }
}

/// Parse the lowercase tag stored in the `ai_messages.memory_type` column,
/// defaulting to `llm` for rows written by older builds.
fn parse_memory_type(tag: &str) -> MemoryType {
    match tag {
        "shell" => MemoryType::Shell,
        "knowledge" => MemoryType::Knowledge,
        _ => MemoryType::Llm,
    }
}

/// Serialize the optional round-trip fields of an AI transcript message
/// (`name`, `tool_call_id`, `tool_calls`, `reasoning_content`) into the
/// `extra` JSON column. Returns `None` when the message carries none.
fn serialize_ai_extra(message: &SessionContextMessage) -> Result<Option<String>> {
    let has_any = message.name.is_some()
        || message.tool_call_id.is_some()
        || message.tool_calls.is_some()
        || message.reasoning_content.is_some();
    if !has_any {
        return Ok(None);
    }
    let value = serde_json::json!({
        "name": message.name,
        "tool_call_id": message.tool_call_id,
        "tool_calls": message.tool_calls,
        "reasoning_content": message.reasoning_content,
    });
    serde_json::to_string(&value)
        .map(Some)
        .map_err(|e| AishError::Session(format!("failed to serialize ai message extra: {e}")))
}

fn append_ai_message_on(
    conn: &rusqlite::Connection,
    session_uuid: &str,
    message: &SessionContextMessage,
    created_at: &str,
) -> Result<i64> {
    let extra = serialize_ai_extra(message)?;
    conn.execute(
        "INSERT INTO ai_messages
            (session_uuid, role, content, memory_type, extra, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            session_uuid,
            message.role,
            message.content,
            memory_type_str(&message.memory_type),
            extra,
            created_at,
        ],
    )
    .map_err(|e| AishError::Session(format!("failed to append AI transcript message: {e}")))?;
    Ok(conn.last_insert_rowid())
}

/// Build a [`SessionRecord`] from a query row in the canonical column order:
/// `session_uuid, created_at, model, api_base, run_user, state,
/// parent_session_uuid, branch_point_message_id`.
fn row_to_session_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    Ok(SessionRecord {
        session_uuid: row.get(0)?,
        created_at: parse_datetime(&row.get::<_, String>(1)?),
        model: row.get(2)?,
        api_base: row.get(3)?,
        run_user: row.get(4)?,
        state: serde_json::from_str(&row.get::<_, String>(5)?)
            .unwrap_or(serde_json::Value::Object(Default::default())),
        parent_session_uuid: row.get(6)?,
        branch_point_message_id: row.get(7)?,
    })
}

/// Restrict the session database (and its WAL/SHM siblings) to owner-only
/// permissions on Unix. Best-effort: failures are logged, not fatal — the
/// store still works if the filesystem rejects chmod.
#[cfg(unix)]
fn restrict_db_permissions(db_path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let mut candidates = vec![db_path.to_path_buf()];
    if let Some(stem) = db_path.file_name().and_then(|n| n.to_str()) {
        let parent = db_path.parent().unwrap_or_else(|| Path::new("."));
        candidates.push(parent.join(format!("{stem}-wal")));
        candidates.push(parent.join(format!("{stem}-shm")));
    }
    for path in candidates {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            let mut perms = meta.permissions();
            perms.set_mode(mode & 0o600);
            if let Err(e) = std::fs::set_permissions(&path, perms) {
                tracing::warn!(path = ?path, error = %e, "failed to restrict session db permissions");
            }
        }
    }
}

#[cfg(not(unix))]
fn restrict_db_permissions(_db_path: &Path) {}

/// Add columns introduced after the initial schema (`parent_session_uuid`,
/// `branch_point_message_id` on `sessions`; `duration_ms`, `outcome` on
/// `audit_events`) to databases created by older builds. Idempotent: each
/// column is added only when missing, detected via `PRAGMA table_info`.
fn migrate_schema(conn: &rusqlite::Connection) -> Result<()> {
    add_column_if_missing(
        conn,
        "sessions",
        "parent_session_uuid",
        "ALTER TABLE sessions ADD COLUMN parent_session_uuid TEXT DEFAULT NULL;",
    )?;
    add_column_if_missing(
        conn,
        "sessions",
        "branch_point_message_id",
        "ALTER TABLE sessions ADD COLUMN branch_point_message_id INTEGER DEFAULT NULL;",
    )?;
    add_column_if_missing(
        conn,
        "audit_events",
        "duration_ms",
        "ALTER TABLE audit_events ADD COLUMN duration_ms INTEGER DEFAULT NULL;",
    )?;
    add_column_if_missing(
        conn,
        "audit_events",
        "outcome",
        "ALTER TABLE audit_events ADD COLUMN outcome TEXT DEFAULT NULL;",
    )?;
    Ok(())
}

/// Apply an `ALTER TABLE ... ADD COLUMN` idempotently. The column's presence is
/// probed via `PRAGMA table_info` before the alter runs; a `duplicate column
/// name` error is still treated as success so a concurrent `SessionStore::open`
/// that won the race between probe and alter cannot break startup. Any other
/// error propagates unchanged.
fn add_column_if_missing(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
    sql: &str,
) -> Result<()> {
    if column_exists(conn, table, column)? {
        return Ok(());
    }
    match conn.execute_batch(sql) {
        Ok(()) => Ok(()),
        Err(e) if e.to_string().contains("duplicate column") => Ok(()),
        Err(e) => Err(AishError::Session(format!(
            "failed to apply session schema migration: {e}"
        ))),
    }
}

/// Whether `table` has a column named `column`, via `PRAGMA table_info`.
fn column_exists(conn: &rusqlite::Connection, table: &str, column: &str) -> Result<bool> {
    // `PRAGMA table_info(...)` does not accept bound parameters, so the table
    // name is embedded; callers pass only internal constants.
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| AishError::Session(format!("failed to probe session columns: {e}")))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| AishError::Session(format!("failed to probe session columns: {e}")))?;
    for name in names {
        if name.map_err(|e| AishError::Session(format!("failed to read column row: {e}")))?
            == column
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Parse an RFC 3339 datetime string, falling back to UTC now on failure.
fn parse_datetime(s: &str) -> chrono::DateTime<chrono::Utc> {
    let normalized = if let Some(prefix) = s.strip_suffix('Z') {
        format!("{}+00:00", prefix.replace('T', " "))
    } else if s.contains('T') {
        s.replace('T', " ")
    } else if s.contains('+') || s.rfind('-').is_some_and(|idx| idx > 10) {
        s.to_string()
    } else {
        format!("{s}+00:00")
    };

    chrono::DateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S%.f%:z")
        .unwrap_or_else(|_| chrono::Utc::now().fixed_offset())
        .with_timezone(&chrono::Utc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{SessionContextMessage, SessionStateSnapshot};
    use aish_core::MemoryType;
    use chrono::{Datelike, Timelike};

    #[test]
    fn update_session_state_round_trips_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("sessions.db");
        let store = SessionStore::open(Some(&db_path)).unwrap();
        let record = store
            .create_session("test-model", Some("http://localhost"))
            .unwrap();
        let snapshot = SessionStateSnapshot {
            cwd: Some("/tmp".to_string()),
            summary_preview: Some("summary".to_string()),
            context_messages_snapshot: vec![SessionContextMessage {
                role: "user".to_string(),
                content: "hello".to_string(),
                memory_type: MemoryType::Llm,
                name: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            }],
            updated_at: Some(Utc::now()),
        };

        store
            .update_session_state(&record.session_uuid, &snapshot)
            .unwrap();

        let loaded = store.get_session(&record.session_uuid).unwrap().unwrap();
        let loaded_snapshot = loaded.state_snapshot();
        assert_eq!(loaded_snapshot.cwd.as_deref(), Some("/tmp"));
        assert_eq!(loaded_snapshot.summary_preview.as_deref(), Some("summary"));
        assert_eq!(loaded_snapshot.context_messages_snapshot.len(), 1);
    }

    /// A manual `/compact` persists a context whose leading messages contain
    /// the `<conversation-summary>` block plus the retained recent tail; the
    /// stored snapshot must round-trip both so `/resume` rebuilds the
    /// compacted context exactly.
    #[test]
    fn compacted_context_snapshot_round_trips_summary_and_tail() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("sessions.db");
        let store = SessionStore::open(Some(&db_path)).unwrap();
        let record = store
            .create_session("test-model", Some("http://localhost"))
            .unwrap();

        let summary_msg = SessionContextMessage {
            role: "system".to_string(),
            content: "<conversation-summary source=\"model_auto_compact\">\nRollback: systemctl revert nginx\n</conversation-summary>".to_string(),
            memory_type: MemoryType::Knowledge,
            name: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        };
        let tail_user = SessionContextMessage {
            role: "user".to_string(),
            content: "recent follow-up question".to_string(),
            memory_type: MemoryType::Llm,
            name: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        };
        let snapshot = SessionStateSnapshot {
            cwd: Some("/srv".to_string()),
            summary_preview: Some("Rollback: systemctl revert nginx".to_string()),
            context_messages_snapshot: vec![summary_msg, tail_user],
            updated_at: Some(Utc::now()),
        };
        store
            .update_session_state(&record.session_uuid, &snapshot)
            .unwrap();

        let loaded = store.get_session(&record.session_uuid).unwrap().unwrap();
        let loaded_snapshot = loaded.state_snapshot();
        assert_eq!(loaded_snapshot.context_messages_snapshot.len(), 2);
        assert!(
            loaded_snapshot.context_messages_snapshot[0]
                .content
                .starts_with("<conversation-summary"),
            "summary block must survive persistence"
        );
        assert_eq!(
            loaded_snapshot.context_messages_snapshot[1].content,
            "recent follow-up question"
        );
        assert_eq!(
            loaded_snapshot.summary_preview.as_deref(),
            Some("Rollback: systemctl revert nginx")
        );
    }

    #[test]
    fn list_sessions_orders_by_snapshot_update_time() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("sessions.db");
        let store = SessionStore::open(Some(&db_path)).unwrap();
        let older = store.create_session("older", None).unwrap();
        let newer = store.create_session("newer", None).unwrap();

        store
            .update_session_state(
                &older.session_uuid,
                &SessionStateSnapshot {
                    updated_at: Some(Utc::now() + chrono::Duration::seconds(60)),
                    ..SessionStateSnapshot::default()
                },
            )
            .unwrap();

        let sessions = store.list_sessions(2).unwrap();
        assert_eq!(sessions[0].session_uuid, older.session_uuid);
        assert_eq!(sessions[1].session_uuid, newer.session_uuid);
    }

    #[test]
    fn parse_datetime_supports_legacy_sqlite_format() {
        let parsed = parse_datetime("2026-05-18 09:55:56.246970");

        assert_eq!(parsed.year(), 2026);
        assert_eq!(parsed.month(), 5);
        assert_eq!(parsed.day(), 18);
        assert_eq!(parsed.hour(), 9);
        assert_eq!(parsed.minute(), 55);
        assert_eq!(parsed.second(), 56);
        assert_eq!(parsed.timestamp_subsec_micros(), 246970);
    }

    #[test]
    fn audit_store_writes_and_queries_events() {
        use aish_core::{AuditEvent, AuditEventType, AuditSink};

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("audit.db");
        let audit = AuditStore::open(Some(&db_path)).unwrap();

        let now = Utc::now();
        audit.record(AuditEvent::command(
            now,
            Some("sess-1".into()),
            Some("root".into()),
            Some("prod-host".into()),
            "ls -la".into(),
            "user".into(),
            0,
        ));
        audit.record(AuditEvent::ai_tool(
            now,
            Some("sess-1".into()),
            Some("root".into()),
            Some("prod-host".into()),
            "bash".into(),
            r#"{"command":"rm -rf /tmp/x"}"#.into(),
            "done".into(),
        ));
        audit.record(AuditEvent::security_decision(
            now,
            Some("sess-1".into()),
            Some("root".into()),
            Some("prod-host".into()),
            Some("rm -rf /tmp".into()),
            "confirm".into(),
            Some("yes".into()),
            Some("H-001".into()),
            Some("HIGH".into()),
        ));

        let all = audit
            .query(&AuditQuery {
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all.len(), 3);

        let commands = audit
            .query(&AuditQuery {
                event_type: Some(AuditEventType::Command),
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].command.as_deref(), Some("ls -la"));
        assert_eq!(commands[0].source.as_deref(), Some("user"));

        let user_filtered = audit
            .query(&AuditQuery {
                user: Some("root".into()),
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(user_filtered.len(), 3);

        let other_user = audit
            .query(&AuditQuery {
                user: Some("nobody".into()),
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        assert!(other_user.is_empty());
    }

    #[test]
    fn audit_query_until_and_session_filters() {
        use aish_core::{AuditEvent, AuditSink};

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("audit.db");
        let audit = AuditStore::open(Some(&db_path)).unwrap();

        let t0 = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t1 = chrono::DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t2 = chrono::DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        // Two sessions, events at three timestamps.
        audit.record(AuditEvent::command(
            t0,
            Some("sess-a".into()),
            Some("root".into()),
            Some("h".into()),
            "ls".into(),
            "user".into(),
            0,
        ));
        audit.record(AuditEvent::command(
            t1,
            Some("sess-b".into()),
            Some("root".into()),
            Some("h".into()),
            "pwd".into(),
            "user".into(),
            0,
        ));
        audit.record(AuditEvent::command(
            t2,
            Some("sess-a".into()),
            Some("root".into()),
            Some("h".into()),
            "whoami".into(),
            "user".into(),
            0,
        ));

        // --until filter: only t0 and t1 (inclusive)
        let until_t1 = audit
            .query(&AuditQuery {
                until: Some(t1),
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(until_t1.len(), 2);
        assert!(until_t1.iter().all(|e| e.ts <= t1));

        // --session filter: only sess-a events
        let sess_a = audit
            .query(&AuditQuery {
                session_uuid: Some("sess-a".into()),
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(sess_a.len(), 2);
        assert!(sess_a
            .iter()
            .all(|e| e.session_uuid.as_deref() == Some("sess-a")));

        // --since + --until combined: only t1
        let window = audit
            .query(&AuditQuery {
                since: Some(t1),
                until: Some(t1),
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(window.len(), 1);
        assert_eq!(window[0].command.as_deref(), Some("pwd"));
    }

    #[test]
    fn audit_event_duration_and_outcome_round_trip() {
        use aish_core::{AuditEvent, AuditEventType, AuditSink};

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("audit.db");
        let audit = AuditStore::open(Some(&db_path)).unwrap();

        let now = Utc::now();
        audit.record(
            AuditEvent::ai_tool(
                now,
                Some("sess-1".into()),
                Some("root".into()),
                Some("h".into()),
                "bash".into(),
                r#"{"command":"false"}"#.into(),
                "exit status 1".into(),
            )
            .with_duration_ms(4321)
            .with_outcome("exit_nonzero"),
        );
        // An event without the new metadata stores NULL and reads back None.
        audit.record(AuditEvent::command(
            now,
            Some("sess-1".into()),
            Some("root".into()),
            Some("h".into()),
            "true".into(),
            "user".into(),
            0,
        ));

        let all = audit
            .query(&AuditQuery {
                event_type: Some(AuditEventType::AiTool),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].duration_ms, Some(4321));
        assert_eq!(all[0].outcome.as_deref(), Some("exit_nonzero"));

        let commands = audit
            .query(&AuditQuery {
                event_type: Some(AuditEventType::Command),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(commands.len(), 1);
        assert!(commands[0].duration_ms.is_none());
        assert!(commands[0].outcome.is_none());
    }

    #[test]
    fn migrate_schema_adds_audit_columns_to_legacy_db() {
        // A database whose `audit_events` table predates the duration_ms and
        // outcome columns; re-opening must add them transparently.
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("legacy-audit.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE audit_events (
                    id            INTEGER PRIMARY KEY AUTOINCREMENT,
                    ts            TEXT NOT NULL,
                    session_uuid  TEXT,
                    user          TEXT,
                    host          TEXT,
                    event_type    TEXT NOT NULL,
                    command       TEXT,
                    source        TEXT,
                    return_code   INTEGER,
                    ai_tool       TEXT,
                    ai_args       TEXT,
                    ai_result     TEXT,
                    decision      TEXT,
                    user_choice   TEXT,
                    matched_rule  TEXT,
                    risk_level    TEXT
                );
                INSERT INTO audit_events
                    (ts, session_uuid, user, host, event_type, command,
                     source, return_code)
                VALUES ('2026-01-01T00:00:00+00:00', 'legacy-sess', 'root',
                        'legacy-host', 'command', 'echo hi', 'user', 0);",
            )
            .unwrap();
        }

        let store = SessionStore::open(Some(&db_path)).unwrap();

        // The legacy row is readable and the new columns default to NULL.
        let legacy = store
            .query_audit_events(&AuditQuery {
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].command.as_deref(), Some("echo hi"));
        assert!(legacy[0].duration_ms.is_none());
        assert!(legacy[0].outcome.is_none());

        // New events carrying the metadata persist into the migrated table.
        let id = store
            .add_audit_event(
                &aish_core::AuditEvent::ai_tool(
                    Utc::now(),
                    Some("legacy-sess".into()),
                    Some("root".into()),
                    Some("legacy-host".into()),
                    "bash".into(),
                    "{}".into(),
                    "done".into(),
                )
                .with_duration_ms(77)
                .with_outcome("ok"),
            )
            .unwrap();
        assert!(id > 1);

        let rows = store
            .query_audit_events(&AuditQuery {
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 2);
        let migrated = rows
            .iter()
            .find(|r| r.duration_ms == Some(77))
            .expect("migrated event present");
        assert_eq!(migrated.outcome.as_deref(), Some("ok"));
    }

    fn temp_store() -> (tempfile::TempDir, SessionStore) {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("sessions.db");
        let store = SessionStore::open(Some(&db_path)).unwrap();
        (temp, store)
    }

    fn ai_msg(role: &str, content: &str) -> SessionContextMessage {
        SessionContextMessage {
            role: role.to_string(),
            content: content.to_string(),
            memory_type: MemoryType::Llm,
            name: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        }
    }

    #[test]
    fn ai_messages_round_trip_with_extra_fields() {
        let (_temp, store) = temp_store();
        let session = store.create_session("m", None).unwrap();
        let uuid = &session.session_uuid;

        store
            .append_ai_message(uuid, &ai_msg("user", "记住暗号 APPLE-001"))
            .unwrap();
        let mut assistant = ai_msg("assistant", "");
        assistant.tool_calls = Some(vec![aish_core::ContextToolCall {
            id: "call-1".to_string(),
            name: "memory_store".to_string(),
            arguments: "{}".to_string(),
            provider_metadata: None,
        }]);
        store.append_ai_message(uuid, &assistant).unwrap();
        let mut tool = ai_msg("tool", "<stdout>ok</stdout>");
        tool.tool_call_id = Some("call-1".to_string());
        tool.reasoning_content = Some("chain of thought".to_string());
        store.append_ai_message(uuid, &tool).unwrap();

        let messages = store.get_ai_messages(uuid).unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].content, "记住暗号 APPLE-001");
        assert_eq!(messages[1].tool_calls.as_ref().unwrap()[0].id, "call-1");
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(
            messages[2].reasoning_content.as_deref(),
            Some("chain of thought")
        );
        assert!(messages[0].tool_calls.is_none());
        assert!(messages[0].reasoning_content.is_none());
    }

    #[test]
    fn ai_messages_survive_state_overwrite() {
        // Issue #530 core invariant: overwriting the compacted context
        // snapshot must not touch the append-only transcript.
        let (_temp, store) = temp_store();
        let session = store.create_session("m", None).unwrap();
        let uuid = &session.session_uuid;
        store
            .append_ai_message(uuid, &ai_msg("user", "original turn"))
            .unwrap();

        let record = store.get_session(uuid).unwrap().unwrap();
        let mut snapshot = record.state_snapshot();
        snapshot.context_messages_snapshot = vec![ai_msg(
            "system",
            "<conversation-summary>x</conversation-summary>",
        )];
        store.update_session_state(uuid, &snapshot).unwrap();

        let messages = store.get_ai_messages(uuid).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "original turn");
    }

    #[test]
    fn fork_session_copies_ai_transcript() {
        let (_temp, store) = temp_store();
        let parent = store.create_session("m", None).unwrap();
        store
            .append_ai_message(&parent.session_uuid, &ai_msg("user", "before fork"))
            .unwrap();

        store
            .fork_session(&parent.session_uuid, None, "fork-1")
            .unwrap();

        let forked = store.get_ai_messages("fork-1").unwrap();
        assert_eq!(forked.len(), 1);
        assert_eq!(forked[0].content, "before fork");
    }

    #[test]
    fn delete_session_removes_ai_messages() {
        let (_temp, store) = temp_store();
        let session = store.create_session("m", None).unwrap();
        let uuid = session.session_uuid.clone();
        store
            .append_ai_message(&uuid, &ai_msg("user", "to be removed"))
            .unwrap();

        store.delete_session(&uuid).unwrap();
        assert!(store.get_ai_messages(&uuid).unwrap().is_empty());
    }

    #[test]
    fn ai_messages_are_isolated_per_session() {
        let (_temp, store) = temp_store();
        let a = store.create_session("m", None).unwrap();
        let b = store.create_session("m", None).unwrap();
        store
            .append_ai_message(&a.session_uuid, &ai_msg("user", "in a"))
            .unwrap();

        assert!(store.get_ai_messages(&b.session_uuid).unwrap().is_empty());
    }

    #[test]
    fn fork_session_copies_state_and_links_parent() {
        let (_temp, store) = temp_store();
        let parent = store
            .create_session("gpt-4o", Some("http://localhost:11434"))
            .unwrap();
        let snapshot = SessionStateSnapshot {
            cwd: Some("/srv".to_string()),
            summary_preview: Some("parent summary".to_string()),
            context_messages_snapshot: vec![SessionContextMessage {
                role: "user".to_string(),
                content: "hello".to_string(),
                memory_type: MemoryType::Llm,
                name: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            }],
            updated_at: Some(Utc::now()),
        };
        store
            .update_session_state(&parent.session_uuid, &snapshot)
            .unwrap();

        let child_uuid = "forked-uuid-1234";
        let forked = store
            .fork_session(&parent.session_uuid, Some(42), child_uuid)
            .unwrap();

        // Metadata is copied from the parent.
        assert_eq!(forked.model, "gpt-4o");
        assert_eq!(forked.api_base.as_deref(), Some("http://localhost:11434"));
        assert_eq!(forked.run_user, parent.run_user);
        assert_eq!(forked.session_uuid, child_uuid);

        // Branch linkage is recorded on the returned record.
        assert_eq!(
            forked.parent_session_uuid.as_deref(),
            Some(parent.session_uuid.as_str())
        );
        assert_eq!(forked.branch_point_message_id, Some(42));

        // The persisted child must carry the parent's state and linkage.
        let reloaded = store.get_session(child_uuid).unwrap().unwrap();
        let reloaded_parent = store.get_session(&parent.session_uuid).unwrap().unwrap();
        assert_eq!(reloaded.state, reloaded_parent.state);
        let child_snapshot = reloaded.state_snapshot();
        assert_eq!(child_snapshot.cwd.as_deref(), Some("/srv"));
        assert_eq!(
            child_snapshot.summary_preview.as_deref(),
            Some("parent summary")
        );
        assert_eq!(child_snapshot.context_messages_snapshot.len(), 1);
        assert_eq!(
            reloaded.parent_session_uuid.as_deref(),
            Some(parent.session_uuid.as_str())
        );
        assert_eq!(reloaded.branch_point_message_id, Some(42));

        // The parent is the only root; the child is not a root.
        let roots = store.session_roots().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].session_uuid, parent.session_uuid);
    }

    #[test]
    fn list_children_returns_only_direct_descendants() {
        let (_temp, store) = temp_store();
        let parent = store.create_session("m", None).unwrap();

        let first = store
            .fork_session(&parent.session_uuid, None, "child-1")
            .unwrap();
        let second = store
            .fork_session(&parent.session_uuid, Some(7), "child-2")
            .unwrap();
        // A grandchild belongs to a child, not the parent.
        let _grand = store.fork_session("child-1", None, "grand-1").unwrap();

        let children = store.list_children(&parent.session_uuid).unwrap();
        assert_eq!(children.len(), 2);
        // Ordered oldest-first by created_at.
        assert_eq!(children[0].session_uuid, first.session_uuid);
        assert_eq!(children[1].session_uuid, second.session_uuid);
        for child in &children {
            assert_eq!(
                child.parent_session_uuid.as_deref(),
                Some(parent.session_uuid.as_str())
            );
        }

        // The grandchild shows up only under its own parent.
        let grandchildren = store.list_children("child-1").unwrap();
        assert_eq!(grandchildren.len(), 1);
        assert_eq!(grandchildren[0].session_uuid, "grand-1");
    }

    #[test]
    fn delete_session_reparents_children_to_root() {
        let (_temp, store) = temp_store();
        let parent = store.create_session("m", None).unwrap();
        let _child = store
            .fork_session(&parent.session_uuid, Some(42), "child-1")
            .unwrap();
        let _grand = store.fork_session("child-1", None, "grand-1").unwrap();

        // Sanity: parent is the only root before deletion.
        assert_eq!(store.session_roots().unwrap().len(), 1);

        store.delete_session(&parent.session_uuid).unwrap();

        // The deleted parent is gone...
        assert!(store.get_session(&parent.session_uuid).unwrap().is_none());
        // ...and its child was reparented to root instead of being orphaned.
        let roots = store.session_roots().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].session_uuid, "child-1");
        assert!(roots[0].parent_session_uuid.is_none());
        // The dangling branch point (into the deleted parent's history) is cleared.
        assert!(roots[0].branch_point_message_id.is_none());
        // The grandchild is still nested under the reparented child.
        assert_eq!(store.list_children("child-1").unwrap().len(), 1);
    }

    #[test]
    fn fork_session_missing_parent_errors() {
        let (_temp, store) = temp_store();
        let err = store.fork_session("does-not-exist", None, "x").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("parent session not found"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn migrate_schema_is_backward_compatible_with_legacy_db() {
        // Create a database that predates the branch columns, then re-open it
        // through SessionStore which must transparently add them.
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("legacy.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (
                    session_uuid TEXT PRIMARY KEY,
                    created_at   TEXT NOT NULL,
                    model        TEXT NOT NULL,
                    api_base     TEXT,
                    run_user     TEXT,
                    state        TEXT DEFAULT '{}'
                );
                INSERT INTO sessions (session_uuid, created_at, model, api_base, run_user, state)
                VALUES ('legacy-1',
                        '2026-01-01T00:00:00+00:00',
                        'old-model', '', '', '{}');",
            )
            .unwrap();
        }

        // Re-opening triggers migrate_schema; the legacy row round-trips and
        // the new columns default to NULL.
        let store = SessionStore::open(Some(&db_path)).unwrap();
        let record = store.get_session("legacy-1").unwrap().unwrap();
        assert_eq!(record.model, "old-model");
        assert!(record.parent_session_uuid.is_none());
        assert!(record.branch_point_message_id.is_none());

        // Forking off the migrated legacy row must now work.
        let forked = store
            .fork_session("legacy-1", Some(3), "legacy-fork")
            .unwrap();
        assert_eq!(forked.parent_session_uuid.as_deref(), Some("legacy-1"));
        assert_eq!(forked.branch_point_message_id, Some(3));
        assert_eq!(store.list_children("legacy-1").unwrap().len(), 1);

        // The legacy row is a root; the fork is not.
        let roots = store.session_roots().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].session_uuid, "legacy-1");
    }

    #[cfg(unix)]
    #[test]
    fn session_db_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("sessions.db");
        let _store = SessionStore::open(Some(&db_path)).unwrap();
        let mode = std::fs::metadata(&db_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "newly created db must be owner-only");
    }

    #[cfg(unix)]
    #[test]
    fn preexisting_world_readable_db_is_tightened() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("sessions.db");
        // Simulate a database created by an older build with default umask.
        std::fs::write(&db_path, []).unwrap();
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let _store = SessionStore::open(Some(&db_path)).unwrap();
        let mode = std::fs::metadata(&db_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "existing loose db must be tightened");
    }

    #[test]
    fn create_session_with_uuid_reuses_id_when_free() {
        let (_temp, store) = temp_store();
        let record = store
            .create_session_with_uuid("pty-uuid-1", "m", None)
            .unwrap();
        assert_eq!(record.session_uuid, "pty-uuid-1");
        assert!(store.get_session("pty-uuid-1").unwrap().is_some());
    }

    #[test]
    fn create_session_with_uuid_falls_back_when_taken() {
        let (_temp, store) = temp_store();
        let existing = store.create_session("m", None).unwrap();

        let record = store
            .create_session_with_uuid(&existing.session_uuid, "m", None)
            .unwrap();
        // Must not hijack the existing row: a fresh UUID is generated.
        assert_ne!(record.session_uuid, existing.session_uuid);
    }

    #[test]
    fn create_session_with_uuid_rejects_blank_id() {
        let (_temp, store) = temp_store();

        // Empty and whitespace-only external ids must fall back to a fresh
        // UUID instead of persisting a blank session_uuid row (#646).
        for blank in ["", "   ", "\t"] {
            let record = store.create_session_with_uuid(blank, "m", None).unwrap();
            assert!(!record.session_uuid.trim().is_empty());
            assert!(record.session_uuid.len() >= 32);
        }

        // No blank-id rows are persisted.
        let sessions = store.list_sessions(10).unwrap();
        assert!(sessions.iter().all(|s| !s.session_uuid.trim().is_empty()));
    }
}
