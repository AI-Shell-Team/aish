use std::path::Path;

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::message::user_message_parts;
use crate::protocol::{
    AgentEvent, AgentEventKind, ApprovalDecision, InputState, MessagePart, PromptStatus,
    RequestInfo, RequestState, SessionInfo, SessionMessage, SessionOwner, SessionPromptResult,
    SessionToolCall, REQUEST_KIND_QUESTION,
};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS agent_sessions (
    id                   TEXT PRIMARY KEY,
    created_at           TEXT NOT NULL,
    updated_at           TEXT NOT NULL,
    cwd                  TEXT NOT NULL,
    model                TEXT NOT NULL,
    api_base             TEXT,
    active_turn_id       TEXT,
    owner                TEXT NOT NULL DEFAULT 'daemon',
    title                TEXT,
    summary              TEXT
);

CREATE TABLE IF NOT EXISTS agent_events (
    session_id  TEXT NOT NULL,
    seq         INTEGER NOT NULL,
    kind        TEXT NOT NULL,
    data        TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    PRIMARY KEY (session_id, seq)
);

CREATE TABLE IF NOT EXISTS agent_messages (
    session_id  TEXT NOT NULL,
    seq         INTEGER NOT NULL,
    turn_id     TEXT,
    role        TEXT NOT NULL,
    payload     TEXT NOT NULL,
    event_seq   INTEGER NOT NULL,
    created_at  TEXT NOT NULL,
    PRIMARY KEY (session_id, seq)
);

CREATE TABLE IF NOT EXISTS agent_inputs (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id        TEXT NOT NULL,
    client_input_id   TEXT NOT NULL,
    text              TEXT NOT NULL,
    images            TEXT NOT NULL DEFAULT '[]',
    state             TEXT NOT NULL,
    admission_status  TEXT NOT NULL,
    admitted_seq      INTEGER NOT NULL,
    turn_id           TEXT,
    created_at        TEXT NOT NULL,
    UNIQUE (session_id, client_input_id)
);

