use super::{bounded_summary, DetachedExecutor};
use crate::output::{escalates_on_check, first_line_of, record_output};
use crate::process_worker;

/// What the ladder decided for one turn.
pub(super) enum Dispatch {
    /// A worker process or an external agent produced a delivery.
    Delivered(aish_supervisor::Delivery),
    /// Nothing can run it; the ticket must reach a person.
    GiveUp(String),
    /// Run the in-process loop.
    BuiltIn,
}

impl DetachedExecutor {
    /// Walk the worker ladder for one turn.
    ///
    /// The order is the module's contract: the default worker is a separate
    /// `aish --exec` process, external coding agents are a user's escalation
    /// only when installed (and only for hard tickets or after a failure), and
    /// the in-process loop is the last resort that shares the supervisor's fate.
    ///
    /// Every rung that runs is recorded before it starts, so a crash mid-turn
    /// still leaves the escalation history that stops the next attempt from
    /// repeating it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch(
        &self,
        ticket_id: &str,
        prompt: &str,
        dir: Option<&std::path::Path>,
        work_dir: Option<&std::path::Path>,
        attempted: &[aish_supervisor::Agent],
        cancel: &aish_supervisor::runtime::CancelToken,
        turn: &aish_supervisor::session::TurnToken,
    ) -> Dispatch {
        let self_exec = process_worker::process_worker_available(
            self.exec_program.as_deref(),
            self.work_root.as_deref(),
        );
        let mut tried = attempted.to_vec();
        // The raw probe result, not a pre-filtered projection: the selector
        // applies readiness and consent itself, and it can only distinguish
        // "not installed" from "installed but refused its probe" when it sees
        // both. Passing `usable()` here made a named agent that answered badly
        // read as missing, which is the opposite of what the person must fix.
        let installed = self.agents.installed().to_vec();
        let (plan, mut why) = aish_supervisor::plan_consenting_explained(
            prompt,
            attempted,
            &installed,
            self_exec,
            self.agents.consent(),
        );
        // The decision is stated before it is acted on: a ticket that leaves
        // the shell must say which rung took it and why, in the ticket's own
        // window. Without this the board showed a worker name with no account
        // of the choice, and a substitution (a named agent that could not run)
        // looked like a silent success.
        //
        // One line per rung rather than one up front: the reason is updated by
        // escalation, so the line printed for the rung that actually ran is the
        // one that explains it.
        let mut current = match plan {
            aish_supervisor::Plan::BuiltIn => {
                self.note_dispatch(ticket_id, aish_supervisor::Agent::Aish, &why);
                return Dispatch::BuiltIn;
            }
            aish_supervisor::Plan::GiveUp(reason) => return Dispatch::GiveUp(reason),
            aish_supervisor::Plan::External(agent) => Some(agent),
        };
        let mut failures = Vec::new();
        let mut review_failure: Option<String> = None;
        while let Some(agent) = current {
            if cancel.is_cancelled() {
                failures.push("stopped by the person".to_string());
                break;
            }
            tried.push(agent);
            self.attempted
                .lock()
                .insert(ticket_id.to_string(), tried.clone());
            self.note_dispatch(ticket_id, agent, &why);
            if agent == aish_supervisor::Agent::AishExec {
                match self.run_process_worker(ticket_id, prompt, dir, work_dir, cancel, turn) {
                    Ok(delivery) => {
                        self.end_episode(ticket_id);
                        return Dispatch::Delivered(delivery);
                    }
                    Err(reason) => {
                        // A stopped child is not a failed one: escalating would
                        // start the next rung on a ticket the person just
                        // closed, which is how a stop looked like a no-op with
                        // work still running.
                        if cancel.is_cancelled() {
                            record_output(&self.output, ticket_id, "[stopped by the person]");
                            return Dispatch::GiveUp(reason);
                        }
                        failures.push(reason);
                        match aish_supervisor::escalate_consenting(
                            agent,
                            &tried,
                            &installed,
                            self.agents.consent(),
                        ) {
                            Some(choice) => {
                                why = choice.reason;
                                current = Some(choice.agent);
                            }
                            None => current = None,
                        }
                        continue;
                    }
                }
            }
            if agent == aish_supervisor::Agent::Aish {
                // The in-process loop is not a subprocess: `run_external` would
                // look for a binary named "aish" and report "not installed",
                // which is how a machine with no coding agent ended up with a
                // failed ticket instead of a turn. It is the caller's job, so
                // hand it back with whatever the earlier rungs said.
                if !failures.is_empty() {
                    record_output(&self.output, ticket_id, &failures.join(" | "));
                }
                return Dispatch::BuiltIn;
            }
            turn.edit(first_line_of(prompt), |row| {
                row.state = aish_supervisor::session::SessionState::Running;
                row.worker = agent.label().into();
                row.tools.clear();
                row.ctx_percent = 0;
                row.set_approval(None);
            });
            let report = self.agents.run_external_cancellable_with_turn(
                agent,
                ticket_id,
                prompt,
                Some(cancel),
                Some(turn),
                work_dir,
            );
            // A stop is final: the agent was killed, so escalating to the next
            // rung would start fresh work on a ticket the person just closed.
            // The turn ends here with nothing delivered, which the runtime turns
            // into "drop the result, the ticket is already over".
            if cancel.is_cancelled() {
                record_output(&self.output, ticket_id, "[stopped by the person]");
                return Dispatch::GiveUp("stopped by the person".to_string());
            }
            if report.state == aish_supervisor::domain::ReportState::Failed {
                failures.push(format!("{}: {}", agent.label(), report.summary));
            } else if aish_supervisor::trust(agent.label()) == aish_supervisor::Trust::Accepted {
                return Dispatch::Delivered(self.deliver_external(ticket_id, agent, report, turn));
            } else {
                // An external agent hands back prose, so "done" is a claim
                // rather than a record. Ask a separate read-only turn to
                // confirm it before the ticket is reported as finished.
                // Check against the project directory when the task named one;
                // the ticket's scratch directory is empty in that case.
                let check_dir = work_dir
                    .map(std::path::Path::to_path_buf)
                    .or_else(|| {
                        aish_supervisor::working_directory_from_text(prompt)
                            .filter(|path| path.is_dir())
                    })
                    .or_else(|| dir.map(std::path::Path::to_path_buf));
                let verdict = self.check(ticket_id, &report.summary, check_dir.as_deref(), cancel);
                // The check is another model turn: a stop that landed while it
                // ran must not be answered by "unconfirmed" and an escalation.
                if cancel.is_cancelled() {
                    record_output(&self.output, ticket_id, "[stopped by the person]");
                    return Dispatch::GiveUp("stopped by the person".to_string());
                }
                if verdict.is_confirmed() {
                    // The rungs before this one still failed, and their reasons
                    // are the only record of it: `g6` on the shipped binary ran
                    // `codex` (exit 7, "not logged in"), then `claude`, and the
                    // board showed only claude's success. A person reading the
                    // ticket cannot tell that a worker is unauthenticated and
                    // will fail again on every ticket. The line is written
                    // before the delivery, so it stays in the ticket's window.
                    if !failures.is_empty() {
                        record_output(&self.output, ticket_id, &failures.join(" | "));
                    }
                    return Dispatch::Delivered(
                        self.deliver_external(ticket_id, agent, report, turn),
                    );
                }
                let refusal = verdict
                    .reason()
                    .unwrap_or_else(|| "the check did not confirm it".to_string());
                // An *unreadable* check is not a refutation: see
                // `escalates_on_check`. The external agent did run and did
                // report, so its prose is the best record available and goes to
                // the review round with the doubt attached.
                if !escalates_on_check(&verdict) {
                    record_output(
                        &self.output,
                        ticket_id,
                        &format!(
                            "[worker] {} ran; the check was inconclusive ({refusal})",
                            agent.label()
                        ),
                    );
                    return Dispatch::Delivered(
                        self.deliver_external(ticket_id, agent, report, turn),
                    );
                }
                // A refuted claim is a *reviewed* failure: the work ran and the
                // checker said it does not hold up, so retrying with the reason
                // attached is the right next move rather than handing it to the
                // person.
                review_failure = Some(format!("{}: unconfirmed ({refusal})", agent.label()));
                failures.push(format!("{}: unconfirmed ({refusal})", agent.label()));
            }
            match aish_supervisor::escalate_consenting(
                agent,
                &tried,
                &installed,
                self.agents.consent(),
            ) {
                Some(choice) => {
                    why = choice.reason;
                    current = Some(choice.agent);
                }
                None => current = None,
            }
        }
        let reason = failures.join(" | ");
        record_output(&self.output, ticket_id, &reason);
        if let Some(reviewed) = review_failure {
            // Report the review's verdict rather than a bare error, so the
            // supervisor can retry it with the reason attached.
            return Dispatch::Delivered(aish_supervisor::Delivery {
                report: aish_supervisor::domain::Report {
                    state: aish_supervisor::domain::ReportState::Failed,
                    summary: reviewed,
                    question: None,
                    reviewed: true,
                },
                worker: String::new(),
                relay: None,
                result_body: None,
                conversing: false,
                direct_command: false,
            });
        }
        Dispatch::GiveUp(reason)
    }

    /// Record which rung a ticket is being handed to, and the sentence that
    /// explains why — in the ticket's own window, before the rung runs.
    ///
    /// The board shows a worker *name*; nothing else says why that worker and
    /// not the shell itself. The reason comes from the same decision
    /// ([`aish_supervisor::plan_consenting_explained`]) rather than being
    /// re-derived here, so the line and the choice cannot disagree, and a
    /// substitution (an agent that was named but could not run) reads as a
    /// substitution instead of an unexplained result.
    pub(crate) fn note_dispatch(&self, ticket_id: &str, agent: aish_supervisor::Agent, why: &str) {
        let line = if why.is_empty() {
            format!("[worker] dispatch: {}", agent.label())
        } else {
            format!("[worker] dispatch: {} ({why})", agent.label())
        };
        record_output(&self.output, ticket_id, &line);
        // The transcript gets the same sentence: the panel's card list starts
        // with which rung took the ticket, and a reader there never sees the
        // line ring.
        aish_core::record_block(
            &self.blocks,
            ticket_id,
            aish_core::OutputBlock {
                kind: aish_core::BlockKind::Status,
                text: line,
                tool: String::new(),
                ok: None,
                at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),

                ..Default::default()
            },
        );
    }
}

