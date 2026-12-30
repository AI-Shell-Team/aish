use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::model::{Agent, Consent, Failure};
use super::parse::{clean, diagnostic, truncate_chars, MAX_RAW_LINE_CHARS};
use super::probe::fallback_dirs;

/// Run one external agent headless and return its answer.
///
/// The caller passes the program the probe resolved (or a stub); the name is not
/// looked up on `PATH` again, because `PATH` is process-global and could have
/// changed since the probe.
///
/// Output goes to a file rather than to an undrained pipe: these tools can print
/// megabytes of progress, and a pipe nobody reads would block the child forever.
/// The streaming path below reads the pipe continuously *and* tees every line
/// into the same file, so the fallback still has the whole transcript.
///
/// This is the read-write shape used by the dispatcher; `consent` still governs
/// what the agent may do, so it is not a way to grant more authority.
pub fn invoke_program(
    program: &Path,
    agent: Agent,
    prompt: &str,
    dir: &Path,
    budget: Duration,
    consent: Consent,
) -> Result<String, Failure> {
    invoke_program_with(program, agent, prompt, dir, budget, consent)
}

/// [`invoke_program`] with the consent named separately, so a preflight run can
/// be explicit about asking for read-only behaviour.
pub fn invoke_program_with(
    program: &Path,
    agent: Agent,
    prompt: &str,
    dir: &Path,
    budget: Duration,
    consent: Consent,
) -> Result<String, Failure> {
    invoke_cancellable(program, agent, prompt, dir, budget, consent, None)
}

/// [`invoke_program_with`], stoppable by the supervisor.
///
/// An external agent runs for up to [`DEFAULT_BUDGET`](crate::escalate::DEFAULT_BUDGET)
/// and has no channel back, so the only way a person's stop reaches it is this
/// poll. Without it, "stop" left `claude -p` running for the rest of its
/// ten-minute budget while the board showed an idle session — the same defect
/// the process worker had, on the rung that has no channel to send a cancel on.
///
/// The agent is spawned in its own process group so the kill reaches the
/// grandchildren a launcher leaves behind (`node` shims, shell wrappers). A
/// killed pid with a live `sleep` underneath is a stopped ticket that is still
/// running.
pub fn invoke_cancellable(
    program: &Path,
    agent: Agent,
    prompt: &str,
    dir: &Path,
    budget: Duration,
    consent: Consent,
    cancel: Option<&crate::runtime::CancelToken>,
) -> Result<String, Failure> {
    // The plain entry point has no transcript to feed: the answer is the only
    // thing it returns, and every event is dropped on the floor.
    invoke_streaming(
        program,
        agent,
        prompt,
        dir,
        budget,
        consent,
        &StreamSink {
            cancel,
            ..StreamSink::default()
        },
    )
}

/// Where a streaming run's observations go.
///
/// Grouped rather than passed as three more parameters: the spawn function
/// already takes the program, its identity, its arguments, its directory, its
/// policy and its clock, and a signature nobody can read at the call site is
/// how the wrong ring ends up being written.
impl Default for StreamSink<'_> {
    /// A sink that reports nothing: the plain answer path.
    fn default() -> Self {
        Self {
            cancel: None,
            keep_line: Arc::new(|_: &str| false),
            on_event: &|_| {},
            log_dir: None,
        }
    }
}

pub struct StreamSink<'a> {
    /// The person's stop, if this run is stoppable.
    pub cancel: Option<&'a crate::runtime::CancelToken>,
    /// Which raw stdout lines also belong in the HUD's line ring.
    ///
    /// `Arc` because the reader thread owns it: an `&dyn Fn` cannot outlive the
    /// call that spawned the thread.
    pub keep_line: std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// Called once per parsed event, on the caller's thread.
    pub on_event: &'a dyn Fn(crate::agent_stream::AgentEvent),
    /// Where the transient `.aish-<agent>.log` capture is written.
    ///
    /// `None` keeps it beside the child's cwd (the old behaviour). A project
    /// directory named by the task must not get aish's hidden capture file
    /// while the worker runs, so callers pass the ticket workspace here.
    pub log_dir: Option<&'a Path>,
}

