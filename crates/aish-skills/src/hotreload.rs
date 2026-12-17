use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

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
    /// Signalled once initial watches are registered and the initial resync
    /// has completed.
    ready_rx: mpsc::Receiver<()>,
}

impl SkillHotReloader {
    /// Create a new hot-reloader that watches `dirs` and applies settled
    /// changes to `manager` on the watcher thread.
    ///
    /// `dirs` is the set of expected skill roots and may include paths that
    /// do not exist yet. Missing roots are observed through their nearest
    /// existing ancestor; once a root appears it is watched recursively and
    /// its existing skills are loaded into `manager`.
    ///
    /// This does **not** start watching — call [`start`](Self::start) afterwards.
    pub fn new(dirs: Vec<PathBuf>, manager: SharedSkillManager) -> Self {
        // Pin relative configured roots to the working directory at
        // construction so event filtering matches notify's absolute paths.
        let dirs = dirs
            .into_iter()
            .map(crate::manager::resolve_skill_root)
            .collect();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();

        let thread_handle = std::thread::Builder::new()
            .name("aish-skill-watcher".into())
            .spawn(move || {
                watcher_loop(dirs, manager, cmd_rx, ready_tx);
            })
            .expect("failed to spawn skill-watcher thread");

        Self {
            cmd_tx,
            thread_handle: Some(thread_handle),
            ready_rx,
        }
    }