CREATE TABLE IF NOT EXISTS agent_requests (
    id           TEXT PRIMARY KEY,
    session_id   TEXT NOT NULL,
    turn_id      TEXT NOT NULL,
    kind         TEXT NOT NULL,
    payload      TEXT NOT NULL,
    state        TEXT NOT NULL,
    decision     TEXT,
    response     TEXT,
    resolved_by  TEXT,
    resolved_at  TEXT,
    created_at   TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_agent_requests_session_state
    ON agent_requests(session_id, state);
CREATE INDEX IF NOT EXISTS idx_agent_messages_session_seq
    ON agent_messages(session_id, seq);
"#;

#[derive(Debug, Clone)]
pub struct InputRecord {
    pub row_id: i64,
    pub session_id: String,
    pub client_input_id: String,
    pub text: String,
    pub images: Vec<String>,
    pub state: InputState,
    pub admission_status: PromptStatus,
    pub admitted_seq: i64,
    pub turn_id: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub enum ResolveRequestOutcome {
    Resolved(RequestInfo),
    AlreadyResolved(RequestInfo),
    NotFound,
}

pub struct AgentStore {
    conn: Connection,
}

impl AgentStore {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create agent db directory: {e}"))?;
        }
        let conn = Connection::open(path).map_err(|e| format!("open agent db: {e}"))?;
        restrict_db_permissions(path);
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")
            .map_err(|e| format!("configure agent db: {e}"))?;
        conn.execute_batch(SCHEMA)
            .map_err(|e| format!("create agent schema: {e}"))?;
        let mut store = Self { conn };
        store.migrate_schema()?;
        store.backfill_messages_from_events()?;
        store.recover_stale_turns()?;
        Ok(store)
    }

    fn migrate_schema(&mut self) -> Result<(), String> {
        let migrations = [
            ("agent_sessions", "owner", "TEXT NOT NULL DEFAULT 'daemon'"),
            ("agent_sessions", "title", "TEXT"),
            ("agent_sessions", "summary", "TEXT"),
            ("agent_inputs", "images", "TEXT NOT NULL DEFAULT '[]'"),
            ("agent_requests", "response", "TEXT"),
        ];
        for (table, column, definition) in migrations {
            let exists = self
                .conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .map_err(|e| format!("inspect {table} schema: {e}"))?
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(|e| format!("inspect {table} schema rows: {e}"))?
                .filter_map(Result::ok)
                .any(|name| name == column);
            if !exists {
                self.conn
                    .execute(
                        &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
                        [],
                    )
                    .map_err(|e| format!("migrate {table}.{column}: {e}"))?;
            }
        }
        Ok(())
    }

    /// Persist legacy user/assistant events into `agent_messages` for databases
    /// created before the canonical message table existed.
    fn backfill_messages_from_events(&mut self) -> Result<(), String> {
        let sessions: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT s.id FROM agent_sessions s
                     WHERE NOT EXISTS (SELECT 1 FROM agent_messages m WHERE m.session_id = s.id)
                       AND EXISTS (SELECT 1 FROM agent_events e WHERE e.session_id = s.id
                                   AND e.kind IN (?1, ?2))",
                )
                .map_err(|e| format!("prepare message backfill: {e}"))?;
            let rows = stmt
                .query_map(
                    params![
                        AgentEventKind::UserMessage.as_str(),
                        AgentEventKind::AssistantMessage.as_str()
                    ],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|e| format!("query message backfill: {e}"))?;
            rows.filter_map(Result::ok).collect()
        };
        for session_id in sessions {
            let events = self.events_after(&session_id, None)?;
            let tx = self
                .conn
                .unchecked_transaction()
                .map_err(|e| format!("start message backfill transaction: {e}"))?;
            for event in events {
                if let Some(message) = message_from_event(&event) {
                    insert_message_on(&tx, &session_id, message, event.seq)?;
                }
            }
            tx.commit()
                .map_err(|e| format!("commit message backfill: {e}"))?;
        }
        Ok(())
    }

    /// Clean up rows left active by an unclean daemon exit: no executor is
    /// running for them after restart, so mark them terminal and append an
    /// explicit event so clients see the recovered state.
    fn recover_stale_turns(&mut self) -> Result<(), String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start stale turn recovery: {e}"))?;
        let now = now_string();
        let daemon_owner = SessionOwner::Daemon.as_str();
        let stale_sessions: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, active_turn_id FROM agent_sessions
                     WHERE owner = ?1 AND active_turn_id IS NOT NULL",
                )
                .map_err(|e| format!("prepare stale session query: {e}"))?;
            let rows = stmt
                .query_map(params![daemon_owner], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(|e| format!("query stale sessions: {e}"))?;
            rows.filter_map(Result::ok).collect()
        };
        for (session_id, turn_id) in &stale_sessions {
            tx.execute(
                "UPDATE agent_sessions SET active_turn_id = NULL, updated_at = ?1 WHERE id = ?2",
                params![now, session_id],
            )
            .map_err(|e| format!("clear stale active turn: {e}"))?;
            append_event_on(
                &tx,
                session_id,
                AgentEventKind::TurnFailed,
                json!({
                    "turn_id": turn_id,
                    "error": "daemon restarted before turn completed",
                }),
            )?;
        }
        tx.execute(
            "UPDATE agent_inputs SET state = ?1
             WHERE state = ?2
               AND session_id IN (SELECT id FROM agent_sessions WHERE owner = ?3)",
            params![
                InputState::Failed.as_str(),
                InputState::Running.as_str(),
                daemon_owner
            ],
        )
        .map_err(|e| format!("fail stale running inputs: {e}"))?;
        let pending_requests: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, session_id FROM agent_requests
                     WHERE state = ?1
                       AND session_id IN (SELECT id FROM agent_sessions WHERE owner = ?2)",
                )
                .map_err(|e| format!("prepare stale request query: {e}"))?;
            let rows = stmt
                .query_map(
                    params![RequestState::Pending.as_str(), daemon_owner],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|e| format!("query stale requests: {e}"))?;
            rows.filter_map(Result::ok).collect()
        };
        for (request_id, session_id) in &pending_requests {
            let _ = cancel_pending_request_on(&tx, session_id, request_id, &now)?;
        }
        tx.commit()
            .map_err(|e| format!("commit stale turn recovery: {e}"))?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_session(
        &mut self,
        cwd: &str,
        model: &str,
        api_base: Option<&str>,
        title: Option<&str>,
    ) -> Result<SessionInfo, String> {
        insert_session_on(
            &self.conn,
            Uuid::new_v4().to_string(),
            cwd,
            model,
            api_base,
            title,
            SessionOwner::Daemon,
        )
    }

    pub fn register_external_session(
        &mut self,
        requested_id: Option<&str>,
        cwd: &str,
        model: &str,
        api_base: Option<&str>,
    ) -> Result<SessionInfo, String> {
        let id = requested_id
            .filter(|id| !id.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        insert_session_on(
            &self.conn,
            id,
            cwd,
            model,
            api_base,
            None,
            SessionOwner::External,
        )
    }

    pub fn update_session(
        &mut self,
        session_id: &str,
        title: Option<&str>,
        summary: Option<&str>,
        cwd: Option<&str>,
        model: Option<&str>,
        api_base: Option<&str>,
    ) -> Result<SessionInfo, String> {
        let mut session = self
            .get_session(session_id)?
            .ok_or_else(|| format!("session not found: {session_id}"))?;
        if let Some(value) = title {
            session.title = (!value.trim().is_empty()).then(|| value.to_string());
        }
        if let Some(value) = summary {
            session.summary = (!value.trim().is_empty()).then(|| value.to_string());
        }
        if let Some(value) = cwd {
            session.cwd = value.to_string();
        }
        if let Some(value) = model {
            session.model = value.to_string();
        }
        if let Some(value) = api_base {
            session.api_base = (!value.trim().is_empty()).then(|| value.to_string());
        }
        let updated_at = now_string();
        self.conn
            .execute(
                "UPDATE agent_sessions
                 SET title = ?1, summary = ?2, cwd = ?3, model = ?4, api_base = ?5, updated_at = ?6
                 WHERE id = ?7",
                params![
                    session.title,
                    session.summary,
                    session.cwd,
                    session.model,
                    session.api_base,
                    updated_at,
                    session_id
                ],
            )
            .map_err(|e| format!("update session: {e}"))?;
        session.updated_at = updated_at;
        Ok(session)
    }

    pub fn delete_session(&mut self, session_id: &str) -> Result<bool, String> {
        let Some(session) = self.get_session(session_id)? else {
            return Ok(false);
        };
        if session.active_turn_id.is_some() {
            return Err(format!("session {session_id} has an active turn"));
        }
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start session delete transaction: {e}"))?;
        for table in [
            "agent_events",
            "agent_messages",
            "agent_inputs",
            "agent_requests",
        ] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE session_id = ?1"),
                params![session_id],
            )
            .map_err(|e| format!("delete session {table}: {e}"))?;
        }
        tx.execute(
            "DELETE FROM agent_sessions WHERE id = ?1",
            params![session_id],
        )
        .map_err(|e| format!("delete session: {e}"))?;
        tx.commit()
            .map_err(|e| format!("commit session delete: {e}"))?;
        Ok(true)
    }

    pub fn delete_external_session(&mut self, session_id: &str) -> Result<bool, String> {
        let Some(session) = self.get_session(session_id)? else {
            return Ok(false);
        };
        if session.owner != SessionOwner::External {
            return Err(format!("session {session_id} is not externally owned"));
        }
        self.delete_session(session_id)
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionInfo>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.id, s.created_at, s.updated_at, s.cwd, s.model, s.api_base,
                        s.active_turn_id, s.owner, s.title, s.summary,
                        (SELECT COUNT(*) FROM agent_messages m WHERE m.session_id = s.id)
                 FROM agent_sessions s ORDER BY s.updated_at DESC, s.id ASC",
            )
            .map_err(|e| format!("prepare list sessions: {e}"))?;
        let rows = stmt
            .query_map([], row_to_session)
            .map_err(|e| format!("query sessions: {e}"))?;
        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row.map_err(|e| format!("read session: {e}"))?);
        }
        Ok(sessions)
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<SessionInfo>, String> {
        self.conn
            .query_row(
                "SELECT s.id, s.created_at, s.updated_at, s.cwd, s.model, s.api_base,
                        s.active_turn_id, s.owner, s.title, s.summary,
                        (SELECT COUNT(*) FROM agent_messages m WHERE m.session_id = s.id)
                 FROM agent_sessions s WHERE s.id = ?1",
                params![session_id],
                row_to_session,
            )
            .optional()
            .map_err(|e| format!("query session: {e}"))
    }

    pub fn append_event(
        &mut self,
        session_id: &str,
        kind: AgentEventKind,
        data: Value,
    ) -> Result<AgentEvent, String> {
        append_event_on(&self.conn, session_id, kind, data)
    }

    /// Append an external shell event and apply its turn-state transition in one
    /// transaction.
    pub fn publish_external_event(
        &mut self,
        session_id: &str,
        kind: AgentEventKind,
        data: Value,
    ) -> Result<AgentEvent, String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start external event transaction: {e}"))?;
        let event = append_event_on(&tx, session_id, kind, data)?;
        if let Some(message) = message_from_event(&event) {
            insert_message_on(&tx, session_id, message, event.seq)?;
        }
        match kind {
            AgentEventKind::TurnStarted => {
                if let Some(turn_id) = event.data.get("turn_id").and_then(Value::as_str) {
                    set_active_turn_on(&tx, session_id, Some(turn_id))?;
                }
            }
            kind if kind.terminal_input_state().is_some() => {
                let state = kind.terminal_input_state().unwrap_or(InputState::Failed);
                finish_running_input_on(&tx, session_id, state)?;
                set_active_turn_on(&tx, session_id, None)?;
            }
            _ => {}
        }
        tx.commit()
            .map_err(|e| format!("commit external event: {e}"))?;
        Ok(event)
    }

    pub fn load_history_messages(&self, session_id: &str) -> Result<Vec<SessionMessage>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT payload FROM agent_messages
                 WHERE session_id = ?1 ORDER BY seq ASC",
            )
            .map_err(|e| format!("prepare history messages: {e}"))?;
        let rows = stmt
            .query_map(params![session_id], |row| row.get::<_, String>(0))
            .map_err(|e| format!("query history messages: {e}"))?;
        let mut messages = Vec::new();
        for row in rows {
            let payload = row.map_err(|e| format!("read history message: {e}"))?;
            let message: SessionMessage = serde_json::from_str(&payload)
                .map_err(|e| format!("decode history message: {e}"))?;
            messages.push(message);
        }
        Ok(messages)
    }

    pub fn messages_page(
        &self,
        session_id: &str,
        before_seq: Option<i64>,
        limit: u32,
    ) -> Result<(Vec<SessionMessage>, bool, u64), String> {
        let total: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM agent_messages WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .map_err(|e| format!("count messages: {e}"))?;
        let before = before_seq.unwrap_or(i64::MAX);
        let available: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM agent_messages WHERE session_id = ?1 AND seq < ?2",
                params![session_id, before],
                |row| row.get(0),
            )
            .map_err(|e| format!("count available messages: {e}"))?;
        let limit = limit.clamp(1, 500);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT payload FROM agent_messages
                 WHERE session_id = ?1 AND seq < ?2
                 ORDER BY seq DESC LIMIT ?3",
            )
            .map_err(|e| format!("prepare message page: {e}"))?;
        let rows = stmt
            .query_map(params![session_id, before, limit], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|e| format!("query message page: {e}"))?;
        let mut messages = Vec::new();
        for row in rows {
            let payload = row.map_err(|e| format!("read message page: {e}"))?;
            let message: SessionMessage =
                serde_json::from_str(&payload).map_err(|e| format!("decode message page: {e}"))?;
            messages.push(message);
        }
        messages.reverse();
        let has_more = available > messages.len() as i64;
        Ok((messages, has_more, total as u64))
    }

    /// Remove messages after `keep_messages`. Events and input ledger rows stay
    /// append-only; the service appends a `session_rewound` event for clients.
    pub fn undo_to_message(&mut self, session_id: &str, keep_messages: u32) -> Result<(), String> {
        let Some(session) = self.get_session(session_id)? else {
            return Err(format!("session not found: {session_id}"));
        };
        if session.active_turn_id.is_some() {
            return Err(format!("session {session_id} has an active turn"));
        }
        let total: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM agent_messages WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .map_err(|e| format!("count messages: {e}"))?;
        let keep = keep_messages as i64;
        if keep > total {
            return Err(format!(
                "cannot keep {keep_messages} messages; session has {total}"
            ));
        }
        if keep > 0 && keep < total {
            let next_role: Option<String> = self
                .conn
                .query_row(
                    "SELECT json_extract(payload, '$.role') FROM agent_messages
                     WHERE session_id = ?1 AND seq = ?2",
                    params![session_id, keep + 1],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| format!("query next message role: {e}"))?;
            if next_role.as_deref() == Some("tool") {
                return Err(format!(
                    "cannot undo to message {keep_messages}: it would keep a tool call without its result"
                ));
            }
        }
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start undo transaction: {e}"))?;
        tx.execute(
            "DELETE FROM agent_messages WHERE session_id = ?1 AND seq > ?2",
            params![session_id, keep],
        )
        .map_err(|e| format!("delete undone messages: {e}"))?;
        tx.execute(
            "UPDATE agent_sessions SET updated_at = ?1 WHERE id = ?2",
            params![now_string(), session_id],
        )
        .map_err(|e| format!("update session timestamp: {e}"))?;
        tx.commit().map_err(|e| format!("commit undo: {e}"))?;
        Ok(())
    }

    pub fn last_seq(&self, session_id: &str) -> Result<i64, String> {
        self.conn
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM agent_events WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .map_err(|e| format!("query last seq: {e}"))
    }

    pub fn events_after(
        &self,
        session_id: &str,
        after_seq: Option<i64>,
    ) -> Result<Vec<AgentEvent>, String> {
        let after = after_seq.unwrap_or(0);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT seq, kind, data, created_at FROM agent_events
                 WHERE session_id = ?1 AND seq > ?2 ORDER BY seq ASC",
            )
            .map_err(|e| format!("prepare events: {e}"))?;
        let rows = stmt
            .query_map(params![session_id, after], row_to_event)
            .map_err(|e| format!("query events: {e}"))?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row.map_err(|e| format!("read event: {e}"))?);
        }
        Ok(events)
    }

    pub fn find_input(
        &self,
        session_id: &str,
        client_input_id: &str,
    ) -> Result<Option<InputRecord>, String> {
        self.conn
            .query_row(
                "SELECT id, session_id, client_input_id, text, images, state, admission_status,
                        admitted_seq, turn_id, created_at
                 FROM agent_inputs WHERE session_id = ?1 AND client_input_id = ?2",
                params![session_id, client_input_id],
                row_to_input,
            )
            .optional()
            .map_err(|e| format!("query input: {e}"))
    }

    pub fn next_queued_input(&self, session_id: &str) -> Result<Option<InputRecord>, String> {
        self.conn
            .query_row(
                "SELECT id, session_id, client_input_id, text, images, state, admission_status,
                        admitted_seq, turn_id, created_at
                 FROM agent_inputs
                 WHERE session_id = ?1 AND state = ?2
                 ORDER BY admitted_seq ASC LIMIT 1",
                params![session_id, InputState::Queued.as_str()],
                row_to_input,
            )
            .optional()
            .map_err(|e| format!("query queued input: {e}"))
    }

    pub fn list_inputs(&self, session_id: &str) -> Result<Vec<InputRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, session_id, client_input_id, text, images, state, admission_status,
                        admitted_seq, turn_id, created_at
                 FROM agent_inputs WHERE session_id = ?1 ORDER BY admitted_seq ASC, id ASC",
            )
            .map_err(|e| format!("prepare list inputs: {e}"))?;
        let rows = stmt
            .query_map(params![session_id], row_to_input)
            .map_err(|e| format!("query inputs: {e}"))?;
        let mut inputs = Vec::new();
        for row in rows {
            inputs.push(row.map_err(|e| format!("read input: {e}"))?);
        }
        Ok(inputs)
    }

    pub fn pending_requests(&self, session_id: &str) -> Result<Vec<RequestInfo>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, session_id, turn_id, kind, payload, state, decision, response,
                        resolved_by, resolved_at, created_at
                 FROM agent_requests
                 WHERE session_id = ?1 AND state = ?2 ORDER BY created_at ASC, id ASC",
            )
            .map_err(|e| format!("prepare pending requests: {e}"))?;
        let rows = stmt
            .query_map(
                params![session_id, RequestState::Pending.as_str()],
                row_to_request,
            )
            .map_err(|e| format!("query pending requests: {e}"))?;
        let mut requests = Vec::new();
        for row in rows {
            requests.push(row.map_err(|e| format!("read request: {e}"))?);
        }
        Ok(requests)
    }

    pub fn get_request(&self, request_id: &str) -> Result<Option<RequestInfo>, String> {
        get_request_on(&self.conn, request_id)
    }

    pub fn admit_prompt_atomic(
        &mut self,
        session_id: &str,
        input_id: &str,
        text: &str,
        images: &[String],
        turn_id: &str,
    ) -> Result<(AgentEvent, AgentEvent, InputRecord), String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start prompt admission transaction: {e}"))?;
        let (user_event, turn_event) =
            append_turn_start_on(&tx, session_id, input_id, text, images, turn_id)?;
        let input = insert_input_on(
            &tx,
            session_id,
            input_id,
            text,
            images,
            InputState::Running,
            PromptStatus::Started,
            user_event.seq,
            Some(turn_id),
        )?;
        tx.commit()
            .map_err(|e| format!("commit prompt admission: {e}"))?;
        Ok((user_event, turn_event, input))
    }

    pub fn queue_input_atomic(
        &mut self,
        session_id: &str,
        input_id: &str,
        text: &str,
        images: &[String],
    ) -> Result<(AgentEvent, InputRecord), String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start queue admission transaction: {e}"))?;
        let event = append_event_on(
            &tx,
            session_id,
            AgentEventKind::InputQueued,
            json!({"input_id": input_id, "text": text, "images": images}),
        )?;
        let input = insert_input_on(
            &tx,
            session_id,
            input_id,
            text,
            images,
            InputState::Queued,
            PromptStatus::Queued,
            event.seq,
            None,
        )?;
        tx.commit()
            .map_err(|e| format!("commit queue admission: {e}"))?;
        Ok((event, input))
    }

    pub fn promote_input_atomic(
        &mut self,
        session_id: &str,
        queued: &InputRecord,
        turn_id: &str,
    ) -> Result<(AgentEvent, AgentEvent), String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start prompt promotion transaction: {e}"))?;
        mark_input_running_on(&tx, queued.row_id, turn_id)?;
        let (user_event, turn_event) = append_turn_start_on(
            &tx,
            session_id,
            &queued.client_input_id,
            &queued.text,
            &queued.images,
            turn_id,
        )?;
        tx.commit()
            .map_err(|e| format!("commit prompt promotion: {e}"))?;
        Ok((user_event, turn_event))
    }

    pub fn cancel_queued_input(
        &mut self,
        session_id: &str,
        input_id: &str,
    ) -> Result<Option<AgentEvent>, String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start input cancellation transaction: {e}"))?;
        let row: Option<(i64, String)> = tx
            .query_row(
                "SELECT id, text FROM agent_inputs
                 WHERE session_id = ?1 AND client_input_id = ?2 AND state = ?3",
                params![session_id, input_id, InputState::Queued.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| format!("query queued input: {e}"))?;
        let Some((row_id, text)) = row else {
            return Ok(None);
        };
        tx.execute(
            "UPDATE agent_inputs SET state = ?1 WHERE id = ?2",
            params![InputState::Cancelled.as_str(), row_id],
        )
        .map_err(|e| format!("cancel queued input: {e}"))?;
        let event = append_event_on(
            &tx,
            session_id,
            AgentEventKind::InputCancelled,
            json!({"input_id": input_id, "text": text}),
        )?;
        tx.commit()
            .map_err(|e| format!("commit input cancellation: {e}"))?;
        Ok(Some(event))
    }

    pub fn set_session_owner(
        &mut self,
        session_id: &str,
        owner: SessionOwner,
    ) -> Result<(), String> {
        let updated = self
            .conn
            .execute(
                "UPDATE agent_sessions SET owner = ?1, updated_at = ?2 WHERE id = ?3",
                params![owner.as_str(), now_string(), session_id],
            )
            .map_err(|e| format!("update session owner: {e}"))?;
        if updated == 0 {
            return Err(format!("session not found: {session_id}"));
        }
        Ok(())
    }

    /// Drop the in-memory work of a shell owner that disconnected.
    ///
    /// A shell-owned session has no daemon executor behind it while the shell
    /// is gone. Leaving `active_turn_id` set would make every later client see
    /// a phantom running turn, so the open turn and queued inputs are closed
    /// with explicit events for subscribers and resumed clients.
    pub fn fail_external_disconnect(
        &mut self,
        session_id: &str,
    ) -> Result<Vec<AgentEvent>, String> {
        let Some(session) = self.get_session(session_id)? else {
            return Ok(Vec::new());
        };
        if session.owner != SessionOwner::External {
            return Ok(Vec::new());
        }
        let pending = self.pending_requests(session_id)?;
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start external disconnect transaction: {e}"))?;
        let now = now_string();
        tx.execute(
            "UPDATE agent_inputs SET state = ?1
             WHERE session_id = ?2 AND state IN (?3, ?4)",
            params![
                InputState::Failed.as_str(),
                session_id,
                InputState::Running.as_str(),
                InputState::Queued.as_str()
            ],
        )
        .map_err(|e| format!("fail inputs on disconnect: {e}"))?;
        let mut events = Vec::new();
        for request in &pending {
            if let Some(event) = cancel_pending_request_on(&tx, session_id, &request.id, &now)? {
                events.push(event);
            }
        }
        if let Some(turn_id) = session.active_turn_id.as_deref() {
            events.push(append_event_on(
                &tx,
                session_id,
                AgentEventKind::TurnFailed,
                json!({"turn_id": turn_id, "error": "shell owner disconnected"}),
            )?);
        }
        set_active_turn_on(&tx, session_id, None)?;
        tx.commit()
            .map_err(|e| format!("commit external disconnect: {e}"))?;
        Ok(events)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn complete_turn_atomic(
        &mut self,
        session_id: &str,
        turn_id: &str,
        input_row_id: i64,
        input_state: InputState,
        assistant_text: Option<&str>,
        extra_messages: Vec<SessionMessage>,
        terminal_kind: AgentEventKind,
        terminal_data: Value,
    ) -> Result<Vec<AgentEvent>, String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start turn completion transaction: {e}"))?;
        finish_input_on(&tx, input_row_id, input_state)?;
        let mut events = Vec::new();
        if let Some(text) = assistant_text {
            events.push(append_event_on(
                &tx,
                session_id,
                AgentEventKind::AssistantMessage,
                json!({"turn_id": turn_id, "text": text}),
            )?);
        }
        events.push(append_event_on(
            &tx,
            session_id,
            terminal_kind,
            terminal_data,
        )?);
        let event_seq = events.last().map(|event| event.seq).unwrap_or(0);
        for message in extra_messages {
            insert_message_on(&tx, session_id, message, event_seq)?;
        }
        set_active_turn_on(&tx, session_id, None)?;
        tx.commit()
            .map_err(|e| format!("commit turn completion: {e}"))?;
        Ok(events)
    }

    pub fn cancel_request_with_event(
        &mut self,
        session_id: &str,
        request_id: &str,
    ) -> Result<Option<AgentEvent>, String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start request cancellation transaction: {e}"))?;
        let event = cancel_pending_request_on(&tx, session_id, request_id, &now_string())?;
        tx.commit()
            .map_err(|e| format!("commit request cancellation: {e}"))?;
        Ok(event)
    }

    pub fn insert_request_with_event(
        &mut self,
        request: &RequestInfo,
    ) -> Result<AgentEvent, String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start request creation transaction: {e}"))?;
        insert_request_on(&tx, request)?;
        let kind = if request.kind == REQUEST_KIND_QUESTION {
            AgentEventKind::InteractionRequested
        } else {
            AgentEventKind::ApprovalRequested
        };
        let event = append_event_on(&tx, &request.session_id, kind, json!({"request": request}))?;
        tx.commit()
            .map_err(|e| format!("commit request creation: {e}"))?;
        Ok(event)
    }

    pub fn resolve_interaction_with_event(
        &mut self,
        session_id: &str,
        request_id: &str,
        response: Value,
        resolved_by: &str,
    ) -> Result<(ResolveRequestOutcome, Option<AgentEvent>), String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start interaction resolution transaction: {e}"))?;
        let now = now_string();
        let response_json =
            serde_json::to_string(&response).map_err(|e| format!("encode response: {e}"))?;
        let changed = tx
            .execute(
                "UPDATE agent_requests
                 SET state = ?1, response = ?2, resolved_by = ?3, resolved_at = ?4
                 WHERE id = ?5 AND session_id = ?6 AND state = ?7 AND kind = ?8",
                params![
                    RequestState::Resolved.as_str(),
                    response_json,
                    resolved_by,
                    now,
                    request_id,
                    session_id,
                    RequestState::Pending.as_str(),
                    REQUEST_KIND_QUESTION
                ],
            )
            .map_err(|e| format!("resolve interaction: {e}"))?;
        let outcome = if changed == 1 {
            let request = get_request_on(&tx, request_id)?
                .ok_or_else(|| format!("resolved interaction disappeared: {request_id}"))?;
            ResolveRequestOutcome::Resolved(request)
        } else {
            match get_request_on(&tx, request_id)? {
                Some(request) if request.session_id == session_id => {
                    ResolveRequestOutcome::AlreadyResolved(request)
                }
                _ => ResolveRequestOutcome::NotFound,
            }
        };
        let event = match &outcome {
            ResolveRequestOutcome::Resolved(_) => Some(append_event_on(
                &tx,
                session_id,
                AgentEventKind::InteractionResolved,
                json!({
                    "request_id": request_id,
                    "response": response,
                    "resolved_by": resolved_by,
                }),
            )?),
            _ => None,
        };
        tx.commit()
            .map_err(|e| format!("commit interaction resolution: {e}"))?;
        Ok((outcome, event))
    }

    pub fn resolve_request_with_event(
        &mut self,
        session_id: &str,
        request_id: &str,
        decision: ApprovalDecision,
        resolved_by: &str,
    ) -> Result<(ResolveRequestOutcome, Option<AgentEvent>), String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start request resolution transaction: {e}"))?;
        let outcome = resolve_request_on(&tx, session_id, request_id, decision, resolved_by)?;
        let event = match &outcome {
            ResolveRequestOutcome::Resolved(request) => Some(append_event_on(
                &tx,
                session_id,
                AgentEventKind::ApprovalResolved,
                json!({
                    "request_id": request.id,
                    "decision": decision.as_str(),
                    "resolved_by": resolved_by,
                }),
            )?),
            _ => None,
        };
        tx.commit()
            .map_err(|e| format!("commit request resolution: {e}"))?;
        Ok((outcome, event))
    }

    /// Resolve a request and append an external shell-supplied event payload
    /// in the same transaction.
    pub fn resolve_request_with_event_data(
        &mut self,
        session_id: &str,
        request_id: &str,
        decision: ApprovalDecision,
        resolved_by: &str,
        event_data: Value,
    ) -> Result<(ResolveRequestOutcome, Option<AgentEvent>), String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start request resolution transaction: {e}"))?;
        let outcome = resolve_request_on(&tx, session_id, request_id, decision, resolved_by)?;
        let event = match &outcome {
            ResolveRequestOutcome::Resolved(_) => Some(append_event_on(
                &tx,
                session_id,
                AgentEventKind::ApprovalResolved,
                event_data,
            )?),
            _ => None,
        };
        tx.commit()
            .map_err(|e| format!("commit request resolution: {e}"))?;
        Ok((outcome, event))
    }

    pub fn prompt_result_from_input(input: &InputRecord) -> SessionPromptResult {
        let status = input.admission_status;
        SessionPromptResult {
            input_id: input.client_input_id.clone(),
            admitted_seq: input.admitted_seq,
            message_seq: (status == PromptStatus::Started).then_some(input.admitted_seq),
            turn_id: (status == PromptStatus::Started)
                .then(|| input.turn_id.clone())
                .flatten(),
            status,
        }
    }
}

