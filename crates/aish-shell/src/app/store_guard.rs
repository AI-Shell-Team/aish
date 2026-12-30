use super::*;

/// Spawn the resident supervisor daemon as a detached child of this process.
///
/// Same shape as `spawn_pty_daemon`: exec this binary with the hidden flag,
/// config travels in env (never argv), the child detaches from the terminal
/// and survives this process. The daemon binds its socket and writes the
/// discovery sidecar; success here means "it started", not "it is ready" —
/// readiness is the ping loop in the caller.
pub(super) fn spawn_supervisor_daemon() -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let socket = aish_supervisor::daemon::default_socket_path()?;
    let child = Command::new(exe)
        .arg("--supervisor-daemon")
        .arg("--supervisor-socket")
        .arg(&socket)
        .env("AISH_SUPERVISOR_DAEMON", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // The daemon must not die with the terminal: its own process group,
        // outside the shell's job control.
        .process_group(0)
        .spawn()
        .map_err(|e| e.to_string())?;
    let pid = child.id();
    std::mem::forget(child); // detached on purpose; the daemon self-cleans
    tracing::info!(pid, "supervisor daemon spawned");
    Ok(())
}

// --- supervisor store ownership --------------------------------------------
//
// `Store::save` rewrites every table in one transaction, so two writers do not
// merge: the later one erases the tickets, decisions and notices the earlier one
// committed. That is how accepted work and pending approvals disappeared after a
// restart — a second shell (or a shell racing the daemon) held a store handle of
// its own. The daemon is one writer by construction; the helpers below are what
// keep *this* process from becoming a second one.

/// The supervisor store's file, taken from the one place that names it.
///
/// `Location` owns the default path (`~/.local/share/aish/supervisor.db`);
/// deriving it a second time here would let the two drift the day the store
/// moves.
pub(super) fn supervisor_store_path() -> Option<PathBuf> {
    match aish_supervisor::Location::default_file() {
        aish_supervisor::Location::File(path) => Some(path),
        aish_supervisor::Location::Memory => None,
    }
}

/// `supervisor.db` → `supervisor.db.<suffix>`, in the same directory.
///
/// The locks live in sidecars rather than on the database file, so merely
/// starting a shell never creates or touches `supervisor.db`: a zero-byte
/// database is legal to SQLite but confusing to a person looking at their data
/// directory, and the lease must not depend on the store opening successfully.
pub(super) fn lock_path(store: &Path, suffix: &str) -> PathBuf {
    let mut name = store
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("supervisor.db"));
    name.push(format!(".{suffix}"));
    store.with_file_name(name)
}

/// `supervisor.db` → `supervisor.db.spawn` (daemon-start serialization).
pub(super) fn spawn_lock_path(store: &Path) -> PathBuf {
    lock_path(store, "spawn")
}

/// `supervisor.db` → `supervisor.db.lease` (single-writer election).
pub(super) fn lease_lock_path(store: &Path) -> PathBuf {
    lock_path(store, "lease")
}

/// Open `path` (creating it and its directory) for locking only.
pub(super) fn open_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

/// Take the single-writer lease for a store.
///
/// The lease is an exclusive `flock` on a sidecar next to the database: every
/// aish that wants to write the store can name the same file, and nothing has to
/// be cleaned up afterwards (the kernel drops the lock when the descriptor
/// closes, so a crashed shell never wedges the next one).
///
/// `Ok(None)` means another process holds it — a normal state, a second shell —
/// and the caller must keep the board in memory. `Err` means exclusivity could
/// not even be established (a read-only directory, a deleted parent): that is
/// not proof of ownership either, so the caller must not write.
pub(super) fn acquire_store_lease(store: &Path) -> std::io::Result<Option<std::fs::File>> {
    use std::os::unix::io::AsRawFd;
    let file = open_lock_file(&lease_lock_path(store))?;
    // SAFETY: [Category 8 — FFI] `flock` takes a valid fd from a live `File`
    // and a flag word; `LOCK_NB` reports a busy lease instead of blocking, and
    // a failure return leaves the `File` usable for the error path.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(code) if code == libc::EWOULDBLOCK => Ok(None),
        _ => Err(err),
    }
}

/// Whether another aish process currently writes the store.
///
/// Taken and released immediately: the answer is only used to decide whether
/// spawning a daemon is safe, and a daemon writes the same file that a local
/// writer is rewriting wholesale. Absence of the lease (`Err`) is read as "no
/// evidence of a local writer", because refusing to start a daemon then would
/// leave the board with no pass loop at all.
pub(super) fn another_shell_owns_store(store: &Path) -> bool {
    match acquire_store_lease(store) {
        Ok(Some(lease)) => {
            drop(lease);
            false
        }
        Ok(None) => true,
        Err(_) => false,
    }
}

