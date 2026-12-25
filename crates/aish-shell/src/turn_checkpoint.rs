//! Durable mid-turn tool evidence (issue #748).
//!
//! The foreground shell can be terminated by SIGHUP or SIGKILL while it waits
//! for the next model reply, after a tool call has already completed. The
//! in-memory partial-turn snapshot in `LlmSession` cannot survive that. This
//! module checkpoints each completed tool round into the session database
//! (transcript + context snapshot, one transaction) before the provider
//! await, and lets the final commit reuse those rows without duplicating the
//! append-only transcript.

use std::path::Path;
use std::sync::{Arc, Mutex};

use aish_context::ContextMessage;
use aish_core::{ContextToolCall, MemoryType};
use aish_llm::ChatMessage;
use aish_session::{SessionContextMessage, SessionStore};

use crate::session_transcript::TranscriptSessionHandle;

/// Secret redactor shared by context persistence paths.
pub type SecretRedactor = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// Convert wire messages into persistable context messages, applying secret
/// redaction and pairing repair. Shared by final turn commits and durable
/// checkpoints so both paths store byte-identical evidence.
pub fn redact_turn_messages(
    messages: &[ChatMessage],
    secret_redactor: Option<&SecretRedactor>,
) -> Vec<ContextMessage> {
    // Write-time pairing repair: only persist tool_calls that actually
    // received results, and drop orphan results, so the stored context is
    // self-consistent without relying on the send-path sanitizer.
    let called: std::collections::HashSet<&str> = messages
        .iter()
        .filter(|m| m.role == "assistant")
        .flat_map(|m| m.tool_calls.iter().flatten())
        .map(|tc| tc.id.as_str())
        .collect();
    let answered: std::collections::HashSet<&str> = messages
        .iter()
        .filter(|m| m.role == "tool")
        .filter_map(|m| m.tool_call_id.as_deref())
        .filter(|id| called.contains(id))
        .collect();

    messages
        .iter()
        .filter(|m| m.content.is_none() || m.text_content().is_some())
        .filter(|m| {
            m.role != "tool"
                || m.tool_call_id
                    .as_deref()
                    .is_some_and(|id| called.contains(id))
        })
        .filter_map(|m| {
            let kept_calls: Option<Vec<ContextToolCall>> = m.tool_calls.as_ref().map(|calls| {
                calls
                    .iter()
                    .filter(|tc| answered.contains(tc.id.as_str()))
                    .map(|tc| {
                        // Arguments routinely echo secrets (e.g. bearer
                        // tokens inside bash commands); redact for the
                        // same persistence contract as final commits.
                        let arguments = match secret_redactor {
                            Some(redactor) => redactor(&tc.arguments),
                            None => tc.arguments.clone(),
                        };
                        ContextToolCall {
                            id: tc.id.clone(),
                            name: tc.name.clone(),
                            arguments,
                            provider_metadata: tc.provider_metadata.clone(),
                        }
                    })
                    .collect()
            });
            if m.role == "assistant"
                && m.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
                && kept_calls.as_ref().is_none_or(|c| c.is_empty())
                && m.text_content().is_none_or(|t| t.is_empty())
            {
                return None;
            }

            // Non-text content (image blocks) cannot round-trip through
            // ContextMessage and is skipped above. Tool-call assistant
            // messages commonly have null content — keep them with an
            // empty string so their tool_calls stay paired with results.
            let mut content = m.text_content().unwrap_or("").to_string();
            if m.role == "tool" {
                if let Some(redactor) = secret_redactor {
                    content = redactor(&content);
                }
                // Backstop only: construction already capped the wire bytes.
                content = aish_llm::cap_tool_output(content);
            }

            Some(ContextMessage {
                role: m.role.clone(),
                content,
                memory_type: MemoryType::Llm,
                name: m.name.clone(),
                tool_call_id: m.tool_call_id.clone(),
                tool_calls: kept_calls.filter(|c| !c.is_empty()),
                // Reasoning content must replay byte-identically or the
                // provider prompt cache busts at this message on every
                // following turn. Redaction is string-preserving.
                reasoning_content: m.reasoning_content.as_ref().map(|r| match secret_redactor {
                    Some(redactor) => redactor(r),
                    None => r.clone(),
                }),
            })
        })
        .collect()
}

/// Convert a persisted context message back into the session-model variant.
fn session_message(message: &ContextMessage) -> SessionContextMessage {
    SessionContextMessage {
        role: message.role.clone(),
        content: message.content.clone(),
        memory_type: message.memory_type.clone(),
        name: message.name.clone(),
        tool_call_id: message.tool_call_id.clone(),
        tool_calls: message.tool_calls.clone(),
        reasoning_content: message.reasoning_content.clone(),
    }
}

struct ActiveTurn {
    base_context: Vec<ContextMessage>,
    /// Redacted user + completed tool rounds already written by this turn.
    turn_messages: Vec<ContextMessage>,
    /// True once at least one completed round was durably checkpointed and no
    /// later checkpoint failed.
    checkpointed: bool,
    /// Any checkpoint failure disables further checkpoints for this turn so
    /// the final commit writes the full turn instead of losing a round.
    failed: bool,
}

