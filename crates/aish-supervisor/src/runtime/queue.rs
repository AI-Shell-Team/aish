use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;

use super::pass::{Runtime, WorkerSlot};
use super::types::CancelToken;
use crate::worker_channel::WorkerControl;
use crate::Supervisor;

impl Runtime {
    /// Retire a worker's slot entry, but only if it is still that worker's.
    ///
    /// A watchdog reap cancels a turn and relaunches it, so two threads can
    /// briefly hold one ticket id. An unconditional `remove` let the cancelled
    /// thread delete the slot of the worker that replaced it, which made the
    /// runtime believe nothing was running while a model call was in flight.
    pub(super) fn release_slot(
        workers: &Arc<Mutex<HashMap<String, WorkerSlot>>>,
        ticket_id: &str,
        cancel: &CancelToken,
    ) {
        let mut guard = workers.lock();
        let is_ours = guard
            .get(ticket_id)
            .is_some_and(|slot| slot.cancel.same_as(cancel));
        if is_ours {
            guard.remove(ticket_id);
        }
    }

    /// Hand a person's new messages to a running child worker.
    ///
    /// Only a process-backed worker can take this: the control handle writes a
    /// `Steer` frame, and the child sends it to the model at its next step. An
    /// in-process turn has no handle — its executor polls the supervisor at
    /// each step instead — so returning here leaves the input unread for that
    /// poller rather than consuming it on a path that cannot deliver it.
    pub(super) fn steer_live_worker(&self, ticket_id: &str) {
        let control = {
            let workers = self.workers.lock();
            workers.get(ticket_id).and_then(|slot| slot.control.clone())
        };
        let Some(control) = control else {
            tracing::debug!(
                ticket = %ticket_id,
                "supervisor: no live control for a mid-turn message; it stays queued"
            );
            return;
        };
        let says = self.supervisor.take_mid_turn_says(ticket_id);
        if says.is_empty() {
            return;
        }
        // Hold the table across the writes: a turn that settles between a write
        // and the record would leave an id recovery cannot see.
        let mut steered = self.steered.lock();
        let pending = steered.entry(ticket_id.to_string()).or_default();
        for (id, text) in says {
            tracing::debug!(
                ticket = %ticket_id,
                "supervisor: handing a mid-turn message to the running worker"
            );
            pending.push(id.clone());
            if !control.steer(&id, &text) {
                // The turn ended between the pass's look and the write. Put the
                // input back where the person typed it; it was not delivered.
                pending.retain(|recorded| *recorded != id);
                self.supervisor.restore_mid_turn_says(ticket_id, &[id]);
            }
        }
        if pending.is_empty() {
            steered.remove(ticket_id);
        }
    }

    /// Mark what a turn delivered, and make the rest unread again in place.
    ///
    /// A steer is written before the child reaches its next step; a turn that
    /// ends first never sees it. The child reports the input ids it drained in
    /// its `finished` report, so the host can tell the two apart. A stopped turn
    /// drops its pending messages with the ticket; a failed one restores them.
    /// Restoring in place — not re-saying — keeps a later correction later.
    pub(super) fn recover_steers(
        supervisor: &Supervisor,
        workers: &Mutex<HashMap<String, WorkerSlot>>,
        steered: &Mutex<HashMap<String, Vec<String>>>,
        ticket_id: &str,
        cancelled: bool,
    ) {
        let pending = steered.lock().remove(ticket_id).unwrap_or_default();
        if pending.is_empty() || cancelled {
            return;
        }
        let delivered: Vec<String> = workers
            .lock()
            .get(ticket_id)
            .and_then(|slot| slot.control.as_ref())
            .map(|control| control.delivered())
            .unwrap_or_default();
        let undelivered: Vec<String> = pending
            .into_iter()
            .filter(|id| !delivered.contains(id))
            .collect();
        if !undelivered.is_empty() {
            supervisor.restore_mid_turn_says(ticket_id, &undelivered);
        }
    }

    /// Register the direct handle to a running worker's process.
    ///
    /// Called by an executor right after it spawns its child. Until then the
    /// only stop channel is the cooperative token, which a child that is stuck
    /// in its own model call cannot observe; with a handle, a `Cancel` also
    /// reaches the process itself.
    pub fn set_control(&self, ticket_id: &str, control: Arc<dyn WorkerControl>) {
        let cancel = {
            let mut guard = self.workers.lock();
            match guard.get_mut(ticket_id) {
                Some(slot) => {
                    slot.control = Some(Arc::clone(&control));
                    slot.cancel.is_cancelled()
                }
                None => return,
            }
        };
        // A stop that landed in the spawn window found no handle to signal, so
        // the child would keep running until the turn noticed its token. The
        // registration itself closes that window: an already-cancelled slot
        // stops the process the moment it becomes reachable.
        if cancel {
            control.cancel();
        }
    }

    /// Stop a worker this runtime still holds a handle to.
    ///
    /// The supervisor's own `stop_session` reaches a turn through the token it
    /// registered, which covers a worker that is inside a turn. A worker that
    /// answered and is still listening is past that: its turn returned, so the
    /// only thing still holding it up is the control handle in this runtime's
    /// slot. Without this entry a stop of a listening worker cancels a token
    /// nobody is polling and the process stays up.
    ///
    /// Returns whether a handle was there to cancel.
    pub fn stop_worker(&self, ticket_id: &str) -> bool {
        let control = {
            let guard = self.workers.lock();
            match guard.get(ticket_id) {
                Some(slot) => slot.control.clone(),
                None => return false,
            }
        };
        control.is_some_and(|control| {
            control.cancel();
            true
        })
    }

    /// Send the person another message to a running worker.
    ///
    /// Returns whether it reached a worker that can take one. A `false` is not an
    /// error: the worker is one-shot, has exited, or the ticket is unknown, and
    /// the caller falls back to dispatching a new ticket. It must never be
    /// reported as delivered — a follow-up that silently vanished reads to the
    /// person as a worker that ignored them.
    pub fn prompt(&self, ticket_id: &str, text: &str) -> bool {
        let control = {
            let guard = self.workers.lock();
            match guard.get(ticket_id) {
                Some(slot) => slot.control.clone(),
                None => return false,
            }
        };
        control.is_some_and(|control| control.prompt(text))
    }

    /// Signal a stop through every channel the worker has.
    ///
    /// The token first (an in-process turn polls it), then the process handle
    /// when one is registered. Both are idempotent, and a worker that already
    /// returned simply has no slot left to signal.
    pub(super) fn signal_cancel(&self, ticket_id: &str) {
        // The handle is cloned out so the lock is not held across `cancel()`,
        // which signals a child process and may block briefly.
        let (token, control) = {
            let guard = self.workers.lock();
            match guard.get(ticket_id) {
                Some(slot) => (slot.cancel.clone(), slot.control.clone()),
                None => return,
            }
        };
        token.cancel();
        if let Some(control) = control {
            control.cancel();
        }
    }

    /// Whether any worker thread is still running.
    pub fn any_running(&self) -> bool {
        self.workers.lock().values().any(|slot| slot.running)
    }

    /// Whether a worker is currently running for a ticket.
    pub fn is_running(&self, ticket_id: &str) -> bool {
        self.workers
            .lock()
            .get(ticket_id)
            .is_some_and(|slot| slot.running)
    }
}
