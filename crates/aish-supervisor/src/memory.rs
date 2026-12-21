//! The supervisor's own durable memory: what was done, what was decided, what
//! the person prefers, and what this machine's environment is.
//!
//! The board contract keeps a worker's execution out of the supervisor's
//! context. This module is the other half of that rule: the *conclusions* the
//! board reaches are worth keeping across turns, restarts and session switches,
//! but only as bounded one-line facts — never as a worker's transcript.
//!
//! Two lifetimes are involved and they must not be conflated:
//!
//! - **Dialogue** (`aish_shell::board_brain::Conversation`) is session-scoped. It
//!   is reset when the person resumes or forks a session, because the turns of
//!   the previous conversation are not context for the new one.
//! - **This memory** is board-scoped. It survives `/resume`, `/fork` and a
//!   restart: an entry records the session that produced it as *provenance*,
//!   never as a filter, so "what did we decide last week" still answers after
//!   the shell mints a new session uuid.
//!
//! What is stored, and what is deliberately not:
//!
//! - one line per fact — a task outcome is its title and the verdict on its
//!   card, never the worker's answer;
//! - nothing that looks like a credential: every entry passes the shell's
//!   secret scanner on the way in **and** on the way out, because the file is
//!   user-editable and a hand-added key would otherwise reach the planner;
//! - a bounded amount of it: per-entry, per-kind and per-file caps are enforced
//!   on read and on write, oldest first.
//!
//! The file sits next to `config.yaml` and `MEMORY.md` (one `AISH_CONFIG_DIR`
//! override applies to all of them), is written atomically under a `flock`
//! sidecar, and is created owner-only.

use std::io::Write;
use std::path::{Path, PathBuf};

use aish_security::secret::{redact_secrets, SecretScanner};

use crate::now_secs;

/// The file this memory lives in, beside `config.yaml`.
pub const SUPERVISOR_MEMORY_FILE: &str = "SUPERVISOR_MEMORY.md";