/// The longest stdout line kept, in bytes.
///
/// These CLIs emit one JSON object per line, so a normal line is a few hundred
/// bytes; a megabyte is three orders of magnitude of slack for a tool result
/// embedded in an event. `BufRead::lines()` grows without bound, which turns a
/// pathological line into an allocation a ticket can trigger.
pub(crate) const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Whether this build should drive `agent` as a live ACP session.
///
/// The gate is deliberately narrower than "the agent has an ACP mode": it also
/// asks whether the environment asked for it. Measured against omp v19.4.1, an
/// ACP session ignores `--approval-mode` entirely — it never sends a permission
/// request, so a `bash` call that writes outside the ticket's tree runs to
/// completion with nothing to refuse. The one-shot form has no such hole: print
/// mode has nobody to ask and denies on its own.
///
/// Turning ACP on by default would therefore hand every omp ticket write and
/// execute authority no person chose, and would break every stub and wrapper
/// that is not an ACP server. `AISH_AGENT_ACP=1` opts in. An agent that opts in
/// and then fails the handshake falls back to the one-shot form, which every
/// wrapper and older build still answers — the session is an upgrade, not a
/// replacement.
pub fn acp_capable(agent: Agent) -> bool {
    acp_capable_with(agent, acp_opted_in())
}

/// [`acp_capable`] with the environment taken as an argument, so both branches
/// are testable without mutating the process environment.
pub(crate) fn acp_capable_with(agent: Agent, opted_in: bool) -> bool {
    opted_in && agent.acp_argv(Consent::Workspace).is_some()
}

/// Whether the person opted this process into ACP sessions.
fn acp_opted_in() -> bool {
    std::env::var("AISH_AGENT_ACP").is_ok_and(|value| value == "1")
}

/// [`invoke_streaming`], for an agent that speaks ACP.
///
/// The child stays up for the whole call and its stdin carries the protocol, so
/// this returns the session's first answer and leaves the process running for a
/// follow-up — [`crate::acp::AcpSession::prompt`] is what continues it.
///
/// # Approval — measured, not assumed
///
/// `session/request_permission` is answered `cancelled` here: an agent that asks
/// a process nobody is watching must not be told yes.
///
/// **That refusal is not a safety net.** Measured against omp v19.4.1, an ACP
/// session never sends a permission request at all — `--approval-mode
/// always-ask` and `write` behave identically, and a `bash` call that wrote a
/// file outside the ticket's own tree ran to `completed` with no request to
/// refuse. The consent flag rides in argv and omp ignores it in this mode.
///
/// So an ACP run can write and execute with no gate, which is why
/// [`acp_capable`] requires an explicit `AISH_AGENT_ACP=1`. The one-shot path
/// keeps its protection because print mode has nobody to ask and denies on its
/// own. Wiring `session/request_permission` to the board's approval cards — and
/// making an agent that skips the request visible rather than silently
/// authoritative — is the remaining work.
#[allow(clippy::too_many_arguments)]
pub fn invoke_acp(
    program: &Path,
    agent: Agent,
    prompt: &str,
    dir: &Path,
    budget: Duration,
    consent: Consent,
    cancel: Option<&crate::runtime::CancelToken>,
    on_event: &dyn Fn(crate::agent_stream::AgentEvent),
) -> Result<AcpOutcome, Failure> {
    let Some(argv) = agent.acp_argv(consent) else {
        return Ok(AcpOutcome::Unsupported);
    };
    if cancel.is_some_and(crate::runtime::CancelToken::is_cancelled) {
        return Err(Failure::Cancelled);
    }
    // The argv is built for the *protocol*, not for a prompt: ACP takes the
    // prompt as a `session/prompt` request, so a program wrapper that forwards
    // argv verbatim still gets a well-formed command.
    // A handshake that fails is `Unsupported`, not an error: the binary may be
    // a wrapper script, an older build without the subcommand, or an agent this
    // build cannot speak to. The caller then runs the one-shot form, which every
    // one of those still answers — failing the ticket instead would make an
    // agent that works perfectly unusable because a newer transport did not.
    let session = match crate::acp::AcpSession::start(program, &argv, dir) {
        Ok(session) => session,
        Err(_) => return Ok(AcpOutcome::Unsupported),
    };
    // Shared before the first turn, so the session that answers it is the one
    // the caller keeps for the next message. Dropping it here is what made the
    // hub's dialog a transcript: there was nothing left to send a follow-up on.
    let shared = crate::acp::SharedSession::new(session);
    if let Some(cancel) = cancel {
        // The listener goes through the session rather than signalling the group
        // itself: `stop` kills the group *and* raises the flag a poll loop waits
        // on, so a handshake still inside its budget ends at once instead of
        // holding the agent's process — and its children — until the budget runs
        // out. Signalling the group alone left exactly that gap.
        let session = Arc::clone(&shared);
        cancel.on_cancel(Arc::new(move || session.stop()));
    }
    match shared.prompt(prompt, budget, on_event) {
        crate::acp::AcpEnd::Answered(text) => Ok(AcpOutcome::Answered {
            text,
            session: shared,
        }),
        // The session was established, so the transport works; a turn that
        // stopped is the agent's own answer about the turn, not a reason to run
        // the whole thing again in another shape.
        //
        // A stop is not the agent's answer: the process is already gone, and
        // reporting it as a spawn failure would put a failed card on the board
        // for a ticket the person closed.
        crate::acp::AcpEnd::Stopped(why) => Err(stopped_or(cancel, Failure::Spawn(why))),
        crate::acp::AcpEnd::Closed => Err(stopped_or(
            cancel,
            Failure::Spawn("the agent closed its ACP session".to_string()),
        )),
    }
}

