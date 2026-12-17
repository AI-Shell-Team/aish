use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use notify::Watcher;

use crate::{SharedSkillManager, UNTRUSTED_MARKER};

/// Events sent from the filesystem watcher thread to the owner.
enum WatcherCommand {
    /// The watcher should shut down.
    Shutdown,
}

/// Optional hot-reloader that watches skill directories and updates the
/// shared [`SkillManager`] in its own background thread.
///
/// Construct this separately — it is **not** required for basic
/// `SkillManager` operation. The prompt loop never drives this reloader:
/// filesystem events are debounced, parsed and applied on the watcher thread,
/// and readers only take the manager lock when they actually need skills.
///
/// # Usage
///
/// ```ignore
/// let mut mgr = SkillManager::new();
/// mgr.load_all_skills()?;
/// let manager = Arc::new(Mutex::new(mgr));
/// let mut reloader =
///     SkillHotReloader::new(manager.lock().unwrap().get_skill_dirs(), Arc::clone(&manager));
/// reloader.start();
/// // … later, when reading skills:
/// let skills = manager.lock().unwrap().list_skills();
/// // when done:
/// reloader.stop();
/// ```
pub struct SkillHotReloader {
    /// Channel used to send control messages to the watcher thread.
    cmd_tx: mpsc::Sender<WatcherCommand>,
    /// Handle to the background thread so we can join on stop.
    thread_handle: Option<std::thread::JoinHandle<()>>,
}

impl SkillHotReloader {
    /// Create a new hot-reloader that watches `dirs` and applies settled
    /// changes to `manager` on the watcher thread.
    ///
    /// This does **not** start watching — call [`start`](Self::start) afterwards.
    pub fn new(dirs: Vec<PathBuf>, manager: SharedSkillManager) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let thread_handle = std::thread::Builder::new()
            .name("aish-skill-watcher".into())
            .spawn(move || {
                watcher_loop(dirs, manager, cmd_rx);
            })
            .expect("failed to spawn skill-watcher thread");

        Self {
            cmd_tx,
            thread_handle: Some(thread_handle),
        }
    }

    /// Start watching. This is a no-op if the watcher is already running
    /// (the watcher starts when the thread spawns).
    pub fn start(&self) {
        // The watcher is started eagerly in `new()`. This method exists for
        // API clarity and future extensibility (e.g. pause/resume).
    }

    /// Stop the watcher and wait for the background thread to exit.
    pub fn stop(&mut self) {
        let _ = self.cmd_tx.send(WatcherCommand::Shutdown);
        if let Some(handle) = self.thread_handle.take() {
            let _ = handle.join();
        }
    }
}

