//! A worker's way to ask its operator a question.
//!
//! A supervisor worker runs on a background thread inside the daemon, so the
//! terminal question box (`ask_user`) cannot serve it: there is no terminal to
//! draw on, and blocking a worker thread on a foreground panel would freeze the
//! daemon. But a worker that cannot ask anything is worse than one that can:
//! the model either guesses, or prints the question as prose, and prose never
//! reaches the person as a question.
//!
//! So a worker asks through the supervisor. Calling this tool records the
//! question in the ticket's answer slot and ends the turn; the executor reads
//! the slot and reports `Waiting` with that question, which is the only path
//! into the supervisor's "awaiting answer" stage. The person answers in the
//! panel, the answer arrives as ordinary input, and the next turn starts with
//! it.

use std::sync::Arc;

use aish_llm::{Tool, ToolResult};
use std::sync::Mutex;

/// Where a running worker records the question it wants answered.
///
/// One sink per worker turn. The executor creates it, hands a clone to the
/// tool, and reads it after the turn ends; nothing else writes to it.
#[derive(Clone, Default)]
pub struct QuestionSink {
    question: Arc<Mutex<Option<String>>>,
}

impl QuestionSink {
    /// An empty sink.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a question. A second call in the same turn replaces the first:
    /// a turn can only wait for one answer, and the last question the model
    /// asked is the one it was working from.
    pub fn record(&self, question: impl Into<String>) {
        let text = question.into().trim().to_string();
        if text.is_empty() {
            return;
        }
        *self.question.lock().expect("question sink") = Some(text);
    }

    /// Take the recorded question, if any.
    pub fn take(&self) -> Option<String> {
        self.question.lock().expect("question sink").take()
    }

    /// Whether a question is waiting to be read.
    pub fn has_question(&self) -> bool {
        self.question.lock().expect("question sink").is_some()
    }
}

/// The worker-facing tool.
pub struct AskSupervisorTool {
    sink: QuestionSink,
}

impl AskSupervisorTool {
    /// A tool writing into `sink`.
    pub fn new(sink: QuestionSink) -> Self {
        Self { sink }
    }

    /// A shared handle, for a caller that registers tools as `Arc`s.
    pub fn shared(sink: QuestionSink) -> Arc<dyn Tool> {
        Arc::new(Self { sink })
    }
}

impl Tool for AskSupervisorTool {
    fn name(&self) -> &str {
        "ask_supervisor"
    }

    fn description(&self) -> &str {
        "Ask the person supervising this task a question and stop until they answer. \
         Use this instead of guessing when the task is ambiguous, when a decision \
         needs approval, or when you are blocked by something only they know."
    }

    fn prompt(&self) -> &str {
        "Use this tool when you are blocked on a decision or fact that only the \
         supervising person can supply. Pass a short `question` and, when useful, \
         `why_blocked`. The question ends this turn; do not keep calling tools after \
         asking, and do not ask questions only in prose."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "description": "The question, in one or two sentences, stating what you need to continue."
                },
                "why_blocked": {
                    "type": "string",
                    "description": "Optional: what you already tried or assumed, so the person can decide quickly."
                }
            },
            "required": ["question"]
        })
    }

    fn execute(&self, args: serde_json::Value) -> ToolResult {
        let Some(question) = args.get("question").and_then(|value| value.as_str()) else {
            return ToolResult::error("ask_supervisor requires a `question` string");
        };
        let question = question.trim();
        if question.is_empty() {
            return ToolResult::error("ask_supervisor requires a non-empty `question`");
        }
        let full = match args.get("why_blocked").and_then(|value| value.as_str()) {
            Some(why) if !why.trim().is_empty() => format!("{question}\n\n{why}", why = why.trim()),
            _ => question.to_string(),
        };
        self.sink.record(full);
        // `end_turn` is what makes "this turn ends now" true rather than a
        // sentence the model is asked to respect: the tool loop stops here,
        // the executor reads the question slot, and the supervisor parks the
        // ticket on a person. Without it the model keeps looping through a
        // turn that is already waiting, and a worker reports `Running` long
        // after the only thing missing is an answer nobody has been shown.
        ToolResult {
            ok: true,
            output: "Question sent to the person supervising this task. This turn ends now; \
                     their answer arrives as your next input."
                .to_string(),
            meta: Some(serde_json::json!({ "end_turn": true })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_is_recorded_and_taken_once() {
        let sink = QuestionSink::new();
        let tool = AskSupervisorTool::new(sink.clone());
        let result = tool.execute(serde_json::json!({"question": "Which branch?"}));
        assert!(result.ok);
        assert_eq!(sink.take().as_deref(), Some("Which branch?"));
        assert_eq!(sink.take(), None, "taking twice must not repeat");
    }

    #[test]
    fn the_tool_is_documented_for_the_system_prompt_appendix() {
        let tool = AskSupervisorTool::new(QuestionSink::new());
        assert!(tool.prompt().contains("ends this turn"));
        assert!(tool.prompt().contains("do not ask questions only in prose"));
    }

    /// The tool must end the turn, not ask the model to keep going.
    ///
    /// The model cannot be trusted to stop because the prompt says so: a worker
    /// that looped once more spent a model round on a turn whose only missing
    /// input was the person's answer, and the ticket kept showing `Running`
    /// while nobody had been given anything to answer. The flag is what the
    /// native tool loop reads to stop; the message stays as backup.
    #[test]
    fn a_question_ends_the_turn() {
        let sink = QuestionSink::new();
        let tool = AskSupervisorTool::new(sink.clone());
        let result = tool.execute(serde_json::json!({"question": "Which branch?"}));
        assert!(result.ok, "asking is a normal ending, not an error");
        assert!(
            result.ends_turn(),
            "the loop must stop on this result: {:?}",
            result.meta
        );
        assert!(
            result.output.contains("This turn ends now"),
            "the model is still told why it stops: {}",
            result.output
        );
    }

    #[test]
    fn an_empty_question_is_refused_and_records_nothing() {
        let sink = QuestionSink::new();
        let tool = AskSupervisorTool::new(sink.clone());
        assert!(!tool.execute(serde_json::json!({"question": "   "})).ok);
        assert!(!tool.execute(serde_json::json!({})).ok);
        assert!(!sink.has_question());
    }

    #[test]
    fn the_reason_is_kept_with_the_question() {
        let sink = QuestionSink::new();
        let tool = AskSupervisorTool::new(sink.clone());
        tool.execute(serde_json::json!({
            "question": "Overwrite the file?",
            "why_blocked": "The task does not say which of the two files is meant."
        }));
        let question = sink.take().expect("recorded");
        assert!(question.starts_with("Overwrite the file?"));
        assert!(question.contains("which of the two files"));
    }

    #[test]
    fn a_second_question_in_the_same_turn_replaces_the_first() {
        let sink = QuestionSink::new();
        sink.record("first");
        sink.record("second");
        assert_eq!(sink.take().as_deref(), Some("second"));
    }
}
