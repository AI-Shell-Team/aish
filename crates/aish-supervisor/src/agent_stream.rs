//! Turning an external agent's event stream into the transcript a worker has.
//!
//! A supervisor's own worker emits [`aish_core::LlmEvent`]s, so its thinking,
//! tool calls and results reach the panel as they happen. An external agent is
//! a child process whose *only* output used to be a file read after it exited,
//! which is why a forty-minute `omp` run looked like a single frozen line.
//!
//! These CLIs can print their own transcript as JSON lines (`omp --mode json`,
//! `codex exec --json`, `claude --output-format stream-json`), so this module
//! is the adapter: one line in, one normalized [`AgentEvent`] out. Everything
//! downstream — the block ring, the log, the final answer — is shared with the
//! in-process worker and does not know which agent produced the text.
//!
//! Three rules keep the adapter from becoming a second, worse answer path:
//!
//! 1. **Only verified shapes are parsed.** The `omp` mapping is against a
//!    recording of omp v18.8.3 (`tests/fixtures/omp_*.jsonl`); the `codex`
//!    mapping is against its documented event names and one real refusal; the
//!    `claude` adapter is a stub until a machine with it is calibrated.
//! 2. **Nothing is silently dropped.** A line this build does not understand
//!    becomes [`AgentEvent::Raw`] and is shown as a `Status` block, and an agent
//!    that ignores JSON mode entirely produces zero events, which the caller
//!    treats as "use the old text path".
//! 3. **The last message wins.** An answer is the last assistant text after the
//!    last tool call, which is what both agents actually print at the end.

use std::time::{Duration, Instant};

use aish_core::{record_block, record_delta, BlockKind, OutputBlock, WorkerBlocks};
use serde_json::Value;

use crate::agents::Agent;

/// How long a streamed text block may accumulate before it is published.
pub const STREAM_FLUSH_INTERVAL: Duration = Duration::from_millis(100);

/// How many bytes force a publication before the interval elapses.
pub const STREAM_FLUSH_BYTES: usize = 240;

/// Longest tool-result preview kept in a block.
const RESULT_PREVIEW_CHARS: usize = 2000;

/// How many result lines a block keeps.
///
/// The ring's own cap ([`aish_core::TOOL_RESULT_LINES`]), not a second number:
/// this used to be 16 against the ring's 24, so a long `omp --help` could be
/// unfolded only as far as the smaller of the two and the rest was unreachable
/// from the panel.
const RESULT_PREVIEW_LINES: usize = aish_core::TOOL_RESULT_LINES;

/// One normalized event from an external agent's stream.
///
/// The shape deliberately mirrors what the block ring needs rather than any one
/// agent's JSON: a parser's job is to absorb the differences, and doing it here
/// is what lets the transcript, the log and the final answer share one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    /// A chunk of the model's reasoning.
    Thinking {
        /// The delta, not the accumulated text.
        text: String,
    },
    /// A chunk of assistant prose.
    Text {
        /// The delta, not the accumulated text.
        text: String,
    },
    /// What the person asked the agent to do.
    ///
    /// An external agent replays the request it was given as a message of its
    /// own, which is the only place the question survives: the supervisor's
    /// prompt reaches the child on argv, never on a stream. Carrying it keeps
    /// the transcript a conversation rather than a monologue.
    User {
        /// The whole request, not a delta: an agent states it once.
        text: String,
    },
    /// A tool call is about to run.
    ToolStart {
        /// The tool's name.
        name: String,
        /// One line of arguments (a command, a path, a pattern), truncated for
        /// display.
        target: String,
        /// The full, untruncated argument text this call was derived from, used
        /// to extract artifacts without losing their path or redirect.
        source: String,
        /// The agent's own one-line reason, when it gives one.
        intent: String,
        /// Stable fingerprint of the full arguments, for loop detection.
        fingerprint: String,
    },
    /// A tool call finished.
    ToolEnd {
        /// The tool's name.
        name: String,
        /// Whether it succeeded.
        ok: bool,
        /// The head of its output.
        preview: String,
    },
    /// The agent's final answer, when it states one explicitly.
    Final {
        /// The answer text.
        text: String,
    },
    /// A line this build does not understand, kept so nothing is lost.
    Raw(String),
}

impl AgentEvent {
    /// The plain line this event contributes to the HUD ring, if any.
    ///
    /// The line ring stays for the HUD, the log and `Ctrl+O`; the block ring is
    /// the transcript. Deltas go to the block ring only — one line per token
    /// would evict the whole turn from a 200-line window, which is exactly the
    /// defect the block channel exists to avoid.
    pub fn plain_line(&self) -> Option<String> {
        match self {
            // A request is already the first thing the HUD shows for a ticket
            // (the dispatch line), so a second copy here would repeat it.
            AgentEvent::Thinking { .. } | AgentEvent::Text { .. } | AgentEvent::User { .. } => None,
            AgentEvent::ToolStart { name, target, .. } => Some(if target.is_empty() {
                format!("→ {name} …")
            } else {
                format!("→ {name} · {target} …")
            }),
            AgentEvent::ToolEnd { name, ok, preview } => {
                let mark = if *ok { "✓" } else { "✗" };
                let head = preview
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or("")
                    .trim();
                Some(if head.is_empty() {
                    format!("{mark} {name}")
                } else {
                    format!("{mark} {name} · {head}")
                })
            }
            // The answer is a block, not a line: the ticket's window already
            // receives it once when the turn reports, and a second copy pushed
            // here would show it twice.
            AgentEvent::Final { .. } => None,
            // A machine-readable event kept for the transcript is not a line a
            // person reads: the HUD would show raw JSON beside the card the
            // block ring already drew. A text-mode line (no JSON envelope) is
            // exactly what the HUD is for.
            AgentEvent::Raw(line) => {
                let line = line.trim_end();
                let machine = line.trim_start().starts_with('{');
                (!line.is_empty() && !machine).then(|| line.to_string())
            }
        }
    }
}

