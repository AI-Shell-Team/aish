use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const ERR_INVALID_REQUEST: i32 = -32600;
pub const ERR_METHOD_NOT_FOUND: i32 = -32601;
pub const ERR_INVALID_PARAMS: i32 = -32602;
pub const ERR_INTERNAL: i32 = -32603;
pub const ERR_CONFLICT: i32 = -32010;
pub const ERR_UNAUTHORIZED: i32 = -32001;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(ERR_INVALID_PARAMS, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ERR_CONFLICT, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ERR_INTERNAL, message)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcMessage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcMessage {
    pub fn request(
        id: impl Into<String>,
        method: impl Into<String>,
        params: impl Serialize,
    ) -> Self {
        Self {
            id: Some(id.into()),
            method: Some(method.into()),
            params: Some(serde_json::to_value(params).unwrap_or(Value::Null)),
            result: None,
            error: None,
        }
    }

    pub fn response(id: impl Into<String>, result: impl Serialize) -> Self {
        Self {
            id: Some(id.into()),
            method: None,
            params: None,
            result: Some(serde_json::to_value(result).unwrap_or(Value::Null)),
            error: None,
        }
    }

    pub fn error(id: impl Into<String>, error: RpcError) -> Self {
        Self {
            id: Some(id.into()),
            method: None,
            params: None,
            result: None,
            error: Some(error),
        }
    }

    pub fn notification(method: impl Into<String>, params: impl Serialize) -> Self {
        Self {
            id: None,
            method: Some(method.into()),
            params: Some(serde_json::to_value(params).unwrap_or(Value::Null)),
            result: None,
            error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InitializeParams {
    pub client_name: String,
    #[serde(default)]
    pub client_version: String,
    #[serde(default)]
    pub experimental: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InitializeResult {
    pub protocol_version: u32,
    pub server_version: String,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCreateParams {
    pub cwd: String,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: String,
    pub created_at: String,
    pub updated_at: String,
    pub cwd: String,
    pub model: String,
    pub api_base: Option<String>,
    pub active_turn_id: Option<String>,
    /// "daemon" for sessions executed by the agent backend, "external" for
    /// sessions owned by an interactive aish shell that mirrors events here.
    pub owner: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionRegisterParams {
    #[serde(default)]
    pub session_id: Option<String>,
    pub cwd: String,
    pub model: String,
    #[serde(default)]
    pub api_base: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionPublishEventParams {
    pub session_id: String,
    pub kind: String,
    pub data: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionDeleteExternalParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentEvent {
    pub seq: i64,
    pub kind: String,
    pub data: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RequestInfo {
    pub id: String,
    pub session_id: String,
    pub turn_id: String,
    pub kind: String,
    pub payload: Value,
    pub state: String,
    pub decision: Option<String>,
    pub resolved_by: Option<String>,
    pub resolved_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionListResult {
    pub sessions: Vec<SessionInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionResumeParams {
    pub session_id: String,
    #[serde(default)]
    pub after_seq: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionResumeResult {
    pub session: SessionInfo,
    pub events: Vec<AgentEvent>,
    pub pending_requests: Vec<RequestInfo>,
    pub active_turn_id: Option<String>,
    pub last_seq: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionPromptParams {
    pub session_id: String,
    pub input_id: String,
    pub text: String,
    #[serde(default)]
    pub expected_turn_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptStatus {
    Started,
    Queued,
}

impl PromptStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PromptStatus::Started => "started",
            PromptStatus::Queued => "queued",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "started" => Some(PromptStatus::Started),
            "queued" => Some(PromptStatus::Queued),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionPromptResult {
    pub input_id: String,
    pub admitted_seq: i64,
    pub message_seq: Option<i64>,
    pub turn_id: Option<String>,
    pub status: PromptStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionInterruptParams {
    pub session_id: String,
    pub turn_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionInterruptResult {
    pub interrupted: bool,
    pub turn_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Deny,
}

impl ApprovalDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalDecision::Approve => "approve",
            ApprovalDecision::Deny => "deny",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "approve" => Some(ApprovalDecision::Approve),
            "deny" => Some(ApprovalDecision::Deny),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalReplyParams {
    pub session_id: String,
    pub request_id: String,
    pub decision: ApprovalDecision,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalReplyResult {
    pub request_id: String,
    pub state: String,
    pub decision: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEventNotification {
    pub session_id: String,
    pub event: AgentEvent,
}

/// Server-to-shell notification asking the owning interactive shell to run a
/// daemon-admitted prompt for a shell-owned session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OwnerPromptNotification {
    pub session_id: String,
    pub turn_id: String,
    pub input_id: String,
    pub text: String,
}

/// Server-to-shell notification carrying a decision resolved by any client.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OwnerApprovalNotification {
    pub session_id: String,
    pub request_id: String,
    pub decision: String,
}

/// Server-to-shell notification asking the owning shell to interrupt a turn.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OwnerInterruptNotification {
    pub session_id: String,
    pub turn_id: String,
}

pub enum OwnerNotification {
    Prompt(OwnerPromptNotification),
    Approval(OwnerApprovalNotification),
    Interrupt(OwnerInterruptNotification),
}

pub fn parse_event_notification(message: &RpcMessage) -> Option<SessionEventNotification> {
    if message.method.as_deref() != Some("session/event") {
        return None;
    }
    serde_json::from_value(message.params.clone()?).ok()
}

pub fn parse_owner_notification(message: &RpcMessage) -> Option<OwnerNotification> {
    let params = message.params.clone()?;
    match message.method.as_deref()? {
        "session/owner_prompt" => serde_json::from_value(params)
            .ok()
            .map(OwnerNotification::Prompt),
        "session/owner_approval" => serde_json::from_value(params)
            .ok()
            .map(OwnerNotification::Approval),
        "session/owner_interrupt" => serde_json::from_value(params)
            .ok()
            .map(OwnerNotification::Interrupt),
        _ => None,
    }
}
