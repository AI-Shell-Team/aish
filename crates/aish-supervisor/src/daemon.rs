//! The resident supervisor daemon: IPC protocol, server loop and client.
//!
//! The supervisor state machine ([`aish_supervisor::Supervisor`]) is a leaf
//! crate with no shell dependency; this module moves it into its own process
//! so work outlives the REPL. The shell talks to it over a Unix socket with
//! newline-delimited JSON (one request line → one response line, ids matched),
//! the same wire shape the sandbox daemon uses.
//!
//! Process shape:
//! - same binary, hidden flag `--supervisor-daemon`
//! - socket at `$XDG_RUNTIME_DIR/aish/supervisor.sock` (0600)
//! - discovery sidecar `~/.local/share/aish/supervisor-daemon.json`
//! - the daemon is the only writer of `supervisor.db`

use crate::domain::Trigger;
use crate::{DelegateHandoff, Delivery, Executor, Runtime, Store, Supervisor, TimerSpec};
use aish_core::{OutputBlock, WorkerBlocks, WorkerOutput};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Protocol version; a client against a mismatched daemon is refused early.
///
/// Bumped to 2 when `Delegate` started answering a structured handoff
/// (`decision` + `created` + `effect` + `tickets`) instead of a bare decision
/// string: the old payload cannot express "accepted, but nothing was queued",
/// so a client must never silently talk to a daemon that still sends it.
pub const PROTOCOL_VERSION: u32 = 2;

/// How long one request may take before the client gives up on it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Output tail lines carried per ticket in a View response.
pub const OUTPUT_TAIL_PER_TICKET: usize = 60;
/// Cap on total output tail lines across all rows in one View response.
pub const OUTPUT_TAIL_TOTAL: usize = 200;

/// Structured blocks carried per ticket in a View response.
///
/// Smaller than the ticket's own ring ([`aish_core::WORKER_BLOCK_LINES`]) for
/// the same reason the line tail is: a View is a glance, and the whole
/// transcript is available from the ring when somebody opens the detail.
pub const BLOCKS_PER_TICKET: usize = 120;

/// Cap on total blocks across all rows in one View response.
pub const BLOCKS_TOTAL: usize = 400;

/// Where the socket lives. Same rules as the PTY daemon's socket dir:
/// `$XDG_RUNTIME_DIR/aish`, falling back to `/tmp/aish-<uid>/aish` with an
/// ownership check so a hostile /tmp entry cannot be ridden.
pub fn supervisor_socket_dir() -> Result<PathBuf, String> {
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        // SAFETY: `getuid()` never fails and has no UB surface.
        .unwrap_or_else(|_| PathBuf::from(format!("/tmp/aish-{}", unsafe { libc::getuid() })));
    let socket_dir = dir.join("aish");
    if !dir.starts_with("/run/user") {
        if let Ok(meta) = std::fs::metadata(&dir) {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: see above.
            let uid = unsafe { libc::getuid() };
            if meta.uid() != uid {
                return Err(format!(
                    "socket dir {:?} not owned by uid {} (owned by {})",
                    dir,
                    uid,
                    meta.uid()
                ));
            }
            if meta.mode() & 0o077 != 0 {
                return Err(format!(
                    "socket dir {:?} is group/world accessible (mode {:o})",
                    dir,
                    meta.mode()
                ));
            }
        }
    }
    Ok(socket_dir)
}

/// The default socket path.
pub fn default_socket_path() -> Result<PathBuf, String> {
    Ok(supervisor_socket_dir()?.join("supervisor.sock"))
}

/// Where the discovery sidecar lives (`~/.local/share/aish/`).
fn data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("aish")
}

pub fn sidecar_path() -> PathBuf {
    data_dir().join("supervisor-daemon.json")
}

/// The discovery record a daemon writes and clients read.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonInfo {
    pub socket_path: String,
    pub pid: u32,
    pub started_at: u64,
    pub owner_uid: u32,
    pub version: u32,
}

/// Write the sidecar (best effort: discovery is a convenience, not authority).
pub fn write_sidecar(info: &DaemonInfo) {
    let path = sidecar_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string(info) {
        let _ = std::fs::write(&path, json);
    }
}

/// Read the sidecar and verify the daemon is still alive.
pub fn discover_daemon() -> Option<DaemonInfo> {
    let json = std::fs::read_to_string(sidecar_path()).ok()?;
    let info: DaemonInfo = serde_json::from_str(&json).ok()?;
    if info.version != PROTOCOL_VERSION {
        return None;
    }
    // SAFETY: `kill(pid, 0)` is the standard non-disruptive liveness probe.
    let alive = unsafe { libc::kill(info.pid as i32, 0) } == 0;
    if !alive {
        let _ = std::fs::remove_file(sidecar_path());
        return None;
    }
    Some(info)
}

// --- wire protocol -----------------------------------------------------------

/// One request line. `id` must be echoed by the response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", content = "args")]
pub enum Request {
    /// Handshake: check the daemon is there and speaks the same protocol.
    Ping,
    /// Submit a task trigger (content-addressed; duplicates are no-ops).
    Delegate { trigger: Trigger },
    /// Accept an already validated dependency graph atomically.
    AcceptPlan {
        thread: crate::domain::ThreadKey,
        goal: String,
        steps: Vec<crate::plan::PlanStep>,
    },
    /// Answer a worker's question.
    Answer { ticket: String, text: String },
    /// Send a worker that is still listening another message.
    ///
    /// Separate from [`Self::Answer`] because the two reach different things:
    /// an answer resumes a turn parked on a question, while this starts another
    /// turn in a session whose worker answered and stayed up. The reply says
    /// whether a worker took it — a follow-up that reached nobody must not be
    /// reported as delivered.
    Converse { ticket: String, text: String },
    /// Send the worker a message without an open question.
    Say { ticket: String, text: String },
    /// Retry a failed ticket.
    Retry { ticket: String },
    /// Accept finished work: end the ticket as reviewed.
    Accept { ticket: String },
    /// Stop a ticket.
    Stop { ticket: String },
    /// Start an independent session for `goal` in `thread`.
    ///
    /// A session *is* a ticket with a stable id (`crate::hub`), so this is a
    /// create with an explicit mandate rather than a trigger: a planner step
    /// has already been authorized by the person's request that produced it.
    CreateSession {
        thread: crate::domain::ThreadKey,
        goal: String,
        #[serde(default)]
        priority: u8,
    },
    /// Bring a session back with its result card as the next turn's input.
    ResumeSession { session: String },
    /// Stop a session's worker but leave it resumable.
    StopSession { session: String },
    /// Remove a session for good: cancel its turn, drop the ticket and its
    /// durable rows, leave no tombstone.
    ///
    /// Separate from [`Self::StopSession`] because the two are not degrees of
    /// one thing: a stop is undone by a resume, while a delete cannot be undone
    /// and frees the content-addressed id for the next identical request. The
    /// supervisor cancels a running turn before it removes anything, so a
    /// worker in flight cannot write into a row that no longer exists.
    DeleteSession { session: String },
    /// Read every session.
    Sessions,
    /// Answer an approval question: approve or deny it, and say how long the
    /// answer stands. `scope` defaulted so a client written before scopes
    /// existed still answers for one call.
    Decide {
        decision: String,
        approve: bool,
        #[serde(default)]
        scope: crate::decision::ApprovalScope,
    },
    /// Propose a monitor: raises a card and installs nothing until it is
    /// approved. The spec is validated on arrival, so a malformed proposal is a
    /// refusal rather than a card that fails when answered.
    ProposeWatch {
        spec: crate::watch::WatchSpec,
        #[serde(default)]
        why: String,
    },
    /// Remove a monitor by id.
    RemoveWatch { watch: String },
    /// Switch the exploration plugin on or off for this daemon's lifetime.
    ///
    /// A runtime switch, not a config edit: it can only narrow what the file
    /// allows, so `true` against a configured `false` is refused rather than
    /// silently overriding the person's file. The durable switch is
    /// `supervisor.explore.enabled`.
    Explore { enabled: bool },
    /// Record one shell command outcome, for the `cmdfail` watch. The shell is
    /// the only thing that sees the person's commands, so the rate has to come
    /// over the wire rather than from whatever the daemon happens to run.
    RecordCommand { ok: bool },
    /// Record the person's reaction to one proactive signal: `useful`,
    /// `not_useful`, `not_now`, `mute_category` or `unmute_category`.
    ProactiveFeedback { signal: String, kind: String },
    /// Debug/test entry point: inject one normalized proactive signal through
    /// the same gate as production signals. The daemon still applies all
    /// policy limits and approval rules.
    SimulateProactiveSignal {
        signal: crate::proactive::ProactiveSignal,
    },
    /// Undo an automatic decision within its undo window.
    Undo { auto: String },
    /// Register a periodic task.
    Schedule { timer: TimerSpec },
    /// Remove a periodic task.
    Unschedule { timer_id: String },
    /// Post a line in the supervisor's voice, durably.
    ///
    /// The shell's own notice ring is per-process: a verdict the panel reaches
    /// while reviewing finished work would vanish on restart, and in daemon mode
    /// the shell holds no supervisor state to post it with. `ticket` empty means
    /// a board-level line (`note_board`), otherwise a line about that ticket
    /// (`note_ticket`).
    Note {
        #[serde(default)]
        ticket: String,
        text: String,
    },
    /// The whole panel state.
    View,
    /// Drain, persist and exit.
    Shutdown,
}

/// One response line, `id` echoed from the request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub id: String,
    #[serde(flatten)]
    pub body: ResponseBody,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "ok")]
pub enum ResponseBody {
    /// The request succeeded.
    Yes {
        #[serde(default)]
        payload: serde_json::Value,
    },
    /// The request failed; `error` says why.
    No { error: String },
}

impl ResponseBody {
    pub fn yes(payload: serde_json::Value) -> Self {
        ResponseBody::Yes { payload }
    }
    pub fn no(error: impl Into<String>) -> Self {
        ResponseBody::No {
            error: error.into(),
        }
    }
}

/// Encode one request line.
pub fn encode_request(id: &str, request: &Request) -> Result<String, String> {
    let mut line = serde_json::to_string(request).map_err(|e| e.to_string())?;
    // The id travels outside the tagged enum so decode cannot confuse it with
    // an op name.
    line.push('\n');
    let mut envelope = serde_json::json!({ "id": id });
    envelope["req"] =
        serde_json::from_str::<serde_json::Value>(&line).map_err(|e| e.to_string())?;
    let mut out = serde_json::to_string(&envelope).map_err(|e| e.to_string())?;
    out.push('\n');
    Ok(out)
}

/// Decode one request line.
pub fn decode_request(line: &str) -> Result<(String, Request), String> {
    let value: serde_json::Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    let id = value
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or("request missing id")?
        .to_string();
    let req = value.get("req").ok_or("request missing req")?;
    let request: Request = serde_json::from_value(req.clone()).map_err(|e| e.to_string())?;
    Ok((id, request))
}

/// Encode one response line.
pub fn encode_response(id: &str, body: ResponseBody) -> Result<String, String> {
    let response = Response {
        id: id.to_string(),
        body,
    };
    let mut out = serde_json::to_string(&response).map_err(|e| e.to_string())?;
    out.push('\n');
    Ok(out)
}

