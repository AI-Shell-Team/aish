use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;

use super::dispatch::Dispatch;
use super::{bounded_summary, DetachedExecutor};
use crate::approvals::install_approval_callback;
use crate::events::{track_session_event, worker_event_line};
use crate::output::{
    first_line_of, looks_like_unescaped_tool_call, needs_own_pty, record_output, sanitize_ticket,
    truncate_for_report,
};
use crate::session::{LivePersonSays, SessionGuard};

impl aish_supervisor::Executor for DetachedExecutor {
    /// Record the mandate a ticket's turn runs under.
    ///
    /// The runtime calls this before a turn starts. The judge needs it to answer
    /// "is this action part of the task"; the executor itself only ever sees the
    /// turn, so the ticket's own text has to be handed in.
    fn set_mandate(&self, ticket_id: &str, scope: String, acceptance: Vec<String>) {
        self.mandates.lock().insert(
            ticket_id.to_string(),
            aish_supervisor::judge::MandateText { scope, acceptance },
        );
    }

    fn set_workdir(&self, ticket_id: &str, workdir: Option<PathBuf>) {
        match workdir {
            Some(path) if path.is_dir() => {
                self.workdirs.lock().insert(ticket_id.to_string(), path);
            }
            Some(_) => {}
            None => {
                self.workdirs.lock().remove(ticket_id);
            }
        }
    }

