//! Pure spawn outcome extraction (Seam C): map loop termination to status + text.

use super::tool_loop::LoopStatus;

/// Prefix prepended when max turns is reached (PRD §4.6).
pub const INCOMPLETE_PREFIX: &str = "[incomplete: max turns reached]\n";

/// The first words of every [`incomplete_summary`] line.
///
/// A caller that only receives a report summary (a board row, a ticket's
/// `detail`, a HUD line) has no status field to look at, so the sentence itself
/// has to be recognisable. The tag is plain prose — a person reads it as part of
/// the sentence — and [`is_incomplete_summary`] is how a front end decides to
/// word the reminder as "ran out of budget" instead of "failed" or "finished".
pub const INCOMPLETE_SUMMARY_TAG: &str = "out of turn budget";

/// The closing report without the loop's machine marker.
///
/// The loop prefixes an incomplete outcome with [`INCOMPLETE_PREFIX`] for the
/// child process protocol. The board, the result card and the reviewer need
/// the worker's own words instead: the full text is what the final card body
/// keeps, so a budget stop still hands its evidence to a person and a review.
pub fn incomplete_body(text: &str) -> &str {
    let body = text
        .strip_prefix(INCOMPLETE_PREFIX)
        .or_else(|| text.strip_prefix(INCOMPLETE_PREFIX.trim_end()))
        .unwrap_or(text);
    body.trim()
}

/// A one-line, bounded explanation of a loop that stopped at its turn budget.
///
/// An incomplete outcome is **not** a result: the model was still calling tools
/// when the budget ran out, so whatever it said last is a progress line, not an
/// answer. Callers that hand work to a person, a supervisor or another process
/// need one sentence that says so, names the budget that was hit, and keeps the
/// worker's own lead line without quoting the machine marker in
/// [`INCOMPLETE_PREFIX`].
///
/// `text` is the loop's output (which starts with that prefix); `max_turns` is
/// the budget the loop was given, or `0` when the caller only knows that a
/// budget was hit (a parent reading a child's exit, for instance). The returned
/// line never exceeds ~240 chars, because it becomes a board row and a ticket's
/// `detail`. The complete closing report travels separately through
/// [`incomplete_body`] and the ticket's result card.
pub fn incomplete_summary(max_turns: u32, text: &str) -> String {
    let budget = match max_turns {
        0 => String::new(),
        1 => " (the 1-turn budget)".to_string(),
        n => format!(" (the {n}-turn budget)"),
    };
    let body = incomplete_body(text);
    // The budget notice asks the model to "give the result first", so the
    // informative line is the first one. Taking the last non-empty line threw
    // away the result card and kept only a trailing caveat — observed live as
    // "last: **遗留点**：…", with every test count and path gone.
    let first = body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut said: String = first.chars().take(160).collect();
    if first.chars().count() > 160 {
        said.push('…');
    }
    if said.is_empty() {
        format!("{INCOMPLETE_SUMMARY_TAG}{budget}: the work is incomplete")
    } else {
        format!("{INCOMPLETE_SUMMARY_TAG}{budget}: the work is incomplete; first: {said}")
    }
}

/// Whether `summary` is an [`incomplete_summary`] line.
///
/// Used where only the text travels (a board row, a HUD reminder): "ran out of
/// budget" is a different call to action from "failed", and the person deciding
/// whether to retry needs the difference.
pub fn is_incomplete_summary(summary: &str) -> bool {
    summary.trim_start().starts_with(INCOMPLETE_SUMMARY_TAG)
}

/// Configuration for [`extract_spawn_outcome`].
#[derive(Debug, Clone)]
pub struct OutcomeConfig {
    pub incomplete_prefix: String,
}

impl Default for OutcomeConfig {
    fn default() -> Self {
        Self {
            incomplete_prefix: INCOMPLETE_PREFIX.to_string(),
        }
    }
}