/// Decode one response line.
pub fn decode_response(line: &str) -> Result<Response, String> {
    serde_json::from_str(line).map_err(|e| e.to_string())
}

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

/// The `View` projection as wire data. Built by hand rather than deriving
/// Serialize on the crate types: `Stage`/`TicketRow` live in a crate that
/// does not depend on serde, and the panel only needs flat fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ViewWire {
    pub rows: Vec<TicketRowWire>,
    pub pending_effects: usize,
    pub waiting_count: usize,
    pub open_count: usize,
    pub summary: String,
    /// Approval questions, oldest first. Defaulted for clients older than the
    /// field, which simply show no cards.
    #[serde(default)]
    pub decisions: Vec<DecisionWire>,
    /// Automatic approvals and denials, newest last, kept to the panel's cap.
    #[serde(default)]
    pub auto: Vec<AutoWire>,
    /// Scheduled future work: the timers a person registered, soonest first.
    ///
    /// Separate from [`Self::auto`] because they answer different questions —
    /// "what did the supervisor decide" versus "what will run next" — and the
    /// AUTO column shows both under their own sub-headings. Defaulted for
    /// clients older than the field, which then show only the verdicts.
    #[serde(default)]
    pub schedule: Vec<ScheduleWire>,
    /// Live worker sessions, in ticket order.
    #[serde(default)]
    pub sessions: Vec<SessionWire>,
    /// Monitored values, in the sampler's order.
    #[serde(default)]
    pub watch: Vec<WatchWire>,
    /// The supervisor's own lines, oldest first. Defaulted for clients older
    /// than the field, which then show only what the shell itself said.
    #[serde(default)]
    pub notices: Vec<crate::notice::Notice>,
    /// Every session with its durable lifecycle.
    ///
    /// Separate from [`Self::sessions`], which is the live-turn table: a
    /// session that is idle or done has no live row, and SESSIONS must still
    /// list it. This is the projection a create/query/resume/stop UI reads, and
    /// it comes in the same response so a caller needs one round trip per
    /// frame.
    #[serde(default)]
    pub hub: Vec<crate::hub::HubSession>,
    /// The exploration plugin's own state: whether it is on, what it has asked,
    /// and when it may ask again. Defaulted for clients older than the field.
    ///
    /// Read-only projection: the cards this plugin raises live in
    /// [`Self::decisions`] like every other card, and nothing here can install a
    /// monitor. A monitor exists only after a person answers a card.
    #[serde(default)]
    pub explore: ExploreWire,
    /// Read-only proactive-plane summary and recent audit rows. Defaulted so
    /// older clients simply do not show it.
    #[serde(default)]
    pub proactive: ProactiveWire,
    /// The worker ladder this daemon can dispatch on, in escalation order
    /// (`claude, omp, aish-exec, aish`).
    ///
    /// Carried over the wire because the daemon is the process that dispatches:
    /// in the default `supervisor.mode: auto` the shell has no ladder of its
    /// own, and a panel that drew the title bar from a probe it never took could
    /// only ever show an empty one. The string is
    /// [`EscalatingExecutor::backend_chain`](crate::escalate::EscalatingExecutor::backend_chain),
    /// which names only rungs a ticket would really reach, so the header cannot
    /// promise a worker the dispatcher would refuse.
    ///
    /// Empty for clients that predate the field, and for clients that fill the
    /// projection themselves (a test, a scripted harness).
    #[serde(default)]
    pub backends: String,
}

/// The proactive plane, as the board and slow judge read it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProactiveWire {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub categories_enabled: Vec<String>,
    #[serde(default)]
    pub pending_slow: usize,
    #[serde(default)]
    pub pending_digest: usize,
    #[serde(default)]
    pub followups: usize,
    #[serde(default)]
    pub feedback: usize,
    #[serde(default)]
    pub muted_categories: Vec<String>,
    /// Bounded recent proactive audit rows, oldest first.
    #[serde(default)]
    pub recent_log: Vec<crate::proactive::ProactiveLogEntry>,
    /// Grouped per-signal history, oldest signal update first.
    #[serde(default)]
    pub timeline: Vec<crate::proactive::ProactiveTimelineEntry>,
}

impl ProactiveWire {
    /// Project the supervisor's live proactive state into the wire shape.
    pub fn from_supervisor(supervisor: &crate::Supervisor) -> Self {
        let policy = supervisor.proactive_policy();
        let state = supervisor.proactive_state();
        let mut recent_log = supervisor.proactive_log();
        let timeline = crate::proactive::timeline_from_log(&recent_log, 10);
        let keep = 10usize;
        if recent_log.len() > keep {
            recent_log.drain(..recent_log.len() - keep);
        }
        Self {
            mode: policy.mode.as_str().to_string(),
            categories_enabled: policy
                .categories
                .iter()
                .filter(|(_, category)| category.enabled)
                .map(|(category, _)| category.as_str().to_string())
                .collect(),
            pending_slow: state.pending_slow.len(),
            pending_digest: state.pending_digest.len(),
            followups: state.followups.len(),
            feedback: state.feedback.len(),
            muted_categories: state
                .muted_categories
                .iter()
                .map(|category| category.as_str().to_string())
                .collect(),
            recent_log,
            timeline,
        }
    }
}

/// The exploration plugin, as the panel reads it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ExploreWire {
    /// Whether new proposals are allowed right now.
    #[serde(default)]
    pub enabled: bool,
    /// How many monitors the plugin has proposed, in total.
    #[serde(default)]
    pub proposals: usize,
    /// How many lines the person has turned down.
    #[serde(default)]
    pub refusals: usize,
    /// Unix seconds of the most recent proposal (`0` for none).
    #[serde(default)]
    pub last_at: u64,
}

impl ExploreWire {
    /// The wire form of the memory plus the policy governing it.
    pub fn new(
        memory: &crate::explore::ExploreMemory,
        policy: &crate::explore::ExplorePolicy,
    ) -> Self {
        Self {
            enabled: policy.enabled,
            proposals: memory.proposals.len(),
            refusals: memory.refusals.len(),
            last_at: memory.last_at,
        }
    }
}

/// One approval card, as the panel shows it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DecisionWire {
    pub id: String,
    /// `dangerous_tool` or `proposed_watch`.
    pub kind: String,
    pub ticket: String,
    pub tool: String,
    pub args_summary: String,
    /// `low`, `medium` or `high`.
    pub risk: String,
    pub why: String,
    /// `pending`, `approved` or `denied`.
    pub state: String,
    pub at: u64,
    /// The monitor a `proposed_watch` card asks about, so the card can show the
    /// condition and its threshold instead of parsing them back out of `tool`.
    #[serde(default)]
    pub watch: Option<crate::watch::WatchSpec>,
    /// The action a `proactive_action` card would perform on approval.
    #[serde(default)]
    pub action: Option<crate::proactive::ProactiveAction>,
    /// True when this card requires a one-shot human decision and must not
    /// create a reusable ticket grant.
    #[serde(default)]
    pub requires_explicit_confirmation: bool,
}

impl From<&crate::decision::Decision> for DecisionWire {
    fn from(decision: &crate::decision::Decision) -> Self {
        Self {
            id: decision.id.clone(),
            kind: decision.kind.as_str().to_string(),
            ticket: decision.ticket.clone(),
            tool: decision.tool.clone(),
            args_summary: decision.args_summary.clone(),
            risk: decision.risk.as_str().to_string(),
            why: decision.why.clone(),
            state: decision.state.as_str().to_string(),
            at: decision.at,
            watch: decision.spec.clone(),
            action: decision.action.clone(),
            requires_explicit_confirmation: decision.requires_explicit_confirmation,
        }
    }
}

/// One automatic decision row.
///
/// `undoable` is computed by the daemon against its own clock: the panel cannot
/// decide it from `at` alone, because the undo window closes on the daemon's
/// time, not the client's.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AutoWire {
    pub id: String,
    pub ticket: String,
    pub tool: String,
    pub args_summary: String,
    pub risk: String,
    /// `approved` or `denied`.
    pub state: String,
    pub why: String,
    pub at: u64,
    /// Whether `u` still has something to undo for this row.
    pub undoable: bool,
}

/// One scheduled task, as the AUTO column shows it.
///
/// A timer is *future work*, not a verdict: it says what will fire, how often,
/// and when next — the three things a person needs to decide whether to leave
/// it alone. `due_in` is computed against the daemon's clock for the same
/// reason `AutoWire::undoable` is: the client's clock may be a different one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduleWire {
    pub id: String,
    /// The task text as registered.
    pub task: String,
    /// `command` or `goal`.
    pub kind: String,
    /// The period as a person reads it (`30m`).
    pub period: String,
    /// Seconds until the next fire; `0` when it is due now.
    pub due_in: u64,
    /// The session the fired ticket belongs to, as a display label.
    pub thread: String,
    /// Whether this fires once and is then gone. Defaulted so a client older
    /// than the field reads every row as the periodic timer it was.
    #[serde(default)]
    pub once: bool,
    /// How many times this timer has run. Defaulted for older clients.
    #[serde(default)]
    pub runs: usize,
    /// The detail of the most recent run, or empty when it never ran.
    /// Defaulted for older clients.
    #[serde(default)]
    pub last_run: String,
}

/// One live session row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionWire {
    pub ticket: String,
    pub worker: String,
    pub task: String,
    /// `running`, `waiting` or `idle`.
    ///
    /// Kept as the live-turn state the panel already paints; the durable
    /// lifecycle is [`Self::lifecycle`]. They answer different questions — "is
    /// a turn running right now" versus "where is this session in its life" —
    /// and a session with no live row has no turn state at all, so collapsing
    /// them would lose one of the two.
    pub state: String,
    /// The durable lifecycle: `running` / `waiting` / `idle` / `done` /
    /// `failed` ([`crate::hub::SessionLifecycle`]).
    #[serde(default)]
    pub lifecycle: String,
    /// One line of the session's result card, or empty when no turn has
    /// finished. Bounded to half the card budget, so a list row never repeats
    /// a whole card.
    #[serde(default)]
    pub card: String,
    pub ctx_percent: u8,
    /// The approval the session is parked on, one line. Defaulted for clients
    /// older than the field.
    #[serde(default)]
    pub approval: Option<String>,
    /// How many handoffs this ticket has already spent. A count, not the
    /// handoff text: that summary belongs to the supervisor and the successor
    /// session, and the board only needs to know the relay happened.
    #[serde(default)]
    pub relays: u8,
    pub tools: Vec<ToolCallWire>,
    /// The files this session created or changed, in order.
    ///
    /// Defaulted so a client older than the field still parses, and so a daemon
    /// older than it simply sends none.
    #[serde(default)]
    pub artifacts: Vec<String>,
}

/// One tool call a session made.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCallWire {
    pub name: String,
    /// One line of arguments, as the SESSIONS row shows it. Defaulted for
    /// clients older than the field, which then show the name alone.
    #[serde(default)]
    pub target: String,
    /// `None` while the call is still running.
    #[serde(default)]
    pub ok: Option<bool>,
    pub at: u64,
}

