//! Reusable native tool calling loop for sub-agent spawn paths.

use std::collections::HashMap;

use aish_core::{LlmEvent, LlmEventType};

use crate::client::LlmResponse;
use crate::llm_stream::LlmStream;
use crate::notice::{NoticeSource, StepNotice, LAST_STEP_NOTICE, LOOP_NOTICE_AT};
use crate::prompt::{PromptAssembly, PromptContext};
use crate::session::LlmSession;
use crate::streaming::{SseEvent, StreamParser};
use crate::types::{wait_for_cancellation, ChatMessage, MessageContent, ToolCall, ToolSpec};
use crate::usage::TokenUsage;
use aish_core::AishError;

use super::outcome::{extract_spawn_outcome, OutcomeConfig, TerminationKind, INCOMPLETE_PREFIX};

/// Configuration for [`run_tool_loop_until_done`].
#[derive(Debug, Clone)]
pub struct ToolLoopConfig {
    /// Maximum LLM turns before returning [`LoopStatus::Incomplete`].
    pub max_turns: u32,
    /// Optional system prompt prepended to the message list.
    pub system_message: Option<String>,
    /// Prompt assembly context (MainChat vs SubAgent filtering).
    pub prompt_context: PromptContext,
    /// Prefix prepended to the final text when max turns is reached.
    pub incomplete_prefix: String,
    /// Consume the SSE stream instead of a one-shot JSON response.
    ///
    /// Off by default so existing callers keep their exact wire behaviour. When
    /// on, this loop emits `ContentDelta` / `ReasoningDelta` as the model
    /// produces them (the supervisor renders them live) and rebuilds the
    /// assistant turn from the accumulated deltas. A transport failure — one
    /// that breaks the stream mid-flight — falls back to a single non-streaming
    /// request for the same turn before the turn is reported fatal.
    pub stream: bool,
}

impl Default for ToolLoopConfig {
    fn default() -> Self {
        Self {
            max_turns: 20,
            system_message: None,
            prompt_context: PromptContext::MainChat,
            incomplete_prefix: INCOMPLETE_PREFIX.to_string(),
            stream: false,
        }
    }
}

impl ToolLoopConfig {
    fn outcome_config(&self) -> OutcomeConfig {
        OutcomeConfig {
            incomplete_prefix: self.incomplete_prefix.clone(),
        }
    }
}

/// Termination status of a tool calling loop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LoopStatus {
    #[default]
    Complete,
    Incomplete,
    Cancelled,
    Fatal,
}

/// Result of running the tool calling loop to completion or a terminal condition.
#[derive(Debug)]
pub struct LoopOutcome {
    pub status: LoopStatus,
    pub text: String,
    pub new_messages: Vec<ChatMessage>,
    pub error: Option<AishError>,
}

impl LoopOutcome {
    fn from_spawn_outcome(
        outcome: super::outcome::SpawnOutcome,
        new_messages: Vec<ChatMessage>,
        error: Option<AishError>,
    ) -> Self {
        Self {
            status: outcome.status,
            text: outcome.text,
            new_messages,
            error,
        }
    }

    pub fn cancelled() -> Self {
        Self::cancelled_with_messages(Vec::new())
    }

    /// Cancellation that keeps the completed assistant/tool rounds already
    /// accumulated, so the parent can show the evidence collected before the
    /// user interrupted (issue #779).
    pub fn cancelled_with_messages(messages: Vec<ChatMessage>) -> Self {
        let outcome = extract_spawn_outcome(TerminationKind::Cancelled, &OutcomeConfig::default());
        Self::from_spawn_outcome(outcome, messages, Some(AishError::Cancelled))
    }

    /// Fatal outcome that retains messages accumulated before the error.
    fn fatal_with_messages(error: AishError, messages: Vec<ChatMessage>) -> Self {
        let outcome = extract_spawn_outcome(TerminationKind::Fatal, &OutcomeConfig::default());
        Self::from_spawn_outcome(outcome, messages, Some(error))
    }
}

