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
    /// What the person asked for, rendered as plain text.
    ///
    /// The other half of a conversation: an external agent's stream reports
    /// the request it was given as a message of its own, and a transcript that
    /// shows only the answers cannot be read against the question. Plain text
    /// rather than markdown because it is the person's own words.
    User,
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
    /// Whether the stored text is shorter than the tool's full result.
    ///
    /// The preview is capped at 512 bytes, so a one- or two-line result can
    /// lose its tail without exceeding [`TOOL_RESULT_LINES`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// Stable fingerprint of a `ToolCall`'s full arguments.
    ///
    /// The display text may be only a path (several edits to one file share
    /// it), so loop detection compares this fingerprint rather than treating
    /// repeated calls on one file as identical. Empty for non-call blocks and
    /// older producers.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fingerprint: String,
    /// Raw line count of the full result, when the tool reported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_lines: Option<usize>,
    /// Files holding the complete output when the stored text is capped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offload_paths: Vec<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Default for OutputBlock {
    fn default() -> Self {
        Self {
            kind: BlockKind::Text,
            text: String::new(),
            tool: String::new(),
            ok: None,
            at: 0,
            truncated: false,
            fingerprint: String::new(),
            total_lines: None,
            offload_paths: Vec::new(),
        }
    }
}

/// Result lines a tool card stores.
///
/// The ring keeps more than a card shows: a card in the panel is two lines
/// because the transcript is not a log viewer, but a person who wants the rest
/// of a command's output has no other place to read it — the plain-text ring is
/// 200 lines of the whole turn, and the offload file is not on screen. Storing
/// the head of the output and letting the reader expand it costs ring space
/// that is already budgeted, and loses nothing.
pub const TOOL_RESULT_LINES: usize = 24;

/// Result lines a tool card shows before it folds the rest.
///
/// Two, the height both renderers collapse to (the PTY card's
/// `collapse_display_lines(.., 2)` and the panel's `RESULT_KEEP`): enough to
/// see what a command answered without turning the transcript into a log
/// viewer. One constant so the two cannot drift apart.
pub const TOOL_RESULT_LINES_SHOWN: usize = 2;

/// How long a tool call's argument summary may be.
///
/// The transcript is a panel, not a page: a 200-character command is already
/// two wrapped rows, and an `ssh …` invocation is rarely shorter.
pub const TOOL_TARGET_CHARS: usize = 200;

/// Whether the stripped preview lost output the full result still has.
///
/// The event preview is a byte-capped prefix of the tagged result; comparing
/// the stripped forms avoids calling a cut that removed only the wrapper
/// "truncation". A non-prefix or shorter full result cannot prove the preview
/// complete, so the event's own flag wins.
pub fn preview_dropped_output(full: Option<&str>, preview: &str, flagged: bool) -> bool {
    match full {
        Some(full) if full.starts_with(preview) && full.len() >= preview.len() => {
            full.len() > preview.len()
        }
        _ => flagged,
    }
}

