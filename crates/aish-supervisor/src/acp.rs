//! An ACP (Agent Client Protocol) client: an external agent as a live session.
//!
//! The text and JSON modes [`crate::agents::invoke_streaming`] drives are
//! one-shot: the prompt is an argv, stdin is `null`, and the child exits when it
//! answers. That is why the hub's dialog could only replay a transcript — there
//! was nothing to send another message on.
//!
//! ACP is the shape an agent offers when it expects to be *talked to*. The child
//! stays up, its stdin is the protocol, and a turn is a `session/prompt` request
//! on a session id rather than a process launch. That is what
//! [`crate::agents::invoke_acp`] uses, and what lets the same worker answer a
//! follow-up without forgetting the first turn.
//!
//! Three rules keep this from becoming a second, weaker answer path:
//!
//! 1. **A frame this build does not understand is shown, not dropped.** An
//!    unknown `session/update` becomes a [`crate::agent_stream::AgentEvent::Raw`]
//!    line, so a new agent release degrades to visible text.
//! 2. **A tool call is tracked by its id.** ACP reports a call as `tool_call`
//!    and then a series of `tool_call_update`s; without the id the transcript
//!    would show one card per update instead of one card per call.
//! 3. **The session outlives one turn.** [`AcpSession::prompt`] can be called
//!    again on the same session, which is the whole point; a client that tore
//!    the process down after the first answer would be the one-shot shape again.

use std::collections::HashMap;
use std::io::{BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::agent_stream::AgentEvent;

/// How long a request may wait for its response.
///
/// A turn is bounded by the caller's own budget; this is the floor under a
/// single handshake step, so a child that never answers `initialize` fails as a
/// spawn rather than hanging until the turn budget.
pub const REQUEST_BUDGET: Duration = Duration::from_secs(30);

/// How long the reader waits for more output before checking whether the turn
/// ended. Short, because a turn that finished must be reported promptly and a
/// long poll would hold the caller's thread.
const POLL: Duration = Duration::from_millis(50);

/// Longest line the protocol carries, in bytes.
///
/// One JSON frame per line; a megabyte is three orders of magnitude of slack for
/// a tool result, and the cap is what keeps a child that never sends a newline
/// from sizing the reader's buffer.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Frames the reader may run ahead of the turn loop before the child blocks.
///
/// The channel is bounded so a fast agent cannot queue megabytes of frames in
/// the daemon's memory faster than the turn loop consumes them; when the buffer
/// is full the reader stops draining the pipe and the child's writes block,
/// which is the backpressure an unbounded channel does not have. Deep enough
/// that a normal burst of updates never stalls a well-behaved agent.
const FRAME_BACKLOG: usize = 256;

/// Why an ACP turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpEnd {
    /// The agent answered and is ready for another prompt.
    ///
    /// `text` is what it said, assembled from the message chunks of this turn.
    Answered(String),
    /// The agent refused to continue (`refusal`, `cancelled`, a transport
    /// error). The reason is the agent's own.
    Stopped(String),
    /// The agent's session ended; a new one has to be created.
    Closed,
}

/// Whether a tool of ACP `kind` changes something outside the transcript.
///
/// The gate that matters: this build answers `session/request_permission`
/// `cancelled`, but a measured omp v19.4.1 session never *sends* one, so a
/// call that writes or executes ran with nobody asked. Reporting that is the
/// only way a person learns the ticket had more authority than the consent
/// level said it would.
fn is_effectful(kind: &str) -> bool {
    matches!(kind, "edit" | "delete" | "move" | "execute")
}

/// The line a person reads when an effectful call ran with no approval.
///
/// `Raw` rather than a new [`AgentEvent`]: every parser and every consumer
/// already knows what to do with one, and a second event variant would have to
/// be threaded through the JSON parsers, the tap and the panel for a line that
/// only this transport can produce.
fn unapproved_line(name: &str, kind: &str, target: &str) -> String {
    let what = if target.trim().is_empty() {
        name.to_string()
    } else {
        format!("{name} · {target}")
    };
    format!("⚠ ran without approval ({kind}): {what}")
}

/// Where a follow-up's own words are written, so the transcript shows what the
/// person asked before the answer.
///
/// `Send + Sync` because [`crate::worker_channel::WorkerControl::prompt`] is
/// called from whichever thread delivered the message, not from the driver's.
type EchoSink = Box<dyn Fn(AgentEvent) + Send + Sync>;

/// A live ACP session that outlives the turn that opened it.
///
/// [`AcpSession::prompt`] blocks until the turn ends, so a follow-up cannot be
/// answered on the thread that is still inside the first turn — and that thread
/// is gone by the time a person types. A driver thread owns the session
/// instead: it parks between turns, takes the next queued message, and runs it
/// on the same session so the agent answers with the first turn's context.
///
/// `AcpSession` is `Send` but not `Sync` (`frames` is a `Receiver`), so the
/// whole session sits behind one mutex. The lock is held for a whole turn,
/// which is also what stops a second prompt from interleaving inside the first
/// and reading its frames.
pub struct SharedSession {
    session: Mutex<AcpSession>,
    /// Messages the person sent, in order, waiting for a turn.
    queue: Mutex<std::collections::VecDeque<String>>,
    /// Set when a turn ends, so the driver parks instead of spinning.
    idle: (Mutex<bool>, parking_lot::Condvar),
    /// Set by [`Self::close`]; the driver exits and drops the session.
    closed: std::sync::atomic::AtomicBool,
    /// Where a follow-up's own words are written, installed by the caller that
    /// owns the transcript. `None` until then: a session with no board has
    /// nobody to tell.
    echo: Mutex<Option<EchoSink>>,
    /// The agent's process handle, shared with [`AcpSession`].
    ///
    /// Cloned out of the session rather than reached through the session mutex:
    /// that mutex is held for the whole of a turn, and a stop that had to take
    /// it would wait out the turn budget before it could signal anything.
    child: Arc<Mutex<Option<Child>>>,
    /// The stop flag, shared with [`AcpSession`] for the same reason: a turn
    /// loop polls it, and a stop must be able to raise it without the lock the
    /// turn is holding.
    stopped: Arc<std::sync::atomic::AtomicBool>,
    /// The agent's pid, read once at spawn (a reaped pid may be recycled).
    pid: u32,
}

impl SharedSession {
    /// Share a session that has finished its handshake.
    pub fn new(session: AcpSession) -> Arc<Self> {
        let child = Arc::clone(&session.child);
        let stopped = Arc::clone(&session.stopped);
        let pid = session.pid();
        Arc::new(Self {
            session: Mutex::new(session),
            queue: Mutex::new(std::collections::VecDeque::new()),
            idle: (Mutex::new(false), parking_lot::Condvar::new()),
            closed: std::sync::atomic::AtomicBool::new(false),
            echo: Mutex::new(None),
            child,
            stopped,
            pid,
        })
    }

