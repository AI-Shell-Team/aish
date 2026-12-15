//! The watchdog: what makes "still working" a claim the supervisor can check.
//!
//! A ticket in `Working { queued: false }` says a worker is running it. That
//! is only true while the worker shows signs of life: a turn that never ends
//! leaves the card spinning forever, the slot permanently held, and the person
//! with no way to tell a long task from a dead one. The fix is a timestamp,
//! not a timeout guess: every report, dispatch and new line of worker output
//! stamps [`Ticket::last_progress_at`], and [`Supervisor::reap_stalled`] closes
//! the tickets that have gone quiet for longer than the configured stall
//! timeout.
//!
//! "New line of worker output" means either of the two rings a worker writes:
//! the line ring ([`Supervisor::observe_output`]) and the structured block ring
//! ([`Supervisor::observe_blocks`]). Watching only one of them is how a turn
//! that was visibly running tools got reaped as silent.
//!
//! Reaping is deliberately bounded: a ticket that stalls is stopped and
//! re-dispatched, and after `max_attempts` re-dispatches it is failed with a
//! report that names the stall. Retrying a wedged worker forever would be the
//! same lie as showing it as working.
//!
//! [`Ticket::last_progress_at`]: crate::domain::Ticket::last_progress_at

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aish_core::{BlockKind, OutputBlock, WorkerBlocks, WorkerOutput};

use crate::decision::DecisionState;
use crate::domain::{Assignment, AssignmentState, Report, ReportState};
use crate::engine::Effect;
use crate::stage::{ticket_stage_in, Stage};
use crate::Supervisor;

/// Unix seconds now.
///
/// The supervisor carries no clock of its own: a pass loop passes `now` to the
/// functions that need one, and this is only used where an observer stamps a
/// timestamp (a report, a dispatch, a line of output).
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Consecutive identical tool calls that earn one warning.
///
/// A worker retrying a flaky step a couple of times is normal; five calls with
/// the same tool and the same arguments, with nothing else in between, is the
/// shape a model makes when it has stopped reading its own results. The warning
/// is written once so a model that does notice can change course.
pub(crate) const LOOP_WARN_REPEATS: u32 = 5;

/// Consecutive identical tool calls that end the ticket.
///
/// Twice the warning: the first threshold exists to be heeded. A worker that
/// reaches this one is burning a model budget to produce the same call again,
/// and the ticket ends with the repetition named rather than as `stalled` — the
/// two are different problems and read differently to a person.
pub(crate) const LOOP_STOP_REPEATS: u32 = 10;

/// What a ticket's most recent tool calls look like, for the loop detector.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct LoopTrack {
    /// The tool of the run being counted.
    tool: String,
    /// Its argument summary: two calls are "the same call" only when both the
    /// tool and this line match.
    target: String,
    /// Full-argument fingerprint: repeated edits of one file are different calls
    /// when their arguments differ, even though their display target is the path.
    fingerprint: String,
    /// Longest run of identical calls seen while this subject stayed the same.
    ///
    /// A maximum rather than a live count: the block ring trims from the front,
    /// so a window rescan can see a shorter run than the turn has actually
    /// produced. Counting downward would forget a loop that is still going.
    run: u32,
    /// Whether the one warning for this run has been written.
    warned: bool,
}

/// Per-ticket loop tracks, beside the watermarks: an observation of the block
/// ring, not a fact about the ticket that belongs in the durable state.
pub(crate) type LoopMarks = parking_lot::Mutex<HashMap<String, LoopTrack>>;

/// One warning to write once the block-ring lock is out of scope.
struct LoopWarning {
    ticket: String,
    tool: String,
    target: String,
    run: u32,
}

/// The trailing run of identical tool calls in one block window.
///
/// Only [`BlockKind::ToolCall`] blocks count: a result, a paragraph or a
/// thinking block between two calls does not break a run, because the loop the
/// detector is after is "call X, read the same answer, call X again". Returns
/// `None` when the window ends without a call.
fn trailing_tool_run(
    window: &std::collections::VecDeque<OutputBlock>,
) -> Option<(String, String, String, u32)> {
    let mut run: Option<(String, String, String, u32)> = None;
    for block in window.iter().rev() {
        if block.kind != BlockKind::ToolCall {
            continue;
        }
        let same = matches!(
            &run,
            Some((tool, target, fingerprint, _))
                if *tool == block.tool
                    && *target == block.text
                    && *fingerprint == block.fingerprint
        );
        if same {
            if let Some(entry) = run.as_mut() {
                entry.3 += 1;
            }
            continue;
        }
        // A different call ends the run: everything older is another run.
        if run.is_some() {
            break;
        }
        run = Some((
            block.tool.clone(),
            block.text.clone(),
            block.fingerprint.clone(),
            1,
        ));
    }
    run
}

/// The one line a loop warning writes, short enough for a card row.
fn loop_warning_line(tool: &str, target: &str, run: u32) -> String {
    let target = aish_core::one_line(target, 60);
    format!("⚠ 连续 {run} 次相同的 {tool} 调用（{target}），worker 可能卡在循环里")
}

/// The report summary a loop-ended ticket carries.
///
/// `looping` and `stalled` are different problems: one worker is producing the
/// same step, the other has stopped producing anything. The summary is what
/// tells a person which one to fix.
fn loop_reason(track: &LoopTrack) -> String {
    let target = aish_core::one_line(&track.target, 80);
    format!(
        "looping: {} identical `{}` calls ('{}'); stopped instead of re-dispatching",
        track.run, track.tool, target
    )
}

impl Supervisor {
    /// Forget a ticket's loop evidence.
    ///
    /// Called when a turn is stopped or ends: a retry must get the chance to
    /// make its first call before the detector can stop it again. Without
    /// this, reviving a ticket that was ended for looping would reap the new
    /// turn on its first pass.
    pub fn forget_loop(&self, ticket_id: &str) {
        self.loop_marks.lock().remove(ticket_id);
    }

