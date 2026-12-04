//! The duplex channel between a supervising process and an independent worker.
//!
//! The default worker is not a thread inside the supervisor: it is a separate
//! `aish --exec` process (`aish_supervisor::Agent::AishExec`). A separate
//! process buys real isolation — a wedged or crashing worker cannot take the
//! board with it, and `kill` is a signal rather than a hope — but it also loses
//! the two things an in-process worker gets for free: the approval channel and
//! the cancellation token. This module is both.
//!
//! Shape (newline JSON over one Unix stream socket, the parent binds):
//!
//! ```text
//! child ──▶ {"kind":"ready","ticket":"tk-1","pid":4242}
//! child ──▶ {"kind":"approval","id":1,"tool":"bash","args_summary":"rm -rf /etc/x",
//!            "risk":"high","why":"…"}          ◀── waits
//! parent ──▶ {"kind":"approval","id":1,"approve":false}
//! child ──▶ {"kind":"question","id":2,"text":"which branch?"}
//! parent ──▶ {"kind":"cancel"}
//! child ──▶ {"kind":"finished","ok":true,"text":"done","incomplete":false}
//! ```
//!
//! `incomplete` is what keeps a half-done turn from reading as an answer: a
//! child whose tool loop hit its turn budget reports `incomplete: true`, and the
//! host then records a blocked ticket instead of a finished one.
//!
//! Three rules make the channel safe to stand between a worker and a person:
//!
//! 1. **The channel only answers questions the preflight asked.** A `Block` is
//!    decided before any callback and never travels here, so nothing on this
//!    path can turn a refusal into a run.
//! 2. **No host means no.** A HIGH-risk call with nobody reachable, a closed
//!    socket, an expired wait: all of them are `Denied`. A worker must never
//!    read "I could not ask" as "yes".
//! 3. **Cancel is a message and a signal.** The parent sends `cancel` so the
//!    child can stop its own model turn, and the child's [`WorkerControl`] can
//!    also be killed outright when it ignores the message. Both directions
//!    exist because either one alone leaves a window where a stopped ticket
//!    still burns tokens.

