use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Mutex};
use uuid::Uuid;

const MAX_STATE_WRITE_ATTEMPTS: u32 = 5;

use crate::control;
use crate::event_map::MappedLlmEvent;
use crate::executor::{
    ApprovalRequest, CancelFlag, InteractionRequest, TurnContext, TurnExecutor, TurnFailure,
    TurnOutcome, TurnSink,
};
use crate::image::validate_images;
use crate::message::{history_from_wire, wire_from_chat};
use crate::protocol::{
    AgentEvent, AgentEventKind, ApprovalDecision, ApprovalReplyParams, ApprovalReplyResult,
    ConfigUpdateParams, InitializeParams, InitializeResult, InputState, InteractionReplyParams,
    InteractionReplyResult, MemoryDeleteParams, OwnerApprovalNotification,
    OwnerInteractionNotification, OwnerInterruptNotification, OwnerPromptNotification,
    PromptStatus, RequestInfo, RequestState, RpcError, RpcMessage, SessionApprovalsClearResult,
    SessionApprovalsParams, SessionApprovalsResult, SessionCancelInputParams,
    SessionCancelInputResult, SessionCreateParams, SessionDeleteParams, SessionEventNotification,
    SessionHistoryParams, SessionHistoryResult, SessionInfo, SessionInputInfo, SessionInputsParams,
    SessionInputsResult, SessionInterruptParams, SessionInterruptResult, SessionListResult,
    SessionOwner, SessionPromptParams, SessionPromptResult, SessionPublishEventParams,
    SessionRegisterParams, SessionResumeParams, SessionResumeResult, SessionUndoParams,
    SessionUndoResult, SessionUpdateParams, ERR_INVALID_PARAMS, ERR_METHOD_NOT_FOUND,
    ERR_UNAUTHORIZED, PROTOCOL_VERSION, REQUEST_KIND_QUESTION, SERVER_VERSION,
};
use crate::store::{AgentStore, ResolveRequestOutcome};

const WAIT_TIMEOUT: Duration = Duration::from_secs(300);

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
    pending_interactions: HashMap<String, oneshot::Sender<Value>>,
    next_connection_id: u64,
    shutting_down: bool,
}

struct TurnStart {
    session_id: String,
    turn_id: String,
    input_row_id: i64,
    input_id: String,
    user_text: String,
    images: Vec<String>,
    cwd: PathBuf,
    model: String,
    api_base: Option<String>,
    history: Vec<aish_llm::ChatMessage>,
    cancel: Arc<CancelFlag>,
}