/// Run the native tool calling loop until the assistant stops calling tools, a
/// tool result ends the turn (`ToolResult::ends_turn`), cancellation, max turns,
/// or a fatal LLM error.
///
/// The transport is the caller's choice ([`ToolLoopConfig::stream`]); the turn
/// accounting, tool dispatch and termination rules are the same either way.
pub async fn run_tool_loop_until_done(
    session: &LlmSession,
    user_msg: &ChatMessage,
    context_messages: &[ChatMessage],
    config: &ToolLoopConfig,
) -> LoopOutcome {
    let base_system = config.system_message.as_deref().unwrap_or("");
    let bundle = PromptAssembly::build(session, config.prompt_context.clone(), base_system);
    let mut messages: Vec<ChatMessage> = Vec::new();
    if config.system_message.is_some() {
        messages.push(ChatMessage::system(bundle.system_message));
    }
    messages.extend_from_slice(context_messages);
    messages.push(user_msg.clone());

    let tool_specs = bundle.tool_specs;
    let has_tools = !tool_specs.is_empty();

    let mut iterations = 0u32;
    let mut last_assistant_text = String::new();
    let mut loop_messages: Vec<ChatMessage> = Vec::new();
    // Notices waiting for the next model step, and the ones the current
    // request carries (always one block, or none). The second list is what a
    // failed request hands back to its producer.
    let mut pending: Vec<StepNotice> = Vec::new();
    let mut injected: Vec<StepNotice> = Vec::new();
    let mut repeat = RepeatTrack::default();
    session.replace_partial_turn(Vec::new());

    loop {
        if session.cancellation_token().is_cancelled() {
            return LoopOutcome::cancelled_with_messages(loop_messages);
        }

        if iterations >= config.max_turns {
            let outcome = extract_spawn_outcome(
                TerminationKind::MaxTurnsReached {
                    last_assistant_text: last_assistant_text.clone(),
                },
                &config.outcome_config(),
            );
            return LoopOutcome::from_spawn_outcome(outcome, loop_messages, None);
        }
        iterations += 1;
        // This request is the last the budget allows: the turn's closing
        // request, sent with the budget notice and no tools.
        let final_step = iterations >= config.max_turns;
        if final_step {
            pending.push(StepNotice::new(NoticeSource::Budget, LAST_STEP_NOTICE));
        }

        // Last step's notice left the wire the moment its answer was read:
        // it is stripped right after that request, so nothing is left to do
        // here but take whatever the producers queued since.
        pending.extend(session.drain_step_notices());

        messages = session.prepare_messages_for_send(messages).await;
        // A notice is the current turn's tail: it rides after the step's tool
        // results and never enters `loop_messages`, so it is never replayed,
        // persisted, or counted as the model's own words.
        if !pending.is_empty() {
            let text = pending
                .iter()
                .map(StepNotice::render)
                .collect::<Vec<_>>()
                .join("\n\n");
            messages.push(ChatMessage::user(text));
            injected = std::mem::take(&mut pending);
        }

        // Record the prompt depth before the request, the same way the main
        // chat path does: the context meter on a worker's card reads this.
        let prompt_estimate = session.note_prompt_estimate(&messages);

        session.emit_event(LlmEvent {
            event_type: LlmEventType::GenerationStart,
            data: serde_json::json!({ "prompt_estimate": prompt_estimate }),
            timestamp: now_timestamp(),
            metadata: None,
        });

        let requested_turn = request_turn(
            session,
            &messages,
            if has_tools && !final_step {
                Some(&tool_specs)
            } else {
                None
            },
            config.stream,
            iterations,
        )
        .await;

        // A stream that dies mid-flight loses the turn, not the work: the same
        // turn is re-requested exactly once without streaming, which is the
        // shape every provider is guaranteed to answer. Only a second failure
        // is fatal. The retry stays inside the generation span opened above —
        // it is the same generation, asked twice — so no second
        // `GenerationStart` is emitted.
        // A request that never completed did not deliver the notice it carried:
        // the producer already marked the message read, so the only way back is
        // to hand it over again. The retry below reuses the same `messages`,
        // so it counts as the same delivery; only the terminal paths restore.
        let reply = match requested_turn {
            Ok(reply) => reply,
            Err(AishError::Cancelled) => {
                session.restore_step_notices(std::mem::take(&mut injected));
                emit_generation_end(session);
                return LoopOutcome::cancelled_with_messages(loop_messages);
            }
            Err(first) if config.stream => {
                tracing::warn!(
                    error = %first,
                    "streamed turn failed; retrying once without streaming"
                );
                match request_turn(
                    session,
                    &messages,
                    if has_tools && !final_step {
                        Some(&tool_specs)
                    } else {
                        None
                    },
                    false,
                    iterations,
                )
                .await
                {
                    Ok(reply) => reply,
                    Err(AishError::Cancelled) => {
                        session.restore_step_notices(std::mem::take(&mut injected));
                        emit_generation_end(session);
                        return LoopOutcome::cancelled_with_messages(loop_messages);
                    }
                    Err(second) => {
                        session.restore_step_notices(std::mem::take(&mut injected));
                        emit_generation_end(session);
                        return LoopOutcome::fatal_with_messages(second, loop_messages);
                    }
                }
            }
            Err(e) => {
                session.restore_step_notices(std::mem::take(&mut injected));
                emit_generation_end(session);
                return LoopOutcome::fatal_with_messages(e, loop_messages);
            }
        };

        // The notice was this request's tail only. It comes off the message
        // list the moment the answer is in, before the assistant turn and its
        // tool results are appended, so the next request carries neither it nor
        // a gap where it used to be.
        if !injected.is_empty() {
            messages.pop();
            injected.clear();
        }

        session.emit_event(LlmEvent {
            event_type: LlmEventType::GenerationEnd,
            data: serde_json::json!({}),
            timestamp: now_timestamp(),
            metadata: None,
        });

        if reply.truncated {
            // The provider stopped at the token limit. Reporting the prefix as
            // an answer would claim work the model never finished.
            return LoopOutcome::fatal_with_messages(AishError::IncompleteResponse, loop_messages);
        }

        // The budget's last request is the turn's closing report, even though
        // it answered with words: the turn is still Incomplete, because the work
        // stopped at a budget and not at an ending. Keeping the text gives the
        // ticket's card (and the reviewer's narrowed hand-back) the model's own
        // closing line instead of a machine marker alone. Tool calls the model
        // made anyway are not run: the step exists to say how far the work got.
        if final_step {
            if let Some(text) = reply.content.filter(|text| !text.trim().is_empty()) {
                last_assistant_text = text;
            }
            let outcome = extract_spawn_outcome(
                TerminationKind::MaxTurnsReached {
                    last_assistant_text,
                },
                &config.outcome_config(),
            );
            return LoopOutcome::from_spawn_outcome(outcome, loop_messages, None);
        }

        if reply.tool_calls.is_empty() {
            let outcome = extract_spawn_outcome(
                TerminationKind::NaturalStop {
                    assistant_text: reply.content.unwrap_or_default(),
                },
                &config.outcome_config(),
            );
            return LoopOutcome::from_spawn_outcome(outcome, loop_messages, None);
        }

        let tool_calls = reply.tool_calls;
        if let Some(text) = reply.content.as_deref() {
            last_assistant_text = text.to_string();
        }

        let mut chat_msg = ChatMessage::assistant("");
        chat_msg.content = reply.content.map(MessageContent::Text);
        chat_msg.tool_calls = Some(tool_calls.clone());
        // Reasoning is echoed back for thinking-mode models; dropping it would
        // make the replayed assistant turn differ from what was answered.
        chat_msg.reasoning_content = reply.reasoning.filter(|r| !r.is_empty());
        messages.push(chat_msg.clone());
        loop_messages.push(chat_msg);

        // Apply the same same-round duplicate-ID normalization the main tool
        // loop uses: a repeated ID must not execute twice, and providers reject
        // an assistant message that carries two results for one call ID.
        let normalized = crate::session::normalize_tool_call_batch(&tool_calls);
        if let Some(last) = messages.last_mut() {
            if last.role == "assistant" && last.tool_calls.is_some() {
                last.tool_calls = Some(normalized.calls.clone());
            }
        }
        if let Some(last) = loop_messages.last_mut() {
            if last.role == "assistant" && last.tool_calls.is_some() {
                last.tool_calls = Some(normalized.calls.clone());
            }
        }

        for (index, tc) in normalized.calls.iter().enumerate() {
            // Never dispatch a new tool after cancellation. Backfill the
            // pending calls so the returned partial slice stays paired.
            if session.cancellation_token().is_cancelled() {
                for rest in &normalized.calls[index..] {
                    loop_messages.push(ChatMessage::tool_result(
                        &rest.id,
                        "[skipped: turn interrupted by cancellation]",
                    ));
                }
                return LoopOutcome::cancelled_with_messages(loop_messages);
            }
            let result = if normalized.conflicting_ids.contains(&tc.id) {
                crate::types::ToolResult::error(format!(
                    "conflicting duplicate tool call ID rejected: {}; no call was dispatched",
                    tc.id
                ))
            } else {
                session.execute_tool_external(tc).await
            };
            // One rule, two readers: the supervisor's watchdog warns the person
            // at the same count and ends the ticket at twice it. This is the
            // half that lets the model change course before that happens.
            if let Some(run) = repeat.observe(&tc.name, &tc.arguments) {
                pending.push(StepNotice::new(
                    NoticeSource::Loop,
                    crate::notice::loop_notice(&tc.name, run),
                ));
            }
            // Read before the result is moved into the message below: the flag
            // decides whether there is another round at all.
            let end_turn = result.ends_turn();
            let tool_msg = ChatMessage::tool_result(&tc.id, result.output);
            messages.push(tool_msg.clone());
            loop_messages.push(tool_msg);

            // Publish a paired snapshot after every completed result so a
            // cancellation fallback keeps earlier results even when a later
            // call in the same batch hangs.
            let mut snapshot = loop_messages.clone();
            for rest in &normalized.calls[index + 1..] {
                snapshot.push(ChatMessage::tool_result(
                    &rest.id,
                    "[skipped: turn interrupted by cancellation]",
                ));
            }
            session.replace_partial_turn(snapshot.clone());

            // User Ctrl+C during a tool cancels the session token; stop before
            // another LLM "thinking" turn invents a timeout story.
            if session.cancellation_token().is_cancelled() {
                return LoopOutcome::cancelled_with_messages(snapshot);
            }
            if end_turn {
                // The tool ended the turn. Asking the model to continue would
                // spend a round on work that is already waiting on something
                // outside this loop (a person's answer, for one), and the
                // result says as much to the model anyway.
                //
                // Remaining calls in this batch never ran. They still get a
                // record: the returned messages are what a caller persists as
                // this turn's evidence, and a call with neither a result nor a
                // skip notice reads as work that silently vanished.
                for rest in &normalized.calls[index + 1..] {
                    let skipped = ChatMessage::tool_result(
                        &rest.id,
                        "[skipped: the turn ended on a tool call]",
                    );
                    loop_messages.push(skipped);
                }
                let outcome = extract_spawn_outcome(
                    TerminationKind::ToolEndedTurn {
                        assistant_text: last_assistant_text.clone(),
                    },
                    &config.outcome_config(),
                );
                return LoopOutcome::from_spawn_outcome(outcome, loop_messages, None);
            }
        }
    }
}