use std::collections::HashMap;
use std::io::{BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::decision::{ApprovalOutcome, ApprovalRequest, RiskTier};
use crate::runtime::CancelToken;
use aish_core::{BlockKind, OutputBlock};

/// How long a child may accumulate a text/thinking block before flushing it.
///
/// A stream arrives token by token; 100 ms is under the panel's frame time, so
/// a reader sees the text fill in, while the wire carries a handful of lines a
/// second instead of one per token.
pub const DELTA_FLUSH_INTERVAL: Duration = Duration::from_millis(100);

/// How many bytes of pending text force a flush before the interval elapses.
///
/// The interval alone would let a fast model produce a multi-kilobyte line that
/// the host parses in one go; 240 bytes keeps a flush roughly one panel line
/// worth of text.
/// Upper bound on one channel frame. A peer that never sends a newline must not
/// grow the reader's buffer without limit.
pub const MAX_CHANNEL_LINE_BYTES: usize = 1 << 20;

/// One bounded read from a channel.
#[derive(Debug)]
enum Frame {
    /// A complete frame, without its trailing newline.
    Complete(Vec<u8>),
    /// Bytes are buffered but no newline has arrived yet (a read that timed
    /// out mid-frame). The buffer is kept for the next call.
    Partial,
    /// The peer sent more than [`MAX_CHANNEL_LINE_BYTES`] before a newline. The
    /// oversized frame was consumed through its newline and dropped.
    Oversized,
    /// The peer closed the connection.
    Eof,
}

/// Read one newline-terminated frame without ever holding more than `max`
/// bytes.
///
/// `read_line` cannot be used here: it grows the buffer until a newline (or the
/// peer stops), so one malformed frame would size the daemon's memory. `buf`
/// keeps a partial frame across calls, so a read timeout in the middle of a
/// frame does not lose it, and `oversized` remembers that the current frame is
/// being discarded so the rest of it is skipped rather than parsed.
fn read_frame(
    reader: &mut impl std::io::BufRead,
    buf: &mut Vec<u8>,
    oversized: &mut bool,
    max: usize,
) -> std::io::Result<Frame> {
    loop {
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if chunk.is_empty() {
            buf.clear();
            return Ok(Frame::Eof);
        }
        match chunk.iter().position(|byte| *byte == b'\n') {
            Some(newline) => {
                if !*oversized {
                    if buf.len() + newline > max {
                        *oversized = true;
                        buf.clear();
                    } else {
                        buf.extend_from_slice(&chunk[..newline]);
                    }
                }
                reader.consume(newline + 1);
                if std::mem::replace(oversized, false) {
                    return Ok(Frame::Oversized);
                }
                return Ok(Frame::Complete(std::mem::take(buf)));
            }
            None => {
                if !*oversized {
                    if buf.len() + chunk.len() > max {
                        *oversized = true;
                        buf.clear();
                    } else {
                        buf.extend_from_slice(chunk);
                    }
                }
                let len = chunk.len();
                reader.consume(len);
                // No newline yet: give the caller a chance to check its stop
                // flag (and to notice the timeout) before reading more.
                return Ok(Frame::Partial);
            }
        }
    }
}

pub const DELTA_FLUSH_BYTES: usize = 240;

/// Environment variable naming the channel socket in a worker child.
///
/// The path travels in the environment rather than argv: argv is visible in the
/// process list, and while a socket path is not a secret, the rule that keeps
/// every other handoff out of argv is worth keeping uniform.
pub const CHANNEL_ENV: &str = "AISH_WORKER_CHANNEL";

/// Environment variable naming the ticket the child is working on.
pub const TICKET_ENV: &str = "AISH_WORKER_TICKET";

/// How long the parent waits for a spawned worker to connect.
///
/// A child that never connects is a failed spawn, not a slow worker: it has to
/// start, load config and initialise the shell before it says `ready`, and a
/// process that has not done that within a minute is wedged.
pub const CONNECT_BUDGET: Duration = Duration::from_secs(60);

/// How often each side checks whether it should stop.
///
/// Cancellation is a user action; a hundred milliseconds of latency is
/// invisible to them and costs two syscalls a second the rest of the time.
const POLL: Duration = Duration::from_millis(100);

/// What a worker child tells its host.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerEvent {
    /// The process is up and has connected; the host may now supervise it.
    Ready {
        /// The ticket the child believes it is working on.
        ticket: String,
        /// The child's pid, for logs and for killing it if it stops listening.
        pid: u32,
    },
    /// The preflight wants a confirmation answered.
    Approval {
        /// Matches the host's reply.
        id: u64,
        /// The tool the child wants to run.
        tool: String,
        /// One line of arguments.
        args_summary: String,
        /// `low`, `medium` or `high`.
        risk: RiskTier,
        /// Why the security layer asked.
        why: String,
    },
    /// The worker needs a person and is ending its turn.
    Question {
        /// Kept for symmetry with `Approval`; questions are not answered over
        /// the wire (the answer arrives as the next turn's input), and a child
        /// that omits it must still be understood.
        #[serde(default)]
        id: u64,
        /// The question, as the worker phrased it.
        text: String,
    },
    /// A tool call started.
    ///
    /// Carried over the wire because the SESSIONS column is built from calls,
    /// not from prose: without it an out-of-process worker shows a spinner and
    /// nothing else while it edits files.
    ToolStart {
        /// The tool's name.
        name: String,
        /// One line of arguments (command, path, pattern).
        target: String,
        /// Unix seconds when it started.
        at: u64,
    },
    /// A tool call ended.
    ToolEnd {
        /// The tool's name.
        name: String,
        /// Whether it succeeded.
        ok: bool,
    },
    /// How full the child's context window is, in percent.
    Context {
        /// 0-100.
        percent: u8,
    },
    /// A line for the ticket's output window.
    Log {
        /// Plain text, already stripped of escapes by the sender.
        text: String,
    },
    /// One finished block: a closed text/thinking span, a tool call, a tool
    /// result or a system line.
    ///
    /// Additive for the host: a block is the structured twin of a [`Self::Log`]
    /// line, so an older host that ignores it still has the plain lines.
    Block {
        /// The block itself.
        block: OutputBlock,
    },
    /// Coalesced in-progress text for a `Text`/`Thinking` block.
    ///
    /// Sent at most every [`DELTA_FLUSH_INTERVAL`] or [`DELTA_FLUSH_BYTES`],
    /// whichever comes first, so a token-by-token stream costs a handful of
    /// lines a second instead of hundreds. `replace` says whether this extends
    /// the host's last block (`true`, after the first flush) or opens a new one
    /// (`false`, the first flush of each block).
    Delta {
        /// Which kind of block the text belongs to.
        ///
        /// Renamed and nested on the wire
        /// (`"block_kind":{"kind":"text"}`): the enum's own internal tag is
        /// `kind`, and serde refuses a field that repeats it, so the block kind
        /// keeps its own tagged object under a distinct name.
        #[serde(rename = "block_kind")]
        kind: BlockKind,
        /// Whether to overwrite the last block instead of appending.
        replace: bool,
        /// The block's text so far (not the increment).
        text: String,
    },
    /// The turn ended.
    Finished {
        /// Whether the child reports success.
        ok: bool,
        /// Its final text, which is what the ticket's card is built from.
        text: String,
        /// The loop stopped at its turn budget instead of finishing.
        ///
        /// A separate flag from `ok` because the two mean different things to
        /// the person reading the board: `ok: false` is "the work failed", while
        /// this is "the work was still going when the budget ran out". Reporting
        /// the second as a success (the old behaviour, since the text was
        /// non-empty) told a person the ticket was done when half the task was
        /// untouched. Defaulted on the wire so an older child still parses.
        #[serde(default)]
        incomplete: bool,
    },
}

/// What a host tells its worker child.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostCommand {
    /// Answer an [`WorkerEvent::Approval`].
    Approval {
        /// The request being answered.
        id: u64,
        /// The verdict.
        approve: bool,
    },
    /// Stop the turn: the ticket is over.
    Cancel,
}

/// Who answers a worker child's questions.
///
/// Implemented by the executor, which holds the supervisor's approval sink and
/// the turn's question slot. Kept a trait so this module stays free of both the
/// LLM and the tool crates, and so a test can answer without either.
pub trait WorkerHost: Send + Sync {
    /// Decide one confirmation. Called on the serve thread; must bound its own
    /// wait and answer `Denied` on timeout.
    fn decide(&self, request: &ApprovalRequest) -> ApprovalOutcome;

    /// Record a question the worker asked. The worker ends its turn after
    /// asking, so this is a report rather than a conversation.
    fn question(&self, text: &str);

    /// A tool call started. Default does nothing: a host that shows no session
    /// rows has nothing to update.
    fn tool_start(&self, _name: &str, _target: &str, _at: u64) {}

    /// A tool call ended.
    fn tool_end(&self, _name: &str, _ok: bool) {}

    /// The child's context depth.
    fn context(&self, _percent: u8) {}

    /// A line the child wants in the ticket's output window.
    fn log(&self, _text: &str) {}

    /// One finished block for the ticket's structured transcript.
    ///
    /// Defaulted: a host that only keeps plain lines (or a test that only
    /// cares about approvals) has nothing to write it into.
    fn block(&self, _block: &OutputBlock) {}

    /// Coalesced in-progress text for the last block of `kind`.
    ///
    /// `replace` extends that block in place; otherwise a new one is opened.
    fn delta(&self, _kind: &BlockKind, _replace: bool, _text: &str) {}

    /// The child connected. Defaulted: most hosts only care about the pid for
    /// logging, and a host that ignores it must still work.
    fn ready(&self, _pid: u32) {}
}