/// Why the sub-agent loop stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminationKind {
    /// Assistant responded with text and no tool calls (natural stop).
    NaturalStop { assistant_text: String },
    /// A tool result ended the turn (`ToolResult::ends_turn`): the work is
    /// waiting on something outside the loop, so another round would ask the
    /// model to continue a turn that is already over.
    ToolEndedTurn { assistant_text: String },
    /// Turn budget exhausted while the assistant still had tool calls pending.
    MaxTurnsReached { last_assistant_text: String },
    /// Parent or sub-session cancel token fired.
    Cancelled,
    /// Unrecoverable LLM or runtime error.
    Fatal,
}

/// Status + text returned to the parent via [`super::spawn::SpawnResult`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnOutcome {
    pub status: LoopStatus,
    pub text: String,
}

/// Map termination semantics to the parent-visible spawn outcome (PRD §4.6).
pub fn extract_spawn_outcome(kind: TerminationKind, config: &OutcomeConfig) -> SpawnOutcome {
    match kind {
        TerminationKind::NaturalStop { assistant_text } => SpawnOutcome {
            status: LoopStatus::Complete,
            text: assistant_text,
        },
        // A tool ended the turn: the loop stopped where the tool said it
        // should, so this is a normal ending, not a failure. The text is the
        // last assistant line before the tool call — often empty, because the
        // call itself was the whole answer. Callers that own the reason (a
        // supervisor question) read their own slot instead of this string.
        TerminationKind::ToolEndedTurn { assistant_text } => SpawnOutcome {
            status: LoopStatus::Complete,
            text: assistant_text,
        },
        TerminationKind::MaxTurnsReached {
            last_assistant_text,
        } => {
            let text = if last_assistant_text.is_empty() {
                config.incomplete_prefix.clone()
            } else {
                format!("{}{last_assistant_text}", config.incomplete_prefix)
            };
            SpawnOutcome {
                status: LoopStatus::Incomplete,
                text,
            }
        }
        TerminationKind::Cancelled => SpawnOutcome {
            status: LoopStatus::Cancelled,
            text: String::new(),
        },
        TerminationKind::Fatal => SpawnOutcome {
            status: LoopStatus::Fatal,
            text: String::new(),
        },
    }
}