    /// Record a sign of life for `ticket_id`.
    ///
    /// Called by the supervisor itself on dispatch and on every report, and by
    /// a front end that observes worker output (see
    /// [`Supervisor::observe_output`]). An unknown or ended ticket is ignored:
    /// a late line from a finished turn must not resurrect it.
    pub fn note_progress(&self, ticket_id: &str) {
        let at = now_secs();
        let mut state = self.state.lock();
        if let Some(ticket) = state
            .tickets
            .iter_mut()
            .find(|ticket| ticket.id == ticket_id && !ticket.ended)
        {
            ticket.last_progress_at = at;
        }
    }

    /// Stamp progress for every ticket whose output ring grew.
    ///
    /// The line ring is one of two pieces of evidence a turn is alive between
    /// its dispatch and its report: a worker streaming tool calls produces
    /// lines for minutes before it says anything final. The structured block
    /// ring is the other (see [`Supervisor::observe_blocks`]); a front end
    /// observes both. Reading the rings rather than hooking the executor keeps
    /// the knowledge in one place — the executor needs no supervisor
    /// reference, and every front end already shares the rings it writes into.
    ///
    /// The watermark is the window's edges, not its length: the ring is a
    /// bounded buffer, so once a ticket is at the cap a new line arrives while
    /// the length stays put (the front is trimmed). Comparing the first and
    /// last lines catches that; only a buffer whose every line is identical
    /// could hide growth, and such a worker has said everything it had to say.
    ///
    /// Returns how many tickets were stamped.
    pub fn observe_output(&self, output: &WorkerOutput) -> usize {
        let grown: Vec<String> = {
            let mut marks = self.output_marks.lock();
            let ring = output.lock();
            let mut grown = Vec::new();
            for (ticket_id, lines) in ring.iter() {
                let current = OutputMark {
                    len: lines.len(),
                    first: lines.front().cloned().unwrap_or_default(),
                    last: lines.back().cloned().unwrap_or_default(),
                };
                match marks.get(ticket_id) {
                    Some(seen) if seen.same_window(&current) => continue,
                    _ => {
                        marks.insert(ticket_id.clone(), current);
                        grown.push(ticket_id.clone());
                    }
                }
            }
            grown
        };
        self.stamp_grown(&grown)
    }

    /// Stamp progress for every ticket whose structured block ring grew.
    ///
    /// The block ring is the *other* record of a turn being alive: a worker
    /// streaming a tool call rewrites its blocks long before it prints a line
    /// the line ring happens to keep, and some executors publish blocks only.
    /// Observing the line ring alone therefore let a worker that was visibly
    /// running tools be reaped as silent — the stall clock must be fed by both
    /// rings.
    ///
    /// The watermark is a fingerprint of the window's edges (see
    /// [`BlockMark`]): a block's text is a whole paragraph or tool argument,
    /// so it is hashed rather than copied. A streaming delta rewrites the tail
    /// block instead of appending, so the same window length with different
    /// text still counts as changed; at the cap the front is trimmed, which
    /// moves the other edge.
    ///
    /// Returns how many tickets were stamped.
    pub fn observe_blocks(&self, blocks: &WorkerBlocks) -> usize {
        let (grown, warnings): (Vec<String>, Vec<LoopWarning>) = {
            let mut marks = self.block_marks.lock();
            let mut tracks = self.loop_marks.lock();
            let ring = blocks.lock();
            let mut grown = Vec::new();
            let mut warnings = Vec::new();
            for (ticket_id, window) in ring.iter() {
                let current = BlockMark {
                    len: window.len(),
                    first: window.front().map(BlockFingerprint::of).unwrap_or_default(),
                    last: window.back().map(BlockFingerprint::of).unwrap_or_default(),
                };
                match marks.get(ticket_id) {
                    Some(seen) if seen.same_window(&current) => continue,
                    _ => {
                        marks.insert(ticket_id.clone(), current);
                        grown.push(ticket_id.clone());
                    }
                }
                // The same window is also the loop evidence: a worker that
                // keeps calling one tool with one set of arguments looks alive
                // to the stall clock, so the repetition has to be counted
                // somewhere else.
                let Some((tool, target, fingerprint, run)) = trailing_tool_run(window) else {
                    continue;
                };
                let track = tracks.entry(ticket_id.clone()).or_default();
                if track.tool == tool && track.target == target && track.fingerprint == fingerprint
                {
                    track.run = track.run.max(run);
                } else {
                    *track = LoopTrack {
                        tool: tool.clone(),
                        target: target.clone(),
                        fingerprint,
                        run,
                        warned: false,
                    };
                }
                if track.run >= LOOP_WARN_REPEATS && !track.warned {
                    track.warned = true;
                    warnings.push(LoopWarning {
                        ticket: ticket_id.clone(),
                        tool,
                        target,
                        run: track.run,
                    });
                }
            }
            // A ticket whose ring is gone has no calls left to repeat.
            tracks.retain(|ticket, _| ring.contains_key(ticket));
            (grown, warnings)
        };
        // Outside every ring/state lock: `record_block` takes the ring, and
        // `note_ticket` takes the state.
        for warning in warnings {
            self.warn_loop(
                blocks,
                &warning.ticket,
                &warning.tool,
                &warning.target,
                warning.run,
            );
        }
        self.stamp_grown(&grown)
    }

    /// Write the one warning for a ticket whose calls have started repeating.
    ///
    /// The transcript line is what a person watching the panel reads; the
    /// notice is what CHAT keeps once the panel is closed. Both say the same
    /// thing, and neither is repeated for the same run.
    fn warn_loop(&self, blocks: &WorkerBlocks, ticket: &str, tool: &str, target: &str, run: u32) {
        let line = loop_warning_line(tool, target, run);
        aish_core::record_block(
            blocks,
            ticket,
            OutputBlock {
                kind: BlockKind::Status,
                text: line.clone(),
                tool: tool.to_string(),
                ok: None,
                at: now_secs(),

                ..Default::default()
            },
        );
        self.note_ticket(ticket, line);
    }

