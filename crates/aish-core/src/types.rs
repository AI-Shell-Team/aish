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
// Shared worker block ring
// ---------------------------------------------------------------------------

/// How many structured blocks are retained per ticket.
///
/// Blocks are coarser than lines (one per tool call, one per closed paragraph),
/// so the same window that holds 200 lines holds far more meaning as blocks.
pub const WORKER_BLOCK_LINES: usize = 400;

/// What a block of worker output is.
///
/// The tag makes the wire form self-describing (`{"kind":"tool_result",…}`),
/// which is also what lets the channel carry a [`BlockKind`] on its own in a
/// streaming delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BlockKind {
    /// Assistant prose, rendered as markdown.
    Text,
    /// The model's reasoning, shown dimmed.
    Thinking,
    /// A tool call started; `OutputBlock::text` is the argument summary.
    ToolCall,
    /// A tool call ended; `OutputBlock::ok` says how, `text` is its head.
    ToolResult,
    /// A system line (dispatch, question, handoff) — the old `[worker]` rows.
    Status,
}

/// One structured entry in a ticket's transcript.
///
/// The plain-text [`WorkerOutput`] ring stays for the HUD and the log; this is
/// the richer twin the panel renders, where a tool call is a card and prose is
/// markdown rather than an undifferentiated line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputBlock {
    /// What this block is.
    ///
    /// Flattened rather than nested so the wire form reads
    /// `{"kind":"tool_result","text":…}`: the tag already names the field, and
    /// a nested `{"kind":{"kind":…}}` would be the same word twice.
    #[serde(flatten)]
    pub kind: BlockKind,
    /// Its content: prose, a tool's argument summary or a result's head.
    pub text: String,
    /// The tool this block belongs to, for the two tool kinds.
    #[serde(default)]
    pub tool: String,
    /// Whether the tool call succeeded, for [`BlockKind::ToolResult`].
    #[serde(default)]
    pub ok: Option<bool>,
    /// Unix seconds when the block was opened.
    #[serde(default)]
    pub at: u64,
}

/// Recent worker blocks per ticket, newest last.
///
/// The structured twin of [`WorkerOutput`]: same lifecycle, same sharing, a
/// bounded ring per ticket so a long task cannot grow without bound.
pub type WorkerBlocks = Arc<Mutex<HashMap<String, VecDeque<OutputBlock>>>>;

/// Append one block to a ticket's transcript.
///
/// An empty block carries no information a reader could use (a model that
/// emitted only whitespace before a tool call, say), so it is dropped — except
/// for [`BlockKind::Status`], whose emptiness is itself the signal that
/// something happened with nothing to say about it.
pub fn record_block(out: &WorkerBlocks, ticket: &str, block: OutputBlock) {
    if block.text.trim().is_empty() && block.kind != BlockKind::Status {
        return;
    }
    let mut guard = out.lock();
    let ring = guard.entry(ticket.to_string()).or_default();
    // A text/thinking block that was already streamed in batches arrives here
    // a second time when it closes: the batches carried its accumulated text,
    // and the closing block is the same text again. Appending it would show
    // the paragraph twice, so the closing copy replaces the streamed one.
    if matches!(block.kind, BlockKind::Text | BlockKind::Thinking) {
        if let Some(last) = ring.back_mut() {
            if last.kind == block.kind && block.text.starts_with(&last.text) {
                *last = block;
                return;
            }
        }
    }
    ring.push_back(block);
    while ring.len() > WORKER_BLOCK_LINES {
        ring.pop_front();
    }
}