#[cfg(test)]
fn extract_spawn_outcome_from_messages(
    messages: &[crate::types::ChatMessage],
    config: &OutcomeConfig,
) -> Option<SpawnOutcome> {
    let last_assistant = messages.iter().rev().find(|m| m.role == "assistant")?;
    if last_assistant
        .tool_calls
        .as_ref()
        .is_some_and(|tc| !tc.is_empty())
    {
        return None;
    }
    Some(extract_spawn_outcome(
        TerminationKind::NaturalStop {
            assistant_text: last_assistant.text_content().unwrap_or("").to_string(),
        },
        config,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ChatMessage, MessageContent, ToolCall};

    fn config() -> OutcomeConfig {
        OutcomeConfig::default()
    }

    #[test]
    fn test_natural_stop_assistant_text_is_complete() {
        let outcome = extract_spawn_outcome(
            TerminationKind::NaturalStop {
                assistant_text: "nginx at /etc/nginx".to_string(),
            },
            &config(),
        );
        assert_eq!(outcome.status, LoopStatus::Complete);
        assert_eq!(outcome.text, "nginx at /etc/nginx");
    }

    #[test]
    fn test_tool_ended_turn_is_complete_not_fatal() {
        // `ask_supervisor` ends its turn; that must read as a normal ending,
        // because a worker reported as `Fatal` fails the ticket instead of
        // parking it on the person who was asked.
        let outcome = extract_spawn_outcome(
            TerminationKind::ToolEndedTurn {
                assistant_text: String::new(),
            },
            &config(),
        );
        assert_eq!(outcome.status, LoopStatus::Complete);
        assert!(outcome.text.is_empty());
    }

    #[test]
    fn test_max_turns_incomplete_with_prefix_and_last_text() {
        let outcome = extract_spawn_outcome(
            TerminationKind::MaxTurnsReached {
                last_assistant_text: "partial findings".to_string(),
            },
            &config(),
        );
        assert_eq!(outcome.status, LoopStatus::Incomplete);
        assert_eq!(
            outcome.text,
            "[incomplete: max turns reached]\npartial findings"
        );
    }

    #[test]
    fn test_max_turns_incomplete_prefix_only_when_no_last_text() {
        let outcome = extract_spawn_outcome(
            TerminationKind::MaxTurnsReached {
                last_assistant_text: String::new(),
            },
            &config(),
        );
        assert_eq!(outcome.status, LoopStatus::Incomplete);
        assert_eq!(outcome.text, "[incomplete: max turns reached]\n");
    }

    #[test]
    fn test_cancelled_maps_to_cancelled_status() {
        let outcome = extract_spawn_outcome(TerminationKind::Cancelled, &config());
        assert_eq!(outcome.status, LoopStatus::Cancelled);
        assert!(outcome.text.is_empty());
    }

    #[test]
    fn test_fatal_maps_to_fatal_status() {
        let outcome = extract_spawn_outcome(TerminationKind::Fatal, &config());
        assert_eq!(outcome.status, LoopStatus::Fatal);
        assert!(outcome.text.is_empty());
    }

    #[test]
    fn test_extract_from_messages_natural_stop() {
        let mut assistant = ChatMessage::assistant("done");
        assistant.content = Some(MessageContent::Text("done".to_string()));
        let messages = vec![ChatMessage::user("task"), assistant];

        let outcome =
            extract_spawn_outcome_from_messages(&messages, &config()).expect("natural stop");
        assert_eq!(outcome.status, LoopStatus::Complete);
        assert_eq!(outcome.text, "done");
    }

    #[test]
    fn test_extract_from_messages_returns_none_when_last_assistant_has_tool_calls() {
        let mut assistant = ChatMessage::assistant("");
        assistant.tool_calls = Some(vec![ToolCall {
            id: "c1".to_string(),
            name: "grep".to_string(),
            arguments: "{}".to_string(),
            provider_metadata: None,
        }]);
        let messages = vec![ChatMessage::user("task"), assistant];

        assert!(extract_spawn_outcome_from_messages(&messages, &config()).is_none());
    }

    #[test]
    fn incomplete_summary_names_the_budget_and_quotes_the_first_line() {
        let outcome = extract_spawn_outcome(
            TerminationKind::MaxTurnsReached {
                last_assistant_text: "result: 3 tests pass\nopen: docs update".to_string(),
            },
            &config(),
        );
        let line = incomplete_summary(60, &outcome.text);
        assert!(line.contains("60-turn"), "{line}");
        assert!(is_incomplete_summary(&line), "{line}");
        assert!(line.contains("incomplete"), "{line}");
        assert!(line.contains("work is incomplete"), "{line}");
        assert!(line.contains("result: 3 tests pass"), "{line}");
        // The trailing caveat must not replace the lead result on the card.
        assert!(!line.contains("open: docs update"), "{line}");
        // The machine marker is for the model, not for a person's board row.
        assert!(!line.contains("[incomplete:"), "{line}");
        assert!(!line.contains('\n'), "one line: {line}");
    }

    #[test]
    fn incomplete_body_keeps_the_full_closing_report() {
        let body = "result: 3 tests pass\nfiles: src/lib.rs\nopen: docs update";
        let text = format!("{INCOMPLETE_PREFIX}{body}");
        assert_eq!(incomplete_body(&text), body);
    }

    #[test]
    fn incomplete_summary_stands_alone_when_the_worker_said_nothing() {
        let line = incomplete_summary(60, INCOMPLETE_PREFIX);
        assert!(line.contains("60-turn"), "{line}");
        assert!(!is_incomplete_summary("the work failed"), "{line}");
        assert!(!line.contains("last:"), "{line}");
        assert!(!line.contains('\n'), "one line: {line}");
    }

    #[test]
    fn incomplete_summary_bounds_a_long_last_line() {
        let text = format!("{INCOMPLETE_PREFIX}{}", "y".repeat(1000));
        let line = incomplete_summary(60, &text);
        assert!(line.chars().count() <= 260, "{line}");
        assert!(line.contains('…'), "{line}");
    }
}