/// Apply one settled batch of paths to the shared manager.
///
/// A created/modified `SKILL.md` is reloaded and a deleted one is removed by
/// path. Directory changes (including a failed reinstall rolling its stash
/// back) and quarantine marker changes reconcile the affected subtree.
/// Returns the names that were affected.
fn apply_paths(manager: &SharedSkillManager, paths: &[PathBuf]) -> Vec<String> {
    let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
    let mut affected = Vec::new();

    for path in paths {
        if is_skill_file(path) {
            if path.exists() {
                match manager.reload_skill(path) {
                    Ok(()) => {
                        if let Some(skill) = manager.get_skill_by_path(path) {
                            affected.push(skill.metadata.name.clone());
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Failed to reload skill {:?}: {}", path, e);
                    }
                }
            } else if let Some(name) = manager.remove_skill_by_path(path) {
                affected.push(name);
            }
        } else {
            affected.extend(manager.resync_dir(path));
        }
    }

    affected
}

impl Drop for SkillHotReloader {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Core watcher loop run in the background thread.
fn watcher_loop(
    dirs: Vec<PathBuf>,
    manager: SharedSkillManager,
    cmd_rx: mpsc::Receiver<WatcherCommand>,
) {
    // Create the notify watcher.
    let (fs_tx, fs_rx) = mpsc::channel();

    let mut watcher = match notify::RecommendedWatcher::new(
        move |res: Result<notify::Event, notify::Error>| {
            if let Ok(event) = res {
                if !is_change_event(event.kind) {
                    return;
                }
                // Forward paths for any relevant event kind.
                let paths: Vec<PathBuf> = event.paths;
                if !paths.is_empty() {
                    let _ = fs_tx.send(paths);
                }
            }
        },
        notify::Config::default().with_poll_interval(Duration::from_secs(2)),
    ) {
        Ok(w) => w,
        Err(e) => {
            tracing::error!("Failed to create file watcher: {}", e);
            return;
        }
    };

    // Register directories.
    for dir in &dirs {
        if dir.is_dir() {
            if let Err(e) = watcher.watch(dir, notify::RecursiveMode::Recursive) {
                tracing::warn!("Cannot watch {:?}: {}", dir, e);
            }
        }
    }

    tracing::info!("Skill hot-reloader watching {} directories", dirs.len());

    // Event loop: debounce filesystem events and forward settled batches.
    let mut pending: HashSet<PathBuf> = HashSet::new();

    loop {
        // Use a small timeout so we can check the command channel regularly.
        match fs_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(paths) => {
                // New filesystem events arrived — add to pending set and
                // reset the debounce timer by draining all available.
                for p in paths {
                    if let Some(relevant) = relevant_path(p) {
                        pending.insert(relevant);
                    }
                }
                // Drain any queued events immediately.
                while let Ok(extra) = fs_rx.try_recv() {
                    for p in extra {
                        if let Some(relevant) = relevant_path(p) {
                            pending.insert(relevant);
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Debounce elapsed: apply this batch here, on the watcher
                // thread. Reloading parses SKILL.md files and is intentionally
                // never part of the interactive prompt loop.
                if !pending.is_empty() {
                    let batch: Vec<PathBuf> = pending.drain().collect();
                    let affected = apply_paths(&manager, &batch);
                    for name in affected {
                        tracing::info!("Skill '{}' hot-reloaded", name);
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // Watcher dropped — exit.
                return;
            }
        }

        // Check for control commands (non-blocking).
        match cmd_rx.try_recv() {
            Ok(WatcherCommand::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                // Flush any remaining pending changes before exiting.
                if !pending.is_empty() {
                    let batch: Vec<PathBuf> = pending.drain().collect();
                    let affected = apply_paths(&manager, &batch);
                    for name in affected {
                        tracing::info!("Skill '{}' hot-reloaded", name);
                    }
                }
                tracing::info!("Skill hot-reloader shutting down");
                return;
            }
            // All events are handled via fs_rx; no other WatcherCommand variants.
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
}

/// Whether a watcher event reports a change worth reloading for.
///
/// Reads must not feed back into the reloader: `apply_paths` reads the
/// SKILL.md it reloads, and inotify reports those reads as `IN_ACCESS`
/// events. Reacting to them would re-queue every file just reloaded in an
/// endless loop, burning disk I/O on the watcher thread.
fn is_change_event(kind: notify::EventKind) -> bool {
    !matches!(
        kind,
        notify::EventKind::Access(_) | notify::EventKind::Other
    )
}

/// Whether a path looks like a SKILL.md file.
fn is_skill_file(path: &Path) -> bool {
    path.file_name()
        .map(|n| n.to_string_lossy().eq_ignore_ascii_case("SKILL.md"))
        .unwrap_or(false)
}

fn is_skill_marker(path: &Path) -> bool {
    path.file_name()
        .map(|name| name == UNTRUSTED_MARKER)
        .unwrap_or(false)
}

/// Map a filesystem event path to the path the manager should reconcile.
///
/// Directory renames/removals carry the directory path rather than a child
/// `SKILL.md`, so they must be kept: a failed reinstall restores the original
/// skill tree with a directory rename. Hidden directories are internal
/// reinstall stash names and are deliberately ignored.
fn relevant_path(path: PathBuf) -> Option<PathBuf> {
    if is_skill_file(&path) {
        return Some(path);
    }
    if is_skill_marker(&path) {
        return path.parent().map(Path::to_path_buf);
    }
    let hidden = path
        .file_name()
        .map(|name| name.to_string_lossy().starts_with('.'))
        .unwrap_or(false);
    if !hidden && (path.is_dir() || !path.exists()) {
        Some(path)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::SkillManager;

    #[test]
    fn access_events_do_not_trigger_reloads() {
        use notify::event::{AccessKind, CreateKind, ModifyKind};
        assert!(!is_change_event(notify::EventKind::Access(
            AccessKind::Read
        )));
        assert!(!is_change_event(notify::EventKind::Access(
            AccessKind::Open(notify::event::AccessMode::Any)
        )));
        assert!(!is_change_event(notify::EventKind::Access(
            AccessKind::Close(notify::event::AccessMode::Read)
        )));
        assert!(is_change_event(notify::EventKind::Create(CreateKind::File)));
        assert!(is_change_event(notify::EventKind::Modify(
            ModifyKind::Data(notify::event::DataChange::Content)
        )));
    }

    #[test]
    fn apply_paths_reloads_modified_and_removes_deleted_skills() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skill_dir = dir.path().join("demo");
        std::fs::create_dir_all(&skill_dir).expect("skill dir");
        let path = skill_dir.join("SKILL.md");
        std::fs::write(&path, "---\nname: demo\ndescription: before\n---\nbody\n").expect("write");

        let manager = std::sync::Arc::new(std::sync::Mutex::new(SkillManager::new()));
        manager
            .lock()
            .expect("lock")
            .reload_skill(&path)
            .expect("initial load");

        std::fs::write(&path, "---\nname: demo\ndescription: after\n---\nbody\n").expect("rewrite");
        assert_eq!(
            apply_paths(&manager, std::slice::from_ref(&path)),
            vec!["demo"]
        );
        assert_eq!(
            manager
                .lock()
                .expect("lock")
                .get_skill("demo")
                .expect("skill")
                .metadata
                .description,
            "after"
        );

        std::fs::remove_file(&path).expect("remove");
        assert_eq!(
            apply_paths(&manager, std::slice::from_ref(&path)),
            vec!["demo"]
        );
        assert!(manager.lock().expect("lock").get_skill("demo").is_none());
    }

    #[test]
    fn watcher_applies_changes_without_any_poller() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skill_dir = dir.path().join("demo");
        std::fs::create_dir_all(&skill_dir).expect("skill dir");
        let path = skill_dir.join("SKILL.md");
        std::fs::write(&path, "---\nname: demo\ndescription: before\n---\nbody\n").expect("write");

        let manager = std::sync::Arc::new(std::sync::Mutex::new(SkillManager::new()));
        manager
            .lock()
            .expect("lock")
            .reload_skill(&path)
            .expect("initial load");
        let mut reloader = SkillHotReloader::new(
            vec![PathBuf::from(dir.path())],
            std::sync::Arc::clone(&manager),
        );
        reloader.start();
        // Let the watcher thread register its inotify watches before the write.
        std::thread::sleep(Duration::from_millis(300));

        std::fs::write(&path, "---\nname: demo\ndescription: after\n---\nbody\n").expect("rewrite");

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let description = manager
                .lock()
                .expect("lock")
                .get_skill("demo")
                .map(|skill| skill.metadata.description.clone());
            if description.as_deref() == Some("after") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "watcher did not reload the skill; last description: {description:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        reloader.stop();
    }

    #[test]
    fn test_is_skill_file() {
        assert!(is_skill_file(Path::new("skills/foo/SKILL.md")));
        assert!(is_skill_file(Path::new("skills/foo/skill.md")));
        assert!(is_skill_file(Path::new("SKILL.MD")));
        assert!(!is_skill_file(Path::new("skills/foo/readme.md")));
        assert!(!is_skill_file(Path::new("skills/foo/")));
    }
}