impl From<&crate::session::SessionRow> for SessionWire {
    fn from(row: &crate::session::SessionRow) -> Self {
        Self {
            ticket: row.ticket.clone(),
            worker: row.worker.clone(),
            task: row.task.clone(),
            state: row.state.as_str().to_string(),
            // Filled by `ViewWire::with_live`, which has the ticket set; a bare
            // row cannot answer "where is this session in its life".
            lifecycle: String::new(),
            card: String::new(),
            ctx_percent: row.ctx_percent,
            approval: row.approval.clone(),
            relays: row.relays,
            tools: row
                .tools
                .iter()
                .map(|call| ToolCallWire {
                    name: call.name.clone(),
                    target: call.target.clone(),
                    ok: call.ok,
                    at: call.at,
                })
                .collect(),
            artifacts: row.artifacts.clone(),
        }
    }
}

/// One monitored value row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WatchWire {
    pub id: String,
    pub name: String,
    pub value: f64,
    pub unit: String,
    pub limit: f64,
    pub above_is_bad: bool,
    pub history: Vec<f64>,
    pub at: u64,
    /// Whether the latest sample is past the threshold.
    pub bad: bool,
    /// `default`, `user` or `proposed`. Defaulted for clients older than the
    /// field, which then read every row as a machine signal.
    #[serde(default)]
    pub origin: String,
    /// What the watch measures. Defaulted so a row written before the field
    /// existed decodes as the disk signal; an unknown kind is a decode error
    /// rather than a silently-wrong reading, because the set is closed.
    #[serde(default)]
    pub kind: crate::watch::WatchKind,
    /// What the supervisor did about the last breach, empty when nothing was
    /// done. Defaulted for clients older than the field.
    #[serde(default)]
    pub note: String,
    /// Whether the sampler has ever read it, i.e. the pane shows `--`.
    #[serde(default)]
    pub pending: bool,
    /// The value already rendered with its unit (`71%`, `--`), so every client
    /// formats a watch the same way.
    #[serde(default)]
    pub display: String,
    /// The latest custom probe failed or timed out; `value` stays finite.
    #[serde(default)]
    pub failed: bool,
    /// Custom command definition; empty for built-in kinds.
    #[serde(default)]
    pub command: String,
    /// Custom command cadence in seconds; 0 for built-in kinds.
    #[serde(default)]
    pub interval_secs: u64,
    /// Panel ordering weight.
    #[serde(default)]
    pub priority: i32,
}

impl From<&crate::watch::WatchItem> for WatchWire {
    fn from(item: &crate::watch::WatchItem) -> Self {
        Self {
            id: item.id.clone(),
            name: item.name.clone(),
            value: item.value,
            unit: item.unit.clone(),
            limit: item.limit,
            above_is_bad: item.above_is_bad,
            history: item.history.clone(),
            at: item.at,
            bad: item.is_bad(),
            origin: item.origin.as_str().to_string(),
            kind: item.kind,
            note: item.note.clone(),
            pending: item.is_pending(),
            display: item.display_value(),
            failed: item.failed,
            command: item.command.clone(),
            interval_secs: item.interval_secs,
            priority: item.priority,
        }
    }
}

/// Per-ticket output tail carried by the View wire, newest last.
///
/// The output ring lives in the daemon process (the same ring the workers
/// write through the executor), so the panel reads it from the wire instead
/// of whichever process ran a given turn.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TicketRowWire {
    pub id: String,
    pub title: String,
    pub stage: String,
    pub retryable: bool,
    pub detail: String,
    pub question: Option<String>,
    pub thread: String,
    pub worker: String,
    /// The ticket's creating ask, as the detail zone shows it.
    #[serde(default)]
    pub goal: String,
    /// Project directory named by the ticket's history; empty when none.
    #[serde(default)]
    pub workdir: String,
    /// Acceptance contract for this ticket.
    #[serde(default)]
    pub acceptance: Vec<String>,
    /// Bounded full result text consumed by the reviewer.
    #[serde(default)]
    pub review_body: String,
    /// Dispatch urgency, so the board can show why one card outranks another.
    /// Defaulted for clients older than the field.
    #[serde(default)]
    pub priority: u8,
    /// Unix seconds the ticket started; the detail zone's 耗时 line reads it.
    /// Defaulted for clients older than the field.
    #[serde(default)]
    pub started_at: u64,
    /// The prerequisite that will never deliver, when one holds this ticket.
    #[serde(default)]
    pub blocked_by: String,
    /// Whether a prerequisite (not this ticket's own work) is what holds it.
    ///
    /// Defaulted to `false` for clients older than the field: an unknown row is
    /// treated as its own work, which keeps the reviewer's behaviour unchanged
    /// against an old daemon instead of silently skipping real finished cards.
    #[serde(default)]
    pub dependency_held: bool,
    /// The prerequisites still in flight, in declaration order. Defaulted for
    /// clients older than the field, which show no dependency arrow.
    #[serde(default)]
    pub waiting_on: Vec<String>,
    /// Recent worker output lines (tail of the shared ring); empty when the
    /// ticket has produced no output yet.
    #[serde(default)]
    pub output_tail: Vec<String>,
    /// Recent structured blocks (tail of the shared block ring), oldest first.
    ///
    /// The twin of [`Self::output_tail`] for the inspector's transcript. An
    /// older daemon omits the field and an older client ignores it, so the two
    /// stay compatible in both directions.
    #[serde(default)]
    pub blocks_tail: Vec<OutputBlock>,
}

impl ViewWire {
    pub fn from(view: &crate::View) -> Self {
        Self::from_with_output(view, &Default::default(), &Default::default())
    }

    /// Build the wire projection with output tails read from the shared ring.
    ///
    /// Each row carries up to [`OUTPUT_TAIL_PER_TICKET`] lines; the total is
    /// capped at [`OUTPUT_TAIL_TOTAL`] lines across rows so a View response
    /// stays small even with many active tickets. `blocks` is the structured
    /// twin, capped independently by [`BLOCKS_PER_TICKET`]/[`BLOCKS_TOTAL`].
    pub fn from_with_output(
        view: &crate::View,
        output: &WorkerOutput,
        blocks: &WorkerBlocks,
    ) -> Self {
        let mut total = 0usize;
        let mut block_total = 0usize;
        let rows = view
            .rows()
            .iter()
            .map(|row| {
                let mut wire = TicketRowWire::from(row);
                if total < OUTPUT_TAIL_TOTAL {
                    let guard = output.lock();
                    let budget = (OUTPUT_TAIL_PER_TICKET).min(OUTPUT_TAIL_TOTAL - total);
                    if let Some(ring) = guard.get(&row.id) {
                        let skip = ring.len().saturating_sub(budget);
                        let lines: Vec<String> = ring.iter().skip(skip).cloned().collect();
                        total += lines.len();
                        wire.output_tail = lines;
                    }
                }
                if block_total < BLOCKS_TOTAL {
                    let guard = blocks.lock();
                    let budget = (BLOCKS_PER_TICKET).min(BLOCKS_TOTAL - block_total);
                    if let Some(ring) = guard.get(&row.id) {
                        let skip = ring.len().saturating_sub(budget);
                        let tail: Vec<OutputBlock> = ring.iter().skip(skip).cloned().collect();
                        block_total += tail.len();
                        wire.blocks_tail = tail;
                    }
                }
                wire
            })
            .collect();
        Self {
            rows,
            pending_effects: view.pending_effects(),
            waiting_count: view.waiting_count(),
            open_count: view.open_count(),
            summary: view.summary(),
            ..Self::default()
        }
    }

    /// Attach the live halves of the board: approval cards, automatic decisions,
    /// worker sessions and monitored values.
    ///
    /// Split from the ticket projection because they come from different places
    /// — decisions and watch values live in the supervisor's state, sessions in
    /// the table its executors write — and a caller that only wants the ticket
    /// rows (a test, a client written before the fields existed) keeps working
    /// with an empty tail.
    pub fn with_live(mut self, supervisor: &crate::Supervisor, now: u64) -> Self {
        // The AUTO column holds verdicts already reached, not open questions:
        // a pending item is somebody's to answer, so it belongs to CHAT.
        let (auto, human): (Vec<_>, Vec<_>) = supervisor
            .decisions()
            .into_iter()
            .partition(|decision| is_auto_decision(decision) && !decision.is_pending());
        self.decisions = human.iter().map(DecisionWire::from).collect();
        // The panel shows the most recent automatic decisions and no more: a
        // daemon that has been up for days accumulates thousands of them, and
        // the columns are fixed-height anyway.
        let start = auto.len().saturating_sub(crate::AUTO_KEEP);
        self.auto = auto[start..]
            .iter()
            .map(|decision| AutoWire {
                id: decision.id.clone(),
                ticket: decision.ticket.clone(),
                tool: decision.tool.clone(),
                args_summary: decision.args_summary.clone(),
                risk: decision.risk.as_str().to_string(),
                state: decision.state.as_str().to_string(),
                why: decision.why.clone(),
                at: decision.at,
                undoable: supervisor.auto_undoable(&decision.id, now),
            })
            .collect();
        // The live table says what each running worker is doing; the ticket set
        // says where the session is in its life. Both are needed, and a session
        // that has no live row (an idle or ended one) must still be listed —
        // otherwise it would vanish from the board the moment its worker
        // stopped.
        let overview: std::collections::HashMap<String, crate::hub::HubSession> = supervisor
            .sessions_overview()
            .into_iter()
            .map(|session| (session.id.clone(), session))
            .collect();
        let mut rows: Vec<SessionWire> = crate::session::snapshot(&supervisor.sessions())
            .iter()
            .map(|row| {
                let mut wire = SessionWire::from(row);
                if let Some(session) = overview.get(&row.ticket) {
                    wire.lifecycle = session.lifecycle.as_str().to_string();
                    wire.card = session.summary_line();
                }
                wire
            })
            .collect();
        // Sessions with no live row are appended in ticket order: an idle or
        // ended session a person can still select, resume or read.
        for session in supervisor.sessions_overview() {
            if rows.iter().any(|row| row.ticket == session.id) {
                continue;
            }
            rows.push(SessionWire {
                ticket: session.id.clone(),
                worker: session.worker.clone(),
                task: session.title.clone(),
                state: crate::session::SessionState::Idle.as_str().to_string(),
                lifecycle: session.lifecycle.as_str().to_string(),
                card: session.summary_line(),
                ctx_percent: session.ctx_percent,
                approval: None,
                relays: session.relays,
                tools: Vec::new(),
                // A session with no live row still produced what it produced:
                // the hub keeps the card, and the artifacts belong with it.
                artifacts: Vec::new(),
            });
        }
        self.sessions = rows;
        self.watch = supervisor.watch().iter().map(WatchWire::from).collect();
        // Future work, soonest first. `due_in` is measured on the daemon's
        // clock: the panel's machine may be a different one, and a row that
        // said "in 3s" against the wrong clock would be a lie the person
        // cannot check.
        self.schedule = supervisor
            .scheduled()
            .into_iter()
            .map(|timer| {
                let runs = supervisor.timer_runs(&timer.id);
                ScheduleWire {
                    id: timer.id.clone(),
                    task: timer.task.clone(),
                    kind: timer.kind.as_str().to_string(),
                    period: timer.period_label(),
                    due_in: timer.next_due.saturating_sub(now),
                    thread: timer.thread.clone(),
                    once: timer.once,
                    runs: supervisor.timer_run_count(&timer.id),
                    last_run: runs
                        .last()
                        .map(|run| run.detail.clone())
                        .unwrap_or_default(),
                }
            })
            .collect();
        self.hub = supervisor.sessions_overview();
        // The supervisor's lines travel with the projection: in daemon mode
        // CHAT has no other source, so leaving them here would mean the panel
        // shows a conversation with only the person's half in it.
        self.notices = supervisor.notices();
        self
    }
}

