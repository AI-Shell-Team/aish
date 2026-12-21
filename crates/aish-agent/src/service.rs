use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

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
    InitializeResult, PromptStatus, RequestInfo, RpcError, RpcMessage, SessionCreateParams,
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
    active_turns: HashMap<String, ActiveTurn>,
    pending_waits: HashMap<String, oneshot::Sender<ApprovalDecision>>,
    next_connection_id: u64,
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
                active_turns: HashMap::new(),
                pending_waits: HashMap::new(),
                next_connection_id: 1,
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
                let model = params.model.unwrap_or_else(|| self.executor.model_name());
                let session = inner
                    .store
                    .create_session(&params.cwd, &model, None)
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
                    if existing.owner != "external" {
                        return Err(RpcError::conflict(format!(
                            "session {} is daemon-managed",
                            existing.id
                        )));
                    }
                    existing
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
                match params.kind.as_str() {
                    "approval_requested" => {
                        if let Some(request_id) =
                            params.data.get("request_id").and_then(Value::as_str)
                        {
                            let already = inner
                                .store
                                .get_request(request_id)
                                .map_err(RpcError::internal)?
                                .is_some();
                            if !already {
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
                            }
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
                let event = inner
                    .store
                    .append_event(&params.session_id, &params.kind, params.data)
                    .map_err(RpcError::internal)?;
                match params.kind.as_str() {
                    "turn_started" => {
                        if let Some(turn_id) = event.data.get("turn_id").and_then(Value::as_str) {
                            let _ = inner
                                .store
                                .set_active_turn(&params.session_id, Some(turn_id));
                        }
                    }
                    "turn_completed" | "turn_failed" | "turn_cancelled" => {
                        let _ = inner.store.set_active_turn(&params.session_id, None);
                    }
                    _ => {}
                }
                send_response(inner, conn_id, Some(id), Ok(event.clone()));
                broadcast_event(inner, &params.session_id, &event);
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
                let active = inner
                    .active_turns
                    .get(&params.session_id)
                    .ok_or_else(|| RpcError::conflict("no active turn to interrupt"))?;
                if !params.turn_id.is_empty() && params.turn_id != active.turn_id {
                    return Err(RpcError::conflict(format!(
                        "expected active turn {} but found {}",
                        params.turn_id, active.turn_id
                    )));
                }
                let turn_id = active.turn_id.clone();
                active.cancel.cancel();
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
                if session.owner != "daemon" {
                    return Err(RpcError::conflict(format!(
                        "session {} is owned by an interactive shell; answer its approval prompt in that shell",
                        session.id
                    )));
                }
                let decision = params.decision.as_str();
                let resolved_by = format!("connection-{conn_id}");
                let outcome = inner
                    .store
                    .resolve_request(
                        &params.session_id,
                        &params.request_id,
                        decision,
                        &resolved_by,
                    )
                    .map_err(RpcError::internal)?;
                let request = match outcome {
                    ResolveRequestOutcome::Resolved(request) => request,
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
                let event = inner
                    .store
                    .append_event(
                        &params.session_id,
                        "approval_resolved",
                        json!({
                            "request_id": request.id,
                            "decision": decision,
                            "resolved_by": resolved_by,
                        }),
                    )
                    .map_err(RpcError::internal)?;
                let response = ApprovalReplyResult {
                    request_id: request.id.clone(),
                    state: "resolved".into(),
                    decision: decision.to_string(),
                };
                send_response(inner, conn_id, Some(id), Ok(response));
                broadcast_event(inner, &params.session_id, &event);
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
        if session.owner != "daemon" {
            return Err(RpcError::conflict(format!(
                "session {} is owned by an interactive shell; the daemon cannot drive it",
                session.id
            )));
        }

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
            .map(|turn| turn.turn_id.clone());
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
            let turn_id = Uuid::new_v4().to_string();
            let cancel = Arc::new(CancelFlag::new());
            let user_event = inner
                .store
                .append_event(
                    &params.session_id,
                    "user_message",
                    json!({
                        "input_id": params.input_id,
                        "text": params.text,
                        "turn_id": turn_id,
                    }),
                )
                .map_err(RpcError::internal)?;
            let turn_event = inner
                .store
                .append_event(
                    &params.session_id,
                    "turn_started",
                    json!({"turn_id": turn_id, "input_id": params.input_id}),
                )
                .map_err(RpcError::internal)?;
            let input = inner
                .store
                .insert_input(
                    &params.session_id,
                    &params.input_id,
                    &params.text,
                    "running",
                    PromptStatus::Started.as_str(),
                    user_event.seq,
                    Some(&turn_id),
                )
                .map_err(RpcError::internal)?;
            inner
                .store
                .set_active_turn(&params.session_id, Some(&turn_id))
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

        let queue_event = inner
            .store
            .append_event(
                &params.session_id,
                "input_queued",
                json!({"input_id": params.input_id, "text": params.text}),
            )
            .map_err(RpcError::internal)?;
        inner
            .store
            .insert_input(
                &params.session_id,
                &params.input_id,
                &params.text,
                "queued",
                PromptStatus::Queued.as_str(),
                queue_event.seq,
                None,
            )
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
        let next = {
            let mut inner = self.inner.lock().await;
            let active_matches = inner
                .active_turns
                .get(session_id)
                .is_some_and(|turn| turn.turn_id == turn_id);
            if !active_matches {
                return;
            }
            inner.active_turns.remove(session_id);
            let _ = inner.store.set_active_turn(session_id, None);

            let events = match result {
                Ok(outcome) => {
                    let _ = inner.store.finish_input(input_row_id, "done");
                    let assistant = inner
                        .store
                        .append_event(
                            session_id,
                            "assistant_message",
                            json!({"turn_id": turn_id, "text": outcome.text}),
                        )
                        .ok();
                    let completed = inner
                        .store
                        .append_event(session_id, "turn_completed", json!({"turn_id": turn_id}))
                        .ok();
                    vec![assistant, completed]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                }
                Err(failure) if failure.cancelled => {
                    let _ = inner.store.finish_input(input_row_id, "cancelled");
                    inner
                        .store
                        .append_event(session_id, "turn_cancelled", json!({"turn_id": turn_id}))
                        .ok()
                        .into_iter()
                        .collect()
                }
                Err(failure) => {
                    let _ = inner.store.finish_input(input_row_id, "failed");
                    inner
                        .store
                        .append_event(
                            session_id,
                            "turn_failed",
                            json!({"turn_id": turn_id, "error": failure.message}),
                        )
                        .ok()
                        .into_iter()
                        .collect()
                }
            };
            for event in &events {
                broadcast_event(&inner, session_id, event);
            }

            if let Some(queued) = inner.store.next_queued_input(session_id).ok().flatten() {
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
            }
        };
        if let Some(start) = next {
            self.spawn_turn(start);
        }
    }

    async fn emit_delta(&self, session_id: &str, turn_id: &str, delta: &str, accumulated: &str) {
        let mut inner = self.inner.lock().await;
        let active_matches = inner
            .active_turns
            .get(session_id)
            .is_some_and(|turn| turn.turn_id == turn_id);
        if !active_matches {
            return;
        }
        if let Ok(event) = inner.store.append_event(
            session_id,
            "assistant_delta",
            json!({
                "turn_id": turn_id,
                "delta": delta,
                "accumulated": accumulated,
            }),
        ) {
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
            inner
                .store
                .insert_request(&info)
                .map_err(TurnFailure::failed)?;
            let event = inner
                .store
                .append_event(session_id, "approval_requested", json!({"request": info}))
                .map_err(TurnFailure::failed)?;
            let (tx, rx) = oneshot::channel();
            inner.pending_waits.insert(request_id.clone(), tx);
            broadcast_event(&inner, session_id, &event);
            (request_id, rx)
        };

        tokio::select! {
            decision = &mut rx => {
                decision.map_err(|_| TurnFailure::failed("approval waiter closed"))
            }
            _ = cancel.cancelled() => {
                let mut inner = self.inner.lock().await;
                inner.pending_waits.remove(&request_id);
                if let Ok(Some(_)) = inner.store.cancel_request(session_id, &request_id) {
                    if let Ok(event) = inner.store.append_event(
                        session_id,
                        "approval_resolved",
                        json!({"request_id": request_id, "decision": "cancelled"}),
                    ) {
                        broadcast_event(&inner, session_id, &event);
                    }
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
    inner
        .store
        .mark_input_running(queued.row_id, &turn_id)
        .ok()?;
    let user_event = inner
        .store
        .append_event(
            session_id,
            "user_message",
            json!({
                "input_id": queued.client_input_id,
                "text": queued.text,
                "turn_id": turn_id,
            }),
        )
        .ok()?;
    let turn_event = inner
        .store
        .append_event(
            session_id,
            "turn_started",
            json!({"turn_id": turn_id, "input_id": queued.client_input_id}),
        )
        .ok()?;
    inner
        .store
        .set_active_turn(session_id, Some(&turn_id))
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
