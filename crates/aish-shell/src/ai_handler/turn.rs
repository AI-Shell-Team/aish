use std::sync::Arc;

use aish_context::ContextMessage;
use aish_core::MemoryType;
use aish_llm::ChatMessage;

use super::{
    is_turn_note, AiHandler, TURN_NOTE_CANCELLED, TURN_NOTE_PREFIX, TURN_NOTE_PROVIDER_ERROR,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PartialTurnStop {
    ProviderError,
    EmptyResponse,
    IncompleteResponse,
    IterationLimit,
    Cancelled,
}

/// Finalizes a mirrored bridge turn if `handle_question` is dropped before it
/// reaches one of the explicit success/failure paths.
struct BridgeTurnGuard {
    bridge: Arc<crate::agent_bridge::AgentBridge>,
    turn_id: String,
    armed: bool,
}

impl BridgeTurnGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for BridgeTurnGuard {
    fn drop(&mut self) {
        if self.armed {
            self.bridge
                .finish_turn_failed(&self.turn_id, "interrupted", true);
        }
    }
}

impl AiHandler {
    /// Reset hints from the previous partial turn before a new turn starts.
    fn reset_partial_turn_hint(&mut self) {
        self.last_partial_turn_steps = 0;
        self.last_partial_turn_limit = false;
        self.last_partial_turn_cancelled = false;
    }

    fn finish_turn_checkpoint(&self) {
        if let Some(checkpoint) = &self.turn_checkpoint {
            checkpoint.finish_turn();
        }
    }

    /// Append this turn's user + model/tool messages to the persistent
    /// context. Messages already written by a successful checkpoint update
    /// only the in-memory context; any uncheckpointed suffix is recorded once
    /// through the ordinary transcript path.
    fn append_turn_messages(&mut self, question_processed: &str, messages: &[ChatMessage]) {
        let mut turn_messages = Vec::with_capacity(messages.len() + 1);
        turn_messages.push(ContextMessage {
            role: "user".to_string(),
            content: question_processed.to_string(),
            memory_type: MemoryType::Llm,
            name: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        });
        turn_messages.extend(self.redact_turn_messages(messages));
        let flags = self.turn_checkpoint.as_ref().map_or_else(
            || vec![false; turn_messages.len()],
            |checkpoint| checkpoint.persisted_flags(&turn_messages),
        );
        for (ctx_msg, persisted) in turn_messages.into_iter().zip(flags) {
            if persisted {
                self.context_manager.add_memory_persisted(ctx_msg);
            } else {
                self.context_manager.add_memory(MemoryType::Llm, ctx_msg);
            }
        }
    }

    /// Handle an AI question: send to LLM and return the response text.
    pub async fn handle_question(&mut self, question: &str) -> aish_core::Result<String> {
        // Reset hints from the previous turn before any await; a cancelled
        // turn that is dropped before process_input must not report stale
        // saved-step counts. The caller resets cancellation before arming the
        // SIGINT handler so a Ctrl+C accepted during pre-send work is kept.
        self.reset_partial_turn_hint();

        // Step 1: Process @skill references in the question
        let question_processed = self.inject_skill_prefix(question);
        let mut bridge_turn = self.agent_bridge.as_ref().map(|bridge| {
            let turn_id = bridge.begin_turn(&question_processed);
            BridgeTurnGuard {
                bridge: Arc::clone(bridge),
                turn_id,
                armed: true,
            }
        });

        // Step 2: Auto-recall relevant memories into context
        self.recall_memories(&question_processed);
        // Step 3: Inject loaded skills into context as knowledge
        self.inject_skills();

        // Step 3b: Reconcile project instruction files against the current
        // working directory. Pure state update — the rendered block is
        // appended as a context message in step 5 below.
        self.inject_project_instructions();

        // Step 4: Compact persistent context before building messages.
        let plan_state = self.plan_state();
        let compact_report = self.compact_context_before_send(&plan_state).await;
        if self.llm_session.cancellation_token().is_cancelled() {
            if let Some(guard) = bridge_turn.as_mut() {
                guard.disarm();
                guard.bridge.finish_turn_failed(
                    &guard.turn_id,
                    &aish_core::AishError::Cancelled.to_string(),
                    true,
                );
            }
            return Err(aish_core::AishError::Cancelled);
        }
        if compact_report.microcompact.changed_messages > 0 || compact_report.full_compact.is_some()
        {
            tracing::info!(
                before_tokens = compact_report.before_tokens,
                after_tokens = compact_report.after_tokens,
                micro_changed = compact_report.microcompact.changed_messages,
                full_compact = compact_report.full_compact.is_some(),
                "AI context compacted before question send"
            );
        }

        // Step 5: Build context and system messages.
        // The static core goes as the main system_message (stable prefix).
        // The dynamic env block (cwd + temporal context) is appended as a
        // persistent message at the natural turn position — right before
        // this turn's user message — so it replays byte-identically next
        // turn. Placing it in front of the history instead would bust the
        // whole prefix whenever cwd or the clock changes.
        let (static_core, env_block) = self.system_message_parts();
        // Append-only with consecutive dedupe: skip when the block is
        // unchanged (same cwd, same minute) so history does not accumulate
        // identical env blocks; a change appends a new block at the natural
        // turn position.
        self.context_manager
            .append_dedupe_system("**Environment Update:**", &env_block);
        self.sync_write_mode_notice();

        // The project-instructions block rides as an APPENDED context
        // message (same append-dedupe contract as the env block above).
        // Prefix-cache rationale: the provider cache matches the longest
        // common PREFIX of the message list. Putting this block in the
        // system message (even at its tail) busts the cache for EVERY
        // message after the system on any AGENTS.md change or cross-project
        // cd. As an appended message, a change costs only the new block +
        // the new question; all prior history stays hit.
        //
        // Empty rendered block: when instructions WERE loaded earlier
        // (leaving a project, deleting every AGENTS.md), append the
        // explicit no-instructions notice so stale rules from the previous
        // project do not stay the newest block in history. When nothing
        // was ever loaded, append nothing (pure noise otherwise).
        let pi_block = self.project_instructions.rendered();
        let block = if pi_block.is_empty() {
            let had_instructions = self.context_manager.messages_snapshot().iter().any(|m| {
                m.role == "system"
                    && (m.content.contains("<repo-rules>") || m.content.contains("<dir-context>"))
            });
            if had_instructions {
                aish_prompts::NO_INSTRUCTIONS_NOTICE
            } else {
                ""
            }
        } else {
            &pi_block
        };
        self.context_manager
            .append_dedupe_system("<project-instructions>", block);
        let context_messages = self.build_context_messages();

        // Step 6: Extract images from the question text
        let extracted = crate::image::extract_images(&question_processed);
        for warning in &extracted.warnings {
            eprintln!("{}", warning);
        }
        if !extracted.attached.is_empty() {
            for img in &extracted.attached {
                if img.size_bytes >= 1024 {
                    eprintln!(
                        "{}",
                        crate::theme::faint(&format!(
                            "📎 Attached image: {} ({:.1} KB)",
                            img.filename,
                            img.size_bytes as f64 / 1024.0
                        ))
                    );
                } else {
                    eprintln!(
                        "{}",
                        crate::theme::faint(&format!(
                            "📎 Attached image: {} ({} B)",
                            img.filename, img.size_bytes
                        ))
                    );
                }
            }
            if extracted.attached.len() > 1 {
                eprintln!(
                    "{}",
                    crate::theme::faint(&format!(
                        "📎 {} images attached",
                        extracted.attached.len()
                    ))
                );
            }
        }

        // Step 7: Build user message (with or without images)
        let user_msg = if extracted.image_urls.is_empty() {
            ChatMessage::user(&question_processed)
        } else {
            ChatMessage::user_with_images(extracted.cleaned_text, extracted.image_urls)
        };
        if let Some(checkpoint) = &self.turn_checkpoint {
            checkpoint.begin_turn(
                self.context_manager.messages_snapshot(),
                question_processed.clone(),
            );
        }
        let process_result = match self
            .llm_session
            .process_input(&user_msg, &context_messages, Some(&static_core), true)
            .await
        {
            Ok(result) => {
                // Clear the stale partial-turn count so a later error path
                // never reports evidence from an already-completed turn.
                self.reset_partial_turn_hint();
                if self.llm_session.cancellation_token().is_cancelled() {
                    let steps = result
                        .new_messages
                        .iter()
                        .filter(|message| {
                            message.role == "tool"
                                && !message
                                    .text_content()
                                    .is_some_and(aish_llm::is_skipped_tool_result)
                        })
                        .count();
                    if steps > 0 {
                        self.last_partial_turn_steps = steps;
                        self.last_partial_turn_cancelled = true;
                    }
                }
                result
            }
            Err(err) => {
                // Issue #452: the provider died mid-turn (404/429/5xx after
                // tools already ran). Issue #572: the user chose to stop at
                // the tool-call iteration limit. Persist the completed
                // tool-call evidence before propagating the error so the
                // next turn — and a resumed session — can see what was
                // already done and must not blindly redo.
                if matches!(err, aish_core::AishError::IterationLimit) {
                    self.commit_partial_turn_stopped_at_limit(&question_processed);
                } else {
                    self.commit_partial_turn(&question_processed, &err);
                }
                // Providers can bill requests that end in an empty or
                // incomplete response. Persist usage before propagating the
                // error so an immediate exit does not lose the request.
                self.persist_token_usage();
                if let Some(guard) = bridge_turn.as_mut() {
                    guard.disarm();
                    guard.bridge.finish_turn_failed(
                        &guard.turn_id,
                        &err.to_string(),
                        matches!(err, aish_core::AishError::Cancelled),
                    );
                }
                return Err(err);
            }
        };
        let response = process_result.text;

        // Surface the persistent-layer compaction mode to the UI (the send
        // path no longer compacts outgoing copies).
        let compaction_mode: Option<&'static str> = if compact_report.full_compact.is_some() {
            Some("full_compact")
        } else if compact_report.microcompact.changed_messages > 0 {
            Some("microcompact")
        } else {
            None
        };
        self.llm_session.set_last_turn_compaction(compaction_mode);

        // Step 7: Store the exchange in context.
        //
        // For turns with tool calls, persist the full intermediate history
        // (assistant tool_calls + tool results) so the next turn — and a
        // resumed session — can see what the AI executed. `new_messages`
        // never contains the final assistant text, so the response is
        // appended unconditionally without duplication.
        self.append_turn_messages(&question_processed, &process_result.new_messages);
        self.context_manager
            .add_message("assistant", &response, MemoryType::Llm);
        self.context_manager.trim();
        self.finish_turn_checkpoint();

        // Step 8: Auto-retain user preferences/facts
        self.auto_retain_memory(&question_processed, &response);

        // Step 9: Persist token usage delta to disk
        self.persist_token_usage();

        if let Some(guard) = bridge_turn.as_mut() {
            guard.disarm();
            if self.llm_session.cancellation_token().is_cancelled() {
                guard
                    .bridge
                    .finish_turn_failed(&guard.turn_id, "interrupted", true);
            } else {
                guard.bridge.finish_turn_success(&guard.turn_id, &response);
            }
        }

        Ok(response)
    }

    /// Persist a partial turn left by a mid-turn provider failure (issue
    /// #452), an inconclusive response, or the user stopping at the
    /// tool-call iteration limit (issue #572). Drains the tool-loop messages
    /// the LLM session retained
    /// before the error and commits them to the context manager with the
    /// same redaction/capping as a successful turn. The stored slice starts
    /// with the user message (prepended by the session), so only the tool
    /// messages are appended here — the user entry is committed explicitly
    /// to keep ordering identical to the success path.
    ///
    /// After this runs the persisted context stays self-consistent: every
    /// assistant tool_call has a matching tool_result, so the next request
    /// (retry or model switch) replays the completed work and the provider
    /// sees the evidence instead of dangling calls.
    fn commit_partial_turn(&mut self, question_processed: &str, error: &aish_core::AishError) {
        let partial = self.llm_session.take_last_partial_turn();
        let stop = match error {
            aish_core::AishError::EmptyResponse => PartialTurnStop::EmptyResponse,
            aish_core::AishError::IncompleteResponse => PartialTurnStop::IncompleteResponse,
            aish_core::AishError::Cancelled => PartialTurnStop::Cancelled,
            _ => PartialTurnStop::ProviderError,
        };
        self.commit_partial_messages(question_processed, &partial, stop);
    }

    /// Issue #572 variant: commit a partial turn that ended because the
    /// user chose to stop at the tool-call iteration limit. The synthetic
    /// note and the user hint differ from the provider-failure case so the
    /// persisted record is not misdescribed as a provider error.
    fn commit_partial_turn_stopped_at_limit(&mut self, question_processed: &str) {
        let partial = self.llm_session.take_last_partial_turn();
        self.commit_partial_messages(
            question_processed,
            &partial,
            PartialTurnStop::IterationLimit,
        );
    }

    /// Issue #779: commit evidence from a turn whose future was dropped by
    /// the shell's Ctrl+C select before `handle_question` returned. The
    /// session snapshots each completed tool round before awaiting the
    /// provider, so the drained slice is complete and paired. The user
    /// question is recovered from the slice's leading user message.
    ///
    /// Safe to call after `handle_question`'s own `Cancelled` path already
    /// committed the turn: an empty buffer is a no-op and keeps the recorded
    /// step count for the user hint.
    pub fn commit_cancelled_turn(&mut self) {
        let partial = self.llm_session.take_last_partial_turn();
        if partial.is_empty() {
            self.finish_turn_checkpoint();
            return;
        }
        let question = self
            .turn_checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint.current_question())
            .unwrap_or_else(|| {
                partial
                    .first()
                    .filter(|m| m.role == "user")
                    .and_then(|m| m.content.as_ref())
                    .and_then(|content| content.to_text())
                    .unwrap_or_default()
            });
        self.commit_partial_messages(&question, &partial, PartialTurnStop::Cancelled);
    }

    /// Shared commit path: append the user message, the completed
    /// tool-call/tool-result pairs (redacted), and a synthetic assistant
    /// note describing why the turn stopped. `stop` selects the note text
    /// and the user-hint state exposed to the shell.
    pub(super) fn commit_partial_messages(
        &mut self,
        question_processed: &str,
        partial: &[ChatMessage],
        stop: PartialTurnStop,
    ) {
        if partial.is_empty() {
            self.reset_partial_turn_hint();
            self.finish_turn_checkpoint();
            return;
        }
        // The session prepends the user message; the shell commits it here
        // (same as the success path) and skips it in the message slice.
        let tool_messages = if partial.first().is_some_and(|m| m.role == "user") {
            &partial[1..]
        } else {
            partial
        };
        self.last_partial_turn_steps = tool_messages
            .iter()
            .filter(|message| {
                message.role == "tool"
                    && !message
                        .text_content()
                        .is_some_and(aish_llm::is_skipped_tool_result)
            })
            .count();
        self.last_partial_turn_limit = stop == PartialTurnStop::IterationLimit;
        self.last_partial_turn_cancelled = stop == PartialTurnStop::Cancelled;

        if tool_messages.is_empty() {
            self.finish_turn_checkpoint();
            return;
        }
        self.append_turn_messages(question_processed, tool_messages);
        // No final assistant text exists (the turn stopped), so nothing is
        // appended after the tool messages. Mark why the transcript stopped
        // and that the evidence above was already executed, so the next turn
        // does not treat a failed final response as permission to repeat it.
        let note = match stop {
            PartialTurnStop::IterationLimit => {
                "[turn stopped by the user at the tool-call iteration limit; the tool results above are completed evidence — do not re-run completed side effects]"
            }
            PartialTurnStop::Cancelled => TURN_NOTE_CANCELLED,
            PartialTurnStop::EmptyResponse => {
                "[turn status: inconclusive; reason: empty_response; the tool results above are completed evidence — do not re-run completed side effects]"
            }
            PartialTurnStop::IncompleteResponse => {
                "[turn status: incomplete; reason: incomplete_response; the tool results above are completed evidence — do not re-run completed side effects]"
            }
            PartialTurnStop::ProviderError => TURN_NOTE_PROVIDER_ERROR,
        };
        debug_assert!(
            is_turn_note(note),
            "every synthetic note must keep the {TURN_NOTE_PREFIX:?} prefix"
        );
        self.context_manager
            .add_message("assistant", note, MemoryType::Llm);
        self.context_manager.trim();
        let reason = match stop {
            PartialTurnStop::IterationLimit => "iteration-limit stop",
            PartialTurnStop::Cancelled => "user cancellation",
            PartialTurnStop::EmptyResponse => "empty provider response",
            PartialTurnStop::IncompleteResponse => "incomplete provider response",
            PartialTurnStop::ProviderError => "provider failure",
        };
        tracing::info!(
            messages = tool_messages.len(),
            reason,
            "Persisted partial-turn tool evidence"
        );
        self.finish_turn_checkpoint();
    }

    /// Number of tool-loop messages persisted by the most recent
    /// `commit_partial_turn` call (0 when the last turn succeeded). Used by
    /// the shell to tell the user what survived a mid-turn failure.
    pub fn last_partial_turn_step_count(&self) -> usize {
        self.last_partial_turn_steps
    }

    /// Whether the most recent partial turn was stopped at the iteration
    /// limit (issue #572) rather than by a provider failure; used by the
    /// shell to pick the matching user hint.
    pub fn last_partial_turn_stopped_at_limit(&self) -> bool {
        self.last_partial_turn_limit
    }

    /// Whether the most recent partial turn was stopped by user cancellation
    /// (issue #779); selects the cancellation-specific user hint.
    pub fn last_partial_turn_stopped_by_cancel(&self) -> bool {
        self.last_partial_turn_cancelled
    }

    /// Convert a turn's intermediate ChatMessages into persistable
    /// ContextMessages, applying secret redaction and a size cap to tool
    /// results before they enter long-lived context.
    pub(super) fn redact_turn_messages(&self, messages: &[ChatMessage]) -> Vec<ContextMessage> {
        crate::turn_checkpoint::redact_turn_messages(messages, self.secret_redactor.as_ref())
    }
}