/// Serialize "start the resident daemon" across shells.
///
/// Two shells starting together would each spawn one, and the second
/// `bind_socket` replaces the socket file: the first daemon keeps its store
/// connection with nothing able to reach it. Waiting here is bounded and cannot
/// deadlock — the holder is a live shell inside its own 8 s readiness wait — and
/// giving up only means "use whatever it started, or stay local".
pub(super) fn lock_daemon_spawn(store: &Path, attempts: u32) -> Option<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let file = open_lock_file(&spawn_lock_path(store)).ok()?;
    for _ in 0..attempts {
        // SAFETY: [Category 8 — FFI] valid fd from a live `File`, non-blocking
        // flag, and a failure return is retried with the same descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Some(file);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    None
}

/// How long the opening shell waits for another shell's daemon decision.
///
/// The holder spends up to eight seconds waiting for its own daemon, but a
/// *startup* that stalls that long costs more than the race it avoids. Three
/// seconds is enough to cover a normal spawn and short enough to stay invisible;
/// giving up only means this session keeps its board in memory.
pub(super) const SPAWN_LOCK_WAIT_TRIES: u32 = 30;

/// The resident daemon, if one is actually answering.
///
/// The sidecar alone is not proof: it outlives a killed daemon whose pid can be
/// recycled, so the socket is pinged before anything is handed out.
pub(super) fn live_daemon() -> Option<IpcClient> {
    let ipc = IpcClient::discover()?;
    ipc.ping().ok().map(|_| ipc)
}

/// A startup notice about the ticket store, with the volume to show it at.
///
/// "Another session owns the store" is a normal consequence of running two
/// shells and belongs in dim text; "a daemon owns it while your socket is dead"
/// and "the file cannot be read" mean accepted work may look lost, so they are
/// warnings.
pub(crate) struct StoreNotice {
    pub text: String,
    /// `true` → warning colour; `false` → dim.
    pub loud: bool,
}

impl StoreNotice {
    /// A condition the person should notice: durability was lost unexpectedly.
    pub(super) fn warn(text: String) -> Self {
        Self { text, loud: true }
    }

    /// An expected consequence of a second session, shown quietly.
    pub(super) fn quiet(text: String) -> Self {
        Self { text, loud: false }
    }

    /// The line as it should be printed.
    pub(super) fn render(&self) -> String {
        if self.loud {
            theme::warning(&self.text)
        } else {
            theme::dim(&self.text)
        }
    }
}

/// A one-off notice that a write fault was latched and has not recovered yet.
///
/// The text says what the person loses (durable tickets), not which syscall
/// failed: the error itself is in the log and in the returned message.
pub(super) fn store_write_fault_notice(error: &str) -> String {
    format!(
        "supervisor: could not save ticket state ({error}); \
         this session's tickets and decisions are memory-only"
    )
}

/// The notice for a store whose lease could not be established.
pub(super) fn store_lease_notice() -> String {
    "supervisor: ticket store is locked by another process or unwritable; \
     this session's tickets and decisions are memory-only"
        .to_string()
}

/// The notice for a store another shell already owns.
///
/// Two shells, two boards, one file: `Store::save` rewrites the whole table set,
/// so the only honest option for the second one is to stay in memory and say so.
pub(super) fn store_busy_notice() -> String {
    "supervisor: another aish session owns the ticket store; this session keeps \
     its board and decisions in memory (close that session to make this one \
     durable)"
        .to_string()
}

/// The notice for a store a live daemon owns.
///
/// The shell reached its local path either because the ping failed or because
/// the config asked for it; in both cases the daemon is still a writer of the
/// same file, so silence is not an option.
pub(super) fn store_daemon_owns_notice(pid: u32) -> String {
    format!(
        "supervisor: daemon {pid} owns the ticket store; this session keeps its \
         board and decisions in memory so they cannot overwrite the daemon's \
         (stop the daemon to take the store over locally)"
    )
}

/// The notice for a daemon this shell started but never reached.
///
/// Its child may still be coming up and about to own the store, so a local board
/// stays in memory: the alternative is two writers on a file that is rewritten
/// wholesale, which is what loses tickets.
pub(super) fn unconfirmed_daemon_notice() -> String {
    "supervisor: the supervisor daemon did not answer; this session keeps its \
     board and decisions in memory (restart aish once it is up to get a durable \
     board again)"
        .to_string()
}

/// The notice for a store whose fate another process is deciding.
pub(super) fn spawn_pending_notice() -> String {
    "supervisor: another aish session is starting the supervisor daemon; this \
     session keeps its board and decisions in memory"
        .to_string()
}

/// The notice for a store that opened but could not be read.
///
/// The board keeps running from an empty state, and *nothing is written*: a save
/// here would overwrite the rows the broken read never returned.
pub(super) fn store_load_notice(error: &str) -> String {
    format!(
        "supervisor: could not read the saved ticket state ({error}); \
         keeping it on disk untouched and running this session in memory"
    )
}

