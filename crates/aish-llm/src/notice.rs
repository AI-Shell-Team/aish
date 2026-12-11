//! One-turn notices: what the harness tells the model between two steps of a
//! turn, without writing it into the conversation.
//!
//! A notice is a harness line that belongs to *this* step only: a repeated tool
//! call the model should stop making, the person's correction that arrived while
//! the turn was running, and the last step of a turn that is about to run out of
//! budget. Each one is sent as a text part of the current turn's tail, right
//! after the step's tool results, and stripped again before the next step's
//! request. It is never appended to the replayed history, never part of the
//! turn's persisted evidence, and never shown as the model's own words.
//!
//! Why a queue and not a prompt: the loop is the only place that knows when a
//! step ends. A producer (the loop's own repeat counter, a supervisor input
//! polled at the step boundary) only says *what* to say; the loop decides that
//! this is the place to say it. That keeps every notice at the same position on
//! every request — the tail — so the provider's prompt cache still matches the
//! whole prefix before it.
//!
//! Two ways in, because the producers live on opposite sides of the loop:
//!
//! - [`NoticeQueue`] is pushed to, from any thread: a worker's control channel
//!   reader, a test, the loop itself.
//! - [`StepNoticeSource`] is pulled from, once per step: the supervisor, whose
//!   unread inputs are a fact it owns rather than a queue it fills.
//!
//! Both are drained at the same point, so a turn that ends before its next step
//! drops whatever was still queued. A person's message that was pulled and not
//! delivered stays unread and becomes the next turn's input instead of vanishing.

use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;

/// Who a notice speaks for.
///
/// The source is on the wire because it is the one thing a model can act on
/// differently: a repeated call is its own mistake to fix, a person's line is an
/// instruction to obey, and the last step is a fact about the budget. It is also
/// what a test asserts on, so "the warning reached the model" cannot pass for
/// "the person's correction reached it".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeSource {
    /// The step repeated the one before it.
    Loop,
    /// A person supervising this ticket said something.
    Person,
    /// The turn budget allows no step after this one.
    Budget,
}

impl NoticeSource {
    /// The `source` attribute as it appears on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Loop => "loop",
            Self::Person => "person",
            Self::Budget => "budget",
        }
    }
}

/// Consecutive identical tool calls before the loop says so.
///
/// The supervisor's watchdog warns a person at the same count and ends the
/// ticket at twice it (`LOOP_WARN_REPEATS` in `aish-supervisor`); this is the
/// other half of that rule — the model is told while it can still change course,
/// so the ticket does not have to die at the second threshold. Deliberately the
/// same number: one rule, two readers.
///
/// MEASURED (2026-12-11, deepseek-v4.1-flash, six replays): a history of five
/// identical failed calls is not a state this model stays in — with and without
/// the notice it changed path in 3/3 trials of each arm, on both a missing file
/// and a truncated read. So the notice is a safety net for models that do
/// repeat, not a measurable lift on this one. It is not widened to "same tool,
/// other arguments" for the same reason: the replays show four different
/// `read_file` paths in one step as ordinary exploration, and warning on that
/// would spend tokens on every legitimate sweep. The exact-argument run is the
/// only shape that is a defect on its face.
pub const LOOP_NOTICE_AT: u32 = 5;

/// What the loop says at [`LOOP_NOTICE_AT`].
///
/// Names the mistake, the call, and two ways out. A bare "you are looping" was
/// not enough in the field: a model that reads it as a status report keeps
/// going, so the sentence has to say what changes.
pub fn loop_notice(tool: &str, run: u32) -> String {
    format!(
        "You have made the same `{tool}` call {run} times in a row with the same arguments. \
         Reading the same result again will not change it: change your approach — a different \
         command, a different path, or say plainly what blocks you — instead of repeating the call."
    )
}

/// What the loop says on the last step of a turn.
///
/// Sent with the tools switched off, which is why it says so: a model handed no
/// tools and no reason used to end a long turn with "I'll fetch the rest now" on
/// a step where it could fetch nothing. It asks for the result first because the
/// line that survives into the ticket's card is the last one the model wrote.
pub const LAST_STEP_NOTICE: &str =
    "This is the last step of this turn, so your tools are now off. Answer now from what you \
     already have: give the result first, then say what you did not get to and why.";

/// What the loop says when a person wrote to a running worker.
///
/// The wrapper is load-bearing: without the closing sentence a model reads a new
/// message as a new request and ends the turn answering it — the stop the person
/// did not ask for. The person's own words stay verbatim inside it, because they
/// are the instruction.
pub fn person_notice(text: &str) -> String {
    format!(
        "The person supervising this task sent this while you were working:\n\n{}\n\n\
         Address it as you continue this turn; do not start over.",
        text.trim()
    )
}