/// `text` collapsed onto one line of at most `max_chars` characters.
///
/// Whitespace runs become single spaces because a command's newlines would
/// otherwise break the card's one-line shape; an elided tail ends in `…` so a
/// clipped command never reads as a complete one.
pub fn one_line(text: &str, max_chars: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = joined.chars().take(max_chars).collect();
    if joined.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// Whether a line is only the framing a tool layer wraps a result in.
///
/// Live, a three-line preview spent its first line on `<stdout>` and its next
/// two on `bash: warning: setlocale: …`, so the card showed no result at all.
fn framing_only(line: &str) -> bool {
    const TAGS: [&str; 12] = [
        "<stdout>",
        "</stdout>",
        "<stderr>",
        "</stderr>",
        "<error>",
        "</error>",
        "<output>",
        "</output>",
        "<result>",
        "</result>",
        "<return_code>",
        "</return_code>",
    ];
    let trimmed = line.trim();
    if TAGS.contains(&trimmed) {
        return true;
    }
    // The same tag with its value on one line: `<return_code>0</return_code>`.
    let Some(rest) = trimmed.strip_prefix("<return_code>") else {
        return false;
    };
    let Some(value) = rest.strip_suffix("</return_code>") else {
        return false;
    };
    value.trim().chars().all(|ch| ch.is_ascii_digit())
}

/// Whether a line reports the container's environment rather than the result.
///
/// A shell started under a mismatched `LC_ALL` says so on every command. It is
/// true, it is not what the command found, and it repeats verbatim forever.
fn environment_noise(line: &str) -> bool {
    line.contains("cannot change locale") || line.contains("warning: setlocale")
}

/// A tool's output as a card shows it.
///
/// Strips the framing tags and the locale warnings, then keeps the first
/// `max_lines` lines that carry the result. Returns an empty string when
/// nothing informative is left, which the caller renders as "no output" rather
/// than as a blank card.
pub fn clean_tool_output(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    // Trailing wrapper metadata is not result text: a 1-line command would
    // otherwise arrive as "output", a blank line, the return-code value and
    // an offload JSON body, and the card would fold away work nobody did.
    let end = metadata_start(&lines).unwrap_or(lines.len());
    let informative = lines[..end]
        .iter()
        .copied()
        .filter(|line| !framing_only(line) && !environment_noise(line));
    // Leading blanks are not result lines; skipping them before the budget
    // keeps 23 blank lines from spending the space of real output.
    let kept: Vec<&str> = informative
        .skip_while(|line| line.trim().is_empty())
        .take(max_lines)
        .collect();
    kept.join("\n").trim_end().to_string()
}

/// A wrapped-empty result that is only the formatter's return-code block.
///
/// The bash formatter emits no stream wrapper when a command printed nothing,
/// leaving just `<return_code>\n0\n</return_code>`. Callers that know the
/// result came from bash use this to treat that block as "no output" without
/// making `clean_tool_output` discard an unwrapped literal result.
pub fn is_bare_return_code(text: &str) -> bool {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("<return_code>") else {
        return false;
    };
    let Some((value, tail)) = rest.split_once("</return_code>") else {
        return false;
    };
    let value = value.trim();
    if !(value.is_empty() || value.chars().all(|ch| ch.is_ascii_digit())) {
        return false;
    }
    let tail = tail.trim();
    tail.is_empty() || (tail.starts_with("<offload>") && tail.ends_with("</offload>"))
}

/// Where trailing wrapper metadata begins, if the result carries any.
///
/// Only a wrapped result has our metadata tail: an unwrapped result (a Codex
/// command, or a command whose own output looks like tags) is command output
/// and must keep every line.
fn metadata_start(lines: &[&str]) -> Option<usize> {
    let wrapped = lines
        .iter()
        .any(|line| matches!(line.trim(), "<stdout>" | "<stderr>"));
    if !wrapped {
        return None;
    }
    let close = lines
        .iter()
        .rposition(|line| matches!(line.trim(), "</stdout>" | "</stderr>"));
    let (base, rest) = match close {
        Some(i) => (i + 1, &lines[i + 1..]),
        // The preview stopped inside a stream: any opener-shaped text here is
        // command output, not a wrapper.
        None => return None,
    };
    let offset = trailing_metadata_start(rest)?;
    let tail = &rest[offset..];
    // The formatter's metadata always carries a return code. Requiring it
    // keeps a literal `</stdout>` printed by the command from becoming the
    // wrapper boundary when the real closer is outside the preview.
    if !tail.iter().any(|line| is_return_opener(line)) {
        return None;
    }
    Some(base + offset)
}

/// A return-code/exit-code opener, complete or cut by the preview cap.
fn is_return_opener(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("<return_code") || trimmed.starts_with("<exit-code")
}

/// The first line of a metadata-only tail, if `lines` ends in metadata.
///
/// A leading metadata block followed by real output is not a tail; for example
/// `<return_code>1</return_code>\nreal output` keeps the output line. The scan
/// only commits once every remaining block is metadata.
fn trailing_metadata_start(lines: &[&str]) -> Option<usize> {
    fn opener(line: &str) -> Option<&'static str> {
        let trimmed = line.trim();
        // The preview cap can end in the middle of an opener (`<return_code`);
        // after a verified wrapper boundary that is still metadata.
        if trimmed.starts_with("<offload>") || trimmed == "<offload" {
            Some("</offload>")
        } else if is_return_opener(trimmed) {
            if trimmed.starts_with("<exit-code") {
                Some("</exit-code>")
            } else {
                Some("</return_code>")
            }
        } else {
            None
        }
    }

    let mut start = None;
    let mut i = 0;
    while i < lines.len() {
        if lines[i].trim().is_empty() {
            i += 1;
            continue;
        }
        let Some(close) = opener(lines[i]) else {
            start = None;
            i += 1;
            continue;
        };
        start.get_or_insert(i);
        if lines[i].contains(close) {
            i += 1;
            continue;
        }
        i += 1;
        while i < lines.len() && !lines[i].contains(close) {
            i += 1;
        }
        if i < lines.len() {
            i += 1;
        }
    }
    start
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

        ..Default::default()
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

/// How long an approval answer stands.
///
/// Two levels on purpose: a third, cross-ticket "always" would be a policy
/// rule, and aish already has one — the security policy's risk levels, in the
/// person's own policy file, where it can be seen and removed. A second,
/// invisible store of standing approvals would be a place authority hides.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    /// This call only.
    #[default]
    Once,
    /// The same tool and the same argument summary, for the rest of this
    /// ticket. A different target, or another ticket, asks again.
    Ticket,
}