/// [`Failure::Cancelled`] when the person stopped the ticket, `failure` otherwise.
fn stopped_or(cancel: Option<&crate::runtime::CancelToken>, failure: Failure) -> Failure {
    if cancel.is_some_and(crate::runtime::CancelToken::is_cancelled) {
        Failure::Cancelled
    } else {
        failure
    }
}

/// What one ACP attempt produced.
///
/// `Debug`, `Clone`, `PartialEq` and `Eq` are written by hand: the session is a
/// live process and a protocol channel, so deriving them would mean either
/// comparing two sessions for equality (meaningless) or printing a handle's
/// internals. The answer text is the only part worth comparing, and a test that
/// asserts on an outcome wants to say what the agent said.
#[derive(Clone)]
pub enum AcpOutcome {
    /// The agent answered, and its session is still up for another message.
    Answered {
        /// What the agent said.
        text: String,
        /// The live session, so the caller can register it as the ticket's
        /// conversation handle instead of dropping it.
        session: Arc<crate::acp::SharedSession>,
    },
    /// This binary cannot be driven as a session — no ACP subcommand, a wrapper
    /// script, or a handshake it did not answer. The caller falls back to the
    /// one-shot form.
    Unsupported,
}

impl std::fmt::Debug for AcpOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Answered { text, session } => f
                .debug_struct("Answered")
                .field("text", text)
                .field("session", &session.session_id())
                .finish(),
            Self::Unsupported => f.write_str("Unsupported"),
        }
    }
}

impl PartialEq for AcpOutcome {
    /// Only the answer is compared: a test says what the agent said, and two
    /// sessions that said the same thing are the same outcome.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Answered { text: a, .. }, Self::Answered { text: b, .. }) => a == b,
            (Self::Unsupported, Self::Unsupported) => true,
            _ => false,
        }
    }
}

impl Eq for AcpOutcome {}