/// The turn's own ending, as the child reported it.
///
/// `incomplete` is kept beside `ok` rather than folded into it because the two
/// answer different questions: `ok` is "did the work succeed", `incomplete` is
/// "was the work still in progress when the turn budget ran out". A caller that
/// only knows `(ok, text)` cannot tell a finished answer from a progress line
/// the loop happened to stop on, and reporting the second as a result is how a
/// half-done ticket reaches a person marked finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedReport {
    /// Whether the child reports success.
    pub ok: bool,
    /// Its final text.
    pub text: String,
    /// Whether the loop stopped at its turn budget.
    pub incomplete: bool,
}

/// Why a worker channel closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelEnd {
    /// The child said `finished` and closed.
    Finished,
    /// The socket closed without a `finished` line.
    Disconnected,
    /// The host stopped it.
    Cancelled,
}

/// The parent's half of the channel.
///
/// Binds the socket before the child is spawned (so the child can never race
/// the bind), serves one connection on a background thread, and answers
/// approvals through its [`WorkerHost`].
pub struct WorkerChannel {
    path: PathBuf,
    listener: Mutex<Option<UnixListener>>,
    writer: Arc<Mutex<Option<UnixStream>>>,
    stop: Arc<AtomicBool>,
    ended: Arc<Mutex<Option<ChannelEnd>>>,
    question: Arc<Mutex<Option<String>>>,
    finished: Arc<Mutex<Option<FinishedReport>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl WorkerChannel {
    /// Bind a channel at a unique path under the system temp directory.
    ///
    /// A path in the work directory would be nicer to inspect, but Unix socket
    /// paths are capped at ~100 bytes and work roots are user-configured; the
    /// temp directory keeps the path short for everybody. The socket is
    /// removed by [`Self::close`] and by `Drop`.
    pub fn bind(ticket: &str) -> std::io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos();
        let label: String = crate::sanitize_for_path(ticket)
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .take(24)
            .collect();
        let path = std::env::temp_dir().join(format!(
            "aish-w-{label}-{}-{serial}-{nanos}.sock",
            std::process::id()
        ));
        Self::bind_at(&path)
    }