impl ApprovalScope {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalScope::Once => "once",
            ApprovalScope::Ticket => "ticket",
        }
    }
}

impl std::str::FromStr for ApprovalScope {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "once" => Ok(ApprovalScope::Once),
            "ticket" => Ok(ApprovalScope::Ticket),
            other => Err(format!("unknown approval scope: {other}")),
        }
    }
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
            ..Default::default()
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

            ..Default::default()
        };
        let line = serde_json::to_string(&block).unwrap();
        assert_eq!(
            line,
            r#"{"kind":"tool_result","text":"out","tool":"bash","ok":true,"at":3}"#
        );
        assert_eq!(serde_json::from_str::<OutputBlock>(&line).unwrap(), block);
    }
}

#[cfg(test)]
mod tool_output_tests {
    use super::*;

    /// Live, a three-line preview spent one line on `<stdout>` and two on
    /// `bash: warning: setlocale: …`: the card showed no result at all.
    #[test]
    fn framing_and_locale_noise_do_not_cost_result_lines() {
        let raw = "<stdout>\nbash: warning: setlocale: LC_ALL: cannot change locale (C.UTF-8)\n\
                   httpd.service\ndisabled\n</stdout>\n<return_code>0</return_code>";
        assert_eq!(
            clean_tool_output(raw, TOOL_RESULT_LINES),
            "httpd.service\ndisabled"
        );
    }

    #[test]
    fn a_tag_with_its_value_on_one_line_is_framing_too() {
        let raw = "<return_code>1</return_code>\nreal output";
        assert_eq!(clean_tool_output(raw, TOOL_RESULT_LINES), "real output");
    }

    /// Trailing wrapper metadata is not result text, even when the command
    /// output itself is one short line.
    #[test]
    fn return_code_and_offload_metadata_are_not_result_lines() {
        let raw = "<stdout>\nSHORT_OK\n</stdout>\n<return_code>\n0\n</return_code>\n\
                   <offload>\n{\"reason\":\"below_threshold\",\"status\":\"inline\"}\n</offload>";
        assert_eq!(clean_tool_output(raw, TOOL_RESULT_LINES), "SHORT_OK");
    }

    /// A literal metadata opener inside stdout is command output.
    #[test]
    fn a_literal_offload_opener_inside_stdout_is_kept() {
        let raw = "<stdout>\nhead\nliteral <offload>TAIL\nend\n</stdout>\n\
                   <return_code>\n0\n</return_code>";
        assert_eq!(
            clean_tool_output(raw, TOOL_RESULT_LINES),
            "head\nliteral <offload>TAIL\nend"
        );
    }