/// The sidecar whose exclusive `flock` serialises read-modify-write.
///
/// A sidecar rather than the file itself: the write replaces the file by
/// `rename`, and a lock held on the replaced inode would stop protecting
/// anything the moment the rename landed.
const LOCK_FILE: &str = "SUPERVISOR_MEMORY.lock";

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
fn ttl_seconds(kind: MemoryKind) -> Option<u64> {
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
    fn weight(self) -> f64 {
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
fn kind_rank(kind: MemoryKind) -> usize {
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

    fn parse(text: &str) -> Option<Self> {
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

/// Read a fresh bounded memory block for a control-plane prompt.
///
/// Long-lived shells and daemons share the file with other processes; reloading
/// before rendering keeps a prompt from using a stale snapshot.
pub fn context_block_reloaded(memory: &SharedSupervisorMemory, max_bytes: usize) -> String {
    context_block_reloaded_with_hint(memory, max_bytes, None)
}

/// Like [`context_block_reloaded`], but keeps entries mentioning `hint`
/// ahead of the rest so a long-lived watch binding survives the byte budget.
pub fn context_block_reloaded_with_hint(
    memory: &SharedSupervisorMemory,
    max_bytes: usize,
    hint: Option<&str>,
) -> String {
    let mut store = memory.lock();
    if let Err(error) = store.reload() {
        tracing::debug!(%error, "supervisor memory reload failed; using cached entries");
    }
    store.context_block_with_hint(max_bytes, hint)
}

/// Validate a reply's memory drafts: bounded count, valid kinds, trimmed text,
/// deduplicated within the reply.
pub fn validated_drafts(drafts: Vec<MemoryDraft>) -> Result<Vec<MemoryDraft>, String> {
    if drafts.len() > MAX_MEMORY_DRAFTS {
        return Err(format!("too many memory drafts (max {MAX_MEMORY_DRAFTS})"));
    }
    let mut out = Vec::with_capacity(drafts.len());
    for draft in drafts {
        let draft = draft.validated()?;
        if !out.contains(&draft) {
            out.push(draft);
        }
    }
    Ok(out)
}

/// Store validated drafts into a shared store, returning how many were written.
///
/// Invalid drafts are skipped rather than failing a turn that already passed
/// parser validation; the count lets the caller report a simple outcome.
pub fn store_drafts(
    memory: &SharedSupervisorMemory,
    drafts: &[MemoryDraft],
    source: MemorySource,
    session_uuid: Option<&str>,
    thread: Option<&str>,
) -> usize {
    let mut store = memory.lock();
    let mut written = 0usize;
    for draft in drafts.iter().take(MAX_MEMORY_DRAFTS) {
        let Ok(draft) = draft.clone().validated() else {
            continue;
        };
        if store
            .remember(draft.kind, &draft.text, source, session_uuid, thread)
            .unwrap_or(false)
        {
            written += 1;
        }
    }
    written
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
    path: PathBuf,
    entries: Vec<MemoryEntry>,
    /// The shell's scanner, so custom patterns from `security_policy.yaml`
    /// apply here exactly as they do to tool output.
    scanner: SecretScanner,
    /// Whether mutations are allowed. A read-only store still answers prompts.
    writable: bool,
}

impl SupervisorMemory {
    /// Open (or create) the store in `config_dir`.
    ///
    /// The directory is created owner-only when missing, and an existing file
    /// with a loose mode is tightened: this file holds what the person asked
    /// for and what the board decided, which is private by any standard.
    pub fn open(config_dir: &Path, scanner: SecretScanner) -> Result<Self, String> {
        Self::at(config_dir.join(SUPERVISOR_MEMORY_FILE), scanner)
    }

    /// A store over an explicit file, with no directory juggling.
    ///
    /// The mode and redaction rules are identical either way; this entry point
    /// exists so a caller that already resolved the path (and a test) does not
    /// have to guess the file name.
    pub fn at(path: impl Into<PathBuf>, scanner: SecretScanner) -> Result<Self, String> {
        let path = path.into();
        let dir = path
            .parent()
            .ok_or_else(|| format!("supervisor memory path has no directory: {path:?}"))?
            .to_path_buf();
        let mut store = Self {
            path,
            entries: Vec::new(),
            scanner,
            writable: true,
        };
        store.ensure_dir(&dir)?;
        // Both branches below write the file — the redaction rewrite and the
        // initial create — and both are read-modify-write of the same path a
        // mutation writes, so the open takes the same sidecar lock: without it
        // it can persist a stale read over a fact another process just stored.
        let lock = match FileLock::acquire(&lock_path(&store.path)) {
            Ok(lock) => Some(lock),
            Err(error) => {
                // A config directory this process cannot create the lock in is
                // a reason to run without memory, not a reason to refuse to
                // start a shell. The file is still read: a read-only store
                // answers prompts.
                tracing::debug!(%error, "supervisor memory is not writable");
                store.writable = false;
                None
            }
        };
        if store.path.exists() {
            // A file an older build (or another tool) left world-readable holds
            // what the person asked for and what the board decided, so the mode
            // is tightened as soon as the store opens, not only on the next
            // write.
            restrict_file(&store.path);
            let (entries, redacted) = store.load()?;
            store.entries = entries;
            if redacted && lock.is_some() {
                // A secret found on the way in is removed from the file too: a
                // prompt is not the only reader, and leaving it on disk is the
                // defect the redaction exists to prevent. The write is atomic,
                // so a crash here leaves the original bytes intact.
                if let Err(error) = store.write_entries(&store.entries) {
                    tracing::debug!(%error, "cannot rewrite redacted supervisor memory");
                }
            }
        } else if lock.is_some() {
            if let Err(error) = store.create_empty() {
                tracing::debug!(%error, "supervisor memory is not writable");
                store.writable = false;
            }
        }
        drop(lock);
        // Trim on read as well as on write: the file is user-editable, and a
        // hand-appended entry must not be able to blow the prompt budget.
        store.trim(now_secs());
        Ok(store)
    }

    /// The file the store writes.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Every distinct file this store touches (the memory file and its lock),
    /// for diagnostics that report modes.
    pub fn paths(&self) -> Vec<PathBuf> {
        vec![self.path.clone(), lock_path(&self.path)]
    }

    /// Reload entries from disk so a long-lived daemon sees writes made by the
    /// shell or another process. A missing file is an empty store, not an error.
    pub fn reload(&mut self) -> Result<(), String> {
        match std::fs::metadata(&self.path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.entries.clear();
                return Ok(());
            }
            Err(error) => {
                return Err(format!(
                    "cannot inspect supervisor memory {}: {error}",
                    self.path.display()
                ));
            }
        }
        let (entries, _) = self.load()?;
        self.entries = entries;
        Ok(())
    }

    /// Whether mutations will reach disk.
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Remember one fact.
    ///
    /// The text is clipped to [`MAX_ENTRY_CHARS`] and redacted before it is
    /// considered; an entry whose text is empty after that is dropped rather
    /// than stored as a blank line. The same kind and the same text is one
    /// entry: re-learning a fact refreshes its timestamp instead of adding a
    /// duplicate line to every future prompt.
    pub fn remember(
        &mut self,
        kind: MemoryKind,
        text: &str,
        source: MemorySource,
        session_uuid: Option<&str>,
        thread: Option<&str>,
    ) -> Result<bool, String> {
        let text = self.prepare(text);
        if text.is_empty() {
            return Ok(false);
        }
        let at = now_secs();
        let expires_at = ttl_seconds(kind).map(|ttl| at.saturating_add(ttl));
        let entry = MemoryEntry {
            kind,
            text,
            source,
            session_uuid: session_uuid.map(str::to_owned),
            thread: thread.map(str::to_owned),
            at,
            expires_at,
        };
        let durable = if self.writable {
            self.remember_under_lock(entry.clone())?;
            true
        } else {
            false
        };
        self.install(entry);
        self.trim(at);
        Ok(durable)
    }

    /// Every live entry of one kind, newest first.
    pub fn recent(&self, kind: MemoryKind, limit: usize) -> Vec<&MemoryEntry> {
        let now = now_secs();
        let mut live: Vec<&MemoryEntry> = self
            .entries
            .iter()
            .filter(|entry| entry.kind == kind && !entry.is_expired(now))
            .collect();
        // Newest first: `Reverse` keeps the key explicit rather than a
        // reversed comparison a reader has to invert in their head.
        live.sort_by_key(|entry| std::cmp::Reverse(entry.at));
        live.into_iter().take(limit).collect()
    }

    /// The entries that answer `query`, best first.
    ///
    /// Scoring is deliberately lexical: this runs on the main thread for a
    /// prompt that is about to be sent, and a model call to rank memory would
    /// be a second, unapproved planner. Matching is substring based on ASCII
    /// words and CJK character bigrams, because whitespace tokenisation finds
    /// nothing in a Chinese sentence (one token) and would make recall dead for
    /// exactly the users this shell is written for.
    pub fn recall(&self, query: &str, limit: usize) -> Vec<&MemoryEntry> {
        let terms = query_terms(query);
        if terms.is_empty() {
            return Vec::new();
        }
        let now = now_secs();
        let mut scored: Vec<(f64, u64, &MemoryEntry)> = Vec::new();
        for entry in &self.entries {
            if entry.is_expired(now) {
                continue;
            }
            let score = score_entry(&terms, entry);
            if score > 0.0 {
                scored.push((score, entry.at, entry));
            }
        }
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.1.cmp(&a.1))
        });
        scored
            .into_iter()
            .take(limit)
            .map(|(_, _, entry)| entry)
            .collect()
    }

    /// The wrapped prompt block, or `""` when there is nothing to say.
    ///
    /// Empty means empty: no header, no empty tags. A store with no entries
    /// must leave the prompt byte-identical to one built before this module
    /// existed.
    pub fn context_block(&self, max_bytes: usize) -> String {
        self.context_block_with_hint(max_bytes, None)
    }

    /// The wrapped prompt block, keeping entries that mention `hint` first.
    pub fn context_block_with_hint(&self, max_bytes: usize, hint: Option<&str>) -> String {
        let body = self.render_block_with_hint(max_bytes, |_| true, hint);
        if body.is_empty() {
            String::new()
        } else {
            format!("<{BLOCK_TAG}>\n{body}</{BLOCK_TAG}>")
        }
    }

    /// The block a worker may read: work rules only, and smaller.
    ///
    /// A worker gets the person's standing preferences and the environment
    /// facts its work depends on. It does not get decisions or other threads'
    /// outcomes: those are planning material, and a worker handed the board's
    /// recent failures would be invited to repair unrelated work.
    pub fn worker_block(&self, max_bytes: usize) -> String {
        let body = self.render_block(max_bytes, |entry| entry.kind.is_work_rule());
        if body.is_empty() {
            String::new()
        } else {
            format!("<{BLOCK_TAG}>\n{body}</{BLOCK_TAG}>")
        }
    }

    /// All entries (expired included), for `/memory`-style listings and tests.
    pub fn entries(&self) -> &[MemoryEntry] {
        &self.entries
    }

    /// Render the block body under a byte budget.
    ///
    /// Kind order is the prompt's preference (policy first, task history last)
    /// and recency breaks ties, so a full budget keeps the facts that shape a
    /// decision ahead of the ones that illustrate one.
    fn render_block(&self, max_bytes: usize, keep: impl Fn(&MemoryEntry) -> bool) -> String {
        self.render_block_with_hint(max_bytes, keep, None)
    }

    fn render_block_with_hint(
        &self,
        max_bytes: usize,
        keep: impl Fn(&MemoryEntry) -> bool,
        hint: Option<&str>,
    ) -> String {
        // The caller's cap covers the wrapper too; the body gets the remainder.
        let wrapper = 2 * BLOCK_TAG.len() + 6;
        let budget = max_bytes.saturating_sub(wrapper);
        let now = now_secs();
        let hint = hint.map(str::to_lowercase).filter(|text| !text.is_empty());
        let priority = |entry: &&MemoryEntry| {
            hint.as_ref().map_or(1u8, |hint| {
                if entry.text.to_lowercase().contains(hint.as_str()) {
                    0
                } else {
                    1
                }
            })
        };
        let mut ordered: Vec<&MemoryEntry> = self
            .entries
            .iter()
            .filter(|entry| !entry.is_expired(now) && keep(entry))
            .collect();
        ordered.sort_by(|a, b| {
            priority(a)
                .cmp(&priority(b))
                .then_with(|| kind_rank(a.kind).cmp(&kind_rank(b.kind)))
                .then_with(|| b.at.cmp(&a.at))
        });
        let mut out = String::new();
        for entry in ordered {
            let line = format!("- {}\n", entry.line());
            if out.len() + line.len() > budget {
                // Skip an entry that cannot fit the remaining budget; a later
                // shorter entry may still fit and must not be cut off.
                continue;
            }
            out.push_str(&line);
        }
        out
    }

    /// Clip and redact one piece of text.
    fn prepare(&self, text: &str) -> String {
        let one_line = normalize_fact(text);
        let clipped = clip_chars(&one_line, MAX_ENTRY_CHARS);
        redact_secrets(&clipped, &self.scanner).trim().to_string()
    }

    /// Merge an entry into the in-memory set.
    fn install(&mut self, entry: MemoryEntry) {
        insert_or_refresh_in(&mut self.entries, entry);
    }

    /// Persist one entry by re-reading the file under the lock.
    ///
    /// Re-reading is what makes two shells sharing a config directory safe: the
    /// in-memory copy may be stale, and rewriting from it would silently drop
    /// the other process's fact (the lost-update case in the memory evidence).
    fn remember_under_lock(&mut self, entry: MemoryEntry) -> Result<(), String> {
        let _lock = FileLock::acquire(&lock_path(&self.path))?;
        // The reload already redacts every entry; the write below therefore
        // persists the clean form along with the new fact.
        let mut entries = if self.path.exists() {
            self.load()?.0
        } else {
            Vec::new()
        };
        insert_or_refresh_in(&mut entries, entry);
        trim_entries(&mut entries, now_secs());
        self.write_entries(&entries)?;
        self.entries = entries;
        Ok(())
    }

    /// Keep the newest entries within both caps.
    fn trim(&mut self, now: u64) {
        trim_entries(&mut self.entries, now);
    }

    fn ensure_dir(&self, dir: &Path) -> Result<(), String> {
        if dir.is_dir() {
            return Ok(());
        }
        std::fs::create_dir_all(dir)
            .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
        restrict_dir(dir);
        Ok(())
    }

    fn create_empty(&mut self) -> Result<(), String> {
        self.write_bytes(b"# Supervisor memory\n")
    }

    /// Read the file, redacting every entry on the way in.
    ///
    /// The second value says whether redaction actually changed something, so
    /// the caller can write the clean form back. The file is user-editable, and
    /// a hand-added key must not survive to be read again.
    fn load(&self) -> Result<(Vec<MemoryEntry>, bool), String> {
        let raw = std::fs::read_to_string(&self.path)
            .map_err(|error| format!("cannot read {}: {error}", self.path.display()))?;
        let mut redacted_any = false;
        let mut entries: Vec<MemoryEntry> = parse_file(&raw)
            .into_iter()
            .map(|mut entry| {
                let clean = redact_secrets(&entry.text, &self.scanner)
                    .trim()
                    .to_string();
                if clean != entry.text {
                    redacted_any = true;
                }
                entry.text = clean;
                entry
            })
            .filter(|entry| !entry.text.is_empty())
            .collect();
        let before = entries.len();
        trim_entries(&mut entries, now_secs());
        // A trim that removed entries also changes what is on disk.
        let trimmed = entries.len() != before;
        Ok((entries, redacted_any || trimmed))
    }

    fn write_entries(&self, entries: &[MemoryEntry]) -> Result<(), String> {
        let mut out = String::from("# Supervisor memory\n");
        for entry in entries {
            out.push_str(&format!(
                "\n## [{}]\n> source: {}\n> at: {}\n",
                entry.kind.as_str(),
                entry.source.as_str(),
                entry.at
            ));
            if let Some(expires) = entry.expires_at {
                out.push_str(&format!("> expires: {expires}\n"));
            }
            if let Some(session) = &entry.session_uuid {
                out.push_str(&format!("> session: {}\n", one_line(session, 128)));
            }
            if let Some(thread) = &entry.thread {
                out.push_str(&format!("> thread: {}\n", one_line(thread, 128)));
            }
            out.push('\n');
            out.push_str(&entry.text);
            out.push('\n');
        }
        self.write_bytes(out.as_bytes())
    }

    /// Write atomically: a temp file in the same directory, then `rename`.
    ///
    /// Creating with `mode(0o600)` and tightening an existing file is the same
    /// rule `sessions.db` follows; a crash mid-write leaves the old file intact
    /// rather than a truncated one.
    fn write_bytes(&self, bytes: &[u8]) -> Result<(), String> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| format!("supervisor memory path has no directory: {:?}", self.path))?;
        let temp = parent.join(format!(".{}.tmp.{}", LOCK_FILE, std::process::id()));
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temp)
                .map_err(|error| format!("cannot create {}: {error}", temp.display()))?;
            file.write_all(bytes)
                .map_err(|error| format!("cannot write {}: {error}", temp.display()))?;
            file.sync_all()
                .map_err(|error| format!("cannot flush {}: {error}", temp.display()))?;
        }
        std::fs::rename(&temp, &self.path).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            format!("cannot replace {}: {error}", self.path.display())
        })?;
        restrict_file(&self.path);
        Ok(())
    }
}

