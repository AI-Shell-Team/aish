use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Shared worker output ring
// ---------------------------------------------------------------------------

/// How many lines of a ticket's window are retained per ticket.
pub const WORKER_OUTPUT_LINES: usize = 200;

/// Recent worker output per ticket, newest last. Written by worker threads
/// (through the executors) and read by the supervisor daemon's View responses
/// and the fullscreen panel; a bounded ring keeps a long task from growing
/// without bound. Lives here so both the supervisor and the executor crates
/// can share it without a cycle.
pub type WorkerOutput = Arc<Mutex<HashMap<String, VecDeque<String>>>>;

// ---------------------------------------------------------------------------
// Command execution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandStatus {
    Success,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandResult {
    pub status: CommandStatus,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub offload: Option<serde_json::Value>,
}

// ---------------------------------------------------------------------------
// Security
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RiskLevel {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SandboxOffAction {
    Allow,
    Confirm,
    Block,
}

// ---------------------------------------------------------------------------
// Memory
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryCategory {
    Preference,
    Environment,
    Solution,
    Pattern,
    Other,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryScope {
    #[default]
    User,
    Host,
    Project,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryType {
    Llm,
    Shell,
    Knowledge,
}

/// A tool call recorded on an assistant context message.
///
/// Shared by aish-context and aish-session so persisted conversation
/// snapshots can round-trip the assistant tool_calls -> tool-result pairing
/// required by provider APIs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextToolCall {
    /// Provider-issued tool call id (matches the tool result's tool_call_id).
    pub id: String,
    /// Tool name the model requested.
    pub name: String,
    /// Raw JSON-encoded arguments string.
    pub arguments: String,
    /// Provider-specific opaque metadata that must survive persistence and
    /// replay (for example, a Gemini thought signature).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_metadata: Option<serde_json::Value>,
}

// ---------------------------------------------------------------------------
// Skills
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SkillSource {
    Local,
    User,
    Claude,
    Builtin,
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolPreflightAction {
    Execute,
    Confirm,
    ShortCircuit,
}

// ---------------------------------------------------------------------------
// Plan mode
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanPhase {
    Normal,
    Planning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanApprovalStatus {
    Draft,
    AwaitingUser,
    ChangesRequested,
    Approved,
    Cancelled,
}

impl std::fmt::Display for PlanApprovalStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanApprovalStatus::Draft => write!(f, "draft"),
            PlanApprovalStatus::AwaitingUser => write!(f, "awaiting_user"),
            PlanApprovalStatus::ChangesRequested => write!(f, "changes_requested"),
            PlanApprovalStatus::Approved => write!(f, "approved"),
            PlanApprovalStatus::Cancelled => write!(f, "cancelled"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanModeState {
    pub phase: PlanPhase,
    pub plan_id: Option<String>,
    pub artifact_path: Option<String>,
    pub draft_revision: i32,
    pub approval_status: PlanApprovalStatus,
    pub summary: Option<String>,
    pub approved_artifact_path: Option<String>,
    pub approved_revision: Option<i32>,
    pub approved_artifact_hash: Option<String>,
    pub approval_feedback_summary: Option<String>,
    pub source_session_uuid: String,
    pub updated_at: String,
}

impl Default for PlanModeState {
    fn default() -> Self {
        Self {
            phase: PlanPhase::Normal,
            plan_id: None,
            artifact_path: None,
            draft_revision: 0,
            approval_status: PlanApprovalStatus::Draft,
            summary: None,
            approved_artifact_path: None,
            approved_revision: None,
            approved_artifact_hash: None,
            approval_feedback_summary: None,
            source_session_uuid: String::new(),
            updated_at: String::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// LLM events
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LlmEventType {
    OpStart,
    OpEnd,
    ContextCompactionStart,
    ContextCompactionEnd,
    GenerationStart,
    GenerationEnd,
    ContentDelta,
    ReasoningStart,
    ReasoningDelta,
    ReasoningEnd,
    ToolExecutionStart,
    ToolExecutionEnd,
    Error,
    ToolConfirmationRequired,
    InteractionRequired,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmEvent {
    pub event_type: LlmEventType,
    pub data: serde_json::Value,
    pub timestamp: f64,
    pub metadata: Option<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_tool_call_provider_metadata_round_trips() {
        use serde_json::json;
        let call = ContextToolCall {
            id: "c".into(),
            name: "n".into(),
            arguments: "{}".into(),
            provider_metadata: Some(json!({"google": {"thoughtSignature": "s"}})),
        };
        let value = serde_json::to_value(&call).unwrap();
        assert_eq!(
            value["provider_metadata"]["google"]["thoughtSignature"],
            "s"
        );
        let parsed: ContextToolCall = serde_json::from_value(value).unwrap();
        assert_eq!(
            parsed.provider_metadata.unwrap()["google"]["thoughtSignature"],
            "s"
        );
    }
}