/// Parse one stdout line from `agent`.
///
/// `None` means "this line carries nothing for the transcript" — either the
/// line is blank, or the agent is not speaking JSON at all. The caller counts
/// events: zero of them is how "the agent ignored JSON mode" is detected, and
/// that is what selects the text fallback.
pub fn parse_line(agent: Agent, line: &str) -> Option<AgentEvent> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    match agent {
        Agent::Omp => parse_omp(line),
        Agent::Codex => parse_codex(line),
        // TODO(unverified): claude was not installed on the machine this was
        // written on, so its `--output-format stream-json` envelope is
        // unconfirmed. Until it is calibrated against a real run, every line is
        // kept verbatim (a `Status` block, so nothing disappears) and the
        // answer comes from [`raw_answer`]. The advertised shape is an
        // assistant message per turn plus a final `{"type":"result",…}`.
        Agent::Claude => Some(AgentEvent::Raw(line.to_string())),
        // These run in text mode; there is no event stream to parse.
        Agent::Aish | Agent::AishExec | Agent::Opencode | Agent::Pi => None,
    }
}

/// The answer an event stream states, or `None` when it states none.
///
/// Order matters: an explicit [`AgentEvent::Final`] is authoritative, and
/// otherwise the answer is the last run of prose after the last tool call —
/// which is where both `omp` and `codex` put it. The earlier prose describes
/// what the agent was about to do, not what it did.
pub fn final_text(_agent: Agent, accumulated: &[AgentEvent]) -> Option<String> {
    if let Some(text) = accumulated.iter().rev().find_map(|event| match event {
        AgentEvent::Final { text } if !text.trim().is_empty() => Some(text.clone()),
        _ => None,
    }) {
        return Some(text);
    }
    let tail = join_text_after_last_tool(accumulated);
    if !tail.is_empty() {
        return Some(tail);
    }
    // No tool calls at all: every text event is assistant prose. A `User`
    // event is the request, never part of an answer.
    let all: String = accumulated
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let all = all.trim();
    (!all.is_empty()).then(|| all.to_string())
}

/// The concatenated prose since the last tool boundary.
fn join_text_after_last_tool(events: &[AgentEvent]) -> String {
    let mut pieces: Vec<&str> = Vec::new();
    for event in events.iter().rev() {
        match event {
            AgentEvent::Text { text } => pieces.push(text),
            AgentEvent::Thinking { .. } | AgentEvent::Raw(_) => {}
            // A request is a turn boundary, not prose to concatenate: text
            // before it answered a different question, so folding it into the
            // tail would make the answer a blend of two turns.
            AgentEvent::User { .. }
            | AgentEvent::ToolStart { .. }
            | AgentEvent::ToolEnd { .. }
            | AgentEvent::Final { .. } => break,
        }
    }
    pieces.reverse();
    pieces.concat().trim().to_string()
}

/// The answer from a stream this build could not parse.
///
/// Reached when an agent printed no recognizable events at all, which covers
/// two cases: an agent in text mode (where [`crate::agents::answer_of`] is the
/// answer) and the uncalibrated Claude adapter (whose documented result
/// envelope is scanned here rather than through [`parse_line`]).
pub fn raw_answer(agent: Agent, raw: &str) -> String {
    if agent == Agent::Claude {
        if let Some(answer) = claude_result_envelope(raw) {
            return answer;
        }
    }
    crate::agents::answer_of(raw)
}

/// The `result` of a documented `{"type":"result",…}` envelope.
///
/// TODO(unverified): unconfirmed shape; conservative by construction — a line
/// that does not carry a non-empty `result` string is ignored, so a real stream
/// that writes this envelope gets its answer and anything else falls through.
fn claude_result_envelope(raw: &str) -> Option<String> {
    let mut found = None;
    for line in raw.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("result") {
            continue;
        }
        if let Some(text) = value.get("result").and_then(Value::as_str) {
            let text = text.trim();
            if !text.is_empty() {
                found = Some(text.to_string());
            }
        }
    }
    found
}

/// Map parsed events into a ticket's block ring, coalescing deltas.
///
/// One tap per external agent run. It owns the batching state so the caller
/// only has to feed it events, and the batching rule is the same one
/// `aish-supervisor-exec::blocks` applies to an in-process worker: publish at
/// most every [`STREAM_FLUSH_INTERVAL`], or sooner at
/// [`STREAM_FLUSH_BYTES`], and replace the open block rather than appending.
pub struct BlockTap {
    blocks: Option<WorkerBlocks>,
    ticket: String,
    thinking: String,
    thinking_published: usize,
    text: String,
    text_published: usize,
    last_flush: Instant,
    /// The text of the most recent closed/streamed block, so a `Final` that
    /// repeats it does not appear twice on the board.
    last_text: String,
}

impl BlockTap {
    /// A tap that writes into `blocks` for `ticket`.
    pub fn new(blocks: Option<WorkerBlocks>, ticket: &str) -> Self {
        Self {
            blocks,
            ticket: ticket.to_string(),
            thinking: String::new(),
            thinking_published: 0,
            text: String::new(),
            text_published: 0,
            last_flush: Instant::now(),
            last_text: String::new(),
        }
    }