    /// A preview cut inside the trailing metadata still drops that metadata.
    #[test]
    fn incomplete_trailing_metadata_is_dropped() {
        let raw = "<stdout>\nSHORT_OK\n</stdout>\n<return_code>\n0";
        assert_eq!(clean_tool_output(raw, TOOL_RESULT_LINES), "SHORT_OK");
    }

    /// A literal closer inside stdout is not the wrapper boundary when the
    /// real closer is outside the preview.
    #[test]
    fn a_literal_stream_closer_does_not_start_metadata() {
        let raw = format!(
            "<stdout>\nhead\n</stdout>\n<offload>\n{}\n",
            "x".repeat(600)
        );
        let out = clean_tool_output(&raw, TOOL_RESULT_LINES);
        assert!(out.contains("head"), "head kept: {out}");
        assert!(
            out.contains(&"x".repeat(600)),
            "stdout after the literal closer kept"
        );
    }

    /// An unwrapped result whose body looks like metadata is still output.
    #[test]
    fn an_unwrapped_metadata_looking_result_is_kept() {
        let raw = "<offload>data</offload>";
        assert_eq!(clean_tool_output(raw, TOOL_RESULT_LINES), raw);
        let exit = "<exit-code>1</exit-code>";
        assert_eq!(clean_tool_output(exit, TOOL_RESULT_LINES), exit);
        // Existing framing removal keeps the value of an unwrapped code block.
        assert_eq!(
            clean_tool_output("<return_code>\n1\n</return_code>", TOOL_RESULT_LINES),
            "1"
        );
    }

    #[test]
    fn a_bare_return_code_block_is_recognized() {
        assert!(is_bare_return_code("<return_code>\n0\n</return_code>"));
        assert!(is_bare_return_code("<return_code>7</return_code>"));
        assert!(is_bare_return_code(
            "<return_code>\n0\n</return_code>\n<offload>\n{\"status\":\"inline\"}\n</offload>"
        ));
        assert!(!is_bare_return_code("<exit-code>1</exit-code>"));
        assert!(!is_bare_return_code("real output"));
    }

    /// A preview cut in the middle of a return-code opener drops the fragment.
    #[test]
    fn an_incomplete_return_code_opener_after_the_wrapper_is_dropped() {
        let raw = format!("<stdout>\n{}\n</stdout>\n<return_code", "x".repeat(480));
        assert_eq!(clean_tool_output(&raw, TOOL_RESULT_LINES), "x".repeat(480));
    }

    /// Only the known tags: a result that is itself XML must survive.
    #[test]
    fn a_result_that_looks_like_xml_is_not_stripped() {
        let raw = "<config>\n<name>aish</name>\n</config>";
        assert_eq!(clean_tool_output(raw, TOOL_RESULT_LINES), raw);
    }

    #[test]
    fn nothing_informative_left_is_an_empty_card_not_a_blank_one() {
        let raw = "<stdout>\n</stdout>\n<return_code>0</return_code>";
        assert_eq!(clean_tool_output(raw, TOOL_RESULT_LINES), "");
    }

    #[test]
    fn leading_blank_lines_after_the_tags_are_dropped() {
        let raw = "<stdout>\n\n\nthe answer";
        assert_eq!(clean_tool_output(raw, TOOL_RESULT_LINES), "the answer");
    }

    /// Leading blanks are skipped before the line budget, so they cannot push
    /// real result lines out of the card.
    #[test]
    fn leading_blanks_do_not_spend_the_line_budget() {
        let raw = format!(
            "<stdout>\n{}first\nsecond\n</stdout>\n<return_code>\n0\n</return_code>",
            "\n".repeat(23)
        );
        assert_eq!(clean_tool_output(&raw, 2), "first\nsecond");
    }

    #[test]
    fn the_line_budget_applies_to_informative_lines_only() {
        let raw = "<stdout>\n1\n2\n3\n4\n</stdout>";
        assert_eq!(clean_tool_output(raw, 2), "1\n2");
    }

    #[test]
    fn one_line_collapses_whitespace_and_marks_an_elided_tail() {
        assert_eq!(one_line("a\n  b\tc", 40), "a b c");
        assert_eq!(one_line("abcdef", 3), "abc…");
        assert_eq!(one_line("abc", 3), "abc");
    }
}