    fn run(
        &self,
        ticket_id: &str,
        prompt: &str,
        cancel: &aish_supervisor::runtime::CancelToken,
    ) -> Result<aish_supervisor::Delivery, String> {
        use aish_llm::PromptContext;

        // Seed the window with what the ticket is about, then record how the
        // turn ended. `spawn` exposes no per-token events, so the window
        // updates per turn rather than per token.
        record_output(
            &self.output,
            ticket_id,
            &format!("[worker] start: {}", first_line_of(prompt)),
        );

        // The runtime pushes the ticket's authoritative project directory via
        // `set_workdir`; the accumulated prompt can still mention an older one.
        // Prefer the stored directory and parse the prompt only as a fallback.
        let stored = self
            .workdirs
            .lock()
            .get(ticket_id)
            .cloned()
            .filter(|path| path.is_dir());
        let work_dir = stored.or_else(|| {
            let parsed =
                aish_supervisor::working_directory_from_text(prompt).filter(|path| path.is_dir());
            if let Some(path) = &parsed {
                self.workdirs
                    .lock()
                    .insert(ticket_id.to_string(), path.clone());
            }
            parsed
        });

        // The ticket's directory, created before anything runs: both the
        // worker and the check that inspects the worker need it, and a check on
        // a directory that does not exist yet would refute everything.
        let dir = match self.work_root.as_ref() {
            Some(root) => {
                let dir = root.join(sanitize_ticket(ticket_id));
                let _ = std::fs::create_dir_all(&dir);
                Some(dir)
            }
            None => None,
        };

        // The supervisor dispatches; it does not do the work. Which worker
        // gets this ticket is decided here, from the ticket text and what the
        // ticket has already tried.
        //
        // The history survives only while a turn keeps failing: it is what
        // makes escalation move down the ladder instead of retrying the worker
        // that just refused. A turn that ends in a report — `Ready`, or
        // `Waiting` for an answer — ended the episode, so the history is
        // cleared on the way out. Carrying it past a success sent the turn that
        // follows an answer straight past the built-in loop into an external
        // agent that was never the right choice for it (observed: the answer
        // alone, "main", was dispatched to `omp`).
        let attempted = self
            .attempted
            .lock()
            .get(ticket_id)
            .cloned()
            .unwrap_or_default();
        // One token per turn, opened before the ladder runs: every rung that can
        // publish a session row (a child process, the in-process loop) writes
        // through it, so "may this turn write SESSIONS" is answered once for the
        // whole turn instead of per rung.
        let turn = aish_supervisor::session::turn(&self.generations, &self.sessions, ticket_id);
        match self.dispatch(
            ticket_id,
            prompt,
            dir.as_deref(),
            work_dir.as_deref(),
            &attempted,
            cancel,
            &turn,
        ) {
            Dispatch::Delivered(delivery) => return Ok(delivery),
            Dispatch::GiveUp(reason) => {
                record_output(&self.output, ticket_id, &reason);
                return Err(reason);
            }
            Dispatch::BuiltIn => {}
        }

        // State the directory in the prompt: a session has no working
        // directory of its own, the shell tool does. Prefer the ticket's named
        // project directory over the scratch tree, matching the process rung.
        let execution_dir = work_dir.as_deref().or(dir.as_deref());
        let full_prompt = match execution_dir {
            Some(dir) => format!("Work in this directory only: {}\n\n{prompt}", dir.display()),
            None => prompt.to_string(),
        };

        // `spawn` is the supported path: it builds the sub-session, installs
        // the tool set the parent allows, wires the cancellation cascade and
        // the event proxy. Driving `run_tool_loop_until_done` directly skipped
        // that setup, and the model answered with raw tool-call text instead of
        // executing anything.
        let config = aish_llm::SpawnConfig {
            // One budget for every worker rung: the `aish --exec` child, this
            // in-process loop and the CLI's `--exec` default all read
            // `supervisor.max_turns` (see [`worker_turns_from_config`]), so a
            // ticket gets the same number of model turns whichever rung runs
            // it.
            max_turns: self.max_turns,
            // A `None` system message leaves the worker without the tool
            // appendix, and the model then answers with tool-call *text*
            // instead of calling anything. The contract every dispatched
            // ticket runs under comes first, then the person's standing rules:
            // the memory block used to be the whole system prompt, so an empty
            // store left the worker with none and it behaved like a chat
            // partner. The `aish --exec` rung builds the same prompt from the
            // same constant, so a ticket reads identically whichever rung runs
            // it.
            system_message: Some(aish_supervisor::card::worker_system_message(
                &self.worker_memory_block(),
            )),
            prompt_context: PromptContext::MainChat,
            context_messages: Vec::new(),
            // The panel renders this turn as it happens: reasoning, prose and
            // tool cards arrive while the model works instead of after the
            // call returns. `run_tool_loop_until_done` falls back to one
            // non-streaming request if the stream dies, so this only changes
            // what the person sees.
            stream: true,
        };
        let tools = Arc::clone(&self.tools);
        // The question box is per turn: a worker that asks is waiting for one
        // answer, and a question left over from an earlier turn would be
        // reported as if this turn had asked it.
        let questions = self.open_questions(ticket_id);
        let worker_pty = self.worker_pty(execution_dir);
        // Recorded before the turn so a failure can escalate next time.
        self.attempted
            .lock()
            .entry(ticket_id.to_string())
            .or_default()
            .push(aish_supervisor::Agent::Aish);
        let output = Arc::clone(&self.output);
        let blocks = Arc::clone(&self.blocks);
        let approvals = self.approvals.clone();
        let autonomy = self.autonomy;
        let judge = self.judge.clone();
        let mandate = self.mandate(ticket_id);
        let window = self.base.context_window_tokens();
        // A worker turn is the unit the board's SESSIONS column shows, so its
        // row is opened here and closed by the guard however the turn ends:
        // `Running` while the model works, then whatever the ending says it is.
        let mut guard = SessionGuard::start(turn.clone(), first_line_of(prompt));
        let outcome = self.runtime.block_on(async {
            aish_llm::spawn(&self.base, &full_prompt, config, |sub| {
                // Bridge the supervisor's stop into the sub-session: the model
                // stream, the bash tool and the Python tool all watch this
                // token, so one signal stops everything the turn is doing.
                //
                // A listener, not a 100 ms poll: the poll left a stopped ticket
                // working for up to a tenth of a second after the board already
                // said it was idle, and the same shape (poll-only cooperative
                // cancellation) is what made "stop" a label everywhere else. The
                // listener runs on the stop's own thread, so the session is
                // cancelled *before* the person's key press returns.
                let session_cancel = sub.cancellation_token_arc();
                if cancel.is_cancelled() {
                    session_cancel.cancel();
                } else {
                    let session_cancel = std::sync::Arc::clone(&session_cancel);
                    cancel.on_cancel(std::sync::Arc::new(move || session_cancel.cancel()));
                }
                // Tool approval: a background worker has no terminal, so the
                // preflight's confirmation lands here. The risk policy answers
                // what it can; the rest is a person's question, and the worker
                // waits for it to be answered.
                install_approval_callback(
                    sub,
                    turn.clone(),
                    approvals.clone(),
                    autonomy,
                    judge.clone(),
                    mandate.clone(),
                );
                // Stream the turn into the ticket's window: reasoning lines,
                // tool starts and ends. Without this the OUTPUT pane froze
                // for the whole turn (the redesign's first root cause).
                // The callback replaces whatever the parent session had —
                // a worker must never write into the main chat's renderer
                // (root cause 2).
                let output = Arc::clone(&output);
                let ticket = turn.ticket().to_string();
                let events = turn.clone();
                // The structured transcript shares the batching policy with the
                // child-process worker (`crate::blocks`), so a turn reads the
                // same whichever rung ran it; the line ring above stays for the
                // HUD and the log.
                let blocks = Arc::clone(&blocks);
                let stream = Arc::new(Mutex::new(crate::blocks::BlockStream::new()));
                sub.set_event_callback(Arc::new(move |event| {
                    if let Some(line) = worker_event_line(&event) {
                        record_output(&output, &ticket, &line);
                    }
                    {
                        let actions = {
                            let mut stream = stream.lock();
                            crate::blocks::apply_event(
                                &mut stream,
                                &event,
                                std::time::Instant::now(),
                            )
                        };
                        for action in actions {
                            match action {
                                crate::blocks::BlockAction::Delta(payload) => {
                                    aish_core::record_delta(
                                        &blocks,
                                        &ticket,
                                        payload.kind,
                                        payload.replace,
                                        &payload.text,
                                    );
                                }
                                crate::blocks::BlockAction::Block(block) => {
                                    aish_core::record_block(&blocks, &ticket, block);
                                }
                            }
                        }
                    }
                    track_session_event(&events, &event, window);
                    None
                }));
                for tool in tools.iter() {
                    let registered = match (
                        &worker_pty,
                        needs_own_pty(tool.name(), worker_pty.is_some()),
                    ) {
                        (Some(slot), true) => {
                            let mut fresh = aish_tools::bash::BashTool::new();
                            fresh.set_pty_slot(Arc::clone(slot));
                            std::sync::Arc::new(fresh) as std::sync::Arc<dyn aish_llm::Tool>
                        }
                        _ => tool
                            .for_sub_session(sub)
                            .unwrap_or_else(|| Arc::clone(tool)),
                    };
                    sub.register_shared_tool(registered);
                }
                // A worker's only way to reach the person: record the question
                // in this turn's slot, from where the report carries it.
                sub.register_shared_tool(Arc::new(
                    aish_tools::ask_supervisor::AskSupervisorTool::new(questions.clone()),
                ));
                // A person's correction that arrives while this turn runs
                // reaches the model at the next step instead of waiting for a
                // turn that may run for minutes. Pulled, not pushed: taking an
                // input marks it read, so a turn that ends before its next step
                // leaves it unread for the next dispatch instead of dropping it.
                if let Some(runtime) = &self.supervisor_runtime {
                    sub.set_step_notice_source(Arc::new(LivePersonSays {
                        supervisor: Arc::clone(runtime.supervisor()),
                        ticket: ticket_id.to_string(),
                    }));
                }
            })
            .await
        });
        // A model that emits its tool call as text (`<bash>...</bash>`) did not
        // execute anything. Reporting that as `ready` would tell the person the
        // work is done when it never ran, so it is a failure the operator can
        // retry.
        //
        // The turn text is the only output `spawn` yields, so it is recorded
        // here before validation: a rejection below still leaves what the
        // worker actually said in the window.
        if cancel.is_cancelled() {
            record_output(&self.output, ticket_id, "[stopped by the person]");
            self.close_questions(ticket_id);
            return Err("stopped by the person".to_string());
        }
        record_output(&self.output, ticket_id, &outcome.text);
        // A question is not a result: the turn stopped because the worker
        // needs a person, and reporting `Ready` would hand the ticket back as
        // finished work nobody reviewed.
        if let Some(question) = questions.take() {
            self.close_questions(ticket_id);
            guard.mark(aish_supervisor::session::SessionState::Waiting);
            record_output(&self.output, ticket_id, &format!("[question] {question}"));
            // The answer starts a fresh episode: it is a reply to this turn,
            // not a retry of a worker that failed.
            self.end_episode(ticket_id);
            return Ok(aish_supervisor::Delivery::built_in(
                aish_supervisor::domain::Report {
                    state: aish_supervisor::domain::ReportState::Waiting,
                    summary: question.clone(),
                    question: Some(question),
                    reviewed: false,
                },
            ));
        }
        self.close_questions(ticket_id);
        // The loop ran out of its turn budget while the work was still going.
        // Its text is a progress line, and the check below would otherwise hand
        // it back as `Ready` — a person reading a half-done ticket as finished
        // work. One budget, one meaning, whichever rung ran the turn.
        if outcome.status == aish_llm::LoopStatus::Incomplete {
            let reason = aish_llm::incomplete_summary(self.max_turns, &outcome.text);
            // Keep the closing report as the card body. The summary is only
            // one bounded line for the board row; the reviewer and the person
            // need the worker's own result card, paths and caveats.
            let body = aish_llm::incomplete_body(&outcome.text);
            let row = turn.row();
            let acceptance = self
                .mandate(ticket_id)
                .map(|mandate| mandate.acceptance.clone())
                .unwrap_or_default();
            let card = aish_supervisor::card::card_for_turn(row.as_ref(), body, None)
                .with_acceptance(&acceptance);
            let result_body = if body.is_empty() {
                None
            } else {
                Some(card.body.clone())
            };
            record_output(&self.output, ticket_id, &reason);
            guard.mark(aish_supervisor::session::SessionState::Idle);
            self.end_episode(ticket_id);
            return Ok(aish_supervisor::Delivery {
                report: aish_supervisor::domain::Report {
                    state: aish_supervisor::domain::ReportState::Blocked,
                    summary: reason,
                    question: None,
                    reviewed: false,
                },
                worker: "aish".to_string(),
                relay: None,
                result_body,
                conversing: false,
                direct_command: false,
            });
        }
        if looks_like_unescaped_tool_call(&outcome.text) {
            let reason = format!(
                "the worker returned an unexecuted tool call instead of running it: {}",
                truncate_for_report(&outcome.text)
            );
            record_output(&self.output, ticket_id, &reason);
            return Err(reason);
        }
        if outcome.text.trim().is_empty() {
            let reason = format!(
                "worker ended with {:?} (category {:?})",
                outcome.status, outcome.error_category
            );
            record_output(&self.output, ticket_id, &reason);
            return Err(reason);
        }
        // A turn that produced a result ended the episode as well, so the next
        // input to this ticket starts from the built-in loop again.
        self.end_episode(ticket_id);

        // The result card is what the board keeps from this turn: three bounded
        // sections instead of a transcript (the card has sections). It is
        // built before the report is returned so the session row and the
        // ticket's one-line detail describe the same result.
        //
        // Read through the token: a turn whose ticket was stopped meanwhile must
        // not build its card from the row of whatever replaced it.
        let row = turn.row();
        let acceptance = self
            .mandate(ticket_id)
            .map(|mandate| mandate.acceptance.clone())
            .unwrap_or_default();
        let card = aish_supervisor::card::card_for_turn(row.as_ref(), &outcome.text, None)
            .with_acceptance(&acceptance);

        // Relay: a window this close to full has one tool result left before
        // compaction, so the work hands over at a clean boundary instead. The
        // report says `Waiting` rather than `Ready` because the task is not
        // finished — a person reviewing it as complete would stop looking.
        if let Some(row) = row.as_ref() {
            if aish_supervisor::card::relay_due(row.ctx_percent) {
                if row.relays >= aish_supervisor::card::MAX_RELAYS_PER_TICKET {
                    let reason = format!(
                        "context still at {}% after {} handoffs; the task does not fit one window",
                        row.ctx_percent, row.relays
                    );
                    record_output(&self.output, ticket_id, &reason);
                    return Ok(aish_supervisor::Delivery {
                        report: aish_supervisor::domain::Report {
                            state: aish_supervisor::domain::ReportState::Blocked,
                            summary: reason,
                            question: None,
                            reviewed: false,
                        },
                        worker: "aish".to_string(),
                        relay: None,
                        result_body: None,
                        conversing: false,
                        direct_command: false,
                    });
                }
                let handoff = aish_supervisor::card::handoff_for(row, &outcome.text);
                record_output(
                    &self.output,
                    ticket_id,
                    &format!(
                        "[handoff] context {}%, relaying to a fresh session",
                        row.ctx_percent
                    ),
                );
                guard.mark(aish_supervisor::session::SessionState::Idle);
                let summary = format!(
                    "context {}% — handed off: {}",
                    row.ctx_percent,
                    card.one_line()
                );
                return Ok(aish_supervisor::Delivery::relayed(
                    aish_supervisor::domain::Report {
                        state: aish_supervisor::domain::ReportState::Waiting,
                        summary,
                        question: None,
                        reviewed: false,
                    },
                    "aish",
                    handoff,
                ));
            }
        }

        // No review turn here on purpose: the built-in loop's tools ran in
        // this process, so its transcript *is* the record. Re-checking it with
        // the same model would prove nothing and would double every ticket's
        // cost. `verify::trust` encodes the same rule, and the external-agent
        // branch above is where a claim actually needs checking.
        //
        // The summary is bounded: a ticket's `detail` is one row, and an
        // unbounded answer would push every other ticket off the board.
        Ok(aish_supervisor::Delivery::built_in(
            aish_supervisor::domain::Report {
                state: aish_supervisor::domain::ReportState::Ready,
                summary: bounded_summary(&card),
                question: None,
                reviewed: false,
            },
        ))
    }
}
