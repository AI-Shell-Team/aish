use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use aish_supervisor::worker_channel::{WorkerChannel, WorkerControl};

use super::{CANCEL_GRACE, CONVERSE_ENV, WORKER_ENV, WORKER_STATE_DIR_ENV};

/// One spawned child, from the supervisor's side.
///
/// Holds the child handle and the channel, and implements the supervisor's
/// [`WorkerControl`] so a session registry can stop it without knowing what a
/// process is.
pub struct ExecWorker {
    ticket: String,
    pid: u32,
    pub(super) child: Arc<Mutex<Option<Child>>>,
    channel: Arc<WorkerChannel>,
    /// Set once the child has been killed (or is known to be gone).
    ///
    /// Shared (`Arc`) because the reaper that enforces the cancel grace runs on
    /// its own thread and must observe the flag without borrowing the worker.
    killed_flag: Arc<AtomicBool>,
    /// Set once a grace-then-kill reaper has been started for this worker.
    ///
    /// A stop can reach the worker twice — once through the turn's token
    /// listener, once through the runtime's `WorkerControl` handle — and two
    /// reapers would only poll the same child twice. The flag makes the second
    /// one a no-op rather than a second thread.
    reaping: Arc<AtomicBool>,
}

impl ExecWorker {
    /// Ask the child to end its turn, and kill it if it does not.
    ///
    /// Called from the cancel watcher and from a person's Stop; idempotent.
    pub fn cancel_and_reap(&self) {
        self.channel.cancel();
        let deadline = Instant::now() + CANCEL_GRACE;
        loop {
            if let Some(child) = self.child.lock().as_mut() {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => {}
                    Err(_) => return,
                }
            } else {
                return;
            }
            if Instant::now() >= deadline {
                self.kill();
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The child's pid, for logs and for the board's session row.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The ticket this child is working on.
    pub fn ticket(&self) -> &str {
        &self.ticket
    }

    /// A shared handle on the "already killed" flag.
    fn killed_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.killed_flag)
    }
}