fn insert_session_on(
    conn: &Connection,
    id: String,
    cwd: &str,
    model: &str,
    api_base: Option<&str>,
    title: Option<&str>,
    owner: SessionOwner,
) -> Result<SessionInfo, String> {
    let now = now_string();
    conn.execute(
        "INSERT INTO agent_sessions
         (id, created_at, updated_at, cwd, model, api_base, active_turn_id, owner, title, summary)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8, NULL)",
        params![id, now, now, cwd, model, api_base, owner.as_str(), title],
    )
    .map_err(|e| format!("insert agent session: {e}"))?;
    Ok(SessionInfo {
        id,
        created_at: now.clone(),
        updated_at: now,
        cwd: cwd.to_string(),
        model: model.to_string(),
        api_base: api_base.map(str::to_string),
        active_turn_id: None,
        owner,
        title: title.map(str::to_string),
        summary: None,
        message_count: 0,
    })
}

fn append_event_on(
    conn: &Connection,
    session_id: &str,
    kind: AgentEventKind,
    data: Value,
) -> Result<AgentEvent, String> {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_sessions WHERE id = ?1)",
            params![session_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("check session exists: {e}"))?;
    if !exists {
        return Err(format!("session not found: {session_id}"));
    }
    let seq: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM agent_events WHERE session_id = ?1",
            params![session_id],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|e| format!("query last seq: {e}"))?
        + 1;
    let now = now_string();
    let data_str = serde_json::to_string(&data).map_err(|e| format!("encode event data: {e}"))?;
    conn.execute(
        "INSERT INTO agent_events (session_id, seq, kind, data, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![session_id, seq, kind.as_str(), data_str, now],
    )
    .map_err(|e| format!("append event: {e}"))?;
    conn.execute(
        "UPDATE agent_sessions SET updated_at = ?1 WHERE id = ?2",
        params![now, session_id],
    )
    .map_err(|e| format!("update session timestamp: {e}"))?;
    Ok(AgentEvent {
        seq,
        kind,
        data,
        created_at: now,
    })
}

