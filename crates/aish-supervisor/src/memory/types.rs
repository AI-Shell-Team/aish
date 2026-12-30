use aish_security::secret::SecretScanner;
use std::path::PathBuf;

use super::scan::normalize_fact;

pub const SUPERVISOR_MEMORY_FILE: &str = "SUPERVISOR_MEMORY.md";

/// The sidecar whose exclusive `flock` serialises read-modify-write.
///
/// A sidecar rather than the file itself: the write replaces the file by
/// `rename`, and a lock held on the replaced inode would stop protecting
/// anything the moment the rename landed.
pub(super) const LOCK_FILE: &str = "SUPERVISOR_MEMORY.lock";

/// The line the planner and review prompts put above the block.
///
/// Fixed wording: the black-box probes key their prompt assertions on it, and
/// the whole block is omitted when there is nothing to say, so a store with no
/// entries leaves the prompt byte-identical to a build without this module.
pub const SECTION_HEADER: &str = "Supervisor memory (durable; may be empty):";

/// The tag the block is wrapped in, matching `<long-term-memory>` and
/// `<project-instructions>`.
pub const BLOCK_TAG: &str = "supervisor-memory";

/// Bytes the whole block may occupy in one planner or review prompt, tags
/// included.
///
/// The planner prompt's sections already sum to 36 400 of its 40 000-byte
/// `MAX_CONTEXT`, so this has to stay well under the remaining 3 600: labels,
/// separators and the request are also inside that limit.
pub const CONTEXT_BLOCK_BYTES: usize = 1_500;

/// Bytes a worker's prompt may spend on memory.
///
/// Smaller than the planner's section on purpose: a worker needs the person's
/// standing rules and the environment facts its task depends on, and anything
/// more competes with its own instructions.
pub const WORKER_BLOCK_BYTES: usize = 800;

/// Bytes one entry's text may occupy before it is clipped.
///
/// A fact is a line. Anything longer is a summary someone pasted in, and the
/// planner does not need it: the result card is already bounded upstream.
pub const MAX_ENTRY_CHARS: usize = 640;

/// Most entries kept per kind.
pub const MAX_ENTRIES_PER_KIND: usize = 60;

/// Bytes the whole file may occupy.
///
/// Enforced by dropping the oldest entries, not by refusing the write: a full
/// file of history is worth less than the newest fact, and a refusal would lose
/// the fact that was just learned.
pub const MAX_FILE_BYTES: usize = 64 * 1024;

/// Entries of a kind that are allowed to expire.
///
/// Task outcomes and decisions age out because the board answers "what is true
/// now"; preferences are the person's standing instruction and never expire;
/// environment facts rot on their own schedule (a port changes), so they get
/// the same week `aish-memory` gives them.
pub(super) fn ttl_seconds(kind: MemoryKind) -> Option<u64> {
    match kind {
        MemoryKind::Task => Some(14 * 24 * 3_600),
        MemoryKind::Decision => Some(30 * 24 * 3_600),
        MemoryKind::Environment => Some(7 * 24 * 3_600),
        MemoryKind::Preference | MemoryKind::Focus => None,
    }
}

/// Most memory drafts one planner or slow-judge reply may carry.
pub const MAX_MEMORY_DRAFTS: usize = 4;

/// Which kind of fact an entry is.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    /// A finished piece of work: the ticket's title and the verdict on it,
    /// never the worker's answer.
    Task,
    /// An approval or refusal the board recorded, and its one-line reason.
    Decision,
    /// A standing instruction from the person ("always run the tests before
    /// hand-off").
    Preference,
    /// A fact about this machine or deployment (a port, a host, a tool
    /// version).
    Environment,
    /// A subject the person asked the supervisor to keep watching or checking:
    /// a project, host, service, skill or recurring concern. Kept as a concise
    /// summary the planner wrote, so later turns do not have to reconstruct it
    /// from chat history.
    Focus,
}

impl MemoryKind {
    /// Every kind, in the prompt's preference order.
    pub const ALL: [MemoryKind; 5] = [
        MemoryKind::Preference,
        MemoryKind::Focus,
        MemoryKind::Environment,
        MemoryKind::Decision,
        MemoryKind::Task,
    ];

    /// The word the file format, the prompt block and the tests use.
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryKind::Task => "task",
            MemoryKind::Decision => "decision",
            MemoryKind::Preference => "preference",
            MemoryKind::Environment => "environment",
            MemoryKind::Focus => "focus",
        }
    }

    /// The short label inside [`SupervisorMemory::context_block`].
    pub fn label(self) -> &'static str {
        match self {
            MemoryKind::Task => "task",
            MemoryKind::Decision => "decision",
            MemoryKind::Preference => "pref",
            MemoryKind::Environment => "env",
            MemoryKind::Focus => "focus",
        }
    }

    /// How much a match of this kind counts, relative to a task outcome.
    ///
    /// "What did we decide" and "what do you prefer" are the questions this
    /// memory exists to answer; a focus summary sits close behind because it
    /// says what the person asked us to keep an eye on; a task outcome is
    /// evidence, not policy, so it loses every tie.
    pub(super) fn weight(self) -> f64 {
        match self {
            MemoryKind::Preference => 1.6,
            MemoryKind::Focus => 1.5,
            MemoryKind::Decision => 1.4,
            MemoryKind::Environment => 1.2,
            MemoryKind::Task => 1.0,
        }
    }

    /// Parse the file-format word.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "task" => Some(MemoryKind::Task),
            "decision" => Some(MemoryKind::Decision),
            "preference" => Some(MemoryKind::Preference),
            "environment" => Some(MemoryKind::Environment),
            "focus" => Some(MemoryKind::Focus),
            _ => None,
        }
    }

    /// Whether a model-authored memory draft may use this kind.
    ///
    /// Models may write standing instructions, host/project facts and focus
    /// summaries. Decisions and task outcomes are recorded from real events,
    /// not from a planner's own prose.
    pub fn is_model_writable(self) -> bool {
        matches!(
            self,
            MemoryKind::Preference | MemoryKind::Environment | MemoryKind::Focus
        )
    }

    /// Whether this kind may reach a worker's prompt.
    ///
    /// Only the two stable halves. A worker handed the board's recent failures
    /// or decisions would be invited to repair unrelated work, and a task
    /// outcome from another thread is not its context.
    pub fn is_work_rule(self) -> bool {
        matches!(self, MemoryKind::Preference | MemoryKind::Environment)
    }
}

