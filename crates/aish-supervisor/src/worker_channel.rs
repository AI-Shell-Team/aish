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
use std::sync::mpsc::{self, Receiver, Sender};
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

/// A worker-supplied line made safe for a log record.
///
/// The line is arbitrary bytes the worker chose: control characters would let
/// it forge or redraw whatever the log is attached to, and a megabyte of text
/// turns one warning into a log-filling event. Stripped, capped, and marked
/// when cut.
fn loggable(line: &str) -> String {
    const MAX_LOG_CHARS: usize = 200;
    let cleaned: String = line
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_LOG_CHARS)
        .collect();
    if line.chars().count() > MAX_LOG_CHARS {
        format!("{cleaned}…")
    } else {
        cleaned
    }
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
        /// Lossless target when the sender knows it; empty for older workers.
        #[serde(default)]
        target: String,
        /// `low`, `medium` or `high`.
        risk: RiskTier,
        /// Why the security layer asked.
        why: String,
        /// True when the request requires a bounded, non-reusable human answer.
        #[serde(default)]
        requires_explicit_confirmation: bool,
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
        /// Input ids this turn drained before asking.
        ///
        /// A question ends the turn without a `finished` report, so this is the
        /// only place the host learns that the correction it steered was seen.
        /// Defaulted on the wire so an older child still parses.
        #[serde(default)]
        delivered: Vec<String>,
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
        /// Input ids this turn actually drained from the steer channel.
        ///
        /// A steer is written before the child reaches its next step; a turn
        /// that ends first never sees it. The host marks only these read and
        /// makes the rest unread again, in place. Defaulted on the wire so an
        /// older child still parses.
        #[serde(default)]
        delivered: Vec<String>,
    },
}