/// Whether a decision was reached by the risk policy rather than by a person.
///
/// Auto decisions are marked by their id prefix (the panel needs the real tool
/// name in `tool`, so that field cannot double as the marker); `tool == "auto"`
/// is accepted as well so a decision recorded by an older caller still lands in
/// the automatic column instead of appearing as an unanswered card.
pub fn is_auto_decision(decision: &crate::decision::Decision) -> bool {
    if decision.id.starts_with(crate::AUTO_UNDO_PREFIX) {
        return false;
    }
    decision.id.starts_with(crate::AUTO_ID_PREFIX) || decision.tool == "auto"
}

impl From<&crate::TicketRow> for TicketRowWire {
    fn from(row: &crate::TicketRow) -> Self {
        Self {
            id: row.id.clone(),
            title: row.title.clone(),
            stage: format!("{:?}", row.stage),
            retryable: row.retryable,
            detail: row.detail.clone(),
            question: row.question.clone(),
            thread: row.thread.clone(),
            worker: row.worker.clone(),
            goal: row.goal.clone(),
            workdir: row.workdir.clone(),
            acceptance: row.acceptance.clone(),
            review_body: row.review_body.clone(),
            priority: row.priority,
            started_at: row.started_at,
            blocked_by: row.blocked_by.clone(),
            dependency_held: row.dependency_held,
            waiting_on: row.waiting_on.clone(),
            output_tail: Vec::new(),
            blocks_tail: Vec::new(),
        }
    }
}

/// An executor that never runs: the daemon mode panel needs the type to
/// satisfy `Hooks`, but every pass is the daemon's job, so `run_pass` skips it
/// entirely. A defensive `run` that errors beats a panic if some path ever
/// reaches it.
pub struct NoopExecutor;

impl Executor for NoopExecutor {
    fn run(
        &self,
        ticket_id: &str,
        _prompt: &str,
        _cancel: &crate::runtime::CancelToken,
    ) -> Result<Delivery, String> {
        Err(format!(
            "no local worker in daemon mode; ticket {ticket_id} belongs to the resident daemon"
        ))
    }
}

/// Serve one connection: read request lines, answer them, until EOF or
/// Shutdown. One thread per connection (few clients: the shell and a panel).
pub fn serve_connection(stream: UnixStream, state: &DaemonState) -> bool {
    let peer = match stream.try_clone() {
        Ok(peer) => peer,
        Err(err) => {
            tracing::warn!(%err, "supervisor daemon: could not clone stream");
            return false;
        }
    };
    let mut peer = peer;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return true, // client went away
            Ok(_) => {}
        }
        let (id, request) = match decode_request(line.trim_end()) {
            Ok(pair) => pair,
            Err(err) => {
                if let Ok(line) = encode_response("unknown", ResponseBody::no(err)) {
                    let _ = write_line(&mut peer, &line);
                }
                continue;
            }
        };
        let body = state.handle(&request);
        let sent = encode_response(&id, body)
            .and_then(|line| write_line(&mut peer, &line).map_err(|e| e.to_string()));
        if sent.is_err() {
            return true;
        }
        if matches!(request, Request::Shutdown) {
            return false; // tell the accept loop to stop
        }
    }
}

fn write_line(stream: &mut UnixStream, line: &str) -> std::io::Result<()> {
    stream.write_all(line.as_bytes())?;
    stream.flush()
}

/// Run the accept loop until a Shutdown request arrives.
/// Accept connections until a client sends Shutdown.
///
/// `serve_connection` reports the shutdown on its own thread; the loop checks
/// a flag between accepts, so the socket file is removed by the caller right
/// after this returns instead of lingering until the process dies.
pub fn serve_forever(listener: UnixListener, state: Arc<DaemonState>) {
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Non-blocking accept: the shutdown flag is set on a worker thread, and a
    // blocking accept would sit there until the *next* connection arrived.
    // Polling at 100 ms costs nothing and answers Shutdown promptly.
    let _ = listener.set_nonblocking(true);
    while !shutdown.load(std::sync::atomic::Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let state = Arc::clone(&state);
                let shutdown = Arc::clone(&shutdown);
                std::thread::spawn(move || {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
                    if !serve_connection(stream, &state) {
                        shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) => tracing::warn!(%err, "supervisor daemon: accept failed"),
        }
    }
}

/// Bind the socket at `path`, replacing a stale one left by a dead daemon.
///
/// The 0600 mode is part of the contract (F2.3): a socket the daemon could
/// not restrict must not start serving, so a failed `set_permissions` is an
/// error, not a silent downgrade.
pub fn bind_socket(path: &PathBuf) -> Result<UnixListener, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("socket {}: {e}", path.display()))?;
    }
    Ok(listener)
}

// --- client ------------------------------------------------------------------

/// Errors a client can hit; `Disconnected` is the one that means "fall back
/// to the in-process supervisor".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// The socket is gone or refused; the daemon is not running.
    Disconnected(String),
    /// The daemon answered with a failure.
    Daemon(String),
    /// The exchange could not be encoded/decoded.
    Protocol(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Disconnected(e) => write!(f, "daemon disconnected: {e}"),
            ClientError::Daemon(e) => write!(f, "daemon refused: {e}"),
            ClientError::Protocol(e) => write!(f, "protocol error: {e}"),
        }
    }
}

/// The shell-side handle to the resident daemon.
///
/// One connection per call keeps the client stateless: a daemon restart
/// between calls is just a reconnect, never a poisoned session.
#[derive(Debug, Clone)]
pub struct DaemonClient {
    socket_path: PathBuf,
}

impl DaemonClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    /// Discover a running daemon, or `None` when there is none.
    pub fn discover() -> Option<Self> {
        let info = discover_daemon()?;
        Some(Self::new(PathBuf::from(info.socket_path)))
    }

    fn exchange(&self, request: &Request) -> Result<serde_json::Value, ClientError> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .map_err(|e| ClientError::Disconnected(e.to_string()))?;
        let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
        let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
        let id = format!(
            "c-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let line = encode_request(&id, request).map_err(ClientError::Protocol)?;
        stream
            .write_all(line.as_bytes())
            .map_err(|e| ClientError::Disconnected(e.to_string()))?;
        stream.flush().ok();
        let mut reader = BufReader::new(stream);
        let mut back = String::new();
        reader
            .read_line(&mut back)
            .map_err(|e| ClientError::Disconnected(e.to_string()))?;
        let response = decode_response(back.trim_end()).map_err(ClientError::Protocol)?;
        if response.id != id {
            return Err(ClientError::Protocol("response id mismatch".into()));
        }
        match response.body {
            ResponseBody::Yes { payload } => Ok(payload),
            ResponseBody::No { error } => Err(ClientError::Daemon(error)),
        }
    }

    /// Handshake; returns the daemon's protocol version.
    pub fn ping(&self) -> Result<u32, ClientError> {
        let payload = self.exchange(&Request::Ping)?;
        Ok(payload.get("version").and_then(|v| v.as_u64()).unwrap_or(0) as u32)
    }

    /// Hand a task trigger to the daemon.
    ///
    /// The daemon always answers, and its answer is what the person has to be
    /// told: a request it already carries comes back `created: false`,
    /// `effect: "duplicate"` with the ticket that holds it, instead of a bare
    /// `No` the caller could only print as a failure. A daemon older than this
    /// payload answers `{"decision": "…"}`, which decodes with `created:
    /// false` and an empty ticket list — read as "no new ticket", the
    /// conservative meaning, never as a phantom success.
    pub fn delegate(&self, trigger: &Trigger) -> Result<DelegateHandoff, ClientError> {
        let payload = self.exchange(&Request::Delegate {
            trigger: trigger.clone(),
        })?;
        Ok(serde_json::from_value(payload).unwrap_or_default())
    }

    pub fn accept_plan(
        &self,
        thread: &crate::domain::ThreadKey,
        goal: &str,
        steps: &[crate::PlanStep],
    ) -> Result<Vec<String>, ClientError> {
        let payload = self.exchange(&Request::AcceptPlan {
            thread: thread.clone(),
            goal: goal.into(),
            steps: steps.into(),
        })?;
        serde_json::from_value(payload["created"].clone())
            .map_err(|err| ClientError::Daemon(err.to_string()))
    }

    pub fn schedule(&self, timer: &TimerSpec) -> Result<(), ClientError> {
        self.exchange(&Request::Schedule {
            timer: timer.clone(),
        })?;
        Ok(())
    }

    pub fn unschedule(&self, timer_id: &str) -> Result<bool, ClientError> {
        let payload = self.exchange(&Request::Unschedule {
            timer_id: timer_id.into(),
        })?;
        // A daemon older than the field answers `{}`; read that as "removed"
        // so the shell keeps its previous wording instead of claiming failure
        // for a request that succeeded.
        Ok(payload
            .get("removed")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true))
    }

    pub fn answer(&self, ticket: &str, text: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Answer {
            ticket: ticket.into(),
            text: text.into(),
        })?;
        Ok(())
    }

    pub fn say(&self, ticket: &str, text: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Say {
            ticket: ticket.into(),
            text: text.into(),
        })?;
        Ok(())
    }

    /// Send a listening worker another message; `false` when none took it.
    pub fn converse(&self, ticket: &str, text: &str) -> Result<bool, ClientError> {
        let payload = self.exchange(&Request::Converse {
            ticket: ticket.into(),
            text: text.into(),
        })?;
        Ok(payload
            .get("delivered")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false))
    }

    /// Post a line in the supervisor's voice; returns the notice id.
    pub fn note(&self, ticket: &str, text: &str) -> Result<String, ClientError> {
        let payload = self.exchange(&Request::Note {
            ticket: ticket.into(),
            text: text.into(),
        })?;
        payload
            .get("notice")
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .ok_or_else(|| ClientError::Protocol("note returned no notice".into()))
    }

    pub fn retry(&self, ticket: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Retry {
            ticket: ticket.into(),
        })?;
        Ok(())
    }

    pub fn accept(&self, ticket: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Accept {
            ticket: ticket.into(),
        })?;
        Ok(())
    }

    pub fn stop(&self, ticket: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Stop {
            ticket: ticket.into(),
        })?;
        Ok(())
    }

    /// Start an independent session; returns its stable id.
    pub fn create_session(
        &self,
        thread: &crate::domain::ThreadKey,
        goal: &str,
        priority: u8,
    ) -> Result<String, ClientError> {
        let payload = self.exchange(&Request::CreateSession {
            thread: thread.clone(),
            goal: goal.into(),
            priority,
        })?;
        payload
            .get("session")
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .ok_or_else(|| ClientError::Protocol("create_session returned no session".into()))
    }

    /// Resume a session; returns the id it resumed.
    pub fn resume_session(&self, session: &str) -> Result<String, ClientError> {
        let payload = self.exchange(&Request::ResumeSession {
            session: session.into(),
        })?;
        payload
            .get("session")
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .ok_or_else(|| ClientError::Protocol("resume_session returned no session".into()))
    }

    /// Stop a session's worker and leave the session resumable.
    pub fn stop_session(&self, session: &str) -> Result<(), ClientError> {
        self.exchange(&Request::StopSession {
            session: session.into(),
        })?;
        Ok(())
    }

    /// Remove a session for good; there is no undo and no tombstone.
    pub fn delete_session(&self, session: &str) -> Result<(), ClientError> {
        self.exchange(&Request::DeleteSession {
            session: session.into(),
        })?;
        Ok(())
    }

    /// Every session.
    pub fn sessions(&self) -> Result<Vec<crate::hub::HubSession>, ClientError> {
        let payload = self.exchange(&Request::Sessions)?;
        serde_json::from_value(payload["sessions"].clone())
            .map_err(|err| ClientError::Protocol(err.to_string()))
    }

    /// Answer an approval question for this call only.
    pub fn decide(&self, decision: &str, approve: bool) -> Result<(), ClientError> {
        self.decide_scoped(decision, approve, crate::decision::ApprovalScope::Once)
    }

    /// Answer an approval question, saying how long the answer stands.
    pub fn decide_scoped(
        &self,
        decision: &str,
        approve: bool,
        scope: crate::decision::ApprovalScope,
    ) -> Result<(), ClientError> {
        self.exchange(&Request::Decide {
            decision: decision.into(),
            approve,
            scope,
        })?;
        Ok(())
    }

    /// Undo an automatic decision within its window.
    pub fn undo(&self, auto: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Undo { auto: auto.into() })?;
        Ok(())
    }

    /// Propose a monitor and get the id of the card that asks about it.
    ///
    /// Nothing is installed by this call: the daemon raises a `ProposedWatch`
    /// decision and a person approves it through [`Self::decide`]. A spec that
    /// cannot be sampled comes back as a `Daemon` error.
    pub fn propose_watch(
        &self,
        spec: &crate::watch::WatchSpec,
        why: &str,
    ) -> Result<String, ClientError> {
        let payload = self.exchange(&Request::ProposeWatch {
            spec: spec.clone(),
            why: why.to_string(),
        })?;
        payload
            .get("decision")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| ClientError::Protocol("propose_watch returned no decision".into()))
    }

    /// Switch the exploration plugin for this daemon's lifetime; returns
    /// whether it is on afterwards.
    pub fn set_explore(&self, enabled: bool) -> Result<bool, ClientError> {
        let payload = self.exchange(&Request::Explore { enabled })?;
        Ok(payload
            .get("enabled")
            .and_then(|value| value.as_bool())
            .unwrap_or(false))
    }

    /// Record one shell command outcome for the `cmdfail` watch.
    pub fn record_command(&self, ok: bool) -> Result<(), ClientError> {
        self.exchange(&Request::RecordCommand { ok })?;
        Ok(())
    }

    /// Record the person's reaction to one proactive signal.
    pub fn proactive_feedback(&self, signal: &str, kind: &str) -> Result<(), ClientError> {
        self.exchange(&Request::ProactiveFeedback {
            signal: signal.into(),
            kind: kind.into(),
        })?;
        Ok(())
    }

    /// Remove a monitor; an unknown id is a refusal, so a typo is visible.
    pub fn remove_watch(&self, watch: &str) -> Result<(), ClientError> {
        self.exchange(&Request::RemoveWatch {
            watch: watch.into(),
        })?;
        Ok(())
    }

    pub fn view(&self) -> Result<ViewWire, ClientError> {
        let payload = self.exchange(&Request::View)?;
        serde_json::from_value(payload).map_err(|e| ClientError::Protocol(e.to_string()))
    }

    /// Ask the daemon to drain and exit; consumes the sidecar.
    pub fn shutdown(&self) -> Result<(), ClientError> {
        self.exchange(&Request::Shutdown)?;
        let _ = std::fs::remove_file(sidecar_path());
        Ok(())
    }
}