#[allow(clippy::too_many_arguments)]
fn insert_input_on(
    conn: &Connection,
    session_id: &str,
    client_input_id: &str,
    text: &str,
    images: &[String],
    state: InputState,
    admission_status: PromptStatus,
    admitted_seq: i64,
    turn_id: Option<&str>,
) -> Result<InputRecord, String> {
    let now = now_string();
    let images_json =
        serde_json::to_string(images).map_err(|e| format!("encode input images: {e}"))?;
    conn.execute(
        "INSERT INTO agent_inputs
         (session_id, client_input_id, text, images, state, admission_status, admitted_seq,
          turn_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            session_id,
            client_input_id,
            text,
            images_json,
            state.as_str(),
            admission_status.as_str(),
            admitted_seq,
            turn_id,
            now
        ],
    )
    .map_err(|e| format!("insert input: {e}"))?;
    let row_id = conn.last_insert_rowid();
    Ok(InputRecord {
        row_id,
        session_id: session_id.to_string(),
        client_input_id: client_input_id.to_string(),
        text: text.to_string(),
        images: images.to_vec(),
        state,
        admission_status,
        admitted_seq,
        turn_id: turn_id.map(str::to_string),
        created_at: now,
    })
}

fn append_turn_start_on(
    conn: &Connection,
    session_id: &str,
    input_id: &str,
    text: &str,
    images: &[String],
    turn_id: &str,
) -> Result<(AgentEvent, AgentEvent), String> {
    let user_event = append_event_on(
        conn,
        session_id,
        AgentEventKind::UserMessage,
        json!({
            "input_id": input_id,
            "text": text,
            "images": images,
            "turn_id": turn_id,
        }),
    )?;
    let turn_event = append_event_on(
        conn,
        session_id,
        AgentEventKind::TurnStarted,
        json!({"turn_id": turn_id, "input_id": input_id}),
    )?;
    if let Some(message) = message_from_event(&user_event) {
        insert_message_on(conn, session_id, message, user_event.seq)?;
    }
    set_active_turn_on(conn, session_id, Some(turn_id))?;
    Ok((user_event, turn_event))
}

