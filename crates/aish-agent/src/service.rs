use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Mutex};
use uuid::Uuid;

use crate::executor::{
    ApprovalRequest, CancelFlag, TurnContext, TurnExecutor, TurnFailure, TurnOutcome, TurnSink,
};
use crate::protocol::{
    AgentEvent, ApprovalDecision, ApprovalReplyParams, ApprovalReplyResult, InitializeParams,
    InitializeResult, OwnerApprovalNotification, OwnerInterruptNotification,
    OwnerPromptNotification, PromptStatus, RequestInfo, RpcError, RpcMessage, SessionCreateParams,
    SessionDeleteExternalParams, SessionEventNotification, SessionInterruptParams,
    SessionInterruptResult, SessionListResult, SessionPromptParams, SessionPromptResult,
    SessionPublishEventParams, SessionRegisterParams, SessionResumeParams, SessionResumeResult,
    ERR_INVALID_PARAMS, ERR_METHOD_NOT_FOUND, ERR_UNAUTHORIZED, PROTOCOL_VERSION, SERVER_VERSION,
};
use crate::store::{AgentStore, InputRecord, ResolveRequestOutcome};

struct ActiveTurn {
    turn_id: String,
    cancel: Arc<CancelFlag>,
}

struct Inner {
    store: AgentStore,
    connections: HashMap<u64, mpsc::UnboundedSender<RpcMessage>>,
    initialized: HashSet<u64>,
    subscriptions: HashMap<String, HashSet<u64>>,
    owner_connections: HashMap<String, u64>,
    active_turns: HashMap<String, ActiveTurn>,
    pending_waits: HashMap<String, oneshot::Sender<ApprovalDecision>>,
    next_connection_id: u64,
    shutting_down: bool,
}

struct TurnStart {
    session_id: String,
    turn_id: String,
    input_row_id: i64,
    input_id: String,
    user_text: String,
    cwd: PathBuf,
    history: Vec<aish_llm::ChatMessage>,
    cancel: Arc<CancelFlag>,
}

pub struct AgentService {
    inner: Mutex<Inner>,
    executor: Arc<dyn TurnExecutor>,
}

impl AgentService {
    pub fn new(store: AgentStore, executor: Arc<dyn TurnExecutor>) -> Self {
        Self {
            inner: Mutex::new(Inner {
                store,
                connections: HashMap::new(),
                initialized: HashSet::new(),
                subscriptions: HashMap::new(),
                owner_connections: HashMap::new(),
                active_turns: HashMap::new(),
                pending_waits: HashMap::new(),
                next_connection_id: 1,
                shutting_down: false,
            }),
            executor,
        }
    }

    pub async fn register_connection(&self, tx: mpsc::UnboundedSender<RpcMessage>) -> u64 {
        let mut inner = self.inner.lock().await;
        let id = inner.next_connection_id;
        inner.next_connection_id += 1;
        inner.connections.insert(id, tx);
        id
    }

