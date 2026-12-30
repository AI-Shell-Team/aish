use std::path::Path;
use std::process::Child;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aish_supervisor::worker_channel::{ChannelEnd, WorkerChannel, WorkerControl, WorkerHost};

use super::exec_worker::{spawn_exec_worker, ExecWorker};
use super::host::{ProcessTurn, TurnHost};
use super::{DISCONNECT_GRACE, LAUNCHER_GRACE};
use crate::output::record_output;
use crate::WorkerOutput;

/// Run one turn as an independent child process.
///
/// Returns the child's final text and the channel's ending. Approvals, tool
/// events and context depth reach the host while the turn runs; the return
/// value is what the ticket's report is built from.
pub fn run_process_turn(turn: ProcessTurn<'_>) -> Result<TurnOutcome, String> {
    use aish_supervisor::session::SessionState;

    let ProcessTurn {
        program,
        ticket,
        prompt,
        dir,
        work_dir,
        max_turns,
        gate,
        output,
        blocks,
        cancel,
        on_spawn,
        token,
        converse,
    } = turn;
    let (worker, channel) =
        spawn_exec_worker(program, ticket, prompt, dir, work_dir, max_turns, converse)
            .map_err(|err| format!("aish --exec could not start: {err}"))?;
    // The turn's own stop switch is the *real* stop path, not a fallback for
    // the runtime's control handle. A person's Stop signals this token
    // synchronously, and the runtime's `Cancel` effect only reaches the process
    // on the next pass — which, in the shell's single-threaded loop, can be the
    // other side of a worker turn. Observed: session stopped, pid still alive
    // minutes later, because the pass that would have signalled the handle was
    // itself waiting on another ticket.
    //
    // Two listeners, in this order: ask the child to end its own turn over the
    // channel (it can then flush and exit clean), and start the grace-then-kill
    // reaper so a child that is blocked somewhere the channel cannot reach still
    // dies.
    {
        let channel = Arc::clone(&channel);
        cancel.on_cancel(Arc::new(move || channel.cancel()));
    }
    {
        let control = Arc::clone(&worker) as Arc<dyn WorkerControl>;
        cancel.on_cancel(Arc::new(move || control.cancel()));
    }
    let mut host = TurnHost::new(token.clone(), Arc::clone(&gate), Arc::clone(&output));
    if let Some(blocks) = blocks.as_ref() {
        host = host.with_blocks(Arc::clone(blocks));
    }
    let host: Arc<dyn WorkerHost> = Arc::new(host);
    channel.serve(host);
    // Registered once the channel is serving, not before: a handle published
    // before `serve` cannot reach the child yet (`connected()` is false until
    // the accept sets the writer), so a follow-up sent through it would be
    // refused as undeliverable. `cancel` is unaffected — it signals the token
    // and the reaper, both of which work without the socket.
    if let Some(register) = on_spawn {
        register(Arc::clone(&worker) as Arc<dyn WorkerControl>);
    }

    let started = Instant::now();
    let budget = crate::process_worker::TURN_BUDGET;
    let mut cancelled = false;
    let mut logged_cancel = false;
    // When the socket first closed without the child saying how its turn ended.
    let mut disconnected_at: Option<Instant> = None;
    // The turn this wait is for. A child that answers and then waits for a
    // follow-up reports `finished` without ending the conversation, so the
    // channel stays open and `turns()` is what says this turn is over.
    let turns_before = channel.turns();
    // Watch the child, the channel and the supervisor's stop request on the
    // same loop: the child may be mid-model-call with no idea the ticket is
    // over, and — the defect this loop exists to prevent — the child may have
    // *finished and reported* while the process the supervisor spawned is still
    // alive.
    //
    // That second case is not exotic: `AISH_EXEC_PATH` is often a wrapper
    // (`node` shims, `npx`, a user's own alias) that execs the real agent and
    // then stays up. The channel says the turn is over the moment the child
    // sends `finished` — the serve thread records `ChannelEnd::Finished` and
    // closes the stream before waiting for the process — while `try_wait` keeps
    // returning `None` for the shim. Waiting on the process alone therefore
    // reported nothing until `TURN_BUDGET` (1800 s), and the runtime's slot
    // stayed taken the whole time, so `MAX_WORKERS` filled up and every later
    // ticket sat `queued`.
    //
    // The stop itself is not performed here: the token listeners registered
    // above already asked the child to finish and started the grace-then-kill
    // reaper, on the stopping thread. This loop only has to notice the stop so
    // the outcome says so and the result is dropped.
    loop {
        if cancel.is_cancelled() && !logged_cancel {
            logged_cancel = true;
            cancelled = true;
        }
        let exited = {
            let mut guard = worker.child.lock();
            match guard.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => Some(status),
                    Ok(None) => None,
                    Err(err) => return Err(format!("waiting for aish --exec failed: {err}")),
                },
                None => None,
            }
        };
        // The channel's ending is a turn ending in its own right. A reported
        // turn (`turns()` moved) is the child answering and then waiting for a
        // follow-up, so the channel is still open; `Cancelled` means the host
        // asked it to stop. Either way there is a report to build, and the
        // process behind the channel is only a launcher that may still be up.
        let channel_end = channel.end();
        if let Some(status) = exited {
            return finish_turn(
                Some(status),
                &worker,
                &channel,
                &token,
                &output,
                ticket,
                dir,
                cancelled,
                max_turns,
            );
        }
        // The child reported a turn. What that means depends on how it was
        // spawned: a conversing worker stays up for a follow-up, so its channel
        // is left open; a one-shot worker is done, and its turn ends here
        // without waiting for a launcher that may never exit.
        if channel.turns() > turns_before {
            return finish_turn_keeping(
                None,
                &worker,
                &channel,
                &token,
                &output,
                ticket,
                dir,
                cancelled || channel_end == Some(ChannelEnd::Cancelled),
                converse,
                max_turns,
            );
        }
        if channel_end.is_some() {
            // `Finished`/`Cancelled` are the child's own account of how its turn
            // ended, so they are authoritative. `Disconnected` is not: it only
            // says the socket closed, and the exit status a moment later
            // explains a crash far better. A launcher that outlives a *silent*
            // child is not worth the full turn budget either, so the wait for an
            // exit status is bounded by `DISCONNECT_GRACE`.
            let settled = channel_end != Some(ChannelEnd::Disconnected)
                || match disconnected_at {
                    Some(at) => Instant::now().duration_since(at) >= DISCONNECT_GRACE,
                    None => {
                        disconnected_at = Some(Instant::now());
                        false
                    }
                };
            if settled {
                return finish_turn(
                    None,
                    &worker,
                    &channel,
                    &token,
                    &output,
                    ticket,
                    dir,
                    cancelled || channel_end == Some(ChannelEnd::Cancelled),
                    max_turns,
                );
            }
        }
        if Instant::now().duration_since(started) >= budget {
            worker.cancel_and_reap();
            let _ = worker.child.lock().take();
            let reason = format!("aish --exec exceeded {}s and was killed", budget.as_secs());
            record_output(&output, ticket, &reason);
            token.edit("", |row| {
                row.state = SessionState::Idle;
            });
            channel.close();
            return Ok(TurnOutcome {
                text: String::new(),
                question: None,
                cancelled,
                failure: Some(reason),
                incomplete: None,
                conversation: None,
            });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Everything one process turn produced, before it becomes a `Report`.
///
/// `Debug` is written by hand because [`TurnOutcome::conversation`] holds a
/// live process handle: a trait object with no printable form, and printing its
/// address would say nothing about the outcome.
#[derive(Clone, Default)]
pub struct TurnOutcome {
    /// The child's final text; empty when it failed or was stopped.
    pub text: String,
    /// The question the child ended the turn on, if any.
    pub question: Option<String>,
    /// Whether the supervisor stopped it.
    pub cancelled: bool,
    /// Why it failed, when it did.
    pub failure: Option<String>,
    /// Why the turn is unfinished when it ran out of turn budget.
    ///
    /// Separate from `failure` because the two lead somewhere different: a
    /// failure is the worker saying it could not do the work, while this is the
    /// budget saying the work was still going. The executor reports the second
    /// as `Blocked` with the reason, so a person can resume it with a bigger
    /// instruction instead of reading a `Ready` for half a task.
    pub incomplete: Option<String>,
    /// The worker still listening for a follow-up, when it was spawned to
    /// converse and is still up.
    ///
    /// Handed back rather than driven here because the conversation outlives
    /// this function: a person answers whenever they answer, and the caller is
    /// the side that knows how to reach them. `None` for a one-shot child, a
    /// finished conversation, or a stop — a handle to a worker that cannot take
    /// another message would be a promise this type cannot keep.
    pub conversation: Option<Arc<dyn WorkerControl>>,
}

impl std::fmt::Debug for TurnOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnOutcome")
            .field("text", &self.text)
            .field("question", &self.question)
            .field("cancelled", &self.cancelled)
            .field("failure", &self.failure)
            .field("incomplete", &self.incomplete)
            // Whether a conversation is still open, not the handle itself.
            .field("conversing", &self.conversation.is_some())
            .finish()
    }
}

