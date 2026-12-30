use std::sync::Arc;

use aish_core::{WorkerBlocks, WorkerOutput};

use super::wire::*;
use crate::{DelegateHandoff, Runtime, Store, Supervisor};

// --- server ------------------------------------------------------------------

/// Everything the daemon loop needs, so tests can drive it without sockets.
pub struct DaemonState {
    pub supervisor: Arc<Supervisor>,
    pub runtime: Arc<Runtime>,
    pub store: Option<Store>,
    /// Shared worker output ring; the daemon's executors write into it and
    /// View responses read the tails out of it.
    pub output: WorkerOutput,
    /// Shared worker block ring: the structured twin of [`Self::output`].
    /// View responses carry its tails as `blocks_tail`.
    pub blocks: WorkerBlocks,
    /// The exploration plugin's controls. Lives here (not only in the pass loop)
    /// because two readers need the same answer: the loop decides whether to
    /// propose, and the View projection reports whether the plugin is on. A
    /// second copy would let the board say "on" while the loop was off.
    pub explore: Arc<crate::explore::ExploreControls>,
    /// The worker ladder this daemon dispatches on: the external agents found
    /// on this machine, in escalation order, with the consent `supervisor.
    /// autonomy` grants already applied.
    ///
    /// One instance, shared by every pass and read by the `View` projection.
    /// It used to be rebuilt per pass inside the worker factory, which had two
    /// consequences: a `PATH` scan per 500 ms tick, and a board that could not
    /// name the ladder at all — the panel only ever heard the *shell's* probe,
    /// and in daemon mode (the default, `supervisor.mode: auto`) that probe is
    /// never taken. Reading the dispatcher's own roster is also what makes the
    /// header honest: it can only name a rung that a ticket would really reach.
    pub agents: Arc<crate::escalate::EscalatingExecutor>,
}