/// [`invoke_cancellable`], reporting the agent's event stream as it arrives.
///
/// The child's stdout is a pipe read line by line by a reader thread, and every
/// line is both written to the capture file (so the text fallback still has the
/// whole transcript) and handed to [`crate::agent_stream::parse_line`]. The
/// parsed events are the same kind of information an in-process worker streams,
/// which is what lets an external agent's thinking and tool calls show up while
/// it runs instead of after it exits.
///
/// `on_event` runs on the calling thread, once per drained event, at the poll
/// cadence below — a callback that writes to a shared ring therefore cannot
/// block the reader or race a transcript writer.
///
/// `keep_line` decides which raw stdout lines are additionally reported to the
/// caller's line sink. It is separate from `on_event` because the two rings
/// have different jobs: blocks are the transcript, lines are the HUD, and a
/// line is worth keeping only when it says something the HUD shows.
pub fn invoke_streaming(
    program: &Path,
    agent: Agent,
    prompt: &str,
    dir: &Path,
    budget: Duration,
    consent: Consent,
    sink: &StreamSink<'_>,
) -> Result<String, Failure> {
    let StreamSink {
        cancel,
        keep_line,
        on_event,
        log_dir,
    } = sink;
    let cancel: Option<&crate::runtime::CancelToken> = *cancel;
    if cancel.is_some_and(crate::runtime::CancelToken::is_cancelled) {
        return Err(Failure::Cancelled);
    }
    // The structured mode when the agent has one this build understands; the
    // text form otherwise. Both are the same policy expressed the same way —
    // only the output format differs.
    let stream_argv = agent.stream_argv(prompt, dir, consent);
    let structured = stream_argv.is_some();
    let argv = stream_argv.unwrap_or_else(|| agent.argv(prompt, dir, consent));
    let log_path = log_dir
        .unwrap_or(dir)
        .join(format!(".aish-{}.log", agent.label()));
    let log = std::fs::File::create(&log_path).map_err(|err| Failure::Spawn(err.to_string()))?;
    let log_err = log
        .try_clone()
        .map_err(|err| Failure::Spawn(err.to_string()))?;
    let tee = Arc::new(parking_lot::Mutex::new(log));

    let mut child = Command::new(program)
        .args(&argv)
        .current_dir(dir)
        // The agent must not inherit aish's own environment markers; a nested
        // agent that thinks it is inside itself may refuse to start.
        .env_remove("AISH_SUPERVISOR_WORK_ROOT")
        // The agent is a child of a long-lived daemon: give it a PATH that
        // includes the directories discovery had to search, so a wrapper script
        // (`codex` is a `node` shim here) can find its interpreter.
        .env("PATH", effective_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log_err))
        // Its own group: a stop must kill what the agent started, not only the
        // launcher. `killpg` is what makes the difference observable.
        .process_group(0)
        .spawn()
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => Failure::NotInstalled,
            _ => Failure::Spawn(err.to_string()),
        })?;
    let pid = child.id();
    let stdout = child.stdout.take();

    // The reader owns the pipe, the tee file and the channel to this thread. A
    // channel (rather than calling `on_event` here) keeps the callback on the
    // caller's thread: the transcript writer is then never invoked from a
    // thread the caller cannot stop, and a burst of lines is delivered in the
    // same order the agent printed them.
    let tee_writer = Arc::clone(&tee);
    let (events_tx, events_rx) = std::sync::mpsc::channel::<crate::agent_stream::AgentEvent>();
    let keep_line = std::sync::Arc::clone(keep_line);
    let reader = stdout.map(|stdout| {
        // The pipe is closed when the child exits, which ends this thread on
        // the normal path. It is deliberately detached rather than joined: a
        // grandchild can inherit the write end and keep it open after the agent
        // itself is gone, and waiting for that would turn a finished ticket
        // into a hung one.
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            let mut buf: Vec<u8> = Vec::new();
            loop {
                match read_capped_line(&mut reader, &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
                let line = String::from_utf8_lossy(&buf);
                {
                    use std::io::Write;
                    // stderr already goes to this file through a second
                    // descriptor; stdout is teed here so the capture still
                    // holds the whole transcript for the fallback path.
                    let mut file = tee_writer.lock();
                    let _ = file.write_all(line.as_bytes());
                    let _ = file.write_all(b"\n");
                }
                let event = match crate::agent_stream::parse_line(agent, &line) {
                    Some(event) => event,
                    // A JSON object the parser recognized as structural
                    // (`turn_start`, a message record) is not news: it must not
                    // come back as a raw Status block, or the transcript fills
                    // with envelopes around every event it already shows.
                    None if structured && line.trim_start().starts_with('{') => continue,
                    // Anything else the parser does not model (a text-mode
                    // line, a non-JSON banner a CLI prints beside its events)
                    // still belongs in the HUD when the caller wants raw lines.
                    None if keep_line(line.trim_end()) => crate::agent_stream::AgentEvent::Raw(
                        // A line the cap truncated is up to a megabyte of
                        // text with no newline in it; showing all of it would
                        // spend the whole transcript budget on one entry.
                        truncate_chars(line.trim_end(), MAX_RAW_LINE_CHARS),
                    ),
                    None => continue,
                };
                if events_tx.send(event).is_err() {
                    // The receiver is gone: the caller stopped waiting, so
                    // there is nobody left to tell. Draining the pipe is still
                    // what keeps the child from blocking on a full one.
                    continue;
                }
            }
        })
    });
    // The child stays un-reaped until this turn ends, and a pid is not reused
    // while its process is a zombie. Holding the handle is therefore what makes
    // the stop listener safe: it can only ever signal *our* group, never a pid
    // that has since been recycled. Shared, because both the listener and this
    // loop must reap it exactly once.
    let child = Arc::new(parking_lot::Mutex::new(Some(child)));
    // The kill is wired to the stop itself, not left to this loop's poll: a
    // listener runs on the stopping thread, so the process is signalled the
    // instant the person presses stop instead of up to 50 ms later, and a turn
    // blocked inside a syscall cannot delay it.
    if let Some(cancel) = cancel {
        let child = Arc::clone(&child);
        cancel.on_cancel(Arc::new(move || {
            let mut guard = child.lock();
            let Some(process) = guard.as_mut() else {
                return;
            };
            crate::process::kill_group(pid);
            let _ = process.kill();
        }));
    }

    let deadline = Instant::now() + budget;
    // Every event seen, capped: only the tail matters for the final answer
    // (`final_text` looks back from the end), and a long run's full transcript
    // is already in the capture file.
    let mut accumulated: Vec<crate::agent_stream::AgentEvent> = Vec::new();
    let drain = |events_rx: &std::sync::mpsc::Receiver<crate::agent_stream::AgentEvent>,
                 accumulated: &mut Vec<crate::agent_stream::AgentEvent>| {
        for event in events_rx.try_iter() {
            on_event(event.clone());
            accumulated.push(event);
            if accumulated.len() > MAX_KEPT_EVENTS {
                let excess = accumulated.len() - MAX_KEPT_EVENTS;
                accumulated.drain(..excess);
            }
        }
    };
    let status = loop {
        // Delivered on every tick, so a long turn's thinking and tool calls
        // reach the transcript while the agent is still working.
        drain(&events_rx, &mut accumulated);
        let mut guard = child.lock();
        let Some(process) = guard.as_mut() else {
            break None;
        };
        match process.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                // Covers the stop that landed before the listener existed: the
                // listener only fires on a stop that arrives after it is
                // registered.
                if cancel.is_some_and(crate::runtime::CancelToken::is_cancelled) {
                    crate::process::kill_group(pid);
                    let _ = process.kill();
                    let _ = process.wait();
                    guard.take();
                    break None;
                }
                if Instant::now() >= deadline {
                    crate::process::kill_group(pid);
                    let _ = process.kill();
                    let _ = process.wait();
                    guard.take();
                    drop(guard);
                    let _ = std::fs::remove_file(&log_path);
                    return Err(Failure::Timeout(budget));
                }
            }
            Err(err) => return Err(Failure::Spawn(err.to_string())),
        }
        drop(guard);
        std::thread::sleep(Duration::from_millis(50));
    };
    // Reaped here so a caller that ignores the outcome leaves nothing behind.
    if let Some(mut process) = child.lock().take() {
        let _ = process.wait();
    }
    // The child is gone but its pipe may still hold bytes the reader has not
    // delivered. A short grace window collects them; the reader is not joined,
    // because a grandchild that inherited the pipe (a launcher's `sleep`) can
    // keep it open long after the agent itself exited.
    let grace = Instant::now() + Duration::from_millis(500);
    while Instant::now() < grace {
        match events_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(event) => {
                on_event(event.clone());
                accumulated.push(event);
                if accumulated.len() > MAX_KEPT_EVENTS {
                    let excess = accumulated.len() - MAX_KEPT_EVENTS;
                    accumulated.drain(..excess);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
        }
    }
    drain(&events_rx, &mut accumulated);
    if let Some(handle) = reader {
        // See the reader's own comment: it ends by itself once every writer is
        // gone, and joining would wait on a survivor.
        drop(handle);
    }

    let raw = {
        // Holding the tee lock keeps the capture stable while it is read: the
        // reader thread may still be draining a survivor's output.
        let mut file = tee.lock();
        {
            use std::io::Write;
            let _ = file.flush();
        }
        std::fs::read_to_string(&log_path).unwrap_or_default()
    };
    let _ = std::fs::remove_file(&log_path);
    // Checked before the status: a killed agent exits by signal, which would
    // otherwise be reported as a crash rather than as the person's stop.
    let stopped = cancel.is_some_and(crate::runtime::CancelToken::is_cancelled);
    if stopped {
        return Err(Failure::Cancelled);
    }
    let Some(status) = status else {
        return Err(Failure::Cancelled);
    };
    if !status.success() {
        return Err(Failure::Exited {
            code: status.code(),
            // Both streams land in one file, and these tools echo the prompt
            // they were given. A diagnostic built from the whole file would
            // quote the ticket back at the person instead of saying what went
            // wrong, so the error lines are picked out.
            stderr: diagnostic(&clean(&raw), prompt),
        });
    }
    // The adapter's own answer when it recognized prose in the stream; the text
    // heuristic when it did not. A run that produced no events at all (an agent
    // in text mode, or one that ignored the JSON flag) must still report what
    // it printed, which is why the file is kept until here — and an agent whose
    // JSON carried only structural events (a stub echoing text under a
    // streaming argv) is the same case.
    let answer = crate::agent_stream::final_text(agent, &accumulated)
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| crate::agent_stream::raw_answer(agent, &raw));
    if answer.trim().is_empty() {
        return Err(Failure::Empty);
    }
    Ok(answer)
}