/// The trailing run of identical tool calls in one turn, as the loop sees it.
///
/// Counted from the calls this loop actually dispatched (name and arguments),
/// not from a rendered block stream: the loop is the only reader that needs no
/// interpretation, and it is the only producer that can reach the model.
#[derive(Default)]
struct RepeatTrack {
    subject: Option<(String, String)>,
    run: u32,
    warned: bool,
}

impl RepeatTrack {
    /// Record one call; `Some(run)` exactly once when this call reaches
    /// [`LOOP_NOTICE_AT`] and the model has not been told about this run yet.
    fn observe(&mut self, tool: &str, arguments: &str) -> Option<u32> {
        let same = self
            .subject
            .as_ref()
            .is_some_and(|(seen_tool, seen_args)| seen_tool == tool && seen_args == arguments);
        if same {
            self.run += 1;
        } else {
            self.subject = Some((tool.to_string(), arguments.to_string()));
            self.run = 1;
            self.warned = false;
        }
        if self.run == LOOP_NOTICE_AT && !self.warned {
            self.warned = true;
            Some(self.run)
        } else {
            None
        }
    }
}

/// Close the generation span a `GenerationStart` opened.
fn emit_generation_end(session: &LlmSession) {
    session.emit_event(LlmEvent {
        event_type: LlmEventType::GenerationEnd,
        data: serde_json::json!({}),
        timestamp: now_timestamp(),
        metadata: None,
    });
}

/// One assistant turn as the loop consumes it, whichever transport produced it.
struct TurnReply {
    content: Option<String>,
    reasoning: Option<String>,
    tool_calls: Vec<ToolCall>,
    /// The provider cut the reply at the token limit. The text is a prefix,
    /// not an answer, so the loop must not report it as one.
    truncated: bool,
}

/// Ask for one assistant turn, in either transport.
///
/// `stream` picks the wire shape only: both paths return the same
/// [`TurnReply`], so the loop's termination logic is identical. While a stream
/// is being consumed the deltas are emitted as they arrive — that is the whole
/// point of streaming a worker turn — plus `GenerationEnd` once the stream
/// closes, mirroring the main chat path's event shape.
async fn request_turn(
    session: &LlmSession,
    messages: &[ChatMessage],
    tools: Option<&[ToolSpec]>,
    stream: bool,
    turn_seq: u32,
) -> Result<TurnReply, AishError> {
    let cancel = session.cancellation_token_arc();
    let response = tokio::select! {
        biased;
        _ = wait_for_cancellation(&cancel) => return Err(AishError::Cancelled),
        r = session.chat_completion_raw(
            messages,
            tools,
            stream,
            session.loop_temperature(),
            session.loop_max_tokens(),
        ) => r?,
    };

    match response {
        LlmResponse::Json(json) => {
            let (content, reasoning, tool_calls, usage) = StreamParser::parse_response(&json);
            if let Some(u) = usage {
                session.record_usage_public(u);
            }
            // A gateway can answer a streaming request with one JSON body. Its
            // finish reason still decides whether the text is an answer or a
            // prefix: reporting a length-cut reply as complete claims work the
            // model never finished.
            let truncated = matches!(
                json.pointer("/choices/0/finish_reason")
                    .and_then(|reason| reason.as_str()),
                Some("length") | Some("max_tokens")
            );
            Ok(TurnReply {
                content,
                reasoning,
                tool_calls,
                truncated,
            })
        }
        LlmResponse::Stream(body) => {
            // A caller that asked for JSON must not silently accept a stream:
            // its reply parser expects a complete body.
            if !stream {
                return Err(AishError::Llm(
                    "run_tool_loop_until_done requires non-streaming responses".into(),
                ));
            }
            consume_turn_stream(session, body, turn_seq).await
        }
    }
}

/// Append one transport chunk to `text`, holding back an incomplete character.
///
/// A chunk boundary is not a character boundary: a CJK filename in a tool
/// argument can be split across two reads. Decoding each chunk on its own
/// replaces both halves with U+FFFD, which silently changes which path the
/// reconstructed call targets.
fn push_utf8(text: &mut String, pending: &mut Vec<u8>, chunk: &[u8]) {
    pending.extend_from_slice(chunk);
    loop {
        match std::str::from_utf8(pending) {
            Ok(valid) => {
                text.push_str(valid);
                pending.clear();
                return;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                if valid > 0 {
                    // `valid_up_to` is a character boundary by construction.
                    text.push_str(std::str::from_utf8(&pending[..valid]).expect("valid prefix"));
                }
                match error.error_len() {
                    Some(len) => {
                        // A genuinely invalid sequence: keep the replacement
                        // character the lossy decoder would have produced.
                        text.push('\u{FFFD}');
                        pending.drain(..valid + len);
                    }
                    None => {
                        // The tail is an incomplete character; keep it for the
                        // next chunk.
                        pending.drain(..valid);
                        return;
                    }
                }
            }
        }
    }
}