fn message_from_event(event: &AgentEvent) -> Option<SessionMessage> {
    let turn_id = event
        .data
        .get("turn_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let (role, content, tool_calls, tool_call_id, name, reasoning_content) = match event.kind {
        AgentEventKind::UserMessage => {
            let text = event
                .data
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let images = event
                .data
                .get("images")
                .and_then(Value::as_array)
                .map(|paths| {
                    paths
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            (
                "user",
                user_message_parts(text, &images),
                Vec::new(),
                None,
                None,
                None,
            )
        }
        AgentEventKind::AssistantMessage => {
            let text = event
                .data
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let reasoning = event
                .data
                .get("reasoning_content")
                .and_then(Value::as_str)
                .map(str::to_string);
            (
                "assistant",
                user_message_parts(text, &[]),
                Vec::new(),
                None,
                None,
                reasoning,
            )
        }
        AgentEventKind::ToolStarted => {
            let tool_call_id = event.data.get("tool_call_id").and_then(Value::as_str)?;
            let tool = event
                .data
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let arguments = event
                .data
                .get("args")
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| value.to_string())
                })
                .unwrap_or_else(|| "{}".to_string());
            (
                "assistant",
                Vec::new(),
                vec![SessionToolCall {
                    id: tool_call_id.to_string(),
                    name: tool,
                    arguments,
                }],
                None,
                None,
                None,
            )
        }
        AgentEventKind::ToolCompleted => {
            let tool_call_id = event.data.get("tool_call_id").and_then(Value::as_str)?;
            let output = event
                .data
                .get("output_full")
                .and_then(Value::as_str)
                .or_else(|| event.data.get("output_preview").and_then(Value::as_str))
                .unwrap_or_default()
                .to_string();
            let name = event
                .data
                .get("tool")
                .and_then(Value::as_str)
                .map(str::to_string);
            (
                "tool",
                vec![MessagePart::Text { text: output }],
                Vec::new(),
                Some(tool_call_id.to_string()),
                name,
                None,
            )
        }
        _ => return None,
    };
    Some(SessionMessage {
        seq: 0,
        turn_id,
        role: role.to_string(),
        content,
        tool_calls,
        tool_call_id,
        name,
        reasoning_content,
        created_at: event.created_at.clone(),
    })
}

