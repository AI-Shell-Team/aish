use std::path::Path;

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::protocol::{AgentEvent, PromptStatus, RequestInfo, SessionInfo, SessionPromptResult};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS agent_sessions (
    id                   TEXT PRIMARY KEY,
    created_at           TEXT NOT NULL,
    updated_at           TEXT NOT NULL,
    cwd                  TEXT NOT NULL,
    model                TEXT NOT NULL,
    api_base             TEXT,
    active_turn_id       TEXT,
    owner                TEXT NOT NULL DEFAULT 'daemon'
);

CREATE TABLE IF NOT EXISTS agent_events (
    session_id  TEXT NOT NULL,
    seq         INTEGER NOT NULL,
    kind        TEXT NOT NULL,
    data        TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    PRIMARY KEY (session_id, seq)
);

CREATE TABLE IF NOT EXISTS agent_inputs (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id        TEXT NOT NULL,
    client_input_id   TEXT NOT NULL,
    text              TEXT NOT NULL,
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
    resolved_by  TEXT,
    resolved_at  TEXT,
    created_at   TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_agent_requests_session_state
    ON agent_requests(session_id, state);
"#;

#[derive(Debug, Clone)]
pub struct InputRecord {
    pub row_id: i64,
    pub session_id: String,
    pub client_input_id: String,
    pub text: String,
    pub state: String,
    pub admission_status: String,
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
        // Older MVP databases predate external shell sessions; add the owner
        // column in place without rewriting existing rows.
        let has_owner = conn
            .prepare("PRAGMA table_info(agent_sessions)")
            .map_err(|e| format!("inspect agent schema: {e}"))?
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| format!("inspect agent schema rows: {e}"))?
            .filter_map(Result::ok)
            .any(|name| name == "owner");
        if !has_owner {
            conn.execute(
                "ALTER TABLE agent_sessions ADD COLUMN owner TEXT NOT NULL DEFAULT 'daemon'",
                [],
            )
            .map_err(|e| format!("migrate agent schema owner column: {e}"))?;
        }
        let mut store = Self { conn };
        store.recover_stale_turns()?;
        Ok(store)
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
        let stale_sessions: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, active_turn_id FROM agent_sessions
                     WHERE owner = 'daemon' AND active_turn_id IS NOT NULL",
                )
                .map_err(|e| format!("prepare stale session query: {e}"))?;
            let rows = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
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
                "turn_failed",
                json!({
                    "turn_id": turn_id,
                    "error": "daemon restarted before turn completed",
                }),
            )?;
        }
        tx.execute(
            "UPDATE agent_inputs SET state = 'failed'
             WHERE state = 'running'
               AND session_id IN (SELECT id FROM agent_sessions WHERE owner = 'daemon')",
            [],
        )
        .map_err(|e| format!("fail stale running inputs: {e}"))?;
        let pending_requests: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, session_id FROM agent_requests
                     WHERE state = 'pending'
                       AND session_id IN (SELECT id FROM agent_sessions WHERE owner = 'daemon')",
                )
                .map_err(|e| format!("prepare stale request query: {e}"))?;
            let rows = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(|e| format!("query stale requests: {e}"))?;
            rows.filter_map(Result::ok).collect()
        };
        for (request_id, session_id) in &pending_requests {
            tx.execute(
                "UPDATE agent_requests
                 SET state = 'cancelled', decision = 'cancelled', resolved_at = ?1
                 WHERE id = ?2 AND state = 'pending'",
                params![now, request_id],
            )
            .map_err(|e| format!("cancel stale request: {e}"))?;
            append_event_on(
                &tx,
                session_id,
                "approval_resolved",
                json!({"request_id": request_id, "decision": "cancelled"}),
            )?;
        }
        tx.commit()
            .map_err(|e| format!("commit stale turn recovery: {e}"))?;
        Ok(())
    }

    pub fn create_session(
        &mut self,
        cwd: &str,
        model: &str,
        api_base: Option<&str>,
    ) -> Result<SessionInfo, String> {
        let id = Uuid::new_v4().to_string();
        let now = now_string();
        self.conn
            .execute(
                "INSERT INTO agent_sessions
                 (id, created_at, updated_at, cwd, model, api_base, active_turn_id, owner)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 'daemon')",
                params![id, now, now, cwd, model, api_base],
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
            owner: "daemon".into(),
        })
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
        let now = now_string();
        self.conn
            .execute(
                "INSERT INTO agent_sessions
                 (id, created_at, updated_at, cwd, model, api_base, active_turn_id, owner)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 'external')",
                params![id, now, now, cwd, model, api_base],
            )
            .map_err(|e| format!("insert external agent session: {e}"))?;
        Ok(SessionInfo {
            id,
            created_at: now.clone(),
            updated_at: now,
            cwd: cwd.to_string(),
            model: model.to_string(),
            api_base: api_base.map(str::to_string),
            active_turn_id: None,
            owner: "external".into(),
        })
    }

    pub fn delete_external_session(&mut self, session_id: &str) -> Result<bool, String> {
        let Some(session) = self.get_session(session_id)? else {
            return Ok(false);
        };
        if session.owner != "external" {
            return Err(format!("session {session_id} is not externally owned"));
        }
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start external delete transaction: {e}"))?;
        tx.execute(
            "DELETE FROM agent_events WHERE session_id = ?1",
            params![session_id],
        )
        .map_err(|e| format!("delete external events: {e}"))?;
        tx.execute(
            "DELETE FROM agent_inputs WHERE session_id = ?1",
            params![session_id],
        )
        .map_err(|e| format!("delete external inputs: {e}"))?;
        tx.execute(
            "DELETE FROM agent_requests WHERE session_id = ?1",
            params![session_id],
        )
        .map_err(|e| format!("delete external requests: {e}"))?;
        tx.execute(
            "DELETE FROM agent_sessions WHERE id = ?1",
            params![session_id],
        )
        .map_err(|e| format!("delete external session: {e}"))?;
        tx.commit()
            .map_err(|e| format!("commit external delete: {e}"))?;
        Ok(true)
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionInfo>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, created_at, updated_at, cwd, model, api_base, active_turn_id, owner
                 FROM agent_sessions ORDER BY updated_at DESC, id ASC",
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
                "SELECT id, created_at, updated_at, cwd, model, api_base, active_turn_id, owner
                 FROM agent_sessions WHERE id = ?1",
                params![session_id],
                row_to_session,
            )
            .optional()
            .map_err(|e| format!("query session: {e}"))
    }

    pub fn set_active_turn(
        &mut self,
        session_id: &str,
        turn_id: Option<&str>,
    ) -> Result<(), String> {
        let now = now_string();
        let updated = self
            .conn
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

    pub fn append_event(
        &mut self,
        session_id: &str,
        kind: &str,
        data: Value,
    ) -> Result<AgentEvent, String> {
        let now = now_string();
        let seq = self.last_seq(session_id)? + 1;
        let data_str =
            serde_json::to_string(&data).map_err(|e| format!("encode event data: {e}"))?;
        let exists = self.get_session(session_id)?.is_some();
        if !exists {
            return Err(format!("session not found: {session_id}"));
        }
        self.conn
            .execute(
                "INSERT INTO agent_events (session_id, seq, kind, data, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![session_id, seq, kind, data_str, now],
            )
            .map_err(|e| format!("append event: {e}"))?;
        self.conn
            .execute(
                "UPDATE agent_sessions SET updated_at = ?1 WHERE id = ?2",
                params![now, session_id],
            )
            .map_err(|e| format!("update session timestamp: {e}"))?;
        Ok(AgentEvent {
            seq,
            kind: kind.to_string(),
            data,
            created_at: now,
        })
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

    pub fn messages_before(
        &self,
        session_id: &str,
        before_seq: i64,
    ) -> Result<Vec<AgentEvent>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT seq, kind, data, created_at FROM agent_events
                 WHERE session_id = ?1 AND seq < ?2
                   AND kind IN ('user_message', 'assistant_message')
                 ORDER BY seq ASC",
            )
            .map_err(|e| format!("prepare history events: {e}"))?;
        let rows = stmt
            .query_map(params![session_id, before_seq], row_to_event)
            .map_err(|e| format!("query history events: {e}"))?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row.map_err(|e| format!("read history event: {e}"))?);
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
                "SELECT id, session_id, client_input_id, text, state, admission_status,
                        admitted_seq, turn_id, created_at
                 FROM agent_inputs WHERE session_id = ?1 AND client_input_id = ?2",
                params![session_id, client_input_id],
                row_to_input,
            )
            .optional()
            .map_err(|e| format!("query input: {e}"))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_input(
        &mut self,
        session_id: &str,
        client_input_id: &str,
        text: &str,
        state: &str,
        admission_status: &str,
        admitted_seq: i64,
        turn_id: Option<&str>,
    ) -> Result<InputRecord, String> {
        let now = now_string();
        self.conn
            .execute(
                "INSERT INTO agent_inputs
                 (session_id, client_input_id, text, state, admission_status, admitted_seq,
                  turn_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    session_id,
                    client_input_id,
                    text,
                    state,
                    admission_status,
                    admitted_seq,
                    turn_id,
                    now
                ],
            )
            .map_err(|e| format!("insert input: {e}"))?;
        let row_id = self.conn.last_insert_rowid();
        Ok(InputRecord {
            row_id,
            session_id: session_id.to_string(),
            client_input_id: client_input_id.to_string(),
            text: text.to_string(),
            state: state.to_string(),
            admission_status: admission_status.to_string(),
            admitted_seq,
            turn_id: turn_id.map(str::to_string),
            created_at: now,
        })
    }

    pub fn next_queued_input(&self, session_id: &str) -> Result<Option<InputRecord>, String> {
        self.conn
            .query_row(
                "SELECT id, session_id, client_input_id, text, state, admission_status,
                        admitted_seq, turn_id, created_at
                 FROM agent_inputs
                 WHERE session_id = ?1 AND state = 'queued'
                 ORDER BY admitted_seq ASC LIMIT 1",
                params![session_id],
                row_to_input,
            )
            .optional()
            .map_err(|e| format!("query queued input: {e}"))
    }

    pub fn mark_input_running(&mut self, row_id: i64, turn_id: &str) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE agent_inputs SET state = 'running', turn_id = ?1 WHERE id = ?2",
                params![turn_id, row_id],
            )
            .map_err(|e| format!("mark input running: {e}"))?;
        Ok(())
    }

    pub fn finish_input(&mut self, row_id: i64, state: &str) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE agent_inputs SET state = ?1 WHERE id = ?2",
                params![state, row_id],
            )
            .map_err(|e| format!("finish input: {e}"))?;
        Ok(())
    }

    pub fn insert_request(&mut self, request: &RequestInfo) -> Result<(), String> {
        let payload =
            serde_json::to_string(&request.payload).map_err(|e| format!("encode request: {e}"))?;
        self.conn
            .execute(
                "INSERT INTO agent_requests
                 (id, session_id, turn_id, kind, payload, state, decision, resolved_by,
                  resolved_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    request.id,
                    request.session_id,
                    request.turn_id,
                    request.kind,
                    payload,
                    request.state,
                    request.decision,
                    request.resolved_by,
                    request.resolved_at,
                    request.created_at
                ],
            )
            .map_err(|e| format!("insert request: {e}"))?;
        Ok(())
    }

    pub fn pending_requests(&self, session_id: &str) -> Result<Vec<RequestInfo>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, session_id, turn_id, kind, payload, state, decision, resolved_by,
                        resolved_at, created_at
                 FROM agent_requests
                 WHERE session_id = ?1 AND state = 'pending' ORDER BY created_at ASC, id ASC",
            )
            .map_err(|e| format!("prepare pending requests: {e}"))?;
        let rows = stmt
            .query_map(params![session_id], row_to_request)
            .map_err(|e| format!("query pending requests: {e}"))?;
        let mut requests = Vec::new();
        for row in rows {
            requests.push(row.map_err(|e| format!("read request: {e}"))?);
        }
        Ok(requests)
    }

    pub fn get_request(&self, request_id: &str) -> Result<Option<RequestInfo>, String> {
        self.conn
            .query_row(
                "SELECT id, session_id, turn_id, kind, payload, state, decision, resolved_by,
                        resolved_at, created_at
                 FROM agent_requests WHERE id = ?1",
                params![request_id],
                row_to_request,
            )
            .optional()
            .map_err(|e| format!("query request: {e}"))
    }

    pub fn resolve_request(
        &mut self,
        session_id: &str,
        request_id: &str,
        decision: &str,
        resolved_by: &str,
    ) -> Result<ResolveRequestOutcome, String> {
        let now = now_string();
        let changed = self
            .conn
            .execute(
                "UPDATE agent_requests
                 SET state = 'resolved', decision = ?1, resolved_by = ?2, resolved_at = ?3
                 WHERE id = ?4 AND session_id = ?5 AND state = 'pending'",
                params![decision, resolved_by, now, request_id, session_id],
            )
            .map_err(|e| format!("resolve request: {e}"))?;
        if changed == 1 {
            let request = self
                .get_request(request_id)?
                .ok_or_else(|| format!("resolved request disappeared: {request_id}"))?;
            return Ok(ResolveRequestOutcome::Resolved(request));
        }
        match self.get_request(request_id)? {
            Some(request) if request.session_id == session_id => {
                Ok(ResolveRequestOutcome::AlreadyResolved(request))
            }
            _ => Ok(ResolveRequestOutcome::NotFound),
        }
    }

    pub fn cancel_request(
        &mut self,
        session_id: &str,
        request_id: &str,
    ) -> Result<Option<RequestInfo>, String> {
        let now = now_string();
        let changed = self
            .conn
            .execute(
                "UPDATE agent_requests
                 SET state = 'cancelled', decision = 'cancelled', resolved_at = ?1
                 WHERE id = ?2 AND session_id = ?3 AND state = 'pending'",
                params![now, request_id, session_id],
            )
            .map_err(|e| format!("cancel request: {e}"))?;
        if changed == 0 {
            return Ok(None);
        }
        self.get_request(request_id)
    }

    pub fn admit_prompt_atomic(
        &mut self,
        session_id: &str,
        input_id: &str,
        text: &str,
        turn_id: &str,
    ) -> Result<(AgentEvent, AgentEvent, InputRecord), String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start prompt admission transaction: {e}"))?;
        let user_event = append_event_on(
            &tx,
            session_id,
            "user_message",
            json!({"input_id": input_id, "text": text, "turn_id": turn_id}),
        )?;
        let turn_event = append_event_on(
            &tx,
            session_id,
            "turn_started",
            json!({"turn_id": turn_id, "input_id": input_id}),
        )?;
        let input = insert_input_on(
            &tx,
            session_id,
            input_id,
            text,
            "running",
            PromptStatus::Started.as_str(),
            user_event.seq,
            Some(turn_id),
        )?;
        set_active_turn_on(&tx, session_id, Some(turn_id))?;
        tx.commit()
            .map_err(|e| format!("commit prompt admission: {e}"))?;
        Ok((user_event, turn_event, input))
    }

    pub fn queue_input_atomic(
        &mut self,
        session_id: &str,
        input_id: &str,
        text: &str,
    ) -> Result<(AgentEvent, InputRecord), String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start queue admission transaction: {e}"))?;
        let event = append_event_on(
            &tx,
            session_id,
            "input_queued",
            json!({"input_id": input_id, "text": text}),
        )?;
        let input = insert_input_on(
            &tx,
            session_id,
            input_id,
            text,
            "queued",
            PromptStatus::Queued.as_str(),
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
        let user_event = append_event_on(
            &tx,
            session_id,
            "user_message",
            json!({
                "input_id": queued.client_input_id,
                "text": queued.text,
                "turn_id": turn_id,
            }),
        )?;
        let turn_event = append_event_on(
            &tx,
            session_id,
            "turn_started",
            json!({"turn_id": turn_id, "input_id": queued.client_input_id}),
        )?;
        set_active_turn_on(&tx, session_id, Some(turn_id))?;
        tx.commit()
            .map_err(|e| format!("commit prompt promotion: {e}"))?;
        Ok((user_event, turn_event))
    }

    pub fn set_session_owner(&mut self, session_id: &str, owner: &str) -> Result<(), String> {
        let updated = self
            .conn
            .execute(
                "UPDATE agent_sessions SET owner = ?1, updated_at = ?2 WHERE id = ?3",
                params![owner, now_string(), session_id],
            )
            .map_err(|e| format!("update session owner: {e}"))?;
        if updated == 0 {
            return Err(format!("session not found: {session_id}"));
        }
        Ok(())
    }

    pub fn finish_running_input(&mut self, session_id: &str, state: &str) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE agent_inputs SET state = ?1
                 WHERE session_id = ?2 AND state = 'running'",
                params![state, session_id],
            )
            .map_err(|e| format!("finish running input: {e}"))?;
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
        if session.owner != "external" {
            return Ok(Vec::new());
        }
        let pending = self.pending_requests(session_id)?;
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("start external disconnect transaction: {e}"))?;
        let now = now_string();
        for request in &pending {
            tx.execute(
                "UPDATE agent_requests
                 SET state = 'cancelled', decision = 'cancelled', resolved_at = ?1
                 WHERE id = ?2 AND state = 'pending'",
                params![now, request.id],
            )
            .map_err(|e| format!("cancel request on disconnect: {e}"))?;
        }
        tx.execute(
            "UPDATE agent_inputs SET state = 'failed'
             WHERE session_id = ?1 AND state IN ('running', 'queued')",
            params![session_id],
        )
        .map_err(|e| format!("fail inputs on disconnect: {e}"))?;
        let mut events = Vec::new();
        for request in &pending {
            events.push(append_event_on(
                &tx,
                session_id,
                "approval_resolved",
                json!({"request_id": request.id, "decision": "cancelled"}),
            )?);
        }
        if let Some(turn_id) = session.active_turn_id.as_deref() {
            events.push(append_event_on(
                &tx,
                session_id,
                "turn_failed",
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
        input_state: &str,
        assistant_text: Option<&str>,
        terminal_kind: &str,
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
                "assistant_message",
                json!({"turn_id": turn_id, "text": text}),
            )?);
        }
        events.push(append_event_on(
            &tx,
            session_id,
            terminal_kind,
            terminal_data,
        )?);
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
        let now = now_string();
        let changed = tx
            .execute(
                "UPDATE agent_requests
                 SET state = 'cancelled', decision = 'cancelled', resolved_at = ?1
                 WHERE id = ?2 AND session_id = ?3 AND state = 'pending'",
                params![now, request_id, session_id],
            )
            .map_err(|e| format!("cancel request: {e}"))?;
        if changed == 0 {
            return Ok(None);
        }
        let event = append_event_on(
            &tx,
            session_id,
            "approval_resolved",
            json!({"request_id": request_id, "decision": "cancelled"}),
        )?;
        tx.commit()
            .map_err(|e| format!("commit request cancellation: {e}"))?;
        Ok(Some(event))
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
        let event = append_event_on(
            &tx,
            &request.session_id,
            "approval_requested",
            json!({"request": request}),
        )?;
        tx.commit()
            .map_err(|e| format!("commit request creation: {e}"))?;
        Ok(event)
    }

    pub fn resolve_request_with_event(
        &mut self,
        session_id: &str,
        request_id: &str,
        decision: &str,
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
                "approval_resolved",
                json!({
                    "request_id": request.id,
                    "decision": decision,
                    "resolved_by": resolved_by,
                }),
            )?),
            _ => None,
        };
        tx.commit()
            .map_err(|e| format!("commit request resolution: {e}"))?;
        Ok((outcome, event))
    }

    pub fn prompt_result_from_input(input: &InputRecord) -> SessionPromptResult {
        let status = PromptStatus::parse(&input.admission_status).unwrap_or(PromptStatus::Queued);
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

fn append_event_on(
    conn: &Connection,
    session_id: &str,
    kind: &str,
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
        params![session_id, seq, kind, data_str, now],
    )
    .map_err(|e| format!("append event: {e}"))?;
    conn.execute(
        "UPDATE agent_sessions SET updated_at = ?1 WHERE id = ?2",
        params![now, session_id],
    )
    .map_err(|e| format!("update session timestamp: {e}"))?;
    Ok(AgentEvent {
        seq,
        kind: kind.to_string(),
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
    state: &str,
    admission_status: &str,
    admitted_seq: i64,
    turn_id: Option<&str>,
) -> Result<InputRecord, String> {
    let now = now_string();
    conn.execute(
        "INSERT INTO agent_inputs
         (session_id, client_input_id, text, state, admission_status, admitted_seq,
          turn_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            session_id,
            client_input_id,
            text,
            state,
            admission_status,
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
        state: state.to_string(),
        admission_status: admission_status.to_string(),
        admitted_seq,
        turn_id: turn_id.map(str::to_string),
        created_at: now,
    })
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

fn mark_input_running_on(conn: &Connection, row_id: i64, turn_id: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE agent_inputs SET state = 'running', turn_id = ?1 WHERE id = ?2",
        params![turn_id, row_id],
    )
    .map_err(|e| format!("mark input running: {e}"))?;
    Ok(())
}

fn finish_input_on(conn: &Connection, row_id: i64, state: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE agent_inputs SET state = ?1 WHERE id = ?2",
        params![state, row_id],
    )
    .map_err(|e| format!("finish input: {e}"))?;
    Ok(())
}

fn insert_request_on(conn: &Connection, request: &RequestInfo) -> Result<(), String> {
    let payload =
        serde_json::to_string(&request.payload).map_err(|e| format!("encode request: {e}"))?;
    conn.execute(
        "INSERT INTO agent_requests
         (id, session_id, turn_id, kind, payload, state, decision, resolved_by,
          resolved_at, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            request.id,
            request.session_id,
            request.turn_id,
            request.kind,
            payload,
            request.state,
            request.decision,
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
        "SELECT id, session_id, turn_id, kind, payload, state, decision, resolved_by,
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
    decision: &str,
    resolved_by: &str,
) -> Result<ResolveRequestOutcome, String> {
    let now = now_string();
    let changed = conn
        .execute(
            "UPDATE agent_requests
             SET state = 'resolved', decision = ?1, resolved_by = ?2, resolved_at = ?3
             WHERE id = ?4 AND session_id = ?5 AND state = 'pending'",
            params![decision, resolved_by, now, request_id, session_id],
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

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionInfo> {
    Ok(SessionInfo {
        id: row.get(0)?,
        created_at: row.get(1)?,
        updated_at: row.get(2)?,
        cwd: row.get(3)?,
        model: row.get(4)?,
        api_base: row.get(5)?,
        active_turn_id: row.get(6)?,
        owner: row.get(7)?,
    })
}

fn row_to_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentEvent> {
    let data: String = row.get(2)?;
    Ok(AgentEvent {
        seq: row.get(0)?,
        kind: row.get(1)?,
        data: serde_json::from_str(&data).unwrap_or(Value::Null),
        created_at: row.get(3)?,
    })
}

fn row_to_input(row: &rusqlite::Row<'_>) -> rusqlite::Result<InputRecord> {
    Ok(InputRecord {
        row_id: row.get(0)?,
        session_id: row.get(1)?,
        client_input_id: row.get(2)?,
        text: row.get(3)?,
        state: row.get(4)?,
        admission_status: row.get(5)?,
        admitted_seq: row.get(6)?,
        turn_id: row.get(7)?,
        created_at: row.get(8)?,
    })
}

fn row_to_request(row: &rusqlite::Row<'_>) -> rusqlite::Result<RequestInfo> {
    let payload: String = row.get(4)?;
    Ok(RequestInfo {
        id: row.get(0)?,
        session_id: row.get(1)?,
        turn_id: row.get(2)?,
        kind: row.get(3)?,
        payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
        state: row.get(5)?,
        decision: row.get(6)?,
        resolved_by: row.get(7)?,
        resolved_at: row.get(8)?,
        created_at: row.get(9)?,
    })
}