    /// Advance the stall clock for the tickets named in `grown`.
    ///
    /// Shared by both observers: a ticket an unknown ring names (or an ended
    /// one a late write resurrected) is skipped, since progress is a fact
    /// about a live ticket only.
    fn stamp_grown(&self, grown: &[String]) -> usize {
        if grown.is_empty() {
            return 0;
        }
        let at = now_secs();
        let mut state = self.state.lock();
        let mut stamped = 0;
        for ticket_id in grown {
            if let Some(ticket) = state
                .tickets
                .iter_mut()
                .find(|ticket| &ticket.id == ticket_id && !ticket.ended)
            {
                ticket.last_progress_at = at;
                stamped += 1;
            }
        }
        stamped
    }

    /// Stop and re-dispatch every ticket that has gone quiet past the timeout.
    ///
    /// A ticket is a candidate when it is genuinely in flight —
    /// `Working { queued: false }`, i.e. an assignment is running and the last
    /// report is not a turn-ending one — and its
    /// [`Ticket::last_progress_at`](crate::domain::Ticket::last_progress_at) is
    /// older than `stall_timeout`. `now` is the pass loop's clock; a timeout of
    /// zero disables reaping (an operator's "never reap" switch) and a ticket
    /// that has never shown progress is left alone.
    ///
    /// Each reaped ticket costs one attempt: it is cancelled, its interrupted
    /// assignment is named as such (the truth — its process is being stopped),
    /// and it is launched again with its last input left unread so the new turn
    /// has something to run. Once the attempts exceed `max_attempts` the ticket
    /// is ended with a `Failed` report that names the stall, which is how a
    /// person learns the task never made progress instead of watching a spinner
    /// that will never stop.
    ///
    /// Returns the ids that were reaped, in ticket order.
    pub fn reap_stalled(&self, now: u64, stall_timeout: Duration, max_attempts: u8) -> Vec<String> {
        let timeout = stall_timeout.as_secs();
        if timeout == 0 {
            return Vec::new();
        }
        // Tickets this pass failed for good. They are retired *after* the state
        // lock is released: a ticket that ended on a stall has no turns left, so
        // its session row must go, and a late event from its cancelled worker
        // must not bring it back.
        let mut retired: Vec<String> = Vec::new();
        // The reason each retired ticket ended, so CHAT can carry it: the row
        // says `✗ failed` and the card is behind the hub overlay, and a person
        // watching a spinner die needs to read why without opening anything.
        let mut ended_failures: Vec<(String, String, String)> = Vec::new();
        // Stop switches cloned out of the state: a reaped turn is cancelled
        // here and now, for the same reason `stop_session` does it — a worker
        // parked in an approval or a model call never sees the queued effect
        // until the pass reaches it, and the pass may be inside another turn.
        // Fired after the lock is dropped, because a listener must not run
        // under the state lock.
        let mut stopping: Vec<crate::runtime::CancelToken> = Vec::new();
        let mut state = self.state.lock();
        // A looping ticket is not silent: every call is output, so the stall
        // filter below can never catch it. End it here, before the stall
        // decision, so one pass cannot both stop it and re-dispatch it into the
        // same loop.
        let looping: Vec<(String, LoopTrack)> = {
            let tracks = self.loop_marks.lock();
            tracks
                .iter()
                .filter(|(_, track)| track.run >= LOOP_STOP_REPEATS)
                .map(|(ticket, track)| (ticket.clone(), track.clone()))
                .collect()
        };
        let mut looped: Vec<String> = Vec::new();
        for (ticket_id, track) in &looping {
            let Some(index) = state.tickets.iter().position(|t| &t.id == ticket_id) else {
                continue;
            };
            if state.tickets[index].ended {
                continue;
            }
            let reason = loop_reason(track);
            for assignment in &mut state.tickets[index].assignments {
                if assignment.state == AssignmentState::Running {
                    assignment.state = AssignmentState::Interrupted;
                }
            }
            state.running.retain(|running| running != ticket_id);
            state.queue.enqueue(Effect::Cancel {
                ticket_id: ticket_id.clone(),
            });
            if let Some(token) = state.cancels.get(ticket_id).cloned() {
                stopping.push(token);
            }
            let ticket = &mut state.tickets[index];
            ticket.ended = true;
            ticket.attention = None;
            let report = Report {
                state: ReportState::Failed,
                summary: reason.clone(),
                question: None,
                reviewed: false,
            };
            ended_failures.push((ticket_id.clone(), ticket.title.clone(), reason));
            match ticket.assignments.last_mut() {
                Some(assignment) => {
                    assignment.report = Some(report);
                    assignment.state = AssignmentState::Ended;
                }
                None => ticket.assignments.push(Assignment {
                    id: format!("{ticket_id}-closed"),
                    state: AssignmentState::Ended,
                    report: Some(report),
                    worker: String::new(),
                }),
            }
            retired.push(ticket_id.clone());
            looped.push(ticket_id.clone());
        }
        // Decide before mutating: a ticket reaped here must not be a candidate
        // again on the same pass, and the stages below change as we go.
        //
        // The board-aware stage is the only honest test: a ticket held by a
        // failed dependency has no worker to lose, however recently it was
        // dispatched.
        let stalled: Vec<String> = {
            let tickets = &state.tickets;
            let open_questions = &state.decisions;
            let live_waits = &state.awaited_until;
            tickets
                .iter()
                .filter(|ticket| !ticket.ended)
                // A ticket whose worker is parked on a person is not silent:
                // the wait is the work. Reaping it would cancel a turn that is
                // about to be approved, and a re-dispatch could then run the
                // same command a second time. Approval waits carry their own
                // timeout (`SupervisorApprovals::timeout`), so the stall clock
                // has nothing to add.
                .filter(|ticket| {
                    // Only a wait somebody is actually serving shields the
                    // ticket: the marker expires with `await_decision`, so a
                    // question that timed out (or was never waited on) stops
                    // hiding a worker that has genuinely gone quiet.
                    !open_questions.iter().any(|decision| {
                        decision.ticket == ticket.id
                            && decision.state == DecisionState::Pending
                            && live_waits.contains_key(&decision.id)
                    })
                })
                .filter(|ticket| {
                    matches!(
                        ticket_stage_in(ticket, tickets),
                        Stage::Working { queued: false }
                    )
                })
                .filter(|ticket| {
                    ticket.last_progress_at != 0
                        && now.saturating_sub(ticket.last_progress_at) > timeout
                })
                .map(|ticket| ticket.id.clone())
                .collect()
        };

        for ticket_id in &stalled {
            let Some(index) = state.tickets.iter().position(|t| &t.id == ticket_id) else {
                continue;
            };
            // Counted in `u16`: `attempts` is a `u8`, so with `max_attempts:
            // 255` the saturated value is also 255 and `attempts > max_attempts`
            // would be false forever — the ticket would be re-dispatched on
            // every pass and never handed to a person. The wider type makes the
            // boundary reachable whatever the configured budget is.
            let attempts_now = u16::from(state.tickets[index].attempts) + 1;
            state.tickets[index].attempts = attempts_now.min(u16::from(u8::MAX)) as u8;
            let stalled_out = attempts_now > u16::from(max_attempts);
            let silent_for = now.saturating_sub(state.tickets[index].last_progress_at);
            // The stalled turn is over, whatever its thread still does: its
            // entry is marked interrupted so no stage claims it is running,
            // and the slot is released here because a cancelled worker does
            // not report and would otherwise hold it forever.
            state.tickets[index].last_progress_at = now;
            for assignment in &mut state.tickets[index].assignments {
                if assignment.state == AssignmentState::Running {
                    assignment.state = AssignmentState::Interrupted;
                }
            }
            state.running.retain(|running| running != ticket_id);
            state.queue.enqueue(Effect::Cancel {
                ticket_id: ticket_id.clone(),
            });
            if let Some(token) = state.cancels.get(ticket_id).cloned() {
                stopping.push(token);
            }

            if stalled_out {
                let summary = format!(
                    "stalled: no worker output for {silent_for}s; failed after {attempts_now} attempts"
                );
                let ticket = &mut state.tickets[index];
                ticket.ended = true;
                ticket.attention = None;
                let report = Report {
                    state: ReportState::Failed,
                    summary: summary.clone(),
                    question: None,
                    reviewed: false,
                };
                ended_failures.push((ticket_id.clone(), ticket.title.clone(), summary));
                match ticket.assignments.last_mut() {
                    Some(assignment) => {
                        assignment.report = Some(report);
                        assignment.state = AssignmentState::Ended;
                    }
                    None => ticket.assignments.push(Assignment {
                        id: format!("{ticket_id}-closed"),
                        state: AssignmentState::Ended,
                        report: Some(report),
                        worker: String::new(),
                    }),
                }
                retired.push(ticket_id.clone());
            } else {
                let summary = format!(
                    "stalled: no worker output for {silent_for}s; stopped and re-dispatched (attempt {attempts_now} of {max_attempts})"
                );
                let ticket = &mut state.tickets[index];
                if let Some(assignment) = ticket.assignments.last_mut() {
                    assignment.report = Some(Report {
                        state: ReportState::Progress,
                        summary,
                        question: None,
                        reviewed: false,
                    });
                }
                // The relaunch reads unread input only, so the request is put
                // back in front of the worker. Re-running it is the point: the
                // stalled turn produced nothing to hand on.
                if let Some(input) = ticket.inputs.last_mut() {
                    input.read = false;
                }
                // The reap has already waited out the stall timeout, so a
                // backoff left over from an earlier failed retry must not add
                // to that wait: the relaunch goes out with this pass.
                ticket.retry_at = 0;
                // One launch per ticket: a reap that races another decision to
                // start the same ticket must not take two slots for one input.
                crate::launch_once(&mut state, ticket_id);
            }
        }
        drop(state);
        // A reaped turn is over now, not at the next pass: signal it directly so
        // its worker stops spending tokens while the relaunch is being queued.
        for token in stopping {
            token.cancel();
        }
        if !retired.is_empty() {
            // Taken after the state lock, like every other retire site: the
            // table is a different mutex, and holding both in the opposite
            // order is what a deadlock is made of.
            let table = self.sessions();
            for ticket_id in &retired {
                crate::session::retire(&table, &self.session_generations, ticket_id);
            }
        }
        // The board's account of why a ticket the watchdog ended is `failed`:
        // one line per retired ticket, posted after the lock because
        // `note_ticket` takes it again.
        for (ticket_id, title, reason) in ended_failures {
            let line = crate::notice::failure_line(&title, ReportState::Failed, &reason);
            self.note_ticket(&ticket_id, line);
        }
        // Forget the evidence behind a stopped loop: a retry is a new turn and
        // must not be reaped before it has made its first call.
        for ticket_id in &looped {
            self.forget_loop(ticket_id);
        }
        looped.extend(stalled);
        looped
    }
}

