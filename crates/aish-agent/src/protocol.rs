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
pub const ERR_TIMEOUT: i32 = -32002;
/// `RequestInfo.kind` used for `ask_user`-style interaction requests.
pub const REQUEST_KIND_QUESTION: &str = "question";

macro_rules! string_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            pub fn parse(value: &str) -> Option<Self> {
                match value {
                    $($text => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

string_enum! {
    /// Stable wire and storage identifier for one entry in the agent event log.
    AgentEventKind {
        UserMessage => "user_message",
        InputQueued => "input_queued",
        InputCancelled => "input_cancelled",
        TurnStarted => "turn_started",
        AssistantDelta => "assistant_delta",
        ReasoningStart => "reasoning_start",
        ReasoningDelta => "reasoning_delta",
        ReasoningEnd => "reasoning_end",
        AssistantMessage => "assistant_message",
        TurnCompleted => "turn_completed",
        TurnFailed => "turn_failed",
        TurnCancelled => "turn_cancelled",
        ToolStarted => "tool_started",
        ToolCompleted => "tool_completed",
        ApprovalRequested => "approval_requested",
        ApprovalResolved => "approval_resolved",
        InteractionRequested => "interaction_requested",
        InteractionResolved => "interaction_resolved",
        SessionRewound => "session_rewound",
    }
}

string_enum! {
    /// Who currently executes a session's turns.
    SessionOwner {
        Daemon => "daemon",
        External => "external",
    }
}

string_enum! {
    /// Lifecycle state of one admitted client input.
    InputState {
        Queued => "queued",
        Running => "running",
        Done => "done",
        Failed => "failed",
        Cancelled => "cancelled",
    }
}

string_enum! {
    /// Lifecycle state of one approval request.
    RequestState {
        Pending => "pending",
        Resolved => "resolved",
        Cancelled => "cancelled",
    }
}

string_enum! {
    /// Client-visible status of an admitted prompt.
    PromptStatus {
        Started => "started",
        Queued => "queued",
    }
}

string_enum! {
    /// Decision attached to a resolved approval request.
    ApprovalDecision {
        Approve => "approve",
        RememberSession => "remember_session",
        ReplyToAi => "reply_to_ai",
        Deny => "deny",
    }
}

string_enum! {
    /// Kind of remembered approval entry for one session.
    SessionApprovalKind {
        Command => "command",
        Target => "target",
    }
}

impl AgentEventKind {
    /// State the turn's running input takes when this event closes the turn.
    pub fn terminal_input_state(self) -> Option<InputState> {
        match self {
            AgentEventKind::TurnCompleted => Some(InputState::Done),
            AgentEventKind::TurnFailed => Some(InputState::Failed),
            AgentEventKind::TurnCancelled => Some(InputState::Cancelled),
            _ => None,
        }
    }
}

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

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ERR_TIMEOUT, message)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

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
    pub fn request(id: impl Into<String>, method: impl Into<String>, params: Value) -> Self {
        Self {
            id: Some(id.into()),
            method: Some(method.into()),
            params: Some(params),
            result: None,
            error: None,
        }
    }

    pub fn response(id: impl Into<String>, result: Value) -> Self {
        Self {
            id: Some(id.into()),
            method: None,
            params: None,
            result: Some(result),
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
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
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
    /// Daemon-owned sessions execute turns in the daemon; external sessions
    /// are owned by an interactive aish shell that mirrors events here.
    pub owner: SessionOwner,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub message_count: u64,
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
    pub kind: AgentEventKind,
    pub data: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionUpdateParams {
    pub session_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub api_base: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionDeleteParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionHistoryParams {
    pub session_id: String,
    /// Return messages with `seq < before_seq`; omit for the newest page.
    #[serde(default)]
    pub before_seq: Option<i64>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionHistoryResult {
    pub session_id: String,
    pub messages: Vec<SessionMessage>,
    pub has_more: bool,
    pub total: u64,
    pub last_seq: i64,
}

/// One persisted conversation message in provider-neutral parts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionMessage {
    pub seq: i64,
    #[serde(default)]
    pub turn_id: Option<String>,
    pub role: String,
    #[serde(default)]
    pub content: Vec<MessagePart>,
    #[serde(default)]
    pub tool_calls: Vec<SessionToolCall>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub reasoning_content: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessagePart {
    Text { text: String },
    Image { path: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionInputsParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionInputInfo {
    pub input_id: String,
    pub text: String,
    pub state: InputState,
    pub admission_status: PromptStatus,
    pub admitted_seq: i64,
    pub turn_id: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionInputsResult {
    pub inputs: Vec<SessionInputInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionCancelInputParams {
    pub session_id: String,
    pub input_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionCancelInputResult {
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionUndoParams {
    pub session_id: String,
    pub keep_messages: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionUndoResult {
    pub session_id: String,
    pub removed_messages: u64,
    pub last_seq: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentEvent {
    pub seq: i64,
    pub kind: AgentEventKind,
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
    pub state: RequestState,
    pub decision: Option<ApprovalDecision>,
    #[serde(default)]
    pub response: Option<Value>,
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
    pub last_seq: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionPromptParams {
    pub session_id: String,
    pub input_id: String,
    pub text: String,
    #[serde(default)]
    pub expected_turn_id: Option<String>,
    #[serde(default)]
    pub images: Vec<String>,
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalReplyParams {
    pub session_id: String,
    pub request_id: String,
    pub decision: ApprovalDecision,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalReplyResult {
    pub request_id: String,
    pub state: RequestState,
    pub decision: ApprovalDecision,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InteractionReplyParams {
    pub session_id: String,
    pub request_id: String,
    pub response: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InteractionReplyResult {
    pub request_id: String,
    pub state: RequestState,
    pub response: Value,
}

/// Token usage delta for one completed daemon turn.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct TurnUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub requests: u64,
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
    #[serde(default)]
    pub images: Vec<String>,
}

/// Server-to-shell notification carrying a decision resolved by any client.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OwnerApprovalNotification {
    pub session_id: String,
    pub request_id: String,
    pub decision: ApprovalDecision,
}

/// Server-to-shell notification asking the owning shell to interrupt a turn.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OwnerInterruptNotification {
    pub session_id: String,
    pub turn_id: String,
}

/// Server-to-shell notification carrying an interaction response resolved by
/// another client for an externally owned session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OwnerInteractionNotification {
    pub session_id: String,
    pub request_id: String,
    pub response: Value,
}

/// Sanitized daemon configuration exposed to control clients. Secrets are
/// never returned; only whether a key is configured.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigInfo {
    pub model: String,
    pub api_base: String,
    pub api_key_set: bool,
    pub api: String,
    pub temperature: f64,
    pub max_tokens: Option<u32>,
    pub reasoning_effort: String,
    pub context_token_budget: Option<usize>,
    pub auto_compact_enabled: bool,
    pub memory_recall: bool,
    pub memory_retain: bool,
    pub session_db_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ConfigUpdateParams {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub api: Option<String>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub max_tokens_clear: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    pub path: String,
    pub quarantined: bool,
    pub context: Option<String>,
    pub allowed_tools: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillsListResult {
    pub skills: Vec<SkillInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpServerInfo {
    pub name: String,
    pub transport: String,
    pub enabled: bool,
    pub trust: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpListResult {
    pub enabled: bool,
    pub servers: Vec<McpServerInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryEntryInfo {
    pub id: i64,
    pub content: String,
    pub category: String,
    pub scope: String,
    pub source: String,
    pub importance: f64,
    pub created_at: Option<String>,
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryListResult {
    pub entries: Vec<MemoryEntryInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryDeleteParams {
    pub id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryDeleteResult {
    pub removed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionApprovalInfo {
    pub kind: SessionApprovalKind,
    pub tool: Option<String>,
    pub host: Option<String>,
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionApprovalsParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionApprovalsResult {
    pub approvals: Vec<SessionApprovalInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionApprovalsClearResult {
    pub cleared: usize,
}

pub enum OwnerNotification {
    Prompt(OwnerPromptNotification),
    Approval(OwnerApprovalNotification),
    Interrupt(OwnerInterruptNotification),
    Interaction(OwnerInteractionNotification),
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
        "session/owner_interaction" => serde_json::from_value(params)
            .ok()
            .map(OwnerNotification::Interaction),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_enums_roundtrip_wire_names() {
        assert_eq!(
            serde_json::to_string(&AgentEventKind::TurnStarted).unwrap(),
            "\"turn_started\""
        );
        assert_eq!(
            AgentEventKind::parse("turn_started"),
            Some(AgentEventKind::TurnStarted)
        );
        assert!(AgentEventKind::parse("unknown_kind").is_none());
        assert_eq!(
            serde_json::to_string(&SessionOwner::External).unwrap(),
            "\"external\""
        );
        assert_eq!(
            serde_json::from_str::<ApprovalDecision>("\"approve\"").unwrap(),
            ApprovalDecision::Approve
        );
        assert!(serde_json::from_str::<ApprovalDecision>("\"maybe\"").is_err());
    }
}