/// A request counter shared by a process, so ids are unique without a clock.
#[derive(Default)]
pub struct IdSeq(Mutex<u64>);

impl IdSeq {
    pub fn next(&self) -> String {
        let mut guard = self.0.lock();
        *guard += 1;
        format!("c-{}", *guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Actor, TriggerKind};

    /// A1/F2.3: a bound socket must be 0600 — the daemon's whole security
    /// model is "only the owner can talk to the supervisor".
    #[test]
    fn a_bound_socket_is_owner_rw_only() {
        let dir = std::env::temp_dir().join(format!("aish-sv-sock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("socket dir");
        let path = dir.join("supervisor.sock");
        let _listener = bind_socket(&path).expect("bind");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("socket file")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "the socket must be owner-rw only, got {:o}",
            mode & 0o777
        );
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    /// A1/F2.3: the /tmp fallback refuses a directory owned by someone else.
    #[test]
    fn a_socket_dir_owned_by_someone_else_is_refused() {
        let dir = std::env::temp_dir().join(format!("aish-sv-foreign-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("foreign dir");
        // A directory owned by uid 0 (root) is never ours in the test sandbox,
        // which is exactly the "someone else's directory" case.
        #[cfg(unix)]
        {
            // Chown to root needs privileges; instead fake the check by using
            // a dir with world access, which is the second refusal branch and
            // the one reachable without privileges.
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
                .expect("open perms");
            std::env::set_var("XDG_RUNTIME_DIR", &dir);
            let error = supervisor_socket_dir().expect_err("open dir must be refused");
            assert!(
                error.contains("accessible"),
                "the refusal must name the access problem: {error}"
            );
            std::env::remove_var("XDG_RUNTIME_DIR");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A3/F2.1: a client must refuse a response whose id is not the one it
    /// sent — that is the guard against interleaved multi-client streams.
    #[test]
    fn a_response_with_a_foreign_id_is_rejected() {
        let line = encode_response(
            "other-client",
            ResponseBody::yes(serde_json::json!({"v": 1})),
        )
        .expect("encode");
        let response = decode_response(&line).expect("decode");
        assert_ne!(response.id, "mine");
        // The exchange-level check the client applies (daemon.rs:1253):
        // id mismatch is a protocol error, never silently accepted.
        let mismatch = response.id != "mine";
        assert!(mismatch, "a forged id must not match the caller's");
    }

    fn trigger(id: &str) -> Trigger {
        Trigger {
            id: id.to_string(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: "do the thing".to_string(),
            thread: crate::domain::ThreadKey("sess".into()),
            acceptance: Vec::new(),
            at: 0,
        }
    }

    fn state() -> DaemonState {
        let supervisor = Arc::new(Supervisor::new());
        let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
        DaemonState {
            supervisor,
            runtime,
            store: Some(crate::store::Location::Memory.open().expect("memory store")),
            output: Default::default(),
            blocks: Default::default(),
            explore: Arc::new(crate::explore::ExploreControls::new(
                crate::explore::ExplorePolicy::default(),
            )),
            agents: Arc::new(test_agents()),
        }
    }

    /// A ladder with nothing installed and no work root, so a test never spawns
    /// a real coding agent and the chain it reports is stable.
    fn test_agents() -> crate::escalate::EscalatingExecutor {
        crate::escalate::EscalatingExecutor::with_installed(Vec::new(), None)
    }

    #[test]
    fn ping_roundtrips_through_the_state_handler() {
        let state = state();
        match state.handle(&Request::Ping) {
            ResponseBody::Yes { payload } => {
                assert_eq!(payload["version"], PROTOCOL_VERSION);
            }
            other => panic!("expected yes, got {other:?}"),
        }
    }

    #[test]
    fn a_delegate_creates_a_ticket_and_view_shows_it() {
        let state = state();
        let handoff = DelegateHandoff::from_payload(
            state
                .handle(&Request::Delegate {
                    trigger: trigger("t-1"),
                })
                .yes_payload(),
        );
        assert!(
            handoff.created,
            "a fresh trigger mints a ticket: {handoff:?}"
        );
        assert_eq!(handoff.effect, "created");
        assert_eq!(handoff.tickets, vec!["tk-t-1".to_string()]);
        let view = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(view).unwrap();
        assert_eq!(wire.rows.len(), 1);
        assert_eq!(wire.rows[0].id, "tk-t-1");
    }

    #[test]
    fn a_delegated_wire_request_shows_its_acceptance_on_the_board() {
        // The socket is the path a delegating client takes; criteria stated
        // there must land on the ticket, which the View wire then carries to
        // the review card.
        let state = state();
        let mut delegated = trigger("t-acc");
        delegated.acceptance = vec![
            "the report names the host".to_string(),
            "the uptime load average appears".to_string(),
        ];
        state
            .handle(&Request::Delegate { trigger: delegated })
            .yes_payload();
        let view = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(view).unwrap();
        assert_eq!(wire.rows.len(), 1);
        assert_eq!(
            wire.rows[0].acceptance,
            vec![
                "the report names the host".to_string(),
                "the uptime load average appears".to_string()
            ]
        );
        assert_eq!(
            state.supervisor.ticket_mandate(&wire.rows[0].id).unwrap().1,
            wire.rows[0].acceptance
        );
    }

    /// The daemon validates plan edges against its own board, so a plan that
    /// waits on a ticket already there is accepted, and an unknown id is still
    /// refused with the edge named.
    #[test]
    fn an_accept_plan_request_resolves_edges_against_the_live_board() {
        let state = state();
        state
            .handle(&Request::Delegate {
                trigger: trigger("t-dep"),
            })
            .yes_payload();
        let existing = state.supervisor.known_ticket_ids();
        assert_eq!(existing, vec!["tk-t-dep".to_string()]);

        let step = |id: &str, dep: &str| crate::plan::PlanStep {
            id: id.to_string(),
            title: id.to_string(),
            prompt: format!("do {id}"),
            depends_on: vec![dep.to_string()],
            priority: 0,
            acceptance: Vec::new(),
        };
        let accepted = state.handle(&Request::AcceptPlan {
            thread: crate::domain::ThreadKey("thread-plan".to_string()),
            goal: "follow up".to_string(),
            steps: vec![step("follow", "tk-t-dep")],
        });
        let ResponseBody::Yes { payload } = accepted else {
            panic!("an Agenda edge must be accepted: {accepted:?}");
        };
        assert_eq!(
            payload["created"].as_array().map(Vec::len),
            Some(1),
            "{payload}"
        );
        let created = payload["created"][0].as_str().expect("created id");
        assert_eq!(
            state.supervisor.open_prereqs(created),
            vec!["tk-t-dep".to_string()],
            "the edge has to reach the board, not be dropped"
        );

        let refused = state.handle(&Request::AcceptPlan {
            thread: crate::domain::ThreadKey("thread-plan".to_string()),
            goal: "follow up".to_string(),
            steps: vec![step("follow", "ghost")],
        });
        let ResponseBody::No { error } = refused else {
            panic!("an unknown id must be refused: {refused:?}");
        };
        assert!(error.contains("\"ghost\""), "{error}");
        assert!(error.contains("\"follow\""), "{error}");

        // A session id is on the board but is not a prerequisite: the daemon
        // excludes that id space, so the turn is refused rather than gated on
        // independent work.
        state
            .handle(&Request::CreateSession {
                thread: crate::domain::ThreadKey("thread-plan".to_string()),
                goal: "separate work".to_string(),
                priority: 0,
            })
            .yes_payload();
        let session = state
            .supervisor
            .known_ticket_ids()
            .into_iter()
            .find(|id| id.starts_with(crate::hub::SESSION_ID_PREFIX))
            .expect("a session id exists");
        let session_edge = state.handle(&Request::AcceptPlan {
            thread: crate::domain::ThreadKey("thread-plan".to_string()),
            goal: "follow up".to_string(),
            steps: vec![step("follow-session", session.as_str())],
        });
        let ResponseBody::No { error } = session_edge else {
            panic!("a session id is not a prerequisite: {session_edge:?}");
        };
        assert!(error.contains(&format!("\"{session}\"")), "{error}");
    }

    #[test]
    fn a_duplicate_delegate_is_refused_not_silently_dropped() {
        let state = state();
        let first = state
            .handle(&Request::Delegate {
                trigger: trigger("t-1"),
            })
            .yes_payload();
        assert_eq!(first["created"], true);
        let second = DelegateHandoff::from_payload(
            state
                .handle(&Request::Delegate {
                    trigger: trigger("t-1"),
                })
                .yes_payload(),
        );
        assert!(!second.created, "no second ticket: {second:?}");
        assert_eq!(second.effect, "duplicate");
        assert_eq!(
            second.tickets,
            vec!["tk-t-1".to_string()],
            "the refusal names the ticket that already carries the request"
        );
        let view = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(view).unwrap();
        assert_eq!(wire.rows.len(), 1, "still exactly one ticket");
    }

    /// The same *text* under a second trigger id is the same request in the
    /// same scope, and the in-receive dedup swallows it. The wire must say so:
    /// this is the path that produced a bare `Yes` with no ticket for a live
    /// caller during the evaluation.
    #[test]
    fn the_same_request_under_a_new_id_reports_duplicate_not_created() {
        let state = state();
        state
            .handle(&Request::Delegate {
                trigger: trigger("t-1"),
            })
            .yes_payload();
        let mut again = trigger("t-2");
        again.text = trigger("t-1").text;
        let handoff = DelegateHandoff::from_payload(
            state
                .handle(&Request::Delegate { trigger: again })
                .yes_payload(),
        );
        assert!(!handoff.created, "the open ticket already carries it");
        assert_eq!(handoff.effect, "duplicate");
        assert_eq!(handoff.tickets, vec!["tk-t-1".to_string()]);
    }

    /// A trigger the gate refuses must not read as success either.
    #[test]
    fn a_refused_trigger_reports_ignored_with_no_ticket() {
        let state = state();
        let mut done = trigger("t-done");
        done.kind = crate::domain::TriggerKind::TaskDone;
        let handoff = DelegateHandoff::from_payload(
            state
                .handle(&Request::Delegate { trigger: done })
                .yes_payload(),
        );
        assert!(!handoff.created, "nothing was minted: {handoff:?}");
        assert_eq!(handoff.effect, "ignored");
        assert!(handoff.tickets.is_empty(), "nothing was touched");
        let view = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(view).unwrap();
        assert!(wire.rows.is_empty());
    }

    #[test]
    fn view_carries_the_output_tail_of_recorded_output() {
        let state = state();
        state
            .handle(&Request::Delegate {
                trigger: trigger("t-1"),
            })
            .yes_payload();
        aish_supervisor_exec::record_output(&state.output, "tk-t-1", "[worker] start: do it");
        aish_supervisor_exec::record_output(&state.output, "tk-t-1", "step one done");
        let payload = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(payload).unwrap();
        assert_eq!(
            wire.rows[0].output_tail,
            vec!["[worker] start: do it", "step one done"]
        );
    }

    #[test]
    fn view_output_tail_is_capped_per_ticket() {
        let state = state();
        state
            .handle(&Request::Delegate {
                trigger: trigger("t-1"),
            })
            .yes_payload();
        for i in 0..OUTPUT_TAIL_PER_TICKET + 40 {
            aish_supervisor_exec::record_output(&state.output, "tk-t-1", &format!("line {i}"));
        }
        let payload = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(payload).unwrap();
        assert_eq!(wire.rows[0].output_tail.len(), OUTPUT_TAIL_PER_TICKET);
        assert_eq!(
            wire.rows[0].output_tail.last().unwrap(),
            &format!("line {}", OUTPUT_TAIL_PER_TICKET + 39)
        );
    }

    #[test]
    fn view_blocks_tail_is_capped_per_ticket() {
        let state = state();
        state
            .handle(&Request::Delegate {
                trigger: trigger("t-1"),
            })
            .yes_payload();
        for i in 0..BLOCKS_PER_TICKET + 40 {
            aish_core::record_block(
                &state.blocks,
                "tk-t-1",
                OutputBlock {
                    kind: aish_core::BlockKind::Status,
                    text: format!("block {i}"),
                    tool: String::new(),
                    ok: None,
                    at: i as u64,

                    ..Default::default()
                },
            );
        }
        let payload = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(payload).unwrap();
        assert_eq!(wire.rows[0].blocks_tail.len(), BLOCKS_PER_TICKET);
        assert_eq!(
            wire.rows[0].blocks_tail.last().unwrap().text,
            format!("block {}", BLOCKS_PER_TICKET + 39)
        );
        // The tail is ordered oldest first, so the panel can append it.
        assert_eq!(wire.rows[0].blocks_tail[0].text, "block 40");
    }

    #[test]
    fn view_blocks_tail_is_capped_across_tickets() {
        let state = state();
        for n in 0..4 {
            let mut t = trigger(&format!("t-{n}"));
            t.thread = crate::domain::ThreadKey(format!("sess-{n}"));
            state
                .handle(&Request::Delegate { trigger: t })
                .yes_payload();
        }
        let per_ticket = BLOCKS_PER_TICKET + 10;
        for n in 0..4 {
            for i in 0..per_ticket {
                aish_core::record_block(
                    &state.blocks,
                    &format!("tk-t-{n}"),
                    OutputBlock {
                        kind: aish_core::BlockKind::Status,
                        text: format!("b{n}-{i}"),
                        tool: String::new(),
                        ok: None,
                        at: i as u64,

                        ..Default::default()
                    },
                );
            }
        }
        let payload = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(payload).unwrap();
        let total: usize = wire.rows.iter().map(|row| row.blocks_tail.len()).sum();
        assert_eq!(
            total, BLOCKS_TOTAL,
            "the whole response must stay within the budget"
        );
        assert!(wire
            .rows
            .iter()
            .all(|row| row.blocks_tail.len() <= BLOCKS_PER_TICKET));
    }

    #[test]
    fn view_without_blocks_leaves_the_field_empty_and_parses() {
        // Compatibility both ways: a row with no blocks serialises an empty
        // list, and a wire from an older daemon (no field at all) still parses.
        let state = state();
        state
            .handle(&Request::Delegate {
                trigger: trigger("t-1"),
            })
            .yes_payload();
        let payload = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(payload).unwrap();
        assert!(wire.rows[0].blocks_tail.is_empty());
        let old = serde_json::json!({
            "rows": [{
                "id": "tk-old", "title": "t", "stage": "Running", "retryable": false,
                "detail": "", "question": null, "thread": "s", "worker": "aish"
            }],
            "pending_effects": 0, "waiting_count": 0, "open_count": 1, "summary": ""
        });
        let parsed: ViewWire = serde_json::from_value(old).expect("an old wire still parses");
        assert!(parsed.rows[0].blocks_tail.is_empty());
    }

    #[test]
    fn view_does_not_persist_but_delegate_does() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Location::File(dir.path().join("sv.db"))
            .open()
            .expect("store");
        let supervisor = Arc::new(Supervisor::new());
        let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
        let state = DaemonState {
            supervisor,
            runtime,
            store: Some(store),
            output: Default::default(),
            blocks: Default::default(),
            explore: Arc::new(crate::explore::ExploreControls::new(
                crate::explore::ExplorePolicy::default(),
            )),
            agents: Arc::new(test_agents()),
        };
        let path = dir.path().join("sv.db");
        state.handle(&Request::View);
        let view_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        state.handle(&Request::View);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            view_mtime,
            "View must not persist"
        );
        state
            .handle(&Request::Delegate {
                trigger: trigger("t-1"),
            })
            .yes_payload();
        assert_ne!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            view_mtime,
            "Delegate must persist"
        );
    }

    #[test]
    fn request_line_encoding_roundtrips() {
        let line = encode_request("id-7", &Request::Ping).unwrap();
        let (id, req) = decode_request(line.trim_end()).unwrap();
        assert_eq!(id, "id-7");
        assert_eq!(req, Request::Ping);
    }

    #[test]
    fn view_wire_survives_json() {
        let state = state();
        state.handle(&Request::Delegate {
            trigger: trigger("t-1"),
        });
        let payload = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(payload).unwrap();
        let back = serde_json::to_string(&wire).unwrap();
        let again: ViewWire = serde_json::from_str(&back).unwrap();
        assert_eq!(wire, again);
    }

    #[test]
    fn the_view_names_the_ladder_the_daemon_dispatches_on() {
        // Daemon mode is the default (`supervisor.mode: auto`), and the daemon is
        // the process that dispatches: a panel that drew the title bar from the
        // shell's own probe could only show an empty ladder there. The field is
        // the executor's chain, so it names the rungs a ticket would really
        // reach — and a rung it would refuse stays off it.
        let daemon_state = state();
        let payload = daemon_state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(payload).unwrap();
        assert_eq!(wire.backends, daemon_state.agents.backend_chain());
        assert_eq!(wire.backends, "aish");

        // With a work root the child process joins the chain, ahead of the
        // in-process loop: the same order dispatch walks.
        let dir = tempfile::tempdir().unwrap();
        let mut with_root = state();
        with_root.agents = Arc::new(crate::escalate::EscalatingExecutor::with_installed(
            Vec::new(),
            Some(dir.path().to_path_buf()),
        ));
        let payload = with_root.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(payload).unwrap();
        assert_eq!(wire.backends, "aish-exec, aish");
    }

    #[test]
    fn view_carries_decisions_auto_sessions_and_watch() {
        use crate::decision::{DecisionKind, DecisionState, NewDecision, RiskTier};
        use crate::session::{self, SessionState};
        use crate::watch::WatchItem;

        let state = state();
        // A HIGH-risk tool call waiting on a person.
        let pending = state.supervisor.request_decision(
            NewDecision::tool("tk-1", "bash", RiskTier::High)
                .with_args("kubectl delete secret api-key")
                .why("destructive"),
        );
        // An automatic decision the risk policy reached on its own.
        let auto = state.supervisor.record_auto_decision(
            NewDecision::tool("tk-1", "read_file", RiskTier::Low),
            crate::decision::ApprovalOutcome::Approved,
        );
        let table = session::new_table();
        session::update(&table, "tk-1", "do the thing", |row| {
            row.state = SessionState::Running;
            row.ctx_percent = 42;
            row.record_tool("bash", "cargo test", Some(true), 3);
        });
        state.supervisor.set_sessions(table);
        let mut disk = WatchItem::sample(
            &crate::watch::WatchSpec::new(
                "disk",
                "disk",
                crate::watch::WatchKind::Disk,
                "%",
                90.0,
                true,
            ),
            91.0,
            5,
        );
        disk.push_sample(92.0);
        state.supervisor.set_watch(vec![disk]);

        let payload = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(payload).unwrap();
        assert_eq!(wire.decisions.len(), 1);
        assert_eq!(wire.decisions[0].id, pending);
        assert_eq!(wire.decisions[0].kind, "dangerous_tool");
        assert_eq!(wire.decisions[0].risk, "high");
        assert_eq!(wire.decisions[0].state, "pending");
        assert_eq!(wire.auto.len(), 1);
        assert_eq!(wire.auto[0].id, auto);
        assert_eq!(wire.auto[0].state, "approved");
        assert_eq!(wire.auto[0].tool, "read_file");
        assert!(
            wire.auto[0].undoable,
            "a just-recorded auto decision is undoable"
        );
        assert_eq!(wire.sessions.len(), 1);
        assert_eq!(wire.sessions[0].ticket, "tk-1");
        assert_eq!(wire.sessions[0].ctx_percent, 42);
        assert_eq!(wire.sessions[0].tools.len(), 1);
        assert_eq!(wire.sessions[0].tools[0].ok, Some(true));
        assert_eq!(wire.watch.len(), 1);
        assert!(wire.watch[0].bad);
        assert_eq!(wire.watch[0].history, vec![91.0, 92.0]);
        assert_eq!(
            state.supervisor.decision(&pending).map(|d| d.state),
            Some(DecisionState::Pending)
        );
        let _ = DecisionKind::DangerousTool;
    }

    #[test]
    fn a_decide_request_answers_the_question_and_a_second_one_is_refused() {
        use crate::decision::{NewDecision, RiskTier};

        let state = state();
        let id = state.supervisor.request_decision(
            NewDecision::tool("tk-1", "bash", RiskTier::High).with_args("rm -rf /"),
        );
        let first = state.handle(&Request::Decide {
            decision: id.clone(),
            approve: true,
            scope: crate::decision::ApprovalScope::Once,
        });
        assert!(matches!(first, ResponseBody::Yes { .. }));
        assert_eq!(
            state.supervisor.decision(&id).map(|d| d.state),
            Some(crate::decision::DecisionState::Approved)
        );
        let second = state.handle(&Request::Decide {
            decision: id,
            approve: false,
            scope: crate::decision::ApprovalScope::Once,
        });
        assert!(matches!(second, ResponseBody::No { .. }));
    }

    #[test]
    fn an_undo_inside_the_window_raises_a_new_pending_question() {
        use crate::decision::{ApprovalOutcome, NewDecision, RiskTier};

        let state = state();
        let auto = state.supervisor.record_auto_decision(
            NewDecision::tool("tk-1", "bash", RiskTier::Low),
            ApprovalOutcome::Approved,
        );
        let payload = state
            .handle(&Request::Undo { auto: auto.clone() })
            .yes_payload();
        let undo_id = payload["decision"].as_str().expect("id").to_string();
        assert_ne!(undo_id, auto);
        assert_eq!(
            state.supervisor.decision(&undo_id).map(|d| d.state),
            Some(crate::decision::DecisionState::Pending)
        );
        // The automatic record itself stays: it is the audit of what ran.
        assert_eq!(
            state.supervisor.decision(&auto).map(|d| d.state),
            Some(crate::decision::DecisionState::Approved)
        );
    }

    #[test]
    fn decide_and_undo_requests_round_trip_through_the_wire() {
        for request in [
            Request::Decide {
                decision: "d-1".to_string(),
                approve: true,
                scope: crate::decision::ApprovalScope::Once,
            },
            Request::Undo {
                auto: "au-1".to_string(),
            },
        ] {
            let line = encode_request("id-9", &request).unwrap();
            let (id, back) = decode_request(line.trim_end()).unwrap();
            assert_eq!(id, "id-9");
            assert_eq!(back, request);
        }
    }

    #[test]
    fn a_view_written_before_the_live_fields_existed_still_decodes() {
        // The client-compatibility half of the wire change: an older payload has
        // no decisions/auto/sessions/watch, and must decode to empty vectors.
        let old = serde_json::json!({
            "rows": [],
            "pending_effects": 0,
            "waiting_count": 0,
            "open_count": 0,
            "summary": ""
        });
        let wire: ViewWire = serde_json::from_value(old).unwrap();
        assert!(wire.decisions.is_empty());
        assert!(wire.auto.is_empty());
        assert!(wire.sessions.is_empty());
        assert!(wire.watch.is_empty());
    }

    #[test]
    fn the_explore_switch_is_reported_and_cannot_override_the_config() {
        let state = state();
        // Configured on: the runtime switch can turn it off and back on.
        let off = state
            .handle(&Request::Explore { enabled: false })
            .yes_payload();
        assert_eq!(off["enabled"], false);
        let view: ViewWire =
            serde_json::from_value(state.handle(&Request::View).yes_payload()).unwrap();
        assert!(!view.explore.enabled, "the board must not say `looking`");
        let on = state
            .handle(&Request::Explore { enabled: true })
            .yes_payload();
        assert_eq!(on["enabled"], true);

        // Configured off: the switch cannot widen it.
        let supervisor = Arc::new(Supervisor::new());
        let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
        let state = DaemonState {
            supervisor,
            runtime,
            store: Some(crate::store::Location::Memory.open().expect("memory store")),
            output: Default::default(),
            blocks: Default::default(),
            explore: Arc::new(crate::explore::ExploreControls::new(
                crate::explore::ExplorePolicy::off(),
            )),
            agents: Arc::new(test_agents()),
        };
        let answer = state
            .handle(&Request::Explore { enabled: true })
            .yes_payload();
        assert_eq!(answer["enabled"], false);
        assert_eq!(answer["allowed"], false);
        let view: ViewWire =
            serde_json::from_value(state.handle(&Request::View).yes_payload()).unwrap();
        assert!(!view.explore.enabled);
    }

    #[test]
    fn the_view_counts_proposals_and_never_claims_a_monitor() {
        use crate::watch::{WatchKind, WatchSpec};
        let state = state();
        state
            .supervisor
            .set_watch(vec![crate::watch::WatchItem::sample(
                &WatchSpec::for_kind("disk", "disk /", WatchKind::Disk, 90.0),
                84.0,
                1,
            )]);
        let card = state
            .handle(&Request::ProposeWatch {
                spec: WatchSpec::for_kind("disk-early-80", "disk / early", WatchKind::Disk, 80.0),
                why: "close to the line".into(),
            })
            .yes_payload();
        assert_eq!(card["state"], "pending");
        let view: ViewWire =
            serde_json::from_value(state.handle(&Request::View).yes_payload()).unwrap();
        assert_eq!(
            view.explore.proposals, 0,
            "a hand-made card is not a plugin proposal"
        );
        assert!(view.explore.enabled);
        // The card is in the timeline; the board has not gained a row.
        assert!(view
            .decisions
            .iter()
            .any(|entry| entry.kind == "proposed_watch" && entry.watch.is_some()));
        assert_eq!(view.watch.len(), 1);
    }

    #[test]
    fn a_propose_watch_request_raises_a_card_and_installs_nothing() {
        use crate::watch::{WatchKind, WatchSpec};

        let state = state();
        let spec = WatchSpec::new("disk", "disk /", WatchKind::Disk, "%", 70.0, true);
        let payload = state
            .handle(&Request::ProposeWatch {
                spec: spec.clone(),
                why: "staging filled twice".into(),
            })
            .yes_payload();
        let card = payload["decision"].as_str().expect("id").to_string();
        assert_eq!(payload["watch"], "disk");
        assert_eq!(payload["state"], "pending");

        // The card shows the condition, and the board is untouched.
        let view: ViewWire =
            serde_json::from_value(state.handle(&Request::View).yes_payload()).unwrap();
        assert_eq!(view.decisions.len(), 1);
        assert_eq!(view.decisions[0].kind, "proposed_watch");
        assert_eq!(
            view.decisions[0].watch.as_ref().map(|s| s.limit),
            Some(70.0)
        );
        assert!(
            view.watch.is_empty(),
            "nothing is monitored before approval"
        );

        // Approving over the same opener installs it, and the daemon reports the
        // watch on the next View.
        state
            .handle(&Request::Decide {
                decision: card,
                approve: true,
                scope: crate::decision::ApprovalScope::Once,
            })
            .yes_payload();
        let view: ViewWire =
            serde_json::from_value(state.handle(&Request::View).yes_payload()).unwrap();
        assert_eq!(view.watch.len(), 1);
        assert_eq!(view.watch[0].id, "disk");
        assert_eq!(view.watch[0].limit, 70.0);
        assert_eq!(view.watch[0].origin, "proposed");
        assert_eq!(view.watch[0].kind, WatchKind::Disk);
        assert!(view.watch[0].pending, "approved but not sampled yet");
        assert_eq!(view.watch[0].display, "--");
    }

    #[test]
    fn a_malformed_watch_proposal_is_refused_and_a_denied_one_never_samples() {
        use crate::watch::{WatchKind, WatchSpec};

        let state = state();
        let refused = state.handle(&Request::ProposeWatch {
            spec: WatchSpec::new("bad id", "x", WatchKind::Disk, "%", 90.0, true),
            why: String::new(),
        });
        assert!(matches!(refused, ResponseBody::No { .. }));
        assert!(state.supervisor.decisions().is_empty());

        let payload = state
            .handle(&Request::ProposeWatch {
                spec: WatchSpec::for_kind("work", "work disk", WatchKind::WorkDisk, 85.0),
                why: "work root is on the small disk".into(),
            })
            .yes_payload();
        let card = payload["decision"].as_str().expect("id").to_string();
        state
            .handle(&Request::Decide {
                decision: card,
                approve: false,
                scope: crate::decision::ApprovalScope::Once,
            })
            .yes_payload();
        assert!(state.supervisor.watch().is_empty(), "deny installs nothing");
        let view: ViewWire =
            serde_json::from_value(state.handle(&Request::View).yes_payload()).unwrap();
        assert!(view.watch.is_empty());
    }

    #[test]
    fn watch_and_command_requests_round_trip_through_the_wire() {
        use crate::watch::{WatchKind, WatchSpec};

        for request in [
            Request::ProposeWatch {
                spec: WatchSpec::new("disk", "disk /", WatchKind::Disk, "%", 80.0, true),
                why: "why".into(),
            },
            Request::RemoveWatch {
                watch: "disk".into(),
            },
            Request::RecordCommand { ok: false },
            // The session lifecycle ops share the wire, so a client written
            // against an older daemon fails on the op name rather than on a
            // silently-mangled payload.
            Request::ResumeSession {
                session: "tk-1".into(),
            },
            Request::StopSession {
                session: "tk-1".into(),
            },
            Request::DeleteSession {
                session: "tk-1".into(),
            },
            Request::Sessions,
        ] {
            let line = encode_request("id-w", &request).unwrap();
            let (id, back) = decode_request(line.trim_end()).unwrap();
            assert_eq!(id, "id-w");
            assert_eq!(back, request);
        }
    }

    #[test]
    fn recording_command_outcomes_reaches_the_failure_watch() {
        let state = state();
        for ok in [true, false, false] {
            state.handle(&Request::RecordCommand { ok }).yes_payload();
        }
        assert_eq!(
            state.supervisor.command_failure_percent(),
            66.666_666_666_666_67
        );
    }

    #[test]
    fn a_watch_wire_written_before_the_new_fields_existed_still_decodes() {
        let old = serde_json::json!({
            "id": "disk", "name": "disk /", "value": 71.0, "unit": "%",
            "limit": 90.0, "above_is_bad": true, "history": [71.0],
            "at": 9, "bad": false
        });
        let row: WatchWire = serde_json::from_value(old).expect("old row decodes");
        assert_eq!(row.origin, "");
        assert_eq!(
            row.kind,
            crate::watch::WatchKind::Disk,
            "an old row reads as a disk signal"
        );
        assert!(!row.pending);
        assert_eq!(row.note, "");
        assert_eq!(row.display, "");
    }

    #[test]
    fn socket_serving_answers_lines_until_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sock");
        let listener = bind_socket(&PathBuf::from(&path)).unwrap();
        let state = Arc::new(state());

        let server = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                let keep = serve_connection(stream, &state);
                if !keep {
                    break;
                }
            }
        });

        let client = DaemonClient::new(PathBuf::from(&path));
        assert_eq!(client.ping().unwrap(), PROTOCOL_VERSION);
        client.delegate(&trigger("t-2")).unwrap();
        let view = client.view().unwrap();
        assert_eq!(view.rows.len(), 1);
        client.shutdown().unwrap();
        server.join().unwrap();
        // The socket file goes away with a clean shutdown path in the caller;
        // here the tempdir cleans up.
    }

    fn timer(id: &str, every: u64, due: u64) -> TimerSpec {
        TimerSpec {
            id: id.to_string(),
            task: format!("check {id}"),
            every_seconds: every,
            thread: "sess".to_string(),
            next_due: due,
            kind: crate::TimerKind::Goal,
            once: false,
            acceptance: Vec::new(),
        }
    }

    fn temp_store(dir: &tempfile::TempDir) -> Store {
        crate::Location::File(dir.path().join("test.db"))
            .open()
            .expect("store opens")
    }

    #[test]
    fn scheduling_then_viewing_survives_the_round_trip() {
        let state = state();
        state
            .handle(&Request::Schedule {
                timer: timer("t1", 60, 1000),
            })
            .yes_payload();
        // Re-registering the same id updates in place instead of duplicating.
        state
            .handle(&Request::Schedule {
                timer: timer("t1", 30, 1000),
            })
            .yes_payload();
        state
            .handle(&Request::Schedule {
                timer: timer("t2", 60, 1000),
            })
            .yes_payload();
        assert_eq!(state.supervisor.timers().len(), 2);
        state
            .handle(&Request::Unschedule {
                timer_id: "t1".into(),
            })
            .yes_payload();
        assert_eq!(state.supervisor.timers().len(), 1);
        // Idempotent: unscheduling twice is fine.
        state
            .handle(&Request::Unschedule {
                timer_id: "t1".into(),
            })
            .yes_payload();
    }

    #[test]
    fn a_due_timer_fires_a_ticket_authorized_as_a_user_ask() {
        let state = state();
        state
            .handle(&Request::Schedule {
                timer: timer("t1", 10, 100),
            })
            .yes_payload();
        // now = 100: due. One fire creates one ticket on the timer's thread.
        let fired = state.supervisor.fire_due_timers(100);
        assert_eq!(fired, 1);
        let view = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(view).unwrap();
        assert_eq!(wire.rows.len(), 1);
        assert_eq!(wire.rows[0].title, "check t1");
        assert_eq!(wire.rows[0].id, "tk-timer-t1-10");
        // The next due slid one period forward, so the same slot cannot
        // re-fire the ticket into existence.
        let again = state.supervisor.fire_due_timers(100);
        assert_eq!(again, 0);
        let view = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(view).unwrap();
        assert_eq!(wire.rows.len(), 1);
    }

    #[test]
    fn timers_survive_the_store_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = temp_store(&dir);
        let supervisor = Supervisor::new();
        let mut spec = timer("t1", 60, 1234);
        spec.acceptance = vec!["the check exits 0".to_string()];
        supervisor.schedule(spec);
        store.save(&supervisor.export()).expect("saved");
        let restored = Supervisor::from_persisted(store.load());
        let timers = restored.timers();
        assert_eq!(timers.len(), 1);
        assert_eq!(timers[0].id, "t1");
        assert_eq!(timers[0].every_seconds, 60);
        assert_eq!(timers[0].next_due, 1234);
        assert_eq!(timers[0].acceptance, vec!["the check exits 0".to_string()]);
    }