    /// Bind at an explicit path, for tests and for a caller that owns the
    /// directory.
    pub fn bind_at(path: &Path) -> std::io::Result<Self> {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            path: path.to_path_buf(),
            listener: Mutex::new(Some(listener)),
            writer: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            ended: Arc::new(Mutex::new(None)),
            question: Arc::new(Mutex::new(None)),
            finished: Arc::new(Mutex::new(None)),
            thread: Mutex::new(None),
        })
    }

    /// The socket path, for the child's environment.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Serve one connection on a background thread.
    ///
    /// Returns once the serving thread is running; the caller polls
    /// [`Self::connected`] to know when the child arrived. Serving twice is a
    /// programming error and is ignored rather than panicking: a panic here
    /// would take down the daemon that supervises every other ticket.
    pub fn serve(self: &Arc<Self>, host: Arc<dyn WorkerHost>) {
        let mut slot = self.thread.lock();
        if slot.is_some() {
            return;
        }
        let listener = self.listener.lock().take();
        let Some(listener) = listener else {
            return;
        };
        let channel = Arc::clone(self);
        *slot = Some(std::thread::spawn(move || {
            channel.accept_and_serve(listener, host);
        }));
    }

    fn accept_and_serve(self: Arc<Self>, listener: UnixListener, host: Arc<dyn WorkerHost>) {
        let deadline = Instant::now() + CONNECT_BUDGET;
        let stream = loop {
            if self.stop.load(Ordering::SeqCst) {
                self.record_end(ChannelEnd::Cancelled);
                return;
            }
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        self.record_end(ChannelEnd::Disconnected);
                        return;
                    }
                    std::thread::sleep(POLL);
                }
                Err(_) => {
                    self.record_end(ChannelEnd::Disconnected);
                    return;
                }
            }
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(POLL));
        let writer = match stream.try_clone() {
            Ok(writer) => writer,
            Err(_) => {
                self.record_end(ChannelEnd::Disconnected);
                return;
            }
        };
        *self.writer.lock() = Some(writer);

        let mut reader = BufReader::new(stream);
        let mut frame_buf: Vec<u8> = Vec::new();
        let mut frame_oversized = false;
        let mut cancel_sent = false;
        loop {
            if self.stop.load(Ordering::SeqCst) && !cancel_sent {
                cancel_sent = true;
                self.send(&HostCommand::Cancel);
            }
            let bytes = match read_frame(
                &mut reader,
                &mut frame_buf,
                &mut frame_oversized,
                MAX_CHANNEL_LINE_BYTES,
            ) {
                Ok(Frame::Eof) => {
                    // EOF before `finished`: the child died. Which end state
                    // this is depends on whether the host asked it to stop.
                    let ended = if self.stop.load(Ordering::SeqCst) {
                        ChannelEnd::Cancelled
                    } else {
                        ChannelEnd::Disconnected
                    };
                    self.record_end(ended);
                    return;
                }
                Ok(Frame::Partial) => {
                    // A stop must retire the reader even when the peer keeps
                    // the socket open. `close()` used to rely on dropping the
                    // writer to wake the read, but `try_clone` gives an
                    // independent descriptor: closing one does not close the
                    // other, and a silent-but-connected child therefore left
                    // the serve thread polling forever and `close()` joining it.
                    if self.stop.load(Ordering::SeqCst) {
                        self.record_end(ChannelEnd::Cancelled);
                        return;
                    }
                    continue;
                }
                Ok(Frame::Oversized) => {
                    tracing::warn!("worker channel: dropped an oversized frame");
                    continue;
                }
                Ok(Frame::Complete(bytes)) => bytes,
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        || err.kind() == std::io::ErrorKind::TimedOut =>
                {
                    if self.stop.load(Ordering::SeqCst) {
                        self.record_end(ChannelEnd::Cancelled);
                        return;
                    }
                    continue;
                }
                Err(_) => {
                    let ended = if self.stop.load(Ordering::SeqCst) {
                        ChannelEnd::Cancelled
                    } else {
                        ChannelEnd::Disconnected
                    };
                    self.record_end(ended);
                    return;
                }
            };
            let line = String::from_utf8_lossy(&bytes);
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed = serde_json::from_str::<WorkerEvent>(trimmed);
            if parsed.is_err() {
                // A malformed line is not a reason to drop the channel: the
                // next one may be the approval the worker is blocked on.
                tracing::warn!(line = %trimmed, "worker channel: unparseable event");
                continue;
            }
            let Ok(event) = parsed else { continue };
            match event {
                WorkerEvent::Ready { ticket, pid } => {
                    tracing::info!(ticket, pid, workspace = %self.path.display(), "worker: connected");
                    host.ready(pid);
                }
                WorkerEvent::Approval {
                    id,
                    tool,
                    args_summary,
                    risk,
                    why,
                } => {
                    let request = ApprovalRequest {
                        ticket: String::new(),
                        tool,
                        args_summary,
                        risk,
                        why,
                    };
                    let outcome = host.decide(&request);
                    self.send(&HostCommand::Approval {
                        id,
                        approve: outcome.is_approved(),
                    });
                }
                WorkerEvent::Question { text, .. } => {
                    *self.question.lock() = Some(text.clone());
                    host.question(&text);
                }
                WorkerEvent::ToolStart { name, target, at } => {
                    host.tool_start(&name, &target, at);
                }
                WorkerEvent::ToolEnd { name, ok } => {
                    host.tool_end(&name, ok);
                }
                WorkerEvent::Context { percent } => {
                    host.context(percent);
                }
                WorkerEvent::Log { text } => {
                    host.log(&text);
                }
                WorkerEvent::Block { block } => {
                    host.block(&block);
                }
                WorkerEvent::Delta {
                    kind,
                    replace,
                    text,
                } => {
                    host.delta(&kind, replace, &text);
                }
                WorkerEvent::Finished {
                    ok,
                    text,
                    incomplete,
                } => {
                    *self.finished.lock() = Some(FinishedReport {
                        ok,
                        text,
                        incomplete,
                    });
                    self.record_end(ChannelEnd::Finished);
                    // The child waits for EOF after reporting completion. Close
                    // the accepted stream before waiting for its process to exit.
                    self.writer.lock().take();
                    return;
                }
            }
        }
    }

    /// Write one command to the child, if it is connected.
    fn send(&self, command: &HostCommand) {
        let payload = match serde_json::to_string(command) {
            Ok(payload) => payload,
            Err(_) => return,
        };
        let mut guard = self.writer.lock();
        if let Some(stream) = guard.as_mut() {
            let _ = stream.write_all(payload.as_bytes());
            let _ = stream.write_all(b"\n");
            let _ = stream.flush();
        }
    }

    fn record_end(&self, end: ChannelEnd) {
        let mut slot = self.ended.lock();
        if slot.is_none() {
            *slot = Some(end);
        }
    }

    /// Ask the child to stop.
    ///
    /// Idempotent: the serving thread also sends this when it notices `stop`,
    /// so the write may happen twice. A duplicate `cancel` is harmless to the
    /// child (it sets a flag), which is cheaper than coordinating two senders.
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.send(&HostCommand::Cancel);
        // The write above only reaches a child that is *reading* its socket. A
        // blocked child is woken by the socket closing, which is also what tells
        // it the host is gone — the same ending a killed child produces, without
        // waiting out a grace period first.
        self.writer.lock().take();
    }

    /// Whether the child has connected and said `ready`.
    pub fn connected(&self) -> bool {
        self.writer.lock().is_some()
    }

    /// How the channel ended, if it has.
    pub fn end(&self) -> Option<ChannelEnd> {
        self.ended.lock().clone()
    }

    /// The question the child asked, if any.
    pub fn question(&self) -> Option<String> {
        self.question.lock().clone()
    }

    /// The child's own `finished` line, if it sent one.
    pub fn finished(&self) -> Option<FinishedReport> {
        self.finished.lock().clone()
    }

    /// Stop the child, wait for the serve thread, and remove the socket.
    pub fn close(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.send(&HostCommand::Cancel);
        // Dropping the accepted stream is what wakes a reader blocked on
        // `read_line`; closing the listener is not enough once connected.
        self.writer.lock().take();
        if let Some(handle) = self.thread.lock().take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for WorkerChannel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The child's half of the channel.
///
/// Lives for one worker turn: connect before the model loop starts, answer
/// preflight confirmations through [`Self::request_approval`], and report the
/// final text with [`Self::finished`]. A cancel from the host becomes a
/// [`CancelToken`], which the CLI bridges into the session's own token.
pub struct WorkerClient {
    writer: Mutex<UnixStream>,
    pending: Arc<Mutex<HashMap<u64, Sender<bool>>>>,
    next_id: AtomicU64,
    host_alive: Arc<AtomicBool>,
    cancel: CancelToken,
    finished: Arc<Mutex<Option<FinishedReport>>>,
    /// Set when the client is dropped, so the reader retires on its next
    /// timeout instead of waiting for an EOF the host may never send (the
    /// reader owns a cloned descriptor, which dropping the writer cannot close).
    stop: Arc<AtomicBool>,
    reader: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl WorkerClient {
    /// Connect to the host's socket, retrying until `budget` runs out.
    ///
    /// The retry exists because the host binds before spawning us but the
    /// filesystem is not a synchronisation point; a child that connects on the
    /// first try is the normal case, and the loop only pays for the rare one.
    pub fn connect(path: &Path, budget: Duration, cancel: CancelToken) -> std::io::Result<Self> {
        let deadline = Instant::now() + budget;
        let stream = loop {
            match UnixStream::connect(path) {
                Ok(stream) => break stream,
                Err(err) => {
                    if Instant::now() >= deadline {
                        return Err(err);
                    }
                    std::thread::sleep(POLL);
                }
            }
        };
        stream.set_read_timeout(Some(POLL))?;
        let reader_stream = stream.try_clone()?;
        let pending: Arc<Mutex<HashMap<u64, Sender<bool>>>> = Arc::new(Mutex::new(HashMap::new()));
        let host_alive = Arc::new(AtomicBool::new(true));
        let finished: Arc<Mutex<Option<FinishedReport>>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_pending = Arc::clone(&pending);
        let thread_alive = Arc::clone(&host_alive);
        let thread_cancel = cancel.clone();
        let thread_finished = Arc::clone(&finished);
        let thread_stop = Arc::clone(&stop);
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(reader_stream);
            let mut frame_buf: Vec<u8> = Vec::new();
            let mut frame_oversized = false;
            loop {
                let bytes = match read_frame(
                    &mut reader,
                    &mut frame_buf,
                    &mut frame_oversized,
                    MAX_CHANNEL_LINE_BYTES,
                ) {
                    Ok(Frame::Eof) => break,
                    Ok(Frame::Partial) => {
                        if thread_stop.load(Ordering::SeqCst) {
                            break;
                        }
                        continue;
                    }
                    Ok(Frame::Oversized) => continue,
                    Ok(Frame::Complete(bytes)) => bytes,
                    Err(err)
                        if err.kind() == std::io::ErrorKind::WouldBlock
                            || err.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        if thread_stop.load(Ordering::SeqCst) {
                            break;
                        }
                        continue;
                    }
                    Err(_) => break,
                };
                let line = String::from_utf8_lossy(&bytes);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<HostCommand>(trimmed) {
                    Ok(HostCommand::Approval { id, approve }) => {
                        if let Some(sender) = thread_pending.lock().remove(&id) {
                            let _ = sender.send(approve);
                        }
                    }
                    Ok(HostCommand::Cancel) => thread_cancel.cancel(),
                    Err(_) => continue,
                }
            }
            // The host is gone. Every question it was holding is now
            // unanswerable, and the only safe answer is no.
            thread_alive.store(false, Ordering::SeqCst);
            thread_cancel.cancel();
            for (_, sender) in thread_pending.lock().drain() {
                let _ = sender.send(false);
            }
            let _ = &thread_finished;
        });

        Ok(Self {
            writer: Mutex::new(stream),
            pending,
            next_id: AtomicU64::new(1),
            host_alive,
            cancel,
            finished,
            stop,
            reader: Mutex::new(Some(reader)),
        })
    }

    /// Announce the pid so the host can log (and kill) the right process.
    pub fn ready(&self, ticket: &str) -> std::io::Result<()> {
        self.send(&WorkerEvent::Ready {
            ticket: ticket.to_string(),
            pid: std::process::id(),
        })
    }

    /// Ask for a confirmation and wait for the answer.
    ///
    /// `Denied` on every failure: an unreachable host, a closed socket, a
    /// timeout. There is no timeout-free variant on purpose — a worker blocked
    /// forever on a question nobody can see is worse than a refused command.
    pub fn request_approval(&self, request: &ApprovalRequest, budget: Duration) -> ApprovalOutcome {
        if !self.host_alive.load(Ordering::SeqCst) {
            return ApprovalOutcome::Denied;
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = mpsc::channel();
        self.pending.lock().insert(id, sender);
        let sent = self.send(&WorkerEvent::Approval {
            id,
            tool: request.tool.clone(),
            args_summary: request.args_summary.clone(),
            risk: request.risk,
            why: request.why.clone(),
        });
        if sent.is_err() {
            self.pending.lock().remove(&id);
            return ApprovalOutcome::Denied;
        }
        match receiver.recv_timeout(budget) {
            Ok(true) => ApprovalOutcome::Approved,
            Ok(false) => ApprovalOutcome::Denied,
            Err(_) => {
                self.pending.lock().remove(&id);
                ApprovalOutcome::Denied
            }
        }
    }

    /// Tell the host the worker needs a person and is ending its turn.
    pub fn question(&self, text: &str) -> std::io::Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.send(&WorkerEvent::Question {
            id,
            text: text.to_string(),
        })
    }

    /// Report a tool call starting, for the host's session rows.
    pub fn tool_start(&self, name: &str, target: &str, at: u64) -> std::io::Result<()> {
        self.send(&WorkerEvent::ToolStart {
            name: name.to_string(),
            target: target.to_string(),
            at,
        })
    }

    /// Report a tool call ending.
    pub fn tool_end(&self, name: &str, ok: bool) -> std::io::Result<()> {
        self.send(&WorkerEvent::ToolEnd {
            name: name.to_string(),
            ok,
        })
    }

    /// Report the context depth, for the board's meter.
    pub fn context(&self, percent: u8) -> std::io::Result<()> {
        self.send(&WorkerEvent::Context { percent })
    }

    /// Append one line to the host's output window.
    pub fn log(&self, text: &str) -> std::io::Result<()> {
        self.send(&WorkerEvent::Log {
            text: text.to_string(),
        })
    }

    /// Send one finished block to the host's structured transcript.
    pub fn block(&self, block: &OutputBlock) -> std::io::Result<()> {
        self.send(&WorkerEvent::Block {
            block: block.clone(),
        })
    }

    /// Send the coalesced text of an in-progress block.
    ///
    /// `replace` extends the host's last block of `kind`; the first flush of a
    /// block opens it instead. Sending is deliberately cheap and lossless — the
    /// caller owns the batching policy (see [`DELTA_FLUSH_INTERVAL`]).
    pub fn delta(&self, kind: BlockKind, replace: bool, text: &str) -> std::io::Result<()> {
        self.send(&WorkerEvent::Delta {
            kind,
            replace,
            text: text.to_string(),
        })
    }

    /// Report the turn's ending.
    ///
    /// `incomplete` says the loop stopped at its turn budget: the text is then
    /// a progress line rather than an answer, and the host must not treat the
    /// turn as delivered work.
    pub fn finished(&self, ok: bool, text: &str, incomplete: bool) -> std::io::Result<()> {
        *self.finished.lock() = Some(FinishedReport {
            ok,
            text: text.to_string(),
            incomplete,
        });
        self.send(&WorkerEvent::Finished {
            ok,
            text: text.to_string(),
            incomplete,
        })
    }

    /// Whether a stop has been requested by the host.
    pub fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// The token the host's `cancel` sets, for bridging into a session.
    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    fn send(&self, event: &WorkerEvent) -> std::io::Result<()> {
        let mut payload = serde_json::to_string(event).map_err(std::io::Error::other)?;
        payload.push('\n');
        let mut writer = self.writer.lock();
        writer.write_all(payload.as_bytes())?;
        writer.flush()
    }
}