struct PromotedTurn {
    start: Option<TurnStart>,
    events: Vec<AgentEvent>,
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
                pending_interactions: HashMap::new(),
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
            parse_params::<InitializeParams>(params)?;
            inner.initialized.insert(conn_id);
            let result = InitializeResult {
                protocol_version: PROTOCOL_VERSION,
                server_version: SERVER_VERSION.to_string(),
                capabilities: vec![
                    "sessions".into(),
                    "session_history".into(),
                    "session_update".into(),
                    "events".into(),
                    "reasoning_events".into(),
                    "tool_call_ids".into(),
                    "attachments".into(),
                    "interactions".into(),
                    "approvals".into(),
                    "resume_after_seq".into(),
                    "idempotent_inputs".into(),
                    "control".into(),
                    "config".into(),
                    "policy".into(),
                    "skills".into(),
                    "mcp".into(),
                    "memory".into(),
                ],
            };
            send_response(inner, conn_id, id, result);
            return Ok(None);
        }
        if !inner.initialized.contains(&conn_id) {
            return Err(RpcError::new(ERR_UNAUTHORIZED, "initialize required"));
        }
        match method {
            "config/get" => {
                let config_path = self.executor.config_path();
                let result = control::config_info(config_path.as_deref())?;
                send_response(inner, conn_id, id, result);
                Ok(None)
            }
            "config/update" => {
                let params: ConfigUpdateParams = parse_params(params)?;
                let config_path = self.executor.config_path();
                let result = control::update_config(config_path.as_deref(), params)?;
                send_response(inner, conn_id, id, result);
                Ok(None)
            }
            "skills/list" => {
                send_response(inner, conn_id, id, control::list_skills());
                Ok(None)
            }
            "mcp/list" => {
                let config_path = self.executor.config_path();
                let result = control::list_mcp(config_path.as_deref())?;
                send_response(inner, conn_id, id, result);
                Ok(None)
            }
            "memory/list" => {
                let result = control::list_memory()?;
                send_response(inner, conn_id, id, result);
                Ok(None)
            }
            "policy/get" => {
                let result = control::policy_info()?;
                send_response(inner, conn_id, id, result);
                Ok(None)
            }
            "memory/delete" => {
                let params: MemoryDeleteParams = parse_params(params)?;
                let result = control::delete_memory(params.id)?;
                send_response(inner, conn_id, id, result);
                Ok(None)
            }
            "session/approvals/list" => {
                let params: SessionApprovalsParams = parse_params(params)?;
                require_session(inner, &params.session_id)?;
                let approvals = self.executor.session_approvals(&params.session_id);
                send_response(inner, conn_id, id, SessionApprovalsResult { approvals });
                Ok(None)
            }
            "session/approvals/clear" => {
                let params: SessionApprovalsParams = parse_params(params)?;
                require_session(inner, &params.session_id)?;
                let cleared = self.executor.clear_session_approvals(&params.session_id);
                send_response(inner, conn_id, id, SessionApprovalsClearResult { cleared });
                Ok(None)
            }
            "session/create" => {
                let params: SessionCreateParams = parse_params(params)?;
                if params.cwd.trim().is_empty() {
                    return Err(RpcError::invalid_params("cwd must not be empty"));
                }
                let model = params
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| self.executor.model_name());
                let session = inner
                    .store
                    .create_session(
                        &params.cwd,
                        &model,
                        params.api_base.as_deref(),
                        params.title.as_deref(),
                    )
                    .map_err(RpcError::internal)?;
                send_response(inner, conn_id, id, session);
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
                    if existing.owner == SessionOwner::Daemon {
                        let active = existing.active_turn_id.is_some()
                            || inner.active_turns.contains_key(&existing.id);
                        if active {
                            return Err(RpcError::conflict(format!(
                                "session {} has an active turn and cannot be claimed by a shell",
                                existing.id
                            )));
                        }
                        if let Some(owner) = inner.owner_connections.get(&existing.id) {
                            if *owner != conn_id && inner.connections.contains_key(owner) {
                                return Err(RpcError::conflict(format!(
                                    "session {} is already owned by another connection",
                                    existing.id
                                )));
                            }
                        }
                        inner
                            .store
                            .set_session_owner(&existing.id, SessionOwner::External)
                            .map_err(RpcError::internal)?;
                        let mut claimed = existing;
                        claimed.owner = SessionOwner::External;
                        claimed
                    } else {
                        if let Some(owner) = inner.owner_connections.get(&existing.id) {
                            if *owner != conn_id && inner.connections.contains_key(owner) {
                                return Err(RpcError::conflict(format!(
                                    "session {} is already owned by another live connection",
                                    existing.id
                                )));
                            }
                        }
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
                send_response(inner, conn_id, id, session);
                Ok(None)
            }
            "session/publish_event" => {
                let params: SessionPublishEventParams = parse_params(params)?;
                let session = require_session(inner, &params.session_id)?;
                if session.owner != SessionOwner::External {
                    return Err(RpcError::conflict(format!(
                        "session {} is daemon-managed",
                        session.id
                    )));
                }
                ensure_external_owner(inner, &session, conn_id, "publish events")?;
                let mut normalized_request = None;
                let mut prebuilt_event = None;
                match params.kind {
                    AgentEventKind::ApprovalRequested | AgentEventKind::InteractionRequested => {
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
                                    let kind =
                                        if params.kind == AgentEventKind::InteractionRequested {
                                            REQUEST_KIND_QUESTION.to_string()
                                        } else {
                                            params
                                                .data
                                                .get("kind")
                                                .and_then(Value::as_str)
                                                .unwrap_or("tool")
                                                .to_string()
                                        };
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
                                        state: RequestState::Pending,
                                        decision: None,
                                        response: None,
                                        resolved_by: None,
                                        resolved_at: None,
                                        created_at: Utc::now().to_rfc3339(),
                                    };
                                    prebuilt_event = Some(
                                        inner
                                            .store
                                            .insert_request_with_event(&request)
                                            .map_err(RpcError::internal)?,
                                    );
                                    request
                                }
                            };
                            normalized_request = Some(request);
                        }
                    }
                    AgentEventKind::ApprovalResolved => {
                        if let Some(request_id) =
                            params.data.get("request_id").and_then(Value::as_str)
                        {
                            let decision = params
                                .data
                                .get("decision")
                                .and_then(Value::as_str)
                                .and_then(ApprovalDecision::parse)
                                .ok_or_else(|| {
                                    RpcError::invalid_params(
                                        "approval_resolved requires an approve/deny decision",
                                    )
                                })?;
                            let (outcome, event) = inner
                                .store
                                .resolve_request_with_event_data(
                                    &params.session_id,
                                    request_id,
                                    decision,
                                    "external-shell",
                                    params.data.clone(),
                                )
                                .map_err(RpcError::internal)?;
                            match outcome {
                                ResolveRequestOutcome::Resolved(_) => {
                                    prebuilt_event = event;
                                }
                                ResolveRequestOutcome::AlreadyResolved(_) => {
                                    prebuilt_event = Some(
                                        inner
                                            .store
                                            .append_event(
                                                &params.session_id,
                                                params.kind,
                                                params.data.clone(),
                                            )
                                            .map_err(RpcError::internal)?,
                                    );
                                }
                                ResolveRequestOutcome::NotFound => {
                                    return Err(RpcError::new(
                                        ERR_INVALID_PARAMS,
                                        format!("request not found: {request_id}"),
                                    ));
                                }
                            }
                        }
                    }
                    AgentEventKind::InteractionResolved => {
                        if let Some(request_id) =
                            params.data.get("request_id").and_then(Value::as_str)
                        {
                            let response = params
                                .data
                                .get("response")
                                .cloned()
                                .unwrap_or_else(|| json!({"cancelled": true}));
                            let (outcome, event) = inner
                                .store
                                .resolve_interaction_with_event(
                                    &params.session_id,
                                    request_id,
                                    response,
                                    "external-shell",
                                )
                                .map_err(RpcError::internal)?;
                            match outcome {
                                ResolveRequestOutcome::Resolved(_) => {
                                    prebuilt_event = event;
                                }
                                ResolveRequestOutcome::AlreadyResolved(_) => {
                                    prebuilt_event = Some(
                                        inner
                                            .store
                                            .append_event(
                                                &params.session_id,
                                                params.kind,
                                                params.data.clone(),
                                            )
                                            .map_err(RpcError::internal)?,
                                    );
                                }
                                ResolveRequestOutcome::NotFound => {
                                    return Err(RpcError::new(
                                        ERR_INVALID_PARAMS,
                                        format!("request not found: {request_id}"),
                                    ));
                                }
                            }
                        }
                    }
                    _ => {}
                }
                let event_data = match normalized_request {
                    Some(request) => json!({"request": request}),
                    None => params.data,
                };
                let event = match prebuilt_event {
                    Some(event) => event,
                    None => inner
                        .store
                        .publish_external_event(&params.session_id, params.kind, event_data)
                        .map_err(RpcError::internal)?,
                };
                let promoted = if params.kind.terminal_input_state().is_some() {
                    inner.active_turns.remove(&params.session_id);
                    promote_next_queued_turn(inner, &params.session_id)?
                } else {
                    None
                };
                send_response(inner, conn_id, id, event.clone());
                broadcast_event(inner, &params.session_id, &event);
                if let Some(promoted) = promoted {
                    for promoted_event in &promoted.events {
                        broadcast_event(inner, &params.session_id, promoted_event);
                    }
                    return Ok(promoted.start);
                }
                Ok(None)
            }
            "session/delete_external" => {
                let params: SessionDeleteParams = parse_params(params)?;
                let Some(session) = inner
                    .store
                    .get_session(&params.session_id)
                    .map_err(RpcError::internal)?
                else {
                    send_response(inner, conn_id, id, false);
                    return Ok(None);
                };
                if session.owner != SessionOwner::External {
                    return Err(RpcError::conflict(format!(
                        "session {} is daemon-managed",
                        session.id
                    )));
                }
                ensure_external_owner(inner, &session, conn_id, "delete session")?;
                let removed = inner
                    .store
                    .delete_external_session(&params.session_id)
                    .map_err(RpcError::internal)?;
                if removed {
                    self.forget_session_state(inner, &params.session_id);
                }
                send_response(inner, conn_id, id, removed);
                Ok(None)
            }
            "session/update" => {
                let params: SessionUpdateParams = parse_params(params)?;
                let session = require_session(inner, &params.session_id)?;
                ensure_external_owner(inner, &session, conn_id, "update session")?;
                if params
                    .cwd
                    .as_deref()
                    .is_some_and(|cwd| cwd.trim().is_empty())
                {
                    return Err(RpcError::invalid_params("cwd must not be empty"));
                }
                let changing_execution =
                    params.cwd.is_some() || params.model.is_some() || params.api_base.is_some();
                if changing_execution
                    && (session.active_turn_id.is_some()
                        || inner.active_turns.contains_key(&params.session_id))
                {
                    return Err(RpcError::conflict(
                        "cannot change cwd/model/api_base while a turn is active",
                    ));
                }
                if params
                    .model
                    .as_deref()
                    .is_some_and(|model| model.trim().is_empty())
                {
                    return Err(RpcError::invalid_params("model must not be empty"));
                }
                let updated = inner
                    .store
                    .update_session(
                        &params.session_id,
                        params.title.as_deref(),
                        params.summary.as_deref(),
                        params.cwd.as_deref(),
                        params.model.as_deref(),
                        params.api_base.as_deref(),
                    )
                    .map_err(RpcError::internal)?;
                send_response(inner, conn_id, id, updated);
                Ok(None)
            }
            "session/delete" => {
                let params: SessionDeleteParams = parse_params(params)?;
                let session = require_session(inner, &params.session_id)?;
                if session.active_turn_id.is_some()
                    || inner.active_turns.contains_key(&params.session_id)
                {
                    return Err(RpcError::conflict(
                        "cannot delete a session with an active turn",
                    ));
                }
                ensure_external_owner(inner, &session, conn_id, "delete session")?;
                let removed = inner
                    .store
                    .delete_session(&params.session_id)
                    .map_err(RpcError::internal)?;
                if removed {
                    self.forget_session_state(inner, &params.session_id);
                }
                send_response(inner, conn_id, id, removed);
                Ok(None)
            }
            "session/history" => {
                let params: SessionHistoryParams = parse_params(params)?;
                require_session(inner, &params.session_id)?;
                let limit = params.limit.unwrap_or(40);
                let (messages, has_more, total) = inner
                    .store
                    .messages_page(&params.session_id, params.before_seq, limit)
                    .map_err(RpcError::internal)?;
                let last_seq = inner
                    .store
                    .last_seq(&params.session_id)
                    .map_err(RpcError::internal)?;
                send_response(
                    inner,
                    conn_id,
                    id,
                    SessionHistoryResult {
                        session_id: params.session_id,
                        messages,
                        has_more,
                        total,
                        last_seq,
                    },
                );
                Ok(None)
            }
            "session/inputs" => {
                let params: SessionInputsParams = parse_params(params)?;
                require_session(inner, &params.session_id)?;
                let inputs = inner
                    .store
                    .list_inputs(&params.session_id)
                    .map_err(RpcError::internal)?
                    .into_iter()
                    .map(|input| SessionInputInfo {
                        input_id: input.client_input_id,
                        text: input.text,
                        state: input.state,
                        admission_status: input.admission_status,
                        admitted_seq: input.admitted_seq,
                        turn_id: input.turn_id,
                        created_at: input.created_at,
                    })
                    .collect();
                send_response(inner, conn_id, id, SessionInputsResult { inputs });
                Ok(None)
            }
            "session/cancel_input" => {
                let params: SessionCancelInputParams = parse_params(params)?;
                let session = require_session(inner, &params.session_id)?;
                ensure_external_owner(inner, &session, conn_id, "cancel input")?;
                let event = inner
                    .store
                    .cancel_queued_input(&params.session_id, &params.input_id)
                    .map_err(RpcError::internal)?;
                let cancelled = event.is_some();
                if let Some(event) = &event {
                    broadcast_event(inner, &params.session_id, event);
                }
                send_response(inner, conn_id, id, SessionCancelInputResult { cancelled });
                Ok(None)
            }
            "session/undo" => {
                let params: SessionUndoParams = parse_params(params)?;
                let session = require_session(inner, &params.session_id)?;
                ensure_external_owner(inner, &session, conn_id, "undo session")?;
                if session.active_turn_id.is_some()
                    || inner.active_turns.contains_key(&params.session_id)
                {
                    return Err(RpcError::conflict(
                        "cannot undo a session with an active turn",
                    ));
                }
                if u64::from(params.keep_messages) > session.message_count {
                    return Err(RpcError::invalid_params(format!(
                        "cannot keep {} messages; session has {}",
                        params.keep_messages, session.message_count
                    )));
                }
                let before = session.message_count;
                inner
                    .store
                    .undo_to_message(&params.session_id, params.keep_messages)
                    .map_err(RpcError::invalid_params)?;
                let removed = before.saturating_sub(params.keep_messages as u64);
                let event = inner
                    .store
                    .append_event(
                        &params.session_id,
                        AgentEventKind::SessionRewound,
                        json!({"keep_messages": params.keep_messages}),
                    )
                    .map_err(RpcError::internal)?;
                let last_seq = event.seq;
                broadcast_event(inner, &params.session_id, &event);
                send_response(
                    inner,
                    conn_id,
                    id,
                    SessionUndoResult {
                        session_id: params.session_id,
                        removed_messages: removed,
                        last_seq,
                    },
                );
                Ok(None)
            }
            "session/list" => {
                let sessions = inner.store.list_sessions().map_err(RpcError::internal)?;
                send_response(inner, conn_id, id, SessionListResult { sessions });
                Ok(None)
            }
            "session/resume" => {
                let params: SessionResumeParams = parse_params(params)?;
                let session = require_session(inner, &params.session_id)?;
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
                let result = SessionResumeResult {
                    session,
                    events,
                    pending_requests,
                    last_seq,
                };
                send_response(inner, conn_id, id, result);
                Ok(None)
            }
            "session/prompt" => self.handle_prompt_locked(inner, conn_id, id, params),
            "session/interrupt" => {
                let params: SessionInterruptParams = parse_params(params)?;
                let session = require_session(inner, &params.session_id)?;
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
                if session.owner == SessionOwner::External {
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
                    id,
                    SessionInterruptResult {
                        interrupted: true,
                        turn_id,
                    },
                );
                Ok(None)
            }
            "approval/reply" => {
                let params: ApprovalReplyParams = parse_params(params)?;
                let session = require_session(inner, &params.session_id)?;
                if let Some(request) = inner
                    .store
                    .get_request(&params.request_id)
                    .map_err(RpcError::internal)?
                {
                    if request.kind == REQUEST_KIND_QUESTION {
                        return Err(RpcError::invalid_params(
                            "approval/reply cannot answer an interaction request",
                        ));
                    }
                }
                let resolved_by = format!("connection-{conn_id}");
                let (outcome, event) = inner
                    .store
                    .resolve_request_with_event(
                        &params.session_id,
                        &params.request_id,
                        params.decision,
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
                    state: RequestState::Resolved,
                    decision: params.decision,
                };
                send_response(inner, conn_id, id, response);
                broadcast_event(inner, &params.session_id, &event);
                if session.owner == SessionOwner::External {
                    let _ = send_owner_notification(
                        inner,
                        &params.session_id,
                        RpcMessage::notification(
                            "session/owner_approval",
                            OwnerApprovalNotification {
                                session_id: params.session_id.clone(),
                                request_id: params.request_id.clone(),
                                decision: params.decision,
                            },
                        ),
                    );
                }
                if let Some(waiter) = inner.pending_waits.remove(&request.id) {
                    let _ = waiter.send(params.decision);
                }
                Ok(None)
            }
            "interaction/reply" => {
                let params: InteractionReplyParams = parse_params(params)?;
                let session = require_session(inner, &params.session_id)?;
                if let Some(request) = inner
                    .store
                    .get_request(&params.request_id)
                    .map_err(RpcError::internal)?
                {
                    if request.kind != REQUEST_KIND_QUESTION {
                        return Err(RpcError::invalid_params(
                            "interaction/reply can only answer an interaction request",
                        ));
                    }
                }
                let resolved_by = format!("connection-{conn_id}");
                let (outcome, event) = inner
                    .store
                    .resolve_interaction_with_event(
                        &params.session_id,
                        &params.request_id,
                        params.response.clone(),
                        &resolved_by,
                    )
                    .map_err(RpcError::internal)?;
                let (request, event) = match outcome {
                    ResolveRequestOutcome::Resolved(request) => (
                        request,
                        event.ok_or_else(|| {
                            RpcError::internal("resolved interaction is missing its event")
                        })?,
                    ),
                    ResolveRequestOutcome::AlreadyResolved(_) => {
                        return Err(RpcError::conflict(format!(
                            "interaction already resolved: {}",
                            params.request_id
                        )));
                    }
                    ResolveRequestOutcome::NotFound => {
                        return Err(RpcError::new(
                            ERR_INVALID_PARAMS,
                            format!("interaction not found: {}", params.request_id),
                        ));
                    }
                };
                let response = InteractionReplyResult {
                    request_id: request.id.clone(),
                    state: RequestState::Resolved,
                    response: params.response.clone(),
                };
                send_response(inner, conn_id, id, response);
                broadcast_event(inner, &params.session_id, &event);
                if session.owner == SessionOwner::External {
                    let _ = send_owner_notification(
                        inner,
                        &params.session_id,
                        RpcMessage::notification(
                            "session/owner_interaction",
                            OwnerInteractionNotification {
                                session_id: params.session_id.clone(),
                                request_id: params.request_id.clone(),
                                response: params.response.clone(),
                            },
                        ),
                    );
                }
                if let Some(waiter) = inner.pending_interactions.remove(&request.id) {
                    let _ = waiter.send(params.response);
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
        let images = validate_images(&params.images).map_err(RpcError::invalid_params)?;
        if params.text.trim().is_empty() && images.is_empty() {
            return Err(RpcError::invalid_params(
                "prompt must include text or at least one image",
            ));
        }
        let session = require_session(inner, &params.session_id)?;

        if let Some(existing) = inner
            .store
            .find_input(&params.session_id, &params.input_id)
            .map_err(RpcError::internal)?
        {
            if existing.text != params.text || existing.images != images {
                return Err(RpcError::conflict(format!(
                    "input_id {} already admitted with different content",
                    params.input_id
                )));
            }
            let result = AgentStore::prompt_result_from_input(&existing);
            send_response(inner, conn_id, id, result);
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

        let owner_attempt = session.owner == SessionOwner::External
            && inner
                .owner_connections
                .get(&params.session_id)
                .is_some_and(|owner| inner.connections.contains_key(owner));
        if owner_attempt && !images.is_empty() {
            return Err(RpcError::invalid_params(
                "image prompts cannot be forwarded to an interactive shell owner",
            ));
        }
        if active_turn_id.is_none() {
            if session.owner == SessionOwner::External && !owner_attempt {
                // The interactive shell is gone: the daemon takes the session
                // over so another client can keep the conversation going.
                inner
                    .store
                    .set_session_owner(&params.session_id, SessionOwner::Daemon)
                    .map_err(RpcError::internal)?;
            }

            let turn_id = Uuid::new_v4().to_string();
            let cancel = Arc::new(CancelFlag::new());
            let (start, response, user_event, turn_event) = admit_started_turn(
                inner,
                &session,
                &params.input_id,
                &params.text,
                &images,
                turn_id.clone(),
                cancel,
            )?;
            send_response(inner, conn_id, id, response);
            broadcast_event(inner, &params.session_id, &user_event);
            broadcast_event(inner, &params.session_id, &turn_event);
            let delivered = owner_attempt
                && deliver_owner_prompt_or_takeover(
                    inner,
                    &params.session_id,
                    &turn_id,
                    &params.input_id,
                    &params.text,
                    &images,
                );
            return Ok((!delivered).then_some(start));
        }

        let (queue_event, _input) = inner
            .store
            .queue_input_atomic(&params.session_id, &params.input_id, &params.text, &images)
            .map_err(RpcError::internal)?;
        let response = SessionPromptResult {
            input_id: params.input_id,
            admitted_seq: queue_event.seq,
            message_seq: None,
            turn_id: None,
            status: PromptStatus::Queued,
        };
        send_response(inner, conn_id, id, response);
        broadcast_event(inner, &params.session_id, &queue_event);
        Ok(None)
    }

    async fn cancel_pending_request(&self, session_id: &str, request_id: &str) {
        let mut inner = self.inner.lock().await;
        inner.pending_waits.remove(request_id);
        inner.pending_interactions.remove(request_id);
        if let Ok(Some(event)) = inner
            .store
            .cancel_request_with_event(session_id, request_id)
        {
            broadcast_event(&inner, session_id, &event);
        }
    }

    fn forget_session_state(&self, inner: &mut Inner, session_id: &str) {
        inner.subscriptions.remove(session_id);
        inner.owner_connections.remove(session_id);
        inner.active_turns.remove(session_id);
        self.executor.cleanup_session(session_id);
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
                images: start.images,
                cwd: start.cwd,
                model: start.model,
                api_base: start.api_base,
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
        let (input_state, assistant_text, extra_messages, terminal_kind, terminal_data) =
            match result {
                Ok(outcome) => {
                    let text = outcome.text;
                    let mut messages = outcome
                        .messages
                        .iter()
                        .map(|message| {
                            wire_from_chat(
                                message,
                                Some(turn_id.to_string()),
                                Utc::now().to_rfc3339(),
                            )
                        })
                        .collect::<Vec<_>>();
                    if !text.is_empty() {
                        messages.push(wire_from_chat(
                            &aish_llm::ChatMessage::assistant(&text),
                            Some(turn_id.to_string()),
                            Utc::now().to_rfc3339(),
                        ));
                    }
                    (
                        InputState::Done,
                        Some(text),
                        messages,
                        AgentEventKind::TurnCompleted,
                        json!({"turn_id": turn_id, "usage": outcome.usage}),
                    )
                }
                Err(failure) if failure.cancelled => (
                    InputState::Cancelled,
                    None,
                    failure
                        .messages
                        .iter()
                        .map(|message| {
                            wire_from_chat(
                                message,
                                Some(turn_id.to_string()),
                                Utc::now().to_rfc3339(),
                            )
                        })
                        .collect::<Vec<_>>(),
                    AgentEventKind::TurnCancelled,
                    json!({"turn_id": turn_id, "usage": failure.usage}),
                ),
                Err(failure) => (
                    InputState::Failed,
                    None,
                    failure
                        .messages
                        .iter()
                        .map(|message| {
                            wire_from_chat(
                                message,
                                Some(turn_id.to_string()),
                                Utc::now().to_rfc3339(),
                            )
                        })
                        .collect::<Vec<_>>(),
                    AgentEventKind::TurnFailed,
                    json!({
                        "turn_id": turn_id,
                        "error": failure.message,
                        "usage": failure.usage,
                    }),
                ),
            };
        let mut attempt = 0u32;
        let events = loop {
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
                    extra_messages.clone(),
                    terminal_kind,
                    terminal_data.clone(),
                ) {
                    Ok(events) => {
                        inner.active_turns.remove(session_id);
                        Ok(events)
                    }
                    Err(error) => Err(error),
                }
            };
            match outcome {
                Ok(events) => break events,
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
                    if attempt >= MAX_STATE_WRITE_ATTEMPTS {
                        tracing::error!(
                            %error,
                            session_id,
                            turn_id,
                            attempt,
                            "failed to persist turn completion; leaving state for recovery"
                        );
                        return;
                    }
                    let delay_ms = retry_delay_ms(attempt, 4, 2_000);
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
        {
            let inner = self.inner.lock().await;
            for event in &events {
                broadcast_event(&inner, session_id, event);
            }
        }

        let mut promotion_attempt = 0u32;
        loop {
            let outcome = {
                let mut inner = self.inner.lock().await;
                if inner.shutting_down {
                    break;
                }
                promote_next_queued_turn(&mut inner, session_id)
            };
            match outcome {
                Ok(promoted) => {
                    if let Some(promoted) = promoted {
                        let inner = self.inner.lock().await;
                        for event in &promoted.events {
                            broadcast_event(&inner, session_id, event);
                        }
                        drop(inner);
                        if let Some(start) = promoted.start {
                            self.spawn_turn(start);
                        }
                    }
                    break;
                }
                Err(error) => {
                    promotion_attempt += 1;
                    if promotion_attempt >= MAX_STATE_WRITE_ATTEMPTS {
                        tracing::error!(
                            %error,
                            session_id,
                            turn_id,
                            "failed to promote queued input after turn completion; input remains queued"
                        );
                        break;
                    }
                    let delay_ms = retry_delay_ms(promotion_attempt, 2, u64::MAX);
                    tracing::warn!(
                        %error,
                        session_id,
                        turn_id,
                        attempt = promotion_attempt,
                        delay_ms,
                        "retrying queued input promotion"
                    );
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
        }
    }

    async fn emit_mapped_event(&self, session_id: &str, turn_id: &str, event: MappedLlmEvent) {
        let (kind, data) = event.into_wire(turn_id);
        self.emit_turn_event(session_id, turn_id, kind, data).await;
    }

    async fn emit_turn_event(
        &self,
        session_id: &str,
        turn_id: &str,
        kind: AgentEventKind,
        data: Value,
    ) {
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
                state: RequestState::Pending,
                decision: None,
                response: None,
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

        let timeout = tokio::time::sleep(WAIT_TIMEOUT);
        tokio::pin!(timeout);
        tokio::select! {
            decision = &mut rx => {
                if cancel.is_cancelled() {
                    Err(TurnFailure::cancelled("turn cancelled while waiting for approval"))
                } else {
                    decision.map_err(|_| TurnFailure::failed("approval waiter closed"))
                }
            }
            _ = cancel.cancelled() => {
                self.cancel_pending_request(session_id, &request_id).await;
                Err(TurnFailure::cancelled("turn cancelled while waiting for approval"))
            }
            _ = &mut timeout => {
                self.cancel_pending_request(session_id, &request_id).await;
                Err(TurnFailure::failed("approval timed out"))
            }
        }
    }

    async fn request_interaction(
        &self,
        session_id: &str,
        turn_id: &str,
        request: InteractionRequest,
        cancel: Arc<CancelFlag>,
    ) -> Result<Value, TurnFailure> {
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
            let mut payload = request.payload;
            if let Some(object) = payload.as_object_mut() {
                object.insert("request_id".to_string(), json!(request_id));
            }
            let info = RequestInfo {
                id: request_id.clone(),
                session_id: session_id.to_string(),
                turn_id: turn_id.to_string(),
                kind: REQUEST_KIND_QUESTION.to_string(),
                payload: payload.clone(),
                state: RequestState::Pending,
                decision: None,
                response: None,
                resolved_by: None,
                resolved_at: None,
                created_at: Utc::now().to_rfc3339(),
            };
            let event = inner
                .store
                .insert_request_with_event(&info)
                .map_err(TurnFailure::failed)?;
            let (tx, rx) = oneshot::channel();
            inner.pending_interactions.insert(request_id.clone(), tx);
            broadcast_event(&inner, session_id, &event);
            (request_id, rx)
        };

        let timeout = tokio::time::sleep(WAIT_TIMEOUT);
        tokio::pin!(timeout);
        tokio::select! {
            response = &mut rx => {
                if cancel.is_cancelled() {
                    Err(TurnFailure::cancelled("turn cancelled while waiting for interaction"))
                } else {
                    response.map_err(|_| TurnFailure::failed("interaction waiter closed"))
                }
            }
            _ = cancel.cancelled() => {
                self.cancel_pending_request(session_id, &request_id).await;
                Err(TurnFailure::cancelled("turn cancelled while waiting for interaction"))
            }
            _ = &mut timeout => {
                self.cancel_pending_request(session_id, &request_id).await;
                Err(TurnFailure::failed("interaction timed out"))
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
    async fn emit_mapped_event(&self, event: MappedLlmEvent) {
        self.service
            .emit_mapped_event(&self.session_id, &self.turn_id, event)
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

    async fn request_interaction(&self, request: InteractionRequest) -> Result<Value, TurnFailure> {
        self.service
            .request_interaction(
                &self.session_id,
                &self.turn_id,
                request,
                Arc::clone(&self.cancel),
            )
            .await
    }
}

fn retry_delay_ms(attempt: u32, max_shift: u32, cap: u64) -> u64 {
    let shift = attempt.saturating_sub(1).min(max_shift);
    100u64.saturating_mul(1u64 << shift).min(cap)
}

#[allow(clippy::too_many_arguments)]
fn admit_started_turn(
    inner: &mut Inner,
    session: &SessionInfo,
    input_id: &str,
    text: &str,
    images: &[String],
    turn_id: String,
    cancel: Arc<CancelFlag>,
) -> Result<(TurnStart, SessionPromptResult, AgentEvent, AgentEvent), RpcError> {
    let history_messages = inner
        .store
        .load_history_messages(&session.id)
        .map_err(RpcError::internal)?;
    let history = history_from_wire(&history_messages).map_err(RpcError::invalid_params)?;
    let (user_event, turn_event, input) = inner
        .store
        .admit_prompt_atomic(&session.id, input_id, text, images, &turn_id)
        .map_err(RpcError::internal)?;
    let response = SessionPromptResult {
        input_id: input_id.to_string(),
        admitted_seq: user_event.seq,
        message_seq: Some(user_event.seq),
        turn_id: Some(turn_id.clone()),
        status: PromptStatus::Started,
    };
    inner.active_turns.insert(
        session.id.clone(),
        ActiveTurn {
            turn_id: turn_id.clone(),
            cancel: Arc::clone(&cancel),
        },
    );
    let start = TurnStart {
        session_id: session.id.clone(),
        turn_id,
        input_row_id: input.row_id,
        input_id: input_id.to_string(),
        user_text: text.to_string(),
        images: images.to_vec(),
        cwd: PathBuf::from(&session.cwd),
        model: session.model.clone(),
        api_base: session.api_base.clone(),
        history,
        cancel,
    };
    Ok((start, response, user_event, turn_event))
}

/// Start the next queued input after a turn finishes. When the shell owner is
/// still connected the prompt is forwarded to it; otherwise the session becomes
/// daemon-owned and the returned `start` is spawned locally.
fn promote_next_queued_turn(
    inner: &mut Inner,
    session_id: &str,
) -> Result<Option<PromotedTurn>, RpcError> {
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
    let history_messages = inner
        .store
        .load_history_messages(session_id)
        .map_err(RpcError::internal)?;
    let history = history_from_wire(&history_messages).map_err(RpcError::invalid_params)?;
    let turn_id = Uuid::new_v4().to_string();
    let cancel = Arc::new(CancelFlag::new());
    let (user_event, turn_event) = inner
        .store
        .promote_input_atomic(session_id, &queued, &turn_id)
        .map_err(RpcError::internal)?;
    inner.active_turns.insert(
        session_id.to_string(),
        ActiveTurn {
            turn_id: turn_id.clone(),
            cancel: Arc::clone(&cancel),
        },
    );
    let events = vec![user_event, turn_event];

    let delivered = session.owner == SessionOwner::External
        && deliver_owner_prompt_or_takeover(
            inner,
            session_id,
            &turn_id,
            &queued.client_input_id,
            &queued.text,
            &queued.images,
        );
    let start = (!delivered).then(|| TurnStart {
        session_id: session_id.to_string(),
        turn_id,
        input_row_id: queued.row_id,
        input_id: queued.client_input_id,
        user_text: queued.text,
        images: queued.images,
        cwd: PathBuf::from(session.cwd),
        model: session.model,
        api_base: session.api_base,
        history,
        cancel,
    });
    Ok(Some(PromotedTurn { start, events }))
}

fn require_session(inner: &Inner, session_id: &str) -> Result<SessionInfo, RpcError> {
    inner
        .store
        .get_session(session_id)
        .map_err(RpcError::internal)?
        .ok_or_else(|| {
            RpcError::new(
                ERR_INVALID_PARAMS,
                format!("session not found: {session_id}"),
            )
        })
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

/// Forward a prompt to the live shell owner, or take the session over for the
/// daemon when that owner connection has gone away.
#[allow(clippy::too_many_arguments)]
fn deliver_owner_prompt_or_takeover(
    inner: &mut Inner,
    session_id: &str,
    turn_id: &str,
    input_id: &str,
    text: &str,
    images: &[String],
) -> bool {
    let delivered = send_owner_notification(
        inner,
        session_id,
        RpcMessage::notification(
            "session/owner_prompt",
            OwnerPromptNotification {
                session_id: session_id.to_string(),
                turn_id: turn_id.to_string(),
                input_id: input_id.to_string(),
                text: text.to_string(),
                images: images.to_vec(),
            },
        ),
    );
    if delivered {
        return true;
    }
    inner.owner_connections.remove(session_id);
    if let Err(error) = inner
        .store
        .set_session_owner(session_id, SessionOwner::Daemon)
    {
        tracing::warn!(
            %error,
            session_id,
            "failed to switch disconnected external owner to daemon"
        );
    }
    false
}

fn ensure_external_owner(
    inner: &Inner,
    session: &SessionInfo,
    conn_id: u64,
    action: &str,
) -> Result<(), RpcError> {
    if session.owner != SessionOwner::External
        || inner.owner_connections.get(&session.id) == Some(&conn_id)
    {
        return Ok(());
    }
    Err(RpcError::new(
        ERR_UNAUTHORIZED,
        format!(
            "connection is not the owner of external session {} ({action})",
            session.id
        ),
    ))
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

fn send_response<T: serde::Serialize>(inner: &Inner, conn_id: u64, id: String, result: T) {
    let Some(tx) = inner.connections.get(&conn_id) else {
        return;
    };
    let message = match serde_json::to_value(&result) {
        Ok(value) => RpcMessage::response(id, value),
        Err(error) => {
            RpcMessage::error(id, RpcError::internal(format!("encode response: {error}")))
        }
    };
    let _ = tx.send(message);
}

fn parse_params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))
}