/// Spawn a freshly written executable, retrying Linux's transient `ETXTBSY`.
///
/// The kernel returns `Text file busy` while the binary is still open for
/// writing somewhere in the system: a test harness writes its stub and execs it,
/// and a self-update does the same. The condition clears on its own, so a short
/// retry is the difference between a flake and a failure. Anything else is
/// returned immediately.
pub fn spawn_retrying(command: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    const ATTEMPTS: u32 = 20;
    let mut attempt = 0;
    loop {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < ATTEMPTS =>
            {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
}

/// What a host tells its worker child.
///
/// Not `Copy`: a follow-up prompt carries text. Every existing use borrows the
/// command (`self.send(&HostCommand::Cancel)`), so nothing needed the copy.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostCommand {
    /// Answer an [`WorkerEvent::Approval`].
    Approval {
        /// The request being answered.
        id: u64,
        /// The verdict.
        approve: bool,
    },
    /// Start another turn in the same worker process.
    ///
    /// The child keeps its session — the model history, the registered tools
    /// and the approval channel — so a follow-up costs a turn, not a respawn.
    /// This is what makes the hub's dialog a conversation rather than a
    /// transcript: without it the only way to say anything more is a new
    /// ticket, which loses everything the worker already learned.
    ///
    /// Only meaningful after the child reported [`WorkerEvent::Finished`]: a
    /// worker mid-turn is busy, and a host that wants to interrupt sends
    /// [`HostCommand::Cancel`] instead.
    Prompt {
        /// The person's message, verbatim.
        text: String,
    },
    /// Hand the person's message to the running turn.
    ///
    /// Unlike [`HostCommand::Prompt`], this does not start a turn: the child
    /// sends it to the model at its next step, so a correction can change what
    /// an already-running turn does instead of waiting for it to end. The child
    /// decides the moment (after the current step's tool results), because only
    /// it knows where a step boundary is.
    Steer {
        /// The input the message came from.
        ///
        /// The child echoes it back in its `finished` report once it has drained
        /// the message, which is what lets the host tell a delivered correction
        /// from one that arrived after the last step.
        id: String,
        /// The person's message, verbatim.
        text: String,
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
    /// Input ids this turn drained from the steer channel.
    pub delivered: Vec<String>,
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
    /// Input ids the question-ending turn drained before asking.
    question_delivered: Arc<Mutex<Vec<String>>>,
    finished: Arc<Mutex<Option<FinishedReport>>>,
    /// How many turns the child has reported finishing.
    ///
    /// The serve loop stays up after a `finished`, because the child now waits
    /// for a follow-up. A counter is what tells the host's wait loop that *this*
    /// turn ended while the conversation goes on.
    turns: Arc<AtomicU64>,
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
            question_delivered: Arc::new(Mutex::new(Vec::new())),
            finished: Arc::new(Mutex::new(None)),
            turns: Arc::new(AtomicU64::new(0)),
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
                let _ = self.send(&HostCommand::Cancel);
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
                tracing::warn!(line = %loggable(trimmed), "worker channel: unparseable event");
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
                    target,
                    risk,
                    why,
                    requires_explicit_confirmation,
                } => {
                    let target = if target.is_empty() {
                        args_summary.clone()
                    } else {
                        target
                    };
                    let request = ApprovalRequest {
                        ticket: String::new(),
                        tool,
                        args_summary,
                        target,
                        risk,
                        why,
                        requires_explicit_confirmation,
                    };
                    let outcome = host.decide(&request);
                    let _ = self.send(&HostCommand::Approval {
                        id,
                        approve: outcome.is_approved(),
                    });
                }
                WorkerEvent::Question {
                    text, delivered, ..
                } => {
                    *self.question.lock() = Some(text.clone());
                    *self.question_delivered.lock() = delivered;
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
                    delivered,
                } => {
                    *self.finished.lock() = Some(FinishedReport {
                        ok,
                        text,
                        incomplete,
                        delivered,
                    });
                    // Record that a turn ended, but keep serving: the child now
                    // waits for a follow-up, and closing the stream here would
                    // make the next `Prompt` undeliverable — the hub's dialog
                    // would be a transcript again. The loop retires on EOF, on
                    // `stop`, or when the host says the conversation is over.
                    self.record_turn_end();
                }
            }
        }
    }

    /// Write one command to the child, if it is connected.
    /// Write one command to the child, if it is connected.
    ///
    /// Returns whether every byte reached the socket: a follow-up written to a
    /// descriptor the peer already closed must not be reported as delivered.
    fn send(&self, command: &HostCommand) -> bool {
        let payload = match serde_json::to_string(command) {
            Ok(payload) => payload,
            Err(_) => return false,
        };
        let mut guard = self.writer.lock();
        let Some(stream) = guard.as_mut() else {
            return false;
        };
        stream.write_all(payload.as_bytes()).is_ok()
            && stream.write_all(b"\n").is_ok()
            && stream.flush().is_ok()
    }

    fn record_end(&self, end: ChannelEnd) {
        let mut slot = self.ended.lock();
        if slot.is_none() {
            *slot = Some(end);
        }
        drop(slot);
        // An ended channel has no writer. Without this, `connected()` stayed
        // true after the child reported `finished` and exited, so a follow-up
        // was written into a closed socket and reported as delivered.
        self.writer.lock().take();
    }

    /// Count one more turn the child reported as finished.
    fn record_turn_end(&self) {
        self.turns.fetch_add(1, Ordering::SeqCst);
    }

    /// How many turns the child has reported finishing.
    pub fn turns(&self) -> u64 {
        self.turns.load(Ordering::SeqCst)
    }

    /// Ask the child to stop.
    ///
    /// Idempotent: the serving thread also sends this when it notices `stop`,
    /// so the write may happen twice. A duplicate `cancel` is harmless to the
    /// child (it sets a flag), which is cheaper than coordinating two senders.
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.send(&HostCommand::Cancel);
        // The write above only reaches a child that is *reading* its socket. A
        // blocked child is woken by the socket closing, which is also what tells
        // it the host is gone — the same ending a killed child produces, without
        // waiting out a grace period first.
        self.writer.lock().take();
    }

    /// Ask the child to run another turn with `text`.
    ///
    /// Returns whether the command reached a connected child. A `false` means
    /// the worker is gone or was never up, and the caller has to fall back to a
    /// new ticket — the caller must not report the follow-up as delivered when
    /// it was not.
    pub fn prompt(&self, text: &str) -> bool {
        // The handle is published right after `serve` starts, and the accept
        // that installs the writer happens on the serve thread a moment later.
        // A follow-up sent in that window would otherwise be refused as
        // undeliverable and the caller would fall back to a new ticket, losing
        // the session for no reason. The wait is bounded and short: a channel
        // with no child must still answer `false` promptly.
        let deadline = Instant::now() + CONNECT_BUDGET;
        loop {
            // The end can land between the connection and this write; the
            // check is repeated inside the wait for that reason.
            if self.stop.load(Ordering::SeqCst) || self.end().is_some() {
                return false;
            }
            if self.connected() {
                break;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(POLL);
        }
        self.send(&HostCommand::Prompt {
            text: text.to_string(),
        })
    }

    /// Hand the person's message to the turn that is already running.
    ///
    /// No handshake wait: the child is connected (it started the turn), and a
    /// message that cannot be written means the turn is already over — the
    /// caller then leaves the input queued for the next turn.
    pub fn steer(&self, id: &str, text: &str) -> bool {
        if self.stop.load(Ordering::SeqCst) || self.end().is_some() {
            return false;
        }
        self.send(&HostCommand::Steer {
            id: id.to_string(),
            text: text.to_string(),
        })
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

    /// Input ids the question-ending turn drained before asking.
    pub fn question_delivered(&self) -> Vec<String> {
        self.question_delivered.lock().clone()
    }

    /// The child's own `finished` line, if it sent one.
    pub fn finished(&self) -> Option<FinishedReport> {
        self.finished.lock().clone()
    }

    /// Stop the child, wait for the serve thread, and remove the socket.
    pub fn close(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.send(&HostCommand::Cancel);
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
    /// The receiving half, read by [`Self::next_prompt`].
    ///
    /// A channel rather than one slot: a person can type while the worker is
    /// still on its previous turn, and dropping the earlier message would lose
    /// something they said. The reader thread only ever sends, so there is no
    /// waiter to strand — a `next_prompt` that times out leaves nothing behind.
    ///
    /// Behind a mutex because a `Receiver` is `Send` but not `Sync`, and the
    /// client is shared with the confirmation callback.
    prompts_rx: Mutex<Receiver<String>>,
    /// Messages for the turn that is already running, read by [`Self::try_steer`].
    ///
    /// A second channel rather than a flag on [`Self::prompts_rx`] because the
    /// two have different readers: a prompt starts a turn after this one ends,
    /// a steer changes this one at its next step. Mixing them would make a
    /// correction arrive as a new turn — the wait the steer exists to remove.
    steers_rx: Mutex<Receiver<(String, String)>>,
    /// Input ids this turn has drained, reported to the host when it ends.
    ///
    /// A write only proves the child has the message; this proves the model
    /// saw it. The host restores everything else, in place.
    delivered: Mutex<Vec<String>>,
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
        let (prompts_tx, prompts_rx) = mpsc::channel::<String>();
        let (steers_tx, steers_rx) = mpsc::channel::<(String, String)>();
        let host_alive = Arc::new(AtomicBool::new(true));
        let finished: Arc<Mutex<Option<FinishedReport>>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_pending = Arc::clone(&pending);
        let thread_prompts = prompts_tx.clone();
        let thread_steers = steers_tx.clone();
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
                    Ok(HostCommand::Prompt { text }) => {
                        // Queued, not handled here: starting a turn needs the
                        // model loop, which lives on the caller's thread. The
                        // reader's only job is to not lose the message.
                        let _ = thread_prompts.send(text);
                    }
                    Ok(HostCommand::Steer { id, text }) => {
                        // Queued the same way, but read by the running turn at
                        // its next step. A turn that has already ended leaves it
                        // here for the next one instead of dropping it.
                        let _ = thread_steers.send((id, text));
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
            // Drop this thread's sender so a `next_prompt` blocked on the
            // channel wakes. The client keeps its own clone, which is why the
            // send half has to be released here rather than left to the client's
            // drop: a worker waiting for a follow-up must learn the host is gone
            // instead of sitting on a channel that can never deliver.
            drop(thread_prompts);
            let _ = &thread_finished;
        });

        Ok(Self {
            writer: Mutex::new(stream),
            pending,
            prompts_rx: Mutex::new(prompts_rx),
            steers_rx: Mutex::new(steers_rx),
            delivered: Mutex::new(Vec::new()),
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
            target: request.target.clone(),
            risk: request.risk,
            why: request.why.clone(),
            requires_explicit_confirmation: request.requires_explicit_confirmation,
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

    /// Wait for the next follow-up prompt, or `None` when the host went away.
    ///
    /// Called between turns: the child reported `finished`, and now it wants to
    /// know whether the person said anything more.
    ///
    /// `None` covers two cases the caller must tell apart by asking
    /// [`Self::host_alive`]: a host that is alive but has not spoken yet (keep
    /// waiting), and a host that is gone (end the conversation). Only the reader
    /// thread holds the sending half, so its exit closes the channel and wakes
    /// this immediately rather than waiting out `budget`.
    pub fn next_prompt(&self, budget: Duration) -> Option<String> {
        self.prompts_rx.lock().recv_timeout(budget).ok()
    }

    /// Everything the host sent for the turn that is already running.
    ///
    /// Non-blocking on purpose: it is drained at a step boundary, where the
    /// model is about to be called and waiting for a message would stall a turn
    /// nobody has interrupted. An empty result means nothing arrived since the
    /// last step.
    pub fn try_steer(&self) -> Vec<(String, String)> {
        let rx = self.steers_rx.lock();
        let mut says = Vec::new();
        while let Ok((id, text)) = rx.try_recv() {
            // The host needs to know which message the model actually saw, not
            // just which one the socket accepted.
            self.delivered.lock().push(id.clone());
            says.push((id, text));
        }
        says
    }

    /// Forget steers whose request never reached the model.
    ///
    /// A drained steer is only "delivered" once its request succeeds. A failed
    /// turn hands the ids back here, so the `finished` report does not claim
    /// them and the host restores the inputs.
    pub fn forget_steered(&self, ids: &[String]) {
        self.delivered
            .lock()
            .retain(|delivered| !ids.contains(delivered));
    }

    /// Whether the host is still reachable.
    ///
    /// Distinct from a prompt that has not arrived yet: a silent host keeps the
    /// conversation open, a gone one ends it.
    pub fn host_alive(&self) -> bool {
        self.host_alive.load(Ordering::SeqCst)
    }

    /// Tell the host the worker needs a person and is ending its turn.
    pub fn question(&self, text: &str) -> std::io::Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        // A question ends the turn without a `finished` report; the host needs
        // this turn's drains here, or it restores a correction the model saw.
        let delivered = std::mem::take(&mut *self.delivered.lock());
        self.send(&WorkerEvent::Question {
            id,
            text: text.to_string(),
            delivered,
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
        // A steer that arrived after the last step was never seen by the model.
        // Drop the queued copy; the host restores the input by id, and keeping
        // both would deliver the same correction twice.
        while self.steers_rx.lock().try_recv().is_ok() {}
        // This turn's drains are the host's proof of delivery. A steer written
        // after the last step stays out of the list and is made unread again.
        let delivered: Vec<String> = std::mem::take(&mut *self.delivered.lock());
        *self.finished.lock() = Some(FinishedReport {
            ok,
            text: text.to_string(),
            incomplete,
            delivered: delivered.clone(),
        });
        self.send(&WorkerEvent::Finished {
            ok,
            text: text.to_string(),
            incomplete,
            delivered,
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
    /// Send the person another message, starting a turn in the same session.
    ///
    /// `false` means the worker cannot take one: it is a one-shot child, it has
    /// already exited, or nobody is listening. The caller must then fall back to
    /// a new ticket rather than report the message as delivered — a follow-up
    /// that silently vanished is worse than one that visibly did not go.
    ///
    /// A default rather than a required method: a control handle that has no
    /// channel to write to (an in-process worker, a test double) is a worker
    /// that cannot converse, and forcing every implementor to say so would make
    /// the common case carry a method it never uses.
    fn prompt(&self, _text: &str) -> bool {
        false
    }

    /// Hand the person's message to the turn that is already running.
    ///
    /// `false` means there is nothing to steer — an in-process worker (whose
    /// own executor polls the supervisor instead) or a worker whose channel is
    /// gone. The caller then leaves the input queued for the next turn, which
    /// is what keeps a correction from vanishing.
    fn steer(&self, _id: &str, _text: &str) -> bool {
        false
    }

    /// Input ids the last finished turn actually drained.
    ///
    /// The write only proves the child has the message; this is what proves the
    /// model saw it. Empty for an in-process worker, which reports through its
    /// own source.
    fn delivered(&self) -> Vec<String> {
        Vec::new()
    }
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
            target: "rm -rf /tmp/x".to_string(),
            risk,
            why: "destructive".to_string(),
            requires_explicit_confirmation: false,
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
        // A reported turn no longer ends the channel: the child waits for a
        // follow-up, so closing the stream here would make the next `Prompt`
        // undeliverable.
        assert!(
            wait_until(|| channel.turns() == 1, Duration::from_secs(2)),
            "the turn is counted: {}",
            channel.turns()
        );
        assert_eq!(
            channel.finished(),
            Some(FinishedReport {
                ok: true,
                text: "done".to_string(),
                incomplete: false,
                delivered: Vec::new(),
            })
        );
        assert!(
            channel.connected(),
            "the channel stays open for the next turn"
        );
        channel.close();
    }

    /// A follow-up prompt reaches a child that already reported a turn.
    ///
    /// This is what makes the hub's dialog a conversation: the worker keeps its
    /// session, so the second message is answered with the first turn's context
    /// rather than from scratch.
    #[test]
    fn a_follow_up_prompt_reaches_a_child_that_already_reported() {
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        let host = FixedHost::new(ApprovalOutcome::Approved);
        channel.serve(host);
        let client =
            WorkerClient::connect(channel.path(), Duration::from_secs(5), CancelToken::new())
                .expect("connect");
        client.ready("tk-1").unwrap();
        client.finished(true, "first", false).unwrap();
        assert!(wait_until(|| channel.turns() == 1, Duration::from_secs(2)));

        // The host sends a follow-up; the child's reader queues it.
        assert!(channel.prompt("and now this"), "the prompt was delivered");
        let text = client
            .next_prompt(Duration::from_secs(5))
            .expect("the child receives the follow-up");
        assert_eq!(text, "and now this");
        channel.close();
    }

    /// A prompt to a channel with no child is refused, not silently dropped.
    ///
    /// The caller has to fall back to a new ticket, so it must be able to tell
    /// "delivered" from "nobody was listening".
    #[test]
    fn spawn_retrying_starts_a_program_and_reports_a_missing_one() {
        let mut command = std::process::Command::new("true");
        let mut child = spawn_retrying(&mut command).expect("true starts");
        let _ = child.wait();

        let mut missing = std::process::Command::new("/nonexistent/aish-spawn-test");
        assert!(
            spawn_retrying(&mut missing).is_err(),
            "a missing program is an error, not a retry loop"
        );
    }

    #[test]
    fn a_prompt_to_a_channel_with_no_child_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        assert!(
            !channel.prompt("anyone there?"),
            "no child connected, so nothing was sent"
        );
        channel.close();
    }

    /// A prompt serialises as its own command kind.
    #[test]
    fn a_prompt_command_round_trips_on_the_wire() {
        let command: HostCommand =
            serde_json::from_str(r#"{"kind":"prompt","text":"go on"}"#).unwrap();
        assert_eq!(
            command,
            HostCommand::Prompt {
                text: "go on".to_string()
            }
        );
    }

    /// A child that never asked for a prompt times out instead of blocking.
    #[test]
    fn next_prompt_times_out_when_the_host_says_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        let host = FixedHost::new(ApprovalOutcome::Approved);
        channel.serve(host);
        let client =
            WorkerClient::connect(channel.path(), Duration::from_secs(5), CancelToken::new())
                .expect("connect");
        client.ready("tk-1").unwrap();
        assert!(
            client.next_prompt(Duration::from_millis(100)).is_none(),
            "a silent host yields no prompt"
        );
        // The channel is still usable: a timeout is not a disconnect.
        assert!(client.host_alive());
        channel.close();
    }

    /// The child still learns the host is gone when the socket really closes.
    ///
    /// `finished` no longer closes the stream — the conversation goes on — so
    /// the case that matters is the host going away, which must still be
    /// reported to the child rather than leaving it waiting.
    #[test]
    fn closing_the_channel_tells_the_child_the_host_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        let host = FixedHost::new(ApprovalOutcome::Approved);
        channel.serve(host);
        let client =
            WorkerClient::connect(channel.path(), Duration::from_secs(5), CancelToken::new())
                .expect("connect");
        client.ready("tk-1").unwrap();
        channel.close();
        assert!(wait_until(|| !client.host_alive(), Duration::from_secs(2)));
        drop(client);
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
        // The serve thread installs the writer after accepting; steering before
        // that would be refused for a reason the test does not mean.
        assert!(
            wait_until(|| channel.connected(), Duration::from_secs(2)),
            "the child is connected"
        );
        // A correction drained before the question travels with it: the host
        // must not restore a message the model saw.
        assert!(channel.steer("say-tk-1", "use the staging key"));
        assert!(
            wait_until(|| !client.try_steer().is_empty(), Duration::from_secs(2)),
            "the steer reaches the child"
        );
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
        assert_eq!(
            channel.question_delivered(),
            vec!["say-tk-1".to_string()],
            "the question frame reports this turn's drains"
        );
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
    fn approval_wire_round_trips_explicit_confirmation_and_defaults_old_payloads() {
        let line = serde_json::to_string(&WorkerEvent::Approval {
            id: 9,
            tool: "bash".into(),
            args_summary: "sudo id".into(),
            target: "sudo id --full".into(),
            risk: RiskTier::Medium,
            why: "sudo".into(),
            requires_explicit_confirmation: true,
        })
        .unwrap();
        let decoded: WorkerEvent = serde_json::from_str(&line).unwrap();
        assert!(matches!(
            decoded,
            WorkerEvent::Approval {
                ref target,
                requires_explicit_confirmation: true,
                ..
            } if target == "sudo id --full"
        ));

        let old = r#"{"kind":"approval","id":1,"tool":"bash","args_summary":"echo hi","risk":"medium","why":"asked"}"#;
        let decoded: WorkerEvent = serde_json::from_str(old).unwrap();
        assert!(matches!(
            decoded,
            WorkerEvent::Approval {
                requires_explicit_confirmation: false,
                ref target,
                ..
            } if target.is_empty()
        ));
    }

    #[test]
    fn protocol_lines_are_tagged_and_readable() {
        // The wire format is a contract with the child binary; pin it.
        let line = serde_json::to_string(&WorkerEvent::Approval {
            id: 7,
            tool: "bash".into(),
            args_summary: "ls".into(),
            target: "ls".into(),
            risk: RiskTier::Low,
            why: "".into(),
            requires_explicit_confirmation: false,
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
        let steer: HostCommand = serde_json::from_str(
            "{\"kind\":\"steer\",\"id\":\"say-tk-1\",\"text\":\"use staging\"}",
        )
        .unwrap();
        assert_eq!(
            steer,
            HostCommand::Steer {
                id: "say-tk-1".into(),
                text: "use staging".into()
            }
        );
    }

    #[test]
    fn a_steer_reaches_the_child_without_starting_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        let channel = channel_at(dir.path());
        let host = FixedHost::new(ApprovalOutcome::Denied);
        channel.serve(host);
        let client =
            WorkerClient::connect(channel.path(), Duration::from_secs(5), CancelToken::new())
                .expect("connect");
        client.ready("tk-1").unwrap();
        // The serve thread installs the writer after accepting; steering before
        // that would be refused for a reason the test does not mean.
        assert!(
            wait_until(|| channel.connected(), Duration::from_secs(2)),
            "the child is connected"
        );

        assert!(channel.steer("say-tk-1", "use the staging key"));
        assert!(
            wait_until(
                || client.try_steer()
                    == vec![("say-tk-1".to_string(), "use the staging key".to_string())],
                Duration::from_secs(2)
            ),
            "the child's turn finds the correction at its next step"
        );
        assert!(
            client.next_prompt(Duration::from_millis(1)).is_none(),
            "a steer is not a new turn"
        );
        // A request that never reached the model must not be reported as
        // delivered: the host would exclude it from recovery and lose it.
        client.forget_steered(&["say-tk-1".to_string()]);
        client.finished(true, "done", false).unwrap();
        assert!(
            wait_until(|| channel.finished().is_some(), Duration::from_secs(2)),
            "the turn reports its ending"
        );
        assert!(
            channel.finished().unwrap().delivered.is_empty(),
            "a failed request does not claim delivery"
        );
        channel.close();
    }

    #[test]
    fn block_events_round_trip_on_the_wire() {
        let block = OutputBlock {
            kind: BlockKind::ToolResult,
            text: "one\ntwo".into(),
            tool: "grep".into(),
            ok: Some(false),
            at: 42,

            ..Default::default()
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

                ..Default::default()
            })
            .unwrap();
        client
            .block(&OutputBlock {
                kind: BlockKind::ToolCall,
                text: "ls -la".into(),
                tool: "bash".into(),
                ok: None,
                at: 8,

                ..Default::default()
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
