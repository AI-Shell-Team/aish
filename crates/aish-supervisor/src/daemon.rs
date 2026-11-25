//! The resident supervisor daemon: IPC protocol, server loop and client.
//!
//! The supervisor state machine ([`aish_supervisor::Supervisor`]) is a leaf
//! crate with no shell dependency; this module moves it into its own process
//! so work outlives the REPL. The shell talks to it over a Unix socket with
//! newline-delimited JSON (one request line → one response line, ids matched),
//! the same wire shape the sandbox daemon uses.
//!
//! Process shape (see docs/supervisor-daemon.md §2):
//! - same binary, hidden flag `--supervisor-daemon`
//! - socket at `$XDG_RUNTIME_DIR/aish/supervisor.sock` (0600)
//! - discovery sidecar `~/.local/share/aish/supervisor-daemon.json`
//! - the daemon is the only writer of `supervisor.db`

use crate::domain::Trigger;
use crate::{Delivery, Executor, Runtime, Store, Supervisor, TimerSpec};
use aish_core::WorkerOutput;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Protocol version; a client against a mismatched daemon is refused early.
pub const PROTOCOL_VERSION: u32 = 1;

/// How long one request may take before the client gives up on it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Output tail lines carried per ticket in a View response.
pub const OUTPUT_TAIL_PER_TICKET: usize = 60;
/// Cap on total output tail lines across all rows in one View response.
pub const OUTPUT_TAIL_TOTAL: usize = 200;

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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", content = "args")]
pub enum Request {
    /// Handshake: check the daemon is there and speaks the same protocol.
    Ping,
    /// Submit a task trigger (content-addressed; duplicates are no-ops).
    Delegate { trigger: Trigger },
    /// Answer a worker's question.
    Answer { ticket: String, text: String },
    /// Send the worker a message without an open question.
    Say { ticket: String, text: String },
    /// Retry a failed ticket.
    Retry { ticket: String },
    /// Stop a ticket.
    Stop { ticket: String },
    /// Register a periodic task.
    Schedule { timer: TimerSpec },
    /// Remove a periodic task.
    Unschedule { timer_id: String },
    /// The whole panel state.
    View,
    /// Drain, persist and exit.
    Shutdown,
}

/// One response line, `id` echoed from the request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Response {
    pub id: String,
    #[serde(flatten)]
    pub body: ResponseBody,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
                // second ticket (or a duplicate input on the same thread). The
                // engine treats a repeat as a follow-up, so the daemon compares
                // against what the thread already holds before calling it.
                let duplicate = self
                    .supervisor
                    .view()
                    .rows()
                    .iter()
                    .any(|row| row.thread == trigger.thread.0);
                if duplicate {
                    return ResponseBody::no("duplicate trigger");
                }
                match self.supervisor.receive(trigger) {
                    Some(decision) => {
                        self.persist();
                        ResponseBody::yes(serde_json::json!({
                            "decision": format!("{decision:?}"),
                        }))
                    }
                    None => ResponseBody::no("duplicate trigger"),
                }
            }
            Request::Answer { ticket, text } => self.command(self.supervisor.answer(ticket, text)),
            Request::Say { ticket, text } => self.command(self.supervisor.say(ticket, text)),
            Request::Retry { ticket } => self.command(self.supervisor.retry(ticket)),
            Request::Stop { ticket } => self.command(self.supervisor.stop(ticket)),
            Request::Schedule { timer } => {
                self.supervisor.schedule(timer.clone());
                self.persist();
                ResponseBody::yes(serde_json::json!({ "id": timer.id }))
            }
            Request::Unschedule { timer_id } => {
                self.supervisor.unschedule(timer_id);
                self.persist();
                ResponseBody::yes(serde_json::json!({}))
            }
            Request::View => {
                let view = self.supervisor.view();
                match serde_json::to_value(ViewWire::from_with_output(&view, &self.output)) {
                    Ok(payload) => ResponseBody::yes(payload),
                    Err(err) => ResponseBody::no(err.to_string()),
                }
            }
            Request::Shutdown => {
                self.persist();
                ResponseBody::yes(serde_json::json!({ "bye": true }))
            }
        }
    }

    /// Single-writer persistence: every state change lands immediately, so a
    /// crash never loses more than the in-flight effects.
    fn persist(&self) {
        if let Some(store) = &self.store {
            if let Err(err) = self.supervisor.save(store) {
                tracing::warn!(%err, "supervisor daemon: save failed");
            }
        }
    }

    fn command(&self, result: Result<(), crate::Refusal>) -> ResponseBody {
        match result {
            Ok(()) => {
                self.persist();
                ResponseBody::yes(serde_json::json!({}))
            }
            Err(refusal) => ResponseBody::no(format!("{refusal:?}")),
        }
    }
}

