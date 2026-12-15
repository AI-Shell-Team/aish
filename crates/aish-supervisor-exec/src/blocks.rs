//! Coalescing a token stream into a few structured blocks.
//!
//! A model that streams emits a delta per token. Writing each one into a ring
//! (or onto the wire) would cost hundreds of entries a second for text a person
//! reads word by word, so the deltas are batched here and the *accumulated*
//! text of the block is what travels: the first flush opens the block and each
//! later one replaces it.
//!
//! Two forces end a batch: time ([`DELTA_FLUSH_INTERVAL`]) and size
//! ([`DELTA_FLUSH_BYTES`]). Time alone would let a fast model build a
//! multi-kilobyte entry, size alone would stall a slow one on a half line.
//!
//! The type is deliberately sink-free: a child process sends the payload over
//! its channel and an in-process worker writes it into `WorkerBlocks`, and the
//! batching decision is the same code either way ([`tests`] pins it).

use std::time::{Duration, Instant};

use aish_core::{BlockKind, OutputBlock};

/// How many bytes force a flush before the interval elapses.
pub use aish_supervisor::worker_channel::DELTA_FLUSH_BYTES;
/// How long text may accumulate before it is flushed.
pub use aish_supervisor::worker_channel::DELTA_FLUSH_INTERVAL;

/// One batch ready for the sink: the block's text *so far*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaPayload {
    /// Which block the text belongs to.
    pub kind: BlockKind,
    /// Whether the host should replace its last block (rather than open one).
    pub replace: bool,
    /// The block's accumulated text.
    pub text: String,
}

/// The batching state for one streaming block at a time.
///
/// Only one block streams at once — a model either reasons or writes — so a
/// switch to another kind closes the open block and starts a new one.
#[derive(Debug)]
pub struct BlockStream {
    kind: Option<BlockKind>,
    pending: String,
    /// Bytes written since the last flush. `pending` keeps the whole block (a
    /// batch carries the text so far), so its length cannot decide when the
    /// next batch is due: that comparison stayed true forever after the first
    /// 240 bytes and turned every delta into a full copy.
    unflushed: usize,
    /// Whether the current block has been sent at least once, which decides
    /// `replace` on the next flush.
    opened: bool,
    last_flush: Instant,
}

impl Default for BlockStream {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockStream {
    /// An idle stream.
    pub fn new() -> Self {
        Self {
            kind: None,
            pending: String::new(),
            unflushed: 0,
            opened: false,
            last_flush: Instant::now(),
        }
    }

    /// Start a block of `kind`, closing whatever was open.
    ///
    /// Returns the closed block when the switch displaced content, so the
    /// caller can send it before the new block starts.
    pub fn open(&mut self, kind: BlockKind, now: Instant) -> Option<OutputBlock> {
        let closed = self.close();
        self.kind = Some(kind);
        self.pending.clear();
        self.unflushed = 0;
        self.opened = false;
        self.last_flush = now;
        closed
    }

    /// Whether a block is open.
    pub fn is_open(&self) -> bool {
        self.kind.is_some()
    }

    /// Which kind the open block is, if any.
    pub fn kind(&self) -> Option<BlockKind> {
        self.kind
    }

    /// Feed one delta. Returns a batch when the interval or the size cap says
    /// to flush; returning `None` means "not yet".
    pub fn push(&mut self, kind: BlockKind, delta: &str, now: Instant) -> Option<DeltaPayload> {
        if self.kind != Some(kind) {
            // A delta with no open block (an event sequence that skipped
            // `GenerationStart`) still has to be shown.
            self.kind = Some(kind);
            self.opened = false;
            self.last_flush = now;
        }
        self.pending.push_str(delta);
        self.unflushed = self.unflushed.saturating_add(delta.len());
        if self.unflushed >= DELTA_FLUSH_BYTES
            || now.saturating_duration_since(self.last_flush) >= DELTA_FLUSH_INTERVAL
        {
            return self.flush(now);
        }
        None
    }