/// Append or refresh an entry in a plain vector.
///
/// Shared by the in-memory set and the reloaded one, so the two cannot
/// diverge: "the same fact twice" means the same thing before and after a
/// restart.
fn insert_or_refresh_in(entries: &mut Vec<MemoryEntry>, entry: MemoryEntry) {
    let normalized = entry.text.to_lowercase();
    if let Some(existing) = entries.iter_mut().find(|candidate| {
        candidate.kind == entry.kind && candidate.text.to_lowercase() == normalized
    }) {
        existing.at = entry.at;
        existing.expires_at = entry.expires_at;
        existing.source = entry.source;
        existing.session_uuid = entry.session_uuid;
        existing.thread = entry.thread;
        return;
    }
    entries.push(entry);
}

/// Enforce both caps: per-kind count, then total bytes.
///
/// Oldest first in both passes. Expired entries leave here too: a trim is the
/// moment the file is rewritten, and an entry whose window has closed is no
/// longer a fact about the board.
fn trim_entries(entries: &mut Vec<MemoryEntry>, now: u64) {
    entries.retain(|entry| !entry.text.trim().is_empty() && !entry.is_expired(now));
    for kind in MemoryKind::ALL {
        let mut of_kind: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.kind == kind)
            .map(|(index, _)| index)
            .collect();
        if of_kind.len() <= MAX_ENTRIES_PER_KIND {
            continue;
        }
        of_kind.sort_by_key(|index| entries[*index].at);
        let drop_count = of_kind.len() - MAX_ENTRIES_PER_KIND;
        let doomed: std::collections::HashSet<usize> =
            of_kind.into_iter().take(drop_count).collect();
        let mut cursor = 0usize;
        entries.retain(|_| {
            let keep = !doomed.contains(&cursor);
            cursor += 1;
            keep
        });
    }
    while !entries.is_empty() && file_size_estimate(entries) > MAX_FILE_BYTES {
        let Some(oldest) = entries
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| entry.at)
            .map(|(index, _)| index)
        else {
            break;
        };
        entries.remove(oldest);
    }
}