    /// Feed one event.
    pub fn push(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::Thinking { text } => {
                if !self.text.is_empty() {
                    self.close_text();
                }
                self.thinking.push_str(text);
                self.maybe_publish_thinking(Instant::now());
            }
            AgentEvent::Text { text } => {
                if !self.thinking.is_empty() {
                    self.close_thinking();
                }
                self.text.push_str(text);
                self.maybe_publish_text(Instant::now());
            }
            AgentEvent::User { text } => {
                // A request opens a turn, so whatever the model was streaming
                // belongs to the previous one and has to close first.
                self.close_all();
                let text = text.trim();
                if text.is_empty() || text == self.last_text.trim() {
                    return;
                }
                self.last_text = text.to_string();
                self.block(BlockKind::User, "", text, None);
            }
            AgentEvent::ToolStart {
                name,
                target,
                intent,
                fingerprint,
                ..
            } => {
                self.close_all();
                let detail = if target.is_empty() {
                    intent.clone()
                } else if intent.is_empty() || intent == target {
                    target.clone()
                } else {
                    format!("{target} · {intent}")
                };
                self.block_with_fingerprint(BlockKind::ToolCall, name, &detail, None, fingerprint);
            }
            AgentEvent::ToolEnd { name, ok, preview } => {
                self.close_all();
                self.block(BlockKind::ToolResult, name, preview, Some(*ok));
            }
            AgentEvent::Final { text } => {
                self.close_all();
                let text = text.trim();
                if text.is_empty() || text == self.last_text.trim() {
                    return;
                }
                self.last_text = text.to_string();
                self.block(BlockKind::Text, "", text, None);
            }
            AgentEvent::Raw(line) => {
                self.close_all();
                self.block(BlockKind::Status, "", line, None);
            }
        }
    }

    /// Publish whatever is still buffered and close the open blocks.
    ///
    /// Needed at the end of a run: the last delta of a short answer is usually
    /// younger than the flush interval, and dropping it would lose the tail of
    /// the very message a person is reading.
    pub fn finish(&mut self) {
        self.close_all();
    }

    /// The blocks published so far, for a caller that wants to assert on them.
    pub fn blocks(&self) -> Option<&WorkerBlocks> {
        self.blocks.as_ref()
    }

    fn publish(&mut self, kind: BlockKind, replace: bool, text: &str) {
        if let Some(blocks) = self.blocks.as_ref() {
            record_delta(blocks, &self.ticket, kind, replace, text);
        }
    }

    fn block(&mut self, kind: BlockKind, tool: &str, text: &str, ok: Option<bool>) {
        self.block_with_fingerprint(kind, tool, text, ok, "");
    }

    fn block_with_fingerprint(
        &mut self,
        kind: BlockKind,
        tool: &str,
        text: &str,
        ok: Option<bool>,
        fingerprint: &str,
    ) {
        // The store is what the panel later paints, so the card's rules are
        // applied here rather than at draw time: a result keeps its first few
        // informative lines, while a call opener and a status line are one
        // line by construction. An unbounded preview would also sit in the ring
        // at whatever size the tool returned.
        let cleaned = match kind {
            BlockKind::ToolResult => {
                aish_core::clean_tool_output(text, aish_core::TOOL_RESULT_LINES)
            }
            BlockKind::ToolCall | BlockKind::Status => {
                aish_core::one_line(text, aish_core::TOOL_TARGET_CHARS)
            }
            _ => text.trim_end().to_string(),
        };
        let text = cleaned.as_str();
        if text.trim().is_empty() && kind != BlockKind::Status {
            return;
        }
        self.last_text = text.to_string();
        let Some(blocks) = self.blocks.as_ref() else {
            return;
        };
        record_block(
            blocks,
            &self.ticket,
            OutputBlock {
                kind,
                text: text.to_string(),
                tool: tool.to_string(),
                ok,
                at: unix_secs(),
                fingerprint: fingerprint.to_string(),

                ..Default::default()
            },
        );
    }

    fn maybe_publish_thinking(&mut self, now: Instant) {
        let grown = self.thinking.len() - self.thinking_published;
        if grown == 0 {
            return;
        }
        if now.duration_since(self.last_flush) < STREAM_FLUSH_INTERVAL
            && grown < STREAM_FLUSH_BYTES
            && self.thinking_published > 0
        {
            return;
        }
        let replace = self.thinking_published > 0;
        let text = self.thinking.clone();
        self.publish(BlockKind::Thinking, replace, &text);
        self.thinking_published = text.len();
        self.last_flush = now;
    }

    fn maybe_publish_text(&mut self, now: Instant) {
        let grown = self.text.len() - self.text_published;
        if grown == 0 {
            return;
        }
        if now.duration_since(self.last_flush) < STREAM_FLUSH_INTERVAL
            && grown < STREAM_FLUSH_BYTES
            && self.text_published > 0
        {
            return;
        }
        let replace = self.text_published > 0;
        let text = self.text.clone();
        self.publish(BlockKind::Text, replace, &text);
        self.text_published = text.len();
        self.last_flush = now;
    }

    fn close_thinking(&mut self) {
        if self.thinking.len() > self.thinking_published {
            let replace = self.thinking_published > 0;
            let text = std::mem::take(&mut self.thinking);
            self.publish(BlockKind::Thinking, replace, &text);
            self.last_text = text.trim_end().to_string();
        }
        self.thinking.clear();
        self.thinking_published = 0;
    }

    fn close_text(&mut self) {
        if self.text.len() > self.text_published {
            let replace = self.text_published > 0;
            let text = std::mem::take(&mut self.text);
            self.publish(BlockKind::Text, replace, &text);
            self.last_text = text.trim_end().to_string();
        }
        self.text.clear();
        self.text_published = 0;
    }

    fn close_all(&mut self) {
        self.close_thinking();
        self.close_text();
    }
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Append one plain line to a ticket's HUD ring.
///
/// The same ring [`aish_core::WorkerOutput`] the in-process worker fills: the
/// HUD, the log and `Ctrl+O` read lines and the inspector reads blocks, so both
/// projections are written from one event stream. The text is reduced with the
/// crate's own [`crate::agents::clean`], because a text-mode agent colours its
/// output and an escape sequence is not part of a line a person reads. Blank
/// lines carry nothing here (structure lives in the block ring) and the ring is
/// bounded by [`aish_core::WORKER_OUTPUT_LINES`].
///
/// This is deliberately *not* a copy of the executor's `record_output`: that one
/// collapses blank runs in a multi-line capture, while this one receives
/// already-summarized single lines from [`AgentEvent::plain_line`].
pub fn record_output_line(output: &aish_core::WorkerOutput, ticket: &str, line: &str) {
    let cleaned = crate::agents::clean(line);
    let line = cleaned.trim_end();
    if line.trim().is_empty() {
        return;
    }
    let mut guard = output.lock();
    let buf = guard.entry(ticket.to_string()).or_default();
    buf.push_back(line.to_string());
    while buf.len() > aish_core::WORKER_OUTPUT_LINES {
        buf.pop_front();
    }
}

