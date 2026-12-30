use std::io::Write;
use std::path::{Path, PathBuf};

use aish_security::secret::{redact_secrets, SecretScanner};

use super::scan::{clip_chars, normalize_fact, one_line, query_terms, score_entry};
use super::types::*;
use crate::now_secs;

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

/// The lock sidecar for a memory file.
pub(crate) fn lock_path(path: &Path) -> PathBuf {
    path.with_file_name(LOCK_FILE)
}

/// An exclusive advisory lock, released when dropped.
pub(crate) struct FileLock {
    file: std::fs::File,
}

impl FileLock {
    pub(crate) fn acquire(path: &Path) -> Result<Self, String> {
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