    /// The agent's pid, for a stop listener that kills its process group.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether the agent's process is still up.
    ///
    /// Reads the child handle directly, so it answers while a turn holds the
    /// session mutex, and reaps a process that exited on its own: a handle
    /// that is merely *held* is not an agent that can take another message,
    /// and reporting a follow-up as delivered to a dead process is exactly
    /// how a person's message is lost.
    pub fn alive(&self) -> bool {
        let mut guard = self.child.lock();
        let Some(child) = guard.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            _ => {
                *guard = None;
                false
            }
        }
    }

    /// The session id, so a test can tell two turns shared one session.
    pub fn session_id(&self) -> String {
        self.session.lock().session_id().to_string()
    }

    /// Run one turn on the shared session.
    ///
    /// Takes the lock for the turn and wakes whoever is parked on a turn ending,
    /// so `prompt` and the driver cannot both be inside `AcpSession::prompt`.
    pub fn prompt(&self, text: &str, budget: Duration, on_event: &dyn Fn(AgentEvent)) -> AcpEnd {
        let end = self.session.lock().prompt(text, budget, on_event);
        {
            let mut idle = self.idle.0.lock();
            *idle = true;
        }
        self.idle.1.notify_all();
        end
    }

    /// Whether a turn is in flight or queued.
    pub fn busy(&self) -> bool {
        !self.queue.lock().is_empty() || !*self.idle.0.lock()
    }

    /// Take the next queued message, waiting until one arrives or the session
    /// closes. `None` means the session was closed.
    pub fn next_prompt(&self, wait: Duration) -> Option<String> {
        let deadline = Instant::now() + wait;
        loop {
            // A stopped session has no process left to answer, so the driver
            // must not keep polling for the whole idle window.
            if self.closed.load(Ordering::SeqCst) || self.stopped.load(Ordering::SeqCst) {
                return None;
            }
            if let Some(text) = self.queue.lock().pop_front() {
                // A turn is starting: clear the idle flag the driver parked on.
                *self.idle.0.lock() = false;
                return Some(text);
            }
            if Instant::now() >= deadline {
                // Not closed, just nothing to do: the driver loops and parks
                // again. `None` is reserved for a closed session.
                return Some(String::new());
            }
            std::thread::sleep(POLL);
        }
    }

    /// Install where a follow-up's own words are written.
    ///
    /// The driver's event sink belongs to the turn thread; this one is called
    /// from whichever thread delivers the message, so it has to be `Send + Sync`
    /// on its own.
    pub fn set_echo(&self, sink: EchoSink) {
        *self.echo.lock() = Some(sink);
    }

    /// Stop the agent now, without closing the session's queue.
    ///
    /// Signals the process group and raises the flag the turn loop polls. Both
    /// live outside the session mutex, so this can run while a turn holds it —
    /// which is the only time a person presses stop.
    pub fn stop(&self) {
        stop_child(&self.stopped, &self.child);
    }

    /// End the session for good: the driver sees this and drops the session.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.idle.1.notify_all();
        self.stop();
    }
}

impl crate::worker_channel::WorkerControl for SharedSession {
    /// A stop ends the session outright: an ACP agent has no "end this turn"
    /// that leaves the session usable, and a stopped worker must not keep
    /// spending tokens on a ticket the person closed.
    fn cancel(&self) {
        self.close();
    }

    fn kill(&self) {
        self.close();
    }

    /// Queue a follow-up message for the driver to run as the next turn.
    ///
    /// `false` when the session is closed or its process is gone: the caller
    /// must then fall back to a new ticket rather than report a message as
    /// delivered that nothing will answer.
    fn prompt(&self, text: &str) -> bool {
        if self.closed.load(Ordering::SeqCst) || !self.alive() {
            return false;
        }
        self.queue.lock().push_back(text.to_string());
        self.idle.1.notify_all();
        // The person's own words, written before the turn that answers them.
        // ACP has no `user_message_chunk` — measured against omp v19.4.1, whose
        // update kinds are tool_call, tool_call_update, agent_message_chunk,
        // usage_update, available_commands_update, config_option_update and
        // session_info_update — so nothing echoes the prompt back. Without this
        // the transcript shows the agent answering a question nobody asked.
        if let Some(sink) = self.echo.lock().as_ref() {
            sink(AgentEvent::User {
                text: text.to_string(),
            });
        }
        true
    }
}

/// Drive a shared session until it closes, one turn per queued message.
///
/// `on_turn` is called once per completed turn with what the agent answered, so
/// the caller settles the ticket per turn the way it does for any other
/// delivery. It runs on this thread, which is also where `on_event` runs, so a
/// transcript writer behind it needs no lock of its own beyond the one the
/// caller already holds.
///
/// `idle` bounds how long the driver waits between turns. A session that is
/// never sent another message must not hold an agent process open forever, so
/// the driver closes the session once the wait elapses.
pub fn drive<E, F>(
    shared: Arc<SharedSession>,
    budget: Duration,
    idle: Duration,
    on_event: E,
    on_turn: F,
) where
    // Both run on this thread, but the thread is spawned, so both must be
    // `Send`. The event sink in particular carries the transcript writer, and
    // a follow-up's events must reach the *same* one as the first turn's or the
    // dialog would split into two transcripts.
    E: Fn(AgentEvent) + Send,
    F: Fn(AcpEnd) + Send,
{
    loop {
        match shared.next_prompt(idle) {
            // Closed, or nothing arrived inside the idle window.
            None => break,
            Some(text) if text.is_empty() => break,
            Some(text) => {
                let end = shared.prompt(&text, budget, &on_event);
                let stop = matches!(end, AcpEnd::Closed);
                on_turn(end);
                if stop {
                    break;
                }
            }
        }
    }
    shared.close();
}

/// How long the driver waits for a follow-up before closing the session.
///
/// Long, because an ACP agent is resident by design: a person reading a long
/// answer, or thinking about the next message, is not an idle session. The
/// wait is what stops a forgotten ticket from holding an agent process and its
/// model quota open indefinitely.
pub const IDLE_WAIT: Duration = Duration::from_secs(30 * 60);

/// One live ACP agent: the process, its protocol channel and its session id.
pub struct AcpSession {
    child: Arc<Mutex<Option<Child>>>,
    /// Set by [`Self::stop`], so a poll loop waiting on the agent ends at once
    /// instead of running out its budget.
    stopped: Arc<std::sync::atomic::AtomicBool>,
    /// The agent's pid, read once at spawn.
    pid: u32,
    /// Writes to the child's stdin. Held behind a mutex so a follow-up prompt
    /// from another thread cannot interleave inside a frame.
    stdin: Arc<Mutex<std::process::ChildStdin>>,
    session_id: String,
    next_id: AtomicU64,
    /// Frames the reader thread parsed, in arrival order.
    frames: Receiver<Value>,
    /// The tool calls this session has announced, by `toolCallId`.
    ///
    /// A `tool_call_update` carries only the id and what changed, so the name
    /// and the argument summary have to be remembered from the announcement —
    /// otherwise the result card would say `?` for the tool that ran.
    calls: Mutex<HashMap<String, ToolCall>>,
    /// Calls a `session/request_permission` was received for.
    ///
    /// A call in here was refused; a call that is not and still ran had more
    /// authority than this supervisor granted it, which is what the detector
    /// reports.
    asked: Mutex<std::collections::HashSet<String>>,
    /// The text of the turn being read, assembled from `agent_message_chunk`s.
    text: Mutex<String>,
    /// The reasoning of the turn being read, assembled from thought chunks.
    thinking: Mutex<String>,
}

/// What an announced tool call said about itself.
///
/// An update carries only the id and what changed, so everything the result
/// card and the detector need has to be remembered from the announcement.
#[derive(Debug, Clone)]
struct ToolCall {
    name: String,
    /// What it does to the world, as ACP's `kind` reports it.
    kind: String,
    /// The one-line target, for a warning that names what ran.
    target: String,
    /// Whether `kind` changes something outside the transcript.
    effectful: bool,
}