// ---------------------------------------------------------------------------
// omp
// ---------------------------------------------------------------------------

/// One line of `omp -p --mode json` output.
///
/// Shapes are from a recording of omp v18.8.3 (see the fixtures): a
/// `message_update` carries one `assistantMessageEvent` delta, a
/// `tool_execution_start`/`_end` pair brackets every tool call with its args and
/// result, and `turn_end`/`agent_end` carry the assistant message that closed
/// the turn.
fn parse_omp(line: &str) -> Option<AgentEvent> {
    let value: Value = serde_json::from_str(line).ok()?;
    let kind = value.get("type").and_then(Value::as_str)?;
    match kind {
        "message_update" => {
            let event = value.get("assistantMessageEvent")?;
            let sub = event.get("type").and_then(Value::as_str)?;
            let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
            match sub {
                // `thinking_delta` / `text_delta` are the streaming halves;
                // the corresponding `_start`/`_end` events carry no new text.
                "thinking_delta" => Some(AgentEvent::Thinking {
                    text: delta.to_string(),
                }),
                "text_delta" => Some(AgentEvent::Text {
                    text: delta.to_string(),
                }),
                // The call is announced here, but `tool_execution_start` right
                // after it carries the same name, args and intent for the call
                // that actually runs; emitting both would double every card.
                "toolcall_end" => None,
                _ => None,
            }
        }
        "tool_execution_start" => {
            let name = value
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let args = value.get("args");
            let target = args.map(arg_target).unwrap_or_default();
            let source = arg_source(args, &target);
            let intent = value
                .get("intent")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some(AgentEvent::ToolStart {
                name,
                target,
                source,
                intent,
                fingerprint: args_fingerprint(args),
            })
        }
        "tool_execution_end" => {
            let name = value
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let ok = !value
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let preview = value.get("result").map(result_preview).unwrap_or_default();
            Some(AgentEvent::ToolEnd { name, ok, preview })
        }
        "turn_end" => final_message(&value).map(|text| AgentEvent::Final { text }),
        "agent_end" => value
            .get("messages")
            .and_then(Value::as_array)
            .and_then(|messages| {
                messages
                    .iter()
                    .rev()
                    .filter_map(message_text)
                    .find(|text| !text.trim().is_empty())
            })
            .map(|text| AgentEvent::Final { text }),
        // Structural chatter: the session opened, a turn started, a tool was
        // still running, or its arguments were still streaming. None of it is
        // news for the transcript, and a raw line per delta flooded the panel
        // with `{"type":"tool_stream_update",…}` while an edit was written.
        "session"
        | "agent_start"
        | "turn_start"
        | "tool_execution_update"
        | "tool_stream_update"
        | "thinking_level_changed" => None,
        // `message_start` and `message_end` carry the same message, so only one
        // of them may report it or the transcript shows the request twice.
        "message_start" => user_message(&value).map(|text| AgentEvent::User { text }),
        "message_end" => None,
        // TODO(calibrate): an event this build has never seen is shown rather
        // than dropped, so a new omp release degrades to visible text.
        _ => Some(AgentEvent::Raw(line.to_string())),
    }
}

/// The person's request, when `value` wraps a user message.
///
/// omp replays the prompt it was given as a message of its own, which is the
/// only place the question survives: the supervisor hands the prompt to the
/// child on argv, so nothing else in the stream states what was asked.
fn user_message(value: &Value) -> Option<String> {
    let message = value.get("message")?;
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let text = content_text(message.get("content")?)?;
    (!text.trim().is_empty()).then_some(text)
}

/// The assistant text of a `turn_end` message, if the turn produced any.
fn final_message(value: &Value) -> Option<String> {
    let message = value.get("message")?;
    let text = message_text(message)?;
    (!text.trim().is_empty()).then_some(text)
}

/// The text content of one omp message object.
fn message_text(message: &Value) -> Option<String> {
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    content_text(message.get("content")?)
}

/// The text of a message `content` field, in either shape omp writes it.
///
/// A bare string, or an array of typed parts whose `text` ones are joined.
/// Non-text parts (a tool call, an image) contribute nothing here; they reach
/// the transcript as their own blocks.
fn content_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let text: String = items
                .iter()
                .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect();
            Some(text)
        }
        _ => None,
    }
}

/// One line naming a tool call's target, from its arguments.
fn arg_target(args: &Value) -> String {
    match args {
        Value::Object(map) => {
            for key in ["command", "path", "file_path", "pattern", "query", "url"] {
                if let Some(value) = map.get(key).and_then(Value::as_str) {
                    if !value.trim().is_empty() {
                        return summarize(value);
                    }
                }
            }
            summarize(&args.to_string())
        }
        other => summarize(&other.to_string()),
    }
}