/// Per-ticket output watermarks, kept beside the state rather than inside it:
/// they are an observation of the outside world, not a fact about a ticket.
pub(crate) type OutputMarks = parking_lot::Mutex<HashMap<String, OutputMark>>;

/// What a ticket's output window looked like the last time it was observed.
///
/// The window's edges are recorded, not only its length: at the cap the ring
/// drops from the front as it appends at the back, so the length alone stops
/// moving while the worker is still talking.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct OutputMark {
    len: usize,
    first: String,
    last: String,
}

impl OutputMark {
    fn same_window(&self, other: &Self) -> bool {
        self.len == other.len && self.first == other.first && self.last == other.last
    }
}

/// Per-ticket block watermarks, the twin of [`OutputMarks`].
pub(crate) type BlockMarks = parking_lot::Mutex<HashMap<String, BlockMark>>;

/// What a ticket's block window looked like the last time it was observed.
///
/// Same shape as [`OutputMark`], but the edges are fingerprints rather than
/// the blocks themselves: a block's text is a paragraph or a tool argument,
/// and copying it on every observation would cost far more than the mark
/// saves. The fingerprint covers what identifies the block — kind, tool, text
/// — so a streaming delta that only rewrites the tail block's text still
/// changes it; the result flag and the open time are kept inline.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct BlockMark {
    len: usize,
    first: BlockFingerprint,
    last: BlockFingerprint,
}

impl BlockMark {
    fn same_window(&self, other: &Self) -> bool {
        self.len == other.len && self.first == other.first && self.last == other.last
    }
}