/// How many parsed events are kept for the final answer.
///
/// Well past any single turn's worth of events, so the answer window is never
/// truncated in practice; the cap exists so a marathon run cannot pin an
/// unbounded vector for the length of a ticket.
const MAX_KEPT_EVENTS: usize = 4096;

/// Read one `\n`-terminated line into `buf`, refusing to grow past
/// [`MAX_LINE_BYTES`].
///
/// Returns the number of bytes copied. A line longer than the cap is truncated
/// and the rest of it is discarded up to the next newline, so the stream stays
/// aligned instead of turning one oversized event into a corrupt next one.
/// `BufRead::lines()` has no such bound: a single pathological line would be
/// an unbounded allocation.
pub(crate) fn read_capped_line<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<usize> {
    buf.clear();
    let mut skipping = false;
    loop {
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if chunk.is_empty() {
            return Ok(buf.len());
        }
        match chunk.iter().position(|byte| *byte == b'\n') {
            Some(at) => {
                let take = at;
                if !skipping {
                    let room = MAX_LINE_BYTES.saturating_sub(buf.len());
                    let n = take.min(room);
                    buf.extend_from_slice(&chunk[..n]);
                }
                reader.consume(at + 1);
                return Ok(buf.len());
            }
            None => {
                let len = chunk.len();
                if !skipping {
                    let room = MAX_LINE_BYTES.saturating_sub(buf.len());
                    if room == 0 {
                        skipping = true;
                    } else {
                        let n = len.min(room);
                        buf.extend_from_slice(&chunk[..n]);
                        if n < len {
                            skipping = true;
                        }
                    }
                }
                reader.consume(len);
            }
        }
    }
}

/// The `PATH` a spawned agent gets: the caller's, plus the fallback dirs.
///
/// Appending rather than replacing keeps an explicit ordering intact while
/// making a wrapper's own lookups (`#!/usr/bin/env node`) work on a daemon whose
/// `PATH` predates the user's installers.
fn effective_path() -> std::ffi::OsString {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    for dir in fallback_dirs() {
        if !dirs.contains(dir) {
            dirs.push(dir.clone());
        }
    }
    std::env::join_paths(dirs).unwrap_or_else(|_| std::ffi::OsString::new())
}