    pub async fn shutdown(&self) {
        {
            let mut inner = self.inner.lock().await;
            inner.shutting_down = true;
            // Keep active entries so finish_turn can still observe them after
            // cancellation and persist their terminal events.
            for turn in inner.active_turns.values() {
                turn.cancel.cancel();
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let empty = {
                let inner = self.inner.lock().await;
                inner.active_turns.is_empty()
            };
            if empty || Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut inner = self.inner.lock().await;
        inner.connections.clear();
        inner.subscriptions.clear();
    }

    pub async fn unregister_connection(&self, conn_id: u64) {
        let mut inner = self.inner.lock().await;
        inner.connections.remove(&conn_id);
        inner.initialized.remove(&conn_id);
        let mut empty = Vec::new();
        for (session_id, subscribers) in inner.subscriptions.iter_mut() {
            subscribers.remove(&conn_id);
            if subscribers.is_empty() {
                empty.push(session_id.clone());
            }
        }
        for session_id in empty {
            inner.subscriptions.remove(&session_id);
        }
        let owned: Vec<String> = inner
            .owner_connections
            .iter()
            .filter(|(_, owner)| **owner == conn_id)
            .map(|(session_id, _)| session_id.clone())
            .collect();
        for session_id in owned {
            inner.owner_connections.remove(&session_id);
            inner.active_turns.remove(&session_id);
            if let Ok(events) = inner.store.fail_external_disconnect(&session_id) {
                for event in &events {
                    broadcast_event(&inner, &session_id, event);
                }
            }
        }
    }

    pub async fn handle_message(self: &Arc<Self>, conn_id: u64, message: RpcMessage) {
        let Some(method) = message.method.clone() else {
            return;
        };
        let Some(request_id) = message.id.clone() else {
            return;
        };
        let params = message.params.unwrap_or(Value::Null);
        let spawned = {
            let mut inner = self.inner.lock().await;
            match self.dispatch_locked(&mut inner, conn_id, request_id.clone(), &method, params) {
                Ok(spawn) => spawn,
                Err(error) => {
                    send_error(&inner, conn_id, request_id, error);
                    None
                }
            }
        };
        if let Some(start) = spawned {
            self.spawn_turn(start);
        }
    }

    fn dispatch_locked(
        &self,
        inner: &mut Inner,
        conn_id: u64,
        id: String,
        method: &str,
        params: Value,
    ) -> Result<Option<TurnStart>, RpcError> {
        if method == "initialize" {
            let params: InitializeParams = parse_params(params)?;
            inner.initialized.insert(conn_id);
            let result = InitializeResult {
                protocol_version: PROTOCOL_VERSION,
                server_version: SERVER_VERSION.to_string(),
                capabilities: vec![
                    "sessions".into(),
                    "events".into(),
                    "approvals".into(),
                    "resume_after_seq".into(),
                    "idempotent_inputs".into(),
                ],
            };
            let _ = params;
            send_response(inner, conn_id, Some(id), Ok(result));
            return Ok(None);
        }
        if !inner.initialized.contains(&conn_id) {
            return Err(RpcError::new(ERR_UNAUTHORIZED, "initialize required"));
        }
        match method {
            "session/create" => {
                let params: SessionCreateParams = parse_params(params)?;
                if params.cwd.trim().is_empty() {
                    return Err(RpcError::invalid_params("cwd must not be empty"));
                }
                let executor_model = self.executor.model_name();
                if let Some(model) = params.model.as_deref() {
                    if model != executor_model {
                        return Err(RpcError::invalid_params(format!(
                            "explicit model '{model}' is not supported; daemon uses configured model '{executor_model}'"
                        )));
                    }
                }
                let session = inner
                    .store
                    .create_session(&params.cwd, &executor_model, None)
                    .map_err(RpcError::internal)?;
                send_response(inner, conn_id, Some(id), Ok(session));
                Ok(None)
            }
            "session/register" => {
                let params: SessionRegisterParams = parse_params(params)?;
                if params.cwd.trim().is_empty() {
                    return Err(RpcError::invalid_params("cwd must not be empty"));
                }
                let session = if let Some(existing) = params
                    .session_id
                    .as_deref()
                    .map(|id| inner.store.get_session(id))
                    .transpose()
                    .map_err(RpcError::internal)?
                    .flatten()
                {
                    if existing.owner == "daemon" {
                        let active = existing.active_turn_id.is_some()
                            || inner.active_turns.contains_key(&existing.id);
                        if active {
                            return Err(RpcError::conflict(format!(
                                "session {} has an active turn and cannot be claimed by a shell",
                                existing.id
                            )));
                        }
                        inner
                            .store
                            .set_session_owner(&existing.id, "external")
                            .map_err(RpcError::internal)?;
                        let mut claimed = existing;
                        claimed.owner = "external".into();
                        claimed
                    } else {
                        existing
                    }
                } else {
                    inner
                        .store
                        .register_external_session(
                            params.session_id.as_deref(),
                            &params.cwd,
                            &params.model,
                            params.api_base.as_deref(),
                        )
                        .map_err(RpcError::internal)?
                };
                inner.owner_connections.insert(session.id.clone(), conn_id);
                send_response(inner, conn_id, Some(id), Ok(session));
                Ok(None)
            }
            "session/publish_event" => {
                let params: SessionPublishEventParams = parse_params(params)?;
                if !allowed_external_event(&params.kind) {
                    return Err(RpcError::invalid_params(format!(
                        "unsupported external event kind: {}",
                        params.kind
                    )));
                }
                let session = inner
                    .store
                    .get_session(&params.session_id)
                    .map_err(RpcError::internal)?
                    .ok_or_else(|| {
                        RpcError::new(
                            ERR_INVALID_PARAMS,
                            format!("session not found: {}", params.session_id),
                        )
                    })?;
                if session.owner != "external" {
                    return Err(RpcError::conflict(format!(
                        "session {} is daemon-managed",
                        session.id
                    )));
                }
                let mut normalized_request = None;
                match params.kind.as_str() {
                    "approval_requested" => {
                        if let Some(request_id) =
                            params.data.get("request_id").and_then(Value::as_str)
                        {
                            let existing = inner
                                .store
                                .get_request(request_id)
                                .map_err(RpcError::internal)?;
                            let request = match existing {
                                Some(request) => {
                                    if request.session_id != params.session_id {
                                        return Err(RpcError::conflict(format!(
                                            "request {} belongs to another session",
                                            request.id
                                        )));
                                    }
                                    request
                                }
                                None => {
                                    let turn_id = params
                                        .data
                                        .get("turn_id")
                                        .and_then(Value::as_str)
                                        .or(session.active_turn_id.as_deref())
                                        .unwrap_or_default()
                                        .to_string();
                                    let kind = params
                                        .data
                                        .get("kind")
                                        .and_then(Value::as_str)
                                        .unwrap_or("tool")
                                        .to_string();
                                    let payload = params
                                        .data
                                        .get("payload")
                                        .cloned()
                                        .unwrap_or_else(|| params.data.clone());
                                    let request = RequestInfo {
                                        id: request_id.to_string(),
                                        session_id: params.session_id.clone(),
                                        turn_id,
                                        kind,
                                        payload,
                                        state: "pending".into(),
                                        decision: None,
                                        resolved_by: None,
                                        resolved_at: None,
                                        created_at: Utc::now().to_rfc3339(),
                                    };
                                    inner
                                        .store
                                        .insert_request(&request)
                                        .map_err(RpcError::internal)?;
                                    request
                                }
                            };
                            normalized_request = Some(request);
                        }
                    }
                    "approval_resolved" => {
                        if let Some(request_id) =
                            params.data.get("request_id").and_then(Value::as_str)
                        {
                            let decision = params
                                .data
                                .get("decision")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown");
                            let _ = inner.store.resolve_request(
                                &params.session_id,
                                request_id,
                                decision,
                                "external-shell",
                            );
                        }
                    }
                    _ => {}
                }
                let event_data = match normalized_request {
                    Some(request) => json!({"request": request}),
                    None => params.data,
                };
                let event = inner
                    .store
                    .append_event(&params.session_id, &params.kind, event_data)
                    .map_err(RpcError::internal)?;
                let terminal_state = match params.kind.as_str() {
                    "turn_started" => {
                        if let Some(turn_id) = event.data.get("turn_id").and_then(Value::as_str) {
                            let _ = inner
                                .store
                                .set_active_turn(&params.session_id, Some(turn_id));
                        }
                        None
                    }
                    "turn_completed" | "turn_failed" | "turn_cancelled" => {
                        let state = match params.kind.as_str() {
                            "turn_completed" => "done",
                            "turn_cancelled" => "cancelled",
                            _ => "failed",
                        };
                        let _ = inner.store.finish_running_input(&params.session_id, state);
                        let _ = inner.store.set_active_turn(&params.session_id, None);
                        inner.active_turns.remove(&params.session_id);
                        Some(state)
                    }
                    _ => None,
                };
                send_response(inner, conn_id, Some(id), Ok(event.clone()));
                broadcast_event(inner, &params.session_id, &event);
                if terminal_state.is_some() {
                    return promote_queued_input(inner, &params.session_id);
                }
                Ok(None)
            }
            "session/delete_external" => {
                let params: SessionDeleteExternalParams = parse_params(params)?;
                let Some(session) = inner
                    .store
                    .get_session(&params.session_id)
                    .map_err(RpcError::internal)?
                else {
                    send_response(inner, conn_id, Some(id), Ok(false));
                    return Ok(None);
                };
                if session.owner != "external" {
                    return Err(RpcError::conflict(format!(
                        "session {} is daemon-managed",
                        session.id
                    )));
                }
                let removed = inner
                    .store
                    .delete_external_session(&params.session_id)
                    .map_err(RpcError::internal)?;
                if removed {
                    inner.subscriptions.remove(&params.session_id);
                }
                send_response(inner, conn_id, Some(id), Ok(removed));
                Ok(None)
            }
            "session/list" => {
                let sessions = inner.store.list_sessions().map_err(RpcError::internal)?;
                send_response(inner, conn_id, Some(id), Ok(SessionListResult { sessions }));
                Ok(None)
            }
            "session/resume" => {
                let params: SessionResumeParams = parse_params(params)?;
                let session = inner
                    .store
                    .get_session(&params.session_id)
                    .map_err(RpcError::internal)?
                    .ok_or_else(|| {
                        RpcError::new(
                            ERR_INVALID_PARAMS,
                            format!("session not found: {}", params.session_id),
                        )
                    })?;
                let events = inner
                    .store
                    .events_after(&params.session_id, params.after_seq)
                    .map_err(RpcError::internal)?;
                let pending_requests = inner
                    .store
                    .pending_requests(&params.session_id)
                    .map_err(RpcError::internal)?;
                let last_seq = inner
                    .store
                    .last_seq(&params.session_id)
                    .map_err(RpcError::internal)?;
                inner
                    .subscriptions
                    .entry(params.session_id.clone())
                    .or_default()
                    .insert(conn_id);
                let active_turn_id = session.active_turn_id.clone();
                let result = SessionResumeResult {
                    session,
                    events,
                    pending_requests,
                    active_turn_id,
                    last_seq,
                };
                send_response(inner, conn_id, Some(id), Ok(result));
                Ok(None)
            }
            "session/prompt" => self.handle_prompt_locked(inner, conn_id, id, params),
            "session/interrupt" => {
                let params: SessionInterruptParams = parse_params(params)?;
                let session = inner
                    .store
                    .get_session(&params.session_id)
                    .map_err(RpcError::internal)?
                    .ok_or_else(|| {
                        RpcError::new(
                            ERR_INVALID_PARAMS,
                            format!("session not found: {}", params.session_id),
                        )
                    })?;
                let active_turn_id = inner
                    .active_turns
                    .get(&params.session_id)
                    .map(|turn| turn.turn_id.clone())
                    .or_else(|| session.active_turn_id.clone())
                    .ok_or_else(|| RpcError::conflict("no active turn to interrupt"))?;
                if !params.turn_id.is_empty() && params.turn_id != active_turn_id {
                    return Err(RpcError::conflict(format!(
                        "expected active turn {} but found {}",
                        params.turn_id, active_turn_id
                    )));
                }
                let turn_id = active_turn_id;
                if session.owner == "external" {
                    let sent = send_owner_notification(
                        inner,
                        &params.session_id,
                        RpcMessage::notification(
                            "session/owner_interrupt",
                            OwnerInterruptNotification {
                                session_id: params.session_id.clone(),
                                turn_id: turn_id.clone(),
                            },
                        ),
                    );
                    if !sent {
                        return Err(RpcError::conflict(
                            "session owner is not connected; cannot interrupt its turn",
                        ));
                    }
                } else if let Some(active) = inner.active_turns.get(&params.session_id) {
                    active.cancel.cancel();
                }
                send_response(
                    inner,
                    conn_id,
                    Some(id),
                    Ok(SessionInterruptResult {
                        interrupted: true,
                        turn_id,
                    }),
                );
                Ok(None)
            }
            "approval/reply" => {
                let params: ApprovalReplyParams = parse_params(params)?;
                let session = inner
                    .store
                    .get_session(&params.session_id)
                    .map_err(RpcError::internal)?
                    .ok_or_else(|| {
                        RpcError::new(
                            ERR_INVALID_PARAMS,
                            format!("session not found: {}", params.session_id),
                        )
                    })?;
                let decision = params.decision.as_str();
                let resolved_by = format!("connection-{conn_id}");
                let (outcome, event) = inner
                    .store
                    .resolve_request_with_event(
                        &params.session_id,
                        &params.request_id,
                        decision,
                        &resolved_by,
                    )
                    .map_err(RpcError::internal)?;
                let (request, event) = match outcome {
                    ResolveRequestOutcome::Resolved(request) => (
                        request,
                        event.ok_or_else(|| {
                            RpcError::internal("resolved request is missing its event")
                        })?,
                    ),
                    ResolveRequestOutcome::AlreadyResolved(_) => {
                        return Err(RpcError::conflict(format!(
                            "request already resolved: {}",
                            params.request_id
                        )));
                    }
                    ResolveRequestOutcome::NotFound => {
                        return Err(RpcError::new(
                            ERR_INVALID_PARAMS,
                            format!("request not found: {}", params.request_id),
                        ));
                    }
                };
                let response = ApprovalReplyResult {
                    request_id: request.id.clone(),
                    state: "resolved".into(),
                    decision: decision.to_string(),
                };
                send_response(inner, conn_id, Some(id), Ok(response));
                broadcast_event(inner, &params.session_id, &event);
                if session.owner == "external" {
                    let _ = send_owner_notification(
                        inner,
                        &params.session_id,
                        RpcMessage::notification(
                            "session/owner_approval",
                            OwnerApprovalNotification {
                                session_id: params.session_id.clone(),
                                request_id: params.request_id.clone(),
                                decision: params.decision.as_str().to_string(),
                            },
                        ),
                    );
                }
                if let Some(waiter) = inner.pending_waits.remove(&request.id) {
                    let _ = waiter.send(params.decision);
                }
                Ok(None)
            }
            _ => Err(RpcError::new(
                ERR_METHOD_NOT_FOUND,
                format!("unknown method: {method}"),
            )),
        }
    }

    fn handle_prompt_locked(
        &self,
        inner: &mut Inner,
        conn_id: u64,
        id: String,
        params: Value,
    ) -> Result<Option<TurnStart>, RpcError> {
        let params: SessionPromptParams = parse_params(params)?;
        if params.input_id.trim().is_empty() {
            return Err(RpcError::invalid_params("input_id must not be empty"));
        }
        if params.text.trim().is_empty() {
            return Err(RpcError::invalid_params("text must not be empty"));
        }
        let session = inner
            .store
            .get_session(&params.session_id)
            .map_err(RpcError::internal)?
            .ok_or_else(|| {
                RpcError::new(
                    ERR_INVALID_PARAMS,
                    format!("session not found: {}", params.session_id),
                )
            })?;

        if let Some(existing) = inner
            .store
            .find_input(&params.session_id, &params.input_id)
            .map_err(RpcError::internal)?
        {
            if existing.text != params.text {
                return Err(RpcError::conflict(format!(
                    "input_id {} already admitted with different text",
                    params.input_id
                )));
            }
            let result = AgentStore::prompt_result_from_input(&existing);
            send_response(inner, conn_id, Some(id), Ok(result));
            return Ok(None);
        }

        let active_turn_id = inner
            .active_turns
            .get(&params.session_id)
            .map(|turn| turn.turn_id.clone())
            .or(session.active_turn_id.clone());
        if let Some(expected) = params.expected_turn_id.as_deref() {
            match active_turn_id.as_deref() {
                Some(actual) if actual == expected => {}
                Some(actual) => {
                    return Err(RpcError::conflict(format!(
                        "expected active turn {expected} but found {actual}"
                    )));
                }
                None => {
                    return Err(RpcError::conflict(format!(
                        "expected active turn {expected} but session is idle"
                    )));
                }
            }
        }

        if active_turn_id.is_none() {
            if session.owner == "external" {
                let owner_alive = inner
                    .owner_connections
                    .get(&params.session_id)
                    .is_some_and(|owner| inner.connections.contains_key(owner));
                if owner_alive {
                    let turn_id = Uuid::new_v4().to_string();
                    let cancel = Arc::new(CancelFlag::new());
                    let (user_event, turn_event, input) = inner
                        .store
                        .admit_prompt_atomic(
                            &params.session_id,
                            &params.input_id,
                            &params.text,
                            &turn_id,
                        )
                        .map_err(RpcError::internal)?;
                    let history = build_history(
                        inner
                            .store
                            .messages_before(&params.session_id, user_event.seq)
                            .map_err(RpcError::internal)?,
                    );
                    let response = SessionPromptResult {
                        input_id: params.input_id.clone(),
                        admitted_seq: user_event.seq,
                        message_seq: Some(user_event.seq),
                        turn_id: Some(turn_id.clone()),
                        status: PromptStatus::Started,
                    };
                    inner.active_turns.insert(
                        params.session_id.clone(),
                        ActiveTurn {
                            turn_id: turn_id.clone(),
                            cancel: Arc::clone(&cancel),
                        },
                    );
                    send_response(inner, conn_id, Some(id), Ok(response));
                    broadcast_event(inner, &params.session_id, &user_event);
                    broadcast_event(inner, &params.session_id, &turn_event);
                    let delivered = send_owner_notification(
                        inner,
                        &params.session_id,
                        RpcMessage::notification(
                            "session/owner_prompt",
                            OwnerPromptNotification {
                                session_id: params.session_id.clone(),
                                turn_id: turn_id.clone(),
                                input_id: params.input_id.clone(),
                                text: params.text.clone(),
                            },
                        ),
                    );
                    if delivered {
                        return Ok(None);
                    }
                    inner.owner_connections.remove(&params.session_id);
                    inner
                        .store
                        .set_session_owner(&params.session_id, "daemon")
                        .map_err(RpcError::internal)?;
                    return Ok(Some(TurnStart {
                        session_id: params.session_id,
                        turn_id,
                        input_row_id: input.row_id,
                        input_id: params.input_id,
                        user_text: params.text,
                        cwd: PathBuf::from(session.cwd),
                        history,
                        cancel,
                    }));
                }
                // The interactive shell is gone: the daemon takes the session
                // over so another client can keep the conversation going.
                inner
                    .store
                    .set_session_owner(&params.session_id, "daemon")
                    .map_err(RpcError::internal)?;
            }

            let turn_id = Uuid::new_v4().to_string();
            let cancel = Arc::new(CancelFlag::new());
            let (user_event, turn_event, input) = inner
                .store
                .admit_prompt_atomic(&params.session_id, &params.input_id, &params.text, &turn_id)
                .map_err(RpcError::internal)?;
            let history = build_history(
                inner
                    .store
                    .messages_before(&params.session_id, user_event.seq)
                    .map_err(RpcError::internal)?,
            );
            let response = SessionPromptResult {
                input_id: params.input_id.clone(),
                admitted_seq: user_event.seq,
                message_seq: Some(user_event.seq),
                turn_id: Some(turn_id.clone()),
                status: PromptStatus::Started,
            };
            inner.active_turns.insert(
                params.session_id.clone(),
                ActiveTurn {
                    turn_id: turn_id.clone(),
                    cancel: Arc::clone(&cancel),
                },
            );
            send_response(inner, conn_id, Some(id), Ok(response));
            broadcast_event(inner, &params.session_id, &user_event);
            broadcast_event(inner, &params.session_id, &turn_event);
            return Ok(Some(TurnStart {
                session_id: params.session_id,
                turn_id,
                input_row_id: input.row_id,
                input_id: params.input_id,
                user_text: params.text,
                cwd: PathBuf::from(session.cwd),
                history,
                cancel,
            }));
        }

        let (queue_event, _input) = inner
            .store
            .queue_input_atomic(&params.session_id, &params.input_id, &params.text)
            .map_err(RpcError::internal)?;
        let response = SessionPromptResult {
            input_id: params.input_id,
            admitted_seq: queue_event.seq,
            message_seq: None,
            turn_id: None,
            status: PromptStatus::Queued,
        };
        send_response(inner, conn_id, Some(id), Ok(response));
        broadcast_event(inner, &params.session_id, &queue_event);
        Ok(None)
    }

    fn spawn_turn(self: &Arc<Self>, start: TurnStart) {
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let sink = Arc::new(ServiceTurnSink {
                service: Arc::clone(&service),
                session_id: start.session_id.clone(),
                turn_id: start.turn_id.clone(),
                cancel: Arc::clone(&start.cancel),
            });
            let ctx = TurnContext {
                session_id: start.session_id.clone(),
                turn_id: start.turn_id.clone(),
                input_id: start.input_id.clone(),
                user_text: start.user_text,
                cwd: start.cwd,
                history: start.history,
                sink,
                cancel: Arc::clone(&start.cancel),
            };
            let result = service.executor.run(ctx).await;
            service
                .finish_turn(
                    &start.session_id,
                    &start.turn_id,
                    start.input_row_id,
                    result,
                )
                .await;
        });
    }