/// The parts of an [`OutputBlock`] that say "this block is a different one".
///
/// A block's text is a whole paragraph or a tool's argument summary, so it is
/// hashed rather than copied: two observations per tick per ticket hash at most
/// the window's edges, and equality then means the block really is unchanged
/// (a length alone would miss a streamed rewrite of equal size).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct BlockFingerprint {
    kind: u8,
    text: u64,
    ok: Option<bool>,
    at: u64,
}

impl BlockFingerprint {
    fn of(block: &OutputBlock) -> Self {
        use std::hash::{Hash, Hasher};
        let kind = match block.kind {
            aish_core::BlockKind::Text => 0,
            aish_core::BlockKind::User => 1,
            aish_core::BlockKind::Thinking => 2,
            aish_core::BlockKind::ToolCall => 3,
            aish_core::BlockKind::ToolResult => 4,
            aish_core::BlockKind::Status => 5,
        };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        // The tool name is part of the identity: two tool calls can share an
        // argument summary and still be different calls. The kind is hashed as
        // its tag because it derives no `Hash` of its own.
        kind.hash(&mut hasher);
        block.tool.hash(&mut hasher);
        block.text.hash(&mut hasher);
        block.fingerprint.hash(&mut hasher);
        Self {
            kind,
            text: hasher.finish(),
            ok: block.ok,
            at: block.at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Actor, ThreadKey, Trigger, TriggerKind};
    use std::sync::Arc;
    use std::time::Instant;

    fn wait_for(mut check: impl FnMut() -> bool, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if check() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        check()
    }
    use crate::engine::QueuedEffect;

    fn ask(text: &str, thread: &str) -> Trigger {
        Trigger {
            id: format!("h-{text}"),
            kind: TriggerKind::UserAsk,
            actor: Actor::User,
            text: text.to_string(),
            thread: ThreadKey(thread.to_string()),
            acceptance: Vec::new(), // plain ask: no criteria stated

            at: 0,
        }
    }

    /// A ticket with one running assignment, as a dispatch leaves it.
    fn working(text: &str) -> (Supervisor, String) {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask(text, &format!("th-{text}")));
        let id = supervisor.view().rows()[0].id.clone();
        assert!(supervisor.assignment_started(&id, false));
        (supervisor, id)
    }

    fn queued_effects(supervisor: &Supervisor) -> Vec<QueuedEffect> {
        supervisor.state.lock().queue.iter().cloned().collect()
    }

