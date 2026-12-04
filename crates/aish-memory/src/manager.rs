use crate::models::{MemoryEntry, MemorySource};
use aish_core::{AishError, MemoryCategory, MemoryScope};
use chrono::{DateTime, Utc};
use std::io::Write;
use std::path::{Path, PathBuf};

const HEADER: &str = "# Memory\n";

/// Memory manager backed by a single MEMORY.md file.
///
/// The same file is opened by more than one process at a time — the shell, the
/// supervisor daemon and every `--exec` worker share a config directory — so
/// every write re-reads the file under an advisory lock and applies this
/// process's change to that fresh copy rather than flushing a stale snapshot
/// over it. [`Self::with_file_lock`] is the single place that ordering lives;
/// `entries` is only a cache of the last read, used to answer `list`/`recall`
/// without taking the lock.
pub struct MemoryManager {
    memory_file: PathBuf,
    entries: Vec<MemoryEntry>,
    next_id: i64,
}

impl MemoryManager {
    /// Create or open a memory file.
    pub fn new(memory_file: PathBuf) -> aish_core::Result<Self> {
        if !memory_file.exists() {
            // Create parent directories and the file with just the header
            if let Some(parent) = memory_file.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    AishError::Memory(format!("cannot create directory {:?}: {}", parent, e))
                })?;
            }
            // Two processes may race to create the same file. The existence
            // check above is not atomic, and `create_private` truncates: a
            // second creator that lands after the first has stored something
            // would wipe it back to the header. Re-check under the lock.
            let _lock = FileLock::acquire(&lock_path(&memory_file)).map_err(AishError::Memory)?;
            if !memory_file.exists() {
                let mut f = create_private(&memory_file)
                    .map_err(|e| AishError::Memory(format!("cannot create memory file: {}", e)))?;
                f.write_all(HEADER.as_bytes())
                    .map_err(|e| AishError::Memory(format!("cannot write memory header: {}", e)))?;
                return Ok(Self {
                    memory_file,
                    entries: Vec::new(),
                    next_id: 1,
                });
            }
        }

        let entries = parse_file(&memory_file)?;
        let next_id = entries.iter().map(|e| e.id).max().unwrap_or(0) + 1;
        // The file is user-editable and older builds created it with the
        // process umask (0644 on a typical host). Everything in it is what the
        // person asked the shell to remember — keys included, until the
        // redactor sees them — so the mode is tightened on open, not only when
        // this process writes it.
        restrict_mode(&memory_file);

        Ok(Self {
            memory_file,
            entries,
            next_id,
        })
    }

    /// The default memory file: `MEMORY.md` inside the aish config directory.
    ///
    /// Resolved through [`aish_config::ConfigLoader::config_dir`] rather than
    /// `dirs::config_dir()` directly: that is the one function every other file
    /// beside the config resolves through, and it is the only one that honours
    /// `AISH_CONFIG_DIR`. Resolving `dirs::config_dir()/aish` here split a
    /// single profile into two directories — the config and the supervisor's
    /// memory followed `AISH_CONFIG_DIR`, while long-term memory silently stayed
    /// in `$XDG_CONFIG_HOME`, so an isolated deployment wrote its facts into the
    /// real user profile.
    pub fn default_path() -> PathBuf {
        aish_config::ConfigLoader::config_dir().join("MEMORY.md")
    }

    /// Store a new memory entry. Returns the assigned ID.
    /// If an entry with the same content and category already exists, returns
    /// the existing ID without creating a duplicate.
    pub fn store(
        &mut self,
        content: &str,
        category: MemoryCategory,
        source: &str,
        importance: f64,
    ) -> aish_core::Result<i64> {
        self.store_with_provenance(
            content,
            category,
            MemoryScope::User,
            MemorySource {
                label: source.to_string(),
                session_uuid: None,
                host: None,
            },
            importance,
            None,
        )
    }

    /// Store a new memory entry with full provenance metadata. Returns the
    /// assigned ID. If an entry with the same content and category already
    /// exists, returns the existing ID without creating a duplicate.
    ///
    /// `ttl_seconds` controls the optional expiry: `None` means no expiry,
    /// `Some(secs)` sets `expires_at` to now + secs.
    pub fn store_with_provenance(
        &mut self,
        content: &str,
        category: MemoryCategory,
        scope: MemoryScope,
        source: MemorySource,
        importance: f64,
        ttl_seconds: Option<u64>,
    ) -> aish_core::Result<i64> {
        let content_trimmed = content.trim();

        let content_lower = content_trimmed.to_lowercase();
        let expires_for = |now: DateTime<Utc>| {
            ttl_seconds.and_then(|secs| {
                let secs = i64::try_from(secs).ok()?;
                now.checked_add_signed(chrono::Duration::seconds(secs))
                    .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
            })
        };

        // The duplicate check runs on the merged view, not on this process's
        // cached entries: another process sharing the file may already hold
        // the same fact, and deduplicating only against a stale snapshot is
        // how the same fact ends up in the file twice.
        self.with_file_lock(|entries, next_id| {
            // Duplicate detection: same content (case-insensitive) + same
            // category. Scope and source host narrow the match (issue #645): a
            // User-scoped fact and a Host-scoped fact with identical text are
            // different records, and so are the same text stored from two
            // different machines. A None source host (legacy entries, the
            // `store()` helper) matches any host so pre-#645 files keep
            // deduplicating.
            // Exact host match wins over the wildcard fallback: if the file
            // holds both a hostless (legacy) entry and an entry for this host,
            // a store from this host must update its own entry, not the
            // hostless one (CodeRabbit review on #660).
            let base_match = |e: &MemoryEntry| {
                e.category == category
                    && e.scope == scope
                    && e.content.to_lowercase() == content_lower
            };
            let found = entries
                .iter()
                .position(|e| base_match(e) && e.source_host == source.host)
                .or_else(|| {
                    entries.iter().position(|e| {
                        base_match(e) && (e.source_host.is_none() || source.host.is_none())
                    })
                });
            if let Some(idx) = found {
                // The confirmed TTL of THIS store wins: a later re-store (e.g.
                // the user confirms `permanent`) must refresh the existing
                // entry's expiry instead of silently keeping the old one.
                entries[idx].expires_at = expires_for(Utc::now());
                return (entries[idx].id, true);
            }

            let now = Utc::now();
            let now_str = now.format("%Y-%m-%d").to_string();
            let id = *next_id;
            *next_id += 1;
            entries.push(MemoryEntry {
                id,
                source: source.label,
                source_session_uuid: source.session_uuid,
                source_host: source.host,
                category,
                scope,
                content: content_trimmed.to_string(),
                importance,
                tags: String::new(),
                created_at: Some(now_str.clone()),
                last_verified_at: Some(now.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
                expires_at: expires_for(now),
                last_accessed_at: Some(now_str),
                access_count: 0,
            });
            (id, true)
        })
    }

    /// Recall memories matching a query, sorted by relevance.
    ///
    /// Relevance = (number of matching query words) * importance.
    /// Access stats are updated for matched entries.
    pub fn recall(&mut self, query: &str, limit: usize) -> Vec<&MemoryEntry> {
        let query_words: Vec<String> = query.split_whitespace().map(|w| w.to_lowercase()).collect();

        if query_words.is_empty() {
            // Return active entries sorted by importance when query is empty
            let mut indices: Vec<usize> = (0..self.entries.len())
                .filter(|&i| !Self::is_expired(&self.entries[i]))
                .collect();
            indices.sort_by(|a, b| {
                self.entries[*b]
                    .importance
                    .partial_cmp(&self.entries[*a].importance)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            return indices
                .into_iter()
                .take(limit)
                .map(|i| &self.entries[i])
                .collect();
        }

        // Refresh the cache from the file (so a fact another process stored a
        // moment ago is searchable) and bump the access tallies on that fresh
        // copy. Nothing is written back: the tallies live only in memory — the
        // file format has no field for them — so a write would rewrite the file
        // byte for byte and only churn its mtime for every other reader.
        let _ = self.with_file_lock(|entries, _next_id| {
            let now = Utc::now().format("%Y-%m-%d").to_string();
            for entry in entries.iter_mut() {
                if Self::is_expired(entry) {
                    continue;
                }
                let content_lower = entry.content.to_lowercase();
                if query_words
                    .iter()
                    .any(|w| content_lower.contains(w.as_str()))
                {
                    entry.access_count += 1;
                    entry.last_accessed_at = Some(now.clone());
                }
            }
            ((), false)
        });

        // Compute relevance scores
        let mut scored: Vec<(usize, f64)> = Vec::new();
        for (idx, entry) in self.entries.iter().enumerate() {
            if Self::is_expired(entry) {
                continue;
            }
            let content_lower = entry.content.to_lowercase();
            let match_count = query_words
                .iter()
                .filter(|w| content_lower.contains(w.as_str()))
                .count() as f64;
            if match_count > 0.0 {
                let score = match_count * entry.importance;
                scored.push((idx, score));
            }
        }

        // Sort by score descending, then by importance as tie-breaker
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    self.entries[b.0]
                        .importance
                        .partial_cmp(&self.entries[a.0].importance)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });

        scored
            .into_iter()
            .take(limit)
            .map(|(idx, _)| &self.entries[idx])
            .collect()
    }

    /// Remove a memory entry by ID. Returns true if found and removed.
    pub fn remove(&mut self, id: i64) -> aish_core::Result<bool> {
        self.with_file_lock(|entries, _next_id| {
            let before = entries.len();
            entries.retain(|e| e.id != id);
            let removed = entries.len() < before;
            (removed, removed)
        })
    }

    /// List all stored memory entries.
    pub fn list(&self) -> &[MemoryEntry] {
        &self.entries
    }

    /// Re-verify a memory entry by ID: updates `last_verified_at` to today.
    /// If `new_ttl_seconds` is provided, resets `expires_at` to now + ttl.
    /// If `new_ttl_seconds` is None, clears `expires_at` (makes the entry non-expiring).
    /// Returns true if the entry was found and updated.
    pub fn verify(&mut self, id: i64, new_ttl_seconds: Option<u64>) -> aish_core::Result<bool> {
        self.with_file_lock(|entries, _next_id| {
            let now = Utc::now();
            let Some(entry) = entries.iter_mut().find(|e| e.id == id) else {
                return (false, false);
            };
            entry.last_verified_at = Some(now.format("%Y-%m-%dT%H:%M:%SZ").to_string());
            entry.expires_at = match new_ttl_seconds {
                Some(secs) => i64::try_from(secs)
                    .ok()
                    .and_then(|s| now.checked_add_signed(chrono::Duration::seconds(s)))
                    .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
                // Clear expiry — the entry becomes non-expiring.
                None => None,
            };
            (true, true)
        })
    }
    /// Return IDs of all expired entries (expires_at < now).
    pub fn expired_entry_ids(&self) -> Vec<i64> {
        let now = Utc::now();
        self.entries
            .iter()
            .filter(|e| Self::is_expired_inner(e, &now))
            .map(|e| e.id)
            .collect()
    }

    /// Check whether a single entry is expired.
    pub fn is_expired(entry: &MemoryEntry) -> bool {
        Self::is_expired_inner(entry, &Utc::now())
    }

    /// Return IDs of entries that expire within `days` from now (not yet
    /// expired). Used to nudge the user to review/renew before facts vanish.
    pub fn expiring_soon_ids(&self, days: i64) -> Vec<i64> {
        let now = Utc::now();
        let horizon = now + chrono::Duration::days(days);
        self.entries
            .iter()
            .filter(|e| {
                !Self::is_expired_inner(e, &now)
                    && e.expires_at
                        .as_deref()
                        .and_then(|exp| {
                            DateTime::parse_from_rfc3339(exp)
                                .map(|dt| dt.with_timezone(&Utc) <= horizon)
                                .ok()
                                .or_else(|| {
                                    chrono::NaiveDate::parse_from_str(exp, "%Y-%m-%d")
                                        .map(|d| {
                                            d.and_hms_opt(0, 0, 0).unwrap_or_default().and_utc()
                                                <= horizon
                                        })
                                        .ok()
                                })
                        })
                        .unwrap_or(false)
            })
            .map(|e| e.id)
            .collect()
    }

    fn is_expired_inner(entry: &MemoryEntry, now: &DateTime<Utc>) -> bool {
        let Some(exp) = &entry.expires_at else {
            return false;
        };
        // Try RFC3339 first, fall back to date-only (%Y-%m-%d)
        if let Ok(dt) = DateTime::parse_from_rfc3339(exp) {
            return dt.with_timezone(&Utc) < *now;
        }
        if let Ok(date) = chrono::NaiveDate::parse_from_str(exp, "%Y-%m-%d") {
            let expiry = date.and_hms_opt(23, 59, 59).unwrap_or_default().and_utc();
            return expiry < *now;
        }
        false
    }

    /// Generate a system prompt section describing the memory system.
    /// This should be appended to the LLM system prompt when memory is enabled.
    pub fn get_system_prompt_section(&self) -> String {
        format!(
            "## Memory System\n\
             You have persistent long-term memory stored in MEMORY.md.\n\
             1. Before relying on prior preferences, environment details, or project decisions, use the memory tool with action search.\n\
             2. When the user shares an important durable fact, use the memory tool with action store.\n\
             3. Keep stored memories short, factual, and reusable. Avoid saving transient chatter.\n\
             4. Expired memories are not injected; use /memory to review and renew them.\n\
             5. The memory file lives in {}.\n\
             6. CRITICAL: a fact is stored ONLY when the memory tool returns a\n\
             result containing an entry id. NEVER tell the user something is\n\
             recorded/remembered without having actually called the tool in\n\
             THIS turn and seeing its result. Restating an earlier successful\n\
             store does not store anything new: if the user asks to remember\n\
             new or changed content, you must call the tool again.\n",
            self.memory_file.display()
        )
    }

    /// Get the full memory file content for session context injection.
    /// Expired entries are excluded; a summary of expired entries is appended
    /// so the user is prompted to review them.
    /// Returns an empty string if no active entries exist.
    pub fn get_session_context(&self) -> String {
        let active: Vec<&MemoryEntry> = self
            .entries
            .iter()
            .filter(|e| !Self::is_expired(e))
            .collect();
        let expired: Vec<&MemoryEntry> = self
            .entries
            .iter()
            .filter(|e| Self::is_expired(e))
            .collect();

        if active.is_empty() && expired.is_empty() {
            return String::new();
        }

        let mut out = String::from(HEADER);
        for entry in &active {
            let category = format_category(&entry.category);
            out.push_str(&format!(
                "\n## [{}] [{}] [{}]\n{}\n",
                entry.id,
                category,
                format_scope(&entry.scope),
                entry.content,
            ));
        }
        if !expired.is_empty() {
            out.push_str(&format!(
                "\n## Expired Memories ({} — use /memory to review)\n",
                expired.len()
            ));
            for entry in &expired {
                let category = format_category(&entry.category);
                out.push_str(&format!(
                    "  #{} [{}] {} (expired: {})\n",
                    entry.id,
                    category,
                    entry.content,
                    entry.expires_at.as_deref().unwrap_or("?"),
                ));
            }
        }
        out
    }

    /// Render the entry list in the MEMORY.md format.
    ///
    /// New format (v2) uses `> key: value` metadata lines under the header:
    /// ```text
    /// ## [id] [Category]
    /// > scope: user
    /// > source: auto
    /// > source_session: <uuid>
    /// > source_host: <host>
    /// > created: 2026-01-01
    /// > verified: 2026-01-01
    /// > expires: 2026-08-01
    /// > importance: 0.8
    /// <content>
    /// ```
    /// Old format (`## [id] [Category] Source: src | date`) is still readable
    /// by the parser for backward compatibility.
    fn render(entries: &[MemoryEntry]) -> String {
        let estimated_size = HEADER.len() + entries.len() * 200;
        let mut out = String::with_capacity(estimated_size);
        out.push_str(HEADER);

        for entry in entries {
            let category = format_category(&entry.category);
            out.push_str(&format!("\n## [{}] [{}]\n", entry.id, category));
            out.push_str(&format!("> scope: {}\n", format_scope(&entry.scope)));
            out.push_str(&format!("> source: {}\n", entry.source));
            if let Some(uuid) = &entry.source_session_uuid {
                out.push_str(&format!("> source_session: {}\n", uuid));
            }
            if let Some(host) = &entry.source_host {
                out.push_str(&format!("> source_host: {}\n", host));
            }
            if let Some(date) = &entry.created_at {
                out.push_str(&format!("> created: {}\n", date));
            }
            if let Some(date) = &entry.last_verified_at {
                out.push_str(&format!("> verified: {}\n", date));
            }
            if let Some(exp) = &entry.expires_at {
                out.push_str(&format!("> expires: {}\n", exp));
            }
            out.push_str(&format!("> importance: {}\n", entry.importance));
            // Blank line terminates the metadata block so content that starts
            // with `> ` is not parsed as metadata on reload.
            out.push('\n');
            out.push_str(&format!("{}\n", entry.content));
        }
        out
    }

    /// Apply `change` to the current on-disk entry list under the file lock,
    /// write the result back, and refresh the in-memory cache from it.
    ///
    /// This is the one write path, and it is what makes several processes on
    /// one config directory safe: the in-memory list is a snapshot from
    /// whenever this process last read or wrote, so flushing it wholesale
    /// would silently drop every fact another process stored since — the
    /// classic lost update.
    ///
    /// The merge rule is "the file wins", and it is deliberately that blunt:
    /// because every mutation is applied to the freshly-read file (never to
    /// the cached vector) and written back in the same locked step, the cache
    /// only ever holds a copy of what this process last saw in the file. A
    /// stale copy can therefore add nothing that the file is missing, while
    /// trusting it could reintroduce an entry another process deleted —
    /// resurrection needs no tombstone when the deleted state is the only one
    /// ever read back. It also fixes duplicate detection across processes for
    /// free: `change` searches the merged view, so a fact another process
    /// already stored is refreshed instead of stored twice.
    ///
    /// The id counter is raised to one past the highest id in the file before
    /// `change` runs, so an allocation made from a stale counter cannot
    /// collide with an id another process has already handed out.
    ///
    /// `change` returns its own result plus whether it modified the list; an
    /// unchanged list is not rewritten, so `recall` and a `remove` of an id
    /// another process already deleted only refresh the cache instead of
    /// churning the file and bumping its mtime for every other reader.
    fn with_file_lock<T>(
        &mut self,
        change: impl FnOnce(&mut Vec<MemoryEntry>, &mut i64) -> (T, bool),
    ) -> aish_core::Result<T> {
        let _lock = FileLock::acquire(&lock_path(&self.memory_file)).map_err(AishError::Memory)?;

        let mut entries = if self.memory_file.exists() {
            parse_file(&self.memory_file)?
        } else {
            Vec::new()
        };
        // Access counters are the one thing the file format does not carry
        // (`render` writes no field for them, and `parse_file` starts at zero),
        // so they live only in this process. Carry the tallies over by id, or
        // every recall would report a first-ever hit.
        for entry in entries.iter_mut() {
            if let Some(cached) = self.entries.iter().find(|c| c.id == entry.id) {
                entry.access_count = cached.access_count;
                entry.last_accessed_at = cached.last_accessed_at.clone();
            }
        }
        let mut next_id = self.next_id.max(
            entries
                .iter()
                .map(|e| e.id)
                .max()
                .unwrap_or(0)
                .saturating_add(1),
        );

        let (result, changed) = change(&mut entries, &mut next_id);

        self.next_id = next_id;
        if changed {
            self.write_entries(&Self::render(&entries))?;
        }
        self.entries = entries;
        Ok(result)
    }

    /// Replace the memory file atomically with already-rendered contents.
    fn write_entries(&self, contents: &str) -> aish_core::Result<()> {
        // Temp file in the same directory, then `rename`: a crash mid-write
        // leaves the previous file intact instead of a truncated one, and the
        // temp file is created 0600 so the content is never world-readable even
        // for the moment before the rename.
        let parent = self
            .memory_file
            .parent()
            .ok_or_else(|| AishError::Memory("memory path has no directory".to_string()))?;
        let temp = parent.join(format!(
            ".{}.tmp.{}",
            self.memory_file
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("MEMORY.md"),
            std::process::id()
        ));
        {
            let mut file = create_private(&temp)
                .map_err(|e| AishError::Memory(format!("failed to create memory file: {}", e)))?;
            file.write_all(contents.as_bytes())
                .map_err(|e| AishError::Memory(format!("failed to write memory file: {}", e)))?;
            file.sync_all()
                .map_err(|e| AishError::Memory(format!("failed to flush memory file: {}", e)))?;
        }
        std::fs::rename(&temp, &self.memory_file).map_err(|e| {
            let _ = std::fs::remove_file(&temp);
            AishError::Memory(format!("failed to replace memory file: {}", e))
        })?;
        restrict_mode(&self.memory_file);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Private file handling
// ---------------------------------------------------------------------------

/// Create `path` owner-only, before any byte of content lands in it.
///
/// `File::create` would leave the mode to the process umask, and `MEMORY.md`
/// is created empty and then filled on the next write; a window where the
/// file is world-readable is a window in which a credential someone asked to
/// remember is readable by every account on the host.
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

/// The lock sidecar for a memory file: `MEMORY.md` → `MEMORY.lock`.
///
/// A sidecar rather than the memory file itself: a write replaces the file by
/// `rename`, and a lock taken on the replaced inode would stop protecting
/// anything the moment the rename landed — the next writer would lock a fresh
/// inode while the old holder still believed it held the file.
fn lock_path(path: &Path) -> PathBuf {
    let stem = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("MEMORY");
    path.with_file_name(format!("{stem}.lock"))
}

/// An exclusive advisory lock, released when dropped.
///
/// Advisory (as opposed to an `O_EXCL` marker file) so a crashed process
/// cannot wedge every later writer behind a stale lock: the kernel releases it
/// with the last descriptor.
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

/// Tighten an existing file to owner-only.
///
/// Best effort: a filesystem that refuses the chmod still lets the shell run,
/// and the memory manager's job is to remember facts rather than to fail the
/// session over a permission bit.
fn restrict_mode(path: &Path) {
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
        tracing::warn!(path = %path.display(), %error, "cannot tighten memory file mode");
    }
}

// ---------------------------------------------------------------------------
// File format parsing
// ---------------------------------------------------------------------------

/// Parse an existing MEMORY.md file into a list of entries.
///
/// Supports two formats:
/// - **v2**: `## [id] [Category]` header followed by `> key: value` metadata
///   lines, then the content body.
/// - **v1 (legacy)**: `## [id] [Category] Source: src | date` single-line
///   header, followed by the content body.
fn parse_file(path: &Path) -> aish_core::Result<Vec<MemoryEntry>> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| AishError::Memory(format!("cannot read memory file {:?}: {}", path, e)))?;

    let mut entries = Vec::new();
    let mut current_body: Vec<String> = Vec::new();
    let mut current_meta: Option<ParsedMeta> = None;
    // Once content lines start after the metadata block, subsequent `> ` lines
    // belong to the content body (e.g. markdown blockquotes), not metadata.
    let mut in_content = false;

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("## [") {
            match parse_header(rest) {
                Some(meta) => {
                    // Flush previous entry
                    if let Some(previous) = current_meta.take() {
                        let body = current_body.join("\n").trim().to_string();
                        entries.push(build_entry(previous, body));
                        current_body.clear();
                    }
                    current_meta = Some(meta);
                    in_content = false;
                }
                // A `## [` line that is not one of our headers is the entry's
                // own markdown (a fact quoting a document heading, say). It
                // belongs to the body it appears in; treating it as a boundary
                // would clear the active entry and drop everything after it on
                // the next write. Before the first entry there is nothing to
                // attach it to, and it stays ignored as before.
                None => {
                    if current_meta.is_some() {
                        in_content = true;
                        current_body.push(line.to_string());
                    }
                }
            }
        } else if !in_content && line.starts_with("> ") {
            // v2 metadata line — attach to current meta if present
            if let Some(meta) = current_meta.as_mut() {
                let kv = &line[2..];
                if let Some((key, value)) = kv.split_once(':') {
                    let value = value.trim().to_string();
                    match key.trim() {
                        "scope" => meta.scope = parse_scope(&value),
                        "source" => meta.source = value,
                        "source_session" => meta.source_session_uuid = Some(value),
                        "source_host" => meta.source_host = Some(value),
                        "created" => meta.created_at = Some(value),
                        "verified" => meta.last_verified_at = Some(value),
                        "expires" => meta.expires_at = Some(value),
                        "importance" => meta.importance = value.parse().unwrap_or(1.0),
                        _ => {}
                    }
                }
            }
        } else if !in_content && line.is_empty() && current_meta.is_some() {
            // Blank line terminates the metadata block; subsequent lines
            // (including `> `-prefixed content) belong to the content body.
            in_content = true;
        } else if current_meta.is_some() {
            in_content = true;
            current_body.push(line.to_string());
        }
    }

    // Flush last entry
    if let Some(meta) = current_meta.take() {
        let body = current_body.join("\n").trim().to_string();
        entries.push(build_entry(meta, body));
    }

    Ok(entries)
}