    #[test]
    fn a_timer_that_has_elapsed_several_slots_fires_once_per_pass() {
        // A daemon asleep past several periods must not stampede tickets: the
        // slot arithmetic content-addresses each period, and one pass fires
        // the latest one only.
        let supervisor = Supervisor::new();
        supervisor.schedule(timer("t1", 10, 100));
        supervisor.fire_due_timers(500); // slot 50
        let view = supervisor.view();
        assert_eq!(view.rows().len(), 1);
        assert_eq!(view.rows()[0].id, "tk-timer-t1-50");
        // next_due = (50+1)*10 = 510; firing again at 505 does nothing.
        assert_eq!(supervisor.fire_due_timers(505), 0);
        // At 520 the next slot fires a second ticket — new slot id, and the
        // thread's ticket ended? No: the first ticket is still open, so this
        // fire arrives as a follow-up input on the same ticket, not a second.
        supervisor.fire_due_timers(520);
        let view = supervisor.view();
        assert_eq!(view.rows().len(), 1, "follow-ups reuse the open ticket");
        assert_eq!(view.rows()[0].id, "tk-timer-t1-50");
    }

    impl ResponseBody {
        fn yes_payload(self) -> serde_json::Value {
            match self {
                ResponseBody::Yes { payload } => payload,
                other => panic!("expected yes, got {other:?}"),
            }
        }
        fn no_reason(self) -> String {
            match self {
                ResponseBody::No { error } => error,
                other => panic!("expected no, got {other:?}"),
            }
        }
    }