fn insert_message_on(
    conn: &Connection,
    session_id: &str,
    mut message: SessionMessage,
    event_seq: i64,
) -> Result<SessionMessage, String> {
    let seq: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM agent_messages WHERE session_id = ?1",
            params![session_id],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|e| format!("query last message seq: {e}"))?
        + 1;
    message.seq = seq;
    let payload = serde_json::to_string(&message).map_err(|e| format!("encode message: {e}"))?;
    conn.execute(
        "INSERT INTO agent_messages
         (session_id, seq, turn_id, role, payload, event_seq, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            session_id,
            seq,
            message.turn_id,
            message.role,
            payload,
            event_seq,
            message.created_at
        ],
    )
    .map_err(|e| format!("insert message: {e}"))?;
    Ok(message)
}

fn set_active_turn_on(
    conn: &Connection,
    session_id: &str,
    turn_id: Option<&str>,
) -> Result<(), String> {
    let now = now_string();
    let updated = conn
        .execute(
            "UPDATE agent_sessions SET active_turn_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![turn_id, now, session_id],
        )
        .map_err(|e| format!("update active turn: {e}"))?;
    if updated == 0 {
        return Err(format!("session not found: {session_id}"));
    }
    Ok(())
}

fn finish_running_input_on(
    conn: &Connection,
    session_id: &str,
    state: InputState,
) -> Result<(), String> {
    conn.execute(
        "UPDATE agent_inputs SET state = ?1 WHERE session_id = ?2 AND state = ?3",
        params![state.as_str(), session_id, InputState::Running.as_str()],
    )
    .map_err(|e| format!("finish running input: {e}"))?;
    Ok(())
}