struct ParsedMeta {
    id: i64,
    category: MemoryCategory,
    scope: MemoryScope,
    source: String,
    source_session_uuid: Option<String>,
    source_host: Option<String>,
    created_at: Option<String>,
    last_verified_at: Option<String>,
    expires_at: Option<String>,
    importance: f64,
}

/// Parse a header line after the leading `## [` has been stripped.
///
/// v2 format: `id] [Category]`
/// v1 format: `id] [Category] Source: source | date`
fn parse_header(rest: &str) -> Option<ParsedMeta> {
    // Find `]` to get the id
    let bracket_pos = rest.find(']')?;
    let id: i64 = rest[..bracket_pos].trim().parse().ok()?;
    let rest = &rest[bracket_pos + 1..];

    // Find `[Category]`
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('[')?;
    let bracket2 = rest.find(']')?;
    let category_str = &rest[..bracket2];
    let category = parse_category(category_str)?;
    let rest = &rest[bracket2 + 1..].trim_start();

    // v2 format: nothing after [Category] — metadata comes via `> ` lines
    if rest.is_empty() {
        return Some(ParsedMeta {
            id,
            category,
            scope: MemoryScope::User,
            source: String::new(),
            source_session_uuid: None,
            source_host: None,
            created_at: None,
            last_verified_at: None,
            expires_at: None,
            importance: 1.0,
        });
    }

    // v1 legacy format: `Source: source | date`
    let rest = rest
        .strip_prefix("Source:")
        .map(|r| r.trim_start())
        .unwrap_or("");
    let mut parts = rest.splitn(2, '|');
    let source = parts.next().unwrap_or("").trim().to_string();
    let date = parts.next().map(|d| d.trim().to_string());

    Some(ParsedMeta {
        id,
        category,
        scope: MemoryScope::User,
        source,
        source_session_uuid: None,
        source_host: None,
        created_at: date,
        last_verified_at: None,
        expires_at: None,
        importance: 1.0,
    })
}