impl DaemonState {
    /// Handle one request against the state. This is the whole server logic;
    /// the socket loop is transport only.
    pub fn handle(&self, request: &Request) -> ResponseBody {
        match request {
            Request::Ping => ResponseBody::yes(serde_json::json!({
                "version": PROTOCOL_VERSION,
                "pending": self.supervisor.view().pending_effects(),
            })),
            Request::Delegate { trigger } => {
                // Dedup: the same content-addressed trigger must not create a
                // second ticket while the first is still open. Comparing the
                // thread alone (as this check used to) refused every later
                // delegation in a session, including legitimate follow-ups
                // after the first ticket had ended.
                //
                // A re-delivery of the very same trigger id is answered here,
                // naming the ticket that carries it. Previously the caller got
                // a bare `No duplicate trigger` with no way to tell which
                // request it collided with, and had to hunt the board for it.
                // The same *text* under a second id is a different case with
                // the same answer, and `receive_with_tickets` reports it as a
                // `duplicate` effect itself.
                if let Some(ticket) = self
                    .supervisor
                    .open_ticket_carrying(&trigger.thread, &trigger.id)
                {
                    return self.persisted(ResponseBody::yes(
                        serde_json::to_value(DelegateHandoff::duplicate(&ticket))
                            .unwrap_or_default(),
                    ));
                }
                // Deliberately never `No`: the daemon accepted the request and
                // its *answer* is what the caller has to report. The intake can
                // still queue nothing — `Ignore` (the gate refused it) or
                // `Duplicate` (an open ticket already carries the same text) —
                // and the wire has to say so instead of answering "Yes" with a
                // decision string that reads like success.
                let outcome = self.supervisor.receive_with_tickets(trigger);
                self.persisted(ResponseBody::yes(
                    serde_json::to_value(DelegateHandoff::from_outcome(&outcome))
                        .unwrap_or_default(),
                ))
            }
            Request::AcceptPlan {
                thread,
                goal,
                steps,
            } => {
                if steps.is_empty() || steps.len() > 16 {
                    return ResponseBody::no("invalid plan size");
                }
                // An edge may name a step of this plan or a ticket already on
                // the board: the daemon is the side that knows the board, so the
                // external id space is resolved here. Plan ids stay strict —
                // everything else is refused whole with the edge named. Session
                // ids are excluded: a session is independent work, not a
                // prerequisite a new step can wait on (`hub::SESSION_ID_PREFIX`).
                let known: Vec<String> = self
                    .supervisor
                    .known_ticket_ids()
                    .into_iter()
                    .filter(|id| !id.starts_with(crate::hub::SESSION_ID_PREFIX))
                    .collect();
                if let Err(error) = crate::plan::validate_with_known(steps, &known) {
                    return ResponseBody::no(error.reason());
                }
                let created = self.supervisor.accept_plan(thread, goal, steps);
                self.persisted(ResponseBody::yes(serde_json::json!({"created": created})))
            }
            Request::Answer { ticket, text } => self.command(self.supervisor.answer(ticket, text)),
            Request::Converse { ticket, text } => {
                // The runtime owns the worker's control handle, so this is the
                // only place a follow-up can reach a process that is already
                // listening. `false` is an honest answer, not a failure: the
                // worker may be one-shot, may have exited, or may be unknown.
                let delivered = self.runtime.prompt(ticket, text);
                self.persisted(ResponseBody::yes(
                    serde_json::json!({ "delivered": delivered }),
                ))
            }
            Request::Say { ticket, text } => self.command(self.supervisor.say(ticket, text)),
            Request::Retry { ticket } => self.command(self.supervisor.retry(ticket)),
            Request::Accept { ticket } => self.command(self.supervisor.accept(ticket)),
            Request::Stop { ticket } => self.command(self.supervisor.stop(ticket)),
            Request::CreateSession {
                thread,
                goal,
                priority,
            } => match self.supervisor.create_session(thread, goal, *priority) {
                Ok(id) => self.persisted(ResponseBody::yes(serde_json::json!({ "session": id }))),
                Err(refusal) => self.persisted(ResponseBody::no(refusal.to_string())),
            },
            Request::ResumeSession { session } => match self.supervisor.resume_session(session) {
                Ok(id) => self.persisted(ResponseBody::yes(serde_json::json!({ "session": id }))),
                Err(refusal) => ResponseBody::no(refusal.to_string()),
            },
            Request::StopSession { session } => {
                // A listening worker is past its turn, so the token the
                // supervisor cancels reaches nobody; the runtime holds the handle
                // that does. Both are asked: a worker inside a turn needs the
                // token, and one that answered and stayed up needs the handle.
                self.runtime.stop_worker(session);
                self.command_session(self.supervisor.stop_session(session))
            }
            // A delete already cancelled the running turn before it dropped
            // the rows, so the state is written on success *and* on refusal:
            // the same rule as `StopSession`, for the same reason — a refused
            // delete must not leave the cancelled turn only in memory.
            Request::DeleteSession { session } => {
                self.command_session(self.supervisor.delete_session(session))
            }
            Request::Sessions => {
                let sessions = self.supervisor.sessions_overview();
                match serde_json::to_value(sessions) {
                    Ok(payload) => ResponseBody::yes(serde_json::json!({ "sessions": payload })),
                    Err(err) => ResponseBody::no(err.to_string()),
                }
            }
            Request::Decide {
                decision,
                approve,
                scope,
            } => {
                match self
                    .supervisor
                    .decide_with_scope(decision, *approve, *scope)
                {
                    Ok(()) => {
                        // An explicit human confirmation is coerced to Once;
                        // report the scope actually recorded, not the request.
                        let recorded_scope = self
                            .supervisor
                            .decision(decision)
                            .map(|decision| decision.scope)
                            .unwrap_or(*scope);
                        self.persisted(ResponseBody::yes(serde_json::json!({
                            "decision": decision,
                            "state": if *approve { "approved" } else { "denied" },
                            "scope": recorded_scope.as_str(),
                        })))
                    }
                    Err(err) => ResponseBody::no(err),
                }
            }
            Request::ProposeWatch { spec, why } => {
                match self.supervisor.propose_watch(spec.clone(), why.clone()) {
                    Ok(decision) => self.persisted(ResponseBody::yes(serde_json::json!({
                        "decision": decision,
                        "watch": spec.id,
                        "state": "pending",
                    }))),
                    Err(err) => ResponseBody::no(err),
                }
            }
            Request::Explore { enabled } => {
                // The ceiling is the configured policy: turning the plugin back
                // on after the file said `false` would make the config a lie.
                let allowed = self.explore.configured().enabled;
                let on = self.explore.set_enabled(*enabled && allowed);
                ResponseBody::yes(serde_json::json!({ "enabled": on, "allowed": allowed }))
            }
            Request::RecordCommand { ok } => {
                self.supervisor.record_command_outcome(*ok);
                ResponseBody::yes(serde_json::json!({}))
            }
            Request::ProactiveFeedback { signal, kind } => {
                let parsed = match kind.parse::<crate::proactive::ProactiveFeedbackKind>() {
                    Ok(kind) => kind,
                    Err(err) => return ResponseBody::no(err),
                };
                match self.supervisor.record_proactive_feedback(signal, parsed) {
                    Ok(()) => self.persisted(ResponseBody::yes(serde_json::json!({
                        "signal": signal,
                        "kind": kind,
                    }))),
                    Err(err) => ResponseBody::no(err),
                }
            }
            Request::SimulateProactiveSignal { signal } => {
                let signal_id = signal.id.clone();
                let decision = self.supervisor.observe_proactive_signal(signal.clone());
                self.persisted(ResponseBody::yes(serde_json::json!({
                    "signal": signal_id,
                    "decision": decision,
                })))
            }
            Request::RemoveWatch { watch } => {
                if self.supervisor.remove_watch(watch) {
                    self.persisted(ResponseBody::yes(serde_json::json!({ "watch": watch })))
                } else {
                    ResponseBody::no(format!("unknown watch: {watch}"))
                }
            }
            Request::Undo { auto } => {
                let now = crate::now_secs();
                match self.supervisor.undo_auto(auto, now) {
                    Ok(id) => {
                        self.persisted(ResponseBody::yes(serde_json::json!({ "decision": id })))
                    }
                    Err(err) => ResponseBody::no(err),
                }
            }
            Request::Schedule { timer } => {
                if timer.kind == crate::store::TimerKind::Goal
                    && (timer.id == "command" || timer.id.starts_with("command-"))
                {
                    return ResponseBody::no(
                        "goal timer id must not be 'command' or start with 'command-'".to_string(),
                    );
                }
                self.supervisor.schedule(timer.clone());
                self.persisted(ResponseBody::yes(serde_json::json!({"id": timer.id})))
            }
            Request::Unschedule { timer_id } => {
                // A typo is not a success: the payload says whether a timer
                // was actually removed, so the shell can print "no such
                // timer" instead of "unscheduled" for a job that will still
                // fire.
                let removed = self.supervisor.unschedule(timer_id);
                self.persisted(ResponseBody::yes(serde_json::json!({ "removed": removed })))
            }
            Request::Note { ticket, text } => {
                let id = if ticket.is_empty() {
                    self.supervisor.note_board(text.clone())
                } else {
                    self.supervisor.note_ticket(ticket, text.clone())
                };
                self.persisted(ResponseBody::yes(serde_json::json!({ "notice": id })))
            }
            Request::View => {
                let view = self.supervisor.view();
                let mut wire = ViewWire::from_with_output(&view, &self.output, &self.blocks)
                    .with_live(&self.supervisor, crate::now_secs());
                // The plugin's switch is the daemon's live policy, so the board
                // cannot claim "looking ahead" while the loop would refuse.
                wire.explore =
                    ExploreWire::new(&self.supervisor.explore_memory(), &self.explore.policy());
                // The ladder this daemon would dispatch on. Read from the
                // executor, not re-probed: `PATH` is process-global, so a second
                // scan could name a different binary than the one a ticket runs.
                wire.backends = self.agents.backend_chain();
                wire.proactive = ProactiveWire::from_supervisor(&self.supervisor);
                match serde_json::to_value(wire) {
                    Ok(payload) => ResponseBody::yes(payload),
                    Err(err) => ResponseBody::no(err.to_string()),
                }
            }
            Request::Shutdown => {
                self.persisted(ResponseBody::yes(serde_json::json!({ "bye": true })))
            }
        }
    }