/// The full argument text a tool call was derived from, for artifact
/// extraction.
///
/// The display target is summarized and can lose a long path or a redirect
/// after the first 120 characters, so writes derive their artifacts from this
/// untruncated source instead. `command` wins for shell calls; file tools fall
/// back to their full `path`/`file_path`; anything else keeps the target.
///
/// Blankness is tested after trimming, but the original value is returned:
/// escaped whitespace at the end of a command or path is significant (for
/// example `printf x > result.txt\ ` writes `result.txt `).
fn arg_source(args: Option<&Value>, target: &str) -> String {
    if let Some(map) = args.and_then(Value::as_object) {
        for key in ["command", "path", "file_path"] {
            if let Some(value) = map.get(key).and_then(Value::as_str) {
                if !value.trim().is_empty() {
                    return value.to_string();
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
    }
    target.to_string()
}

/// Stable hash of full tool arguments, used to tell two edits of the same file
/// apart for loop detection without copying their contents into display text.
pub fn args_fingerprint(args: Option<&Value>) -> String {
    args.map(|value| fingerprint_text(&value.to_string()))
        .unwrap_or_default()
}

pub(crate) fn fingerprint_text(text: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// The head of a tool result, for the card under the call.
fn result_preview(result: &Value) -> String {
    if let Some(text) = result.get("content").and_then(Value::as_str) {
        return head(text);
    }
    if let Some(text) = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
    {
        return head(text);
    }
    if let Some(text) = result
        .pointer("/details/displayContent/text")
        .and_then(Value::as_str)
    {
        return head(text);
    }
    if let Some(text) = result.get("text").and_then(Value::as_str) {
        return head(text);
    }
    String::new()
}

// ---------------------------------------------------------------------------
// codex
// ---------------------------------------------------------------------------

/// One line of `codex exec --json` output.
///
/// The event *names* are codex's documented JSONL shape; the payload fields
/// below are the subset a refusal actually showed on this machine
/// (`tests/fixtures/codex_refused.jsonl`), so anything else is kept as a
/// `Status` line and marked for calibration rather than guessed at.
fn parse_codex(line: &str) -> Option<AgentEvent> {
    let value: Value = serde_json::from_str(line).ok()?;
    let kind = value.get("type").and_then(Value::as_str)?;
    match kind {
        "thread.started" | "turn.started" => None,
        "item.started" => {
            let item = value.get("item")?;
            match item.get("type").and_then(Value::as_str) {
                Some("command_execution") => {
                    let command = item.get("command").and_then(Value::as_str).unwrap_or("");
                    Some(AgentEvent::ToolStart {
                        name: "bash".to_string(),
                        target: summarize(command),
                        source: command.to_string(),
                        intent: String::new(),
                        fingerprint: fingerprint_text(command),
                    })
                }
                // TODO(calibrate): item types this build has not seen start;
                // kept visible rather than dropped.
                _ => Some(AgentEvent::Raw(line.to_string())),
            }
        }
        "item.completed" => {
            let item = value.get("item")?;
            match item.get("type").and_then(Value::as_str) {
                // The final assistant message. Codex states it whole rather
                // than as deltas, so it is one `Text` event.
                Some("agent_message") => Some(AgentEvent::Text {
                    text: item
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                }),
                Some("reasoning") => Some(AgentEvent::Thinking {
                    text: item
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                }),
                Some("command_execution") => Some(AgentEvent::ToolEnd {
                    name: "bash".to_string(),
                    ok: item.get("exit_code").and_then(Value::as_i64) == Some(0),
                    preview: item
                        .get("aggregated_output")
                        .and_then(Value::as_str)
                        .map(head)
                        .unwrap_or_default(),
                }),
                Some("file_change") => Some(AgentEvent::ToolEnd {
                    name: "edit".to_string(),
                    ok: true,
                    preview: summarize(&item.to_string()),
                }),
                // Both the model-metadata warning and a refusal arrive as an
                // `error` item; the line is shown as it came.
                _ => Some(AgentEvent::Raw(line.to_string())),
            }
        }
        // TODO(calibrate): `item.updated` carries running output whose exact
        // field names are unconfirmed; it is not shown rather than guessed.
        "item.updated" => None,
        "error" => Some(AgentEvent::Raw(line.to_string())),
        "turn.failed" => Some(AgentEvent::Raw(line.to_string())),
        // TODO(calibrate): an unknown codex event is kept visible.
        _ => Some(AgentEvent::Raw(line.to_string())),
    }
}

// ---------------------------------------------------------------------------
// small text helpers
// ---------------------------------------------------------------------------

/// Collapse whitespace and cap a value at one panel line.
fn summarize(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut summary: String = one_line.chars().take(120).collect();
    if one_line.chars().count() > 120 {
        summary.push('…');
    }
    summary
}

/// The head of a tool result: enough lines to recognise the output, bounded.
fn head(text: &str) -> String {
    let trimmed = text.trim_matches('\n');
    let mut out = String::new();
    let mut truncated = false;
    for (index, line) in trimmed.lines().enumerate() {
        if index >= RESULT_PREVIEW_LINES {
            truncated = true;
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line.trim_end());
        if out.chars().count() >= RESULT_PREVIEW_CHARS {
            truncated = true;
            break;
        }
    }
    if out.chars().count() > RESULT_PREVIEW_CHARS {
        out = out.chars().take(RESULT_PREVIEW_CHARS).collect();
        truncated = true;
    }
    if truncated {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The recorded tool/session/final stream, with the thinking events that
    /// omp v18.8.3 emits for a reasoning model spliced in (the shapes are the
    /// verified ones from the plan: `thinking_start` / `thinking_delta` /
    /// `thinking_end`).
    const OMP_TOOL: &str = include_str!("../tests/fixtures/omp_tool.jsonl");
    /// A real one-word capture: the smallest thing omp can print.
    const OMP_TEXT: &str = include_str!("../tests/fixtures/omp_text.jsonl");
    /// A real `codex exec --json` run on a machine with no key.
    const CODEX_REFUSED: &str = include_str!("../tests/fixtures/codex_refused.jsonl");

    fn parse_all(agent: Agent, raw: &str) -> Vec<AgentEvent> {
        raw.lines()
            .filter_map(|line| parse_line(agent, line))
            .collect()
    }

    #[test]
    fn the_recorded_omp_stream_becomes_calls_results_and_a_final_answer() {
        let events = parse_all(Agent::Omp, OMP_TOOL);
        let kinds: Vec<&'static str> = events
            .iter()
            .map(|event| match event {
                AgentEvent::Thinking { .. } => "thinking",
                AgentEvent::Text { .. } => "text",
                AgentEvent::User { .. } => "user",
                AgentEvent::ToolStart { .. } => "tool_start",
                AgentEvent::ToolEnd { .. } => "tool_end",
                AgentEvent::Final { .. } => "final",
                AgentEvent::Raw(_) => "raw",
            })
            .collect();
        // The request the agent replays, then two calls each bracketed; then
        // the final assistant turn streams its prose and states it twice
        // (`turn_end`, `agent_end`).
        assert_eq!(
            &kinds[..5],
            ["user", "tool_start", "tool_start", "tool_end", "tool_end"]
        );
        assert_eq!(&kinds[kinds.len() - 2..], ["final", "final"], "{kinds:?}");
        assert!(
            kinds[5..kinds.len() - 2].iter().all(|kind| *kind == "text"),
            "only prose between the last tool and the final answer: {kinds:?}"
        );

        let first = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::ToolStart { name, target, .. } => Some((name, target)),
                _ => None,
            })
            .expect("a tool call");
        assert_eq!(first.0, "read");
        assert_eq!(first.1, "target.txt");

        let result = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::ToolEnd { name, ok, preview } if name == "read" => Some((ok, preview)),
                _ => None,
            })
            .expect("a tool result");
        assert!(result.0, "the recorded read succeeded");
        assert_eq!(result.1, "hello\nworld");

        // The answer is the final message, not the JSON envelope around it.
        assert_eq!(
            final_text(Agent::Omp, &events).as_deref(),
            Some("target.txt has 2 lines. `echo done` output: done")
        );
    }

    /// What the ring stores is what the panel paints, so the card's rules are
    /// applied at record time.
    ///
    /// Live, a three-line preview spent one line on `<stdout>` and two on
    /// `bash: warning: setlocale: …`, and the card showed no result at all.
    #[test]
    fn a_result_is_stored_without_framing_and_at_card_size() {
        let blocks = std::sync::Arc::new(parking_lot::Mutex::new(Default::default()));
        let mut tap = BlockTap::new(Some(std::sync::Arc::clone(&blocks)), "tk");
        tap.push(&AgentEvent::ToolEnd {
            name: "bash".to_string(),
            ok: true,
            preview: "<stdout>\nbash: warning: setlocale: LC_ALL: cannot change locale\n\
                      httpd.service\ndisabled\n</stdout>\n<return_code>0</return_code>"
                .to_string(),
        });
        tap.finish();
        let guard = blocks.lock();
        let ring = guard.get("tk").expect("a transcript");
        assert_eq!(ring[0].text, "httpd.service\ndisabled");

        // A long command is one line, so the panel's head never wraps into a
        // paragraph of its own.
        let long = std::sync::Arc::new(parking_lot::Mutex::new(Default::default()));
        let mut tap = BlockTap::new(Some(std::sync::Arc::clone(&long)), "tk");
        tap.push(&AgentEvent::ToolStart {
            name: "bash".to_string(),
            target: "ssh root@host 'x'\n".repeat(40),
            source: String::new(),
            intent: String::new(),
            fingerprint: String::new(),
        });
        tap.finish();
        let guard = long.lock();
        let ring = guard.get("tk").expect("a transcript");
        assert!(!ring[0].text.contains('\n'), "{:?}", ring[0].text);
        assert!(ring[0].text.ends_with('…'), "{:?}", ring[0].text);
    }

    #[test]
    fn a_long_path_target_is_summarized_but_its_source_stays_complete() {
        let long_path = format!("/workspace/{}/report.txt", "a".repeat(140));
        assert!(long_path.chars().count() > 120);
        for key in ["path", "file_path"] {
            let mut args = serde_json::Map::new();
            args.insert(key.to_string(), Value::String(long_path.clone()));
            let line = serde_json::json!({
                "type": "tool_execution_start",
                "toolName": "write",
                "args": Value::Object(args),
            })
            .to_string();
            match parse_line(Agent::Omp, &line) {
                Some(AgentEvent::ToolStart { target, source, .. }) => {
                    assert!(
                        target.ends_with('…'),
                        "display target stays bounded: {target}"
                    );
                    assert!(target.chars().count() <= 121, "{target}");
                    assert_eq!(source, long_path, "a {key} source must stay complete");

                    let mut row = crate::session::SessionRow::new("tk", "omp", "task");
                    row.record_tool_with_source("write", target, source, None, 1);
                    assert_eq!(row.artifacts, vec![long_path.clone()]);
                    assert!(
                        row.tools[0].target.ends_with('…'),
                        "the tools ring keeps the display target"
                    );
                }
                other => panic!("expected ToolStart, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_long_command_source_keeps_its_repeated_spaces_and_redirect_artifact() {
        let artifact = "/tmp/reports/final-output.txt";
        let command = format!("printf '%s' {}    >    {artifact}", "x".repeat(140));
        let line = serde_json::json!({
            "type": "tool_execution_start",
            "toolName": "bash",
            "args": { "command": command },
        })
        .to_string();
        match parse_line(Agent::Omp, &line) {
            Some(AgentEvent::ToolStart { target, source, .. }) => {
                assert!(
                    target.ends_with('…'),
                    "command display stays summarized: {target}"
                );
                assert!(target.chars().count() <= 121, "{target}");
                assert_eq!(source, command, "source preserves the full command text");
                assert!(
                    source.contains("    >    "),
                    "repeated spaces survive in the source: {source:?}"
                );

                let mut row = crate::session::SessionRow::new("tk", "omp", "task");
                row.record_tool_with_source("bash", target, source, None, 1);
                assert_eq!(row.artifacts, vec![artifact.to_string()]);
            }
            other => panic!("expected ToolStart, got {other:?}"),
        }
    }

    #[test]
    fn a_command_source_preserves_trailing_escaped_whitespace() {
        let command = "printf x > result.txt\\ ";
        let line = serde_json::json!({
            "type": "tool_execution_start",
            "toolName": "bash",
            "args": { "command": command },
        })
        .to_string();
        match parse_line(Agent::Omp, &line) {
            Some(AgentEvent::ToolStart { target, source, .. }) => {
                assert_eq!(source, command, "trailing escaped space survives");
                assert!(
                    !target.ends_with(' '),
                    "display target remains summarized: {target:?}"
                );
                let mut row = crate::session::SessionRow::new("tk", "omp", "task");
                row.record_tool_with_source("bash", target, source, None, 1);
                assert_eq!(row.artifacts, vec!["result.txt ".to_string()]);
            }
            other => panic!("expected ToolStart, got {other:?}"),
        }
    }

    #[test]
    fn thinking_deltas_accumulate_into_one_block_before_the_first_tool() {
        // The verified omp reasoning shapes, spliced in front of the recorded
        // stream: two deltas, then the tool call.
        let thinking = concat!(
            r#"{"type":"message_update","assistantMessageEvent":{"type":"thinking_start","contentIndex":0}}"#,
            "\n",
            r#"{"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"Reading "}}"#,
            "\n",
            r#"{"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"the file"}}"#,
            "\n",
            r#"{"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"Reading the file"}}"#,
            "\n"
        );
        let raw = format!("{thinking}{OMP_TOOL}");
        let events = parse_all(Agent::Omp, &raw);
        assert_eq!(
            events.first(),
            Some(&AgentEvent::Thinking {
                text: "Reading ".to_string()
            })
        );
        let blocks = std::sync::Arc::new(parking_lot::Mutex::new(Default::default()));
        let mut tap = BlockTap::new(Some(std::sync::Arc::clone(&blocks)), "tk");
        for event in &events {
            tap.push(event);
        }
        tap.finish();
        let guard = blocks.lock();
        let ring = guard.get("tk").expect("a transcript");
        let kinds: Vec<BlockKind> = ring.iter().map(|block| block.kind).collect();
        assert_eq!(
            kinds,
            vec![
                BlockKind::Thinking,
                BlockKind::User,
                BlockKind::ToolCall,
                BlockKind::ToolCall,
                BlockKind::ToolResult,
                BlockKind::ToolResult,
                BlockKind::Text,
            ],
            "{kinds:?}"
        );
        assert_eq!(ring[0].text, "Reading the file");
        assert_eq!(ring[1].text, "Read target.txt and tell me in one line how many lines it has. Then run the command 'echo done' once.");
        assert_eq!(ring[4].ok, Some(true), "the recorded read succeeded");
        assert_eq!(ring[4].text, "hello\nworld");
    }

    #[test]
    fn the_request_is_reported_once_not_once_per_message_event() {
        // omp brackets every message with `message_start` and `message_end`,
        // carrying the same content in both. Reporting both would put the
        // request in the transcript twice, so only the start may speak.
        let raw = concat!(
            r#"{"type":"message_start","message":{"role":"user","content":[{"type":"text","text":"do it"}]}}"#,
            "\n",
            r#"{"type":"message_end","message":{"role":"user","content":[{"type":"text","text":"do it"}]}}"#,
            "\n"
        );
        let events = parse_all(Agent::Omp, raw);
        assert_eq!(
            events,
            vec![AgentEvent::User {
                text: "do it".to_string()
            }],
            "{events:?}"
        );
    }

    #[test]
    fn an_assistant_or_tool_message_is_not_reported_as_a_request() {
        for line in [
            r#"{"type":"message_start","message":{"role":"assistant","content":[{"type":"text","text":"sure"}]}}"#,
            r#"{"type":"message_start","message":{"role":"toolResult","content":[{"type":"text","text":"ok"}]}}"#,
        ] {
            assert_eq!(parse_line(Agent::Omp, line), None, "{line}");
        }
    }

    #[test]
    fn a_blank_request_is_not_reported() {
        let line = r#"{"type":"message_start","message":{"role":"user","content":[{"type":"text","text":"   "}]}}"#;
        assert_eq!(parse_line(Agent::Omp, line), None);
    }

    #[test]
    fn omp_streaming_and_level_chatter_stays_out_of_the_transcript() {
        // The regression: every one of these became a status block, so an edit
        // painted the panel with raw `tool_stream_update` JSON.
        for line in [
            r#"{"type":"tool_stream_update","toolCallId":"call_1","toolName":"edit"}"#,
            r#"{"type":"thinking_level_changed","level":"low"}"#,
            r#"{"type":"tool_execution_update","toolCallId":"call_1","toolName":"edit"}"#,
            r#"{"type":"turn_start"}"#,
        ] {
            assert_eq!(parse_line(Agent::Omp, line), None, "{line}");
        }
    }

    #[test]
    fn the_request_never_becomes_part_of_the_answer() {
        // A request is a turn boundary: prose before it answered a different
        // question, so the answer is the prose after it, not both joined.
        let events = vec![
            AgentEvent::Text {
                text: "stale".to_string(),
            },
            AgentEvent::User {
                text: "now this".to_string(),
            },
            AgentEvent::Text {
                text: "fresh".to_string(),
            },
        ];
        assert_eq!(
            final_text(Agent::Omp, &events).as_deref(),
            Some("fresh"),
            "the prose before the request must not leak into the answer"
        );
    }

    #[test]
    fn a_request_with_no_answer_yields_no_answer() {
        let events = vec![AgentEvent::User {
            text: "do it".to_string(),
        }];
        assert_eq!(final_text(Agent::Omp, &events), None);
    }

    #[test]
    fn a_one_word_answer_needs_no_tool_and_no_final_envelope() {
        let events = parse_all(Agent::Omp, OMP_TEXT);
        // `message_update` text deltas and the `turn_end` message.
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::Text { .. })));
        assert_eq!(final_text(Agent::Omp, &events).as_deref(), Some("READY"));
    }

    #[test]
    fn a_tool_result_falls_back_to_the_display_content() {
        // `bash` results on this machine carry no `content[0].text` in older
        // shapes; the display copy is the same text.
        let line = r#"{"type":"tool_execution_end","toolName":"bash","result":{"content":[],"details":{"displayContent":{"text":"done"}}},"isError":true}"#;
        assert_eq!(
            parse_line(Agent::Omp, line),
            Some(AgentEvent::ToolEnd {
                name: "bash".to_string(),
                ok: false,
                preview: "done".to_string(),
            })
        );
    }

    #[test]
    fn an_unknown_omp_event_is_kept_as_a_status_line() {
        let line = r#"{"type":"some_future_event","payload":1}"#;
        assert_eq!(
            parse_line(Agent::Omp, line),
            Some(AgentEvent::Raw(line.to_string()))
        );
        // …while structural chatter is not news.
        assert_eq!(
            parse_line(Agent::Omp, r#"{"type":"message_start","message":{}}"#),
            None
        );
    }

    #[test]
    fn recorded_codex_output_maps_refusals_and_answers() {
        // A real logged-out run: nothing but structural events and errors, so
        // the parser must keep the refusal and invent no answer.
        let events = parse_all(Agent::Codex, CODEX_REFUSED);
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, AgentEvent::Text { .. })),
            "a refused run has no assistant text: {events:?}"
        );
        assert!(
            events.iter().any(
                |event| matches!(event, AgentEvent::Raw(line) if line.contains("AISH_API_KEY"))
            ),
            "the refusal itself is kept: {events:?}"
        );
        assert!(final_text(Agent::Codex, &events).is_none());

        // The documented answer item.
        let line = r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"all green"}}"#;
        assert_eq!(
            parse_line(Agent::Codex, line),
            Some(AgentEvent::Text {
                text: "all green".to_string()
            })
        );
        // An unknown item type stays visible; a known-but-chatty event does not.
        let raw = r#"{"type":"item.completed","item":{"type":"mystery"}}"#;
        assert_eq!(
            parse_line(Agent::Codex, raw),
            Some(AgentEvent::Raw(raw.to_string()))
        );
        assert_eq!(
            parse_line(Agent::Codex, r#"{"type":"thread.started"}"#),
            None
        );
    }

    #[test]
    fn claude_lines_are_kept_verbatim_until_they_are_calibrated() {
        // TODO(unverified): the adapter is a stub; every line must survive.
        let line = r#"{"type":"result","subtype":"success","result":"done"}"#;
        assert_eq!(
            parse_line(Agent::Claude, line),
            Some(AgentEvent::Raw(line.to_string()))
        );
        // …and the documented envelope still yields the answer when the text
        // path falls back to it.
        assert_eq!(raw_answer(Agent::Claude, line), "done");
    }

    #[test]
    fn text_mode_output_parses_to_nothing() {
        // This is the signal the caller uses to keep the old answer path.
        for agent in [Agent::Omp, Agent::Codex] {
            for line in ["Working...", "EXTAGENT", "[1/3] reading files"] {
                assert_eq!(parse_line(agent, line), None, "{agent:?}: {line}");
            }
        }
    }

    #[test]
    fn the_final_answer_is_the_prose_after_the_last_tool() {
        let events = vec![
            AgentEvent::Text {
                text: "Let me look".to_string(),
            },
            AgentEvent::ToolStart {
                name: "bash".to_string(),
                target: "ls".to_string(),
                source: "ls".to_string(),
                intent: String::new(),
                fingerprint: String::new(),
            },
            AgentEvent::ToolEnd {
                name: "bash".to_string(),
                ok: true,
                preview: "a\nb".to_string(),
            },
            AgentEvent::Text {
                text: "Two ".to_string(),
            },
            AgentEvent::Text {
                text: "files".to_string(),
            },
        ];
        assert_eq!(
            final_text(Agent::Codex, &events).as_deref(),
            Some("Two files")
        );
        // An explicit final wins over the accumulated delta.
        let with_final = vec![
            AgentEvent::Text {
                text: "par".to_string(),
            },
            AgentEvent::Final {
                text: "partial".to_string(),
            },
        ];
        assert_eq!(
            final_text(Agent::Omp, &with_final).as_deref(),
            Some("partial")
        );
    }

    #[test]
    fn the_plain_line_mapping_matches_the_hud() {
        assert_eq!(
            AgentEvent::ToolStart {
                name: "bash".to_string(),
                target: "ls -la".to_string(),
                source: "ls -la".to_string(),
                intent: "listing".to_string(),
                fingerprint: String::new(),
            }
            .plain_line()
            .as_deref(),
            Some("→ bash · ls -la …")
        );
        assert_eq!(
            AgentEvent::ToolEnd {
                name: "bash".to_string(),
                ok: true,
                preview: "\ndone\nmore".to_string(),
            }
            .plain_line()
            .as_deref(),
            Some("✓ bash · done")
        );
        assert_eq!(
            AgentEvent::ToolEnd {
                name: "bash".to_string(),
                ok: false,
                preview: String::new(),
            }
            .plain_line()
            .as_deref(),
            Some("✗ bash")
        );
        // Deltas stay out of the 200-line ring.
        assert_eq!(
            AgentEvent::Thinking {
                text: "hm".to_string()
            }
            .plain_line(),
            None
        );
    }

    #[test]
    fn the_tap_does_not_duplicate_a_final_that_was_streamed() {
        let blocks = std::sync::Arc::new(parking_lot::Mutex::new(Default::default()));
        let mut tap = BlockTap::new(Some(std::sync::Arc::clone(&blocks)), "tk");
        tap.push(&AgentEvent::Text {
            text: "the answer".to_string(),
        });
        tap.push(&AgentEvent::Final {
            text: "the answer".to_string(),
        });
        tap.finish();
        let guard = blocks.lock();
        let ring = guard.get("tk").expect("a transcript");
        assert_eq!(ring.len(), 1, "{ring:?}");
        assert_eq!(ring[0].text, "the answer");
        assert_eq!(ring[0].kind, BlockKind::Text);
    }
}