/// Drain one SSE stream into a [`TurnReply`], emitting deltas as they arrive.
///
/// The accumulation shape mirrors the main chat path (`session.rs`): content and
/// reasoning deltas are appended, tool-call deltas are keyed by `index` and
/// assembled in index order. Every content delta is emitted: this loop only
/// serves a dispatched turn the person is watching, so text that is meant to be
/// read is not held back until the turn ends.
async fn consume_turn_stream(
    session: &LlmSession,
    mut stream: LlmStream,
    turn_seq: u32,
) -> Result<TurnReply, AishError> {
    let mut accumulated = String::with_capacity(4096);
    let mut reasoning_accumulated = String::with_capacity(1024);
    // index -> (id, name, arguments)
    let mut tool_calls_accum: HashMap<usize, (String, String, String, Option<serde_json::Value>)> =
        HashMap::with_capacity(8);

    let mut stream_done = false;
    let mut stream_eof = false;
    let mut stream_completed = false;
    let mut finish_reason: Option<String> = None;
    let mut text_buffer = String::with_capacity(4096);
    // Bytes of a character the transport split across two chunks. Decoding
    // each chunk on its own would put U+FFFD in a tool argument.
    let mut pending_utf8: Vec<u8> = Vec::new();
    let mut reasoning_started = false;
    let mut content_preview_started = false;
    let mut usage = TokenUsage::default();
    let cancel = session.cancellation_token_arc();

    while !stream_done {
        if session.cancellation_token().is_cancelled() {
            return Err(AishError::Cancelled);
        }

        let chunk_result = tokio::select! {
            biased;
            _ = wait_for_cancellation(&cancel) => return Err(AishError::Cancelled),
            r = stream.chunk() => r,
        };
        match chunk_result {
            Ok(Some(chunk)) => {
                push_utf8(&mut text_buffer, &mut pending_utf8, &chunk);
            }
            Ok(None) => {
                stream_eof = true;
                if !pending_utf8.is_empty() {
                    // The transport ended inside a character. A lossy decode is
                    // the only thing left; it is still better than dropping the
                    // tail of the frame.
                    text_buffer.push_str(&String::from_utf8_lossy(&pending_utf8));
                    pending_utf8.clear();
                }
                if !text_buffer.is_empty() {
                    // A stream may end without the blank line that delimits its
                    // last event; flush it so a final finish reason is not lost.
                    text_buffer.push_str("\n\n");
                }
            }
            Err(e) => {
                if reasoning_started {
                    session.emit_event(LlmEvent {
                        event_type: LlmEventType::ReasoningEnd,
                        data: serde_json::json!({}),
                        timestamp: now_timestamp(),
                        metadata: None,
                    });
                }
                return Err(e);
            }
        }

        while let Some(pos) = text_buffer.find("\n\n") {
            let block = text_buffer[..pos].to_string();
            text_buffer = text_buffer[pos + 2..].to_string();

            for line in block.lines() {
                let (events, chunk_usage) = StreamParser::parse_sse_chunk(line);
                if let Some(u) = chunk_usage {
                    // The final chunk carries cumulative totals, so assign
                    // instead of accumulating.
                    usage = u;
                }
                // Content is parsed before the tool call in the same frame, and
                // the frame's tool call does not change what this text is: the
                // person watching a worker sees it as it is written.
                for event in events {
                    match event {
                        SseEvent::ContentDelta(delta) => {
                            accumulated.push_str(&delta);
                            // The first delta carries everything before it so a
                            // renderer that opens a new block starts complete;
                            // later ones carry only their own increment.
                            if !content_preview_started {
                                content_preview_started = true;
                                session.emit_content_delta(&accumulated, &accumulated);
                            } else {
                                session.emit_content_delta(&delta, &accumulated);
                            }
                        }
                        SseEvent::ReasoningDelta(delta) => {
                            reasoning_accumulated.push_str(&delta);
                            if !reasoning_started {
                                reasoning_started = true;
                                session.emit_event(LlmEvent {
                                    event_type: LlmEventType::ReasoningStart,
                                    data: serde_json::json!({}),
                                    timestamp: now_timestamp(),
                                    metadata: None,
                                });
                            }
                            session.emit_event(LlmEvent {
                                event_type: LlmEventType::ReasoningDelta,
                                data: serde_json::json!({ "delta": delta }),
                                timestamp: now_timestamp(),
                                metadata: None,
                            });
                        }
                        SseEvent::ToolCallDelta {
                            index,
                            id,
                            name,
                            arguments,
                            provider_metadata,
                        } => {
                            let entry = tool_calls_accum.entry(index).or_insert_with(|| {
                                (String::new(), String::new(), String::new(), None)
                            });
                            if let Some(i) = id {
                                if !i.is_empty() {
                                    entry.0 = i;
                                }
                            }
                            if let Some(n) = name {
                                if !n.is_empty() {
                                    entry.1 = n;
                                }
                            }
                            if let Some(a) = arguments {
                                entry.2.push_str(&a);
                            }
                            if provider_metadata.is_some() {
                                entry.3 = provider_metadata;
                            }
                        }
                        SseEvent::Finish(reason) => {
                            finish_reason = Some(reason);
                        }
                        SseEvent::Done => {
                            stream_done = true;
                            stream_completed = true;
                        }
                    }
                }
            }
        }

        if stream_eof {
            break;
        }
    }

    if reasoning_started {
        session.emit_event(LlmEvent {
            event_type: LlmEventType::ReasoningEnd,
            data: serde_json::json!({}),
            timestamp: now_timestamp(),
            metadata: None,
        });
    }

    if usage.prompt_tokens > 0 || usage.completion_tokens > 0 {
        session.record_usage_public(usage);
    }

    // A cut-off stream is not a transport failure: retrying it would spend a
    // second request to learn the same thing, so the loop reports it instead.
    // Both shapes are cut off — the provider's token limit, and an EOF with
    // neither `[DONE]` nor a finish reason — exactly as the main chat path
    // classifies them.
    let truncated = finish_reason.as_deref() == Some("length")
        || (!stream_completed && finish_reason.is_none());

    let mut sorted_calls: Vec<(usize, (String, String, String, Option<serde_json::Value>))> =
        tool_calls_accum.into_iter().collect();
    sorted_calls.sort_by_key(|(index, _)| *index);

    let mut missing_names = Vec::new();
    let tool_calls: Vec<ToolCall> = sorted_calls
        .into_iter()
        .enumerate()
        .filter_map(
            |(seq_idx, (orig_idx, (id, name, args, provider_metadata)))| {
                // Providers do not always repeat the id in every delta; a synthetic
                // one keeps the call executable and unique within the turn.
                let id = if id.is_empty() {
                    format!("tc_{turn_seq}_{orig_idx}")
                } else {
                    id
                };
                if name.is_empty() {
                    missing_names.push(seq_idx);
                    None
                } else {
                    Some(ToolCall {
                        id,
                        name,
                        arguments: args,
                        provider_metadata,
                    })
                }
            },
        )
        .collect();

    if !missing_names.is_empty() {
        tracing::warn!(
            "Dropping streamed tool calls with missing name at indexes: {:?}",
            missing_names
        );
        session.emit_event(LlmEvent {
            event_type: LlmEventType::Error,
            data: serde_json::json!({
                "error_type": "stream_chunk_builder_error",
                "error_message": format!(
                    "tool_calls missing name at indexes: {:?}",
                    missing_names
                ),
            }),
            timestamp: now_timestamp(),
            metadata: None,
        });
    }

    Ok(TurnReply {
        content: if accumulated.is_empty() {
            None
        } else {
            Some(accumulated)
        },
        reasoning: if reasoning_accumulated.is_empty() {
            None
        } else {
            Some(reasoning_accumulated)
        },
        tool_calls,
        truncated,
    })
}