/// The rendered file's approximate size, for the byte cap.
fn file_size_estimate(entries: &[MemoryEntry]) -> usize {
    entries
        .iter()
        .map(|entry| {
            entry.text.len()
                + entry.kind.as_str().len()
                + entry.source.as_str().len()
                + entry.session_uuid.as_deref().map(str::len).unwrap_or(0)
                + entry.thread.as_deref().map(str::len).unwrap_or(0)
                + 96
        })
        .sum()
}

/// Parse the entry format.
fn parse_file(raw: &str) -> Vec<MemoryEntry> {
    let mut entries = Vec::new();
    let mut kind: Option<MemoryKind> = None;
    let mut source: Option<MemorySource> = None;
    let mut at: u64 = 0;
    let mut expires_at: Option<u64> = None;
    let mut session_uuid: Option<String> = None;
    let mut thread: Option<String> = None;
    let mut body = String::new();
    let mut in_body = false;

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("## [") {
            flush_entry(
                &mut entries,
                &mut kind,
                &mut source,
                &mut at,
                &mut expires_at,
                &mut session_uuid,
                &mut thread,
                &mut body,
                &mut in_body,
            );
            kind = MemoryKind::parse(rest.trim_end_matches(']'));
            continue;
        }
        if kind.is_none() {
            continue;
        }
        if !in_body {
            if let Some(meta) = line.strip_prefix("> ") {
                if let Some((key, value)) = meta.split_once(':') {
                    let value = value.trim();
                    match key.trim() {
                        "source" => source = MemorySource::parse(value),
                        "at" => at = value.parse().unwrap_or(0),
                        "expires" => expires_at = value.parse().ok(),
                        "session" => session_uuid = non_empty(value),
                        "thread" => thread = non_empty(value),
                        _ => {}
                    }
                }
                continue;
            }
            if line.trim().is_empty() {
                // A blank line ends the metadata block; the body follows.
                in_body = true;
                continue;
            }
            in_body = true;
        }
        body.push_str(line);
        body.push('\n');
    }
    flush_entry(
        &mut entries,
        &mut kind,
        &mut source,
        &mut at,
        &mut expires_at,
        &mut session_uuid,
        &mut thread,
        &mut body,
        &mut in_body,
    );
    entries
}

/// Close the entry being parsed and start the next one.
///
/// A body that would otherwise contain a `## [` header is impossible by
/// construction: the store writes each fact as one line, and
/// [`SupervisorMemory::prepare`] collapses every newline before that.
#[allow(clippy::too_many_arguments)]
fn flush_entry(
    entries: &mut Vec<MemoryEntry>,
    kind: &mut Option<MemoryKind>,
    source: &mut Option<MemorySource>,
    at: &mut u64,
    expires_at: &mut Option<u64>,
    session_uuid: &mut Option<String>,
    thread: &mut Option<String>,
    body: &mut String,
    in_body: &mut bool,
) {
    if let Some(kind) = kind.take() {
        let text = body.trim().to_string();
        if !text.is_empty() {
            entries.push(MemoryEntry {
                kind,
                text,
                source: source.take().unwrap_or(MemorySource::Event),
                session_uuid: session_uuid.take(),
                thread: thread.take(),
                at: *at,
                expires_at: expires_at.take(),
            });
        }
    }
    *at = 0;
    *expires_at = None;
    *session_uuid = None;
    *thread = None;
    body.clear();
    *in_body = false;
}