fn mark_input_running_on(conn: &Connection, row_id: i64, turn_id: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE agent_inputs SET state = ?1, turn_id = ?2 WHERE id = ?3",
        params![InputState::Running.as_str(), turn_id, row_id],
    )
    .map_err(|e| format!("mark input running: {e}"))?;
    Ok(())
}

fn finish_input_on(conn: &Connection, row_id: i64, state: InputState) -> Result<(), String> {
    conn.execute(
        "UPDATE agent_inputs SET state = ?1 WHERE id = ?2",
        params![state.as_str(), row_id],
    )
    .map_err(|e| format!("finish input: {e}"))?;
    Ok(())
}

fn insert_request_on(conn: &Connection, request: &RequestInfo) -> Result<(), String> {
    let payload =
        serde_json::to_string(&request.payload).map_err(|e| format!("encode request: {e}"))?;
    let response = request
        .response
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| format!("encode response: {e}"))?;
    conn.execute(
        "INSERT INTO agent_requests
         (id, session_id, turn_id, kind, payload, state, decision, response, resolved_by,
          resolved_at, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            request.id,
            request.session_id,
            request.turn_id,
            request.kind,
            payload,
            request.state.as_str(),
            request.decision.map(ApprovalDecision::as_str),
            response,
            request.resolved_by,
            request.resolved_at,
            request.created_at
        ],
    )
    .map_err(|e| format!("insert request: {e}"))?;
    Ok(())
}