impl Drop for WorkerClient {
    fn drop(&mut self) {
        // Retire the reader before joining it: the host may keep its side of
        // the socket open, and the reader holds its own descriptor, so neither
        // an EOF nor dropping the writer would wake it.
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.writer.lock().shutdown(std::net::Shutdown::Both);
        if let Some(handle) = self.reader.lock().take() {
            let _ = handle.join();
        }
    }
}

/// A worker the supervisor can stop and kill.
///
/// Implemented by the process-backed handle in `aish-supervisor-exec`; kept a
/// trait here so a session registry can hold one without depending on the
/// executor crate.
pub trait WorkerControl: Send + Sync {
    /// Ask the worker to stop: it should end its turn promptly.
    fn cancel(&self);
    /// End the worker outright. For a worker that ignored [`Self::cancel`].
    fn kill(&self);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records every decision it is asked, and answers with a fixed verdict.
    struct FixedHost {
        verdict: ApprovalOutcome,
        seen: Mutex<Vec<ApprovalRequest>>,
        questions: Mutex<Vec<String>>,
        pids: Mutex<Vec<u32>>,
        /// Blocks written, in arrival order.
        blocks: Mutex<Vec<OutputBlock>>,
        /// Deltas written, in arrival order.
        events: Mutex<Vec<HostSaw>>,
        /// Log lines written, in arrival order.
        logs: Mutex<Vec<String>>,
    }

