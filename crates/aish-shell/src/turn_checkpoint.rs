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
        .filter(|m| {
            m.content
                .as_ref()
                .is_none_or(|content| content.to_text().is_some())
        })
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

            // Image-only content cannot round-trip through ContextMessage
            // and is skipped above; text parts survive without image data.
            // Tool-call assistant messages commonly have null content — keep
            // them with an empty string so their tool_calls stay paired.
            let mut content = m
                .content
                .as_ref()
                .and_then(|content| content.to_text())
                .unwrap_or_default();
            if let Some(redactor) = secret_redactor {
                if m.role == "tool" || m.role == "assistant" {
                    content = redactor(&content);
                }
            }
            if m.role == "tool" {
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
    /// Text prompt recorded independently of any wire image blocks.
    question: String,
    /// Redacted user + completed tool rounds already written by this turn.
    turn_messages: Vec<ContextMessage>,
    /// Any checkpoint failure disables further checkpoints for this turn;
    /// the retained `turn_messages` prefix still identifies what is durable.
    failed: bool,
}

/// Whether two turn messages represent the same logical message. Tool output
/// content may be compacted between checkpoint and final commit, so tool
/// results and tool-call assistant messages match by call identity.
fn same_turn_message(left: &ContextMessage, right: &ContextMessage) -> bool {
    if left.role != right.role {
        return false;
    }
    match left.role.as_str() {
        "user" => left.content == right.content,
        "assistant" => match (&left.tool_calls, &right.tool_calls) {
            (Some(left_calls), Some(right_calls)) => {
                left_calls.len() == right_calls.len()
                    && left_calls.iter().zip(right_calls).all(|(left, right)| {
                        left.id == right.id
                            && left.name == right.name
                            && left.arguments == right.arguments
                    })
            }
            _ => false,
        },
        "tool" => left.tool_call_id.is_some() && left.tool_call_id == right.tool_call_id,
        _ => left.content == right.content,
    }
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
    pub fn begin_turn(&self, base_context: Vec<ContextMessage>, question: String) {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        *active = Some(ActiveTurn {
            base_context,
            question,
            turn_messages: Vec::new(),
            failed: false,
        });
    }

    /// Clear the active turn after its final commit or cancellation handling.
    pub fn finish_turn(&self) {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        *active = None;
    }

    /// The canonical text prompt captured for the active turn.
    pub fn current_question(&self) -> Option<String> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|turn| turn.question.clone())
    }

    /// For each candidate turn message, whether it was already written by an
    /// earlier checkpoint. Matching consumes stored messages in order so two
    /// separate executions that share a synthetic call ID are distinguished
    /// rather than both treated as persisted.
    pub fn persisted_flags(&self, messages: &[ContextMessage]) -> Vec<bool> {
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let Some(turn) = active.as_ref() else {
            return vec![false; messages.len()];
        };
        let mut used = vec![false; turn.turn_messages.len()];
        messages
            .iter()
            .map(|message| {
                let matched = turn
                    .turn_messages
                    .iter()
                    .enumerate()
                    .find(|(index, stored)| !used[*index] && same_turn_message(stored, message))
                    .map(|(index, _)| index);
                if let Some(index) = matched {
                    used[index] = true;
                    true
                } else {
                    false
                }
            })
            .collect()
    }

    /// Persist one completed tool round (synchronous, before the provider
    /// await). `round` is `[assistant(tool_calls), tool(result)...]` with every
    /// call paired; the stored turn starts with the text prompt on round one.
    pub fn checkpoint_round(&self, round: &[ChatMessage]) {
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

        let first_round = turn.turn_messages.is_empty();
        let mut new_messages = redact_turn_messages(round, self.redactor.as_ref());
        if first_round {
            new_messages.insert(
                0,
                ContextMessage {
                    role: "user".to_string(),
                    content: turn.question.clone(),
                    memory_type: MemoryType::Llm,
                    name: None,
                    tool_call_id: None,
                    tool_calls: None,
                    reasoning_content: None,
                },
            );
        }
        if !new_messages.iter().any(|message| message.role == "tool") {
            return;
        }

        let mut snapshot = turn.base_context.clone();
        snapshot.extend(turn.turn_messages.iter().cloned());
        snapshot.extend(new_messages.iter().cloned());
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
            Ok(()) => turn.turn_messages.extend(new_messages),
            Err(error) => {
                turn.failed = true;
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

    fn persisted(checkpoint: &DurableTurnCheckpoint, message: &ContextMessage) -> bool {
        checkpoint.persisted_flags(std::slice::from_ref(message))[0]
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

    fn setup(
        redactor: Option<SecretRedactor>,
    ) -> (
        tempfile::TempDir,
        SessionStore,
        String,
        DurableTurnCheckpoint,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("sessions.db");
        let store = SessionStore::open(Some(&db_path)).unwrap();
        let uuid = store.create_session("model", None).unwrap().session_uuid;
        let checkpoint = DurableTurnCheckpoint::new(
            Some(&db_path),
            TranscriptSessionHandle::new(uuid.clone()),
            redactor,
        );
        (temp, store, uuid, checkpoint)
    }

    #[test]
    fn checkpoint_round_persists_transcript_and_snapshot_atomically() {
        let (_temp, store, uuid, checkpoint) = setup(None);

        let base = vec![
            context_message("system", "core"),
            context_message("assistant", "previous answer"),
        ];
        checkpoint.begin_turn(base.clone(), "print the marker".to_string());
        assert_eq!(
            checkpoint.current_question().as_deref(),
            Some("print the marker")
        );

        checkpoint.checkpoint_round(&tool_round("call_1", "MARKER_A"));
        assert!(persisted(
            &checkpoint,
            &context_message("user", "print the marker")
        ));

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
        checkpoint.checkpoint_round(&tool_round("call_2", "MARKER_B"));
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

        // Failure path: if the session-state update is rejected, the whole
        // checkpoint transaction must roll back so neither transcript rows nor
        // the recovery snapshot advance.
        let before_transcript = store.get_ai_messages(&uuid).unwrap().len();
        let before_snapshot =
            serde_json::to_value(store.get_session(&uuid).unwrap().unwrap().state_snapshot())
                .unwrap();
        let connection = rusqlite::Connection::open(_temp.path().join("sessions.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_state_update BEFORE UPDATE ON sessions \
                 BEGIN SELECT RAISE(ABORT, 'injected state failure'); END;",
            )
            .unwrap();
        checkpoint.checkpoint_round(&tool_round("call_3", "MARKER_C"));
        assert_eq!(
            store.get_ai_messages(&uuid).unwrap().len(),
            before_transcript,
            "failed checkpoint must not leave transcript rows behind"
        );
        assert_eq!(
            serde_json::to_value(store.get_session(&uuid).unwrap().unwrap().state_snapshot())
                .unwrap(),
            before_snapshot,
            "failed checkpoint must not replace the recovery snapshot"
        );

        checkpoint.finish_turn();
        assert!(!persisted(
            &checkpoint,
            &context_message("user", "print the marker")
        ));
    }

    #[test]
    fn checkpoint_preserves_existing_state_fields() {
        let (_temp, store, uuid, checkpoint) = setup(None);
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
        checkpoint.begin_turn(Vec::new(), "task".to_string());
        checkpoint.checkpoint_round(&tool_round("call_1", "MARKER"));
        let snapshot = store.get_session(&uuid).unwrap().unwrap().state_snapshot();
        assert_eq!(snapshot.cwd.as_deref(), Some("/work"));
        assert_eq!(snapshot.summary_preview.as_deref(), Some("preview"));
        assert_eq!(snapshot.context_messages_snapshot.len(), 3);
        assert!(snapshot.updated_at.is_some());
    }

    #[test]
    fn persisted_flags_consume_duplicate_call_ids_across_rounds() {
        let (_temp, _store, _uuid, checkpoint) = setup(None);
        checkpoint.begin_turn(Vec::new(), "task".to_string());
        let first = tool_round("tc_0_0", "FIRST");
        checkpoint.checkpoint_round(&first);
        let second = tool_round("tc_0_0", "SECOND");
        let mut proposed = vec![context_message("user", "task")];
        proposed.extend(redact_turn_messages(&first, None));
        proposed.extend(redact_turn_messages(&second, None));
        let flags = checkpoint.persisted_flags(&proposed);
        assert_eq!(
            flags,
            vec![true, true, true, false, false],
            "only the first execution of a reused call ID is checkpointed"
        );
    }

    #[test]
    fn checkpoint_keeps_text_of_image_bearing_user_prompt() {
        let (_temp, store, uuid, checkpoint) = setup(None);
        let wire_user = ChatMessage::user_with_images(
            "inspect the screenshot".to_string(),
            vec!["data:image/png;base64,AAAA".to_string()],
        );
        let redacted_user = redact_turn_messages(&[wire_user], None);
        assert_eq!(redacted_user[0].content, "inspect the screenshot");
        checkpoint.begin_turn(Vec::new(), "inspect the screenshot".to_string());
        checkpoint.checkpoint_round(&tool_round("call_img", "MARKER_IMG"));
        let transcript = store.get_ai_messages(&uuid).unwrap();
        let user_message = transcript
            .iter()
            .find(|message| message.role == "user")
            .expect("user prompt text must be persisted");
        assert_eq!(user_message.content, "inspect the screenshot");
        let snapshot = store.get_session(&uuid).unwrap().unwrap().state_snapshot();
        assert!(snapshot
            .context_messages_snapshot
            .iter()
            .any(|message| message.role == "user" && message.content == "inspect the screenshot"));
        let serialized = serde_json::to_string(&snapshot).unwrap();
        assert!(!serialized.contains("data:image"));
    }

    #[test]
    fn checkpoint_redacts_secrets_in_tool_output_and_arguments() {
        let redactor: SecretRedactor =
            Arc::new(|text: &str| text.replace("sk-secret", "[REDACTED]"));
        let (_temp, store, uuid, checkpoint) = setup(Some(redactor));
        checkpoint.begin_turn(
            Vec::new(),
            "use the stored credential in the command".to_string(),
        );
        let mut assistant = ChatMessage::assistant("echoing sk-secret");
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
        checkpoint.checkpoint_round(&round);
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