fn get_request_on(conn: &Connection, request_id: &str) -> Result<Option<RequestInfo>, String> {
    conn.query_row(
        "SELECT id, session_id, turn_id, kind, payload, state, decision, response, resolved_by,
                resolved_at, created_at
         FROM agent_requests WHERE id = ?1",
        params![request_id],
        row_to_request,
    )
    .optional()
    .map_err(|e| format!("query request: {e}"))
}

fn resolve_request_on(
    conn: &Connection,
    session_id: &str,
    request_id: &str,
    decision: ApprovalDecision,
    resolved_by: &str,
) -> Result<ResolveRequestOutcome, String> {
    let now = now_string();
    let changed = conn
        .execute(
            "UPDATE agent_requests
             SET state = ?1, decision = ?2, resolved_by = ?3, resolved_at = ?4
             WHERE id = ?5 AND session_id = ?6 AND state = ?7",
            params![
                RequestState::Resolved.as_str(),
                decision.as_str(),
                resolved_by,
                now,
                request_id,
                session_id,
                RequestState::Pending.as_str()
            ],
        )
        .map_err(|e| format!("resolve request: {e}"))?;
    if changed == 1 {
        let request = get_request_on(conn, request_id)?
            .ok_or_else(|| format!("resolved request disappeared: {request_id}"))?;
        return Ok(ResolveRequestOutcome::Resolved(request));
    }
    match get_request_on(conn, request_id)? {
        Some(request) if request.session_id == session_id => {
            Ok(ResolveRequestOutcome::AlreadyResolved(request))
        }
        _ => Ok(ResolveRequestOutcome::NotFound),
    }
}

fn cancel_pending_request_on(
    conn: &Connection,
    session_id: &str,
    request_id: &str,
    now: &str,
) -> Result<Option<AgentEvent>, String> {
    let kind: Option<String> = conn
        .query_row(
            "SELECT kind FROM agent_requests
             WHERE id = ?1 AND session_id = ?2 AND state = ?3",
            params![request_id, session_id, RequestState::Pending.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("query pending request kind: {e}"))?;
    let changed = conn
        .execute(
            "UPDATE agent_requests
             SET state = ?1, decision = NULL, resolved_at = ?2
             WHERE id = ?3 AND session_id = ?4 AND state = ?5",
            params![
                RequestState::Cancelled.as_str(),
                now,
                request_id,
                session_id,
                RequestState::Pending.as_str()
            ],
        )
        .map_err(|e| format!("cancel request: {e}"))?;
    if changed == 0 {
        return Ok(None);
    }
    if kind.as_deref() == Some(REQUEST_KIND_QUESTION) {
        Ok(Some(append_event_on(
            conn,
            session_id,
            AgentEventKind::InteractionResolved,
            json!({"request_id": request_id, "response": {"cancelled": true}}),
        )?))
    } else {
        Ok(Some(append_event_on(
            conn,
            session_id,
            AgentEventKind::ApprovalResolved,
            json!({"request_id": request_id, "decision": "cancelled"}),
        )?))
    }
}

fn now_string() -> String {
    Utc::now().to_rfc3339()
}

fn restrict_db_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        for suffix in ["-wal", "-shm"] {
            let sibling = format!("{}{}", path.display(), suffix);
            let p = Path::new(&sibling);
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
        }
    }
}

fn column_parse_error(index: usize, column: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid {column} value"),
        )),
    )
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionInfo> {
    let owner: String = row.get(7)?;
    Ok(SessionInfo {
        id: row.get(0)?,
        created_at: row.get(1)?,
        updated_at: row.get(2)?,
        cwd: row.get(3)?,
        model: row.get(4)?,
        api_base: row.get(5)?,
        active_turn_id: row.get(6)?,
        owner: SessionOwner::parse(&owner).ok_or_else(|| column_parse_error(7, "owner"))?,
        title: row.get(8)?,
        summary: row.get(9)?,
        message_count: row.get::<_, i64>(10)?.max(0) as u64,
    })
}

fn row_to_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentEvent> {
    let kind: String = row.get(1)?;
    let data: String = row.get(2)?;
    Ok(AgentEvent {
        seq: row.get(0)?,
        kind: AgentEventKind::parse(&kind).ok_or_else(|| column_parse_error(1, "kind"))?,
        data: serde_json::from_str(&data).unwrap_or(Value::Null),
        created_at: row.get(3)?,
    })
}

fn row_to_input(row: &rusqlite::Row<'_>) -> rusqlite::Result<InputRecord> {
    let images_json: String = row.get(4)?;
    let images: Vec<String> = serde_json::from_str(&images_json).unwrap_or_default();
    let state: String = row.get(5)?;
    let admission_status: String = row.get(6)?;
    Ok(InputRecord {
        row_id: row.get(0)?,
        session_id: row.get(1)?,
        client_input_id: row.get(2)?,
        text: row.get(3)?,
        images,
        state: InputState::parse(&state).ok_or_else(|| column_parse_error(5, "input state"))?,
        admission_status: PromptStatus::parse(&admission_status)
            .ok_or_else(|| column_parse_error(6, "admission status"))?,
        admitted_seq: row.get(7)?,
        turn_id: row.get(8)?,
        created_at: row.get(9)?,
    })
}

fn row_to_request(row: &rusqlite::Row<'_>) -> rusqlite::Result<RequestInfo> {
    let payload: String = row.get(4)?;
    let state: String = row.get(5)?;
    let decision: Option<String> = row.get(6)?;
    let decision = match decision.as_deref() {
        None | Some("") | Some("cancelled") => None,
        Some(value) => {
            Some(ApprovalDecision::parse(value).ok_or_else(|| column_parse_error(6, "decision"))?)
        }
    };
    let response: Option<String> = row.get(7)?;
    let response = response
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| column_parse_error(7, &format!("response ({e})")))?;
    Ok(RequestInfo {
        id: row.get(0)?,
        session_id: row.get(1)?,
        turn_id: row.get(2)?,
        kind: row.get(3)?,
        payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
        state: RequestState::parse(&state).ok_or_else(|| column_parse_error(5, "request state"))?,
        decision,
        response,
        resolved_by: row.get(8)?,
        resolved_at: row.get(9)?,
        created_at: row.get(10)?,
    })
}