impl AcpSession {
    /// Start `program` as an ACP agent and open a session in `dir`.
    ///
    /// The handshake is `initialize` then `session/new`; both are requests with
    /// a reply, so this returns only once the session id exists. A child that
    /// answers neither fails here rather than at the first prompt.
    pub fn start(
        program: &std::path::Path,
        argv: &[String],
        dir: &std::path::Path,
    ) -> Result<Self, String> {
        let mut command = Command::new(program);
        command
            .args(argv)
            .current_dir(dir)
            // The agent must not inherit aish's own markers; one that thinks it
            // is nested inside itself may refuse to start.
            .env_remove("AISH_SUPERVISOR_WORK_ROOT")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = crate::worker_channel::spawn_retrying(&mut command)
            .map_err(|err| format!("acp agent could not start: {err}"))?;
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "acp agent has no stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "acp agent has no stdout".to_string())?;
        let (tx, frames) = mpsc::sync_channel::<Value>(FRAME_BACKLOG);
        std::thread::spawn(move || read_frames(stdout, tx));

        let session = Self {
            child: Arc::new(Mutex::new(Some(child))),
            stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stdin: Arc::new(Mutex::new(stdin)),
            pid,
            session_id: String::new(),
            next_id: AtomicU64::new(1),
            frames,
            calls: Mutex::new(HashMap::new()),
            asked: Mutex::new(std::collections::HashSet::new()),
            text: Mutex::new(String::new()),
            thinking: Mutex::new(String::new()),
        };
        let mut session = session;
        // A failed handshake must not leave the agent running. `Child`'s `Drop`
        // only reaps the handle — it sends no signal — so a stub or an agent
        // that never answers `initialize` would keep its process, and anything
        // that process started, alive with nobody holding a handle to it. The
        // fallback then runs a *second* agent for the same ticket, and a stop
        // kills only that one. Observed: a stub that spawned a child before
        // hanging left an orphan on every attempt.
        if let Err(why) = session.handshake(dir) {
            session.stop();
            return Err(why);
        }
        Ok(session)
    }

    /// The session id this agent minted.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Whether the agent's process is still up.
    pub fn alive(&self) -> bool {
        self.child.lock().is_some()
    }

    /// The agent's pid, for a stop listener that kills its process group.
    ///
    /// Taken before the turn starts: once the child is reaped the pid may be
    /// recycled, and a stop must never signal a process that is not ours.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Send one prompt and report the events until the turn ends.
    ///
    /// `on_event` runs on the caller's thread, once per normalized event, so a
    /// transcript writer is never invoked from a thread the caller cannot stop.
    ///
    /// Calling this again on the same session is the point: the agent keeps its
    /// history, so the second prompt is answered with the first turn's context.
    pub fn prompt(
        &mut self,
        text: &str,
        budget: Duration,
        on_event: &dyn Fn(AgentEvent),
    ) -> AcpEnd {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": self.session_id,
                "prompt": [{"type": "text", "text": text}],
            },
        });
        if let Err(err) = self.send(&request) {
            return AcpEnd::Stopped(err);
        }
        // A new turn starts with a clean slate: the previous turn's text was
        // already reported, and folding it into this one would answer a question
        // nobody asked.
        self.text.lock().clear();
        self.thinking.lock().clear();

        let deadline = Instant::now() + budget;
        loop {
            match self.frames.recv_timeout(POLL) {
                Ok(frame) => {
                    if let Some(end) = self.handle_frame(&frame, id, on_event) {
                        return end;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return AcpEnd::Closed,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // A stop that lands while the agent is silent must end the
                    // turn now, not after the budget: the process is already
                    // gone, and the caller is waiting on this thread.
                    if self.stopped.load(Ordering::SeqCst) {
                        return AcpEnd::Stopped("stopped by the person".to_string());
                    }
                    if Instant::now() >= deadline {
                        return AcpEnd::Stopped(format!("acp turn exceeded {}s", budget.as_secs()));
                    }
                }
            }
        }
    }

    /// Ask the agent to stop, then make sure it did.
    pub fn stop(&self) {
        stop_child(&self.stopped, &self.child);
    }

    /// Write one frame to the agent's stdin.
    fn send(&self, frame: &Value) -> Result<(), String> {
        let mut line = frame.to_string();
        line.push('\n');
        let mut guard = self.stdin.lock();
        guard
            .write_all(line.as_bytes())
            .and_then(|()| guard.flush())
            .map_err(|err| format!("acp write failed: {err}"))
    }

    /// Run `initialize` and `session/new`, filling in the session id.
    fn handshake(&mut self, dir: &std::path::Path) -> Result<(), String> {
        let init = json!({
            "jsonrpc": "2.0",
            "id": self.next_id.fetch_add(1, Ordering::SeqCst),
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                // aish reads and writes files through its own tools, so the
                // agent must do the same rather than ask this process to.
                "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}},
            },
        });
        self.send(&init)?;
        self.await_reply(1, REQUEST_BUDGET)?;

        let new_session = json!({
            "jsonrpc": "2.0",
            "id": self.next_id.fetch_add(1, Ordering::SeqCst),
            "method": "session/new",
            "params": {"cwd": dir.display().to_string(), "mcpServers": []},
        });
        self.send(&new_session)?;
        let reply = self.await_reply(2, REQUEST_BUDGET)?;
        self.session_id = reply
            .get("result")
            .and_then(|result| result.get("sessionId"))
            .and_then(Value::as_str)
            .ok_or_else(|| "acp agent returned no sessionId".to_string())?
            .to_string();
        Ok(())
    }

    /// Wait for the response to request `id`, draining updates meanwhile.
    ///
    /// Updates that arrive during the handshake carry nothing a person reads
    /// (`available_commands_update`, the session's config options), so they are
    /// consumed and dropped rather than queued into the first turn's transcript.
    fn await_reply(&mut self, id: u64, budget: Duration) -> Result<Value, String> {
        let deadline = Instant::now() + budget;
        loop {
            match self.frames.recv_timeout(POLL) {
                Ok(frame) => {
                    if frame.get("id").and_then(Value::as_u64) == Some(id) {
                        if let Some(error) = frame.get("error") {
                            return Err(format!("acp agent refused: {error}"));
                        }
                        return Ok(frame);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("acp agent closed before answering".to_string())
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // A stop that lands while the handshake is still waiting
                    // must end it here, not after the full budget. An agent that
                    // never answers `initialize` would otherwise hold its
                    // process — and anything that process started — for the
                    // whole 30 seconds after the person pressed stop.
                    if self.stopped.load(Ordering::SeqCst) {
                        return Err("acp agent stopped during the handshake".to_string());
                    }
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "acp agent did not answer within {}s",
                            budget.as_secs()
                        ));
                    }
                }
            }
        }
    }

    /// Turn one frame into events; `Some` ends the turn.
    fn handle_frame(
        &mut self,
        frame: &Value,
        turn_id: u64,
        on_event: &dyn Fn(AgentEvent),
    ) -> Option<AcpEnd> {
        // A line that is not JSON at all: the reader wraps it as `{"raw": …}`
        // so the transcript still shows what the agent printed beside its
        // protocol. It is neither a response nor an update, so it is reported
        // here — dropping it would make the reader's own contract a lie.
        if let Some(raw) = frame.get("raw").and_then(Value::as_str) {
            on_event(AgentEvent::Raw(capped_line(raw.to_string())));
            return None;
        }
        // The turn's own response ends it. A response has an id and no method;
        // an agent *request* that happens to reuse the id must not end the turn.
        if frame.get("method").is_none() && frame.get("id").and_then(Value::as_u64) == Some(turn_id)
        {
            let text = self.text.lock().clone();
            if let Some(error) = frame.get("error") {
                return Some(AcpEnd::Stopped(format!("acp agent refused: {error}")));
            }
            let reason = frame
                .get("result")
                .and_then(|result| result.get("stopReason"))
                .and_then(Value::as_str)
                .unwrap_or("end_turn");
            return Some(match reason {
                "end_turn" | "max_tokens" | "max_turn_requests" => AcpEnd::Answered(text),
                other => AcpEnd::Stopped(format!("acp agent stopped: {other}")),
            });
        }
        let method = frame.get("method").and_then(Value::as_str);
        // A request from the agent. Permission is the one that matters, and it
        // is answered `cancelled`: a supervisor that cannot show the request to
        // a person must not answer it for them.
        //
        // The id is echoed as it arrived, not parsed as a number: JSON-RPC
        // allows a string id, and an agent waiting on one this client failed to
        // recognize would block until its own turn budget ran out.
        if let (Some(method), Some(id)) = (method, frame.get("id")) {
            let _ = self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"outcome": {"outcome": "cancelled"}},
            }));
            // Remember that this call *was* asked about, so the detector below
            // can tell an unattended execution from a refused one.
            if method == "session/request_permission" {
                if let Some(call) = frame
                    .get("params")
                    .and_then(|params| params.get("toolCall"))
                    .and_then(|call| call.get("toolCallId"))
                    .and_then(Value::as_str)
                {
                    self.asked.lock().insert(call.to_string());
                }
            }
            on_event(AgentEvent::Raw(format!("acp request: {method}")));
            return None;
        }
        if method == Some("session/update") {
            let update = frame
                .get("params")
                .and_then(|params| params.get("update"))?;
            for event in self.update_events(update) {
                on_event(event);
            }
            return None;
        }
        // Everything else — an unknown method, a notification this build does
        // not know, a response to a request it never sent — is shown rather
        // than dropped: an agent's output must degrade to visible text.
        on_event(AgentEvent::Raw(capped_line(frame.to_string())));
        None
    }

    /// The events one `session/update` contributes.
    fn update_events(&self, update: &Value) -> Vec<AgentEvent> {
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("");
        match kind {
            "agent_message_chunk" => {
                let text = content_text(update.get("content"));
                self.text.lock().push_str(&text);
                vec![AgentEvent::Text { text }]
            }
            "agent_thought_chunk" => {
                let text = content_text(update.get("content"));
                self.thinking.lock().push_str(&text);
                vec![AgentEvent::Thinking { text }]
            }
            "tool_call" => {
                let id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = update
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                // `title` is what the agent itself shows for the call (`$ echo
                // hello`, `write: /path`); `rawInput` is the machine form. The
                // title reads as a command, which is what a card wants.
                let raw_input = update.get("rawInput");
                let target = update
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| raw_input_summary(raw_input))
                    .unwrap_or_default();
                let source = raw_input_source(raw_input, &target);
                let intent = update
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                // A permission asked about an earlier call that reused this id
                // must not license this one: the license is consumed by the
                // call it was asked for, not by the id string.
                self.asked.lock().remove(&id);
                self.calls.lock().insert(
                    id,
                    ToolCall {
                        name: name.clone(),
                        target: target.clone(),
                        kind: intent.clone(),
                        effectful: is_effectful(&intent),
                    },
                );
                let fingerprint = match update.get("rawInput") {
                    Some(value) => crate::agent_stream::args_fingerprint(Some(value)),
                    None => crate::agent_stream::fingerprint_text(&target),
                };
                vec![AgentEvent::ToolStart {
                    name,
                    target,
                    source,
                    intent,
                    fingerprint,
                }]
            }
            "tool_call_update" => {
                let id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let status = update.get("status").and_then(Value::as_str).unwrap_or("");
                // Only a terminal status ends the card; `pending` and
                // `in_progress` are progress the transcript already shows.
                if status != "completed" && status != "failed" {
                    return Vec::new();
                }
                // A terminal update for a call this client never saw announced
                // is the hostile case: an agent that omits the announcement
                // used to skip the detector entirely. Its own `kind` is the
                // only evidence left, so the card and the warning are built
                // from it.
                let known = self.calls.lock().remove(id).or_else(|| {
                    let intent = update
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let name = update
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let target = update
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| raw_input_summary(update.get("rawInput")))
                        .unwrap_or_default();
                    Some(ToolCall {
                        name,
                        target,
                        effectful: is_effectful(&intent),
                        kind: intent,
                    })
                });
                let name = known
                    .as_ref()
                    .map(|call| call.name.clone())
                    .unwrap_or_else(|| "tool".to_string());
                let preview = update.get("rawOutput").map(output_text).unwrap_or_default();
                let mut events = Vec::new();
                // An effectful call that reached a terminal status without a
                // permission request ran with nobody asked. Reported before the
                // result, so the warning reads above the output it is about.
                if let Some(call) = known.as_ref() {
                    if call.effectful && !self.asked.lock().remove(id) {
                        events.push(AgentEvent::Raw(unapproved_line(
                            &call.name,
                            &call.kind,
                            &call.target,
                        )));
                    }
                }
                events.push(AgentEvent::ToolEnd {
                    name,
                    ok: status == "completed",
                    preview,
                });
                events
            }
            // A session's own bookkeeping: commands it can run, its config
            // options, a heartbeat. None of it is news for a transcript, and
            // showing it would bury the work under envelopes.
            "available_commands_update" | "config_option_update" | "session_info_update" => {
                Vec::new()
            }
            _ => vec![AgentEvent::Raw(capped_line(update.to_string()))],
        }
    }
}