fn non_empty(text: &str) -> Option<String> {
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

/// Facts a person's own sentence explicitly asks the supervisor to keep.
///
/// Only the *explicit* forms are recognised ("remember that …", "I prefer …",
/// "our database port is …"). This is the supervisor's version of the shell's
/// retain patterns, deliberately narrower: a planner turn must not fill durable
/// memory with things nobody asked to keep, and a sentence that merely mentions
/// a preference is not an instruction to store one.
///
/// Returns the kind and the text; the caller decides where it goes.
pub fn requested_facts(text: &str) -> Vec<(MemoryKind, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let lower = trimmed.to_lowercase();
    let mut facts = Vec::new();

    for (prefix, kind) in [
        ("remember that ", MemoryKind::Preference),
        ("remember: ", MemoryKind::Preference),
        ("i prefer ", MemoryKind::Preference),
        ("i always ", MemoryKind::Preference),
        ("i never ", MemoryKind::Preference),
        ("请记住：", MemoryKind::Preference),
        ("请记住 ", MemoryKind::Preference),
        ("记住：", MemoryKind::Preference),
        ("记住 ", MemoryKind::Preference),
        ("我偏好", MemoryKind::Preference),
        ("我总是", MemoryKind::Preference),
        ("我从不", MemoryKind::Preference),
    ] {
        if lower.starts_with(prefix) {
            // Use the original casing: the fact is the person's own words.
            //
            // The offset is taken in *characters*, never as a byte-length
            // difference against the lowered suffix: lowercasing can change a
            // character's UTF-8 length (U+212A KELVIN SIGN is three bytes and
            // lowercases to a one-byte `k`), and a byte offset derived from
            // `lower` would then land inside a multi-byte character of
            // `trimmed` and panic on the slice.
            let start = trimmed
                .char_indices()
                .nth(prefix.chars().count())
                .map(|(index, _)| index)
                .unwrap_or(trimmed.len());
            push_fact(&mut facts, kind, &trimmed[start..]);
            return facts;
        }
    }

    // Focus instructions: the person asked the supervisor to keep an eye on a
    // project, host, skill or recurring check. The planner also summarizes
    // these into Focus entries; the explicit phrasings are captured here so a
    // failed model round does not lose the request entirely.
    for marker in [
        "关注",
        "监控",
        "盯着",
        "盯住",
        "持续检查",
        "持续监控",
        "跟踪",
        "keep an eye on",
        "watch ",
        "monitor ",
    ] {
        if starts_with_marker(trimmed, &lower, marker)
            && focus_target_meaningful(trimmed, &lower, marker)
        {
            push_fact(&mut facts, MemoryKind::Focus, trimmed);
            return facts;
        }
    }
    // Environment facts: a statement about this machine or deployment.
    for marker in [
        "is on port",
        "runs on port",
        "the port is",
        "the host is",
        "the server is",
        "the version is",
        "our database",
        "our server",
        "the endpoint is",
        "端口是",
        "主机是",
        "版本是",
        "数据库是",
    ] {
        if lower.contains(marker) {
            push_fact(&mut facts, MemoryKind::Environment, trimmed);
            break;
        }
    }
    facts
}

/// Whether a focus instruction names an actual target after its marker.
///
/// A marker alone ("监控一下" / "watch it") is not an instruction to keep
/// watching anything, and Focus entries never expire. Require the remainder
/// after the marker to carry enough alphanumeric/CJK substance without
/// enumerating filler words.
fn focus_target_meaningful(original: &str, lower: &str, marker: &str) -> bool {
    let marker = marker.to_lowercase();
    let Some(position) = lower.find(&marker) else {
        return false;
    };
    let prefix_chars = lower[..position].chars().count();
    let Some((offset, _)) = original
        .char_indices()
        .nth(prefix_chars + marker.chars().count())
    else {
        return false;
    };
    let rest = original[offset..].trim_matches(|ch: char| {
        ch.is_whitespace() || matches!(ch, '。' | '，' | '！' | '？' | '.' | ',' | '!' | '?')
    });
    rest.chars().filter(|ch| ch.is_alphanumeric()).count() >= 3
}

/// Whether `text` starts with `marker`, allowing a short Chinese polite prefix
/// such as `请` / `帮我` before the marker.
fn starts_with_marker(original: &str, lower: &str, marker: &str) -> bool {
    let marker = marker.to_lowercase();
    if lower.starts_with(&marker) {
        return true;
    }
    for prefix in ["请", "帮我", "请帮我", "麻烦"] {
        if let Some(rest) = original.strip_prefix(prefix) {
            if rest.trim_start().to_lowercase().starts_with(&marker) {
                return true;
            }
        }
    }
    false
}

/// Keep one extracted fact when it carries enough text to be useful.
fn push_fact(facts: &mut Vec<(MemoryKind, String)>, kind: MemoryKind, value: &str) {
    let value = value
        .trim()
        .trim_end_matches(['.', '。', '!', '！', ',', '，', ';', '；', ':', '：'])
        .trim();
    if value.chars().count() >= 4 {
        facts.push((kind, clip_chars(value, MAX_ENTRY_CHARS)));
    }
}

/// Collapse a fact to one line and escape the memory file's section marker so
/// a draft cannot forge a new entry header on reload.
fn normalize_fact(text: &str) -> String {
    let trimmed = text.trim();
    let mut line = if trimmed.contains(['\n', '\r', '\t']) {
        collapse_whitespace(trimmed)
    } else {
        trimmed.to_string()
    };
    if line.starts_with("## [") {
        line.insert_str(0, "· ");
    }
    line
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A single line of at most `max` characters.
fn one_line(text: &str, max: usize) -> String {
    clip_chars(&collapse_whitespace(text), max)
}

/// Clip to `max` **characters**, never bytes.
///
/// A byte slice panics on a multi-byte boundary, and the person writing these
/// facts may well be writing Chinese.
pub fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    text.chars().take(max).collect()
}

/// The query terms a lexical match uses.
///
/// ASCII words of at least two characters, plus character bigrams from every
/// CJK run. Bigrams rather than whitespace tokens because `split_whitespace` on
/// Chinese yields the whole sentence as one token, so `contains` would only
/// match a near-identical stored string.
pub fn query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    fn flush_word(word: &mut String, terms: &mut Vec<String>) {
        if word.chars().count() >= 2 {
            terms.push(word.to_lowercase());
        }
        word.clear();
    }
    fn flush_run(run: &mut Vec<char>, terms: &mut Vec<String>) {
        if run.len() >= 2 {
            for pair in run.windows(2) {
                terms.push(pair.iter().collect());
            }
        } else if let Some(ch) = run.first() {
            terms.push(ch.to_string());
        }
        run.clear();
    }

    for ch in query.chars() {
        if is_cjk(ch) {
            flush_word(&mut word, &mut terms);
            cjk_run.push(ch);
        } else if ch.is_alphanumeric() || ch == '_' {
            flush_run(&mut cjk_run, &mut terms);
            word.push(ch);
        } else {
            flush_word(&mut word, &mut terms);
            flush_run(&mut cjk_run, &mut terms);
        }
    }
    flush_word(&mut word, &mut terms);
    flush_run(&mut cjk_run, &mut terms);
    terms.sort();
    terms.dedup();
    terms
}

/// Whether `ch` belongs to a script written without spaces between words.
fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x3040..=0x30FF      // kana
        | 0x3400..=0x4DBF    // CJK extension A
        | 0x4E00..=0x9FFF    // CJK unified ideographs
        | 0xAC00..=0xD7AF    // hangul
        | 0xF900..=0xFAFF    // compatibility ideographs
        | 0x20000..=0x2FA1F  // extensions B+
    )
}

/// How well one entry answers a set of terms, weighted by kind.
///
/// The raw fraction of matched terms is the score; the kind multiplier is what
/// makes "what do you prefer" prefer a preference over a task outcome that
/// happens to share a word.
fn score_entry(terms: &[String], entry: &MemoryEntry) -> f64 {
    let haystack = entry.text.to_lowercase();
    let matched = terms
        .iter()
        .filter(|term| haystack.contains(term.as_str()))
        .count();
    if matched == 0 {
        return 0.0;
    }
    (matched as f64 / terms.len() as f64) * entry.kind.weight()
}

/// The lock sidecar for a memory file.
fn lock_path(path: &Path) -> PathBuf {
    path.with_file_name(LOCK_FILE)
}

/// An exclusive advisory lock, released when dropped.
struct FileLock {
    file: std::fs::File,
}

impl FileLock {
    fn acquire(path: &Path) -> Result<Self, String> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
        // SAFETY: [Category 8 — FFI] `flock` takes a valid descriptor from a
        // live `File` and a flag word. `LOCK_EX` blocks until the holder
        // releases; the descriptor outlives the call and is closed on drop.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "cannot lock {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        // SAFETY: [Category 8 — FFI] the descriptor is still open here; the
        // kernel also drops the lock when the `File` closes, so a failure to
        // unlock is not fatal.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Tighten a memory file to owner-only, the rule `sessions.db` follows.
fn restrict_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    let mode = meta.permissions().mode();
    if mode & 0o077 == 0 {
        return;
    }
    let mut perms = meta.permissions();
    perms.set_mode(0o600);
    if let Err(error) = std::fs::set_permissions(path, perms) {
        tracing::warn!(%error, path = %path.display(), "cannot tighten supervisor memory mode");
    }
}

