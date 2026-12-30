use crate::now_secs;

use super::types::*;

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

impl SupervisorMemory {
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
}