fn build_entry(meta: ParsedMeta, content: String) -> MemoryEntry {
    let created = meta
        .created_at
        .clone()
        .unwrap_or_else(|| Utc::now().format("%Y-%m-%d").to_string());
    MemoryEntry {
        id: meta.id,
        source: meta.source,
        source_session_uuid: meta.source_session_uuid,
        source_host: meta.source_host,
        category: meta.category,
        scope: meta.scope,
        content,
        importance: meta.importance,
        tags: String::new(),
        created_at: Some(created),
        last_verified_at: meta.last_verified_at,
        expires_at: meta.expires_at,
        last_accessed_at: None,
        access_count: 0,
    }
}

fn format_category(cat: &MemoryCategory) -> &'static str {
    match cat {
        MemoryCategory::Preference => "Preference",
        MemoryCategory::Environment => "Environment",
        MemoryCategory::Solution => "Solution",
        MemoryCategory::Pattern => "Pattern",
        MemoryCategory::Other => "Other",
    }
}

fn parse_category(s: &str) -> Option<MemoryCategory> {
    match s.trim() {
        "Preference" => Some(MemoryCategory::Preference),
        "Environment" => Some(MemoryCategory::Environment),
        "Solution" => Some(MemoryCategory::Solution),
        "Pattern" => Some(MemoryCategory::Pattern),
        "Other" => Some(MemoryCategory::Other),
        _ => None,
    }
}