    /// Flush whatever is pending, if anything.
    ///
    /// The pending text is *not* cleared: a batch carries the block's text so
    /// far so the host can replace its last entry, and [`Self::close`] hands
    /// the caller the finished block. The host deduplicates the closing copy
    /// against the batches it already holds (see `aish_core::record_block`), so
    /// this stays lossless in both directions.
    pub fn flush(&mut self, now: Instant) -> Option<DeltaPayload> {
        let kind = self.kind?;
        if self.pending.is_empty() {
            return None;
        }
        let payload = DeltaPayload {
            kind,
            replace: self.opened,
            text: self.pending.clone(),
        };
        self.opened = true;
        self.unflushed = 0;
        self.last_flush = now;
        Some(payload)
    }

    /// Close the open block, returning it whole.
    ///
    /// Empty content yields nothing: a block that produced no text is not
    /// something a reader could use. The returned block is the final state of
    /// the block, so a host that already holds a flushed prefix replaces it
    /// rather than appending a second copy.
    pub fn close(&mut self) -> Option<OutputBlock> {
        let kind = self.kind.take()?;
        let text = std::mem::take(&mut self.pending);
        self.unflushed = 0;
        self.opened = false;
        if text.trim().is_empty() {
            return None;
        }
        Some(OutputBlock {
            kind,
            text,
            tool: String::new(),
            ok: None,
            at: unix_secs(),

            ..Default::default()
        })
    }
}

/// Unix seconds, for a block the stream closes.
fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// How long a `Text`/`Thinking` block's text is kept before the host shows it.
pub const BLOCK_FLUSH_BUDGET: Duration = DELTA_FLUSH_INTERVAL;

/// What one event means for the transcript.
///
/// The mapping is shared by both worker transports: the child sends the
/// actions over its channel, the in-process worker writes them into the shared
/// ring, and neither re-derives which event closes a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockAction {
    /// A batch of in-progress text.
    Delta(DeltaPayload),
    /// A finished block.
    Block(OutputBlock),
}