/// Unix seconds, for a block's `at` when the caller has no event timestamp.
fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Apply one coalesced streaming delta to a ticket's transcript.
///
/// `replace` is what makes a token stream affordable: the sender batches, and
/// each batch carries the block's text *so far*, so the host rewrites its last
/// block instead of appending. A delta whose kind does not match that block
/// (the model switched from reasoning to prose, say) opens a new one, which is
/// also how a closed block stops absorbing later text.
pub fn record_delta(out: &WorkerBlocks, ticket: &str, kind: BlockKind, replace: bool, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    let mut guard = out.lock();
    let ring = guard.entry(ticket.to_string()).or_default();
    if replace {
        if let Some(last) = ring.back_mut() {
            if last.kind == kind {
                last.text.clear();
                last.text.push_str(text);
                return;
            }
        }
    }
    ring.push_back(OutputBlock {
        kind,
        text: text.to_string(),
        tool: String::new(),
        ok: None,
        at: unix_secs(),
    });
    while ring.len() > WORKER_BLOCK_LINES {
        ring.pop_front();
    }
}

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

#[cfg(test)]
mod block_ring_tests {
    use super::*;

    fn block(kind: BlockKind, text: &str) -> OutputBlock {
        OutputBlock {
            kind,
            text: text.to_string(),
            tool: String::new(),
            ok: None,
            at: 0,
        }
    }

    #[test]
    fn a_block_ring_drops_empty_non_status_blocks() {
        let ring: WorkerBlocks = Default::default();
        record_block(&ring, "t", block(BlockKind::Text, "   "));
        record_block(&ring, "t", block(BlockKind::ToolCall, ""));
        record_block(&ring, "t", block(BlockKind::Status, ""));
        let guard = ring.lock();
        let entries = guard.get("t").expect("one status line survived");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, BlockKind::Status);
    }

    #[test]
    fn a_delta_replaces_the_last_block_of_its_kind() {
        let ring: WorkerBlocks = Default::default();
        record_delta(&ring, "t", BlockKind::Thinking, false, "ab");
        record_delta(&ring, "t", BlockKind::Thinking, true, "abc");
        let guard = ring.lock();
        let entries = guard.get("t").unwrap();
        assert_eq!(entries.len(), 1, "replace extends instead of appending");
        assert_eq!(entries[0].text, "abc");
    }

    #[test]
    fn a_delta_of_another_kind_opens_a_new_block() {
        let ring: WorkerBlocks = Default::default();
        record_delta(&ring, "t", BlockKind::Thinking, false, "hmm");
        record_delta(&ring, "t", BlockKind::Text, true, "answer");
        let guard = ring.lock();
        let entries = guard.get("t").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].kind, BlockKind::Text);
        assert_eq!(entries[1].text, "answer");
    }

    #[test]
    fn closing_a_streamed_block_does_not_duplicate_it() {
        let ring: WorkerBlocks = Default::default();
        record_delta(&ring, "t", BlockKind::Text, false, "half");
        record_delta(&ring, "t", BlockKind::Text, true, "half and more");
        // The stream closes with the whole text: it must replace the streamed
        // entry, not append a second copy.
        record_block(&ring, "t", block(BlockKind::Text, "half and more"));
        let guard = ring.lock();
        let entries = guard.get("t").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "half and more");
    }

    #[test]
    fn a_block_ring_keeps_a_bounded_window() {
        let ring: WorkerBlocks = Default::default();
        for i in 0..WORKER_BLOCK_LINES + 40 {
            record_block(&ring, "t", block(BlockKind::Status, &format!("b{i}")));
        }
        let guard = ring.lock();
        let entries = guard.get("t").unwrap();
        assert_eq!(entries.len(), WORKER_BLOCK_LINES);
        assert_eq!(
            entries.back().unwrap().text,
            format!("b{}", WORKER_BLOCK_LINES + 39)
        );
    }

    #[test]
    fn a_block_wire_form_names_its_kind_once() {
        let block = OutputBlock {
            kind: BlockKind::ToolResult,
            text: "out".into(),
            tool: "bash".into(),
            ok: Some(true),
            at: 3,
        };
        let line = serde_json::to_string(&block).unwrap();
        assert_eq!(
            line,
            r#"{"kind":"tool_result","text":"out","tool":"bash","ok":true,"at":3}"#
        );
        assert_eq!(serde_json::from_str::<OutputBlock>(&line).unwrap(), block);
    }
}