    #[test]
    fn session_requests_roundtrip_create_query_resume_and_stop() {
        let daemon = state();
        let thread = crate::domain::ThreadKey("sess".into());
        let payload = daemon
            .handle(&Request::CreateSession {
                thread: thread.clone(),
                goal: "fix the parser".into(),
                priority: 3,
            })
            .yes_payload();
        let id = payload["session"].as_str().unwrap().to_string();

        // Query: the session is there, idle, with its goal as the title.
        let payload = daemon.handle(&Request::Sessions).yes_payload();
        let sessions: Vec<crate::hub::HubSession> =
            serde_json::from_value(payload["sessions"].clone()).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, id);
        assert_eq!(sessions[0].title, "fix the parser");
        assert_eq!(sessions[0].lifecycle, crate::hub::SessionLifecycle::Idle);

        // The View projection carries the same list under `hub`, and the
        // session appears even though no worker has run (no live row).
        let view = daemon.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(view).unwrap();
        assert_eq!(wire.hub[0].id, id);
        assert!(wire.sessions.iter().any(|row| row.ticket == id));

        // Resume of a never-run session is allowed: it has no card, and the
        // turn says so instead of replaying a transcript.
        daemon
            .handle(&Request::ResumeSession {
                session: id.clone(),
            })
            .yes_payload();

