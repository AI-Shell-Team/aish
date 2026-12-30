use std::sync::Arc;

use super::{bounded_summary, DetachedExecutor};
use crate::approval_gate::ApprovalGate;
use crate::output::{
    first_line_of, looks_like_unescaped_tool_call, record_output, truncate_for_report,
};
use crate::process_worker;

impl DetachedExecutor {
    /// Run one ticket as an independent `aish --exec` child process.
    ///
    /// The child owns its model turn, its tools and its life; this side owns the
    /// approval policy ([`ApprovalGate`]) and the session row. A child that
    /// cannot even start is an `Err` so the ladder moves on, which is what makes
    /// a machine without a spawnable binary still able to work.
    pub(super) fn run_process_worker(
        &self,
        ticket_id: &str,
        prompt: &str,
        dir: Option<&std::path::Path>,
        work_dir: Option<&std::path::Path>,
        cancel: &aish_supervisor::runtime::CancelToken,
        turn: &aish_supervisor::session::TurnToken,
    ) -> Result<aish_supervisor::Delivery, String> {
        let (Some(program), Some(dir)) = (self.exec_program.as_deref(), dir) else {
            return Err("aish --exec is unavailable on this machine".to_string());
        };
        let gate = Arc::new(ApprovalGate::new(
            turn.clone(),
            self.approvals.clone(),
            self.autonomy,
            self.judge.clone(),
            self.mandate(ticket_id),
        ));
        // The SESSIONS row exists before the child connects, so the board shows
        // a session from the first frame rather than after the handshake. The
        // rung, not the loop, is what runs it, so the row says so.
        turn.edit(first_line_of(prompt), |row| {
            row.state = aish_supervisor::session::SessionState::Running;
            row.worker = aish_supervisor::Agent::AishExec.label().to_string();
            row.tools.clear();
            row.set_approval(None);
        });
        // Registration runs before the child can block: a stop that lands in the
        // spawn window must still reach the process.
        let on_spawn: Option<process_worker::OnSpawn> =
            self.supervisor_runtime.as_ref().map(|runtime| {
                let runtime = Arc::clone(runtime);
                let ticket = ticket_id.to_string();
                Arc::new(
                    move |control: Arc<dyn aish_supervisor::runtime::WorkerControl>| {
                        runtime.set_control(&ticket, control);
                    },
                ) as process_worker::OnSpawn
            });
        let outcome = process_worker::run_process_turn(process_worker::ProcessTurn {
            program,
            ticket: turn.ticket(),
            prompt,
            dir,
            work_dir,
            max_turns: self.max_turns,
            gate,
            token: turn.clone(),
            output: Arc::clone(&self.output),
            blocks: Some(Arc::clone(&self.blocks)),
            cancel,
            on_spawn,
            // The worker's follow-up mode is the supervisor's decision, not the
            // executor's: it is the side that owns the board a person reads. The
            // opt-in is an environment variable rather than a config field so a
            // machine can turn it on for a session without editing the profile,
            // and so a wrong guess costs a turn rather than a stuck worker slot.
            converse: std::env::var(process_worker::CONVERSE_ENV).is_ok_and(|value| value == "1"),
        })?;
        if outcome.cancelled || cancel.is_cancelled() {
            return Err("stopped by the person".to_string());
        }
        if let Some(question) = outcome.question {
            // A question is not a result: the worker needs a person, and
            // reporting `Ready` would hand the ticket back as finished work
            // nobody reviewed. The answer starts a fresh episode.
            turn.edit("", |row| {
                row.state = aish_supervisor::session::SessionState::Waiting;
            });
            self.end_episode(ticket_id);
            return Ok(aish_supervisor::Delivery {
                report: aish_supervisor::domain::Report {
                    state: aish_supervisor::domain::ReportState::Waiting,
                    summary: question.clone(),
                    question: Some(question),
                    reviewed: false,
                },
                worker: aish_supervisor::Agent::AishExec.label().to_string(),
                relay: None,
                result_body: None,
                conversing: false,
                direct_command: false,
            });
        }
        if let Some(failure) = outcome.failure {
            return Err(failure);
        }
        if let Some(reason) = outcome.incomplete {
            // The budget ran out with the work unfinished. That is not a
            // `Ready` (the ticket would be handed back as finished work), not a
            // `Failed` (the worker did not fail — it simply ran out of turns),
            // and not `Waiting` (nobody was asked anything). `Blocked` is the
            // one report that says "this needs a person to carry it on", which
            // is exactly what a resume with a bigger instruction is.
            let body = outcome.text;
            let row = turn.row();
            let acceptance = self
                .mandate(ticket_id)
                .map(|mandate| mandate.acceptance.clone())
                .unwrap_or_default();
            let card = aish_supervisor::card::card_for_turn(row.as_ref(), &body, None)
                .with_acceptance(&acceptance);
            let result_body = if body.trim().is_empty() {
                None
            } else {
                Some(card.body.clone())
            };
            self.end_episode(ticket_id);
            turn.edit("", |row| {
                row.state = aish_supervisor::session::SessionState::Idle;
            });
            record_output(&self.output, ticket_id, &reason);
            return Ok(aish_supervisor::Delivery {
                report: aish_supervisor::domain::Report {
                    state: aish_supervisor::domain::ReportState::Blocked,
                    summary: reason,
                    question: None,
                    reviewed: false,
                },
                worker: aish_supervisor::Agent::AishExec.label().to_string(),
                relay: None,
                result_body,
                conversing: false,
                direct_command: false,
            });
        }
        if outcome.text.trim().is_empty() {
            return Err("aish --exec ended without an answer".to_string());
        }
        if looks_like_unescaped_tool_call(&outcome.text) {
            return Err(format!(
                "the worker returned an unexecuted tool call instead of running it: {}",
                truncate_for_report(&outcome.text)
            ));
        }
        record_output(&self.output, ticket_id, &outcome.text);
        // A worker that is still listening is not a finished ticket. Reporting
        // `Ready` here would put the board into "accept this work" for a
        // conversation that is still going, and `end_episode` would release the
        // runtime slot that keeps the worker alive — the two together are what
        // made the hub's dialog a transcript instead of a conversation.
        if let Some(conversation) = outcome.conversation.clone() {
            self.keep_conversation(ticket_id, turn, conversation);
            return Ok(aish_supervisor::Delivery {
                report: aish_supervisor::domain::Report {
                    // Not `Ready`: nothing is waiting for review. `Waiting` is
                    // the state whose question is `None`, which reads as "a
                    // person is in this loop" without promising an acceptance.
                    state: aish_supervisor::domain::ReportState::Waiting,
                    summary: outcome.text.clone(),
                    question: None,
                    reviewed: false,
                },
                worker: aish_supervisor::Agent::AishExec.label().to_string(),
                relay: None,
                result_body: None,
                conversing: true,
                direct_command: false,
            });
        }
        let row = turn.row();
        let card = aish_supervisor::card::card_for_turn(row.as_ref(), &outcome.text, None);
        // Relay: a window this close to full hands its work to a successor
        // instead of dying with the context. The report says `Waiting` because
        // the task is not finished — a person reviewing it as complete would
        // stop looking.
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
                        worker: aish_supervisor::Agent::AishExec.label().to_string(),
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
                turn.edit("", |row| {
                    row.state = aish_supervisor::session::SessionState::Idle;
                });
                let summary = format!(
                    "context {}% — handed off: {}",
                    row.ctx_percent,
                    card.one_line()
                );
                self.end_episode(ticket_id);
                return Ok(aish_supervisor::Delivery::relayed(
                    aish_supervisor::domain::Report {
                        state: aish_supervisor::domain::ReportState::Waiting,
                        summary,
                        question: None,
                        reviewed: false,
                    },
                    aish_supervisor::Agent::AishExec.label(),
                    handoff,
                ));
            }
        }
        self.end_episode(ticket_id);
        Ok(aish_supervisor::Delivery {
            report: aish_supervisor::domain::Report {
                state: aish_supervisor::domain::ReportState::Ready,
                summary: bounded_summary(&card),
                question: None,
                reviewed: false,
            },
            worker: aish_supervisor::Agent::AishExec.label().to_string(),
            relay: None,
            result_body: Some(outcome.text),
            conversing: false,
            direct_command: false,
        })
    }

    /// Ask an independent verification turn whether `claim` is true of `dir`.
    ///
    /// This is the supervisor's other job. An external agent answers in prose,
    /// and prose cannot be told apart from an accurate report by reading it, so
    /// the claim is checked against the directory by a turn that cannot change
    /// anything. It gets read-only file tools plus `run_check`, which accepts
    /// only one recognized test command or read-only git command: a checker
    /// that could write would repair the gap it found, and a repaired gap is no
    /// longer evidence that the worker did the work.
    ///
    /// No directory means nothing to check against, which is reported as
    /// unconfirmed rather than assumed true.
    ///
    /// The check is a model turn like any other, so it takes the turn's stop
    /// token: a person who stops the ticket while the checker is running must
    /// not wait for the checker, and its verdict is meaningless afterwards.
    pub(super) fn check(
        &self,
        ticket_id: &str,
        claim: &str,
        dir: Option<&std::path::Path>,
        cancel: &aish_supervisor::runtime::CancelToken,
    ) -> aish_supervisor::Verdict {
        let Some(dir) = dir else {
            return aish_supervisor::Verdict::Unreadable("no ticket directory".to_string());
        };
        let tools = Arc::clone(&self.check_tools);
        let prompt = aish_supervisor::verify::prompt(claim, dir);
        let config = aish_llm::SpawnConfig {
            max_turns: 8,
            system_message: Some(String::new()),
            prompt_context: aish_llm::PromptContext::MainChat,
            context_messages: Vec::new(),
            // A check is a yes/no verdict with no session row to paint.
            stream: false,
        };
        let supervisor_cancel = cancel.clone();
        let outcome = self.runtime.block_on(async {
            aish_llm::spawn(&self.base, &prompt, config, |sub| {
                let session_cancel = sub.cancellation_token_arc();
                if supervisor_cancel.is_cancelled() {
                    session_cancel.cancel();
                } else {
                    let session_cancel = std::sync::Arc::clone(&session_cancel);
                    supervisor_cancel
                        .on_cancel(std::sync::Arc::new(move || session_cancel.cancel()));
                }
                for tool in tools.iter() {
                    let registered = tool
                        .for_sub_session(sub)
                        .unwrap_or_else(|| Arc::clone(tool));
                    sub.register_shared_tool(registered);
                }
            })
            .await
        });
        let _ = ticket_id;
        aish_supervisor::parse_verdict(&outcome.text)
    }
}