fn now_timestamp() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{mock_text_response, mock_tool_call_response};
    use crate::types::Tool;
    use aish_context::ContextBudgetPolicy;
    use aish_core::AishError;
    use std::sync::Arc;

    fn disable_context_budget(session: &mut LlmSession) {
        session.set_context_budget_policy(ContextBudgetPolicy {
            enabled: false,
            ..Default::default()
        });
    }

    struct MockTool {
        name: String,
        output: String,
    }

    impl MockTool {
        fn new(name: &str, output: &str) -> Self {
            Self {
                name: name.to_string(),
                output: output.to_string(),
            }
        }
    }

    impl Tool for MockTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "mock"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        fn execute(&self, _args: serde_json::Value) -> crate::types::ToolResult {
            crate::types::ToolResult::success(&self.output)
        }
    }

    fn test_session_with_responses(responses: Vec<Result<LlmResponse, AishError>>) -> LlmSession {
        let mut session = LlmSession::new("http://localhost", "key", "model", None, None);
        disable_context_budget(&mut session);
        session.set_test_chat_responses(responses);
        session
    }

    #[tokio::test]
    async fn test_loop_completes_on_text_response() {
        let mut session = test_session_with_responses(vec![Ok(mock_text_response("done"))]);
        session.register_tool(Box::new(MockTool::new("grep", "hits")));

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("search"),
            &[],
            &ToolLoopConfig {
                max_turns: 5,
                ..Default::default()
            },
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Complete);
        assert_eq!(outcome.text, "done");
    }

    #[tokio::test]
    async fn test_loop_executes_tool_calls_then_completes() {
        let mut session = test_session_with_responses(vec![
            Ok(mock_tool_call_response(&[(
                "c1",
                "grep",
                r#"{"pattern":"nginx"}"#,
            )])),
            Ok(mock_text_response("found nginx.conf")),
        ]);
        session.register_tool(Box::new(MockTool::new("grep", "grep output")));

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("find nginx"),
            &[],
            &ToolLoopConfig {
                max_turns: 5,
                ..Default::default()
            },
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Complete);
        assert_eq!(outcome.text, "found nginx.conf");
        assert!(outcome
            .new_messages
            .iter()
            .any(|m| { m.role == "tool" && m.text_content() == Some("grep output") }));
    }

    #[tokio::test]
    async fn test_loop_incomplete_at_max_turns() {
        let mut session = test_session_with_responses(vec![
            Ok(mock_tool_call_response(&[("c1", "grep", "{}")])),
            Ok(mock_tool_call_response(&[("c2", "grep", "{}")])),
        ]);
        session.register_tool(Box::new(MockTool::new("grep", "out")));

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("keep going"),
            &[],
            &ToolLoopConfig {
                max_turns: 1,
                ..Default::default()
            },
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Incomplete);
        assert!(outcome.text.starts_with("[incomplete: max turns reached]"));
    }

    /// Whether one request carried a notice of `source`.
    fn carries_notice(request: &crate::session::SentRequest, source: &str) -> bool {
        let marker = format!("<notice source=\"{source}\">");
        request.messages.iter().any(|message| {
            message.role == "user"
                && message
                    .text_content()
                    .is_some_and(|text| text.contains(&marker))
        })
    }

    /// The same call five times earns one line in the next request, and the
    /// line leaves the wire again as soon as that request is answered: the
    /// conversation the loop hands back must not contain it either.
    #[tokio::test]
    async fn a_repeated_call_is_warned_once_and_the_warning_is_not_replayed() {
        let same = ("grep", r#"{"pattern":"nginx"}"#);
        let mut responses = Vec::new();
        for index in 0..5 {
            responses.push(Ok(mock_tool_call_response(&[(
                &format!("c{index}"),
                same.0,
                same.1,
            )])));
        }
        responses.push(Ok(mock_tool_call_response(&[(
            "c5",
            "read_file",
            r#"{"path":"/tmp/x"}"#,
        )])));
        responses.push(Ok(mock_text_response("done")));

        let mut session = test_session_with_responses(responses);
        let sent = session.capture_sent_messages();
        session.register_tool(Box::new(MockTool::new("grep", "same output")));
        session.register_tool(Box::new(MockTool::new("read_file", "file")));

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("find nginx"),
            &[],
            &ToolLoopConfig {
                max_turns: 20,
                ..Default::default()
            },
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Complete);
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 7, "one request per step");
        assert!(
            !carries_notice(&sent[3], "loop"),
            "four identical calls are not a loop yet"
        );
        assert!(
            carries_notice(&sent[5], "loop"),
            "the request after the fifth identical call is told why"
        );
        assert!(
            !carries_notice(&sent[6], "loop"),
            "the warning is one turn only, not replayed"
        );
        assert_eq!(
            sent.iter()
                .filter(|req| carries_notice(req, "loop"))
                .count(),
            1,
            "one warning per stretch"
        );
        assert!(
            !outcome.new_messages.iter().any(|message| message
                .text_content()
                .is_some_and(|text| text.contains("<notice"))),
            "a notice is never part of the turn's evidence"
        );
    }

    /// The last request of a budget is the turn's closing report: the notice is
    /// there, the tools are gone, and the model's words survive into the
    /// incomplete text instead of being replaced by a machine marker.
    #[tokio::test]
    async fn the_last_step_asks_for_a_report_without_tools() {
        let mut session = test_session_with_responses(vec![
            Ok(mock_tool_call_response(&[("c1", "grep", "{}")])),
            Ok(mock_text_response("wrote report.md; not done: the index")),
        ]);
        let sent = session.capture_sent_messages();
        session.register_tool(Box::new(MockTool::new("grep", "out")));

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("index the tree"),
            &[],
            &ToolLoopConfig {
                max_turns: 2,
                ..Default::default()
            },
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Incomplete);
        assert!(
            outcome.text.contains("not done: the index"),
            "the closing words are kept for the card: {}",
            outcome.text
        );
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(
            sent[0]
                .tools
                .as_ref()
                .is_some_and(|tools| !tools.is_empty()),
            "the first step still has tools"
        );
        assert_eq!(sent[1].tools, None, "the closing step sends no tools");
        assert!(
            carries_notice(&sent[1], "budget"),
            "the closing step says why its tools are gone"
        );
    }

    /// A source polled at the step boundary reaches the model mid-turn, once.
    #[tokio::test]
    async fn a_step_notice_source_reaches_the_next_request_only() {
        struct Once(std::sync::Mutex<usize>);

        impl crate::notice::StepNoticeSource for Once {
            fn drain(&self) -> Vec<StepNotice> {
                let mut calls = self.0.lock().unwrap();
                *calls += 1;
                if *calls == 2 {
                    vec![StepNotice::new(
                        NoticeSource::Person,
                        crate::notice::person_notice("use the staging key"),
                    )]
                } else {
                    Vec::new()
                }
            }
        }

        let mut session = test_session_with_responses(vec![
            Ok(mock_tool_call_response(&[("c1", "grep", "{}")])),
            Ok(mock_text_response("used the staging key")),
        ]);
        let sent = session.capture_sent_messages();
        session.register_tool(Box::new(MockTool::new("grep", "out")));
        session.set_step_notice_source(Arc::new(Once(std::sync::Mutex::new(0))));

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("deploy"),
            &[],
            &ToolLoopConfig {
                max_turns: 5,
                ..Default::default()
            },
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Complete);
        let sent = sent.lock().unwrap();
        assert!(!carries_notice(&sent[0], "person"));
        assert!(carries_notice(&sent[1], "person"));
        assert!(
            sent[1].messages.iter().any(|message| message
                .text_content()
                .is_some_and(|text| text.contains("use the staging key"))),
            "the person's own words are inside the notice"
        );
    }

    /// A request that never completed did not deliver its notice: the source
    /// gets the person's message back, raw, so the next turn can carry it.
    #[tokio::test]
    async fn a_failed_request_restores_the_person_notice_to_its_source() {
        struct RestoringSource {
            drained: std::sync::Mutex<usize>,
            restored: std::sync::Mutex<Vec<StepNotice>>,
        }

        impl crate::notice::StepNoticeSource for RestoringSource {
            fn drain(&self) -> Vec<StepNotice> {
                let mut calls = self.drained.lock().unwrap();
                *calls += 1;
                if *calls == 1 {
                    vec![StepNotice::person("use the staging key")]
                } else {
                    Vec::new()
                }
            }

            fn restore(&self, notices: Vec<StepNotice>) {
                self.restored.lock().unwrap().extend(notices);
            }
        }

        let mut session =
            test_session_with_responses(vec![Err(AishError::Llm("rate limited".into()))]);
        session.register_tool(Box::new(MockTool::new("grep", "out")));
        let source = Arc::new(RestoringSource {
            drained: std::sync::Mutex::new(0),
            restored: std::sync::Mutex::new(Vec::new()),
        });
        session.set_step_notice_source(source.clone());

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("deploy"),
            &[],
            &ToolLoopConfig {
                max_turns: 5,
                ..Default::default()
            },
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Fatal);
        let restored = source.restored.lock().unwrap();
        assert_eq!(restored.len(), 1, "one notice went back");
        assert_eq!(
            restored[0].raw(),
            Some("use the staging key"),
            "the producer gets its own text back, not the wire wrapper"
        );
    }

    /// A gateway that answers a streaming request with one JSON body still has
    /// to say whether the text is an answer or a prefix.
    #[tokio::test]
    async fn a_json_reply_cut_at_the_token_limit_is_incomplete() {
        let mut session =
            test_session_with_responses(vec![Ok(LlmResponse::Json(serde_json::json!({
                "choices": [{
                    "message": {"role": "assistant", "content": "half a sentence"},
                    "finish_reason": "length"
                }]
            })))]);
        session.register_tool(Box::new(MockTool::new("grep", "out")));

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("finish the sentence"),
            &[],
            &ToolLoopConfig {
                max_turns: 5,
                ..Default::default()
            },
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Fatal);
        assert!(
            matches!(outcome.error, Some(AishError::IncompleteResponse)),
            "a length-cut JSON reply is a prefix, not an answer: {:?}",
            outcome.error
        );
    }

    /// A transport chunk can split a multi-byte character inside a tool
    /// argument; the reconstructed call must target the path the model wrote.
    #[tokio::test]
    async fn a_multibyte_character_split_across_chunks_stays_whole() {
        let frame = |payload: serde_json::Value| format!("data: {payload}\n\n");
        let whole = [
            frame(serde_json::json!({
                "choices": [{"delta": {"content": "漢"}}]
            })),
            frame(serde_json::json!({
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0,
                    "id": "c1",
                    "function": {"name": "read_file", "arguments": r#"{"path":"漢.txt"}"#}
                }]}}]
            })),
            frame(serde_json::json!({
                "choices": [{"delta": {}, "finish_reason": "tool_calls"}]
            })),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        let split = whole.rfind('漢').expect("the tool argument has one") + 1;
        let (first, second) = whole.as_bytes().split_at(split);
        let chunks: Vec<Result<bytes::Bytes, AishError>> = vec![
            Ok(bytes::Bytes::copy_from_slice(first)),
            Ok(bytes::Bytes::copy_from_slice(second)),
        ];
        let session = LlmSession::new("http://localhost", "key", "model", None, None);

        let reply = consume_turn_stream(
            &session,
            LlmStream::from_translated(Box::pin(futures::stream::iter(chunks))),
            1,
        )
        .await
        .expect("the stream decodes");

        assert_eq!(reply.content.as_deref(), Some("漢"));
        assert_eq!(
            reply.tool_calls[0].arguments, r#"{"path":"漢.txt"}"#,
            "the split character is not replaced"
        );
    }

    #[tokio::test]
    async fn test_loop_fatal_on_llm_error() {
        let mut session =
            test_session_with_responses(vec![Err(AishError::Llm("rate limited".into()))]);
        session.register_tool(Box::new(MockTool::new("grep", "out")));

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("task"),
            &[],
            &ToolLoopConfig::default(),
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Fatal);
        assert!(outcome.text.is_empty());
        assert!(outcome.error.is_some());
    }

    #[tokio::test]
    async fn test_loop_cancelled_when_token_fired() {
        let mut session =
            test_session_with_responses(vec![Ok(mock_tool_call_response(&[("c1", "grep", "{}")]))]);
        session.register_tool(Box::new(MockTool::new("grep", "out")));
        session.cancellation_token().cancel();

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("task"),
            &[],
            &ToolLoopConfig::default(),
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Cancelled);
    }

    /// Simulates Ctrl+C during a tool: the tool cancels the session token.
    /// The loop must abort before consuming another LLM turn (no invented
    /// "timeout" follow-up from the model).
    struct CancelSessionTool {
        token: std::sync::Arc<crate::CancellationToken>,
    }

    impl Tool for CancelSessionTool {
        fn name(&self) -> &str {
            "bash"
        }

        fn description(&self) -> &str {
            "mock cancel"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        fn execute(&self, _args: serde_json::Value) -> crate::types::ToolResult {
            self.token.cancel();
            crate::types::ToolResult {
                ok: false,
                output: "已中断".into(),
                meta: Some(serde_json::json!({
                    "dispatch_status": "short_circuit",
                    "reason": "user_cancelled",
                })),
            }
        }
    }

    #[tokio::test]
    async fn test_loop_stops_after_tool_cancels_session() {
        let mut session = test_session_with_responses(vec![
            Ok(mock_tool_call_response(&[(
                "c1",
                "bash",
                r#"{"command":"sleep 90"}"#,
            )])),
            // Must not be consumed — would be the "continue thinking" turn.
            Ok(mock_text_response(
                "sleep was interrupted by built-in timeout",
            )),
        ]);
        let token = session.cancellation_token_arc();
        session.register_tool(Box::new(CancelSessionTool { token }));

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("sleep 90"),
            &[],
            &ToolLoopConfig {
                max_turns: 5,
                ..Default::default()
            },
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Cancelled);
        assert!(
            session.cancellation_token().is_cancelled(),
            "session token must stay cancelled"
        );
        assert_eq!(
            outcome
                .new_messages
                .iter()
                .map(|m| m.role.as_str())
                .collect::<Vec<_>>(),
            vec!["assistant", "tool"],
            "cancellation must keep the completed tool round"
        );
        assert_eq!(outcome.new_messages[1].text_content(), Some("已中断"));
    }

    /// A tool that ends the turn, like `ask_supervisor` does.
    struct TurnEndingTool {
        name: String,
    }

    impl Tool for TurnEndingTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "mock turn-ending tool"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        fn execute(&self, _args: serde_json::Value) -> crate::types::ToolResult {
            crate::types::ToolResult {
                ok: true,
                output: "the turn ends here".into(),
                meta: Some(serde_json::json!({ "end_turn": true })),
            }
        }
    }

    /// A turn-ending tool result must stop the loop where the tool said so.
    ///
    /// The regression this guards: `ask_supervisor` recorded its question but
    /// the loop asked the model to continue, so the worker spent another model
    /// round on a turn whose only remaining input was a person's answer — and
    /// reported `Running` until that round came back. The second scripted
    /// response below stands in for that wasted round: it must never be
    /// requested.
    #[tokio::test]
    async fn test_loop_stops_after_a_turn_ending_tool() {
        let mut session = test_session_with_responses(vec![
            Ok(mock_tool_call_response(&[("c1", "ask_supervisor", "{}")])),
            Ok(mock_text_response("this round must never run")),
        ]);
        session.register_tool(Box::new(TurnEndingTool {
            name: "ask_supervisor".to_string(),
        }));

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("ask the person"),
            &[],
            &ToolLoopConfig {
                max_turns: 5,
                ..Default::default()
            },
        )
        .await;

        assert_eq!(
            outcome.status,
            LoopStatus::Complete,
            "a turn-ending tool is a normal ending, not a failure"
        );
        // The tool result is kept: the turn's record says what stopped it.
        assert!(
            outcome
                .new_messages
                .iter()
                .any(|m| m.role == "tool" && m.text_content() == Some("the turn ends here")),
            "the tool result must survive the early exit: {:?}",
            outcome.new_messages
        );
        // The scripted second response never ran: had the loop continued, this
        // turn's text would be that response's text.
        assert!(
            outcome.text.is_empty(),
            "the loop must not request another round after a turn-ending tool: {:?}",
            outcome.text
        );
    }

    /// A turn-ending result must not leave sibling calls without a result: a
    /// provider rejects an assistant message whose tool_call has no matching
    /// tool_result.
    #[tokio::test]
    async fn test_turn_ending_tool_backfills_the_rest_of_its_batch() {
        let mut session = test_session_with_responses(vec![Ok(mock_tool_call_response(&[
            ("c1", "ask_supervisor", "{}"),
            ("c2", "grep", "{}"),
        ]))]);
        session.register_tool(Box::new(TurnEndingTool {
            name: "ask_supervisor".to_string(),
        }));
        session.register_tool(Box::new(MockTool::new("grep", "must not run")));

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("ask and search"),
            &[],
            &ToolLoopConfig {
                max_turns: 5,
                ..Default::default()
            },
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Complete);
        let answered: Vec<&str> = outcome
            .new_messages
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        assert_eq!(
            answered,
            vec!["c1", "c2"],
            "every call in the batch needs a result"
        );
        let ran: Vec<&str> = outcome
            .new_messages
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.text_content())
            .collect();
        assert!(
            !ran.contains(&"must not run"),
            "the sibling after the turn-ending call never ran: {ran:?}"
        );
    }

    #[tokio::test]
    async fn test_loop_fatal_after_one_tool_preserves_messages() {
        // First turn: assistant calls `grep` and the tool returns a unique
        // marker. Second turn: LLM request fails. The loop must retain the
        // assistant tool-call message and the tool-result so the parent can
        // persist evidence of already-completed work (issue #489).
        let mut session = test_session_with_responses(vec![
            Ok(mock_tool_call_response(&[(
                "c1",
                "grep",
                r#"{"pattern":"x"}"#,
            )])),
            Err(AishError::Llm("upstream failure".into())),
        ]);
        session.register_tool(Box::new(MockTool::new("grep", "SUBAGENT_TOOL_OK")));

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("task"),
            &[],
            &ToolLoopConfig::default(),
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Fatal);
        assert!(outcome.error.is_some());
        // The accumulated messages must survive the fatal error.
        assert!(
            !outcome.new_messages.is_empty(),
            "partial messages must be preserved on fatal"
        );
        let has_tool_result = outcome
            .new_messages
            .iter()
            .any(|m| m.role == "tool" && m.text_content() == Some("SUBAGENT_TOOL_OK"));
        assert!(
            has_tool_result,
            "tool result must be retained in new_messages"
        );
    }

    #[tokio::test]
    async fn test_loop_fatal_after_multiple_tools_preserves_all() {
        // Two tool calls succeed, then the third LLM request fails. All
        // accumulated assistant/tool messages must be retained.
        let mut session = test_session_with_responses(vec![
            Ok(mock_tool_call_response(&[(
                "c1",
                "grep",
                r#"{"pattern":"a"}"#,
            )])),
            Ok(mock_tool_call_response(&[(
                "c2",
                "read_file",
                r#"{"path":"x"}"#,
            )])),
            Err(AishError::Llm("connection reset".into())),
        ]);
        session.register_tool(Box::new(MockTool::new("grep", "grep_out")));
        session.register_tool(Box::new(MockTool::new("read_file", "file_out")));

        let outcome = run_tool_loop_until_done(
            &session,
            &ChatMessage::user("task"),
            &[],
            &ToolLoopConfig::default(),
        )
        .await;

        assert_eq!(outcome.status, LoopStatus::Fatal);
        // 2 assistant tool-call messages + 2 tool-result messages = 4.
        assert_eq!(
            outcome.new_messages.len(),
            4,
            "all partial messages must be preserved: got {:?}",
            outcome.new_messages
        );
        let outputs: Vec<_> = outcome
            .new_messages
            .iter()
            .filter(|m| m.role == "tool")
            .map(|m| m.text_content().unwrap_or_default())
            .collect();
        assert!(outputs.contains(&"grep_out"), "grep result must survive");
        assert!(
            outputs.contains(&"file_out"),
            "read_file result must survive"
        );
    }

    mod streaming {
        use super::*;
        use crate::llm_stream::LlmStream;
        use futures::stream;
        use parking_lot::Mutex;
        use std::sync::Arc;

        /// One `data:` frame as it arrives on the wire.
        fn frame(json: serde_json::Value) -> String {
            format!("data: {json}\n\n")
        }

        fn sse_response(chunks: Vec<Result<bytes::Bytes, AishError>>) -> LlmResponse {
            LlmResponse::Stream(LlmStream::from_translated(Box::pin(stream::iter(chunks))))
        }

        fn ok_chunks(blocks: &[String]) -> Vec<Result<bytes::Bytes, AishError>> {
            blocks
                .iter()
                .map(|block| Ok(bytes::Bytes::from(block.clone())))
                .collect()
        }

        fn content_frame(text: &str) -> String {
            frame(serde_json::json!({
                "choices": [{"delta": {"content": text}}]
            }))
        }

        fn reasoning_frame(text: &str) -> String {
            frame(serde_json::json!({
                "choices": [{"delta": {"reasoning_content": text}}]
            }))
        }

        fn tool_frame(index: usize, id: &str, name: &str, args: &str) -> String {
            frame(serde_json::json!({
                "choices": [{"delta": {"tool_calls": [{
                    "index": index,
                    "id": id,
                    "function": {"name": name, "arguments": args}
                }]}}]
            }))
        }

        fn finish_frame(reason: &str) -> String {
            frame(serde_json::json!({
                "choices": [{"delta": {}, "finish_reason": reason}]
            }))
        }

        fn done_frame() -> String {
            "data: [DONE]\n\n".to_string()
        }

        fn capture_events(session: &mut LlmSession) -> Arc<Mutex<Vec<LlmEvent>>> {
            let events: Arc<Mutex<Vec<LlmEvent>>> = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&events);
            session.set_event_callback(Arc::new(move |event| {
                sink.lock().push(event);
                None
            }));
            events
        }

        fn content_deltas(events: &[LlmEvent]) -> Vec<String> {
            events
                .iter()
                .filter(|event| event.event_type == LlmEventType::ContentDelta)
                .filter_map(|event| event.data.get("delta").and_then(|v| v.as_str()))
                .map(str::to_string)
                .collect()
        }

        /// A streamed turn with tool calls must run the tools and complete,
        /// exactly as the non-streaming turn does — and the prose the model
        /// wrote alongside the call must have reached the listener as deltas.
        #[tokio::test]
        async fn streamed_turn_with_tool_calls_completes_and_emits_content_deltas() {
            let mut session = test_session_with_responses(vec![
                Ok(sse_response(ok_chunks(&[
                    reasoning_frame("let me look"),
                    content_frame("reading "),
                    tool_frame(0, "c1", "read_file", r#"{"path":"a.txt"}"#),
                    content_frame("the "),
                    content_frame("file"),
                    finish_frame("tool_calls"),
                    done_frame(),
                ]))),
                Ok(sse_response(ok_chunks(&[
                    content_frame("done"),
                    finish_frame("stop"),
                    done_frame(),
                ]))),
            ]);
            session.register_tool(Box::new(MockTool::new("read_file", "contents of a.txt")));
            let events = capture_events(&mut session);

            let outcome = run_tool_loop_until_done(
                &session,
                &ChatMessage::user("read a.txt"),
                &[],
                &ToolLoopConfig {
                    max_turns: 5,
                    stream: true,
                    ..Default::default()
                },
            )
            .await;

            assert_eq!(outcome.status, LoopStatus::Complete);
            assert_eq!(outcome.text, "done");
            assert!(
                outcome
                    .new_messages
                    .iter()
                    .any(|m| m.role == "tool" && m.text_content() == Some("contents of a.txt")),
                "the streamed tool call must execute: {:?}",
                outcome.new_messages
            );

            // The assistant turn rebuilt from the deltas carries the full text.
            let assistant = outcome
                .new_messages
                .iter()
                .find(|m| m.role == "assistant")
                .expect("assistant turn");
            assert_eq!(
                assistant.text_content(),
                Some("reading the file"),
                "deltas must accumulate into the assistant message"
            );

            let events = events.lock();
            let deltas = content_deltas(&events);
            // Every fragment is emitted: this loop serves a dispatched turn the
            // person is watching, so prose is painted as it is written, before
            // the tool call and after it. The first emission repeats everything
            // accumulated so far — the shape a renderer expects when it opens a
            // block — and each delta after it is incremental.
            assert_eq!(deltas, vec!["reading ", "the ", "file", "done"]);
            assert!(
                events
                    .iter()
                    .any(|e| e.event_type == LlmEventType::ReasoningDelta),
                "reasoning deltas must reach the listener"
            );
            assert!(events
                .iter()
                .any(|e| e.event_type == LlmEventType::ReasoningEnd));
            // One GenerationStart/End pair per turn.
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e.event_type == LlmEventType::GenerationStart)
                    .count(),
                2
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e.event_type == LlmEventType::GenerationEnd)
                    .count(),
                2
            );
        }

        /// A transport failure mid-stream loses one attempt, not the turn: the
        /// loop re-requests the same turn without streaming and finishes.
        #[tokio::test]
        async fn stream_transport_failure_falls_back_to_one_non_streaming_request() {
            let mut session = test_session_with_responses(vec![
                Ok(sse_response(vec![
                    Ok(bytes::Bytes::from(content_frame("partial"))),
                    Err(AishError::Llm("connection reset".into())),
                ])),
                Ok(mock_text_response("recovered")),
            ]);
            let events = capture_events(&mut session);

            let outcome = run_tool_loop_until_done(
                &session,
                &ChatMessage::user("answer"),
                &[],
                &ToolLoopConfig {
                    max_turns: 3,
                    stream: true,
                    ..Default::default()
                },
            )
            .await;

            assert_eq!(outcome.status, LoopStatus::Complete);
            // The scripted queue held exactly one non-streaming response: the
            // fact that this is its text is the proof the fallback ran once.
            assert_eq!(outcome.text, "recovered");
            // The retry is the same generation asked twice: one span, closed.
            let events = events.lock();
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e.event_type == LlmEventType::GenerationStart)
                    .count(),
                1
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e.event_type == LlmEventType::GenerationEnd)
                    .count(),
                1
            );
        }

        /// Two failed attempts are fatal: the fallback is one retry, not a loop.
        #[tokio::test]
        async fn stream_failure_then_fallback_failure_is_fatal() {
            let session = test_session_with_responses(vec![
                Ok(sse_response(vec![Err(AishError::Llm(
                    "connection reset".into(),
                ))])),
                Err(AishError::Llm("still down".into())),
            ]);

            let outcome = run_tool_loop_until_done(
                &session,
                &ChatMessage::user("answer"),
                &[],
                &ToolLoopConfig {
                    max_turns: 3,
                    stream: true,
                    ..Default::default()
                },
            )
            .await;

            assert_eq!(outcome.status, LoopStatus::Fatal);
            assert!(outcome.error.is_some());
        }

        /// With streaming off, an `LlmResponse::Stream` stays a hard error: a
        /// caller that asked for JSON must not silently get a stream.
        #[tokio::test]
        async fn non_streaming_caller_rejects_a_stream_response() {
            let session = test_session_with_responses(vec![Ok(sse_response(ok_chunks(&[
                content_frame("text"),
                done_frame(),
            ])))]);

            let outcome = run_tool_loop_until_done(
                &session,
                &ChatMessage::user("answer"),
                &[],
                &ToolLoopConfig {
                    max_turns: 3,
                    ..Default::default()
                },
            )
            .await;

            assert_eq!(outcome.status, LoopStatus::Fatal);
            let error = format!("{}", outcome.error.expect("error"));
            assert!(error.contains("non-streaming"), "{error}");
        }

        /// A truncated stream (`finish_reason: length`) is incomplete, not a
        /// clean stop — the non-streaming path makes the same call.
        #[tokio::test]
        async fn stream_finishing_on_length_is_incomplete() {
            // One scripted response only: a truncation is terminal, so no
            // fallback request may be spent on it.
            let session = test_session_with_responses(vec![Ok(sse_response(ok_chunks(&[
                content_frame("half an ans"),
                finish_frame("length"),
                done_frame(),
            ])))]);

            let outcome = run_tool_loop_until_done(
                &session,
                &ChatMessage::user("answer"),
                &[],
                &ToolLoopConfig {
                    max_turns: 3,
                    stream: true,
                    ..Default::default()
                },
            )
            .await;

            assert_eq!(
                outcome.status,
                LoopStatus::Fatal,
                "a cut-off reply is not an answer"
            );
            assert!(matches!(outcome.error, Some(AishError::IncompleteResponse)));
        }
    }
}
#[cfg(test)]
mod sub_agent_dedupe_tests {
    use super::*;
    use crate::agents::{mock_text_response, mock_tool_call_response};
    use crate::types::Tool;
    use aish_context::ContextBudgetPolicy;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    struct CountingTool {
        calls: Arc<AtomicU32>,
    }