    /// Single-writer persistence: every state change lands immediately, so a
    /// crash never loses more than the in-flight effects. Serialised against
    /// the periodic pass-loop save and every other request thread inside
    /// [`Supervisor::save`], so a concurrent saver cannot land an older
    /// snapshot last.
    fn persist(&self) -> Result<(), String> {
        let store = self
            .store
            .as_ref()
            .ok_or("supervisor store is unavailable")?;
        self.supervisor.save(store)
    }

    fn persisted(&self, response: ResponseBody) -> ResponseBody {
        match self.persist() {
            Ok(()) => response,
            Err(error) => {
                tracing::error!(%error, "supervisor daemon: save failed");
                ResponseBody::no(format!("failed to persist supervisor state: {error}"))
            }
        }
    }

    fn command(&self, result: Result<(), crate::Refusal>) -> ResponseBody {
        match result {
            Ok(()) => self.persisted(ResponseBody::yes(serde_json::json!({}))),
            // `Display`, not `Debug`: the wire string becomes the CHAT line a
            // person reads, and `NotApplicable("…")` is a debug shape.
            Err(refusal) => ResponseBody::no(refusal.to_string()),
        }
    }

    /// A session command: the same persistence rule as [`Self::command`], but
    /// a refusal does not undo the successful work the command already did
    /// (stopping a worker, dropping a queued effect), so the state is written
    /// either way — otherwise a refused resume could still leave an
    /// interrupted assignment on disk.
    fn command_session(&self, result: Result<(), crate::Refusal>) -> ResponseBody {
        self.persisted(match result {
            Ok(()) => ResponseBody::yes(serde_json::json!({})),
            Err(refusal) => ResponseBody::no(refusal.to_string()),
        })
    }
}
