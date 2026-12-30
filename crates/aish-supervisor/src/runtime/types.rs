use std::sync::Arc;

use crate::domain::Report;

/// Asks a running worker to stop.
///
/// Stopping used to mean removing the runtime's bookkeeping entry, which freed
/// the slot while the worker kept burning a model call in the background: the
/// ticket said `stopped` and the work continued anyway. A token is the smallest
/// thing that lets the worker itself notice and exit, so the two cannot
/// disagree.
///
/// The token is cooperative by design. Nothing here can kill a thread; what it
/// can do is let every blocking point a worker has — the model stream, a shell
/// command, a child process — check one flag and return.
///
/// A turn whose expensive part is not a poll loop (a `spawn`ed model turn, a
/// child process waiting on a socket) registers a listener instead of polling:
/// [`CancelToken::on_cancel`] runs the listener on the thread that stops the
/// turn, so the stop is immediate rather than up to one poll interval late.
/// Polling alone was enough to *show* a stop and not enough to perform one.
#[derive(Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    /// What to do the moment a stop lands, in registration order.
    ///
    /// Shared, so a `CancelToken` clone registers and fires against the same
    /// list: the runtime hands the same token to the executor and keeps it in
    /// its slot map, and a stop must reach listeners registered through
    /// either handle.
    listeners: Arc<parking_lot::Mutex<Vec<CancelListener>>>,
}

type CancelListener = Arc<dyn Fn() + Send + Sync>;

impl std::fmt::Debug for CancelToken {
    /// `listeners` holds closures, so the derived form does not exist; the
    /// cancelled flag is the only part worth printing.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancelToken {
    /// A fresh, uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Run `listener` when the token is cancelled.
    ///
    /// An already-cancelled token runs it at once, so a stop that landed
    /// between "the worker started" and "the worker registered" is never lost.
    /// Listeners must be cheap and must not block on the supervisor: they are
    /// called with the state lock released, but still on a stop's own thread.
    pub fn on_cancel(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        // Registered under the same lock `cancel` fires with, so a stop cannot
        // slip between the flag check and the insert and never run it.
        let mut listeners = self.listeners.lock();
        if self.is_cancelled() {
            drop(listeners);
            listener();
            return;
        }
        listeners.push(listener);
    }

    /// Ask the worker to stop.
    pub fn cancel(&self) {
        // `swap` makes the listeners fire once: two stops (a person's, then the
        // watchdog's) must not cancel the same session twice.
        if self
            .cancelled
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let listeners: Vec<_> = self.listeners.lock().drain(..).collect();
        for listener in listeners {
            listener();
        }
    }

    /// Whether a stop was requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether both handles name the same stop switch.
    ///
    /// A ticket can be stopped and relaunched (the watchdog does exactly that),
    /// so two worker threads may exist for one ticket for a moment. A thread
    /// must only retire *its own* bookkeeping entry, or the cancelled turn
    /// would erase the slot of the worker that replaced it.
    pub fn same_as(&self, other: &CancelToken) -> bool {
        Arc::ptr_eq(&self.cancelled, &other.cancelled)
    }
}

/// How the runtime runs one assignment.
///
/// Implemented by the shell (which owns the LLM session) and by tests. It is
/// synchronous: an implementation blocks for the whole turn, and the caller is
/// responsible for running it somewhere that can afford to block.
pub trait Executor: Send + Sync {
    /// Run `prompt` for a ticket and return what the worker said.
    ///
    /// Returning `Err` means the worker could not run at all (no session, a
    /// spawn that panicked, every agent refusing); the runtime turns that into
    /// a failed report so the ticket still reaches a person instead of
    /// vanishing.
    ///
    /// `cancel` is the supervisor's stop request. A worker that notices it must
    /// stop promptly and return; its result is then discarded, because the
    /// ticket it belonged to is already over.
    fn run(&self, ticket_id: &str, prompt: &str, cancel: &CancelToken) -> Result<Delivery, String>;

    /// Tell the executor what the ticket's work was authorized to be about.
    ///
    /// The runtime holds the ticket; the executor's approval callback only holds
    /// a turn. Without this the callback cannot answer "is this action part of
    /// the task", so a MEDIUM call would be approved on its tier alone. The
    /// default does nothing, which keeps a test double trivial.
    fn set_mandate(&self, _ticket_id: &str, _scope: String, _acceptance: Vec<String>) {}

    /// Give the executor the ticket's project directory for this and later
    /// turns. The default does nothing so test doubles stay trivial.
    fn set_workdir(&self, _ticket_id: &str, _workdir: Option<std::path::PathBuf>) {}
}

/// One worker turn's result: what it said, and who said it.
///
/// The worker's name is carried out rather than looked up later because only
/// the executor knows it — the supervisor stopped deciding that the moment the
/// ladder was introduced. The panel shows it on the ticket's card, because
/// "why is this result wrong" is answered first by who produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    /// The worker's report.
    pub report: Report,
    /// `aish`, `claude`, `aish-exec`, … Empty when nothing ran.
    pub worker: String,
    /// The handoff text a successor session should start from.
    ///
    /// Present only when the turn ended because its context window was close to
    /// full (one ticket, one turn). The supervisor starts one fresh session
    /// for the same ticket with this text as its input, so the work continues
    /// instead of dying with the window. `None` means the turn ended on its own
    /// terms and nothing follows it.
    /// The handoff text is used only when a fresh session must continue work.
    pub relay: Option<String>,
    /// The worker's bounded final answer, separate from the one-line report.
    ///
    /// `report.summary` is for the board row; it must not replace evidence in
    /// the review card.
    pub result_body: Option<String>,
    /// Whether a worker answered and is still listening for another message.
    ///
    /// The supervisor marks the ticket `conversing` from this, which is what
    /// keeps the runtime slot — and with it the worker process — alive past the
    /// delivery. Without the flag the ticket reads as finished work and the
    /// worker is reaped, so the next message has nobody to reach.
    ///
    /// A bare `bool` rather than the handle: the executor keeps the handle (it
    /// owns the process), and the supervisor only has to know that the
    /// conversation is open.
    pub conversing: bool,
    /// Whether this turn actually executed a literal direct command. Completion
    /// handling may auto-end only such a turn, never an executor follow-up on a
    /// ticket that happened to start as a direct command.
    pub direct_command: bool,
}

impl Delivery {
    /// A delivery from the built-in loop.
    pub fn built_in(report: Report) -> Self {
        Self {
            report,
            worker: "aish".to_string(),
            relay: None,
            result_body: None,
            conversing: false,
            direct_command: false,
        }
    }

    /// A delivery that hands its work to a successor session.
    pub fn relayed(report: Report, worker: impl Into<String>, handoff: String) -> Self {
        Self {
            report,
            worker: worker.into(),
            relay: Some(handoff),
            result_body: None,
            conversing: false,
            direct_command: false,
        }
    }
}

/// What a pass did, for logging and tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassOutcome {
    /// Effects handed to the executor.
    pub dispatched: usize,
    /// Effects that could not start (no slot).
    pub deferred: usize,
}