/// The `View` projection as wire data. Built by hand rather than deriving
/// Serialize on the crate types: `Stage`/`TicketRow` live in a crate that
/// does not depend on serde, and the panel only needs flat fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ViewWire {
    pub rows: Vec<TicketRowWire>,
    pub pending_effects: usize,
    pub waiting_count: usize,
    pub open_count: usize,
    pub summary: String,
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
    /// Recent worker output lines (tail of the shared ring); empty when the
    /// ticket has produced no output yet.
    #[serde(default)]
    pub output_tail: Vec<String>,
}

impl ViewWire {
    pub fn from(view: &crate::View) -> Self {
        Self::from_with_output(view, &Default::default())
    }

    /// Build the wire projection with output tails read from the shared ring.
    ///
    /// Each row carries up to [`OUTPUT_TAIL_PER_TICKET`] lines; the total is
    /// capped at [`OUTPUT_TAIL_TOTAL`] lines across rows so a View response
    /// stays small even with many active tickets.
    pub fn from_with_output(view: &crate::View, output: &WorkerOutput) -> Self {
        let mut total = 0usize;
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
                wire
            })
            .collect();
        Self {
            rows,
            pending_effects: view.pending_effects(),
            waiting_count: view.waiting_count(),
            open_count: view.open_count(),
            summary: view.summary(),
        }
    }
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
            output_tail: Vec::new(),
        }
    }
}

/// An executor that never runs: the daemon mode panel needs the type to
/// satisfy `Hooks`, but every pass is the daemon's job, so `run_pass` skips it
/// entirely. A defensive `run` that errors beats a panic if some path ever
/// reaches it.
pub struct NoopExecutor;

impl Executor for NoopExecutor {
    fn run(&self, ticket_id: &str, _prompt: &str) -> Result<Delivery, String> {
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
pub fn bind_socket(path: &PathBuf) -> Result<UnixListener, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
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

    pub fn delegate(&self, trigger: &Trigger) -> Result<(), ClientError> {
        self.exchange(&Request::Delegate {
            trigger: trigger.clone(),
        })?;
        Ok(())
    }

    pub fn schedule(&self, timer: &TimerSpec) -> Result<(), ClientError> {
        self.exchange(&Request::Schedule {
            timer: timer.clone(),
        })?;
        Ok(())
    }

    pub fn unschedule(&self, timer_id: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Unschedule {
            timer_id: timer_id.into(),
        })?;
        Ok(())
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

    pub fn retry(&self, ticket: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Retry {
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

    fn trigger(id: &str) -> Trigger {
        Trigger {
            id: id.to_string(),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: "do the thing".to_string(),
            thread: crate::domain::ThreadKey("sess".into()),
            at: 0,
        }
    }

    fn state() -> DaemonState {
        let supervisor = Arc::new(Supervisor::new());
        let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
        DaemonState {
            supervisor,
            runtime,
            store: None,
            output: Default::default(),
        }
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
        state
            .handle(&Request::Delegate {
                trigger: trigger("t-1"),
            })
            .yes_payload();
        let view = state.handle(&Request::View).yes_payload();
        let wire: ViewWire = serde_json::from_value(view).unwrap();
        assert_eq!(wire.rows.len(), 1);
        assert_eq!(wire.rows[0].id, "tk-t-1");
    }

    #[test]
    fn a_duplicate_delegate_is_refused_not_silently_dropped() {
        let state = state();
        let first = state.handle(&Request::Delegate {
            trigger: trigger("t-1"),
        });
        let second = state.handle(&Request::Delegate {
            trigger: trigger("t-1"),
        });
        assert!(matches!(first, ResponseBody::Yes { .. }));
        assert!(matches!(second, ResponseBody::No { .. }));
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
        supervisor.schedule(timer("t1", 60, 1234));
        store.save(&supervisor.export()).expect("saved");
        let restored = Supervisor::from_persisted(store.load());
        let timers = restored.timers();
        assert_eq!(timers.len(), 1);
        assert_eq!(timers[0].id, "t1");
        assert_eq!(timers[0].every_seconds, 60);
        assert_eq!(timers[0].next_due, 1234);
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
    }
}