    async fn finish_turn(
        self: &Arc<Self>,
        session_id: &str,
        turn_id: &str,
        input_row_id: i64,
        result: Result<TurnOutcome, TurnFailure>,
    ) {
        let (input_state, assistant_text, terminal_kind, terminal_data) = match result {
            Ok(outcome) => (
                "done",
                Some(outcome.text),
                "turn_completed",
                json!({"turn_id": turn_id}),
            ),
            Err(failure) if failure.cancelled => (
                "cancelled",
                None,
                "turn_cancelled",
                json!({"turn_id": turn_id}),
            ),
            Err(failure) => (
                "failed",
                None,
                "turn_failed",
                json!({"turn_id": turn_id, "error": failure.message}),
            ),
        };
        let mut attempt = 0u32;
        let next = loop {
            attempt += 1;
            let outcome = {
                let mut inner = self.inner.lock().await;
                let active_matches = inner
                    .active_turns
                    .get(session_id)
                    .is_some_and(|turn| turn.turn_id == turn_id);
                if !active_matches {
                    return;
                }
                match inner.store.complete_turn_atomic(
                    session_id,
                    turn_id,
                    input_row_id,
                    input_state,
                    assistant_text.as_deref(),
                    terminal_kind,
                    terminal_data.clone(),
                ) {
                    Ok(events) => {
                        inner.active_turns.remove(session_id);
                        for event in &events {
                            broadcast_event(&inner, session_id, event);
                        }
                        let start = if inner.shutting_down {
                            None
                        } else if let Some(queued) =
                            inner.store.next_queued_input(session_id).ok().flatten()
                        {
                            let next_turn_id = Uuid::new_v4().to_string();
                            let cancel = Arc::new(CancelFlag::new());
                            let session_cwd = inner
                                .store
                                .get_session(session_id)
                                .ok()
                                .flatten()
                                .map(|session| PathBuf::from(session.cwd))
                                .unwrap_or_default();
                            start_promoted_turn(
                                &mut inner,
                                session_id,
                                next_turn_id,
                                queued,
                                session_cwd,
                                cancel,
                            )
                        } else {
                            None
                        };
                        Ok(start)
                    }
                    Err(error) => Err(error),
                }
            };
            match outcome {
                Ok(start) => break start,
                Err(error) => {
                    let shutting_down = {
                        let inner = self.inner.lock().await;
                        if inner
                            .active_turns
                            .get(session_id)
                            .is_none_or(|turn| turn.turn_id != turn_id)
                        {
                            return;
                        }
                        inner.shutting_down
                    };
                    if shutting_down {
                        tracing::error!(
                            %error,
                            session_id,
                            turn_id,
                            "failed to persist turn completion during shutdown; leaving state for startup recovery"
                        );
                        return;
                    }
                    let shift = (attempt - 1).min(4);
                    let delay_ms = 100u64.saturating_mul(1u64 << shift).min(2_000);
                    tracing::warn!(
                        %error,
                        session_id,
                        turn_id,
                        attempt,
                        delay_ms,
                        "retrying turn completion persistence"
                    );
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
        };
        if let Some(start) = next {
            self.spawn_turn(start);
        }
    }

    async fn emit_delta(&self, session_id: &str, turn_id: &str, delta: &str, accumulated: &str) {
        self.emit_turn_event(
            session_id,
            turn_id,
            "assistant_delta",
            json!({
                "turn_id": turn_id,
                "delta": delta,
                "accumulated": accumulated,
            }),
        )
        .await;
    }

    async fn emit_tool_started(
        &self,
        session_id: &str,
        turn_id: &str,
        tool: &str,
        args_preview: &str,
    ) {
        self.emit_turn_event(
            session_id,
            turn_id,
            "tool_started",
            json!({
                "turn_id": turn_id,
                "tool": tool,
                "args_preview": args_preview,
            }),
        )
        .await;
    }

    async fn emit_tool_completed(
        &self,
        session_id: &str,
        turn_id: &str,
        tool: &str,
        ok: bool,
        output_preview: &str,
    ) {
        self.emit_turn_event(
            session_id,
            turn_id,
            "tool_completed",
            json!({
                "turn_id": turn_id,
                "tool": tool,
                "ok": ok,
                "output_preview": output_preview,
            }),
        )
        .await;
    }

    async fn emit_turn_event(&self, session_id: &str, turn_id: &str, kind: &str, data: Value) {
        let mut inner = self.inner.lock().await;
        let active_matches = inner
            .active_turns
            .get(session_id)
            .is_some_and(|turn| turn.turn_id == turn_id);
        if !active_matches {
            return;
        }
        if let Ok(event) = inner.store.append_event(session_id, kind, data) {
            broadcast_event(&inner, session_id, &event);
        }
    }

    async fn request_approval(
        &self,
        session_id: &str,
        turn_id: &str,
        request: ApprovalRequest,
        cancel: Arc<CancelFlag>,
    ) -> Result<ApprovalDecision, TurnFailure> {
        let (request_id, mut rx) = {
            let mut inner = self.inner.lock().await;
            let active_matches = inner
                .active_turns
                .get(session_id)
                .is_some_and(|turn| turn.turn_id == turn_id);
            if !active_matches {
                return Err(TurnFailure::failed("turn is no longer active"));
            }
            let request_id = Uuid::new_v4().to_string();
            let info = RequestInfo {
                id: request_id.clone(),
                session_id: session_id.to_string(),
                turn_id: turn_id.to_string(),
                kind: request.kind,
                payload: request.payload,
                state: "pending".into(),
                decision: None,
                resolved_by: None,
                resolved_at: None,
                created_at: Utc::now().to_rfc3339(),
            };
            let event = inner
                .store
                .insert_request_with_event(&info)
                .map_err(TurnFailure::failed)?;
            let (tx, rx) = oneshot::channel();
            inner.pending_waits.insert(request_id.clone(), tx);
            broadcast_event(&inner, session_id, &event);
            (request_id, rx)
        };

        tokio::select! {
            decision = &mut rx => {
                if cancel.is_cancelled() {
                    Err(TurnFailure::cancelled("turn cancelled while waiting for approval"))
                } else {
                    decision.map_err(|_| TurnFailure::failed("approval waiter closed"))
                }
            }
            _ = cancel.cancelled() => {
                let mut inner = self.inner.lock().await;
                inner.pending_waits.remove(&request_id);
                if let Ok(Some(event)) = inner
                    .store
                    .cancel_request_with_event(session_id, &request_id)
                {
                    broadcast_event(&inner, session_id, &event);
                }
                Err(TurnFailure::cancelled("turn cancelled while waiting for approval"))
            }
        }
    }
}

struct ServiceTurnSink {
    service: Arc<AgentService>,
    session_id: String,
    turn_id: String,
    cancel: Arc<CancelFlag>,
}

#[async_trait::async_trait]
impl TurnSink for ServiceTurnSink {
    async fn emit_delta(&self, delta: &str, accumulated: &str) {
        self.service
            .emit_delta(&self.session_id, &self.turn_id, delta, accumulated)
            .await;
    }

    async fn emit_tool_started(&self, tool: &str, args_preview: &str) {
        self.service
            .emit_tool_started(&self.session_id, &self.turn_id, tool, args_preview)
            .await;
    }

    async fn emit_tool_completed(&self, tool: &str, ok: bool, output_preview: &str) {
        self.service
            .emit_tool_completed(&self.session_id, &self.turn_id, tool, ok, output_preview)
            .await;
    }

    async fn request_approval(
        &self,
        request: ApprovalRequest,
    ) -> Result<ApprovalDecision, TurnFailure> {
        self.service
            .request_approval(
                &self.session_id,
                &self.turn_id,
                request,
                Arc::clone(&self.cancel),
            )
            .await
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

fn start_promoted_turn(
    inner: &mut Inner,
    session_id: &str,
    turn_id: String,
    queued: InputRecord,
    cwd: PathBuf,
    cancel: Arc<CancelFlag>,
) -> Option<TurnStart> {
    let (user_event, turn_event) = inner
        .store
        .promote_input_atomic(session_id, &queued, &turn_id)
        .ok()?;
    let history = build_history(
        inner
            .store
            .messages_before(session_id, user_event.seq)
            .ok()?,
    );
    inner.active_turns.insert(
        session_id.to_string(),
        ActiveTurn {
            turn_id: turn_id.clone(),
            cancel: Arc::clone(&cancel),
        },
    );
    broadcast_event(inner, session_id, &user_event);
    broadcast_event(inner, session_id, &turn_event);
    Some(TurnStart {
        session_id: session_id.to_string(),
        turn_id,
        input_row_id: queued.row_id,
        input_id: queued.client_input_id,
        user_text: queued.text,
        cwd,
        history,
        cancel,
    })
}

/// Start the next queued input after a shell-owned turn finishes. When the
/// shell owner is still connected the prompt is forwarded to it; otherwise the
/// session becomes daemon-owned and the returned turn is spawned locally.
fn promote_queued_input(
    inner: &mut Inner,
    session_id: &str,
) -> Result<Option<TurnStart>, RpcError> {
    let Some(queued) = inner
        .store
        .next_queued_input(session_id)
        .map_err(RpcError::internal)?
    else {
        return Ok(None);
    };
    let Some(session) = inner
        .store
        .get_session(session_id)
        .map_err(RpcError::internal)?
    else {
        return Ok(None);
    };
    let turn_id = Uuid::new_v4().to_string();
    let cancel = Arc::new(CancelFlag::new());
    let (user_event, turn_event) = inner
        .store
        .promote_input_atomic(session_id, &queued, &turn_id)
        .map_err(RpcError::internal)?;
    let history = build_history(
        inner
            .store
            .messages_before(session_id, user_event.seq)
            .map_err(RpcError::internal)?,
    );
    inner.active_turns.insert(
        session_id.to_string(),
        ActiveTurn {
            turn_id: turn_id.clone(),
            cancel: Arc::clone(&cancel),
        },
    );
    broadcast_event(inner, session_id, &user_event);
    broadcast_event(inner, session_id, &turn_event);

    if session.owner == "external" {
        let delivered = send_owner_notification(
            inner,
            session_id,
            RpcMessage::notification(
                "session/owner_prompt",
                OwnerPromptNotification {
                    session_id: session_id.to_string(),
                    turn_id: turn_id.clone(),
                    input_id: queued.client_input_id.clone(),
                    text: queued.text.clone(),
                },
            ),
        );
        if delivered {
            return Ok(None);
        }
        inner.owner_connections.remove(session_id);
        inner
            .store
            .set_session_owner(session_id, "daemon")
            .map_err(RpcError::internal)?;
    }

    Ok(Some(TurnStart {
        session_id: session_id.to_string(),
        turn_id,
        input_row_id: queued.row_id,
        input_id: queued.client_input_id,
        user_text: queued.text,
        cwd: PathBuf::from(session.cwd),
        history,
        cancel,
    }))
}

fn send_owner_notification(inner: &Inner, session_id: &str, message: RpcMessage) -> bool {
    let Some(conn_id) = inner.owner_connections.get(session_id) else {
        return false;
    };
    let Some(tx) = inner.connections.get(conn_id) else {
        return false;
    };
    tx.send(message).is_ok()
}

fn build_history(events: Vec<AgentEvent>) -> Vec<aish_llm::ChatMessage> {
    events
        .into_iter()
        .filter_map(|event| {
            let text = event.data.get("text").and_then(Value::as_str)?;
            match event.kind.as_str() {
                "user_message" => Some(aish_llm::ChatMessage::user(text)),
                "assistant_message" => Some(aish_llm::ChatMessage::assistant(text)),
                _ => None,
            }
        })
        .collect()
}

fn broadcast_event(inner: &Inner, session_id: &str, event: &AgentEvent) {
    let Some(subscribers) = inner.subscriptions.get(session_id) else {
        return;
    };
    let message = RpcMessage::notification(
        "session/event",
        SessionEventNotification {
            session_id: session_id.to_string(),
            event: event.clone(),
        },
    );
    for conn_id in subscribers {
        if let Some(tx) = inner.connections.get(conn_id) {
            let _ = tx.send(message.clone());
        }
    }
}

fn send_error(inner: &Inner, conn_id: u64, id: String, error: RpcError) {
    let Some(tx) = inner.connections.get(&conn_id) else {
        return;
    };
    let _ = tx.send(RpcMessage::error(id, error));
}

fn send_response<T: serde::Serialize>(
    inner: &Inner,
    conn_id: u64,
    id: Option<String>,
    result: Result<T, RpcError>,
) {
    let Some(tx) = inner.connections.get(&conn_id) else {
        return;
    };
    let Some(id) = id else {
        return;
    };
    let message = match result {
        Ok(value) => RpcMessage::response(id, value),
        Err(error) => RpcMessage::error(id, error),
    };
    let _ = tx.send(message);
}

fn allowed_external_event(kind: &str) -> bool {
    matches!(
        kind,
        "user_message"
            | "input_queued"
            | "turn_started"
            | "assistant_delta"
            | "assistant_message"
            | "turn_completed"
            | "turn_failed"
            | "turn_cancelled"
            | "tool_started"
            | "tool_completed"
            | "approval_requested"
            | "approval_resolved"
    )
}

fn parse_params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))
}