/// Crash-safe checkpoints for the active main-session turn.
pub struct DurableTurnCheckpoint {
    session: TranscriptSessionHandle,
    store: Option<Mutex<SessionStore>>,
    redactor: Option<SecretRedactor>,
    active: Mutex<Option<ActiveTurn>>,
}

impl DurableTurnCheckpoint {
    /// Open the checkpoint store. Like the transcript recorder, an unopenable
    /// database degrades to a no-op checkpoint; the conversation still works.
    pub fn new(
        path: Option<&Path>,
        session: TranscriptSessionHandle,
        redactor: Option<SecretRedactor>,
    ) -> Self {
        let store = match SessionStore::open(path) {
            Ok(store) => Some(Mutex::new(store)),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "turn checkpoint could not open session db; checkpoints will be skipped"
                );
                None
            }
        };
        Self {
            session,
            store,
            redactor,
            active: Mutex::new(None),
        }
    }

    /// Capture the committed context before this turn starts. The snapshot
    /// written by checkpoints is this base plus the turn's completed evidence.
    pub fn begin_turn(&self, base_context: Vec<ContextMessage>) {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        *active = Some(ActiveTurn {
            base_context,
            turn_messages: Vec::new(),
            checkpointed: false,
            failed: false,
        });
    }

    /// Clear the active turn after its final commit or cancellation handling.
    pub fn finish_turn(&self) {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        *active = None;
    }

    /// Whether the active turn's completed user/tool messages were written by
    /// checkpoints and must not be appended to the transcript a second time.
    pub fn turn_checkpointed(&self) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|turn| turn.checkpointed)
    }

    /// Persist one completed tool round (synchronous, before the provider
    /// await). `round` is `[assistant(tool_calls), tool(result)...]` with every
    /// call paired; the user message is included on the first round.
    pub fn checkpoint_round(&self, user_msg: &ChatMessage, round: &[ChatMessage]) {
        if round.is_empty() {
            return;
        }
        let Some(store) = self.store.as_ref() else {
            return;
        };
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let Some(turn) = active.as_mut() else {
            return;
        };
        if turn.failed {
            return;
        }

        let mut raw = Vec::with_capacity(round.len() + 1);
        let first_round = turn.turn_messages.is_empty();
        if first_round {
            raw.push(user_msg.clone());
        }
        raw.extend_from_slice(round);
        let new_messages = redact_turn_messages(&raw, self.redactor.as_ref());
        if !new_messages.iter().any(|message| message.role == "tool") {
            return;
        }

        let mut pending = turn.turn_messages.clone();
        pending.extend(new_messages.iter().cloned());
        let mut snapshot = turn.base_context.clone();
        snapshot.extend(pending.iter().cloned());
        let session_messages: Vec<SessionContextMessage> =
            new_messages.iter().map(session_message).collect();
        let snapshot_messages: Vec<SessionContextMessage> =
            snapshot.iter().map(session_message).collect();

        let session_uuid = self.session.current();
        let result = {
            let store = store.lock().unwrap_or_else(|e| e.into_inner());
            store.record_turn_checkpoint(&session_uuid, &session_messages, &snapshot_messages)
        };
        match result {
            Ok(()) => {
                turn.turn_messages = pending;
                turn.checkpointed = true;
            }
            Err(error) => {
                turn.failed = true;
                turn.checkpointed = false;
                tracing::warn!(
                    %error,
                    session_uuid = %session_uuid,
                    "failed to checkpoint completed tool round; final commit will persist it"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aish_llm::{ChatMessage, ToolCall};

    fn context_message(role: &str, content: &str) -> ContextMessage {
        ContextMessage {
            role: role.to_string(),
            content: content.to_string(),
            memory_type: MemoryType::Llm,
            name: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        }
    }

    fn tool_round(call_id: &str, marker: &str) -> Vec<ChatMessage> {
        let mut assistant = ChatMessage::assistant("");
        assistant.content = None;
        assistant.tool_calls = Some(vec![ToolCall {
            id: call_id.to_string(),
            name: "bash".to_string(),
            arguments: r#"{"command":"printf marker"}"#.to_string(),
            provider_metadata: None,
        }]);
        vec![
            assistant,
            ChatMessage::tool_result(call_id, format!("<stdout>\n{marker}\n</stdout>")),
        ]
    }

    #[test]
    fn checkpoint_round_persists_transcript_and_snapshot_atomically() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("sessions.db");
        let store = SessionStore::open(Some(&db_path)).unwrap();
        let record = store
            .create_session("model", Some("http://localhost/v1"))
            .unwrap();
        let uuid = record.session_uuid;
        let handle = TranscriptSessionHandle::new(uuid.clone());
        let checkpoint = DurableTurnCheckpoint::new(Some(&db_path), handle.clone(), None);

        let base = vec![
            context_message("system", "core"),
            context_message("assistant", "previous answer"),
        ];
        checkpoint.begin_turn(base.clone());

        let user = ChatMessage::user("print the marker");
        checkpoint.checkpoint_round(&user, &tool_round("call_1", "MARKER_A"));
        assert!(checkpoint.turn_checkpointed());

        let transcript = store.get_ai_messages(&uuid).unwrap();
        let roles: Vec<&str> = transcript.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant", "tool"]);
        assert_eq!(transcript[2].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(transcript[2].content, "<stdout>\nMARKER_A\n</stdout>");
        assert_eq!(transcript[2].memory_type, MemoryType::Llm);
        let snapshot = store.get_session(&uuid).unwrap().unwrap().state_snapshot();
        assert_eq!(snapshot.context_messages_snapshot.len(), 5);
        assert_eq!(
            snapshot.context_messages_snapshot[2].role, "user",
            "snapshot keeps the committed base before the turn"
        );
        assert!(snapshot
            .context_messages_snapshot
            .iter()
            .any(|m| m.role == "tool" && m.content.contains("MARKER_A")));

        // A second completed round appends only its own delta to the
        // append-only transcript while the snapshot still contains the whole
        // turn evidence.
        checkpoint.checkpoint_round(&user, &tool_round("call_2", "MARKER_B"));
        let transcript = store.get_ai_messages(&uuid).unwrap();
        let roles: Vec<&str> = transcript.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(
            roles,
            vec!["user", "assistant", "tool", "assistant", "tool"],
            "the user message and first round must not be appended twice"
        );
        assert_eq!(transcript[4].tool_call_id.as_deref(), Some("call_2"));
        let snapshot = store.get_session(&uuid).unwrap().unwrap().state_snapshot();
        assert_eq!(snapshot.context_messages_snapshot.len(), 7);
        assert!(snapshot
            .context_messages_snapshot
            .iter()
            .any(|m| m.role == "tool" && m.content.contains("MARKER_A")));
        assert!(snapshot
            .context_messages_snapshot
            .iter()
            .any(|m| m.role == "tool" && m.content.contains("MARKER_B")));

        checkpoint.finish_turn();
        assert!(!checkpoint.turn_checkpointed());
    }

    #[test]
    fn checkpoint_preserves_existing_state_fields() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("sessions.db");
        let store = SessionStore::open(Some(&db_path)).unwrap();
        let record = store
            .create_session("model", Some("http://localhost/v1"))
            .unwrap();
        let uuid = record.session_uuid;
        store
            .update_session_state(
                &uuid,
                &aish_session::SessionStateSnapshot {
                    cwd: Some("/work".to_string()),
                    summary_preview: Some("preview".to_string()),
                    context_messages_snapshot: vec![],
                    updated_at: None,
                },
            )
            .unwrap();
        let checkpoint = DurableTurnCheckpoint::new(
            Some(&db_path),
            TranscriptSessionHandle::new(uuid.clone()),
            None,
        );
        checkpoint.begin_turn(Vec::new());
        checkpoint.checkpoint_round(&ChatMessage::user("task"), &tool_round("call_1", "MARKER"));
        let snapshot = store.get_session(&uuid).unwrap().unwrap().state_snapshot();
        assert_eq!(snapshot.cwd.as_deref(), Some("/work"));
        assert_eq!(snapshot.summary_preview.as_deref(), Some("preview"));
        assert_eq!(snapshot.context_messages_snapshot.len(), 3);
        assert!(snapshot.updated_at.is_some());
    }

    #[test]
    fn checkpoint_redacts_secrets_in_tool_output_and_arguments() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("sessions.db");
        let store = SessionStore::open(Some(&db_path)).unwrap();
        let record = store.create_session("model", None).unwrap();
        let uuid = record.session_uuid;
        let redactor: SecretRedactor =
            Arc::new(|text: &str| text.replace("sk-secret", "[REDACTED]"));
        let checkpoint = DurableTurnCheckpoint::new(
            Some(&db_path),
            TranscriptSessionHandle::new(uuid.clone()),
            Some(redactor),
        );
        checkpoint.begin_turn(Vec::new());
        let user = ChatMessage::user("use the stored credential in the command");
        let mut assistant = ChatMessage::assistant("");
        assistant.content = None;
        assistant.tool_calls = Some(vec![ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"curl -H 'token: sk-secret'"}"#.into(),
            provider_metadata: None,
        }]);
        let round = vec![
            assistant,
            ChatMessage::tool_result("c1", "output sk-secret"),
        ];
        checkpoint.checkpoint_round(&user, &round);
        let transcript = store.get_ai_messages(&uuid).unwrap();
        let serialized = serde_json::to_string(&transcript).unwrap();
        assert!(!serialized.contains("sk-secret"));
        assert!(serialized.contains("[REDACTED]"));
        let snapshot = store.get_session(&uuid).unwrap().unwrap().state_snapshot();
        let snapshot_json = serde_json::to_string(&snapshot).unwrap();
        assert!(!snapshot_json.contains("sk-secret"));
        assert!(snapshot_json.contains("[REDACTED]"));
    }
}