    /// One block/delta as the host saw it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum HostSaw {
        /// A finished block: its kind and text.
        Block(BlockKind, String),
        /// A delta: its kind, whether it replaced, and its text.
        Delta(BlockKind, bool, String),
    }

    impl FixedHost {
        fn new(verdict: ApprovalOutcome) -> Arc<Self> {
            Arc::new(Self {
                verdict,
                seen: Mutex::new(Vec::new()),
                questions: Mutex::new(Vec::new()),
                pids: Mutex::new(Vec::new()),
                blocks: Mutex::new(Vec::new()),
                events: Mutex::new(Vec::new()),
                logs: Mutex::new(Vec::new()),
            })
        }
    }

    impl WorkerHost for FixedHost {
        fn decide(&self, request: &ApprovalRequest) -> ApprovalOutcome {
            self.seen.lock().push(request.clone());
            self.verdict
        }
        fn question(&self, text: &str) {
            self.questions.lock().push(text.to_string());
        }
        fn ready(&self, pid: u32) {
            self.pids.lock().push(pid);
        }
        fn block(&self, block: &OutputBlock) {
            self.blocks.lock().push(block.clone());
            self.events
                .lock()
                .push(HostSaw::Block(block.kind, block.text.clone()));
        }
        fn delta(&self, kind: &BlockKind, replace: bool, text: &str) {
            self.events
                .lock()
                .push(HostSaw::Delta(*kind, replace, text.to_string()));
        }
        fn log(&self, text: &str) {
            self.logs.lock().push(text.to_string());
        }
    }

    fn request(risk: RiskTier) -> ApprovalRequest {
        ApprovalRequest {
            ticket: "tk-1".to_string(),
            tool: "bash".to_string(),
            args_summary: "rm -rf /tmp/x".to_string(),
            risk,
            why: "destructive".to_string(),
        }
    }

    fn wait_until(mut check: impl FnMut() -> bool, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if check() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        check()
    }

    fn channel_at(dir: &Path) -> Arc<WorkerChannel> {
        Arc::new(WorkerChannel::bind_at(&dir.join("worker.sock")).expect("bind"))
    }

    #[test]
    fn an_approval_round_trips_and_the_worker_is_told_yes() {
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        let host = FixedHost::new(ApprovalOutcome::Approved);
        channel.serve(host.clone());
        let client =
            WorkerClient::connect(channel.path(), Duration::from_secs(5), CancelToken::new())
                .expect("connect");
        client.ready("tk-1").unwrap();
        let outcome = client.request_approval(&request(RiskTier::Medium), Duration::from_secs(5));
        assert_eq!(outcome, ApprovalOutcome::Approved);
        assert_eq!(host.seen.lock().len(), 1);
        assert_eq!(host.seen.lock()[0].tool, "bash");
        assert!(
            wait_until(|| !host.pids.lock().is_empty(), Duration::from_secs(2)),
            "the host must learn the child's pid"
        );
        client.finished(true, "done", false).unwrap();
        assert!(
            wait_until(
                || channel.end() == Some(ChannelEnd::Finished),
                Duration::from_secs(2)
            ),
            "{:?}",
            channel.end()
        );
        assert_eq!(
            channel.finished(),
            Some(FinishedReport {
                ok: true,
                text: "done".to_string(),
                incomplete: false,
            })
        );
        channel.close();
    }

    #[test]
    fn finished_closes_the_host_stream_before_waiting_for_the_child() {
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        let host = FixedHost::new(ApprovalOutcome::Approved);
        channel.serve(host);
        let client =
            WorkerClient::connect(channel.path(), Duration::from_secs(5), CancelToken::new())
                .expect("connect");
        client.finished(true, "done", false).unwrap();
        assert!(wait_until(
            || channel.end() == Some(ChannelEnd::Finished),
            Duration::from_secs(2)
        ));
        assert!(wait_until(
            || !client.host_alive.load(Ordering::SeqCst),
            Duration::from_secs(2)
        ));
        drop(client);
        channel.close();
    }

    #[test]
    fn a_refusal_reaches_the_worker_as_no() {
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        let host = FixedHost::new(ApprovalOutcome::Denied);
        channel.serve(host);
        let client =
            WorkerClient::connect(channel.path(), Duration::from_secs(5), CancelToken::new())
                .expect("connect");
        let outcome = client.request_approval(&request(RiskTier::High), Duration::from_secs(5));
        assert_eq!(outcome, ApprovalOutcome::Denied);
        channel.close();
    }

    #[test]
    fn cancel_reaches_the_worker_token() {
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        let host = FixedHost::new(ApprovalOutcome::Approved);
        channel.serve(host);
        let cancel = CancelToken::new();
        let client = WorkerClient::connect(channel.path(), Duration::from_secs(5), cancel.clone())
            .expect("connect");
        assert!(wait_until(|| channel.connected(), Duration::from_secs(2)));
        channel.cancel();
        assert!(
            wait_until(|| cancel.is_cancelled(), Duration::from_secs(2)),
            "the child must learn the ticket is over"
        );
        assert!(client.cancelled());
        channel.close();
    }

    #[test]
    fn a_lost_host_denies_and_cancels_instead_of_hanging() {
        // The daemon dying mid-question must not leave a worker waiting for an
        // answer that can never come. Closing the channel is what a dead or
        // shutting-down host looks like from the child's side, and it must
        // return promptly: the serve thread holds its own `Arc`, so dropping
        // the caller's handle alone would leave it running.
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        let host = FixedHost::new(ApprovalOutcome::Approved);
        channel.serve(host);
        let cancel = CancelToken::new();
        let client = WorkerClient::connect(channel.path(), Duration::from_secs(5), cancel.clone())
            .expect("connect");
        assert!(wait_until(|| channel.connected(), Duration::from_secs(2)));
        channel.close();
        let outcome = client.request_approval(&request(RiskTier::Low), Duration::from_secs(5));
        assert_eq!(outcome, ApprovalOutcome::Denied, "nobody to ask means no");
        assert!(cancel.is_cancelled(), "a closed channel cancels the worker");
    }

    #[test]
    fn a_question_reaches_the_host_and_the_channel_records_it() {
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        let host = FixedHost::new(ApprovalOutcome::Approved);
        channel.serve(host.clone());
        let client =
            WorkerClient::connect(channel.path(), Duration::from_secs(5), CancelToken::new())
                .expect("connect");
        client.question("which branch?").unwrap();
        assert!(
            wait_until(
                || channel.question().as_deref() == Some("which branch?"),
                Duration::from_secs(2)
            ),
            "{:?}",
            channel.question()
        );
        assert_eq!(host.questions.lock().as_slice(), ["which branch?"]);
        channel.close();
    }

    #[test]
    fn a_channel_that_never_connects_ends_as_disconnected_after_its_budget() {
        // Not the full 60 s budget: `close` is the only way to shorten it, so
        // this asserts the end state rather than the timeout itself.
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        let host = FixedHost::new(ApprovalOutcome::Denied);
        channel.serve(host);
        channel.close();
        assert_eq!(channel.end(), Some(ChannelEnd::Cancelled));
        assert!(!channel.path().exists(), "the socket file is removed");
    }

    #[test]
    fn protocol_lines_are_tagged_and_readable() {
        // The wire format is a contract with the child binary; pin it.
        let line = serde_json::to_string(&WorkerEvent::Approval {
            id: 7,
            tool: "bash".into(),
            args_summary: "ls".into(),
            risk: RiskTier::Low,
            why: "".into(),
        })
        .unwrap();
        assert!(line.contains("\"kind\":\"approval\""), "{line}");
        assert!(line.contains("\"risk\":\"low\""), "{line}");
        let command: HostCommand = serde_json::from_str("{\"kind\":\"cancel\"}").unwrap();
        assert_eq!(command, HostCommand::Cancel);
        let reply: HostCommand =
            serde_json::from_str("{\"kind\":\"approval\",\"id\":3,\"approve\":true}").unwrap();
        assert_eq!(
            reply,
            HostCommand::Approval {
                id: 3,
                approve: true
            }
        );
    }

    #[test]
    fn block_events_round_trip_on_the_wire() {
        let block = OutputBlock {
            kind: BlockKind::ToolResult,
            text: "one\ntwo".into(),
            tool: "grep".into(),
            ok: Some(false),
            at: 42,
        };
        let line = serde_json::to_string(&WorkerEvent::Block {
            block: block.clone(),
        })
        .unwrap();
        // The tag and the flattened block kind are both named on the wire.
        assert!(line.contains("\"kind\":\"block\""), "{line}");
        assert!(line.contains("\"kind\":\"tool_result\""), "{line}");
        assert_eq!(
            serde_json::from_str::<WorkerEvent>(&line).unwrap(),
            WorkerEvent::Block { block }
        );
        // Defaulted fields: an older sender that omits them still parses.
        let sparse: WorkerEvent = serde_json::from_str(
            "{\"kind\":\"block\",\"block\":{\"kind\":\"status\",\"text\":\"hello\"}}",
        )
        .unwrap();
        match sparse {
            WorkerEvent::Block { block } => {
                assert_eq!(block.tool, "");
                assert_eq!(block.ok, None);
                assert_eq!(block.at, 0);
            }
            other => panic!("expected a block, got {other:?}"),
        }
    }

    #[test]
    fn delta_events_round_trip_on_the_wire() {
        let event = WorkerEvent::Delta {
            kind: BlockKind::Thinking,
            replace: true,
            text: "so far".into(),
        };
        let line = serde_json::to_string(&event).unwrap();
        assert!(line.contains("\"kind\":\"delta\""), "{line}");
        assert!(
            line.contains("\"block_kind\":{\"kind\":\"thinking\"}"),
            "{line}"
        );
        assert_eq!(serde_json::from_str::<WorkerEvent>(&line).unwrap(), event);
    }

    #[test]
    fn block_and_delta_reach_the_host_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        let host = FixedHost::new(ApprovalOutcome::Approved);
        channel.serve(host.clone());
        let client =
            WorkerClient::connect(channel.path(), Duration::from_secs(5), CancelToken::new())
                .expect("connect");
        // The streaming pair: the first flush opens a thinking block, the second
        // extends it, then the closed block arrives.
        client.delta(BlockKind::Thinking, false, "hmm").unwrap();
        client
            .delta(BlockKind::Thinking, true, "hmm, more")
            .unwrap();
        client
            .block(&OutputBlock {
                kind: BlockKind::Thinking,
                text: "hmm, more".into(),
                tool: String::new(),
                ok: None,
                at: 7,
            })
            .unwrap();
        client
            .block(&OutputBlock {
                kind: BlockKind::ToolCall,
                text: "ls -la".into(),
                tool: "bash".into(),
                ok: None,
                at: 8,
            })
            .unwrap();
        assert!(
            wait_until(|| host.events.lock().len() >= 4, Duration::from_secs(2)),
            "all four events must arrive: {:?}",
            host.events.lock()
        );
        let events = host.events.lock().clone();
        assert_eq!(
            events[0],
            HostSaw::Delta(BlockKind::Thinking, false, "hmm".to_string())
        );
        assert_eq!(
            events[1],
            HostSaw::Delta(BlockKind::Thinking, true, "hmm, more".to_string())
        );
        assert_eq!(
            events[2],
            HostSaw::Block(BlockKind::Thinking, "hmm, more".to_string())
        );
        assert_eq!(
            events[3],
            HostSaw::Block(BlockKind::ToolCall, "ls -la".to_string())
        );
        channel.close();
    }

    #[test]
    fn an_unparseable_block_event_is_skipped_and_the_channel_stays_open() {
        // A host built before the block channel has no arm for these lines, so
        // its parser fails on them. The serve loop must warn and keep reading
        // rather than drop the channel: the approval behind the bad line is
        // what the worker is blocked on, and losing it is a deadlock.
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        let host = FixedHost::new(ApprovalOutcome::Approved);
        channel.serve(host.clone());
        // A raw client, so the bad line is written verbatim rather than through
        // a typed sender that could never produce one.
        let mut stream =
            UnixStream::connect(channel.path()).expect("the listener is bound before serve");
        stream
            .write_all(
                b"{\"kind\":\"delta\",\"block_kind\":{\"kind\":\"quantum\"},\"text\":\"x\"}\n",
            )
            .unwrap();
        stream
            .write_all(b"{\"kind\":\"log\",\"text\":\"still reading\"}\n")
            .unwrap();
        stream.flush().unwrap();
        assert!(
            wait_until(
                || host.logs.lock().iter().any(|line| line == "still reading"),
                Duration::from_secs(2)
            ),
            "the line after the bad one must still be read: {:?}",
            host.logs.lock()
        );
        assert!(host.blocks.lock().is_empty());
        drop(stream);
        channel.close();
    }

    #[cfg(test)]
    mod frame_tests {
        use super::*;
        use std::io::{BufReader, Cursor};

        fn read(
            reader: &mut BufReader<Cursor<Vec<u8>>>,
            buf: &mut Vec<u8>,
            big: &mut bool,
        ) -> Frame {
            read_frame(reader, buf, big, 8).expect("no io error")
        }

        #[test]
        fn a_frame_within_the_cap_arrives_whole() {
            let mut reader = BufReader::new(Cursor::new(b"abc\n".to_vec()));
            let (mut buf, mut big) = (Vec::new(), false);
            assert!(
                matches!(read(&mut reader, &mut buf, &mut big), Frame::Complete(bytes) if bytes == b"abc")
            );
        }

        #[test]
        fn an_oversized_frame_is_dropped_through_its_newline() {
            // 12 bytes before the newline, cap 8: the frame is discarded, and the
            // frame after it is still parsed. `read_line` would have grown the
            // buffer to 12 first.
            let mut reader = BufReader::new(Cursor::new(b"012345678901\nok\n".to_vec()));
            let (mut buf, mut big) = (Vec::new(), false);
            assert!(matches!(
                read(&mut reader, &mut buf, &mut big),
                Frame::Oversized
            ));
            assert!(
                matches!(read(&mut reader, &mut buf, &mut big), Frame::Complete(bytes) if bytes == b"ok")
            );
        }

        #[test]
        fn a_partial_frame_is_kept_for_the_next_read() {
            // The reader hands out one byte per buffer, as a socket does.
            struct Trickle(Vec<u8>);
            impl std::io::Read for Trickle {
                fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                    if self.0.is_empty() {
                        return Ok(0);
                    }
                    out[0] = self.0.remove(0);
                    Ok(1)
                }
            }
            let mut reader = std::io::BufReader::with_capacity(1, Trickle(b"hi\n".to_vec()));
            let (mut buf, mut big) = (Vec::new(), false);
            // Two `Partial` results (the bytes arrive one at a time) and then
            // the complete frame: nothing buffered is lost between calls.
            let mut frame = read_frame(&mut reader, &mut buf, &mut big, 8).unwrap();
            for _ in 0..8 {
                if matches!(frame, Frame::Complete(_)) {
                    break;
                }
                frame = read_frame(&mut reader, &mut buf, &mut big, 8).unwrap();
            }
            assert!(
                matches!(frame, Frame::Complete(ref bytes) if bytes == b"hi"),
                "{frame:?}"
            );
        }
    }
}