impl DetachedExecutor {
    /// Package an external agent's answer as this crate's delivery.
    fn deliver_external(
        &self,
        ticket_id: &str,
        agent: aish_supervisor::Agent,
        report: aish_supervisor::domain::Report,
        turn: &aish_supervisor::session::TurnToken,
    ) -> aish_supervisor::Delivery {
        record_output(&self.output, ticket_id, &report.summary);
        self.end_episode(ticket_id);
        // An external agent has no session row of its own: it runs outside this
        // process, so the row's tool list is the supervisor's, not the agent's.
        let acceptance = self
            .mandate(ticket_id)
            .map(|mandate| mandate.acceptance.clone())
            .unwrap_or_default();
        let card = aish_supervisor::card::card_for_turn(turn.row().as_ref(), &report.summary, None)
            .with_acceptance(&acceptance);
        let summary = bounded_summary(&card);
        let result_body = card.body.clone();
        // An ACP agent's session is still up, so this is a conversation rather
        // than a finished ticket. Registering the handle is what keeps it alive:
        // the turn's own handle goes out of scope here, and the runtime slot is
        // the only thing holding the process past that point.
        let conversation = self.agents.take_conversation();
        let conversing = conversation.is_some();
        if let Some(session) = conversation {
            self.keep_acp_conversation(ticket_id, session);
        }
        aish_supervisor::Delivery {
            report: aish_supervisor::domain::Report {
                // Not `Ready`: a session is still open, so nothing is waiting
                // for review. `Waiting` with no question reads as "a person is
                // in this loop" without promising an acceptance.
                state: if conversing {
                    aish_supervisor::domain::ReportState::Waiting
                } else {
                    report.state
                },
                summary,
                ..report
            },
            worker: agent.label().to_string(),
            relay: None,
            result_body: Some(result_body),
            conversing,
            direct_command: false,
        }
    }

    /// Keep an ACP session reachable for the next message.
    ///
    /// The handle is registered on the runtime for the same reason
    /// [`Self::keep_conversation`] registers an exec worker's: the turn that
    /// opened the session is over, and without a slot holding it the next
    /// message has nothing to be sent on.
    fn keep_acp_conversation(
        &self,
        ticket_id: &str,
        session: std::sync::Arc<aish_supervisor::acp::SharedSession>,
    ) {
        if let Some(runtime) = self.supervisor_runtime.as_ref() {
            runtime.set_control(ticket_id, session);
        }
    }
}