/// How long one child turn may run before the parent kills it.
///
/// This is a backstop for a child that is alive but doing nothing — the
/// watchdog handles silence, and this handles a child that keeps printing. It
/// is deliberately far above what [`crate::WORKER_MAX_TURNS`] can take: at a
/// realistic 15–30 s per model turn, a legitimate full budget is 15–30 minutes,
/// and a wall clock set near that would kill turns that were *working*. The
/// number used to be ten minutes, which matched the old twenty-round budget;
/// leaving it there while the turn count rose would have replaced "stopped at
/// the turn budget, incomplete" with "killed at ten minutes, failed" — the same
/// truncated work, but reported as a fault.
///
/// The bound is therefore thirty minutes: long enough that it never truncates a
/// legitimate budget, short enough that a wedged process cannot hold a worker
/// slot for an afternoon.
pub const TURN_BUDGET: Duration = Duration::from_secs(1800);

/// How long an idle worker waits for the person to say something more.
///
/// Short and repeated rather than one long block: the wait has to notice a host
/// that went away (the channel reader sets `host_alive` and cancels), and an
/// idle worker holding a `MAX_WORKERS` slot for half an hour would starve every
/// later ticket the way the old process-only wait did.
pub const PROMPT_WAIT: Duration = Duration::from_secs(2);