fn format_scope(scope: &MemoryScope) -> &'static str {
    match scope {
        MemoryScope::User => "user",
        MemoryScope::Host => "host",
        MemoryScope::Project => "project",
    }
}

fn parse_scope(s: &str) -> MemoryScope {
    match s.trim() {
        "host" => MemoryScope::Host,
        "project" => MemoryScope::Project,
        _ => MemoryScope::User,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_roundtrip() {
        let dir = std::env::temp_dir().join("aish_memory_test_roundtrip");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path.clone()).unwrap();

        let id1 = mgr
            .store(
                "I prefer dark theme",
                MemoryCategory::Preference,
                "auto",
                1.0,
            )
            .unwrap();
        let id2 = mgr
            .store(
                "db port is 5432",
                MemoryCategory::Environment,
                "manual",
                0.8,
            )
            .unwrap();

        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        assert_eq!(mgr.list().len(), 2);

        // Reload from disk
        let mgr2 = MemoryManager::new(path.clone()).unwrap();
        assert_eq!(mgr2.list().len(), 2);
        assert_eq!(mgr2.list()[0].content, "I prefer dark theme");
        assert_eq!(mgr2.list()[1].content, "db port is 5432");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_recall() {
        let dir = std::env::temp_dir().join("aish_memory_test_recall");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path).unwrap();
        mgr.store(
            "dark theme preference",
            MemoryCategory::Preference,
            "auto",
            1.0,
        )
        .unwrap();
        mgr.store(
            "database port 5432",
            MemoryCategory::Environment,
            "manual",
            0.8,
        )
        .unwrap();
        mgr.store(
            "use rust for systems code",
            MemoryCategory::Pattern,
            "auto",
            0.6,
        )
        .unwrap();

        let results = mgr.recall("dark theme", 10);
        assert_eq!(results.len(), 1);
        assert!(results[0].content.contains("dark theme"));

        let results = mgr.recall("port", 10);
        assert_eq!(results.len(), 1);
        assert!(results[0].content.contains("port 5432"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove() {
        let dir = std::env::temp_dir().join("aish_memory_test_remove");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path).unwrap();
        mgr.store("entry one", MemoryCategory::Other, "test", 1.0)
            .unwrap();
        let id = mgr
            .store("entry two", MemoryCategory::Other, "test", 1.0)
            .unwrap();
        assert_eq!(mgr.list().len(), 2);

        let removed = mgr.remove(id).unwrap();
        assert!(removed);
        assert_eq!(mgr.list().len(), 1);
        assert_eq!(mgr.list()[0].content, "entry one");

        // Removing non-existent returns false
        let removed = mgr.remove(999).unwrap();
        assert!(!removed);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_header() {
        // v1 legacy format
        let meta = parse_header("1] [Preference] Source: auto | 2024-01-01").unwrap();
        assert_eq!(meta.id, 1);
        assert_eq!(meta.source, "auto");
        assert_eq!(meta.created_at.as_deref(), Some("2024-01-01"));
        assert_eq!(meta.scope, MemoryScope::User);

        // v2 format — metadata comes via `> ` lines, not the header
        let meta = parse_header("2] [Environment]").unwrap();
        assert_eq!(meta.id, 2);
        assert_eq!(meta.source, "");
        assert!(meta.created_at.is_none());
    }

    /// Issue #645: deduplication must not merge entries that differ in scope
    /// or source host. Helper mirroring the issue's store call.
    fn store_on(
        mgr: &mut MemoryManager,
        content: &str,
        scope: MemoryScope,
        host: Option<&str>,
    ) -> aish_core::Result<i64> {
        mgr.store_with_provenance(
            content,
            MemoryCategory::Environment,
            scope,
            MemorySource {
                label: "synthetic-acceptance-fixture".to_string(),
                session_uuid: Some("fixture-session".to_string()),
                host: host.map(String::from),
            },
            1.0,
            Some(3600),
        )
    }

    #[test]
    fn dedup_keeps_entries_from_different_hosts() {
        // Issue #645 matrix row 1 + 2: same content/category/scope stored
        // from two machines must stay two records, in either write order.
        for (first, second) in [
            (Some("fixture-host-a"), Some("fixture-host-b")),
            (Some("fixture-host-b"), Some("fixture-host-a")),
        ] {
            let dir = std::env::temp_dir().join("aish_memory_test_645_host");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("MEMORY.md");

            let mut mgr = MemoryManager::new(path.clone()).unwrap();
            let id1 = store_on(
                &mut mgr,
                "probe_service port=8080",
                MemoryScope::Host,
                first,
            )
            .unwrap();
            let id2 = store_on(
                &mut mgr,
                "probe_service port=8080",
                MemoryScope::Host,
                second,
            )
            .unwrap();
            assert_ne!(id1, id2, "different hosts must not merge");

            // Reload: both records survive with their own provenance.
            let mgr2 = MemoryManager::new(path).unwrap();
            let entries = mgr2.list();
            assert_eq!(entries.len(), 2);
            let hosts: Vec<_> = entries
                .iter()
                .filter_map(|e| e.source_host.as_deref())
                .collect();
            assert!(hosts.contains(&first.unwrap()));
            assert!(hosts.contains(&second.unwrap()));

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn dedup_keeps_entries_that_differ_only_in_scope() {
        // Issue #645 matrix row 3: same host, same everything except scope.
        let dir = std::env::temp_dir().join("aish_memory_test_645_scope");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path.clone()).unwrap();
        let id1 = store_on(
            &mut mgr,
            "probe_service port=8084",
            MemoryScope::User,
            Some("fixture-host-a"),
        )
        .unwrap();
        let id2 = store_on(
            &mut mgr,
            "probe_service port=8084",
            MemoryScope::Host,
            Some("fixture-host-a"),
        )
        .unwrap();
        assert_ne!(id1, id2, "User and Host scope must not merge");

        let mgr2 = MemoryManager::new(path).unwrap();
        let entries = mgr2.list();
        assert_eq!(entries.len(), 2);
        let scopes: Vec<_> = entries.iter().map(|e| e.scope.clone()).collect();
        assert!(scopes.contains(&MemoryScope::User));
        assert!(scopes.contains(&MemoryScope::Host));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dedup_still_merges_same_host_same_scope_same_content() {
        // Issue #645 control row: reasonable dedup keeps working.
        let dir = std::env::temp_dir().join("aish_memory_test_645_control");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path).unwrap();
        let id1 = store_on(
            &mut mgr,
            "probe_service port=8080",
            MemoryScope::Host,
            Some("fixture-host-a"),
        )
        .unwrap();
        let id2 = store_on(
            &mut mgr,
            "probe_service port=8080",
            MemoryScope::Host,
            Some("fixture-host-a"),
        )
        .unwrap();
        assert_eq!(id1, id2);
        assert_eq!(mgr.list().len(), 1);
    }

    #[test]
    fn dedup_prefers_exact_host_match_over_hostless_entry() {
        // CodeRabbit review on #660: when the file holds both a hostless
        // (legacy) entry and an entry for this host, a store from this host
        // must update its own entry — the hostless match must not win by
        // iteration order and strand the host entry with a stale TTL.
        // The coexistence cannot be produced through the public API (a
        // hostless store merges into an existing identical entry), so the
        // fixture is written to disk directly.
        let dir = std::env::temp_dir().join("aish_memory_test_645_exact_host");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");
        std::fs::write(
            &path,
            "# Memory\n\n\
             ## [1] [Environment]\n\
             > scope: user\n\
             > source: auto\n\
             > created: 2026-01-01\n\
             > importance: 1.0\n\
             \n\
             shared fact\n\
             \n\
             ## [2] [Environment]\n\
             > scope: user\n\
             > source: explicit\n\
             > source_host: fixture-host-a\n\
             > created: 2026-01-02\n\
             > importance: 1.0\n\
             \n\
             shared fact\n",
        )
        .unwrap();

        let mut mgr = MemoryManager::new(path).unwrap();
        assert_eq!(mgr.list().len(), 2);
        let id3 = store_on(
            &mut mgr,
            "shared fact",
            MemoryScope::User,
            Some("fixture-host-a"),
        )
        .unwrap();
        assert_eq!(
            id3, 2,
            "the exact-host entry must win over the hostless one"
        );
        assert_eq!(mgr.list().len(), 2, "no third record may be created");
        let updated = mgr
            .list()
            .iter()
            .find(|e| e.id == 2)
            .expect("host entry still present");
        assert!(
            updated.expires_at.is_some(),
            "the host entry's TTL must be refreshed by the re-store"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dedup_merges_host_scoped_store_into_legacy_entry_without_host() {
        // Pre-#645 files have entries with source_host None (the `store()`
        // helper still writes None). A None host matches any host so those
        // files keep deduplicating after the fix.
        let dir = std::env::temp_dir().join("aish_memory_test_645_legacy");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path).unwrap();
        let id1 = mgr
            .store("legacy fact", MemoryCategory::Environment, "auto", 1.0)
            .unwrap();
        let id2 = store_on(
            &mut mgr,
            "legacy fact",
            MemoryScope::User,
            Some("some-host"),
        )
        .unwrap();
        assert_eq!(id1, id2);
        assert_eq!(mgr.list().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_v2_roundtrip_with_provenance() {
        let dir = std::env::temp_dir().join("aish_memory_test_v2");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path.clone()).unwrap();
        let id = mgr
            .store_with_provenance(
                "db port is 5432",
                MemoryCategory::Environment,
                MemoryScope::Host,
                MemorySource {
                    label: "explicit".to_string(),
                    session_uuid: Some("sess-abc".to_string()),
                    host: Some("prod-srv".to_string()),
                },
                0.9,
                Some(86400),
            )
            .unwrap();
        assert_eq!(id, 1);

        // Reload and verify all fields survive
        let mgr2 = MemoryManager::new(path).unwrap();
        let e = &mgr2.list()[0];
        assert_eq!(e.content, "db port is 5432");
        assert_eq!(e.source, "explicit");
        assert_eq!(e.source_session_uuid.as_deref(), Some("sess-abc"));
        assert_eq!(e.source_host.as_deref(), Some("prod-srv"));
        assert_eq!(e.scope, MemoryScope::Host);
        assert!(e.expires_at.is_some());
        assert!(e.last_verified_at.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_v1_backward_compat() {
        let dir = std::env::temp_dir().join("aish_memory_test_v1_compat");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        // Write old v1 format directly
        std::fs::write(
            &path,
            "# Memory\n\n## [1] [Preference] Source: auto | 2024-01-01\nI prefer dark theme\n",
        )
        .unwrap();

        let mgr = MemoryManager::new(path).unwrap();
        assert_eq!(mgr.list().len(), 1);
        let e = &mgr.list()[0];
        assert_eq!(e.id, 1);
        assert_eq!(e.content, "I prefer dark theme");
        assert_eq!(e.source, "auto");
        assert_eq!(e.created_at.as_deref(), Some("2024-01-01"));
        assert_eq!(e.scope, MemoryScope::User);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_verify_updates_last_verified() {
        let dir = std::env::temp_dir().join("aish_memory_test_verify");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path).unwrap();
        let id = mgr
            .store("test entry", MemoryCategory::Other, "test", 1.0)
            .unwrap();
        let old_verified = mgr.list()[0].last_verified_at.clone();

        std::thread::sleep(std::time::Duration::from_secs(2));
        assert!(mgr.verify(id, None).unwrap());
        let new_verified = mgr.list()[0].last_verified_at.clone();
        assert_ne!(old_verified, new_verified);

        // Non-existent ID
        assert!(!mgr.verify(999, None).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_expired_filtering() {
        let dir = std::env::temp_dir().join("aish_memory_test_expired");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path).unwrap();
        // Active entry (no TTL)
        mgr.store("active", MemoryCategory::Other, "test", 1.0)
            .unwrap();
        // Expired entry (TTL = 1 second)
        mgr.store_with_provenance(
            "expired",
            MemoryCategory::Other,
            MemoryScope::User,
            MemorySource {
                label: "test".to_string(),
                session_uuid: None,
                host: None,
            },
            1.0,
            Some(1),
        )
        .unwrap();

        // Wait for it to expire
        std::thread::sleep(std::time::Duration::from_secs(2));

        assert_eq!(mgr.list().len(), 2);
        assert_eq!(mgr.expired_entry_ids().len(), 1);

        // recall should skip expired
        let results = mgr.recall("", 10);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].content, "active");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_default_path() {
        let path = MemoryManager::default_path();
        assert!(path.to_string_lossy().contains("aish"));
        assert!(path.to_string_lossy().contains("MEMORY.md"));
    }

    /// `AISH_CONFIG_DIR` is what every isolated deployment sets, and it is the
    /// value `config.yaml` and `SUPERVISOR_MEMORY.md` already resolve through.
    /// Memory resolving elsewhere split one profile into two directories: the
    /// config wrote to the sandbox while the facts landed in the real user's
    /// `$XDG_CONFIG_HOME`.
    #[test]
    fn default_path_follows_aish_config_dir() {
        let dir = std::env::temp_dir().join(format!("aish-mem-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The process environment is global; restore it whatever the test does.
        let previous = std::env::var("AISH_CONFIG_DIR").ok();
        std::env::set_var("AISH_CONFIG_DIR", &dir);
        let path = MemoryManager::default_path();
        match previous {
            Some(value) => std::env::set_var("AISH_CONFIG_DIR", value),
            None => std::env::remove_var("AISH_CONFIG_DIR"),
        }
        assert_eq!(path, dir.join("MEMORY.md"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file is what the person asked the shell to remember, keys included
    /// until the redactor sees them, so it is created owner-only and an
    /// existing loose mode is tightened on open.
    #[test]
    fn the_memory_file_is_owner_only_on_create_and_on_open() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aish-mem-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path.clone()).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "created owner-only, before any content lands in it"
        );
        mgr.store("a fact", MemoryCategory::Other, "test", 1.0)
            .unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "the atomic rewrite keeps the mode"
        );

        // An older build (or the umask) left it readable by everyone.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _reopened = MemoryManager::new(path.clone()).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "opening tightens a loose file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_duplicate_detection() {
        let dir = std::env::temp_dir().join("aish_memory_test_dup");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path).unwrap();
        let id1 = mgr
            .store(
                "I prefer dark theme",
                MemoryCategory::Preference,
                "auto",
                1.0,
            )
            .unwrap();
        let id2 = mgr
            .store(
                "I prefer dark theme",
                MemoryCategory::Preference,
                "auto",
                1.0,
            )
            .unwrap();
        // Duplicate should return same ID
        assert_eq!(id1, id2);
        assert_eq!(mgr.list().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_duplicate_reapplies_confirmed_ttl() {
        let dir = std::env::temp_dir().join("aish_memory_test_dup_ttl");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path).unwrap();
        // First store: Environment entry with a 7-day TTL.
        let id1 = mgr
            .store_with_provenance(
                "prod db endpoint",
                MemoryCategory::Environment,
                MemoryScope::User,
                MemorySource {
                    label: "auto".to_string(),
                    session_uuid: None,
                    host: None,
                },
                1.0,
                Some(7 * 24 * 3600),
            )
            .unwrap();
        assert!(mgr.list()[0].expires_at.is_some());

        // Re-store the same content as permanent: the confirmed TTL of THIS
        // store must win, clearing the old expiry instead of keeping it.
        let id2 = mgr
            .store_with_provenance(
                "prod db endpoint",
                MemoryCategory::Environment,
                MemoryScope::User,
                MemorySource {
                    label: "explicit".to_string(),
                    session_uuid: None,
                    host: None,
                },
                1.0,
                None,
            )
            .unwrap();
        assert_eq!(id1, id2);
        assert_eq!(mgr.list().len(), 1);
        assert!(mgr.list()[0].expires_at.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_duplicate_case_insensitive() {
        let dir = std::env::temp_dir().join("aish_memory_test_dup_case");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path).unwrap();
        let id1 = mgr
            .store(
                "Database port 5432",
                MemoryCategory::Environment,
                "auto",
                1.0,
            )
            .unwrap();
        let id2 = mgr
            .store(
                "database PORT 5432",
                MemoryCategory::Environment,
                "auto",
                1.0,
            )
            .unwrap();
        assert_eq!(id1, id2);
        assert_eq!(mgr.list().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_duplicate_different_category_allowed() {
        let dir = std::env::temp_dir().join("aish_memory_test_dup_cat");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path).unwrap();
        let id1 = mgr
            .store("same content", MemoryCategory::Preference, "auto", 1.0)
            .unwrap();
        let id2 = mgr
            .store("same content", MemoryCategory::Solution, "auto", 1.0)
            .unwrap();
        // Different category = different entry
        assert_ne!(id1, id2);
        assert_eq!(mgr.list().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_system_prompt_section() {
        let dir = std::env::temp_dir().join("aish_memory_test_sysprompt");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mgr = MemoryManager::new(path).unwrap();
        let section = mgr.get_system_prompt_section();
        assert!(section.contains("Memory System"));
        assert!(section.contains("MEMORY.md"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_session_context_empty() {
        let dir = std::env::temp_dir().join("aish_memory_test_ctx_empty");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mgr = MemoryManager::new(path).unwrap();
        let ctx = mgr.get_session_context();
        assert!(ctx.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_session_context_with_entries() {
        let dir = std::env::temp_dir().join("aish_memory_test_ctx");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path).unwrap();
        mgr.store("test entry", MemoryCategory::Other, "test", 1.0)
            .unwrap();
        let ctx = mgr.get_session_context();
        assert!(!ctx.is_empty());
        assert!(ctx.contains("test entry"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_verify_none_clears_expiry() {
        let dir = std::env::temp_dir().join("aish_memory_test_verify_clears");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path).unwrap();
        let id = mgr
            .store_with_provenance(
                "temp fact",
                MemoryCategory::Other,
                MemoryScope::User,
                MemorySource {
                    label: "test".to_string(),
                    session_uuid: None,
                    host: None,
                },
                0.8,
                Some(3600), // 1 hour TTL
            )
            .unwrap();
        // Entry has expires_at set
        assert!(mgr.list()[0].expires_at.is_some());

        // verify(id, None) should clear expires_at
        let ok = mgr.verify(id, None).unwrap();
        assert!(ok);
        let entry = mgr.list().iter().find(|e| e.id == id).unwrap();
        assert!(entry.expires_at.is_none(), "expires_at should be cleared");
        assert!(
            entry.last_verified_at.is_some(),
            "last_verified_at should be set"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_content_with_blockquote() {
        // Content containing `> ` lines (e.g. markdown blockquotes) must not
        // be misinterpreted as v2 metadata lines.
        let dir = std::env::temp_dir().join("aish_memory_test_blockquote");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path.clone()).unwrap();
        let content = "User said:\n> This is a quote\n> source: not metadata";
        let id = mgr
            .store_with_provenance(
                content,
                MemoryCategory::Other,
                MemoryScope::User,
                MemorySource {
                    label: "test".to_string(),
                    session_uuid: None,
                    host: None,
                },
                0.8,
                None,
            )
            .unwrap();

        // Reload from disk and verify content is preserved
        let mgr2 = MemoryManager::new(path).unwrap();
        let entry = mgr2.list().iter().find(|e| e.id == id).unwrap();
        assert!(
            entry.content.contains("> This is a quote"),
            "blockquote lost"
        );
        assert!(
            entry.content.contains("> source: not metadata"),
            "metadata-like line lost"
        );
        assert_eq!(entry.source, "test", "source corrupted by content line");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_expiring_soon_ids() {
        let dir = std::env::temp_dir().join("aish_memory_test_expiring_soon");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("MEMORY.md");

        let mut mgr = MemoryManager::new(path).unwrap();
        let soon = mgr
            .store_with_provenance(
                "expires in 3 days",
                MemoryCategory::Environment,
                MemoryScope::User,
                MemorySource {
                    label: "test".to_string(),
                    session_uuid: None,
                    host: None,
                },
                0.8,
                Some(3 * 24 * 3600),
            )
            .unwrap();
        let far = mgr
            .store_with_provenance(
                "expires in 90 days",
                MemoryCategory::Other,
                MemoryScope::User,
                MemorySource {
                    label: "test".to_string(),
                    session_uuid: None,
                    host: None,
                },
                0.8,
                Some(90 * 24 * 3600),
            )
            .unwrap();

        let expiring = mgr.expiring_soon_ids(7);
        assert!(expiring.contains(&soon), "3-day entry must be flagged");
        assert!(!expiring.contains(&far), "90-day entry must not be flagged");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------
    // Cross-process behaviour
    //
    // Every test here holds two managers open on one file at the same time
    // and lets one write while the other is stale — the shape the shell, the
    // supervisor daemon and the workers are in. They are same-process
    // instances on purpose: `flock` is per open descriptor, so two `File`s in
    // one process contend exactly like two processes do, while the test stays
    // deterministic and needs no child process.
    // -----------------------------------------------------------------

    fn fresh_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aish-mem-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_fact_that_quotes_a_document_heading_survives_the_next_write() {
        // `## [Setup]` is not one of our entry headers ([id] [category]), so it
        // must travel as body text. Treating it as a boundary cleared the
        // active entry and the following write persisted the truncated body.
        let dir = fresh_dir("heading-body");
        let path = dir.join("MEMORY.md");
        let mut mgr = MemoryManager::new(path.clone()).unwrap();
        let body = "Build notes\n## [Setup]\nRun cargo check";
        mgr.store(body, MemoryCategory::Other, "test", 1.0).unwrap();
        mgr.store("second fact", MemoryCategory::Other, "test", 1.0)
            .unwrap();

        let reloaded = MemoryManager::new(path).unwrap();
        let contents: Vec<&str> = reloaded.list().iter().map(|e| e.content.as_str()).collect();
        assert!(
            contents.contains(&body),
            "the heading-bearing fact lost its tail: {contents:?}"
        );
        assert!(
            contents.contains(&"second fact"),
            "the later write is present: {contents:?}"
        );
        assert_eq!(contents.len(), 2);
    }

    #[test]
    fn two_instances_interleaved_writes_both_survive() {
        let dir = fresh_dir("interleaved");
        let path = dir.join("MEMORY.md");

        // B opens first, so both its id counter and its entry list are stale
        // the moment A writes.
        let mut a = MemoryManager::new(path.clone()).unwrap();
        let mut b = MemoryManager::new(path.clone()).unwrap();

        a.store("alpha fact", MemoryCategory::Other, "test", 1.0)
            .unwrap();
        b.store("beta fact", MemoryCategory::Other, "test", 1.0)
            .unwrap();

        let reloaded = MemoryManager::new(path.clone()).unwrap();
        let contents: Vec<&str> = reloaded.list().iter().map(|e| e.content.as_str()).collect();
        assert!(
            contents.contains(&"alpha fact"),
            "lost A's write: {contents:?}"
        );
        assert!(
            contents.contains(&"beta fact"),
            "lost B's write: {contents:?}"
        );
        assert_eq!(reloaded.list().len(), 2, "no extra rows from the merge");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_removal_is_not_resurrected_by_a_later_write_from_another_instance() {
        let dir = fresh_dir("tombstone");
        let path = dir.join("MEMORY.md");

        let mut a = MemoryManager::new(path.clone()).unwrap();
        let doomed = a
            .store("doomed fact", MemoryCategory::Other, "test", 1.0)
            .unwrap();
        let mut b = MemoryManager::new(path.clone()).unwrap();

        assert!(a.remove(doomed).unwrap());
        // B still holds the entry in its cache; its next write must not carry
        // it back into the file.
        let kept = b
            .store("surviving fact", MemoryCategory::Other, "test", 1.0)
            .unwrap();

        let reloaded = MemoryManager::new(path.clone()).unwrap();
        assert!(
            reloaded.list().iter().all(|e| e.id != doomed),
            "removed entry came back"
        );
        assert!(
            reloaded.list().iter().any(|e| e.id == kept),
            "the write that triggered the merge was lost"
        );
        assert!(
            b.list().iter().all(|e| e.id != doomed),
            "B's cache still shows the entry another process deleted"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn storing_the_same_fact_from_a_stale_instance_refreshes_instead_of_duplicating() {
        let dir = fresh_dir("dedup");
        let path = dir.join("MEMORY.md");

        let mut a = MemoryManager::new(path.clone()).unwrap();
        let first = a
            .store("shared fact", MemoryCategory::Pattern, "test", 1.0)
            .unwrap();

        // B opened before A's write, so its own list holds nothing.
        let mut b = MemoryManager::new(path.clone()).unwrap();
        b.entries.clear();
        let second = b
            .store("Shared Fact", MemoryCategory::Pattern, "test", 0.9)
            .unwrap();

        assert_eq!(
            first, second,
            "the same fact from a stale instance must return the existing id"
        );
        let reloaded = MemoryManager::new(path.clone()).unwrap();
        assert_eq!(reloaded.list().len(), 1, "one fact, one row");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ids_allocated_from_stale_counters_do_not_collide() {
        let dir = fresh_dir("ids");
        let path = dir.join("MEMORY.md");

        let mut a = MemoryManager::new(path.clone()).unwrap();
        let mut b = MemoryManager::new(path.clone()).unwrap();
        // Both now believe the next id is 1.
        assert_eq!(a.next_id, 1);
        assert_eq!(b.next_id, 1);

        let id_a = a
            .store("from a", MemoryCategory::Other, "test", 1.0)
            .unwrap();
        let id_b = b
            .store("from b", MemoryCategory::Other, "test", 1.0)
            .unwrap();

        assert_eq!(id_a, 1);
        assert_ne!(
            id_b, id_a,
            "the second allocation sat on the first one's id"
        );

        let reloaded = MemoryManager::new(path.clone()).unwrap();
        assert_eq!(reloaded.list().len(), 2);
        let mut ids: Vec<i64> = reloaded.list().iter().map(|e| e.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 2, "duplicate ids in the file: {ids:?}");
        assert!(
            reloaded.list().iter().any(|e| e.content == "from a"),
            "lost the first entry"
        );
        assert!(
            reloaded.list().iter().any(|e| e.content == "from b"),
            "lost the second entry"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_on_a_stale_instance_keeps_the_other_instances_entries() {
        let dir = fresh_dir("verify");
        let path = dir.join("MEMORY.md");

        let mut a = MemoryManager::new(path.clone()).unwrap();
        let id = a
            .store("verified fact", MemoryCategory::Other, "test", 1.0)
            .unwrap();
        let mut b = MemoryManager::new(path.clone()).unwrap();

        a.store("later fact", MemoryCategory::Other, "test", 1.0)
            .unwrap();
        assert!(b.verify(id, None).unwrap());

        let reloaded = MemoryManager::new(path.clone()).unwrap();
        let contents: Vec<&str> = reloaded.list().iter().map(|e| e.content.as_str()).collect();
        assert!(
            contents.contains(&"later fact"),
            "verify dropped a peer write"
        );
        assert!(contents.contains(&"verified fact"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recall_bumps_access_stats_without_dropping_a_peer_write() {
        let dir = fresh_dir("recall");
        let path = dir.join("MEMORY.md");

        let mut a = MemoryManager::new(path.clone()).unwrap();
        a.store(
            "dark theme preference",
            MemoryCategory::Preference,
            "test",
            1.0,
        )
        .unwrap();
        let mut b = MemoryManager::new(path.clone()).unwrap();

        a.store("unrelated fact", MemoryCategory::Other, "test", 1.0)
            .unwrap();
        let hits = b.recall("dark theme", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].access_count, 1);

        // The tally is in-memory only (the file format has no field for it),
        // so it has to accumulate across calls rather than reset on each merge.
        let hits = b.recall("dark theme", 5);
        assert_eq!(hits[0].access_count, 2, "the tally was reset by the merge");

        let reloaded = MemoryManager::new(path.clone()).unwrap();
        let contents: Vec<&str> = reloaded.list().iter().map(|e| e.content.as_str()).collect();
        assert!(
            contents.contains(&"unrelated fact"),
            "the access bump dropped a peer write"
        );
        assert!(
            contents.contains(&"dark theme preference"),
            "the recalled entry was lost"
        );
        assert_eq!(
            reloaded
                .list()
                .iter()
                .find(|e| e.content == "dark theme preference")
                .unwrap()
                .access_count,
            0,
            "access stats stay out of the file"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_leaves_the_lock_sidecar_and_keeps_the_file_readable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh_dir("lockfile");
        let path = dir.join("MEMORY.md");

        let mut a = MemoryManager::new(path.clone()).unwrap();
        a.store("a fact", MemoryCategory::Other, "test", 1.0)
            .unwrap();

        let lock = dir.join("MEMORY.lock");
        assert!(lock.is_file(), "the sidecar is created next to the file");
        assert_eq!(
            std::fs::metadata(&lock).unwrap().permissions().mode() & 0o777,
            0o600,
            "the lock is owner-only, like the file it guards"
        );

        // The sidecar is not a memory file: the parser never looks at it, so
        // the ordinary read path is untouched.
        let reloaded = MemoryManager::new(path.clone()).unwrap();
        assert_eq!(reloaded.list().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_lock_sidecar_follows_the_memory_file_name() {
        let dir = fresh_dir("lockname");
        let path = dir.join("notes.md");
        assert_eq!(lock_path(&path), dir.join("notes.lock"));

        let default = PathBuf::from("/tmp/x/MEMORY.md");
        assert_eq!(lock_path(&default), PathBuf::from("/tmp/x/MEMORY.lock"));
    }

    #[test]
    fn concurrent_writers_from_many_threads_keep_every_fact() {
        use std::sync::Arc;
        let dir = fresh_dir("threads");
        let path = dir.join("MEMORY.md");
        // Create the file once so the threads never race the header write.
        MemoryManager::new(path.clone()).unwrap();

        let path = Arc::new(path);
        let handles: Vec<_> = (0..4)
            .map(|worker| {
                let path = Arc::clone(&path);
                std::thread::spawn(move || {
                    let mut mgr = MemoryManager::new((*path).clone()).unwrap();
                    for index in 0..5 {
                        mgr.store(
                            &format!("fact {worker}-{index}"),
                            MemoryCategory::Other,
                            "test",
                            1.0,
                        )
                        .unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let reloaded = MemoryManager::new((*path).clone()).unwrap();
        assert_eq!(reloaded.list().len(), 20, "a concurrent write was lost");
        let mut ids: Vec<i64> = reloaded.list().iter().map(|e| e.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 20, "duplicate ids: {ids:?}");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