    impl Tool for CountingTool {
        fn name(&self) -> &str {
            "count"
        }
        fn description(&self) -> &str {
            "count"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn execute(&self, _args: serde_json::Value) -> crate::types::ToolResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            crate::types::ToolResult::success("ok")
        }
    }

    async fn run(calls: Arc<AtomicU32>, batch: Vec<(&str, &str, &str)>) -> LoopOutcome {
        let mut session = LlmSession::new("http://localhost", "key", "model", None, None);
        session.set_context_budget_policy(ContextBudgetPolicy {
            enabled: false,
            ..Default::default()
        });
        session.register_tool(Box::new(CountingTool { calls }));
        session.set_test_chat_responses(vec![
            Ok(mock_tool_call_response(&batch)),
            Ok(mock_text_response("done")),
        ]);
        run_tool_loop_until_done(
            &session,
            &ChatMessage::user("go"),
            &[],
            &ToolLoopConfig {
                max_turns: 5,
                ..Default::default()
            },
        )
        .await
    }

    fn tool_ids(outcome: &LoopOutcome) -> Vec<String> {
        outcome
            .new_messages
            .iter()
            .filter(|m| m.role == "tool")
            .map(|m| m.tool_call_id.clone().unwrap_or_default())
            .collect()
    }

    #[tokio::test]
    async fn identical_duplicate_ids_execute_once_in_sub_agent_loop() {
        let calls = Arc::new(AtomicU32::new(0));
        let outcome = run(
            calls.clone(),
            vec![("dup", "count", "{}"), ("dup", "count", "{}")],
        )
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(tool_ids(&outcome), ["dup"]);
    }

    #[tokio::test]
    async fn conflicting_duplicate_ids_are_rejected_without_dispatch() {
        let calls = Arc::new(AtomicU32::new(0));
        let outcome = run(
            calls.clone(),
            vec![
                ("dup", "count", r#"{"a":1}"#),
                ("dup", "count", r#"{"a":2}"#),
            ],
        )
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(tool_ids(&outcome), ["dup"]);
        let result = outcome
            .new_messages
            .iter()
            .find(|m| m.role == "tool")
            .and_then(|m| m.text_content())
            .unwrap_or_default();
        assert!(
            result.contains("conflicting duplicate tool call ID"),
            "{result}"
        );
    }

    #[tokio::test]
    async fn distinct_ids_still_execute_separately() {
        let calls = Arc::new(AtomicU32::new(0));
        let outcome = run(
            calls.clone(),
            vec![("a", "count", "{}"), ("b", "count", "{}")],
        )
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(tool_ids(&outcome), ["a", "b"]);
    }
}