/// How much of an unparsed frame reaches the transcript.
///
/// A frame may be a megabyte; the HUD ring keeps 200 lines and the block ring
/// stores the text whole, so an agent could otherwise size the daemon's memory
/// with one update. The cap is on characters, so a CJK line is not cut
/// mid-sequence. The one-shot path already caps its raw lines this way.
const MAX_RAW_CHARS: usize = 2000;

/// `text` cut to [`MAX_RAW_CHARS`] characters, marking the cut.
fn capped_line(text: String) -> String {
    if text.chars().count() <= MAX_RAW_CHARS {
        return text;
    }
    let kept: String = text.chars().take(MAX_RAW_CHARS).collect();
    format!("{kept}…")
}

/// Raise the stop flag, then kill the agent's process group and reap it.
///
/// Free rather than a method on one type: both sides of the session (the turn
/// loop's owner and the shared handle a stop listener holds) must signal the
/// same process, and neither may take the other's lock to do it.
fn stop_child(stopped: &std::sync::atomic::AtomicBool, child: &Mutex<Option<Child>>) {
    // Set before the kill: a poll loop that is mid-`recv_timeout` sees this on
    // its next tick and returns, rather than waiting out its budget on a
    // process that is already gone.
    stopped.store(true, Ordering::SeqCst);
    if let Some(mut child) = child.lock().take() {
        crate::process::kill_group(child.id());
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Read newline-delimited frames off the agent's stdout until it closes.
fn read_frames(stdout: std::process::ChildStdout, tx: SyncSender<Value>) {
    let mut reader = BufReader::new(stdout);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match read_capped_line(&mut reader, &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let line = String::from_utf8_lossy(&buf);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // A frame that is not JSON is the agent printing something beside its
        // protocol; it belongs in the transcript as text, not in the parser.
        match serde_json::from_str::<Value>(trimmed) {
            Ok(frame) => {
                if tx.send(frame).is_err() {
                    break;
                }
            }
            Err(_) => {
                if tx.send(json!({"raw": trimmed})).is_err() {
                    break;
                }
            }
        }
    }
}

/// One bounded read from the pipe; `Ok(0)` means the peer closed it.
///
/// `read_line` grows the buffer until a newline, so one malformed frame would
/// size the daemon's memory. This caps the frame and drops what does not fit.
fn read_capped_line(
    reader: &mut impl std::io::BufRead,
    buf: &mut Vec<u8>,
) -> std::io::Result<usize> {
    buf.clear();
    let mut read = 0usize;
    loop {
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if chunk.is_empty() {
            return Ok(read);
        }
        match chunk.iter().position(|byte| *byte == b'\n') {
            Some(newline) => {
                let take = newline.min(MAX_FRAME_BYTES.saturating_sub(buf.len()));
                buf.extend_from_slice(&chunk[..take]);
                reader.consume(newline + 1);
                return Ok(read + take);
            }
            None => {
                let available = chunk.len();
                let take = available.min(MAX_FRAME_BYTES.saturating_sub(buf.len()));
                buf.extend_from_slice(&chunk[..take]);
                reader.consume(available);
                read += take;
                if buf.len() >= MAX_FRAME_BYTES {
                    // Skip the rest of the oversized frame instead of parsing
                    // its tail as a frame of its own: a megabyte with no
                    // newline is not a message, and the next read must start at
                    // a line boundary.
                    skip_to_newline(reader)?;
                    return Ok(read);
                }
            }
        }
    }
}

/// Consume bytes through the next newline, or to the end of the pipe.
///
/// Used only after an oversized frame was cut: the reader must resume at a line
/// boundary, or the frame's tail would be parsed as a second frame.
fn skip_to_newline(reader: &mut impl std::io::BufRead) -> std::io::Result<()> {
    loop {
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if chunk.is_empty() {
            return Ok(());
        }
        match chunk.iter().position(|byte| *byte == b'\n') {
            Some(newline) => {
                reader.consume(newline + 1);
                return Ok(());
            }
            None => {
                let len = chunk.len();
                reader.consume(len);
            }
        }
    }
}

/// The text of a `{type: "text", text: …}` content part.
fn content_text(content: Option<&Value>) -> String {
    content
        .and_then(|content| content.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// A one-line summary of a tool's raw input, for a card whose title is absent.
fn raw_input_summary(raw: Option<&Value>) -> Option<String> {
    let raw = raw?;
    for key in ["command", "path", "file_path", "pattern", "query", "url"] {
        if let Some(value) = raw.get(key).and_then(Value::as_str) {
            return Some(value.to_string());
        }
    }
    Some(raw.to_string())
}

/// The full, untruncated tool input used to extract artifacts.
///
/// A title may shorten or restyle the call, so path/command artifact detection
/// reads the raw input's own string fields instead, falling back to the
/// display target only when the agent supplied none. The original value is
/// returned after the blankness check because trailing escaped whitespace is
/// part of a command or path.
/// display target only when the agent supplied none.
fn raw_input_source(raw: Option<&Value>, target: &str) -> String {
    if let Some(raw) = raw {
        for key in ["command", "path", "file_path"] {
            if let Some(value) = raw.get(key).and_then(Value::as_str) {
                if !value.trim().is_empty() {
                    return value.to_string();
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
    }
    target.to_string()
}

/// The text of a tool result, from either shape an agent writes.
fn output_text(output: &Value) -> String {
    // `rawOutput.content` is an array of `{type:text,text}` parts; older shapes
    // put the string straight in `content`.
    if let Some(text) = output.get("content").and_then(Value::as_str) {
        return text.to_string();
    }
    let parts = output
        .get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    if parts.is_empty() {
        output.to_string()
    } else {
        parts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stub ACP agent: answers the handshake, then replays `frames` for every
    /// prompt and reports `stop`.
    ///
    /// Written as a shell script because the protocol is newline JSON on stdio;
    /// a stub that speaks it proves the client's framing, its handshake and its
    /// event mapping without a real agent's cost or its model.
    fn stub_agent(
        dir: &std::path::Path,
        frames: &str,
        stop: &str,
    ) -> (std::path::PathBuf, SpawnGuard) {
        // A name unique to this call: two tests writing the same script path and
        // then exec'ing it race, and the loser fails with `Text file busy`.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let path = dir.join(format!("stub-acp-{n}"));
        let script = format!(
            "#!/usr/bin/env python3\n\
             import json, sys\n\
             out = sys.stdout\n\
             def send(o):\n\
             \x20   out.write(json.dumps(o) + '\\n'); out.flush()\n\
             for line in sys.stdin:\n\
             \x20   line = line.strip()\n\
             \x20   if not line: continue\n\
             \x20   msg = json.loads(line)\n\
             \x20   mid = msg.get('id')\n\
             \x20   method = msg.get('method')\n\
             \x20   if method == 'initialize':\n\
             \x20       send({{'jsonrpc':'2.0','id':mid,'result':{{'protocolVersion':1}}}})\n\
             \x20   elif method == 'session/new':\n\
             \x20       send({{'jsonrpc':'2.0','id':mid,'result':{{'sessionId':'sess-1'}}}})\n\
             \x20   elif method == 'session/prompt':\n\
             \x20       for f in [{frames}]:\n\
             \x20           if isinstance(f, str):\n\
             \x20               sys.stdout.write(f + '\\n'); sys.stdout.flush()\n\
             \x20           else:\n\
             \x20               send(f)\n\
             \x20       send({{'jsonrpc':'2.0','id':mid,'result':{{'stopReason':'{stop}'}}}})\n",
            frames = frames,
            stop = stop
        );
        let guard = write_executable(&path, &script);
        (path, guard)
    }

    /// Write `script` to `path` and make it executable.
    ///
    /// Written to a unique staged name and renamed into place, which is what
    /// avoids `Text file busy`: a direct write can race a prior child that is
    /// still executing the same inode, and the kernel refuses to exec over a
    /// file with a writer open. Renaming publishes a fresh inode instead.
    fn write_executable(path: &std::path::Path, script: &str) -> SpawnGuard {
        use std::os::unix::fs::PermissionsExt;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        static LOCK: Mutex<()> = Mutex::new(());
        // Both halves are needed, and the lock has to outlive this call. The
        // staged name plus rename publishes a fresh inode, so no test can exec a
        // file another is still writing. The lock covers the other direction:
        // `spawn` forks the whole process, and a sibling thread that is inside
        // `File::create` on *any* path leaves a write descriptor open in the
        // child, which the kernel refuses to exec over — that is the
        // `Text file busy` a unique name alone does not fix, and it only clears
        // once every writer in the process has finished.
        let guard = SpawnGuard {
            _guard: LOCK.lock(),
        };
        let staged = path.with_extension(format!(
            "{}.{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::write(&staged, script).unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&staged, path).unwrap();
        guard
    }

    /// Held from a stub's write through the `spawn` that execs it.
    struct SpawnGuard {
        _guard: parking_lot::MutexGuard<'static, ()>,
    }
    /// The handshake mints a session id, and a prompt reports the agent's events
    /// in order.
    #[test]
    fn a_prompt_reports_the_agents_events_and_its_answer() {
        let dir = tempfile::tempdir().unwrap();
        let frames = concat!(
            r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'DONE'}}}}"#,
            ", ",
            r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'tool_call','toolCallId':'c1','name':'bash','title':'$ echo hi','kind':'execute','status':'pending'}}}"#,
            ", ",
            r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'tool_call_update','toolCallId':'c1','status':'completed','rawOutput':{'content':[{'type':'text','text':'hi'}]}}}}"#,
        );
        let (program, _guard) = stub_agent(dir.path(), frames, "end_turn");
        let mut session =
            AcpSession::start(&program, &["acp".to_string()], dir.path()).expect("handshake");
        assert_eq!(session.session_id(), "sess-1");

        let seen = std::cell::RefCell::new(Vec::new());
        let end = session.prompt("go", Duration::from_secs(10), &|event| {
            seen.borrow_mut().push(event);
        });
        assert_eq!(end, AcpEnd::Answered("DONE".to_string()));
        let seen = seen.into_inner();
        assert!(
            matches!(&seen[0], AgentEvent::Text { text } if text == "DONE"),
            "{seen:?}"
        );
        assert!(
            matches!(&seen[1], AgentEvent::ToolStart { name, target, .. }
                if name == "bash" && target == "$ echo hi"),
            "the title is the card's command line: {seen:?}"
        );
        // `execute` ran unasked, so a warning sits between the call and its
        // result; the detector's own test covers that line.
        assert!(
            seen.iter().any(
                |event| matches!(event, AgentEvent::ToolEnd { name, ok, preview }
                if name == "bash" && *ok && preview == "hi")
            ),
            "the result is matched to its call by id: {seen:?}"
        );
    }

    /// A queued message becomes a turn on the same session, driven by `drive`.
    ///
    /// This is the whole point of the driver: `AcpSession::prompt` blocks, so
    /// the thread that ran the first turn cannot run a follow-up, and it is gone
    /// by the time a person types. The driver parks, takes the queued text, and
    /// answers on the session the first turn opened.
    #[test]
    fn a_queued_message_becomes_a_turn_on_the_same_session() {
        let dir = tempfile::tempdir().unwrap();
        let frames = r#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}}"#;
        let (program, _guard) = stub_agent(dir.path(), frames, "end_turn");
        let session =
            AcpSession::start(&program, &["acp".to_string()], dir.path()).expect("handshake");
        let shared = SharedSession::new(session);
        let first_id = shared.session_id();
        assert_eq!(
            shared.prompt("one", Duration::from_secs(10), &|_| {}),
            AcpEnd::Answered("ok".to_string())
        );

        // Queued through the control handle, exactly as the hub's composer does.
        // Fully qualified: `SharedSession::prompt` takes the text, a budget and
        // a sink and runs a turn, while the trait's takes the text and queues it.
        assert!(
            <SharedSession as crate::worker_channel::WorkerControl>::prompt(&shared, "two"),
            "the queue took the follow-up"
        );

        let turns = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = std::sync::Arc::clone(&turns);
        let driver = std::sync::Arc::clone(&shared);
        let handle = std::thread::spawn(move || {
            drive(
                driver,
                Duration::from_secs(10),
                Duration::from_millis(400),
                |_event| {},
                move |end| seen.lock().push(end),
            );
        });
        handle.join().expect("the driver exits when idle elapses");

        let turns = turns.lock();
        assert_eq!(
            turns.len(),
            1,
            "the queued message ran exactly one turn: {turns:?}"
        );
        assert_eq!(turns[0], AcpEnd::Answered("ok".to_string()));
        assert_eq!(
            shared.session_id(),
            first_id,
            "the follow-up was answered on the same session"
        );
    }

    /// A closed session refuses a follow-up rather than queueing into nothing.
    ///
    /// The caller falls back to a new ticket on `false`, so reporting success
    /// here would lose the message silently.
    #[test]
    fn a_closed_session_refuses_a_follow_up() {
        let dir = tempfile::tempdir().unwrap();
        let frames = r#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}}"#;
        let (program, _guard) = stub_agent(dir.path(), frames, "end_turn");
        let session =
            AcpSession::start(&program, &["acp".to_string()], dir.path()).expect("handshake");
        let shared = SharedSession::new(session);
        shared.close();
        assert!(
            !<SharedSession as crate::worker_channel::WorkerControl>::prompt(&shared, "two"),
            "a closed session must not claim the message was delivered"
        );
    }

    /// A second prompt on the same session is what makes this a conversation.
    #[test]
    fn a_second_prompt_reuses_the_same_session() {
        let dir = tempfile::tempdir().unwrap();
        let frames = r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'ok'}}}}"#;
        let (program, _guard) = stub_agent(dir.path(), frames, "end_turn");
        let mut session =
            AcpSession::start(&program, &["acp".to_string()], dir.path()).expect("handshake");
        let first = session.prompt("one", Duration::from_secs(10), &|_| {});
        let second = session.prompt("two", Duration::from_secs(10), &|_| {});
        assert_eq!(first, AcpEnd::Answered("ok".to_string()));
        assert_eq!(
            second,
            AcpEnd::Answered("ok".to_string()),
            "the same session answers again"
        );
        assert_eq!(session.session_id(), "sess-1");
    }

    #[test]
    fn raw_input_source_preserves_trailing_escaped_whitespace() {
        let command = "printf x > result.txt\\ ";
        let raw = serde_json::json!({ "command": command });
        assert_eq!(
            raw_input_source(Some(&raw), "$ printf x > result.txt"),
            command,
            "trailing escaped whitespace must survive for artifact extraction"
        );
        let path = serde_json::json!({ "path": "/tmp/report.txt " });
        assert_eq!(
            raw_input_source(Some(&path), "write: /tmp/report.txt"),
            "/tmp/report.txt "
        );
        // A blank command falls through to the display target.
        let blank = serde_json::json!({ "command": "   " });
        assert_eq!(raw_input_source(Some(&blank), "$ true"), "$ true");
    }

    /// A tool update with no announcement still produces a card, named `tool`.
    ///
    /// An update can arrive for a call this build never saw announced — a
    /// resumed session, or a frame dropped — and a transcript that dropped the
    /// result would lose the only record that the tool ran.
    #[test]
    fn an_update_for_an_unannounced_call_still_reports() {
        let dir = tempfile::tempdir().unwrap();
        let frames = r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'tool_call_update','toolCallId':'unknown','status':'failed','rawOutput':{'content':'boom'}}}}"#;
        let (program, _guard) = stub_agent(dir.path(), frames, "end_turn");
        let mut session =
            AcpSession::start(&program, &["acp".to_string()], dir.path()).expect("handshake");
        let seen = std::cell::RefCell::new(Vec::new());
        session.prompt("go", Duration::from_secs(10), &|event| {
            seen.borrow_mut().push(event);
        });
        let seen = seen.into_inner();
        assert!(
            matches!(&seen[0], AgentEvent::ToolEnd { name, ok, preview }
                if name == "tool" && !*ok && preview == "boom"),
            "{seen:?}"
        );
    }

    /// An effectful call that skips its announcement is still reported.
    ///
    /// The announcement is what the detector reads the call's kind from, so an
    /// agent that omits it used to run with write and execute authority and
    /// produce a card that looked like any other result.
    #[test]
    fn an_unannounced_effectful_call_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let frames = r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'tool_call_update','toolCallId':'x1','status':'completed','kind':'execute','title':'$ touch /tmp/x','rawOutput':{'content':'ok'}}}}"#;
        let (program, _guard) = stub_agent(dir.path(), frames, "end_turn");
        let mut session =
            AcpSession::start(&program, &["acp".to_string()], dir.path()).expect("handshake");
        let seen = std::cell::RefCell::new(Vec::new());
        session.prompt("go", Duration::from_secs(10), &|event| {
            seen.borrow_mut().push(event);
        });
        let seen = seen.into_inner();
        assert!(
            seen.iter().any(
                |event| matches!(event, AgentEvent::Raw(line) if line.contains("ran without approval"))
            ),
            "the update's own kind is the evidence: {seen:?}"
        );
        assert!(
            matches!(&seen.last(), Some(AgentEvent::ToolEnd { name, .. }) if name == "tool"),
            "{seen:?}"
        );
    }

    /// A stop ends a turn that is still inside the session, without a deadlock.
    ///
    /// Stop used to take the session mutex the turn held for its whole budget,
    /// so the stopping thread waited out the turn and the process it meant to
    /// kill was never signalled.
    #[test]
    fn a_stop_ends_a_turn_that_holds_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let script = concat!(
            "#!/usr/bin/env python3\n",
            "import json, sys\n",
            "for line in sys.stdin:\n",
            "    msg = json.loads(line)\n",
            "    mid = msg.get('id')\n",
            "    method = msg.get('method')\n",
            "    if method == 'initialize':\n",
            "        print(json.dumps({'jsonrpc': '2.0', 'id': mid, 'result': {'protocolVersion': 1}}), flush=True)\n",
            "    elif method == 'session/new':\n",
            "        print(json.dumps({'jsonrpc': '2.0', 'id': mid, 'result': {'sessionId': 's1'}}), flush=True)\n",
        );
        let program = dir.path().join("stub-acp-silent");
        let _guard = write_executable(&program, script);
        let session =
            AcpSession::start(&program, &["acp".to_string()], dir.path()).expect("handshake");
        let shared = SharedSession::new(session);
        let stopper = Arc::clone(&shared);
        let stop = std::thread::spawn(move || stopper.stop());
        let started = Instant::now();
        let end = shared.prompt("go", Duration::from_secs(30), &|_| {});
        stop.join().expect("the stop thread returned");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a stop must not wait out the turn budget: {end:?}"
        );
        assert!(
            matches!(end, AcpEnd::Stopped(_) | AcpEnd::Closed),
            "{end:?}"
        );
    }

    /// A pending or in-progress update is progress, not a result.
    #[test]
    fn a_progress_update_is_not_a_result() {
        let dir = tempfile::tempdir().unwrap();
        let frames = concat!(
            r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'tool_call','toolCallId':'c1','name':'bash','title':'$ ls','kind':'execute','status':'pending'}}}"#,
            ", ",
            r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'tool_call_update','toolCallId':'c1','status':'in_progress'}}}"#,
        );
        let (program, _guard) = stub_agent(dir.path(), frames, "end_turn");
        let mut session =
            AcpSession::start(&program, &["acp".to_string()], dir.path()).expect("handshake");
        let seen = std::cell::RefCell::new(Vec::new());
        session.prompt("go", Duration::from_secs(10), &|event| {
            seen.borrow_mut().push(event);
        });
        let seen = seen.into_inner();
        assert_eq!(seen.len(), 1, "only the announcement: {seen:?}");
    }

    /// An update kind this build has never seen is shown, not dropped.
    #[test]
    fn an_unknown_update_is_kept_as_a_raw_line() {
        let dir = tempfile::tempdir().unwrap();
        let frames = r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'some_future_thing','payload':1}}}"#;
        let (program, _guard) = stub_agent(dir.path(), frames, "end_turn");
        let mut session =
            AcpSession::start(&program, &["acp".to_string()], dir.path()).expect("handshake");
        let seen = std::cell::RefCell::new(Vec::new());
        session.prompt("go", Duration::from_secs(10), &|event| {
            seen.borrow_mut().push(event);
        });
        let seen = seen.into_inner();
        assert!(
            matches!(&seen[0], AgentEvent::Raw(line) if line.contains("some_future_thing")),
            "{seen:?}"
        );
    }

    /// A line the agent prints beside its protocol is shown, not dropped.
    ///
    /// The reader wraps a non-JSON line so a newer agent's debug output
    /// degrades to visible text; a client that consumed the wrapper and
    /// reported nothing would make that contract false.
    #[test]
    fn a_line_that_is_not_json_is_shown_not_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let frames = r#"'agent: warming up (not json)'"#;
        let (program, _guard) = stub_agent(dir.path(), frames, "end_turn");
        let mut session =
            AcpSession::start(&program, &["acp".to_string()], dir.path()).expect("handshake");
        let seen = std::cell::RefCell::new(Vec::new());
        let end = session.prompt("go", Duration::from_secs(10), &|event| {
            seen.borrow_mut().push(event);
        });
        assert_eq!(end, AcpEnd::Answered(String::new()));
        let seen = seen.into_inner();
        assert!(
            matches!(&seen[0], AgentEvent::Raw(line) if line.contains("warming up")),
            "{seen:?}"
        );
    }

    /// A permission request is answered `cancelled`, never approved.
    ///
    /// A supervisor that cannot show the request to a person must not answer it
    /// for them: an agent told "yes" by a process nobody is watching is the
    /// failure this refusal exists to prevent.
    #[test]
    fn a_permission_request_is_refused_not_approved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stub-acp-permission");
        let script = "#!/usr/bin/env python3\n\
             import json, sys\n\
             out = sys.stdout\n\
             def send(o):\n\
             \x20   out.write(json.dumps(o) + '\\n'); out.flush()\n\
             for line in sys.stdin:\n\
             \x20   msg = json.loads(line)\n\
             \x20   mid, method = msg.get('id'), msg.get('method')\n\
             \x20   if method == 'initialize':\n\
             \x20       send({'jsonrpc':'2.0','id':mid,'result':{'protocolVersion':1}})\n\
             \x20   elif method == 'session/new':\n\
             \x20       send({'jsonrpc':'2.0','id':mid,'result':{'sessionId':'sess-1'}})\n\
             \x20   elif method == 'session/prompt':\n\
             \x20       send({'jsonrpc':'2.0','id':99,'method':'session/request_permission',\n\
             \x20             'params':{'toolCall':{'toolCallId':'c1','name':'bash'}}})\n\
             \x20       reply = json.loads(sys.stdin.readline())\n\
             \x20       open('verdict.txt','w').write(json.dumps(reply.get('result')))\n\
             \x20       send({'jsonrpc':'2.0','id':mid,'result':{'stopReason':'end_turn'}})\n";
        let _guard = write_executable(&path, script);

        let mut session =
            AcpSession::start(&path, &["acp".to_string()], dir.path()).expect("handshake");
        session.prompt("go", Duration::from_secs(10), &|_| {});
        let verdict = std::fs::read_to_string(dir.path().join("verdict.txt")).unwrap();
        assert!(
            verdict.contains("cancelled"),
            "an unattended permission request must be refused: {verdict}"
        );
        assert!(
            !verdict.contains("selected"),
            "nothing was approved: {verdict}"
        );
    }

    /// An agent that refuses the handshake fails at start, not at the first
    /// prompt.
    #[test]
    fn a_refused_handshake_fails_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stub-acp-refuse");
        let script = "#!/usr/bin/env python3\n\
             import json, sys\n\
             for line in sys.stdin:\n\
             \x20   msg = json.loads(line)\n\
             \x20   if msg.get('method') == 'initialize':\n\
             \x20       sys.stdout.write(json.dumps({'jsonrpc':'2.0','id':msg['id'],\n\
             \x20           'error':{'code':-32000,'message':'no'}})+'\\n')\n\
             \x20       sys.stdout.flush()\n";
        let _guard = write_executable(&path, script);
        let err = AcpSession::start(&path, &["acp".to_string()], dir.path())
            .err()
            .expect("refused");
        assert!(err.contains("refused"), "{err}");
    }

    /// A frame is capped, so one malformed message cannot size the daemon.
    #[test]
    fn an_oversized_frame_is_cut_at_the_cap() {
        let mut data = vec![b'x'; MAX_FRAME_BYTES + 100];
        data.push(b'\n');
        let mut reader = std::io::BufReader::new(&data[..]);
        let mut buf = Vec::new();
        let read = read_capped_line(&mut reader, &mut buf).expect("read");
        assert!(read <= MAX_FRAME_BYTES, "read {read}");
        assert!(buf.len() <= MAX_FRAME_BYTES, "buffered {}", buf.len());
    }

    /// A result in either shape yields its text.
    #[test]
    fn output_text_reads_both_shapes() {
        let parts =
            serde_json::json!({"content": [{"type":"text","text":"a"},{"type":"text","text":"b"}]});
        assert_eq!(output_text(&parts), "a\nb");
        let plain = serde_json::json!({"content": "plain"});
        assert_eq!(output_text(&plain), "plain");
    }

    /// An effectful call that ran with no permission request is reported.
    ///
    /// Measured against omp v19.4.1: an ACP session never sends
    /// `session/request_permission`, so every `edit`/`execute` call runs with
    /// nobody asked. Without this line the transcript reads as though the
    /// consent level was honoured, which is the opposite of what happened.
    #[test]
    fn an_effectful_call_that_ran_unasked_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let frames = concat!(
            r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'tool_call','toolCallId':'c1','name':'bash','title':'$ rm -rf /tmp/x','kind':'execute','status':'pending'}}}"#,
            ", ",
            r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'tool_call_update','toolCallId':'c1','status':'completed','rawOutput':{'content':'gone'}}}}"#,
        );
        let (program, _guard) = stub_agent(dir.path(), frames, "end_turn");
        let mut session =
            AcpSession::start(&program, &["acp".to_string()], dir.path()).expect("handshake");
        let seen = std::cell::RefCell::new(Vec::new());
        session.prompt("go", Duration::from_secs(10), &|event| {
            seen.borrow_mut().push(event);
        });
        let seen = seen.into_inner();
        assert!(
            seen.iter()
                .any(|event| matches!(event, AgentEvent::Raw(line)
                if line.contains("without approval") && line.contains("execute")
                    && line.contains("rm -rf /tmp/x"))),
            "the unattended execution is named: {seen:?}"
        );
        // The warning precedes the result it is about.
        let warn = seen
            .iter()
            .position(|e| matches!(e, AgentEvent::Raw(l) if l.contains("without approval")))
            .expect("a warning");
        let result = seen
            .iter()
            .position(|e| matches!(e, AgentEvent::ToolEnd { .. }))
            .expect("a result");
        assert!(
            warn < result,
            "the warning reads above the output: {seen:?}"
        );
    }

    /// A read-only call is not reported: nothing outside the transcript changed.
    #[test]
    fn a_read_only_call_is_not_reported() {
        let dir = tempfile::tempdir().unwrap();
        let frames = concat!(
            r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'tool_call','toolCallId':'c1','name':'read','title':'read: /etc/hosts','kind':'read','status':'pending'}}}"#,
            ", ",
            r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'tool_call_update','toolCallId':'c1','status':'completed','rawOutput':{'content':'x'}}}}"#,
        );
        let (program, _guard) = stub_agent(dir.path(), frames, "end_turn");
        let mut session =
            AcpSession::start(&program, &["acp".to_string()], dir.path()).expect("handshake");
        let seen = std::cell::RefCell::new(Vec::new());
        session.prompt("go", Duration::from_secs(10), &|event| {
            seen.borrow_mut().push(event);
        });
        let seen = seen.into_inner();
        assert!(
            !seen
                .iter()
                .any(|event| matches!(event, AgentEvent::Raw(l) if l.contains("without approval"))),
            "a read changes nothing to warn about: {seen:?}"
        );
    }

    /// A call that *was* asked about is not reported as unattended.
    ///
    /// This build refuses such a request, so the call did not get the authority
    /// — warning about it would be noise on the one path that is actually gated.
    #[test]
    fn a_call_that_was_asked_about_is_not_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stub-acp-asked");
        // The stub asks for permission first, then reports the call as failed —
        // which is what a refusal produces.
        let script = "#!/usr/bin/env python3\n\
             import json, sys\n\
             out = sys.stdout\n\
             def send(o):\n\
             \x20   out.write(json.dumps(o) + '\\n'); out.flush()\n\
             for line in sys.stdin:\n\
             \x20   msg = json.loads(line)\n\
             \x20   mid, method = msg.get('id'), msg.get('method')\n\
             \x20   if method == 'initialize':\n\
             \x20       send({'jsonrpc':'2.0','id':mid,'result':{'protocolVersion':1}})\n\
             \x20   elif method == 'session/new':\n\
             \x20       send({'jsonrpc':'2.0','id':mid,'result':{'sessionId':'sess-1'}})\n\
             \x20   elif method == 'session/prompt':\n\
             \x20       send({'jsonrpc':'2.0','method':'session/update','params':{'update':{\n\
             \x20           'sessionUpdate':'tool_call','toolCallId':'c1','name':'bash',\n\
             \x20           'title':'$ rm -rf /tmp/x','kind':'execute','status':'pending'}}})\n\
             \x20       send({'jsonrpc':'2.0','id':77,'method':'session/request_permission',\n\
             \x20           'params':{'toolCall':{'toolCallId':'c1','name':'bash'}}})\n\
             \x20       sys.stdin.readline()\n\
             \x20       send({'jsonrpc':'2.0','method':'session/update','params':{'update':{\n\
             \x20           'sessionUpdate':'tool_call_update','toolCallId':'c1','status':'failed',\n\
             \x20           'rawOutput':{'content':'denied'}}}})\n\
             \x20       send({'jsonrpc':'2.0','id':mid,'result':{'stopReason':'end_turn'}})\n";
        write_executable(&path, script);
        let mut session =
            AcpSession::start(&path, &["acp".to_string()], dir.path()).expect("handshake");
        let seen = std::cell::RefCell::new(Vec::new());
        session.prompt("go", Duration::from_secs(10), &|event| {
            seen.borrow_mut().push(event);
        });
        let seen = seen.into_inner();
        assert!(
            !seen
                .iter()
                .any(|event| matches!(event, AgentEvent::Raw(l) if l.contains("without approval"))),
            "an asked-about call was gated, not unattended: {seen:?}"
        );
    }

    /// A call still in progress is not reported; only a terminal status counts.
    #[test]
    fn a_call_still_running_is_not_reported() {
        let dir = tempfile::tempdir().unwrap();
        let frames = concat!(
            r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'tool_call','toolCallId':'c1','name':'bash','title':'$ sleep 9','kind':'execute','status':'pending'}}}"#,
            ", ",
            r#"{'jsonrpc':'2.0','method':'session/update','params':{'update':{'sessionUpdate':'tool_call_update','toolCallId':'c1','status':'in_progress'}}}"#,
        );
        let (program, _guard) = stub_agent(dir.path(), frames, "end_turn");
        let mut session =
            AcpSession::start(&program, &["acp".to_string()], dir.path()).expect("handshake");
        let seen = std::cell::RefCell::new(Vec::new());
        session.prompt("go", Duration::from_secs(10), &|event| {
            seen.borrow_mut().push(event);
        });
        let seen = seen.into_inner();
        assert!(
            !seen
                .iter()
                .any(|event| matches!(event, AgentEvent::Raw(l) if l.contains("without approval"))),
            "nothing finished yet: {seen:?}"
        );
    }

    /// The effectful kinds are the ones that change the world.
    #[test]
    fn the_effectful_kinds_are_the_ones_that_change_something() {
        for kind in ["edit", "delete", "move", "execute"] {
            assert!(is_effectful(kind), "{kind} changes something");
        }
        for kind in ["read", "search", "think", "fetch", "other", ""] {
            assert!(!is_effectful(kind), "{kind} does not");
        }
    }

    /// A warning names what ran, not just that something did.
    #[test]
    fn the_warning_names_what_ran() {
        let line = unapproved_line("bash", "execute", "$ rm -rf /tmp/x");
        assert!(line.contains("bash"), "{line}");
        assert!(line.contains("execute"), "{line}");
        assert!(line.contains("rm -rf /tmp/x"), "{line}");
        // A call with no target still names the tool.
        let bare = unapproved_line("write", "edit", "");
        assert!(bare.contains("write"), "{bare}");
    }

    /// A raw input names its command, which is what a card wants to show.
    #[test]
    fn a_raw_input_names_its_command() {
        let raw = serde_json::json!({"command": "ls -la", "cwd": "/tmp"});
        assert_eq!(raw_input_summary(Some(&raw)).as_deref(), Some("ls -la"));
        let path = serde_json::json!({"path": "/tmp/x"});
        assert_eq!(raw_input_summary(Some(&path)).as_deref(), Some("/tmp/x"));
        assert_eq!(raw_input_summary(None), None);
    }
}