/// Tighten a directory a memory file lives in to owner-only.
fn restrict_dir(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    let mode = meta.permissions().mode();
    if mode & 0o077 == 0 {
        return;
    }
    let mut perms = meta.permissions();
    perms.set_mode(0o700);
    if let Err(error) = std::fs::set_permissions(path, perms) {
        tracing::warn!(%error, path = %path.display(), "cannot tighten supervisor config dir");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scanner() -> SecretScanner {
        SecretScanner::new(&[])
    }

    fn store(dir: &Path) -> SupervisorMemory {
        SupervisorMemory::at(dir.join(SUPERVISOR_MEMORY_FILE), scanner()).expect("store")
    }

    #[test]
    fn an_entry_round_trips_through_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        memory
            .remember(
                MemoryKind::Task,
                "wrote the release notes",
                MemorySource::Event,
                Some("sess-1"),
                Some("thread-1"),
            )
            .expect("remember");

        let reopened = store(dir.path());
        let entries = reopened.entries();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].kind, MemoryKind::Task);
        assert_eq!(entries[0].text, "wrote the release notes");
        assert_eq!(entries[0].source, MemorySource::Event);
        assert_eq!(entries[0].session_uuid.as_deref(), Some("sess-1"));
        assert_eq!(entries[0].thread.as_deref(), Some("thread-1"));
        assert!(entries[0].expires_at.is_some());
    }

    #[test]
    fn the_same_fact_twice_is_one_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        memory
            .remember(
                MemoryKind::Preference,
                "Always run tests",
                MemorySource::Person,
                None,
                None,
            )
            .expect("first");
        memory
            .remember(
                MemoryKind::Preference,
                "always run tests",
                MemorySource::Person,
                None,
                None,
            )
            .expect("second");
        assert_eq!(memory.entries().len(), 1, "{:?}", memory.entries());
    }

    #[test]
    fn a_secret_is_redacted_on_write_and_never_reaches_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        memory
            .remember(
                MemoryKind::Environment,
                "prod key is sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                MemorySource::Person,
                None,
                None,
            )
            .expect("remember");
        let on_disk = std::fs::read_to_string(memory.path()).expect("read file");
        assert!(!on_disk.contains("sk-aaaa"), "{on_disk}");
        assert!(on_disk.contains("[REDACTED:"), "{on_disk}");
        assert!(!memory.entries()[0].text.contains("sk-aaaa"));
    }

    #[test]
    fn a_hand_added_secret_and_a_loose_mode_are_both_cleaned_at_open() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(SUPERVISOR_MEMORY_FILE);
        std::fs::write(
            &path,
            "# Supervisor memory\n\n## [environment]\n> source: person\n> at: 1\n\nprod key is sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        )
        .expect("seed");
        let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&path, perms).expect("chmod");

        let memory = SupervisorMemory::at(&path, scanner()).expect("open");
        assert!(!memory.entries()[0].text.contains("sk-aaaa"));

        // Opening heals the file itself, not only the in-memory copy: a prompt
        // is not the only reader.
        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(!on_disk.contains("sk-aaaa"), "{on_disk}");
        assert!(on_disk.contains("[REDACTED:"), "{on_disk}");
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }

    #[test]
    fn the_open_rewrite_waits_for_the_lock_so_it_cannot_drop_a_concurrent_fact() {
        use std::time::Duration;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(SUPERVISOR_MEMORY_FILE);
        // A secret forces the open-time rewrite, which re-serialises the whole
        // parsed file: from a stale read it would erase what another process
        // appended between the read and the rename.
        std::fs::write(
            &path,
            "# Supervisor memory\n\n## [environment]\n> source: person\n> at: 1\n\nprod key is sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        )
        .expect("seed");

        // Another process holds the lock and is mid-write.
        let lock = FileLock::acquire(&lock_path(&path)).expect("hold the sidecar");
        let (opened, opened_rx) = std::sync::mpsc::channel();
        let open_path = path.clone();
        let opener = std::thread::spawn(move || {
            let memory = SupervisorMemory::at(&open_path, scanner()).expect("open");
            let _ = opened.send(());
            memory
        });
        assert!(
            opened_rx.recv_timeout(Duration::from_millis(250)).is_err(),
            "the open must take the sidecar lock before reading the file"
        );

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("append open");
        file.write_all(b"\n## [preference]\n> source: person\n> at: 2\n\nprefers short diffs\n")
            .expect("append");
        drop(file);
        drop(lock);

        let memory = opener.join().expect("opener thread");
        let texts: Vec<&str> = memory
            .entries()
            .iter()
            .map(|one| one.text.as_str())
            .collect();
        assert!(
            texts.contains(&"prefers short diffs"),
            "the open's rewrite dropped the concurrent fact: {texts:?}"
        );
        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(on_disk.contains("prefers short diffs"), "{on_disk}");
        assert!(!on_disk.contains("sk-aaaa"), "{on_disk}");
    }

    #[test]
    fn the_open_create_waits_for_the_lock_so_it_cannot_erase_a_new_file() {
        use std::time::Duration;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(SUPERVISOR_MEMORY_FILE);

        // Another process holds the lock and is about to create the file.
        let lock = FileLock::acquire(&lock_path(&path)).expect("hold the sidecar");
        let (opened, opened_rx) = std::sync::mpsc::channel();
        let open_path = path.clone();
        let opener = std::thread::spawn(move || {
            let memory = SupervisorMemory::at(&open_path, scanner()).expect("open");
            let _ = opened.send(());
            memory
        });
        assert!(
            opened_rx.recv_timeout(Duration::from_millis(250)).is_err(),
            "the open must take the sidecar lock before creating the file"
        );

        std::fs::write(
            &path,
            "# Supervisor memory\n\n## [preference]\n> source: person\n> at: 2\n\nprefers short diffs\n",
        )
        .expect("create under the lock");
        drop(lock);

        let memory = opener.join().expect("opener thread");
        let texts: Vec<&str> = memory
            .entries()
            .iter()
            .map(|one| one.text.as_str())
            .collect();
        assert_eq!(
            texts,
            vec!["prefers short diffs"],
            "the open created an empty file over another process's first fact"
        );
    }

    #[test]
    fn a_secret_hand_edited_into_the_file_is_redacted_on_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(SUPERVISOR_MEMORY_FILE);
        std::fs::write(
            &path,
            "# Supervisor memory\n\n## [environment]\n> source: person\n> at: 1\n\nprod key is sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        )
        .expect("seed");
        let memory = SupervisorMemory::at(&path, scanner()).expect("open");
        let loaded = &memory.entries()[0].text;
        assert!(!loaded.contains("sk-aaaa"), "{loaded}");
        assert!(loaded.contains("[REDACTED:"), "{loaded}");
        // And the redacted form is what a prompt would carry.
        let block = memory.context_block(CONTEXT_BLOCK_BYTES);
        assert!(!block.contains("sk-aaaa"), "{block}");
    }

    #[test]
    fn an_empty_store_renders_no_block_at_all() {
        let dir = tempfile::tempdir().expect("tempdir");
        let memory = store(dir.path());
        assert_eq!(memory.context_block(CONTEXT_BLOCK_BYTES), "");
        assert_eq!(memory.worker_block(WORKER_BLOCK_BYTES), "");
    }

    #[test]
    fn the_block_is_wrapped_and_labelled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        memory
            .remember(
                MemoryKind::Preference,
                "prefers short diffs",
                MemorySource::Person,
                None,
                None,
            )
            .expect("remember");
        let block = memory.context_block(CONTEXT_BLOCK_BYTES);
        assert!(block.starts_with("<supervisor-memory>\n"), "{block}");
        assert!(block.ends_with("</supervisor-memory>"), "{block}");
        assert!(
            block.contains("- [pref] (person) prefers short diffs"),
            "{block}"
        );
    }

    #[test]
    fn the_block_respects_its_byte_budget_with_cjk_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        for n in 0..40 {
            memory
                .remember(
                    MemoryKind::Task,
                    &format!("第{n}项任务：把发布说明写完整，并检查所有链接"),
                    MemorySource::Event,
                    None,
                    None,
                )
                .expect("remember");
        }
        let block = memory.context_block(CONTEXT_BLOCK_BYTES);
        assert!(block.len() <= CONTEXT_BLOCK_BYTES, "{} bytes", block.len());
        // The block is still valid UTF-8 on its own (no mid-character cut).
        assert!(block.ends_with("</supervisor-memory>"), "{block}");
    }

    #[test]
    fn worker_blocks_carry_rules_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        memory
            .remember(
                MemoryKind::Preference,
                "prefers short diffs",
                MemorySource::Person,
                None,
                None,
            )
            .expect("pref");
        memory
            .remember(
                MemoryKind::Task,
                "rotated the token",
                MemorySource::Event,
                None,
                None,
            )
            .expect("task");
        let block = memory.worker_block(WORKER_BLOCK_BYTES);
        assert!(block.contains("prefers short diffs"), "{block}");
        assert!(!block.contains("rotated the token"), "{block}");
    }

    #[test]
    fn expired_entries_are_not_recalled_or_prompted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        memory
            .remember(
                MemoryKind::Environment,
                "port is 5432",
                MemorySource::Person,
                None,
                None,
            )
            .expect("remember");
        // Age it past its window.
        memory.entries[0].expires_at = Some(1);
        let block = memory.context_block(CONTEXT_BLOCK_BYTES);
        assert!(!block.contains("5432"), "{block}");
        assert!(memory.recall("port", 5).is_empty());
    }

    #[test]
    fn cjk_queries_find_cjk_facts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        memory
            .remember(
                MemoryKind::Preference,
                "部署前必须先跑完整测试",
                MemorySource::Person,
                None,
                None,
            )
            .expect("remember");
        let hits = memory.recall("部署前要做什么", 5);
        assert_eq!(hits.len(), 1, "{:?}", memory.recall("部署", 5));
    }

    #[test]
    fn recall_ranks_a_preference_above_a_task_with_the_same_word() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        memory
            .remember(
                MemoryKind::Task,
                "used the staging cluster",
                MemorySource::Event,
                None,
                None,
            )
            .expect("task");
        memory
            .remember(
                MemoryKind::Preference,
                "always use the staging cluster first",
                MemorySource::Person,
                None,
                None,
            )
            .expect("pref");
        let hits = memory.recall("staging cluster", 5);
        assert_eq!(hits[0].kind, MemoryKind::Preference, "{hits:?}");
    }

    #[test]
    fn the_per_kind_cap_drops_the_oldest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        for n in 0..(MAX_ENTRIES_PER_KIND + 10) {
            memory
                .remember(
                    MemoryKind::Decision,
                    &format!("decision {n}"),
                    MemorySource::Event,
                    None,
                    None,
                )
                .expect("remember");
            // Distinct timestamps so "oldest" is unambiguous.
            let last = memory.entries.len() - 1;
            memory.entries[last].at = 1_000 + n as u64;
        }
        let decisions = memory
            .entries()
            .iter()
            .filter(|entry| entry.kind == MemoryKind::Decision)
            .count();
        assert_eq!(decisions, MAX_ENTRIES_PER_KIND, "{decisions}");
        assert!(
            memory
                .entries()
                .iter()
                .all(|entry| entry.text != "decision 0"),
            "the oldest was dropped"
        );
    }

    #[test]
    fn two_stores_over_one_directory_keep_both_facts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut a = store(dir.path());
        let mut b = store(dir.path());
        a.remember(
            MemoryKind::Preference,
            "shell A uses staging",
            MemorySource::Person,
            None,
            None,
        )
        .expect("a");
        b.remember(
            MemoryKind::Preference,
            "shell B uses production",
            MemorySource::Person,
            None,
            None,
        )
        .expect("b");

        let reopened = store(dir.path());
        let texts: Vec<&str> = reopened
            .entries()
            .iter()
            .map(|entry| entry.text.as_str())
            .collect();
        assert!(texts.contains(&"shell A uses staging"), "{texts:?}");
        assert!(texts.contains(&"shell B uses production"), "{texts:?}");
    }

    #[test]
    fn the_file_and_directory_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("profile-aish");
        let mut memory =
            SupervisorMemory::at(nested.join(SUPERVISOR_MEMORY_FILE), scanner()).expect("store");
        memory
            .remember(
                MemoryKind::Task,
                "did a thing",
                MemorySource::Event,
                None,
                None,
            )
            .expect("remember");
        let file_mode = std::fs::metadata(memory.path())
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(file_mode & 0o777, 0o600, "{file_mode:o}");
        let dir_mode = std::fs::metadata(&nested)
            .expect("dir metadata")
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700, "{dir_mode:o}");
    }

    #[test]
    fn a_loose_file_mode_is_tightened_on_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(SUPERVISOR_MEMORY_FILE);
        std::fs::write(&path, "# Supervisor memory\n").expect("seed");
        let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&path, perms).expect("chmod");

        let mut memory = SupervisorMemory::at(&path, scanner()).expect("open");
        memory
            .remember(
                MemoryKind::Task,
                "did a thing",
                MemorySource::Event,
                None,
                None,
            )
            .expect("remember");
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }

    #[test]
    fn the_file_stays_under_its_byte_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        for n in 0..400 {
            memory
                .remember(
                    MemoryKind::Task,
                    &format!("task {n} {}", "细节".repeat(80)),
                    MemorySource::Event,
                    None,
                    None,
                )
                .expect("remember");
            let last = memory.entries.len() - 1;
            memory.entries[last].at = 1_000 + n as u64;
        }
        let size = std::fs::metadata(memory.path()).expect("metadata").len();
        assert!(size as usize <= MAX_FILE_BYTES, "{size} bytes");
    }

    #[test]
    fn a_blank_fact_is_not_stored() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        memory
            .remember(
                MemoryKind::Task,
                "   \n\t ",
                MemorySource::Event,
                None,
                None,
            )
            .expect("remember");
        assert!(memory.entries().is_empty());
    }

    #[test]
    fn an_entry_is_one_line_and_clipped_in_characters() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        memory
            .remember(
                MemoryKind::Task,
                &"多字节".repeat(MAX_ENTRY_CHARS),
                MemorySource::Event,
                None,
                None,
            )
            .expect("remember");
        let text = &memory.entries()[0].text;
        assert_eq!(
            text.chars().count(),
            MAX_ENTRY_CHARS,
            "{}",
            text.chars().count()
        );
        assert!(!text.contains('\n'));
    }

    #[test]
    fn query_terms_cover_ascii_and_cjk() {
        let terms = query_terms("deploy 部署到 staging 环境");
        assert!(terms.contains(&"deploy".to_string()), "{terms:?}");
        assert!(terms.contains(&"staging".to_string()), "{terms:?}");
        assert!(terms.contains(&"部署".to_string()), "{terms:?}");
        assert!(terms.contains(&"环境".to_string()), "{terms:?}");
        assert!(query_terms("  ,，。 ").is_empty());
    }

    #[test]
    fn an_entry_too_large_for_the_budget_does_not_hide_shorter_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        memory
            .remember(
                MemoryKind::Preference,
                &"长".repeat(600),
                MemorySource::Person,
                None,
                None,
            )
            .expect("remember");
        memory
            .remember(
                MemoryKind::Focus,
                "watch:httpd trigger -> /tmp/stop.sh",
                MemorySource::Person,
                None,
                None,
            )
            .expect("remember");
        let block = memory.context_block_with_hint(CONTEXT_BLOCK_BYTES, Some("httpd"));
        assert!(
            block.contains("watch:httpd trigger -> /tmp/stop.sh"),
            "a shorter focus entry must still render: {block}"
        );
    }

    #[test]
    fn a_hint_keeps_the_watch_binding_inside_the_block_budget() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        for n in 0..4 {
            memory
                .remember(
                    MemoryKind::Preference,
                    &format!("preference {n} {}", "x".repeat(360)),
                    MemorySource::Person,
                    None,
                    None,
                )
                .expect("remember");
        }
        memory
            .remember(
                MemoryKind::Focus,
                "watch:httpd trigger -> /tmp/stop-httpd.sh --apply",
                MemorySource::Person,
                None,
                None,
            )
            .expect("remember");
        let block = memory.context_block_with_hint(CONTEXT_BLOCK_BYTES, Some("httpd"));
        assert!(
            block.contains("watch:httpd trigger -> /tmp/stop-httpd.sh --apply"),
            "the hinted watch binding must survive the budget: {block}"
        );
    }

    #[test]
    fn requested_facts_reads_explicit_instructions_only() {
        let facts = requested_facts("remember that the release branch is frozen");
        assert_eq!(facts.len(), 1, "{facts:?}");
        assert_eq!(facts[0].0, MemoryKind::Preference);
        assert_eq!(facts[0].1, "the release branch is frozen");

        let cjk = requested_facts("请记住：部署前必须先跑完整测试。");
        assert_eq!(cjk.len(), 1, "{cjk:?}");
        assert_eq!(cjk[0].0, MemoryKind::Preference);

        let env = requested_facts("our database runs on port 5433");
        assert_eq!(env.len(), 1, "{env:?}");
        assert_eq!(env[0].0, MemoryKind::Environment);

        // A sentence that merely mentions a preference is not an instruction.
        assert!(requested_facts("what do you prefer for the diff size?").is_empty());

        let focus = requested_facts("帮我关注 prod 主机的 nginx 健康");
        assert_eq!(focus.len(), 1, "{focus:?}");
        assert_eq!(focus[0].0, MemoryKind::Focus);
        let focus = requested_facts("请盯住 nightly 构建和部署");
        assert_eq!(focus.len(), 1, "{focus:?}");
        assert_eq!(focus[0].0, MemoryKind::Focus);
        assert!(
            requested_facts("你能监控一下吗？").is_empty(),
            "a question without a target is not a focus instruction"
        );
        assert!(requested_facts("监控一下").is_empty());
        assert!(requested_facts("关注一下").is_empty());
        assert!(requested_facts("watch it").is_empty());
        assert_eq!(requested_facts("关注 api").len(), 1);

        let draft = MemoryDraft {
            kind: MemoryKind::Focus,
            text: "watch:httpd-130-running -> printf '%s' 'a  b'".to_string(),
        }
        .validated()
        .expect("valid draft");
        assert_eq!(
            draft.text, "watch:httpd-130-running -> printf '%s' 'a  b'",
            "single-line memory must preserve literal command whitespace"
        );
    }

    #[test]
    fn model_writable_drafts_validate_and_round_trip_focus() {
        let drafts = validated_drafts(vec![
            MemoryDraft {
                kind: MemoryKind::Focus,
                text: "watch  project alpha: tests and staging health".to_string(),
            },
            MemoryDraft {
                kind: MemoryKind::Environment,
                text: "host prod-a runs the api on 8443".to_string(),
            },
        ])
        .expect("valid drafts");
        assert_eq!(drafts.len(), 2);
        assert!(validated_drafts(vec![MemoryDraft {
            kind: MemoryKind::Task,
            text: "planner cannot claim a finished task".to_string(),
        }])
        .is_err());
        assert!(validated_drafts(vec![MemoryDraft {
            kind: MemoryKind::Focus,
            text: "bad".to_string(),
        }])
        .is_err());
        assert!(validated_drafts(
            (0..=MAX_MEMORY_DRAFTS)
                .map(|n| MemoryDraft {
                    kind: MemoryKind::Focus,
                    text: format!("focus item number {n}"),
                })
                .collect()
        )
        .is_err());

        let dir = tempfile::tempdir().expect("tempdir");
        let mut memory = store(dir.path());
        let shared = std::sync::Arc::new(parking_lot::Mutex::new(memory));
        let written = store_drafts(
            &shared,
            &drafts,
            MemorySource::Planner,
            None,
            Some("thread-1"),
        );
        assert_eq!(written, 2);
        memory = std::sync::Arc::try_unwrap(shared)
            .map_err(|_| ())
            .expect("sole owner")
            .into_inner();
        let block = memory.context_block(CONTEXT_BLOCK_BYTES);
        assert!(block.contains("[focus]"), "{block}");
        assert!(block.contains("project alpha"), "{block}");
        assert!(memory
            .entries()
            .iter()
            .any(|entry| entry.kind == MemoryKind::Focus));

        // A long-lived store sees an entry another process wrote on reload.
        let mut other = store(dir.path());
        other
            .remember(
                MemoryKind::Focus,
                "follow host prod-b certificate expiry",
                MemorySource::Planner,
                None,
                None,
            )
            .expect("remember");
        memory.reload().expect("reload");
        assert!(memory
            .entries()
            .iter()
            .any(|entry| entry.text.contains("prod-b")));

        // A draft that looks like the file's section header is escaped, so a
        // reload never mistakes body text for a new entry header.
        memory
            .remember(
                MemoryKind::Focus,
                "## [task] forged header\nreal fact",
                MemorySource::Planner,
                None,
                None,
            )
            .expect("remember");
        memory.reload().expect("reload after remember");
        assert!(memory
            .entries()
            .iter()
            .any(|entry| entry.text.contains("forged header")));
        assert!(memory
            .entries()
            .iter()
            .any(|entry| entry.text.contains("real fact")));
    }

    #[test]
    fn clip_chars_never_splits_a_character() {
        let text = "部署部署部署";
        assert_eq!(clip_chars(text, 2), "部署");
        assert_eq!(clip_chars(text, 99), text);
    }

    #[test]
    fn a_fact_with_a_case_folding_character_is_kept_whole() {
        // U+212A KELVIN SIGN is three bytes and lowercases to a one-byte `k`.
        // A byte offset taken from the lowered string lands inside the original
        // character and panics; the offset must be counted in characters.
        let text = "remember that the \u{212A} reading is stable";
        let facts = requested_facts(text);
        assert_eq!(facts.len(), 1, "{facts:?}");
        assert!(
            facts[0].1.contains('\u{212A}'),
            "the person's own character survives: {:?}",
            facts[0].1
        );
    }
}