    /// Wait until initial watch registration and the initial catalog resync
    /// have completed. Returns false if the watcher exited or timed out.
    pub fn wait_until_ready(&self) -> bool {
        self.ready_rx.recv_timeout(Duration::from_secs(5)).is_ok()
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
    ready_tx: mpsc::Sender<()>,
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

    // Register watches for existing roots and non-recursive watches on the
    // nearest existing ancestors of roots that do not exist yet.
    let mut watch_state = WatchState::default();
    let initial = sync_watches(&mut watcher, &dirs, &mut watch_state);
    resync_roots(&manager, initial);
    tracing::info!(
        "Skill hot-reloader watching {} roots ({} pending ancestors)",
        watch_state.roots.len(),
        watch_state.ancestors.len()
    );
    let _ = ready_tx.send(());

    // Event loop: debounce skill path changes and forward settled batches.
    // The quiet deadline is tracked separately from raw filesystem event
    // arrivals so unrelated ancestor events cannot starve a pending reload.
    let mut pending: HashSet<PathBuf> = HashSet::new();
    let mut pending_deadline: Option<Instant> = None;
    let mut last_reconcile = Instant::now();

    loop {
        // Use a small timeout so we can check the command channel and the
        // pending debounce deadline regularly.
        let wait = pending_deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .unwrap_or(EVENT_DEBOUNCE)
            .min(EVENT_DEBOUNCE);
        match fs_rx.recv_timeout(wait) {
            Ok(paths) => {
                // New filesystem events arrived — map them to configured roots
                // and reset only the skill-change debounce deadline.
                let mut queued_relevant = false;
                for p in paths {
                    refresh_dir_watch(&mut watcher, &p, &dirs);
                    for relevant in reconcile_paths(p, &dirs) {
                        pending.insert(relevant);
                        queued_relevant = true;
                    }
                }
                // Drain any queued events immediately.
                while let Ok(extra) = fs_rx.try_recv() {
                    for p in extra {
                        refresh_dir_watch(&mut watcher, &p, &dirs);
                        for relevant in reconcile_paths(p, &dirs) {
                            pending.insert(relevant);
                            queued_relevant = true;
                        }
                    }
                }
                if queued_relevant {
                    pending_deadline = Some(Instant::now() + EVENT_DEBOUNCE);
                }
                // Root creation can arrive on an ancestor whose event path is
                // filtered out (for example `~/.config`). Reconcile watches on
                // every raw event, before applying the settled skill paths.
                let newly_watched = sync_watches(&mut watcher, &dirs, &mut watch_state);
                resync_roots(&manager, newly_watched);
                last_reconcile = Instant::now();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Periodically reconcile expected roots to cover a missed
                // ancestor event or a root recreated in place.
                if last_reconcile.elapsed() >= ROOT_RECONCILE_INTERVAL {
                    let newly_watched = sync_watches(&mut watcher, &dirs, &mut watch_state);
                    resync_roots(&manager, newly_watched);
                    last_reconcile = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // Watcher dropped — exit.
                return;
            }
        }

        // Apply a settled batch here, on the watcher thread. Reloading parses
        // SKILL.md files and is intentionally never part of the prompt loop.
        if pending_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            flush_pending(&manager, &mut pending);
            pending_deadline = None;
        }

        // Check for control commands (non-blocking).
        match cmd_rx.try_recv() {
            Ok(WatcherCommand::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                // Flush any remaining pending changes before exiting.
                flush_pending(&manager, &mut pending);
                tracing::info!("Skill hot-reloader shutting down");
                return;
            }
            // All events are handled via fs_rx; no other WatcherCommand variants.
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
}

const EVENT_DEBOUNCE: Duration = Duration::from_millis(100);

fn flush_pending(manager: &SharedSkillManager, pending: &mut HashSet<PathBuf>) {
    if pending.is_empty() {
        return;
    }
    let batch: Vec<PathBuf> = pending.drain().collect();
    let affected = apply_paths(manager, &batch);
    for name in affected {
        tracing::info!("Skill '{}' hot-reloaded", name);
    }
}

const ROOT_RECONCILE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RootIdentity {
    dev: u64,
    ino: u64,
}

fn root_identity(path: &Path) -> Option<RootIdentity> {
    std::fs::metadata(path).ok().map(|meta| RootIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

#[derive(Default)]
struct WatchState {
    /// Existing expected roots watched recursively, keyed by path and bound to
    /// the directory identity that was registered so an in-place replacement
    /// (`rm -rf root && mkdir root`) re-registers the watch.
    roots: HashMap<PathBuf, RootIdentity>,
    /// Nearest existing ancestors watched non-recursively while waiting for a
    /// missing expected root to be created.
    ancestors: HashSet<PathBuf>,
}

/// Bring watcher registrations in line with the expected roots and return the
/// roots that became available in this pass.
fn sync_watches(
    watcher: &mut notify::RecommendedWatcher,
    expected_roots: &[PathBuf],
    state: &mut WatchState,
) -> Vec<PathBuf> {
    // A removed or replaced root cannot keep its old registration: inotify
    // binds the watch to the directory inode, so an in-place recreation would
    // otherwise leave a watch pointing at the unlinked directory.
    let vanished: Vec<(PathBuf, bool)> = state
        .roots
        .iter()
        .filter_map(|(root, identity)| {
            let current = root_identity(root);
            if current.as_ref() == Some(identity) {
                None
            } else {
                Some((root.clone(), current.is_some()))
            }
        })
        .collect();
    for (root, replaced) in vanished {
        let _ = watcher.unwatch(&root);
        state.roots.remove(&root);
        if replaced {
            tracing::info!("Skill root {:?} was replaced; re-registering watch", root);
        } else {
            tracing::info!(
                "Skill root {:?} disappeared; waiting for it to be recreated",
                root
            );
        }
    }

    let mut newly_watched = Vec::new();
    for root in expected_roots {
        if state.roots.contains_key(root) {
            continue;
        }
        let Some(identity) = root_identity(root) else {
            continue;
        };
        // An ancestor watch for this same path (from a nested expected root)
        // must not linger alongside the recursive watch.
        if state.ancestors.remove(root) {
            let _ = watcher.unwatch(root);
        }
        match watcher.watch(root, notify::RecursiveMode::Recursive) {
            Ok(()) => {
                state.roots.insert(root.clone(), identity);
                newly_watched.push(root.clone());
            }
            Err(e) => tracing::warn!("Cannot watch {:?}: {}", root, e),
        }
    }

    let mut wanted_ancestors = HashSet::new();
    for root in expected_roots {
        if state.roots.contains_key(root) {
            continue;
        }
        if let Some(ancestor) = nearest_existing_ancestor(root) {
            // A recursively watched root already covers everything below it.
            let covered = state
                .roots
                .keys()
                .any(|watched| ancestor.starts_with(watched));
            if !covered {
                wanted_ancestors.insert(ancestor);
            }
        }
    }

    let stale_ancestors: Vec<PathBuf> = state
        .ancestors
        .difference(&wanted_ancestors)
        .cloned()
        .collect();
    for ancestor in stale_ancestors {
        state.ancestors.remove(&ancestor);
        // A recursive root watch already covers this ancestor, and notify has
        // merged the ancestor's inotify watch into that recursive tree.
        // Unwatching it here would also remove watches beneath it and silently
        // punch a hole in the root coverage.
        if state.roots.keys().any(|root| ancestor.starts_with(root)) {
            continue;
        }
        let _ = watcher.unwatch(&ancestor);
    }
    for ancestor in wanted_ancestors {
        if state.ancestors.contains(&ancestor) || state.roots.contains_key(&ancestor) {
            continue;
        }
        match watcher.watch(&ancestor, notify::RecursiveMode::NonRecursive) {
            Ok(()) => {
                state.ancestors.insert(ancestor);
            }
            Err(e) => tracing::warn!("Cannot watch skill-root ancestor {:?}: {}", ancestor, e),
        }
    }

    newly_watched
}

fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut current = absolute.parent();
    while let Some(dir) = current {
        if dir.is_dir() {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

fn resync_roots(manager: &SharedSkillManager, roots: Vec<PathBuf>) {
    if roots.is_empty() {
        return;
    }
    let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
    for root in roots {
        for name in manager.resync_dir(&root) {
            tracing::info!("Skill '{}' hot-reloaded", name);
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

/// Map a raw filesystem event path to the paths the manager should reconcile.
///
/// Only paths inside a configured root can affect the catalog. An event above
/// a root (for example an ancestor directory removed) reconciles the
/// configured roots beneath it; everything else is ignored so watching an
/// ancestor like `$HOME` cannot load stray skills from outside the roots.
fn reconcile_paths(path: PathBuf, roots: &[PathBuf]) -> Vec<PathBuf> {
    if roots.iter().any(|root| path.starts_with(root)) {
        return relevant_path(path).into_iter().collect();
    }
    roots
        .iter()
        .filter(|root| root.starts_with(&path))
        .cloned()
        .collect()
}

/// Re-register a directory watch inside a configured root when a directory
/// event arrives. Inotify's recursive traversal silently skips unreadable
/// subdirectories; restoring permissions on such a directory does not rebuild
/// watches beneath it, so a fresh recursive watch on that directory is needed
/// to pick up the newly accessible children.
fn refresh_dir_watch(watcher: &mut notify::RecommendedWatcher, path: &Path, roots: &[PathBuf]) {
    // `is_dir()` follows symlinks. Registering a symlink alias would make
    // notify map the target directory's inode to the alias path, so later
    // edits would arrive under the wrong catalog key. Refresh real
    // directories only.
    let is_real_dir = std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_dir())
        .unwrap_or(false);
    if !is_real_dir || !roots.iter().any(|root| path.starts_with(root)) {
        return;
    }
    if let Err(e) = watcher.watch(path, notify::RecursiveMode::Recursive) {
        tracing::warn!("Cannot refresh watch {:?}: {}", path, e);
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
    fn covered_ancestor_watch_is_not_unwatched_after_recursive_root_registration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("root");
        let ancestor = root.join("sub");
        std::fs::create_dir_all(&ancestor).expect("ancestor dir");
        let missing_root = ancestor.join("missing").join("skills");

        let (tx, rx) = mpsc::channel();
        let mut watcher = notify::RecommendedWatcher::new(
            move |res: Result<notify::Event, notify::Error>| {
                if let Ok(event) = res {
                    if is_change_event(event.kind) {
                        let _ = tx.send(event.paths);
                    }
                }
            },
            notify::Config::default(),
        )
        .expect("watcher");

        // Simulate a previous fallback: the ancestor was watched
        // non-recursively while the recursive root registration had failed.
        watcher
            .watch(&ancestor, notify::RecursiveMode::NonRecursive)
            .expect("ancestor watch");
        let mut state = WatchState::default();
        state.ancestors.insert(ancestor.clone());

        let newly_watched = sync_watches(&mut watcher, &[root.clone(), missing_root], &mut state);
        assert!(newly_watched.contains(&root));
        assert!(state.roots.contains_key(&root));
        assert!(!state.ancestors.contains(&ancestor));

        let probe = ancestor.join("probe.txt");
        std::fs::write(&probe, b"probe").expect("write probe");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut observed = false;
        while std::time::Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(paths) if paths.iter().any(|path| path == &probe) => {
                    observed = true;
                    break;
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        drop(watcher);
        assert!(
            observed,
            "recursive root watch lost coverage of the covered ancestor"
        );
    }

    #[test]
    fn watcher_reloads_skill_from_relative_configured_root() {
        let dir = tempfile::Builder::new()
            .prefix("aish-relative-root-")
            .tempdir_in(".")
            .expect("tempdir in cwd");
        let relative_root =
            PathBuf::from(dir.path().file_name().expect("tempdir name")).join("skills");
        let skill_dir = relative_root.join("demo");
        std::fs::create_dir_all(&skill_dir).expect("skill dir");
        let path = skill_dir.join("SKILL.md");
        std::fs::write(&path, "---\nname: demo\ndescription: before\n---\nbody\n").expect("write");

        let manager = std::sync::Arc::new(std::sync::Mutex::new(SkillManager::new()));
        let mut reloader =
            SkillHotReloader::new(vec![relative_root], std::sync::Arc::clone(&manager));
        reloader.start();
        assert!(reloader.wait_until_ready());

        // Wait for initial discovery through the relative root.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while manager.lock().expect("lock").get_skill("demo").is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "watcher did not load the relative root"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        std::fs::write(&path, "---\nname: demo\ndescription: after\n---\nbody\n").expect("rewrite");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut updated = false;
        while std::time::Instant::now() < deadline {
            let description = manager
                .lock()
                .expect("lock")
                .get_skill("demo")
                .map(|skill| skill.metadata.description.clone());
            if description.as_deref() == Some("after") {
                updated = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        reloader.stop();
        assert!(updated, "relative root event was dropped");
    }

    #[cfg(unix)]
    #[test]
    fn watcher_rebuilds_coverage_after_directory_permissions_are_restored() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("skills");
        let restricted = root.join("sub");
        let inner = restricted.join("inner");
        std::fs::create_dir_all(&inner).expect("inner dir");
        let path = inner.join("SKILL.md");
        std::fs::write(&path, "---\nname: nested\ndescription: before\n---\nbody\n")
            .expect("write");
        std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o444))
            .expect("restrict dir");

        let manager = std::sync::Arc::new(std::sync::Mutex::new(SkillManager::new()));
        let mut reloader =
            SkillHotReloader::new(vec![root.clone()], std::sync::Arc::clone(&manager));
        reloader.start();
        assert!(reloader.wait_until_ready());

        std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o755))
            .expect("restore dir permissions");

        // Restoring permissions emits a metadata event; the initial resync
        // alone is not enough to observe later edits under inner/.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while manager.lock().expect("lock").get_skill("nested").is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "watcher did not load the newly accessible nested skill"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        std::fs::write(&path, "---\nname: nested\ndescription: after\n---\nbody\n")
            .expect("edit nested skill");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut updated = false;
        while std::time::Instant::now() < deadline {
            let description = manager
                .lock()
                .expect("lock")
                .get_skill("nested")
                .map(|skill| skill.metadata.description.clone());
            if description.as_deref() == Some("after") {
                updated = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        reloader.stop();
        let _ = std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o755));
        assert!(
            updated,
            "nested skill edits were not observed after permissions were restored"
        );
    }

    #[cfg(unix)]
    #[test]
    fn refresh_watch_does_not_rebind_events_to_a_symlink_alias() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("skills");
        let skill_dir = root.join("demo");
        std::fs::create_dir_all(&skill_dir).expect("skill dir");
        let path = skill_dir.join("SKILL.md");
        std::fs::write(&path, "---\nname: demo\ndescription: before\n---\nbody\n").expect("write");

        let manager = std::sync::Arc::new(std::sync::Mutex::new(SkillManager::new()));
        let mut reloader =
            SkillHotReloader::new(vec![root.clone()], std::sync::Arc::clone(&manager));
        reloader.start();
        assert!(reloader.wait_until_ready());

        // Adding a symlink alias must not replace the real directory's watch
        // path mapping.
        let alias = root.join("z-alias");
        std::os::unix::fs::symlink(&skill_dir, &alias).expect("symlink");
        let alias_skill = alias.join("SKILL.md");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while manager
            .lock()
            .expect("lock")
            .get_skill_by_path(&alias_skill)
            .is_none()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "symlink event was not reconciled"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        std::fs::write(&path, "---\nname: demo\ndescription: after\n---\nbody\n")
            .expect("edit real path");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut updated = false;
        while std::time::Instant::now() < deadline {
            let description = manager
                .lock()
                .expect("lock")
                .get_skill("demo")
                .map(|skill| skill.metadata.description.clone());
            if description.as_deref() == Some("after") {
                updated = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        reloader.stop();
        assert!(
            updated,
            "real skill edit was mapped to the symlink alias and lost"
        );
    }

    #[test]
    fn reconcile_paths_ignores_events_outside_configured_roots() {
        let home = Path::new("/home/tester");
        let user_root = home.join(".config/aish/skills");
        let claude_root = home.join(".claude/skills");
        let roots = vec![user_root.clone(), claude_root.clone()];

        // Direct files and directories under an ancestor such as $HOME are
        // outside every configured root and must not reach the catalog.
        assert!(reconcile_paths(home.join("SKILL.md"), &roots).is_empty());
        assert!(reconcile_paths(home.join("project"), &roots).is_empty());

        // Paths inside a configured root are passed through the normal filter.
        let inside = user_root.join("demo/SKILL.md");
        assert_eq!(reconcile_paths(inside.clone(), &roots), vec![inside]);

        // An ancestor removal reconciles only the roots below it.
        let ancestor = home.join(".config");
        assert_eq!(reconcile_paths(ancestor, &roots), vec![user_root]);
    }

    #[test]
    fn watcher_flushes_pending_skill_changes_during_unrelated_ancestor_noise() {
        let dir = tempfile::tempdir().expect("tempdir");
        let existing_root = dir.path().join("existing");
        let missing_root = dir.path().join("missing").join("skills");
        let skill_dir = existing_root.join("demo");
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
            vec![existing_root, missing_root],
            std::sync::Arc::clone(&manager),
        );
        reloader.start();
        assert!(reloader.wait_until_ready());

        // Keep an unrelated file in the watched ancestor busy faster than the
        // debounce interval. This must not starve the pending skill reload.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let noise_path = dir.path().join("noise.log");
        let stop_noise = std::sync::Arc::clone(&stop);
        let (noise_started_tx, noise_started_rx) = mpsc::channel();
        let noise = std::thread::spawn(move || {
            let mut first = true;
            while !stop_noise.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = std::fs::write(&noise_path, b"noise");
                if first {
                    first = false;
                    let _ = noise_started_tx.send(());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        noise_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("noise thread did not start");

        std::fs::write(&path, "---\nname: demo\ndescription: after\n---\nbody\n").expect("rewrite");

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut updated = false;
        while std::time::Instant::now() < deadline {
            let description = manager
                .lock()
                .expect("lock")
                .get_skill("demo")
                .map(|skill| skill.metadata.description.clone());
            if description.as_deref() == Some("after") {
                updated = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        noise.join().expect("noise thread");
        reloader.stop();

        assert!(
            updated,
            "unrelated ancestor events starved the skill reload"
        );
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
        assert!(reloader.wait_until_ready());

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
    fn watcher_discovers_missing_root_and_loads_new_skill() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Mirror the real user root shape: the missing root has a hidden
        // ancestor whose own creation event is filtered as an internal path.
        let root = dir.path().join(".config").join("aish").join("skills");
        let manager = std::sync::Arc::new(std::sync::Mutex::new(SkillManager::new()));
        let mut reloader =
            SkillHotReloader::new(vec![root.clone()], std::sync::Arc::clone(&manager));
        reloader.start();
        assert!(reloader.wait_until_ready());

        let skill_dir = root.join("fresh");
        std::fs::create_dir_all(&skill_dir).expect("create missing root");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: fresh\ndescription: newly installed\n---\nbody\n",
        )
        .expect("write skill");

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if manager.lock().expect("lock").get_skill("fresh").is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "watcher did not discover the created skill root"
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