/// Position of a kind in [`MemoryKind::ALL`], i.e. the prompt's preference.
///
/// A separate function rather than `Ord`, because the enum's declaration order
/// is the file's reading order and the prompt's order is policy first.
pub(super) fn kind_rank(kind: MemoryKind) -> usize {
    MemoryKind::ALL
        .iter()
        .position(|candidate| *candidate == kind)
        .unwrap_or(usize::MAX)
}

/// Who learned the fact. Separate from the session, which is provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemorySource {
    /// The person's own words in the supervisor panel.
    Person,
    /// A planner or review round.
    Planner,
    /// A board event (an acceptance, an answered card).
    Event,
    /// A worker's report.
    Worker,
}

impl MemorySource {
    /// The word written to the file.
    pub fn as_str(self) -> &'static str {
        match self {
            MemorySource::Person => "person",
            MemorySource::Planner => "planner",
            MemorySource::Event => "event",
            MemorySource::Worker => "worker",
        }
    }

    pub(super) fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "person" => Some(MemorySource::Person),
            "planner" => Some(MemorySource::Planner),
            "event" => Some(MemorySource::Event),
            "worker" => Some(MemorySource::Worker),
            _ => None,
        }
    }
}

/// One bounded memory fact a planner or slow judge wants to store.
///
/// Shared by the planner and the proactive schema/parser so both paths apply
/// the same limits and redaction through [`SupervisorMemory::remember`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemoryDraft {
    pub kind: MemoryKind,
    pub text: String,
}

impl MemoryDraft {
    /// Trim and validate one draft.
    pub fn validated(mut self) -> Result<Self, String> {
        if !self.kind.is_model_writable() {
            return Err(format!(
                "memory kind {} is not model-writable",
                self.kind.as_str()
            ));
        }
        self.text = normalize_fact(&self.text);
        let chars = self.text.chars().count();
        if chars < 4 {
            return Err("memory text is too short".to_string());
        }
        if chars > MAX_ENTRY_CHARS {
            return Err(format!(
                "memory text longer than {MAX_ENTRY_CHARS} characters"
            ));
        }
        Ok(self)
    }
}

/// One fact, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryEntry {
    /// Which of the four kinds it is.
    pub kind: MemoryKind,
    /// The fact, one line, already redacted.
    pub text: String,
    /// Who learned it.
    pub source: MemorySource,
    /// The session that produced it, kept as provenance only. Recall never
    /// filters on it: a resumed or forked session is the same board.
    pub session_uuid: Option<String>,
    /// The board thread it came from, likewise provenance.
    pub thread: Option<String>,
    /// Unix seconds when it was learned (or last refreshed).
    pub at: u64,
    /// Unix seconds when it stops being recalled, if it ever does.
    pub expires_at: Option<u64>,
}

impl MemoryEntry {
    /// Whether the entry has aged out at `now`.
    pub fn is_expired(&self, now: u64) -> bool {
        self.expires_at.is_some_and(|expires| expires <= now)
    }

    /// One prompt line, without the bullet.
    ///
    /// The source is rendered so a reader (and the proactive grounding check)
    /// can tell the person's own words from a model-written draft.
    pub fn line(&self) -> String {
        format!(
            "[{}] ({}) {}",
            self.kind.label(),
            self.source.as_str(),
            self.text
        )
    }
}

/// The handle the shell, the panel and the worker path share.
///
/// A plain `Mutex`: every access is a local file read or one small write on the
/// main thread, never held across an await point. A `tokio` lock here would buy
/// nothing and would make the type unusable from the synchronous prompt loop.
pub type SharedSupervisorMemory = std::sync::Arc<parking_lot::Mutex<SupervisorMemory>>;

/// The supervisor's durable memory store.
///
/// Cheap to build, cheap to read: the file is small and bounded, and every
/// caller that needs a prompt section gets it built on the main thread before
/// any async work starts (a lock or a file handle must never be held across an
/// await point).
pub struct SupervisorMemory {
    pub(super) path: PathBuf,
    pub(super) entries: Vec<MemoryEntry>,
    /// The shell's scanner, so custom patterns from `security_policy.yaml`
    /// apply here exactly as they do to tool output.
    pub(super) scanner: SecretScanner,
    /// Whether mutations are allowed. A read-only store still answers prompts.
    pub(super) writable: bool,
}