/// Feed one LLM event through the batching state.
///
/// Returns the actions to publish now, in order. Text and reasoning deltas
/// become [`BlockAction::Delta`] when the interval or size cap says so; a
/// generation or tool boundary flushes and closes the open block first, so a
/// tool card never appears with prose still flowing into it.
pub fn apply_event(
    stream: &mut BlockStream,
    event: &aish_core::LlmEvent,
    now: Instant,
) -> Vec<BlockAction> {
    use aish_core::LlmEventType;
    let mut out = Vec::new();
    let close_into = |stream: &mut BlockStream, out: &mut Vec<BlockAction>| {
        if let Some(block) = stream.close() {
            out.push(BlockAction::Block(block));
        }
    };
    match event.event_type {
        LlmEventType::GenerationStart | LlmEventType::ReasoningStart => {
            close_into(stream, &mut out);
            stream.open(BlockKind::Thinking, now);
        }
        LlmEventType::ReasoningDelta => {
            if stream
                .kind()
                .is_some_and(|kind| kind != BlockKind::Thinking)
            {
                close_into(stream, &mut out);
            }
            if let Some(delta) = event.data.get("delta").and_then(|v| v.as_str()) {
                if let Some(payload) = stream.push(BlockKind::Thinking, delta, now) {
                    out.push(BlockAction::Delta(payload));
                }
            }
        }
        LlmEventType::ContentDelta => {
            if stream.kind().is_some_and(|kind| kind != BlockKind::Text) {
                close_into(stream, &mut out);
            }
            if let Some(delta) = event.data.get("delta").and_then(|v| v.as_str()) {
                if let Some(payload) = stream.push(BlockKind::Text, delta, now) {
                    out.push(BlockAction::Delta(payload));
                }
            }
        }
        LlmEventType::GenerationEnd => close_into(stream, &mut out),
        LlmEventType::ToolExecutionStart => {
            close_into(stream, &mut out);
            let name = event
                .data
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            out.push(BlockAction::Block(OutputBlock {
                kind: BlockKind::ToolCall,
                text: tool_target(event.data.get("tool_args")),
                tool: name.to_string(),
                ok: None,
                at: event.timestamp as u64,
                fingerprint: aish_supervisor::agent_stream::args_fingerprint(
                    event.data.get("tool_args"),
                ),

                ..Default::default()
            }));
        }
        LlmEventType::ToolExecutionEnd => {
            close_into(stream, &mut out);
            let name = event
                .data
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let ok = event
                .data
                .get("ok")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let preview = event
                .data
                .get("output_preview")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // Bash with no stdout/stderr emits only a bare return-code block;
            // that is "no output", not a literal value to show.
            let bare_return = name == "bash" && aish_core::is_bare_return_code(preview);
            let (uncapped, text) = if bare_return {
                (String::new(), String::new())
            } else {
                (
                    aish_core::clean_tool_output(preview, usize::MAX),
                    aish_core::clean_tool_output(preview, aish_core::TOOL_RESULT_LINES),
                )
            };
            let line_capped = text != uncapped;
            // The 512-byte flag can fire when only the trailing wrapper was
            // cut. Compare the cleaned full output when the producer sent one;
            // more cleaned lines than the block stores is truncated regardless.
            let mut truncated = !bare_return
                && event
                    .data
                    .get("output_preview_truncated")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            let full_clean = if truncated {
                event
                    .data
                    .get("output_full")
                    .and_then(|v| v.as_str())
                    .map(|full| aish_core::clean_tool_output(full, usize::MAX))
            } else {
                None
            };
            if truncated {
                truncated = aish_core::preview_dropped_output(full_clean.as_deref(), &text, true);
            }
            let byte_truncated = truncated;
            truncated |= line_capped;
            // Show a cleaned count, not the producer's raw line count (which
            // includes filtered warnings). If the byte preview cut the result
            // and no cleaned full copy arrived, omit the count rather than
            // guessing from the raw total.
            let total_lines = if truncated {
                full_clean
                    .as_ref()
                    .map(|full| full.lines().count())
                    .or_else(|| (!byte_truncated).then(|| uncapped.lines().count()))
                    .filter(|&n| n > 0)
            } else {
                None
            };
            let offload_paths = event
                .data
                .get("output_offload_paths")
                .and_then(|v| v.as_array())
                .map(|paths| {
                    paths
                        .iter()
                        .filter_map(|p| p.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            out.push(BlockAction::Block(OutputBlock {
                kind: BlockKind::ToolResult,
                text,
                tool: name.to_string(),
                ok: Some(ok),
                at: event.timestamp as u64,
                truncated,
                fingerprint: String::new(),
                total_lines,
                offload_paths,
            }));
        }
        _ => {}
    }
    out
}

/// The arguments line for a tool call, from its raw argument object.
///
/// Mirrors the in-process worker's `tool_target` (a command, a path or a
/// pattern, else the JSON summary) so a tool card reads the same whichever
/// transport produced it.
fn tool_target(args: Option<&serde_json::Value>) -> String {
    use serde_json::Value;
    let summarize =
        |text: &str| -> String { aish_core::one_line(text, aish_core::TOOL_TARGET_CHARS) };
    let Some(args) = args else {
        return String::new();
    };
    match args {
        Value::Object(map) => {
            for key in ["command", "path", "pattern"] {
                if let Some(value) = map.get(key).and_then(|v| v.as_str()) {
                    return summarize(value);
                }
            }
            summarize(&args.to_string())
        }
        other => summarize(&other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delta(text: &str) -> String {
        text.to_string()
    }

    #[test]
    fn one_full_batch_does_not_make_every_later_delta_flush() {
        let mut stream = BlockStream::new();
        let now = Instant::now();
        // The first delta crosses the size cap and is batched...
        assert!(stream
            .push(BlockKind::Text, &"x".repeat(DELTA_FLUSH_BYTES), now)
            .is_some());
        // ...and the next small delta inside the interval must wait. The
        // pending text is the whole block, so its length cannot be the trigger;
        // keying on it flushed once per token for the rest of the block.
        assert!(stream.push(BlockKind::Text, "y", now).is_none());
    }

    #[test]
    fn a_switch_from_reasoning_to_prose_closes_the_reasoning_block() {
        let mut stream = BlockStream::new();
        let now = Instant::now();
        assert!(stream.push(BlockKind::Thinking, "hmm", now).is_none());
        let event = aish_core::LlmEvent {
            event_type: aish_core::LlmEventType::ContentDelta,
            data: serde_json::json!({ "delta": "answer" }),
            timestamp: 0.0,
            metadata: None,
        };
        let actions = apply_event(&mut stream, &event, now);
        assert!(
            actions.iter().any(|action| matches!(
                action,
                BlockAction::Block(block)
                    if block.kind == BlockKind::Thinking && block.text == "hmm"
            )),
            "the reasoning block is closed before the prose starts: {actions:?}"
        );
        // The prose is a new block, not a continuation of the reasoning: it is
        // still pending (the interval has not elapsed), and what it holds is
        // only the new text.
        assert_eq!(stream.kind(), Some(BlockKind::Text));
        let payload = stream.flush(now).expect("the prose flushes");
        assert_eq!(payload.kind, BlockKind::Text);
        assert_eq!(payload.text, "answer", "the reasoning text is not carried");
    }

    #[test]
    fn a_burst_within_the_interval_costs_a_single_flush() {
        // 50 deltas in 30 ms: the interval has not elapsed until the last few,
        // so the whole burst must arrive as one or two batches, never fifty.
        let start = Instant::now();
        let mut stream = BlockStream::new();
        stream.open(BlockKind::Thinking, start);
        let mut batches = Vec::new();
        for i in 0..50 {
            // 1 ms apart, ~1 byte each — far below the size cap.
            let now = start + Duration::from_millis(i * 30 / 50);
            if let Some(batch) = stream.push(BlockKind::Thinking, "x", now) {
                batches.push(batch);
            }
        }
        assert!(
            batches.len() <= 2,
            "a 30 ms burst must not flush per delta: {} batches",
            batches.len()
        );
        // Whatever did flush carries the accumulated text, and the first batch
        // opens the block (replace == false).
        if let Some(first) = batches.first() {
            assert!(!first.replace, "the first batch opens the block");
        }
        let closed = stream.close().expect("the block closes with content");
        assert_eq!(closed.text.len(), 50);
        assert_eq!(closed.kind, BlockKind::Thinking);
        for (i, batch) in batches.iter().enumerate() {
            assert_eq!(batch.kind, BlockKind::Thinking);
            assert_eq!(batch.replace, i > 0, "later batches extend the block");
            assert_eq!(batch.text, "x".repeat(batch.text.len()));
        }
    }

    #[test]
    fn the_byte_cap_forces_a_flush_before_the_interval() {
        let start = Instant::now();
        let mut stream = BlockStream::new();
        stream.open(BlockKind::Text, start);
        let chunk = "a".repeat(DELTA_FLUSH_BYTES);
        let batch = stream
            .push(BlockKind::Text, &chunk, start)
            .expect("the size cap flushes immediately");
        assert_eq!(batch.text.len(), DELTA_FLUSH_BYTES);
        assert!(!batch.replace);
        // Closing still hands back the finished block: the batches carry the
        // accumulated text, and the host replaces its last entry with the
        // closed one instead of appending a second copy.
        let closed = stream.close().expect("the block closes with its text");
        assert_eq!(closed.text, chunk);
    }

    #[test]
    fn a_kind_switch_closes_the_previous_block() {
        let start = Instant::now();
        let mut stream = BlockStream::new();
        stream.open(BlockKind::Thinking, start);
        assert!(stream
            .push(BlockKind::Thinking, &delta("hmm"), start)
            .is_none());
        let closed = stream
            .open(BlockKind::Text, start)
            .expect("the thinking block is closed");
        assert_eq!(closed.kind, BlockKind::Thinking);
        assert_eq!(closed.text, "hmm");
        assert!(stream
            .push(BlockKind::Text, &delta("answer"), start)
            .is_none());
        let closed = stream.close().expect("text closes");
        assert_eq!(closed.kind, BlockKind::Text);
        assert_eq!(closed.text, "answer");
    }

    #[test]
    fn a_delta_with_no_open_block_still_starts_one() {
        let start = Instant::now();
        let mut stream = BlockStream::new();
        // `GenerationStart` never arrived: the text must still be visible.
        assert!(stream.push(BlockKind::Text, &delta("hi"), start).is_none());
        let closed = stream.close().expect("the block closes");
        assert_eq!(closed.text, "hi");
        assert_eq!(closed.kind, BlockKind::Text);
    }

    #[test]
    fn an_empty_block_is_not_reported() {
        let start = Instant::now();
        let mut stream = BlockStream::new();
        stream.open(BlockKind::Thinking, start);
        assert!(
            stream.close().is_none(),
            "nothing to say is nothing to show"
        );
        assert!(!stream.is_open());
    }

    fn event(
        kind: aish_core::LlmEventType,
        data: serde_json::Value,
        at: u64,
    ) -> aish_core::LlmEvent {
        aish_core::LlmEvent {
            event_type: kind,
            data,
            timestamp: at as f64,
            metadata: None,
        }
    }

    #[test]
    fn a_tool_boundary_closes_the_open_text_block() {
        use aish_core::LlmEventType;
        let start = Instant::now();
        let mut stream = BlockStream::new();
        let mut actions = apply_event(
            &mut stream,
            &event(LlmEventType::GenerationStart, serde_json::json!({}), 1),
            start,
        );
        assert!(actions.is_empty(), "an open block publishes nothing yet");
        actions = apply_event(
            &mut stream,
            &event(
                LlmEventType::ContentDelta,
                serde_json::json!({"delta": "hi"}),
                2,
            ),
            start,
        );
        assert!(actions.is_empty());
        let actions = apply_event(
            &mut stream,
            &event(
                LlmEventType::ToolExecutionStart,
                serde_json::json!({"tool_name": "bash", "tool_args": {"command": "ls -la"}}),
                3,
            ),
            start + Duration::from_secs(1),
        );
        // The prose is closed first, then the call opens as its own card.
        assert_eq!(actions.len(), 2, "{actions:?}");
        match &actions[0] {
            BlockAction::Block(block) => {
                assert_eq!(block.kind, BlockKind::Text);
                assert_eq!(block.text, "hi");
            }
            other => panic!("expected the text block first, got {other:?}"),
        }
        match &actions[1] {
            BlockAction::Block(block) => {
                assert_eq!(block.kind, BlockKind::ToolCall);
                assert_eq!(block.tool, "bash");
                assert_eq!(block.text, "ls -la");
            }
            other => panic!("expected the tool call, got {other:?}"),
        }
    }

    /// The ring stores more of a result than a card shows, so the reader can
    /// unfold a card and read the output the two-line card could not carry.
    #[test]
    fn a_tool_result_keeps_the_head_of_its_output_and_its_verdict() {
        use aish_core::LlmEventType;
        let mut stream = BlockStream::new();
        // More lines than the card shows, fewer than the ring stores.
        let output = (0..aish_core::TOOL_RESULT_LINES_SHOWN + 1)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let actions = apply_event(
            &mut stream,
            &event(
                LlmEventType::ToolExecutionEnd,
                serde_json::json!({
                    "tool_name": "grep",
                    "ok": false,
                    "output_preview": output,
                }),
                9,
            ),
            Instant::now(),
        );
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            BlockAction::Block(block) => {
                assert_eq!(block.kind, BlockKind::ToolResult);
                assert_eq!(block.tool, "grep");
                assert_eq!(block.ok, Some(false));
                // The head is kept whole: the card shows two of these and
                // `e` unfolds the rest, so truncating here would leave nothing
                // to unfold.
                assert_eq!(block.text, output);
                assert_eq!(block.at, 9);
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    /// Output longer than the ring stores is still cut, so one command cannot
    /// evict the rest of the turn from the block window.
    #[test]
    fn a_tool_result_longer_than_the_ring_stores_is_cut() {
        use aish_core::LlmEventType;
        let mut stream = BlockStream::new();
        let output = (0..aish_core::TOOL_RESULT_LINES + 10)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let actions = apply_event(
            &mut stream,
            &event(
                LlmEventType::ToolExecutionEnd,
                serde_json::json!({
                    "tool_name": "grep",
                    "ok": true,
                    "output_preview": output,
                }),
                1,
            ),
            Instant::now(),
        );
        match &actions[0] {
            BlockAction::Block(block) => {
                assert_eq!(
                    block.text.lines().count(),
                    aish_core::TOOL_RESULT_LINES,
                    "the stored head is capped"
                );
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    /// A one-line result cut by the preview cap must carry the truncation
    /// state, the raw line count, and a reference to the complete output.
    #[test]
    fn a_truncated_result_carries_its_state_and_recovery_paths() {
        use aish_core::LlmEventType;
        let mut stream = BlockStream::new();
        let actions = apply_event(
            &mut stream,
            &event(
                LlmEventType::ToolExecutionEnd,
                serde_json::json!({
                    "tool_name": "bash",
                    "ok": true,
                    "output_preview": "x".repeat(512),
                    "output_total_lines": 1,
                    "output_preview_truncated": true,
                    "output_offload_paths": ["/tmp/stdout.txt", "/tmp/stderr.txt"],
                }),
                11,
            ),
            Instant::now(),
        );
        match &actions[0] {
            BlockAction::Block(block) => {
                assert!(block.truncated);
                // Only the raw total was available, so no cleaned count is shown.
                assert_eq!(block.total_lines, None);
                assert_eq!(
                    block.offload_paths,
                    vec!["/tmp/stdout.txt", "/tmp/stderr.txt"]
                );
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    /// Lines the stored head drops are truncation even when the byte preview
    /// fits.
    #[test]
    fn a_result_with_more_raw_lines_than_stored_is_truncated() {
        use aish_core::LlmEventType;
        let mut stream = BlockStream::new();
        let output = (0..30)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let actions = apply_event(
            &mut stream,
            &event(
                LlmEventType::ToolExecutionEnd,
                serde_json::json!({
                    "tool_name": "bash",
                    "ok": true,
                    "output_preview": output,
                    "output_total_lines": 100,
                }),
                12,
            ),
            Instant::now(),
        );
        match &actions[0] {
            BlockAction::Block(block) => {
                assert!(block.truncated);
                // The preview held all 30 cleaned lines; the raw 100 is not used.
                assert_eq!(block.total_lines, Some(30));
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    /// A preview cut that only removed wrapper bytes is not truncation.
    #[test]
    fn a_metadata_only_cut_does_not_mark_the_result_truncated() {
        use aish_core::LlmEventType;
        let stdout = "x".repeat(450);
        let full = format!(
            "<stdout>\n{stdout}\n</stdout>\n<return_code>\n0\n</return_code>\n\
             <offload>\n{{\"reason\":\"below_threshold\"}}\n</offload>"
        );
        // 512 bytes cuts the tagged result inside the metadata tail.
        let preview = &full[..512];
        let mut stream = BlockStream::new();
        let actions = apply_event(
            &mut stream,
            &event(
                LlmEventType::ToolExecutionEnd,
                serde_json::json!({
                    "tool_name": "bash",
                    "ok": true,
                    "output_preview": preview,
                    "output_full": full,
                    "output_total_lines": 1,
                    "output_preview_truncated": true,
                }),
                14,
            ),
            Instant::now(),
        );
        match &actions[0] {
            BlockAction::Block(block) => {
                assert_eq!(block.text, stdout);
                assert!(!block.truncated, "only the wrapper was cut");
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    /// Noise lines must not turn a complete 23-line result into a cap.
    #[test]
    fn noise_lines_do_not_trigger_the_line_cap() {
        use aish_core::LlmEventType;
        let mut lines: Vec<String> = (0..23).map(|n| format!("line {n}")).collect();
        lines.push("bash: warning: setlocale: LC_ALL: cannot change locale".into());
        lines.push("bash: warning: setlocale: LC_ALL: cannot change locale".into());
        let mut stream = BlockStream::new();
        let actions = apply_event(
            &mut stream,
            &event(
                LlmEventType::ToolExecutionEnd,
                serde_json::json!({
                    "tool_name": "bash",
                    "ok": true,
                    "output_preview": lines.join("\n"),
                    "output_total_lines": 25,
                }),
                15,
            ),
            Instant::now(),
        );
        match &actions[0] {
            BlockAction::Block(block) => {
                assert_eq!(block.text.lines().count(), 23);
                assert!(!block.truncated, "the 23 result lines all fit");
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    /// A bash command with no streams emits only its return code; the card
    /// must treat that as no output, not as the literal value "0".
    #[test]
    fn a_bash_bare_return_code_is_empty_output() {
        use aish_core::LlmEventType;
        for preview in [
            "<return_code>\n0\n</return_code>",
            "<return_code>\n0\n</return_code>\n<offload>\n{\"status\":\"inline\"}\n</offload>",
        ] {
            let mut stream = BlockStream::new();
            let actions = apply_event(
                &mut stream,
                &event(
                    LlmEventType::ToolExecutionEnd,
                    serde_json::json!({
                        "tool_name": "bash",
                        "ok": true,
                        "output_preview": preview,
                    }),
                    17,
                ),
                Instant::now(),
            );
            match &actions[0] {
                BlockAction::Block(block) => {
                    assert_eq!(block.text, "", "preview: {preview}");
                    assert!(!block.truncated);
                }
                other => panic!("expected a tool result, got {other:?}"),
            }
        }
    }

    /// The board hides result lines, not raw lines that the cleaner filters.
    #[test]
    fn the_board_count_uses_cleaned_result_lines() {
        use aish_core::LlmEventType;
        let mut lines: Vec<String> = (0..25).map(|n| format!("x{n}")).collect();
        lines.push("bash: warning: setlocale: LC_ALL: cannot change locale".into());
        let mut stream = BlockStream::new();
        let actions = apply_event(
            &mut stream,
            &event(
                LlmEventType::ToolExecutionEnd,
                serde_json::json!({
                    "tool_name": "bash",
                    "ok": true,
                    "output_preview": lines.join("\n"),
                    "output_total_lines": 26,
                }),
                18,
            ),
            Instant::now(),
        );
        match &actions[0] {
            BlockAction::Block(block) => {
                assert!(block.truncated);
                assert_eq!(block.text.lines().count(), 24);
                assert_eq!(block.total_lines, Some(25), "cleaned count, not raw 26");
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    /// Leading blank lines must not spend the 24-line budget and hide output.
    #[test]
    fn leading_blanks_do_not_hide_result_lines() {
        use aish_core::LlmEventType;
        let preview = format!(
            "<stdout>\n{}first\nsecond\n</stdout>\n<return_code>\n0\n</return_code>",
            "\n".repeat(23)
        );
        let mut stream = BlockStream::new();
        let actions = apply_event(
            &mut stream,
            &event(
                LlmEventType::ToolExecutionEnd,
                serde_json::json!({
                    "tool_name": "bash",
                    "ok": true,
                    "output_preview": preview,
                    "output_total_lines": 25,
                }),
                16,
            ),
            Instant::now(),
        );
        match &actions[0] {
            BlockAction::Block(block) => {
                assert_eq!(block.text, "first\nsecond");
                assert!(!block.truncated);
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    /// Filtering an environment-noise line is not truncation.
    #[test]
    fn a_filtered_noise_line_does_not_mark_the_result_truncated() {
        use aish_core::LlmEventType;
        let mut stream = BlockStream::new();
        let actions = apply_event(
            &mut stream,
            &event(
                LlmEventType::ToolExecutionEnd,
                serde_json::json!({
                    "tool_name": "bash",
                    "ok": true,
                    "output_preview": "real output\nbash: warning: setlocale: LC_ALL: cannot change locale\n",
                    "output_total_lines": 2,
                }),
                13,
            ),
            Instant::now(),
        );
        match &actions[0] {
            BlockAction::Block(block) => {
                assert_eq!(block.text, "real output");
                assert!(!block.truncated);
                assert_eq!(block.total_lines, None);
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    #[test]
    fn a_generation_end_flushes_its_text_without_a_tool() {
        use aish_core::LlmEventType;
        let start = Instant::now();
        let mut stream = BlockStream::new();
        apply_event(
            &mut stream,
            &event(LlmEventType::GenerationStart, serde_json::json!({}), 1),
            start,
        );
        apply_event(
            &mut stream,
            &event(
                LlmEventType::ReasoningDelta,
                serde_json::json!({"delta": "hmm"}),
                1,
            ),
            start,
        );
        let actions = apply_event(
            &mut stream,
            &event(LlmEventType::GenerationEnd, serde_json::json!({}), 2),
            start,
        );
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            BlockAction::Block(block) => {
                assert_eq!(block.kind, BlockKind::Thinking);
                assert_eq!(block.text, "hmm");
            }
            other => panic!("expected the closed thinking block, got {other:?}"),
        }
    }
}