#[allow(clippy::too_many_arguments)]
fn finish_turn(
    status: Option<std::process::ExitStatus>,
    worker: &Arc<ExecWorker>,
    channel: &WorkerChannel,
    turn: &aish_supervisor::session::TurnToken,
    output: &WorkerOutput,
    ticket: &str,
    dir: &Path,
    cancelled: bool,
    max_turns: u32,
) -> Result<TurnOutcome, String> {
    finish_turn_keeping(
        status, worker, channel, turn, output, ticket, dir, cancelled, false, max_turns,
    )
}

/// [`finish_turn`], with a say over whether the conversation survives.
///
/// `keep_open` is what separates a turn that ended from a conversation that did:
/// a child that answered and is waiting for a follow-up must keep its process,
/// its channel and its session row, because the next message needs all three.
/// Tearing them down here is what made the hub's dialog a transcript.
#[allow(clippy::too_many_arguments)]
fn finish_turn_keeping(
    status: Option<std::process::ExitStatus>,
    worker: &Arc<ExecWorker>,
    channel: &WorkerChannel,
    turn: &aish_supervisor::session::TurnToken,
    output: &WorkerOutput,
    ticket: &str,
    dir: &Path,
    cancelled: bool,
    keep_open: bool,
    max_turns: u32,
) -> Result<TurnOutcome, String> {
    use aish_supervisor::session::SessionState;

    // Give the serving thread a moment to consume the child's last lines: the
    // exit status can beat the socket by a scheduling quantum, and a `question`
    // or `finished` line lost that way would turn a parked turn into a failure.
    //
    // The wait is on the *ending*, not on a fixed sleep, because a child that
    // asked a question may close its socket several lines later. What must not
    // happen is reading `channel.question()` while the serve thread is still
    // parsing that frame: a question read too early is `None`, and the ticket
    // then reports `Failed` for a turn that is actually waiting on a person.
    //
    // A conversation that goes on has no ending to wait for — `finished` is
    // already in hand from the turn counter — so the wait is skipped rather
    // than spent in full on every follow-up.
    if !keep_open {
        let deadline = Instant::now() + Duration::from_millis(500);
        while channel.end().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        // The question/greeting frames precede the ending on the same socket, so
        // by the time the ending is visible the serve thread has already handled
        // them. One more short grace period covers the case where the *last*
        // frame was the question and the reader is between frames.
        if channel.question().is_none() && channel.end().is_none() {
            let grace = Instant::now() + Duration::from_millis(200);
            while channel.question().is_none() && Instant::now() < grace {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    let question = channel.question();
    let finished = channel.finished();
    let end = channel.end();
    let log_tail = read_log_tail(dir);
    if !keep_open {
        // The launcher may still be alive when the turn ended on the channel (a
        // wrapper that outlives the agent it started). Give it a moment to exit
        // on its own — a real child is already gone by the time its `finished`
        // frame is parsed — and then stop the whole group, because the ticket is
        // over and nothing it started may keep running.
        //
        // The handle is taken inside its own scope: the launcher grace can last
        // up to `LAUNCHER_GRACE`, and holding the child mutex across it would
        // stall a stop's reaper on the same lock.
        let launcher = { worker.child.lock().take() };
        stop_launcher(worker, launcher);
        channel.close();
        // Fenced by the turn: a child that outlived a stop must not write an idle
        // row for the session the person already closed.
        turn.edit("", |row| {
            row.state = SessionState::Idle;
            row.set_approval(None);
        });
        let _ = std::fs::remove_file(dir.join(".aish-worker.log"));
    }

    if cancelled {
        record_output(output, ticket, "[stopped by the person]");
        return Ok(TurnOutcome {
            text: String::new(),
            question: None,
            cancelled: true,
            failure: None,
            incomplete: None,
            conversation: None,
        });
    }
    if let Some(question) = question {
        return Ok(TurnOutcome {
            text: String::new(),
            question: Some(question),
            cancelled: false,
            failure: None,
            incomplete: None,
            conversation: None,
        });
    }
    // A child that ended at its turn budget reported that explicitly. Its text
    // is a progress line, so it is surfaced as an incomplete outcome rather than
    // a delivered answer: the executor turns that into a report the person can
    // act on instead of a ticket marked finished.
    if let Some(report) = finished.as_ref().filter(|report| report.incomplete) {
        let raw = report.text.trim();
        let old_summary = aish_llm::is_incomplete_summary(raw);
        let reason = if raw.is_empty() {
            "aish --exec stopped at its turn budget; the work is incomplete".to_string()
        } else if old_summary {
            // Older children sent only the summary line. Keep it intact
            // rather than nesting another budget tag around it.
            raw.to_string()
        } else {
            aish_llm::incomplete_summary(max_turns, raw)
        };
        let body = if old_summary {
            raw.to_string()
        } else {
            aish_llm::incomplete_body(raw).to_string()
        };
        record_output(output, ticket, &reason);
        return Ok(TurnOutcome {
            text: body,
            question: None,
            cancelled: false,
            failure: None,
            incomplete: Some(reason),
            conversation: None,
        });
    }
    // The turn succeeded when the child said so — through its `finished` frame,
    // or through a zero exit status for a child that never spoke the protocol.
    // A `finished` frame is the stronger fact: it exists even when the process
    // that delivered it is a launcher still running, which is exactly the case
    // that used to hang. A `Finished` channel ending with no report read yet is
    // the same fact observed a microsecond earlier, so it counts as success too.
    let succeeded = finished
        .as_ref()
        .map(|report| report.ok)
        .unwrap_or_else(|| {
            end == Some(ChannelEnd::Finished) || status.is_some_and(|status| status.success())
        });
    if succeeded {
        let text = finished
            .map(|report| report.text)
            .or_else(|| {
                // A child that exited 0 without a `finished` line still did the
                // work; its stdout went to the log, so the last non-empty lines
                // are its answer rather than a lost turn.
                log_tail
                    .iter()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .cloned()
            })
            .unwrap_or_default();
        if text.trim().is_empty() {
            // A success frame with no text is still a finished turn; the
            // executor treats empty text as "ended without an answer", so say
            // why here instead of letting the launcher's silence speak.
            let why = "aish --exec reported success without any text".to_string();
            record_output(output, ticket, &why);
            return Ok(TurnOutcome {
                text: String::new(),
                question: None,
                cancelled: false,
                failure: Some(why),
                incomplete: None,
                conversation: None,
            });
        }
        return Ok(TurnOutcome {
            text,
            question: None,
            cancelled: false,
            failure: None,
            incomplete: None,
            // Only a conversation that is still open may be handed back. The
            // worker is reachable exactly when the channel was left serving and
            // the child did not exit, so a one-shot child or a crashed one gets
            // `None` rather than a handle that would refuse every message.
            conversation: if keep_open && channel.connected() {
                Some(Arc::clone(worker) as Arc<dyn WorkerControl>)
            } else {
                None
            },
        });
    }
    // The child's own words come first: a `finished{ok:false}` frame said why,
    // and neither the launcher's exit status (which may be 0 for a wrapper) nor
    // a wrapper that outlived it may replace that with a guess.
    let reason = if let Some(report) = finished.as_ref().filter(|report| !report.ok) {
        match report.text.trim() {
            "" => "aish --exec reported failure without a reason".to_string(),
            text => text.to_string(),
        }
    } else {
        let why = match (status, end) {
            (Some(status), _) => format!("aish --exec exited {status}"),
            // A channel that closed without a frame is a child that died; the
            // exit status explains it better and is preferred above.
            (None, Some(ChannelEnd::Disconnected)) => {
                "aish --exec exited without reporting".to_string()
            }
            // No status and no protocol ending: the channel closed while the
            // child said nothing about how its turn went.
            (None, _) => "aish --exec reported failure without a reason".to_string(),
        };
        match log_tail
            .last()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
        {
            Some(last) => format!("{why}: {last}"),
            None => why,
        }
    };
    record_output(output, ticket, &reason);
    Ok(TurnOutcome {
        text: String::new(),
        question: None,
        cancelled: false,
        failure: Some(reason),
        incomplete: None,
        conversation: None,
    })
}

/// Stop a worker's launcher once its turn is over.
///
/// The process the supervisor spawned is usually the agent itself and has
/// already exited when its report is read. A wrapper that outlives it (`node`
/// shims, `npx`, a person's own alias) is given [`LAUNCHER_GRACE`] to finish on
/// its own, and is then killed with its whole group: the ticket is over, so
/// nothing it started may keep running. The handle is `None` when the turn
/// already reaped it, and a pid that may have been recycled is never signalled
/// by number alone — the group signal is sent only for a child this call still
/// observed as running.
fn stop_launcher(worker: &ExecWorker, launcher: Option<Child>) {
    let mut launcher = launcher;
    if launcher
        .as_mut()
        .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    {
        let grace = Instant::now() + LAUNCHER_GRACE;
        while Instant::now() < grace {
            let exited = !launcher
                .as_mut()
                .is_some_and(|child| matches!(child.try_wait(), Ok(None)));
            if exited {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    } else {
        return;
    }
    // Re-checked after the grace: a child that exited on its own must not be
    // signalled, because its pid may already belong to somebody else.
    if launcher
        .as_mut()
        .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    {
        aish_supervisor::process::kill_group(worker.pid());
        if let Some(child) = launcher.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The last few lines the child printed, for a failure's explanation.
fn read_log_tail(dir: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(dir.join(".aish-worker.log")) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .rev()
        .take(5)
        .map(str::to_string)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}