impl WorkerControl for ExecWorker {
    /// Ask the child to stop, then make sure it did.
    ///
    /// The runtime calls this from the pass loop, so it must return promptly:
    /// the grace period and the kill run on a short-lived thread. A worker that
    /// ignores the message therefore still dies, and the pass that dispatched
    /// the next ticket is never held up by the one being stopped.
    fn cancel(&self) {
        self.channel.cancel();
        if self.killed_flag.load(Ordering::SeqCst) {
            return;
        }
        // A stop can reach this worker through two channels (the turn's token
        // listener and the runtime's effect). One reaper is enough, and a
        // second thread polling one child would only add a race with the first.
        if self.reaping.swap(true, Ordering::SeqCst) {
            return;
        }
        let child = Arc::clone(&self.child);
        let killed = self.killed_flag();
        let pid = self.pid;
        std::thread::spawn(move || {
            let deadline = Instant::now() + CANCEL_GRACE;
            loop {
                if killed.load(Ordering::SeqCst) {
                    return;
                }
                let exited = {
                    let mut guard = child.lock();
                    match guard.as_mut() {
                        Some(process) => match process.try_wait() {
                            Ok(Some(_)) => true,
                            Ok(None) => false,
                            Err(_) => true,
                        },
                        None => true,
                    }
                };
                if exited {
                    return;
                }
                if Instant::now() >= deadline {
                    // The whole group, not only the launcher: a child that
                    // started something and then hung leaves that something
                    // running when only the pid is killed.
                    aish_supervisor::process::kill_group(pid);
                    killed.store(true, Ordering::SeqCst);
                    if let Some(process) = child.lock().as_mut() {
                        let _ = process.kill();
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
    }

    fn kill(&self) {
        if self.killed_flag.swap(true, Ordering::SeqCst) {
            return;
        }
        aish_supervisor::process::kill_group(self.pid);
        let mut guard = self.child.lock();
        if let Some(child) = guard.as_mut() {
            let _ = child.kill();
        }
    }

    /// Send a follow-up to a child that is waiting for one.
    ///
    /// `false` when the channel has nobody on the other end — the child was
    /// spawned one-shot, has exited, or was never up. The caller has to fall back
    /// to a new ticket in that case, so this must not report success it cannot
    /// deliver.
    fn prompt(&self, text: &str) -> bool {
        self.channel.prompt(text)
    }

    /// Hand the person's message to the running child turn.
    ///
    /// The child queues it and sends it to the model at its next step; a write
    /// that fails means the turn is already over, and the caller then keeps the
    /// input for the next turn instead of reporting it as delivered.
    fn steer(&self, id: &str, text: &str) -> bool {
        self.channel.steer(id, text)
    }

    /// Input ids the child reported draining in its last `finished` frame.
    ///
    /// The write only proves the child has the message; this proves the model
    /// saw it, which is what lets the host restore the rest.
    fn delivered(&self) -> Vec<String> {
        // A question ends the turn without a `finished` report; the question
        // frame carries the same proof of delivery.
        if let Some(report) = self.channel.finished() {
            return report.delivered;
        }
        self.channel.question_delivered()
    }
}

impl Drop for ExecWorker {
    fn drop(&mut self) {
        // A worker whose supervisor is gone must not keep spending tokens. The
        // channel is asked first: that is what makes the child end its turn on
        // its own, and it is the same request a stop makes.
        self.channel.cancel();
        let mut guard = self.child.lock();
        let Some(child) = guard.as_mut() else {
            // The turn already reaped it (`take` after `try_wait`). Its pid may
            // have been recycled by now, so nothing here may be signalled by
            // number.
            return;
        };
        // `try_wait` reaps an exited child as a side effect, which is exactly
        // what makes the group signal below safe to skip in that case.
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        if self.killed_flag.swap(true, Ordering::SeqCst) {
            return;
        }
        aish_supervisor::process::kill_group(self.pid);
        let _ = child.kill();
    }
}

/// Create `path` if absent and return its absolute, canonical form.
///
/// Used for directories handed to a child process, which resolves relative
/// paths from its own working directory.
fn absolute_dir(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(path)?;
    std::fs::canonicalize(path)
}

/// Spawn one worker child for `ticket`.
///
/// `program` is the binary that owns `--exec` — usually `Agent::self_executable`,
/// resolved by the caller so a test can point at a stub instead of the product.
/// The channel is bound *before* the spawn: a child that connects immediately
/// must find a listener waiting, not a race.
///
/// The child's output goes to a file in the ticket's scratch directory rather
/// than a pipe: a worker can print for half an hour, and an undrained pipe would
/// block it at 64 KiB.
///
/// `work_dir` is the effective project directory a ticket named, when it named
/// one. The child's cwd and `--exec-cwd` follow it; the log and other scratch
/// artifacts stay in `dir`, so the project tree is never polluted by worker
/// bookkeeping.
///
/// Both directories are created if absent and resolved to absolute paths
/// before the spawn. A relative scratch directory or relative work directory
/// would otherwise be reinterpreted by the child after `.current_dir` moved
/// it: the state directory would point at the wrong tree (losing the dialog)
/// and `--exec-cwd` would be resolved against the child's own cwd instead of
/// the supervisor's.
pub fn spawn_exec_worker(
    program: &Path,
    ticket: &str,
    prompt: &str,
    dir: &Path,
    work_dir: Option<&Path>,
    max_turns: u32,
    converse: bool,
) -> std::io::Result<(Arc<ExecWorker>, Arc<WorkerChannel>)> {
    let dir = absolute_dir(dir)?;
    let work_dir = match work_dir {
        Some(path) => Some(absolute_dir(path)?),
        None => None,
    };
    let channel = Arc::new(WorkerChannel::bind(ticket)?);
    let log_path = dir.join(".aish-worker.log");
    let log = std::fs::File::create(&log_path)?;
    let log_err = log.try_clone()?;
    let cwd = work_dir.as_deref().unwrap_or(dir.as_path());

    let mut command = Command::new(program);
    command
        // `--exec=<prompt>` rather than `--exec <prompt>`: a ticket prompt may
        // begin with `-` (often a quoted command), and clap would read that as
        // another flag and refuse to start — the ticket then failed as though
        // the worker were broken.
        .arg(format!("--exec={prompt}"))
        .arg("--exec-cwd")
        .arg(cwd)
        // The turn budget travels as argv, not a default: the child is a
        // separate process and cannot read this config, so a person who raised
        // `supervisor.max_turns` must see it applied to the child rung too.
        // Without this the child silently ran on the CLI default while the
        // in-process loop used the configured number.
        .arg("--exec-turns")
        .arg(max_turns.to_string())
        // The child starts in the effective project directory: a worker that
        // writes a relative path must land in the project tree (or, when no
        // directory was named, the ticket's scratch tree), never in the shell's.
        .current_dir(cwd)
        // The channel and the ticket travel in the environment; argv is
        // world-readable in the process list, and the rule that keeps every
        // other handoff out of argv is worth keeping uniform.
        .env(aish_supervisor::worker_channel::CHANNEL_ENV, channel.path())
        .env(aish_supervisor::worker_channel::TICKET_ENV, ticket)
        .env(WORKER_ENV, "1")
        .env(CONVERSE_ENV, if converse { "1" } else { "0" })
        .env(WORKER_STATE_DIR_ENV, &dir)
        // A worker must never start a PTY daemon or another supervisor: it is
        // one turn, and both would outlive it.
        .env("AISH_PTY_DAEMON", "0")
        .env_remove("AISH_SUPERVISOR_WORK_ROOT")
        // No terminal: the child must not inherit our stdin and then wait on a
        // prompt nobody will type into.
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        // Its own process group, so a Ctrl+C aimed at the shell does not reach
        // a worker that is already being stopped through the channel.
        .process_group(0);

    let child = aish_supervisor::worker_channel::spawn_retrying(&mut command)?;
    let pid = child.id();
    let worker = Arc::new(ExecWorker {
        ticket: ticket.to_string(),
        pid,
        child: Arc::new(Mutex::new(Some(child))),
        channel: Arc::clone(&channel),
        killed_flag: Arc::new(AtomicBool::new(false)),
        reaping: Arc::new(AtomicBool::new(false)),
    });
    Ok((worker, channel))
}

/// A per-ticket registry of running children.
///
/// The executor keeps one so a `WorkerControl` can be handed to a session
/// registry (or a test) without exposing the process machinery. Entries are
/// removed when their turn returns.
#[derive(Clone, Default)]
pub struct ExecWorkerTable {
    inner: Arc<Mutex<HashMap<String, Arc<ExecWorker>>>>,
}

impl ExecWorkerTable {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the worker for `ticket`.
    pub fn insert(&self, ticket: &str, worker: Arc<ExecWorker>) {
        self.inner.lock().insert(ticket.to_string(), worker);
    }

    /// Remove and hand back the worker for `ticket`.
    pub fn take(&self, ticket: &str) -> Option<Arc<ExecWorker>> {
        self.inner.lock().remove(ticket)
    }

    /// The worker for `ticket`, as the supervisor's control handle.
    pub fn control(&self, ticket: &str) -> Option<Arc<dyn WorkerControl>> {
        self.inner
            .lock()
            .get(ticket)
            .map(|worker| Arc::clone(worker) as Arc<dyn WorkerControl>)
    }

    /// How many children are live.
    pub fn len(&self) -> usize {
        self.inner.lock().len()
    }

    /// Whether no child is running.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Stop and drop every recorded worker.
    pub fn cancel_all(&self) {
        let workers: Vec<Arc<ExecWorker>> = self.inner.lock().drain().map(|(_, w)| w).collect();
        for worker in workers {
            worker.cancel_and_reap();
        }
    }
}