/// The pid of a live supervisor daemon: another writer of the store.
///
/// The sidecar is read directly rather than through `discover_daemon`, because
/// that helper drops any record whose protocol version differs — and a daemon
/// from another build is exactly as much a writer of this file as one from this
/// build. Version skew is a reason not to *talk* to it, not a reason to write
/// over its tickets.
///
/// A pid alone proves nothing (numbers get recycled), so the candidate's command
/// line is checked for the daemon flag. `/proc/<pid>/cmdline` is the only Linux
/// interface for that; when it cannot be read the answer is `None` (no evidence)
/// and the store lease is the last line of defence.
pub(super) fn daemon_owning_store_pid() -> Option<u32> {
    let raw = std::fs::read_to_string(aish_supervisor::daemon::sidecar_path()).ok()?;
    let info: aish_supervisor::daemon::DaemonInfo = serde_json::from_str(&raw).ok()?;
    // SAFETY: [Category 8 — FFI] `kill(pid, 0)` only probes for a live process;
    // it sends no signal.
    if unsafe { libc::kill(info.pid as i32, 0) } != 0 {
        return None;
    }
    let cmdline = std::fs::read(format!("/proc/{}/cmdline", info.pid)).ok()?;
    let is_daemon = cmdline
        .split(|byte| *byte == 0)
        .any(|arg| arg == b"--supervisor-daemon");
    is_daemon.then_some(info.pid)
}

/// How often a running shell re-checks that it still owns the store.
///
/// The probe costs a sidecar read plus two `/proc` accesses; a takeover needs a
/// person to start a daemon by hand, so five seconds is far finer than the event
/// it watches for.
pub(super) const STORE_GUARD_INTERVAL_SECS: u64 = 5;

/// Detect a store this process no longer owns.
///
/// The lease excludes other *shells*, and the opener refuses a store a daemon
/// already owned. Neither covers a daemon that appears later — started by hand,
/// or by a build that predates the lease — because a daemon takes no lease and
/// asks nobody. Writing then is exactly the two-writer corruption this whole
/// path exists to stop, so the check repeats while the shell runs and the first
/// daemon seen stops every later save.
#[derive(Default)]
pub(crate) struct StoreGuard {
    /// Unix seconds of the last probe; `0` means "never probed".
    pub(super) last_probe: AtomicU64,
    /// A daemon owns the store from here on.
    pub(super) superseded: AtomicBool,
    /// The takeover has already been shown to the person.
    pub(super) reported: AtomicBool,
    /// The daemon that took it, for the message. `0` = unknown.
    pub(super) owner_pid: AtomicU32,
}

impl StoreGuard {
    /// Whether this process may still write the store.
    ///
    /// The probe is throttled because it sits on the prompt loop's path; once a
    /// daemon is seen the answer is final (`false`) and free.
    pub(super) fn writable(&self) -> bool {
        if self.superseded.load(Ordering::Relaxed) {
            return false;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let last = self.last_probe.load(Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) < STORE_GUARD_INTERVAL_SECS {
            return true;
        }
        self.last_probe.store(now, Ordering::Relaxed);
        match daemon_owning_store_pid() {
            Some(pid) => {
                self.owner_pid.store(pid, Ordering::Relaxed);
                self.superseded.store(true, Ordering::Relaxed);
                false
            }
            None => true,
        }
    }

    /// `true` exactly once, when a takeover still needs to be reported.
    pub(super) fn take_notice(&self) -> bool {
        self.superseded.load(Ordering::Relaxed) && !self.reported.swap(true, Ordering::Relaxed)
    }

    /// The pid behind a takeover, when it was read.
    pub(super) fn owner_pid(&self) -> Option<u32> {
        match self.owner_pid.load(Ordering::Relaxed) {
            0 => None,
            pid => Some(pid),
        }
    }
}

/// One-shot reporting for a ticket store that cannot be written.
///
/// `persist` runs on every prompt iteration, so printing per failure would bury
/// the prompt. The fault is latched, reported once, and cleared by the first
/// write that succeeds — a recovery is silent, which is the right volume for
/// "it works again".
#[derive(Default)]
pub(crate) struct StoreWriteFault {
    pub(super) failed: AtomicBool,
    pub(super) reported: AtomicBool,
}

impl StoreWriteFault {
    /// Latch a failed write; the message itself is logged by the caller.
    pub(crate) fn record(&self) {
        self.failed.store(true, Ordering::Relaxed);
    }

    /// A write landed: forget the fault so a later one is reported afresh.
    pub(crate) fn clear(&self) {
        self.failed.store(false, Ordering::Relaxed);
        self.reported.store(false, Ordering::Relaxed);
    }

    /// `true` exactly once per fault episode, and only while it is active.
    pub(crate) fn take_report(&self) -> bool {
        self.failed.load(Ordering::Relaxed) && !self.reported.swap(true, Ordering::Relaxed)
    }
}