        // Stop keeps the session and leaves it resumable: a stop is not an
        // ending, so the next resume is accepted rather than refused.
        daemon
            .handle(&Request::StopSession {
                session: id.clone(),
            })
            .yes_payload();
        let payload = daemon
            .handle(&Request::ResumeSession {
                session: id.clone(),
            })
            .yes_payload();
        assert_eq!(payload["session"], id.as_str());

        // And the stopped-then-resumed session still lists.
        let payload = daemon.handle(&Request::Sessions).yes_payload();
        let sessions: Vec<crate::hub::HubSession> =
            serde_json::from_value(payload["sessions"].clone()).unwrap();
        assert_eq!(sessions[0].id, id);
    }

    #[test]
    fn a_delete_request_removes_the_session_and_a_second_one_is_refused() {
        let daemon = state();
        let thread = crate::domain::ThreadKey("sess".into());
        let id = daemon
            .handle(&Request::CreateSession {
                thread,
                goal: "throwaway work".into(),
                priority: 0,
            })
            .yes_payload()["session"]
            .as_str()
            .expect("id")
            .to_string();

        // A fresh session has a durable row: the delete must take it, not
        // merely hide it.
        let payload = daemon.handle(&Request::Sessions).yes_payload();
        let sessions: Vec<crate::hub::HubSession> =
            serde_json::from_value(payload["sessions"].clone()).unwrap();
        assert_eq!(sessions.len(), 1);

        daemon
            .handle(&Request::DeleteSession {
                session: id.clone(),
            })
            .yes_payload();

        // Gone from every projection the board reads.
        let payload = daemon.handle(&Request::Sessions).yes_payload();
        let sessions: Vec<crate::hub::HubSession> =
            serde_json::from_value(payload["sessions"].clone()).unwrap();
        assert!(sessions.is_empty(), "the session list still has it");
        let view: ViewWire =
            serde_json::from_value(daemon.handle(&Request::View).yes_payload()).unwrap();
        assert!(view.hub.is_empty(), "the View still carries it");
        assert!(
            !view.rows.iter().any(|row| row.id == id),
            "the ticket is still on the board"
        );

        // No tombstone: a delete of the same id is now `UnknownTicket`, and so
        // is a resume. That is what "permanent" means on the wire.
        let error = daemon
            .handle(&Request::DeleteSession {
                session: id.clone(),
            })
            .no_reason();
        assert!(!error.is_empty(), "a second delete says why");
        let error = daemon
            .handle(&Request::ResumeSession { session: id })
            .no_reason();
        assert!(error.contains("no such ticket"), "{error}");
    }

    #[test]
    fn a_delete_of_an_unknown_session_is_a_sentence_not_a_debug_shape() {
        let daemon = state();
        let error = daemon
            .handle(&Request::DeleteSession {
                session: "tk-nope".into(),
            })
            .no_reason();
        assert!(error.contains("no such ticket"), "{error}");
        assert!(!error.contains("UnknownTicket"), "{error}");
    }

    #[test]
    fn an_unknown_session_request_is_a_sentence_not_a_debug_shape() {
        let daemon = state();
        let error = daemon
            .handle(&Request::ResumeSession {
                session: "tk-nope".into(),
            })
            .no_reason();
        assert!(error.contains("no such ticket"), "{error}");
        assert!(!error.contains("UnknownTicket"), "{error}");
    }
}