/// One notice as the model reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepNotice {
    pub source: NoticeSource,
    /// The notice body as it appears on the wire.
    pub text: String,
    /// The producer's input id and own text, before the wire wrapper.
    ///
    /// Only a person's message carries one: it is what
    /// [`StepNoticeSource::restore`] hands back when the request it rode never
    /// completed, so the caller does not have to parse the wrapper it wrote.
    /// The id is what makes the restore in-place: the input table keeps the
    /// message where the person typed it, ahead of anything that arrived later.
    raw: Option<(String, String)>,
}

impl StepNotice {
    pub fn new(source: NoticeSource, text: impl Into<String>) -> Self {
        Self {
            source,
            text: text.into(),
            raw: None,
        }
    }

    /// A person's message, wrapped as the running turn expects it.
    pub fn person_with_id(id: impl Into<String>, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            source: NoticeSource::Person,
            text: person_notice(&text),
            raw: Some((id.into(), text)),
        }
    }

    /// A person's message with no input to hand back.
    pub fn person(text: impl Into<String>) -> Self {
        Self::person_with_id("", text)
    }

    /// The producer's text, if this notice came from a person.
    pub fn raw(&self) -> Option<&str> {
        self.raw.as_ref().map(|(_, text)| text.as_str())
    }

    /// The producer's input id, when it has one.
    pub fn raw_id(&self) -> Option<&str> {
        self.raw
            .as_ref()
            .map(|(id, _)| id.as_str())
            .filter(|id| !id.is_empty())
    }

    /// The notice as one text block of the current turn.
    pub fn render(&self) -> String {
        format!(
            "<notice source=\"{}\">\n{}\n</notice>",
            self.source.as_str(),
            self.text.trim()
        )
    }
}

/// A thread-safe queue of notices waiting for the next step.
///
/// Cloning shares the queue, which is what lets a reader thread push into a
/// running turn it does not own.
#[derive(Debug, Clone, Default)]
pub struct NoticeQueue(Arc<Mutex<VecDeque<StepNotice>>>);

impl NoticeQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue one notice for the next step. A step that never comes keeps it.
    pub fn push(&self, notice: StepNotice) {
        self.0.lock().push_back(notice);
    }

    /// Take everything queued, oldest first.
    pub fn drain(&self) -> Vec<StepNotice> {
        self.0.lock().drain(..).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.0.lock().is_empty()
    }
}

/// A notice producer that is polled at each step boundary.
///
/// Used where the notices are not a queue the producer fills but a fact it owns
/// and hands over exactly once — the supervisor's unread inputs are the case
/// that matters: asking and consuming happen in one call, so an undelivered
/// message stays unread for the next turn.
pub trait StepNoticeSource: Send + Sync {
    fn drain(&self) -> Vec<StepNotice>;

    /// Hand notices back when the request they rode never completed.
    ///
    /// A drained notice is consumed: the producer has marked it delivered, and
    /// the loop cannot put it back. A request that fails (provider error, or a
    /// cancelled turn) therefore calls this on the way out, and the producer
    /// makes the message unread again so the next turn still carries it. The
    /// default is a no-op for sources whose delivery is a write the host
    /// already recovered (the child-process channel).
    fn restore(&self, _notices: Vec<StepNotice>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notice_renders_with_its_source_and_no_empty_lines() {
        let notice = StepNotice::new(NoticeSource::Person, "  use the staging key  ");
        assert_eq!(
            notice.render(),
            "<notice source=\"person\">\nuse the staging key\n</notice>"
        );
    }

    #[test]
    fn a_person_notice_keeps_the_raw_text_for_restore() {
        let notice = StepNotice::person("  use the staging key  ");
        assert_eq!(notice.raw(), Some("  use the staging key  "));
        assert_eq!(notice.raw_id(), None, "a test notice has no input id");
        assert_eq!(
            StepNotice::person_with_id("say-tk-1", "use staging").raw_id(),
            Some("say-tk-1")
        );
        assert_eq!(
            notice.render(),
            "<notice source=\"person\">\nThe person supervising this task sent this while you \
             were working:\n\nuse the staging key\n\nAddress it as you continue this turn; do \
             not start over.\n</notice>"
        );
        assert_eq!(StepNotice::new(NoticeSource::Loop, "x").raw(), None);
    }

    #[test]
    fn a_cloned_queue_shares_its_contents() {
        let queue = NoticeQueue::new();
        let reader = queue.clone();
        queue.push(StepNotice::new(NoticeSource::Loop, "one"));
        queue.push(StepNotice::new(NoticeSource::Loop, "two"));
        assert_eq!(reader.drain().len(), 2);
        assert!(reader.is_empty());
    }

    #[test]
    fn the_loop_notice_names_the_tool_and_the_way_out() {
        let text = loop_notice("cargo test", 5);
        assert!(text.contains("`cargo test`"));
        assert!(text.contains("5 times"));
        assert!(text.contains("change your approach"));
    }
}