    fn effects(supervisor: &Supervisor) -> Vec<&'static str> {
        queued_effects(supervisor)
            .iter()
            .map(|queued| queued.effect.kind())
            .collect()
    }

    /// Push `count` identical tool calls, each with a result, into a ring.
    fn push_calls(blocks: &WorkerBlocks, ticket: &str, count: u32) {
        for n in 0..count {
            aish_core::record_block(
                blocks,
                ticket,
                OutputBlock {
                    kind: BlockKind::ToolCall,
                    text: "cargo test --all".to_string(),
                    tool: "bash".to_string(),
                    ok: None,
                    at: u64::from(n),

                    ..Default::default()
                },
            );
            aish_core::record_block(
                blocks,
                ticket,
                OutputBlock {
                    kind: BlockKind::ToolResult,
                    text: "test failed".to_string(),
                    tool: "bash".to_string(),
                    ok: Some(false),
                    at: u64::from(n),

                    ..Default::default()
                },
            );
        }
    }

    /// The same call ten times is a loop, not a worker making progress.
    #[test]
    fn a_worker_calling_the_same_tool_forever_is_ended_as_looping() {
        let (supervisor, id) = working("make the flaky test pass");
        let blocks: WorkerBlocks = Default::default();
        push_calls(&blocks, &id, LOOP_STOP_REPEATS);
        supervisor.observe_blocks(&blocks);
        let reaped = supervisor.reap_stalled(now_secs(), Duration::from_secs(300), 2);
        assert_eq!(reaped, vec![id.clone()], "the looping ticket is reaped");
        let state = supervisor.state.lock();
        let ticket = state.tickets.iter().find(|t| t.id == id).expect("ticket");
        assert!(ticket.ended, "a loop is over, not re-dispatched");
        let report = ticket.latest_report().expect("a report");
        assert_eq!(report.state, ReportState::Failed);
        assert!(
            report.summary.contains("looping:") && report.summary.contains("cargo test --all"),
            "the summary names the loop: {}",
            report.summary
        );
        drop(state);
        assert!(
            supervisor.loop_marks.lock().get(&id).is_none(),
            "a retry starts without the old count"
        );
    }

    /// Ten edits to one file are progress, not a loop, when their arguments
    /// differ; the display text is the same path for every one of them.
    #[test]
    fn edits_to_one_file_with_different_arguments_are_not_a_loop() {
        let (supervisor, id) = working("fix the issue in one file");
        let blocks: WorkerBlocks = Default::default();
        for n in 0..LOOP_STOP_REPEATS {
            aish_core::record_block(
                &blocks,
                &id,
                OutputBlock {
                    kind: BlockKind::ToolCall,
                    text: "/tmp/repo/ai_handler.rs".to_string(),
                    tool: "edit".to_string(),
                    fingerprint: format!("edit-{n}"),
                    at: u64::from(n),
                    ..Default::default()
                },
            );
            aish_core::record_block(
                &blocks,
                &id,
                OutputBlock {
                    kind: BlockKind::ToolResult,
                    text: "ok".to_string(),
                    tool: "edit".to_string(),
                    ok: Some(true),
                    at: u64::from(n),
                    ..Default::default()
                },
            );
        }
        supervisor.observe_blocks(&blocks);
        let reaped = supervisor.reap_stalled(now_secs(), Duration::from_secs(300), 2);
        assert!(
            reaped.is_empty(),
            "different edit arguments are not a loop: {reaped:?}"
        );
    }

    /// The first threshold warns once; the second is what ends the ticket.
    #[test]
    fn repeated_calls_earn_one_warning_and_one_notice() {
        let (supervisor, id) = working("poll the build");
        let blocks: WorkerBlocks = Default::default();
        push_calls(&blocks, &id, LOOP_WARN_REPEATS);
        supervisor.observe_blocks(&blocks);
        let statuses = |blocks: &WorkerBlocks| -> Vec<String> {
            blocks
                .lock()
                .get(&id)
                .map(|window| {
                    window
                        .iter()
                        .filter(|block| block.kind == BlockKind::Status)
                        .map(|block| block.text.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        let warnings = statuses(&blocks);
        assert_eq!(warnings.len(), 1, "one warning per run: {warnings:?}");
        assert!(
            warnings[0].contains("连续 5 次相同的 bash 调用"),
            "{}",
            warnings[0]
        );
        assert!(
            supervisor
                .notices()
                .iter()
                .any(|notice| notice.ticket == id),
            "the warning also reaches CHAT"
        );
        // Another observation of the same run must not repeat it.
        supervisor.observe_blocks(&blocks);
        assert_eq!(statuses(&blocks).len(), 1);
        // Five calls is a warning, not a death sentence.
        let reaped = supervisor.reap_stalled(now_secs(), Duration::from_secs(300), 2);
        assert!(reaped.is_empty(), "{reaped:?}");
    }

    #[test]
    fn a_ticket_waiting_for_an_approval_is_not_reaped_as_stalled() {
        let (supervisor, id) = working("rotate the staging token");
        let supervisor = Arc::new(supervisor);
        let progress_at = supervisor.state.lock().tickets[0].last_progress_at;
        let decision = supervisor.request_decision(
            crate::decision::NewDecision::tool(&id, "bash", crate::decision::RiskTier::High)
                .with_args("kubectl delete secret api-key")
                .why("destructive"),
        );
        assert_eq!(supervisor.pending_decisions().len(), 1, "{decision}");
        // Somebody is waiting for the answer, exactly as the daemon's approval
        // sink is: that wait is what the stall clock must not count as silence.
        let waiter = {
            let supervisor = Arc::clone(&supervisor);
            let decision = decision.clone();
            std::thread::spawn(move || supervisor.await_decision(&decision, Duration::from_secs(5)))
        };
        assert!(
            wait_for(
                || supervisor
                    .state
                    .lock()
                    .awaited_until
                    .contains_key(&decision),
                Duration::from_secs(2)
            ),
            "the wait is registered"
        );
        let mut state = supervisor.state.lock();
        state.queue = crate::engine::EffectQueue::new();
        drop(state);

        let reaped = supervisor.reap_stalled(progress_at + 301, Duration::from_secs(300), 2);
        eprintln!("DEBUG reaped={reaped:?}");
        assert!(
            reaped.is_empty(),
            "a worker parked on a person is waiting, not silent"
        );
        // The answer still reaches the waiter.
        supervisor.decide(&decision, false).expect("deny");
        assert_eq!(waiter.join().expect("waiter"), DecisionState::Denied);
    }

    #[test]
    fn a_question_nobody_waits_on_stops_shielding_the_ticket() {
        // The wait timed out: the record is still `Pending` (a timeout is not a
        // person's answer), but the ticket must become reapable again or a
        // worker that went quiet after the refusal is never recovered.
        let (supervisor, id) = working("rotate the staging token");
        let progress_at = supervisor.state.lock().tickets[0].last_progress_at;
        let decision = supervisor.request_decision(
            crate::decision::NewDecision::tool(&id, "bash", crate::decision::RiskTier::High)
                .with_args("kubectl delete secret api-key")
                .why("destructive"),
        );
        assert_eq!(
            supervisor.await_decision(&decision, Duration::from_millis(30)),
            DecisionState::Denied
        );
        let mut state = supervisor.state.lock();
        state.queue = crate::engine::EffectQueue::new();
        drop(state);

        let reaped = supervisor.reap_stalled(progress_at + 301, Duration::from_secs(300), 2);
        assert_eq!(reaped, vec![id], "an expired wait is silence again");
    }

    #[test]
    fn a_quiet_working_ticket_is_stopped_and_redispatched_once() {
        let (supervisor, id) = working("fix the parser");
        let progress_at = supervisor.state.lock().tickets[0].last_progress_at;
        assert!(progress_at > 0, "a dispatch stamps progress");

        // Drain the launch the receive queued, so only the reaper's effects
        // remain to be asserted on.
        let mut state = supervisor.state.lock();
        state.queue = crate::engine::EffectQueue::new();
        drop(state);

        let reaped = supervisor.reap_stalled(progress_at + 301, Duration::from_secs(300), 2);
        assert_eq!(reaped, vec![id.clone()], "the quiet ticket is reaped");
        assert_eq!(
            effects(&supervisor),
            vec!["cancel", "launch"],
            "a stall is a stop and a re-dispatch"
        );

        let state = supervisor.state.lock();
        let ticket = &state.tickets[0];
        assert_eq!(ticket.attempts, 1, "the stall costs one attempt");
        assert!(!ticket.ended, "one stall does not end the ticket");
        assert_eq!(
            ticket.assignments.last().unwrap().state,
            AssignmentState::Interrupted,
            "the stopped turn is named as interrupted, not running"
        );
        assert!(
            ticket
                .assignments
                .last()
                .unwrap()
                .report
                .as_ref()
                .is_some_and(|r| { r.summary.contains("stalled") && r.summary.contains("301s") }),
            "the card states how long the worker was quiet"
        );
        assert!(
            !ticket.inputs.last().unwrap().read,
            "the relaunch has a prompt"
        );
        assert!(
            state.running.is_empty(),
            "the stalled worker releases its slot"
        );
    }

    #[test]
    fn a_ticket_that_keeps_producing_progress_is_never_reaped() {
        let (supervisor, id) = working("keep working");
        // A turn that produced output at `now`: not older than the timeout.
        supervisor.note_progress(&id);
        let last = supervisor.state.lock().tickets[0].last_progress_at;

        assert!(
            supervisor
                .reap_stalled(last + 300, Duration::from_secs(300), 2)
                .is_empty(),
            "a ticket inside the window is left alone"
        );
        assert!(
            supervisor
                .reap_stalled(last + 301, Duration::from_secs(300), 2)
                .contains(&id),
            "past the window the same ticket is reaped"
        );
    }

    #[test]
    fn worker_output_is_progress() {
        let (supervisor, id) = working("stream tools");
        let output: WorkerOutput = std::sync::Arc::new(parking_lot::Mutex::new(HashMap::new()));
        // The dispatch was in the past; a new line must move the stamp.
        {
            let mut state = supervisor.state.lock();
            state.tickets[0].last_progress_at = 1;
        }
        aish_supervisor_exec::record_output(&output, &id, "tool: bash");
        assert_eq!(supervisor.observe_output(&output), 1);
        assert!(
            supervisor.state.lock().tickets[0].last_progress_at > 1,
            "an output line is a sign of life"
        );
        // Observing the same lines again is not news.
        assert_eq!(supervisor.observe_output(&output), 0);
    }

    #[test]
    fn a_ticket_whose_block_ring_moves_is_never_reaped() {
        // The live failure: a worker inside one long tool call keeps rewriting
        // its transcript while the line ring stays put, and the watchdog used
        // to see that as silence — reaping a turn that was visibly working.
        let (supervisor, id) = working("grep the whole disk");
        let output: WorkerOutput = std::sync::Arc::new(parking_lot::Mutex::new(HashMap::new()));
        let blocks: WorkerBlocks = std::sync::Arc::new(parking_lot::Mutex::new(HashMap::new()));
        // One line, observed once: from here the line ring is frozen, exactly
        // like a worker whose next line is still being produced.
        aish_supervisor_exec::record_output(&output, &id, "worker: starting");
        assert_eq!(supervisor.observe_output(&output), 1);
        // A long time passed since that line, from the watchdog's point of view.
        {
            let mut state = supervisor.state.lock();
            state.tickets[0].last_progress_at = 1;
        }

        // Five ticks of tool activity, each preceded by a clock pushed 301
        // seconds into the past: without the block observation the very next
        // reap would end the turn. Only the block ring moves; the line ring
        // never does again.
        for step in 0..5 {
            {
                let mut state = supervisor.state.lock();
                state.tickets[0].last_progress_at = 1;
            }
            aish_core::record_block(
                &blocks,
                &id,
                OutputBlock {
                    kind: aish_core::BlockKind::ToolCall,
                    text: format!("bash: grep -r needle / # {step}"),
                    tool: "bash".to_string(),
                    ok: None,
                    at: 0,

                    ..Default::default()
                },
            );
            assert_eq!(
                supervisor.observe_output(&output),
                0,
                "the frozen line ring is not news"
            );
            assert_eq!(
                supervisor.observe_blocks(&blocks),
                1,
                "a new block is a sign of life"
            );
            let last = supervisor.state.lock().tickets[0].last_progress_at;
            assert!(last > 1, "the block ring moved the stall clock");
            assert!(
                supervisor
                    .reap_stalled(last + 300, Duration::from_secs(300), 2)
                    .is_empty(),
                "a worker producing blocks is inside the window"
            );
        }

        // A streaming delta rewrites the tail block instead of appending: the
        // second batch carries accumulated text, so the window length stays put
        // and only the text grows. That still counts as progress.
        aish_core::record_delta(&blocks, &id, aish_core::BlockKind::Text, true, "still ");
        assert_eq!(supervisor.observe_blocks(&blocks), 1);
        aish_core::record_delta(
            &blocks,
            &id,
            aish_core::BlockKind::Text,
            true,
            "still working through the matches",
        );
        assert_eq!(
            supervisor.observe_blocks(&blocks),
            1,
            "streamed text growth is progress even at a fixed window length"
        );
        assert_eq!(
            supervisor.observe_blocks(&blocks),
            0,
            "the same window twice is not news"
        );

        // A ring entry that belongs to no live ticket stamps nothing.
        aish_core::record_block(
            &blocks,
            "somebody-else",
            OutputBlock {
                kind: aish_core::BlockKind::Status,
                text: "not my ticket".to_string(),
                tool: String::new(),
                ok: None,
                at: 0,

                ..Default::default()
            },
        );
        assert_eq!(supervisor.observe_blocks(&blocks), 0);

        // Counterfactual: under the old watcher only `observe_output` ran, so
        // the clock would still sit at the last line and the ticket would be
        // reaped as silent despite everything above.
        {
            let mut state = supervisor.state.lock();
            state.tickets[0].last_progress_at = 1;
            state.queue = crate::engine::EffectQueue::new();
        }
        assert_eq!(
            supervisor.reap_stalled(302, Duration::from_secs(300), 2),
            vec![id.clone()],
            "without the block ring the ticket is reaped as silent"
        );

        // An ended ticket is skipped even when its window moves: a late block
        // from a cancelled worker must not resurrect the stall clock.
        {
            let mut state = supervisor.state.lock();
            state.tickets[0].ended = true;
            state.tickets[0].last_progress_at = 1;
        }
        aish_core::record_block(
            &blocks,
            &id,
            OutputBlock {
                kind: aish_core::BlockKind::Status,
                text: "late block from a cancelled turn".to_string(),
                tool: String::new(),
                ok: None,
                at: 0,

                ..Default::default()
            },
        );
        assert_eq!(supervisor.observe_blocks(&blocks), 0);
        assert_eq!(supervisor.state.lock().tickets[0].last_progress_at, 1);
    }

    #[test]
    fn a_ticket_whose_line_ring_moves_is_never_reaped() {
        // The inverse: a frozen block ring must not stop the line ring from
        // being a sign of life.
        let (supervisor, id) = working("stream tools");
        let output: WorkerOutput = std::sync::Arc::new(parking_lot::Mutex::new(HashMap::new()));
        let blocks: WorkerBlocks = std::sync::Arc::new(parking_lot::Mutex::new(HashMap::new()));
        aish_core::record_block(
            &blocks,
            &id,
            OutputBlock {
                kind: aish_core::BlockKind::Status,
                text: "dispatched".to_string(),
                tool: String::new(),
                ok: None,
                at: 0,

                ..Default::default()
            },
        );
        assert_eq!(supervisor.observe_blocks(&blocks), 1);
        // The dispatch was in the past; the next line must move the stamp.
        {
            let mut state = supervisor.state.lock();
            state.tickets[0].last_progress_at = 1;
        }
        aish_supervisor_exec::record_output(&output, &id, "tool: bash");
        assert_eq!(supervisor.observe_output(&output), 1);
        assert_eq!(
            supervisor.observe_blocks(&blocks),
            0,
            "the frozen block ring is not news"
        );
        let last = supervisor.state.lock().tickets[0].last_progress_at;
        assert!(last > 1, "a line is a sign of life even with no new block");
        assert!(
            supervisor
                .reap_stalled(last + 300, Duration::from_secs(300), 2)
                .is_empty(),
            "a ticket inside the window is left alone"
        );
        assert!(
            supervisor
                .reap_stalled(last + 301, Duration::from_secs(300), 2)
                .contains(&id),
            "past the window the same ticket is reaped"
        );
    }

    #[test]
    fn a_ticket_failed_by_the_watchdog_keeps_no_session_row() {
        // A stall that exhausts the retry budget ends the ticket, and an ended
        // ticket has no turns left: its session row must go, and the cancelled
        // worker's last tool event must not bring it back.
        let (supervisor, id) = working("never finishes");
        let table = crate::session::new_table();
        supervisor.set_sessions(std::sync::Arc::clone(&table));
        let turn = supervisor.turn_token(&id);
        turn.edit("never finishes", |row| {
            row.state = crate::session::SessionState::Running
        });
        assert_eq!(supervisor.session_rows().len(), 1);

        let clock = supervisor.state.lock().tickets[0].last_progress_at;
        // Zero attempts of budget: the first stall is already terminal.
        assert_eq!(
            supervisor.reap_stalled(clock + 301, Duration::from_secs(300), 0),
            vec![id.clone()]
        );
        assert!(supervisor.state.lock().tickets[0].ended);
        assert!(
            supervisor.session_rows().is_empty(),
            "a ticket the watchdog ended keeps no session row"
        );

        turn.edit("", |row| {
            row.state = crate::session::SessionState::Running;
            row.record_tool("bash", "make", None, 2);
        });
        assert!(
            supervisor.session_rows().is_empty(),
            "a late event from the stalled worker must not resurrect it"
        );
    }

    #[test]
    fn a_queued_ticket_is_never_reaped() {
        let supervisor = Supervisor::new();
        supervisor.receive(&ask("wait for a slot", "th-queued"));
        let id = supervisor.view().rows()[0].id.clone();
        {
            let mut state = supervisor.state.lock();
            state.tickets[0].last_progress_at = 1;
        }
        assert!(
            !supervisor
                .reap_stalled(10_000, Duration::from_secs(1), 2)
                .contains(&id),
            "a ticket waiting for a slot has no worker to lose"
        );
    }

    #[test]
    fn a_ticket_past_max_attempts_is_failed_with_the_stall_named() {
        let (supervisor, id) = working("never finishes");
        let mut clock = supervisor.state.lock().tickets[0].last_progress_at;
        let attempts = 2u8;
        // Each cycle: the ticket goes quiet, the reaper stops it, and the
        // launch it queued is dispatched again (as a pass would).
        for _ in 0..attempts {
            clock += 301;
            assert_eq!(
                supervisor.reap_stalled(clock, Duration::from_secs(300), attempts),
                vec![id.clone()]
            );
            assert!(!supervisor.state.lock().tickets[0].ended);
            assert!(supervisor.assignment_started(&id, false));
        }
        clock += 301;
        assert_eq!(
            supervisor.reap_stalled(clock, Duration::from_secs(300), attempts),
            vec![id.clone()],
            "the last stall is still reported"
        );

        let state = supervisor.state.lock();
        let ticket = &state.tickets[0];
        assert!(ticket.ended, "past the attempt budget the ticket ends");
        assert_eq!(ticket.attempts, attempts + 1);
        let report = ticket.latest_report().expect("a failed report is recorded");
        assert_eq!(report.state, ReportState::Failed);
        assert!(
            report.summary.contains("stalled") && report.summary.contains("failed"),
            "the summary names the stall: {}",
            report.summary
        );
        assert!(state.running.is_empty());
        drop(state);

        // The board's own account: a person watching the spinner stop reads
        // the reason in CHAT instead of opening the hub's detail overlay.
        let notices = supervisor.notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].ticket, id);
        assert!(
            notices[0]
                .text
                .starts_with("✗ never finishes 失败：stalled:"),
            "{}",
            notices[0].text
        );
    }

    #[test]
    fn reaping_is_disabled_by_a_zero_timeout() {
        let (supervisor, _id) = working("long task");
        assert!(supervisor
            .reap_stalled(u64::MAX, Duration::ZERO, 2)
            .is_empty());
    }

    /// `max_attempts: 255` must still terminate.
    ///
    /// The count is a `u8`, so a naive `attempts.saturating_add(1) >
    /// max_attempts` is false at the saturated value and the ticket would be
    /// re-dispatched on every pass forever — the "spinner that never stops" the
    /// watchdog exists to prevent, reachable from a legal config line.
    #[test]
    fn a_u8_max_attempt_budget_still_ends_the_ticket() {
        let (supervisor, id) = working("never finishes");
        let mut clock = supervisor.state.lock().tickets[0].last_progress_at;
        {
            // Jump to the last attempt the budget allows.
            let mut state = supervisor.state.lock();
            state.tickets[0].attempts = u8::MAX - 1;
            state.queue = crate::engine::EffectQueue::new();
        }
        clock += 301;
        assert_eq!(
            supervisor.reap_stalled(clock, Duration::from_secs(300), u8::MAX),
            vec![id.clone()],
            "the last stall inside the budget is still reported"
        );
        assert!(
            !supervisor.state.lock().tickets[0].ended,
            "one attempt of budget is left"
        );
        // The relaunch a reaper queues is dispatched by the next pass.
        assert!(supervisor.assignment_started(&id, false), "relaunched");

        clock += 301;
        supervisor.reap_stalled(clock, Duration::from_secs(300), u8::MAX);
        let state = supervisor.state.lock();
        assert!(
            state.tickets[0].ended,
            "the budget runs out at the u8 ceiling instead of looping forever"
        );
        assert_eq!(state.tickets[0].attempts, u8::MAX);
        assert!(state.running.is_empty());
    }
}
