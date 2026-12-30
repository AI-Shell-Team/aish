use super::*;
use crate::supervisor_client::SupervisorClient as _;

/// Bridges the panel to the supervisor and the AI handler.
///
/// It borrows both rather than cloning: a worker turn needs the real
/// handler (a clone would carry a separate conversation), and the pass
/// needs the same supervisor the shell's loop uses.
pub(super) struct Hooks<'a> {
    pub(super) supervisor: std::sync::Arc<aish_supervisor::Supervisor>,
    /// The runtime that owns this process's workers. Shared rather than
    /// borrowed so the in-process client can hold it: a follow-up to a
    /// worker this process spawned needs the handle that worker
    /// registered on this runtime.
    pub(super) runtime: Arc<aish_supervisor::Runtime>,
    /// True when the resident daemon owns the tickets: every read goes
    /// through the client and passes are its job.
    pub(super) daemon_mode: bool,
    /// The seam; `Some` exactly when `daemon_mode`.
    pub(super) client: Option<Arc<dyn crate::supervisor_client::SupervisorClient>>,
    pub(super) conversation: &'a mut crate::board_brain::Conversation,
    /// Lines typed while a round was in flight, oldest first.
    pub(super) pending: crate::board_brain::PendingInputs,
    pub(super) planning:
        Option<std::sync::mpsc::Receiver<Result<crate::board_brain::PlannedReply, String>>>,
    /// A compression round running on the reactor: the turns it folds
    /// in and, once it returns, the summary that replaces them. The
    /// main thread installs it here because the archive lives on this
    /// side; the panel keeps drawing while it runs.
    pub(super) compressing: Option<
        std::sync::mpsc::Receiver<(crate::board_brain::Compression, Result<String, String>)>,
    >,
    /// The request that triggered the compression round in flight. It
    /// is handed to the planner as soon as the summary is installed; a
    /// refused summary still plans with it against the untrimmed
    /// dialogue, so an archive failure delays the answer, never loses
    /// the question.
    pub(super) pending_request: Option<String>,
    /// Compression rounds this request has already spent. Bounded by
    /// `board_brain::MAX_COMPRESSION_ROUNDS`, so one oversized dialogue
    /// answers after a fixed amount of work instead of billing
    /// forever.
    pub(super) compression_rounds: u8,
    /// What this panel has already reviewed on its own, and what it may
    /// still review.
    ///
    /// The ledger is what makes an autonomous round finite and
    /// idempotent: `board_review::ReviewLedger::next` reserves the event
    /// it returns, so the same finished card can never buy two rounds and
    /// the session allowance bounds the whole board.
    pub(super) reviewer: crate::board_review::ReviewLedger,
    /// Whether *this* panel runs the autonomous review round.
    ///
    /// False in daemon mode: the resident daemon owns the tickets and
    /// runs the round itself (`supervisor_daemon::DaemonReview`), so a
    /// panel that also reviewed would spend two rounds on one card and
    /// bill the provider twice. There is one deliberate exception — a
    /// daemon configured with `supervisor.auto_review: false` leaves the
    /// round to the person, and this stays false there too: the setting
    /// says "finished work waits for me", not "the panel does it
    /// instead". Local mode (no daemon) is where this panel reviews.
    ///
    /// Even if both did review, the round stays harmless: the event key
    /// is content-addressed, each ledger books its own attempt, and the
    /// second `accept` is refused by the supervisor because the ticket
    /// has already ended.
    pub(super) reviews_here: bool,
    /// Whether the session's review allowance has been reported as
    /// spent, so the 2 Hz tick says it once instead of every frame.
    pub(super) budget_reported: ReportOnce,
    /// The autonomous review round on the reactor: the event it is
    /// about, so a broken channel still names the ticket, and its answer.
    pub(super) reviewing: Option<(
        crate::board_review::ReviewEvent,
        std::sync::mpsc::Receiver<Result<crate::board_review::ReviewReply, String>>,
    )>,
    pub(super) goal: String,
    pub(super) reactor: tokio::runtime::Handle,
    /// The shell's own AI handler, read for the title bar's context
    /// meter. It is only ever read: a worker turn runs on its own
    /// detach`ed session, so this cannot borrow anything away.
    pub(super) handler: &'a AiHandler,
    /// Workers run detached, so the panel never blocks on a model call.
    pub(super) executor: &'a Arc<dyn aish_supervisor::Executor>,
    /// The dispatch ladder this machine can use, newest probe. Shown in
    /// the title bar so "who is going to run this" is answerable
    /// before the work finishes, not after it looks wrong.
    pub(super) backends: String,
    /// Panel events, each stamped when it happened. A log row without
    /// a real time is not a log: the old code numbered rows, so two
    /// events minutes apart looked adjacent.
    pub(super) notices: Vec<Notice>,
    /// The session thread a delegation belongs to, so the panel starts
    /// work in the same conversation `/delegate` uses.
    pub(super) thread: &'a str,
    /// The shell's current project directory, injected into planner
    /// goals, fallback tickets and delegations that name no directory.
    pub(super) cwd: String,
    /// The supervisor's durable memory, when the config directory is
    /// writable. Read on the main thread to build a prompt section
    /// before anything is spawned; written from the panel's action
    /// handlers, never from inside a reactor future.
    pub(super) memory: Option<aish_supervisor::memory::SharedSupervisorMemory>,
    /// Short session labels (`s1`, `s2`, …), assigned on first sight.
    ///
    /// Shared with the prompt HUD (`AishShell::supervisor_labels`), so
    /// both fronts name the same card the same way.
    pub(super) labels: &'a parking_lot::Mutex<SessionLabels>,
    /// Card decision ids mapped to their originating proactive signal.
    ///
    /// Borrowed from the shell and accumulated across frames because
    /// the supervisor's proactive timeline keeps only the newest ten
    /// signals; a pending card must not lose its feedback key when
    /// newer signals push its entry out.
    pub(super) proactive_card_signals: &'a parking_lot::Mutex<ProactiveCardSignals>,
    /// Set when a key did something the panel should show at once.
    pub(super) acted: bool,
    /// Durable state; panel actions must reach disk too, not just the
    /// ones taken at the prompt.
    pub(super) store: Option<aish_supervisor::Store>,
    /// The shell's latch for store write faults, shared so a failure
    /// seen at the prompt and one seen in the panel report once
    /// between them.
    pub(super) write_fault: &'a StoreWriteFault,
    /// The shell's takeover detector: a daemon that owns the store now
    /// makes the panel's saves no-ops too, not just the prompt loop's.
    pub(super) store_guard: &'a StoreGuard,
    /// Recent worker output per ticket. The panel no longer has a
    /// window to fill, but the pass still needs the ring to tell a
    /// working ticket from a stalled one.
    pub(super) output: WorkerOutput,
    /// Structured worker blocks per ticket: what the inspector's
    /// transcript is built from.
    pub(super) blocks: aish_core::WorkerBlocks,
    /// Watchdog knobs from `supervisor:` config, so a panel pass reaps
    /// a stalled worker exactly as the prompt-loop pass does.
    pub(super) stall_timeout: std::time::Duration,
    pub(super) max_attempts: u8,
    /// The master switch, captured once: a disabled supervisor runs no
    /// panel-side pass and no watchdog either.
    pub(super) enabled: bool,
    /// The same InputGuard the prompt runs, so a line typed on the
    /// panel clears the gate the `;` path clears. Without it the panel
    /// was a second, ungated door into the model: a destructive
    /// instruction or an unanalyzable one went straight to the planner.
    pub(super) input_guard: &'a aish_security::input_guard::InputGuard,
    /// The shell's secret scanner. A prompt is redacted in place rather
    /// than refused — the person asked the model something, and
    /// dropping the request would lose the question — while the fact
    /// that it happened is said in CHAT so nobody believes a
    /// credential was sent.
    pub(super) scanner: &'a aish_security::secret::SecretScanner,
}

impl Hooks<'_> {
    /// Whether a model round owns the conversation right now.
    ///
    /// All three read the same dialogue, so a second round started
    /// beside one of them would answer a question the first has not
    /// finished asking. A line sent while this is true waits in
    /// `pending` instead of being refused.
    pub(super) fn busy(&self) -> bool {
        self.planning.is_some() || self.compressing.is_some() || self.reviewing.is_some()
    }

    /// Say one line in CHAT, as the supervisor.
    pub(super) fn note(&mut self, text: impl Into<String>) {
        self.push_notice(aish_tui::Who::Sup, text);
        self.acted = true;
    }

    /// Screen one line the person typed on the panel.
    ///
    /// The REPL gates its AI prompts twice — InputGuard on the text,
    /// then the secret check — and the panel used to do neither, so a
    /// line typed here reached the planner, the dialogue and the
    /// archive with nothing in front of it. This runs both gates and
    /// returns the text to use, or `None` when the line must not be
    /// sent.
    ///
    /// The two gates differ in kind on purpose:
    ///
    /// - InputGuard's `Block` refuses the line. A request that a rule
    ///   names as destructive has no safe redaction, and the person is
    ///   told which rule refused it.
    /// - The secret check redacts instead of refusing, like the `;`
    ///   prompt's "redact and continue" choice. Losing the question
    ///   because it mentioned a token would be worse than sending it
    ///   with `[REDACTED:…]`, and the line saying so is what keeps the
    ///   substitution visible.
    ///
    /// `Block` and `Unknown` both refuse the line, and neither opens a
    /// terminal dialog: the panel owns the screen while it runs, so
    /// reading stdin from here would fight the alternate screen for
    /// every keystroke. Refusing is the fail-closed answer, and the
    /// message names the prompt as the place that *can* ask.
    ///
    /// In `AiPrompt` context the confirm rules are skipped by the guard
    /// itself (natural language is full of words like "kill"), so the
    /// only prompts this can produce are the analyzer's own "I cannot
    /// tell" cases — an overlong line, an unparseable wrapper.
    pub(super) fn screen(&mut self, text: &str) -> Option<String> {
        use aish_security::input_guard::{InputContext, InputVerdict};
        match self.input_guard.check(text, InputContext::AiPrompt) {
            InputVerdict::Allow => {}
            InputVerdict::Block { reason, .. } => {
                let mut args = std::collections::HashMap::new();
                args.insert("reason".to_string(), reason);
                let line = aish_i18n::t_with_args("shell.board.input_refused", &args);
                self.note(line);
                return None;
            }
            InputVerdict::Confirm { reason, .. } | InputVerdict::Unknown { reason, .. } => {
                let mut args = std::collections::HashMap::new();
                args.insert("reason".to_string(), reason);
                let line = aish_i18n::t_with_args("shell.board.input_needs_prompt", &args);
                self.note(line);
                return None;
            }
        }
        let (clean, hits) = aish_security::secret::redact_secrets_with_hits(text, self.scanner);
        if hits > 0 {
            let mut args = std::collections::HashMap::new();
            args.insert("count".to_string(), hits.to_string());
            let line = aish_i18n::t_with_args("shell.board.input_redacted", &args);
            self.note(line);
        }
        Some(clean)
    }

    /// Write state to disk after a mutating action.
    ///
    /// Same contract as [`AishShell::persist_supervisor`]: the panel's
    /// writes go through the one store handle, report a latched fault
    /// to CHAT once, and stay silent while it holds — a failing save on
    /// every key press would bury the board it is trying to protect.
    pub(super) fn persist(&mut self) {
        // Daemon mode: the daemon persists after every state change on
        // its side; the local supervisor here is empty and must never
        // write over the daemon's store.
        if self.daemon_mode {
            return;
        }
        // A disabled feature leaves the disk exactly as it is: no
        // writes from a supervisor that should not be running.
        if !self.enabled {
            return;
        }
        if self.store.is_none() {
            return;
        }
        // A daemon owns the file now; this board keeps its own state in
        // memory and stops writing over it. Checked before the save so
        // the notice branch never runs while the store is borrowed.
        if !self.store_guard.writable() {
            if self.store_guard.take_notice() {
                let line = match self.store_guard.owner_pid() {
                    Some(pid) => store_daemon_owns_notice(pid),
                    None => store_lease_notice(),
                };
                self.note(line);
            }
            return;
        }
        let outcome = match self.store.as_ref() {
            Some(store) => self.supervisor.save(store),
            None => return,
        };
        match outcome {
            Ok(()) => self.write_fault.clear(),
            Err(err) => {
                self.write_fault.record();
                if self.write_fault.take_report() {
                    tracing::warn!(%err, "failed to persist supervisor state");
                    let line = store_write_fault_notice(&err);
                    self.note(line);
                } else {
                    tracing::debug!(%err, "supervisor state still not persisted");
                }
            }
        }
    }

    /// Advance the supervisor without blocking the panel.
    ///
    /// `pass_detached` returns as soon as the turns are started; each
    /// one runs on its own thread and reports back through the
    /// supervisor, which the next tick picks up.
    ///
    /// Daemon mode never passes locally: the daemon's own pass loop
    /// advances the tickets, and a local pass against a local (empty)
    /// supervisor would dispatch effects the daemon has already
    /// claimed — every worker turn would run twice.
    pub(super) fn run_pass(&self) {
        if self.daemon_mode || !self.enabled {
            return;
        }
        // Between the prompt loop's passes the panel is the only thing
        // advancing the board, so the watchdog runs here too: without
        // it a worker that wedged while the panel was open would spin
        // until the person left the panel. Both rings are observed —
        // an executor may publish blocks without a new line.
        self.supervisor.observe_output(&self.output);
        self.supervisor.observe_blocks(&self.blocks);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let reaped = self
            .supervisor
            .reap_stalled(now, self.stall_timeout, self.max_attempts);
        if !reaped.is_empty() {
            tracing::warn!(tickets = ?reaped, "supervisor panel: reaped stalled tickets");
        }
        self.runtime.pass_detached(Arc::clone(self.executor));
    }

    /// The view, from the daemon when it owns the tickets, from the
    /// local supervisor otherwise.
    pub(super) fn current_view(&self) -> aish_supervisor::View {
        match &self.client {
            Some(client) => client.view().unwrap_or_default(),
            None => self.supervisor.view(),
        }
    }

    /// The console's board data: the ticket projection plus the live
    /// halves (cards, auto verdicts, sessions, monitored values).
    ///
    /// One call per host, so a daemon read costs one round trip per
    /// frame instead of two.
    pub(super) fn console_state(
        &self,
    ) -> (aish_supervisor::View, crate::supervisor_client::ConsoleData) {
        match &self.client {
            Some(client) => client.console_state().unwrap_or_default(),
            None => crate::supervisor_client::InProcessClient::new(
                Arc::clone(&self.supervisor),
                Arc::clone(&self.output),
            )
            .console_state()
            .unwrap_or_default(),
        }
    }

    /// A mutating action, through the same seam. Returns the refusal
    /// text so the note can show it.
    pub(super) fn client_command(
        &self,
        action: impl FnOnce(
            &dyn crate::supervisor_client::SupervisorClient,
        ) -> Result<(), crate::supervisor_client::ClientError>,
    ) -> Result<(), String> {
        match &self.client {
            Some(client) => action(client.as_ref()).map_err(|e| e.to_string()),
            None => action(&self.local_client()).map_err(|e| e.to_string()),
        }
    }

    /// A mutating action that reports something back (a delegation's
    /// decision), through the same seam.
    pub(super) fn client_command_ok<T>(
        &self,
        action: impl FnOnce(
            &dyn crate::supervisor_client::SupervisorClient,
        ) -> Result<T, crate::supervisor_client::ClientError>,
    ) -> Result<T, String> {
        match &self.client {
            Some(client) => action(client.as_ref()).map_err(|e| e.to_string()),
            // The fallback is this process's own supervisor, so it is
            // given this process's runtime: a follow-up to a worker it
            // spawned needs the handle that worker registered here.
            None => action(&self.local_client()).map_err(|e| e.to_string()),
        }
    }

    /// The in-process client, wired to the runtime that owns its workers.
    pub(super) fn local_client(&self) -> crate::supervisor_client::InProcessClient {
        crate::supervisor_client::InProcessClient::new(
            Arc::clone(&self.supervisor),
            Arc::clone(&self.output),
        )
        .with_runtime(Arc::clone(&self.runtime))
    }

    /// Execute the session lifecycle operations a planner turn asked
    /// for.
    ///
    /// Every operation goes through the same client a person's key
    /// press reaches, so local and daemon mode land in one supervisor
    /// command. The order the model wrote decides the order here: a
    /// turn that says "stop the old one, then resume it" must not be
    /// reordered into a no-op.
    ///
    /// A refused batch runs *nothing* and says so. That is the whole
    /// reason the parameter is a batch rather than a list: an
    /// over-budget clean-up used to be either truncated (a board
    /// nobody asked for) or an outright parse error (no answer at all
    /// for a turn whose message and plan were fine). A batch that
    /// fails part-way keeps going — a refused stop must not hide the
    /// resume that came before it — but the failure stays visible on
    /// its own CHAT line.
    ///
    /// `delete` travels through the same seam and the same cap as
    /// every other verb: it is never a side effect of a stop, and its
    /// CHAT line says the one thing the person has to know — the
    /// session is gone for good. The batch rules are unchanged; the
    /// only difference is that a failed delete cannot be retried by
    /// resuming what it removed.
    pub(super) fn apply_session_actions(&mut self, batch: &aish_supervisor::hub::SessionBatch) {
        use aish_supervisor::hub::SessionAction;
        if let Some(refusal) = &batch.refusal {
            self.note(crate::board_brain::session_refusal_line(refusal));
            return;
        }
        for action in &batch.actions {
            let outcome = match action {
                SessionAction::Create { goal } => {
                    let thread = aish_supervisor::domain::ThreadKey(self.thread.to_owned());
                    let goal = aish_supervisor::with_working_directory_hint(goal, &self.cwd);
                    self.client_command_ok(|client| client.create_session(&thread, &goal, 0))
                        .map(|id| format!("会话 {} 已开始", short_id(&id)))
                }
                SessionAction::Resume { id } => self
                    .client_command_ok(|client| client.resume_session(id))
                    .map(|resumed| format!("▶ {} 已恢复（从结果卡继续）", short_id(&resumed))),
                SessionAction::Stop { id } => self
                    .client_command_ok(|client| client.stop_session(id))
                    .map(|()| format!("■ {} 已停止，可随时恢复", short_id(id))),
                // A delete is the one operation that cannot be undone:
                // the session and its durable row are gone, so the line
                // says so instead of reusing the stop's "resumable"
                // promise. Nothing else about the batch changes — the
                // cap and the whole-or-nothing rule still bound it.
                SessionAction::Delete { id } => self
                    .client_command_ok(|client| client.delete_session(id))
                    .map(|()| format!("␡ {} 已永久删除，不可恢复", short_id(id))),
                SessionAction::Query { id } => {
                    self.client_command_ok(|client| client.sessions()).map(
                        |sessions| match sessions.iter().find(|session| &session.id == id) {
                            Some(session) => {
                                let line = session.summary_line();
                                if line.is_empty() {
                                    format!(
                                        "{} [{}] {}",
                                        short_id(id),
                                        session.lifecycle.as_str(),
                                        session.title
                                    )
                                } else {
                                    format!(
                                        "{} [{}] {} — {}",
                                        short_id(id),
                                        session.lifecycle.as_str(),
                                        session.title,
                                        line
                                    )
                                }
                            }
                            None => format!("没有 {} 这个会话", short_id(id)),
                        },
                    )
                }
            };
            match outcome {
                Ok(line) => {
                    self.persist();
                    self.note(line);
                }
                Err(error) => self.note(format!("▲ {} 失败：{error}", action.verb())),
            }
        }
    }

    /// Register the task a planner turn asked for.
    ///
    /// The spec is already validated (`board_brain::parse_schedule_request`
    /// checked the person's own words, the period or clock, and the task
    /// length), so this only has to build the id and hand it to the same
    /// client `/schedule` uses. The id is content-addressed on the
    /// thread, kind, cadence and task, so re-planning the same sentence
    /// updates the timer instead of stacking a second one.
    pub(super) fn apply_schedule(&mut self, schedule: crate::board_brain::ScheduleRequest) {
        use crate::board_brain::Cadence;
        let (id, every_seconds, next_due, once) = match &schedule.cadence {
            Cadence::Every { seconds } => (
                schedule_id(self.thread, schedule.kind, *seconds, schedule.task.as_str()),
                *seconds,
                aish_supervisor::now_secs() + seconds,
                false,
            ),
            Cadence::At { unix, .. } => (
                once_id(self.thread, schedule.kind, *unix, schedule.task.as_str()),
                0,
                *unix,
                true,
            ),
        };
        let timer = aish_supervisor::TimerSpec {
            id,
            task: schedule.task.clone(),
            every_seconds,
            thread: self.thread.to_string(),
            next_due,
            kind: schedule.kind,
            once,
            acceptance: schedule.acceptance.clone(),
        };
        match self.client_command(|client| client.schedule(&timer)) {
            Ok(()) => {
                self.persist();
                let line = match &schedule.cadence {
                    Cadence::Every { seconds } => format!(
                        "◷ 已排入定时任务：每 {} {} — {}",
                        aish_supervisor::period_label(*seconds),
                        schedule.kind.label(),
                        schedule.task
                    ),
                    Cadence::At { label, today, .. } => format!(
                        "◷ 已排入一次性任务：{} {} {} — {}",
                        if *today { "今天" } else { "明天" },
                        label,
                        schedule.kind.label(),
                        schedule.task
                    ),
                };
                self.note(line);
            }
            Err(error) => self.note(format!("▲ 定时任务未注册：{error}")),
        }
    }

    /// Register the periodic task a planner turn asked for.
    ///
    /// The spec is already validated (`board_brain::parse_schedule_request`
    /// The planner round failed: send the goal as one ticket.
    ///
    /// F5.4: "拆解失败回退单工单，绝不阻塞". The parse error is the
    /// planner's, but the request is the person's — dropping it left
    /// the board empty and the person unanswered. The trigger id is
    /// prefixed `fallback-delegate-` (not `/delegate`'s content hash)
    /// so this automatic fallback and a later explicit delegation of
    /// the same words are two requests, each its own ticket.
    pub(super) fn fallback_single_ticket(&mut self, error: &str) {
        if self.goal.trim().is_empty() {
            return;
        }
        let task = aish_supervisor::with_working_directory_hint(self.goal.trim(), &self.cwd);
        let trigger = aish_supervisor::domain::Trigger {
            id: format!("fallback-delegate-{}", delegate_content_hash(&task)),
            kind: aish_supervisor::domain::TriggerKind::UserAsk,
            actor: aish_supervisor::domain::Actor::User,
            text: task,
            thread: aish_supervisor::domain::ThreadKey(format!("delegate-{}", self.thread)),
            acceptance: Vec::new(),
            at: 0,
        };
        match self.client_command_ok(|client| client.receive(&trigger)) {
            // The fallback line promises the work started, so it is
            // only true when the handoff queued something. A refused
            // trigger answered the same `Ok` and would otherwise be
            // announced as a started ticket.
            Ok(handoff) if handoff.queued_work() => {
                self.note(aish_i18n::t_with_args(
                    "shell.schedule.planner_fallback",
                    &std::collections::HashMap::from([("error".to_string(), error.to_string())]),
                ));
                self.persist();
            }
            Ok(handoff) => {
                self.note(crate::app::delegate_handoff_line(&handoff));
            }
            Err(client_error) => {
                self.note(format!("▲ 回退单工单失败：{client_error}"));
            }
        }
    }

    /// Cancel the timers a planner turn asked to remove.
    ///
    /// Every id was already checked against the live schedule by the
    /// parser, so the only way one is missing here is a command-level
    /// refusal; that is still reported instead of being folded into
    /// the success of the ids before it. The call goes through the same
    /// `client.unschedule` the panel's `x` and `/schedule unschedule`
    /// use, so the three paths cannot disagree about which timers
    /// exist.
    ///
    /// The task text is read from the same console projection the
    /// planner saw: the id is the handle, but the person recognizes
    /// the entry by its words, and a success line that only said an id
    /// would make them check the column to believe it.
    pub(super) fn apply_unschedule(&mut self, ids: &[String]) {
        self.apply_removals(ids, false);
    }

    /// Remove the monitors a planner turn asked to drop.
    ///
    /// The read of the live watch list is only for the CHAT line's
    /// display name; `remove_watch` is the authority on which ids
    /// exist, so a vanished or invented id is reported rather than
    /// printed as removed.
    pub(super) fn apply_unwatch(&mut self, ids: &[String]) {
        self.apply_removals(ids, true);
    }

    /// Apply the planner's removal ids through the same client command
    /// the panel and slash commands use, so all paths agree on what
    /// exists. `unwatch` selects monitors over scheduled tasks.
    pub(super) fn apply_removals(&mut self, ids: &[String], unwatch: bool) {
        let labels: std::collections::HashMap<String, String> = if unwatch {
            self.console_state()
                .1
                .watch
                .into_iter()
                .map(|watch| (watch.id, watch.name))
                .collect()
        } else {
            self.console_state()
                .1
                .schedule
                .into_iter()
                .map(|timer| (timer.id, timer.task))
                .collect()
        };
        let mut removed = false;
        let mut seen = std::collections::HashSet::new();
        for id in ids {
            if !seen.insert(id.as_str()) {
                continue;
            }
            let label = labels.get(id).map(String::as_str).unwrap_or("");
            if unwatch {
                match self.client_command_ok(|client| client.remove_watch(id)) {
                    Ok(()) => {
                        removed = true;
                        self.note(crate::board_brain::unwatch_line(id, label));
                    }
                    Err(error) => self.note(format!("▲ {id} 无法移除监控：{error}")),
                }
            } else {
                match self.client_command_ok(|client| client.unschedule(id)) {
                    Ok(true) => {
                        removed = true;
                        self.note(crate::board_brain::unschedule_line(id, label));
                    }
                    // The parser saw this id on the board, so a miss
                    // now means it vanished between the round and this
                    // line. Saying "cancelled" would make the person
                    // believe a line they can still see is gone.
                    Ok(false) => self.note(format!("▲ 没有 {id} 这个定时任务")),
                    Err(error) => self.note(format!("▲ {id} 无法取消：{error}")),
                }
            }
        }
        if removed {
            self.persist();
        }
    }

    /// Append one line to CHAT and drop the oldest past the ring's cap.
    pub(super) fn push_notice(&mut self, who: aish_tui::Who, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        self.notices.push(Notice {
            at: unix_now(),
            who,
            text,
        });
        let excess = self.notices.len().saturating_sub(NOTICE_KEEP);
        if excess > 0 {
            self.notices.drain(..excess);
        }
    }

    /// Hand `text` to the supervisor as a task.
    ///
    /// Only explicit `/delegate` bypasses the conversational planner.
    ///
    /// The thread is the shell's session, exactly as the prompt's
    /// `/delegate` uses it: a second task in the same session is a
    /// follow-up on that session's ticket rather than a competing one.
    ///
    /// The person's line enters CHAT only once the supervisor has
    /// taken it: an echo pushed before a refused dispatch would leave
    /// the sentence on screen *and* in the composer, and the panel
    /// would show two copies the moment the person pressed Enter
    /// again.
    pub(super) fn delegate(&mut self, text: &str) -> Submission {
        // `/delegate` skips the planner but not the gates: the text
        // becomes a worker's goal, which is model input all the same.
        let screened = match self.screen(text) {
            Some(text) => text.trim().to_string(),
            None => return Submission::Rejected(String::new()),
        };
        if screened.is_empty() {
            return Submission::Rejected(String::new());
        }
        let text = screened.as_str();
        let Some(trigger) = delegate_trigger(&["/delegate", text], self.thread, &self.cwd) else {
            return Submission::Rejected(String::new());
        };
        // The reply decides whether the person's line joins CHAT: a
        // dispatch the supervisor refused — or one it accepted and
        // then swallowed, because an open ticket already runs the same
        // request — was never a new message, so pushing it here would
        // leave the sentence on the board with no *new* work behind it.
        // The warning names what stopped it, which is the feedback the
        // old unconditional "delegated" line never gave.
        let outcome = match self.client_command_ok(|client| client.receive(&trigger)) {
            Ok(handoff) => {
                // The handoff, not the trigger id: a request the
                // supervisor merged into an open ticket or refused
                // outright must not be announced as a new ticket.
                let status = self.delegate_outcome_line(&handoff).unwrap_or_else(|| {
                    let mut args = std::collections::HashMap::new();
                    args.insert("id".to_string(), format!("tk-{}", trigger.id));
                    aish_i18n::t_with_args("shell.delegate.started", &args)
                });
                // A running follow-up is still a message the ticket
                // will read; a duplicate, a skipped timer or a refusal
                // queued nothing, so the draft stays and the line is
                // only announced, never echoed as new input.
                if handoff.queued_work() {
                    self.push_notice(aish_tui::Who::You, text);
                }
                self.note(status);
                if handoff.queued_work() {
                    Submission::Accepted(String::new())
                } else {
                    Submission::Rejected(String::new())
                }
            }
            // The dispatch never happened, so the line never entered
            // the conversation: the panel keeps the draft, and the
            // refusal goes into CHAT through the same ring `screen`
            // uses for every other refused line.
            Err(refusal) => {
                self.note(format!("派发失败：{refusal}"));
                Submission::Rejected(String::new())
            }
        };
        // The pass still runs either way: a refused dispatch may be a
        // duplicate of work already in flight, and the board's own
        // advance is what the person is waiting for.
        self.persist();
        self.run_pass();
        outcome
    }

    /// What a dispatch actually did, as one line, or `None` when it
    /// started the ticket it asked for.
    ///
    /// The board's CHAT shows a produced ticket normally; a request
    /// the supervisor merged into an open one, skipped behind a
    /// waiting ticket, or refused outright is said as a warning with
    /// the effect name. Silence there was the original bug: the panel
    /// said "delegated" and no row ever appeared.
    pub(super) fn delegate_outcome_line(
        &self,
        handoff: &aish_supervisor::DelegateHandoff,
    ) -> Option<String> {
        let line = crate::app::delegate_handoff_line(handoff);
        (!handoff.created).then_some(line)
    }

    /// Run a compression round on the reactor.
    ///
    /// The summary round is a plain completion: a summarizer that
    /// could call tools would be a second unapproved worker. The
    /// main thread installs the result in [`Self::poll_compression`]
    /// — this method only starts it.
    pub(super) fn start_compression(
        &mut self,
        compression: crate::board_brain::Compression,
        request: String,
    ) {
        let session = self.handler.supervisor_session();
        let (tx, rx) = std::sync::mpsc::channel();
        self.compressing = Some(rx);
        self.pending_request = Some(request);
        self.compression_rounds = self.compression_rounds.saturating_add(1);
        let previous = compression.previous.clone();
        let transcript = compression.transcript();
        self.reactor.spawn(async move {
            let summary = crate::board_brain::compress(&session, &previous, &transcript).await;
            let _ = tx.send((compression, summary));
        });
    }

    /// Start the planner round for `text`.
    pub(super) fn start_planning(&mut self, text: String) {
        let (view, console) = self.console_state();
        // Read the dialogue *before* recording the request: the
        // request is named once, in the prompt's own section.
        let history = self.conversation.history_messages();
        // Assembled here, on the main thread: a store handle (file,
        // lock) must never be captured into the reactor future, and the
        // block is bounded, so building it eagerly costs nothing.
        let memory = self.memory_block();
        // The same ladder the header shows: the daemon's own chain in
        // daemon mode (the shell holds no probe there), the local one
        // otherwise. The planner can only route to a named agent if it
        // is told which ones exist.
        let backends = if self.daemon_mode {
            console.backends.clone()
        } else {
            self.backends.clone()
        };
        // Build the exact user turn once. Its state snapshot goes into
        // the dialogue verbatim, so the next request can replay it and
        // keep the previous turn inside the provider's cache prefix.
        let state = crate::board_brain::planner_state(
            &view,
            &console.watch,
            &console.hub,
            &console.schedule,
            &backends,
            &memory,
        );
        let user = crate::board_brain::planner_user_message(&text, &state);
        // The canonical history keeps the request only; the live
        // `<state>` is part of this turn and is not replayed.
        self.conversation.record("you", &text);
        let timers = console.schedule;
        let session = self.handler.supervisor_session();
        let (tx, rx) = std::sync::mpsc::channel();
        self.planning = Some(rx);
        self.reactor.spawn(async move {
            let reply =
                crate::board_brain::respond_messages(&session, user, &history, &view, &timers)
                    .await;
            let _ = tx.send(reply);
        });
    }

    /// The memory block one prompt carries.
    ///
    /// Built from the store at call time rather than cached on the
    /// conversation: the dialogue is reset when the person switches
    /// sessions, and this memory must outlive exactly that reset.
    pub(super) fn memory_block(&self) -> String {
        let Some(memory) = &self.memory else {
            return String::new();
        };
        aish_supervisor::memory::context_block_reloaded(
            memory,
            aish_supervisor::memory::CONTEXT_BLOCK_BYTES,
        )
    }

    /// Record one fact in the supervisor's durable memory.
    ///
    /// Called from the panel's action handlers, on this thread: the
    /// store is a plain mutex over a small local file, so a write is
    /// neither slow nor something to defer into a reactor future.
    pub(super) fn remember(
        &self,
        kind: aish_supervisor::memory::MemoryKind,
        text: &str,
        source: aish_supervisor::memory::MemorySource,
        thread: Option<&str>,
    ) -> Result<(), String> {
        let Some(memory) = &self.memory else {
            tracing::debug!("supervisor memory write skipped: store unavailable");
            return Err("supervisor memory store is unavailable".to_string());
        };
        // `thread` is the session uuid: the panel's thread is the
        // shell's session, and the store records it as provenance.
        let uuid = self.thread.to_string();
        let persisted = memory
            .lock()
            .remember(kind, text, source, Some(uuid.as_str()), thread)
            .map_err(|error| error.to_string())?;
        if persisted {
            Ok(())
        } else {
            tracing::debug!("supervisor memory write was not persisted");
            Err(
                "memory entry was not persisted (store read-only or empty after redaction)"
                    .to_string(),
            )
        }
    }

    /// Install a finished compression, then start the planner round
    /// it was holding up.
    ///
    /// A summary that cannot be archived is reported and the round
    /// still runs: the dialogue is unchanged (the archive is written
    /// before anything is removed), and the person's request must not
    /// be lost to a full disk.
    pub(super) fn poll_compression(&mut self) {
        let Some(rx) = self.compressing.as_ref() else {
            return;
        };
        let outcome = match rx.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
        };
        self.compressing = None;
        self.acted = true;
        let installed = match outcome {
            Some((compression, Ok(summary))) => {
                match self.conversation.commit_compression(&compression, &summary) {
                    // Say so in CHAT: the turns just left the context,
                    // and the person has to be able to tell that from a
                    // reply that suddenly forgot them (§1.2 of the
                    // board spec).
                    Ok(()) => {
                        self.note(format!(
                            "→ 对话已压缩为滚动摘要（第 {} 轮，{} 条原文已存档）",
                            self.conversation.compression_rounds(),
                            compression.turns.len()
                        ));
                        true
                    }
                    Err(error) => {
                        self.note(format!("▲ 对话压缩未保存：{error}"));
                        false
                    }
                }
            }
            Some((_, Err(error))) => {
                self.note(format!("▲ 对话压缩未完成：{error}"));
                false
            }
            None => {
                self.note("▲ 对话压缩中断");
                false
            }
        };
        let Some(text) = self.pending_request.take() else {
            return;
        };
        // Chain another round only behind a round that actually
        // installed: a failure cannot shrink the dialogue, so retrying
        // it would spend the budget on the same defect. Each installed
        // round removes at least one turn, so the chain always ends.
        if installed && self.compression_rounds < crate::board_brain::MAX_COMPRESSION_ROUNDS {
            if let Some(compression) = self.conversation.begin_compression() {
                self.start_compression(compression, text);
                return;
            }
        }
        self.start_planning(text);
    }

    /// Run one autonomous review round on the reactor.
    ///
    /// The round is a plain completion on a tool-less sub-session (see
    /// `board_review::review`), so nothing here can execute: the panel
    /// keeps painting while the model reads the card.
    pub(super) fn start_review(&mut self, event: crate::board_review::ReviewEvent) {
        let (view, console) = self.console_state();
        // The dialogue *without* the review's own line: a round reads
        // the conversation as it stood when the card landed, which is
        // what the person saw when they walked away.
        let history = self.conversation.history_messages();
        // Same rule as a planner round: the block is assembled on this
        // thread, before the future owns anything.
        let memory = self.memory_block();
        let session = self.handler.supervisor_session();
        let (tx, rx) = std::sync::mpsc::channel();
        self.reviewing = Some((event.clone(), rx));
        // The header's thinking glyph is the only sign a round is on
        // the reactor; without this the panel would look idle until
        // the verdict lands.
        self.acted = true;
        self.reactor.spawn(async move {
            let reply = crate::board_review::review(
                &session,
                &event,
                &history,
                &view,
                &console.watch,
                &console.hub,
                &memory,
            )
            .await;
            let _ = tx.send(reply);
        });
    }

    /// Install a finished review round: accept the work, arrange what
    /// follows, or send the session back with an instruction.
    ///
    /// Everything a person would have read in CHAT goes through
    /// `Supervisor::note_*` (via the client) instead of the local ring,
    /// because a verdict is board history: it has to survive a restart
    /// and be visible to a daemon that owns the tickets. The local ring
    /// is only for this panel's own action feedback.
    pub(super) fn poll_review(&mut self) {
        let Some((_, rx)) = self.reviewing.as_ref() else {
            return;
        };
        let outcome = match rx.try_recv() {
            Ok(outcome) => outcome,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("复盘轮中断".to_string()),
        };
        let Some((event, _)) = self.reviewing.take() else {
            return;
        };
        self.acted = true;
        let reply = match outcome {
            Ok(reply) => reply,
            Err(error) => {
                // A round that never reached a verdict is given back: the
                // model failing is not a judgement on the card, and
                // charging the allowance for it would let one provider
                // outage look like "the board reviewed everything it may".
                // The card is still finished, so a later tick can try it
                // again; the line says why this attempt did not happen.
                self.reviewer.refund(&event);
                self.say_sup(&event.ticket, format!("▲ 复盘未完成：{error}"));
                return;
            }
        };
        let sink = ClientReviewSink {
            client: self.client.clone(),
            supervisor: &self.supervisor,
            output: &self.output,
            cwd: &self.cwd,
        };
        // Read before the verdict: accepting retires the session row,
        // and the card's artifact paths live on that row.
        let artifacts = self
            .artifacts_by_ticket()
            .remove(&event.ticket)
            .unwrap_or_default();
        let outcome = crate::board_review::apply(&event, &reply, &sink, &mut self.reviewer);
        if outcome.accepted || outcome.returned || !outcome.created.is_empty() {
            self.persist();
        }
        // Persist the reviewer verdict and its concrete reason, not worker output.
        if outcome.accepted || outcome.returned {
            let verdict = if outcome.accepted {
                format!(
                    "accepted: {}",
                    aish_supervisor::card::ResultCard::chat_headline(&event.card, 160)
                )
            } else {
                let reason: String = reply
                    .reply
                    .message
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(280)
                    .collect();
                if reason.is_empty() {
                    "sent back".to_string()
                } else {
                    format!("sent back: {reason}")
                }
            };
            let line = format!("{} — {verdict}", event.title);
            let _ = self.remember(
                aish_supervisor::memory::MemoryKind::Task,
                &line,
                aish_supervisor::memory::MemorySource::Event,
                Some(&event.thread),
            );
        }
        if !outcome.lines.is_empty() {
            // One line per notice: each is a separate fact (an
            // acceptance, a hand-back, a plan), and the panel's CHAT
            // ordering is then the order the round acted in. The
            // acceptance line names the paths the work produced, which
            // is why they were read before the verdict retired the row.
            for line in crate::app::review_lines(outcome.lines, outcome.accepted, &artifacts) {
                self.say_sup(&event.ticket, line);
            }
        }
        // The conclusion is part of the conversation the person reads,
        // so a later "why?" has it. Only the supervisor's own words are
        // recorded: a worker's card stays a card in the board.
        let spoken = if outcome.accepted || outcome.returned {
            reply.verdict_line(&event, outcome.accepted)
        } else {
            reply.reply.message.trim().to_string()
        };
        if !spoken.is_empty() {
            self.conversation.record("sup", &spoken);
        }
        // `on_idle` runs the pass right after this, which is where the
        // tickets this round created or released are dispatched.
    }

    /// Post one line as the supervisor, durably when possible.
    ///
    /// The durable log is preferred because a verdict is board history;
    /// the local ring is the fallback for a scratch supervisor (a
    /// one-shot run, a refused socket) so the line still reaches CHAT.
    pub(super) fn say_sup(&mut self, ticket: &str, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        match self.client_command_ok(|client| client.note(ticket, &text)) {
            Ok(_) => self.persist(),
            Err(_) => self.note(text),
        }
    }

    /// Look for work nobody asked about: a finished card or a stuck
    /// session, reviewed once, within the ledger's budget.
    ///
    /// Runs only when the panel is otherwise quiet. A review started
    /// while a planner round is in flight would put two model calls on
    /// the same dialogue and let the second answer a question the first
    /// has not asked yet.
    ///
    /// `view` is the projection the caller already read for this tick,
    /// so picking a card costs no second round trip.
    pub(super) fn maybe_review(&mut self, view: &aish_supervisor::View) {
        // In daemon mode the resident daemon runs this round
        // (`supervisor_daemon::DaemonReview`): it owns the tickets and
        // sees every card whether or not a board is open — which is the
        // whole reason the round moved there. Reviewing here too would
        // bill two model calls for one card.
        if !self.reviews_here {
            return;
        }
        if self.planning.is_some()
            || self.compressing.is_some()
            || self.reviewing.is_some()
            || self.pending_request.is_some()
        {
            return;
        }
        let Some(event) = self.reviewer.next(view, unix_now()) else {
            // Nothing to spend now. Cards can still sit on the board,
            // and they do not get the same treatment:
            //
            // - A *budget-notice* card (`out of turn budget …`) carries
            //   no result at all — `card_is_budget_notice` exists
            //   precisely because there is nothing to judge. Once the
            //   review allowance is gone the supervisor has already
            //   narrowed and re-run it as far as its own budgets
            //   allow; parking it on a person would ask them to press
            //   retry on a deadlock the board has proven it cannot
            //   exit. Ending it here is the supervisor finishing the
            //   account, not overriding anyone: the CHAT line says
            //   what was tried and that the work is restartable.
            // - A **real result** card is delivered: the worker
            //   produced something, so the ticket is accepted and the
            //   line says what came back. Leaving it on the board
            //   would ask the person to re-read work the board already
            //   has, which is the nag this path exists to remove.
            if self.reviewer.exhausted() {
                self.deliver_pending(view);
            }
            return;
        };
        self.start_review(event);
    }

    /// Settle the cards the spent allowance left behind.
    ///
    /// A card with a result is *delivered*: the worker produced
    /// something, so the ticket is accepted (or, when it is not in a
    /// review stage, stopped) and CHAT says what came back — the
    /// report's own first line plus the paths its tools named. A card
    /// that only says "out of turn budget" has nothing to deliver and
    /// is closed with the line explaining that, exactly as before.
    ///
    /// The board stops asking here: no "留给你确认" line, because the
    /// person asked for the work, not for a second reading of it.
    pub(super) fn deliver_pending(&mut self, view: &aish_supervisor::View) {
        let pending = crate::app::deliverable_on_exhaustion(&self.reviewer, view);
        if pending.is_empty() {
            return;
        }
        let artifacts = self.artifacts_by_ticket();
        // The first non-empty sweep reports; later ticks keep retrying
        // the actions silently, so a lasting failure is told once
        // instead of on every frame.
        let report = self.budget_reported.claim();
        settle_deliverables(&pending, &artifacts, report, self);
    }

    /// The artifact paths each ticket's card named, by ticket id.
    ///
    /// Read from the console projection because the card's paths live
    /// on the session row, not on the review event: the event carries
    /// the report text, and the paths are what its tools touched.
    pub(super) fn artifacts_by_ticket(&self) -> std::collections::HashMap<String, Vec<String>> {
        let (_, console) = self.console_state();
        console
            .hub
            .into_iter()
            .filter_map(|session| {
                let card = session.card?;
                if card.artifacts.is_empty() {
                    return None;
                }
                Some((session.id, card.artifacts))
            })
            .collect()
    }

    /// The console's short name for `ticket`, minting one on first
    /// sight.
    pub(super) fn label(&self, ticket: &str) -> String {
        self.labels.lock().assign(ticket)
    }

    /// The ticket a console name stands for.
    ///
    /// AGENDA rows are named by their ticket id, so an id arrives here
    /// as often as a minted label; both resolve.
    pub(super) fn ticket_of_label(&self, label: &str) -> String {
        match self.labels.lock().ticket_of(label) {
            Some(ticket) => ticket.to_string(),
            None => label.to_string(),
        }
    }

    /// The SESSIONS name of a decision's ticket, or `supervisor` for a
    /// proposal raised outside any ticket.
    pub(super) fn session_name(&self, ticket: &str) -> String {
        if ticket.is_empty() {
            "supervisor".to_string()
        } else {
            self.label(ticket)
        }
    }
}

/// The sweep's side effects, through the same client seam every other
/// panel action uses.
impl DeliverySink for Hooks<'_> {
    fn stop(&mut self, ticket: &str) -> Result<(), String> {
        self.client_command_ok(|client| client.stop(ticket))
    }

    fn accept(&mut self, ticket: &str) -> Result<(), String> {
        self.client_command_ok(|client| client.accept(ticket))
    }

    fn note(&mut self, line: String) {
        Hooks::note(self, line);
    }

    fn persist(&mut self) {
        Hooks::persist(self);
    }
}

impl aish_tui::AppHooks for Hooks<'_> {
    fn snapshot(&self) -> aish_tui::Snapshot {
        let (view, console) = self.console_state();
        {
            // Labels are minted on first sight and never move; the map is
            // pruned here too, so a long-lived panel forgets sessions the
            // board no longer shows.
            let mut labels = self.labels.lock();
            labels.prime(&view, &console);
            labels.retain(|ticket| {
                console.sessions.iter().any(|row| row.ticket == ticket)
                    || view.rows().iter().any(|row| row.id == ticket)
                    || console.decisions.iter().any(|card| card.ticket == ticket)
            });
        }

        let live = console
            .sessions
            .iter()
            .filter(|row| !matches!(row.state, aish_supervisor::session::SessionState::Idle))
            .count();
        let needs_you = console
            .decisions
            .iter()
            .filter(|decision| decision.is_pending())
            .count();
        // The phase is read off the rounds actually in flight, not
        // guessed from the board: a planner round and a worker turn
        // look identical on the tickets, and only one of them is
        // waiting on the model.
        let phase = aish_tui::Phase::of(
            self.planning.is_some(),
            self.compressing.is_some(),
            self.reviewing.is_some(),
            console
                .sessions
                .iter()
                .any(|row| row.state == aish_supervisor::session::SessionState::Running),
        );

        let (agenda_items, agenda_hidden) = self.agenda(&view, &console);
        aish_tui::Snapshot {
            header: aish_tui::Header {
                phase,
                sessions_live: live,
                sessions_max: aish_supervisor::MAX_WORKERS,
                needs_you,
                // Scheduled work only: the verdict half is gone, so
                // the count and the rows cannot disagree.
                auto_total: console.schedule.len(),
                ctx_percent: self.conversation.percent(),
                // In daemon mode the daemon is the process that
                // dispatches, so its ladder is the only one that can
                // answer "who will run this ticket": the shell holds no
                // probe of its own there (`backends` is empty for
                // exactly that reason), and the header would otherwise
                // be blank on the default `auto` configuration.
                backends: if self.daemon_mode {
                    console.backends.clone()
                } else {
                    self.backends.clone()
                },
                clock: clock_now(),
            },
            timeline: self.timeline(&console),
            auto: self.auto_rows(&console),
            agenda: agenda_items,
            agenda_hidden,
            sessions: self.sessions(&console),
            watch: console.watch.iter().map(watch_row).collect(),
            proactive: proactive_view(&console.proactive),
        }
    }
    fn submit(&mut self, text: &str) -> Submission {
        if let Some(task) = text.strip_prefix("/delegate ") {
            return self.delegate(task);
        }
        // A review round reads the same conversation a planner round
        // would: starting one while another model call is on the
        // reactor makes the second answer a question the first has not
        // finished asking (§1.4 of the board spec). The refusal is the
        // same "one round at a time" rule the planner enforces.
        if self.busy() {
            // Queued, not refused: the panel consumes the draft
            // because the words now belong to the shell, and the turn
            // goes out on the first idle tick after the current round.
            // The line is in CHAT so the person can see it was taken.
            return match self.pending.push(text) {
                Ok(waiting) => {
                    self.note(format!("⏳ 已排队第 {waiting} 条，本轮结束后自动发送"));
                    self.acted = true;
                    Submission::Accepted(String::new())
                }
                Err(cap) => {
                    self.note(format!("▲ 排队已满（{cap} 条），本条未发送"));
                    Submission::Rejected(String::new())
                }
            };
        }
        let text = text.trim();
        if text.is_empty() {
            return Submission::Rejected(String::new());
        }
        // Same two gates the `;` prompt clears: InputGuard may refuse
        // the line outright, and the secret scanner rewrites whatever
        // it finds. Everything downstream — the dialogue, the archive,
        // the planner prompt and the memory store — sees only the
        // screened text, so there is no second place to remember to
        // redact.
        let screened = match self.screen(text) {
            Some(text) => text.trim().to_string(),
            // `screen` already said why in CHAT; the draft stays so
            // the person can edit it instead of retyping it.
            None => return Submission::Rejected(String::new()),
        };
        if screened.is_empty() {
            return Submission::Rejected(String::new());
        }
        let text = screened.as_str();
        // The person's own words are the only source of preferences
        // and environment facts this memory accepts: a planner turn
        // must not fill durable memory with things nobody asked to
        // keep. Only explicit forms count (`requested_facts`), and
        // the store redacts before it writes.
        let facts = aish_supervisor::memory::requested_facts(text);
        for (kind, fact) in facts {
            let _ = self.remember(
                kind,
                &fact,
                aish_supervisor::memory::MemorySource::Person,
                None,
            );
        }
        // CHAT shows the line at once; the dialogue records it when
        // the planner round starts, after any compression. Recording
        // it here would let a compression fold the question into the
        // summary and then send it again as "User request".
        self.push_notice(aish_tui::Who::You, text);
        self.goal = text.to_owned();
        // Compression first: the planner must read the summary, not
        // the turns it replaces (one ticket, one turn). A refused
        // summary leaves the dialogue untouched, so the only thing an
        // archive failure costs is the answer's latency.
        self.compression_rounds = 0;
        match self.conversation.begin_compression() {
            Some(compression) => self.start_compression(compression, text.to_owned()),
            None => self.start_planning(text.to_owned()),
        }
        // The line is the shell's now; the panel may consume the draft.
        Submission::Accepted(String::new())
    }

    fn on_idle(&mut self) -> bool {
        let before = self.current_view();
        // A compression that finished releases the request it was
        // holding and starts the planner round, so this runs before
        // the planner is polled.
        self.poll_compression();
        // A finished review installs its verdict before the pass runs:
        // accepting a ticket releases the plan steps that waited on
        // it, and those must be dispatchable in this same tick.
        self.poll_review();
        if let Some(result) = self.planning.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(reply) => Some(reply),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(_) => Some(Err("planner disconnected".into())),
        }) {
            self.planning = None;
            match result {
                Err(error) => {
                    self.note(format!("规划失败：{error}"));
                    // The next planner round reads this line, so the
                    // error has to be actionable in its own words: a
                    // model that only saw "plan rejected" would repeat
                    // the same plan. The remedy named here is the one
                    // the parser accepts.
                    self.conversation.record(
                                "sup",
                                &format!(
                                    "▲ planning failed: {error}; resubmit the plan with every depends_on pointing at a step id in this reply or an Agenda ticket id"
                                ),
                            );
                    // F5.4's other half: a plan that cannot be parsed
                    // must not eat the person's request. The goal
                    // becomes a single ticket — the same one-ticket
                    // path `/delegate` takes — so the work starts
                    // instead of stopping at a parse error. The id is
                    // separate from `/delegate`'s content hash so a
                    // later explicit re-delegation of the same words
                    // is still the person's own, distinct request.
                    self.fallback_single_ticket(&error);
                }
                Ok(planned) => {
                    let mut transcript = planned.transcript;
                    let from_tool = planned.tool_call.is_some();
                    let reply = planned.reply;
                    let result_reply = reply.clone();
                    let message = reply.message.clone();
                    let refused = reply.refused.clone();
                    let ignored_deps = reply.ignored_deps.clone();
                    let mut created_ids = Vec::new();

                    self.note(message.clone());
                    // Anything the reply asked for and did not get is
                    // said here, before the actions that did run: the
                    // person reads the turn top-down, and a refusal
                    // mentioned after the successes reads as a
                    // footnote to work it actually cancelled. These
                    // lines are host-authored, so they do not enter the
                    // model's wire history.
                    for line in &refused {
                        self.note(line.clone());
                    }
                    for line in &ignored_deps {
                        self.note(format!("▲ 已忽略未知依赖：{line}"));
                    }
                    // The tool result below reports what actually
                    // happened, so only action notes count.
                    let notices_before = self.notices.len();

                    for watch in reply.watches {
                        match self.client_command_ok(|client| {
                            client.propose_watch(&watch.spec, &watch.why)
                        }) {
                            Ok(_) => {
                                // The card is visible in the panel's
                                // approval column, but a reply is no
                                // longer required to carry prose, so
                                // CHAT still needs its own line: a
                                // proposal nobody noticed is the same
                                // as no proposal.
                                self.note(format!(
                                    "▲ 监视提议待批准：{} — {}",
                                    watch.spec.name, watch.why
                                ));
                                self.persist();
                            }
                            Err(error) => self.note(format!("监视提议失败：{error}")),
                        }
                    }
                    // Durable summaries the planner extracted from the
                    // request (preference/environment/focus) are
                    // written before the round ends, so a later turn
                    // or restart can recall what to watch and why. A
                    // draft that repeats the person's own words from
                    // this request keeps that provenance; only the
                    // model's paraphrase is attributed to the planner.
                    let thread = self.thread;
                    let mut remembered = 0usize;
                    let mut remember_errors = Vec::new();
                    for draft in &reply.remember {
                        let source = planner_memory_source(&draft.text, &self.goal);
                        match self.remember(draft.kind, &draft.text, source, Some(thread)) {
                            Ok(()) => remembered += 1,
                            Err(error) => {
                                let error = format!("{}: {error}", draft.kind.as_str());
                                self.note(format!("记忆保存失败：{error}"));
                                remember_errors.push(error);
                            }
                        }
                    }
                    if !reply.steps.is_empty() {
                        let thread = aish_supervisor::domain::ThreadKey(self.thread.to_owned());
                        let goal =
                            aish_supervisor::with_working_directory_hint(&self.goal, &self.cwd);
                        match self.client_command_ok(|client| {
                            client.accept_plan(&thread, &goal, &reply.steps)
                        }) {
                            Ok(ids) => {
                                created_ids = ids;
                                self.persist();
                                self.note(format!("新增 {} 项议程", created_ids.len()));
                            }
                            Err(error) => self.note(format!("提交失败：{error}")),
                        }
                    }
                    // Session operations run after the plan so a turn
                    // that both plans and prunes acts on the state the
                    // plan produced. Each one reports its own outcome: a
                    // refused stop must not be hidden behind the success
                    // of the resume before it, and a batch that was
                    // refused whole reports the refusal instead of
                    // pretending it ran.
                    if !reply.sessions.is_empty() {
                        self.apply_session_actions(&reply.sessions);
                    }
                    if !reply.unwatch.is_empty() {
                        self.apply_unwatch(&reply.unwatch);
                    }
                    // A schedule is the one action that outlives the
                    // turn, so it is registered last and reported on
                    // its own line: "scheduled every 30m" is a fact
                    // the person has to be able to see and undo.
                    if let Some(schedule) = reply.schedule {
                        self.apply_schedule(schedule);
                    }
                    // Cancellations run after registrations, so a turn
                    // that replaces one timer with another reports the
                    // final board rather than an order that only makes
                    // sense mid-turn.
                    if !reply.unschedule.is_empty() {
                        self.apply_unschedule(&reply.unschedule);
                    }

                    // The tool result now reports the application
                    // outcome, not a guess made before the actions ran.
                    let results: Vec<String> = self
                        .notices
                        .iter()
                        .skip(notices_before)
                        .map(|notice| notice.text.clone())
                        .collect();
                    let actual = crate::board_brain::planner_tool_result(
                        &result_reply,
                        &results,
                        &created_ids,
                        remembered,
                        &remember_errors,
                    );
                    if from_tool {
                        if let Some(last) = transcript.last_mut() {
                            if last.role == "tool" {
                                last.content = Some(aish_llm::MessageContent::Text(actual));
                            }
                        }
                        self.conversation.record_tool_messages(transcript);
                        // The human line already lives in the tool
                        // call's `message`; show it without replaying
                        // it as a second assistant wire message.
                        self.conversation.record_display("sup", &message);
                    } else {
                        self.conversation.record_tool_messages(transcript);
                        if !message.is_empty() {
                            self.conversation.record("sup", &message);
                        }
                    }
                    for line in &refused {
                        self.conversation.record_display("sup", line);
                    }
                    for line in &ignored_deps {
                        let text = format!("▲ 已忽略未知依赖：{line}");
                        self.conversation.record_display("sup", &text);
                    }
                }
            }
        }
        self.run_pass();
        let after = self.current_view();
        // Only after the pass: a ticket that just finished is the newest
        // thing to look at, and the ledger's reservation is what keeps
        // the 2 Hz tick from starting two rounds for one card.
        self.maybe_review(&after);
        // A line typed during the last round goes out now, one per
        // tick: the review above may have just taken the conversation
        // again, and the guard stays the one place that decides.
        let mut sent = false;
        if !self.busy() && !self.pending.is_empty() {
            if let Some(text) = self.pending.pop() {
                self.submit(&text);
                sent = true;
            }
        }
        let changed = before != after || self.acted || sent;
        self.acted = false;
        changed
    }

    fn new_task(&mut self, text: &str) -> Submission {
        self.submit(text)
    }

    fn decide(&mut self, card: &str, approve: bool) -> String {
        self.decide_scoped(
            card,
            approve,
            aish_supervisor::decision::ApprovalScope::Once,
        )
    }

    /// `y` (once) or `Y` (for the rest of this ticket) on a card.
    fn decide_scoped(
        &mut self,
        card: &str,
        approve: bool,
        scope: aish_supervisor::decision::ApprovalScope,
    ) -> String {
        // A mandatory human confirmation is one-shot; pressing `Y` on
        // such a card must not turn it into a reusable ticket grant.
        let requires_explicit = self
            .console_state()
            .1
            .decisions
            .iter()
            .any(|decision| decision.id == card && decision.requires_explicit_confirmation);
        let effective_scope =
            if requires_explicit && scope == aish_supervisor::decision::ApprovalScope::Ticket {
                aish_supervisor::decision::ApprovalScope::Once
            } else {
                scope
            };
        let verdict = match (approve, effective_scope) {
            (false, _) => "✗ 已拒绝",
            (true, aish_supervisor::decision::ApprovalScope::Ticket) => "✓ 已批准（本任务）",
            (true, aish_supervisor::decision::ApprovalScope::Once) => "✓ 已批准",
        };
        match self.client_command(|client| client.decide_scoped(card, approve, effective_scope)) {
            Ok(()) => {
                self.note(format!("{verdict} {card}"));
                // A verdict is one of the four facts this memory keeps:
                // "what did we decide about that tool" has to answer
                // after the card is gone. The tool and the reason come
                // from the card itself, never from the person's prose.
                if let Some(decision) = self
                    .console_state()
                    .1
                    .decisions
                    .iter()
                    .find(|decision| decision.id == card)
                {
                    let line = format!(
                        "{} {} — {}",
                        if approve { "approved" } else { "denied" },
                        decision.tool,
                        decision.why
                    );
                    let _ = self.remember(
                        aish_supervisor::memory::MemoryKind::Decision,
                        &line,
                        aish_supervisor::memory::MemorySource::Event,
                        None,
                    );
                }
                self.persist();
                // Deliver at once: the waiting worker is parked on this
                // answer, and a tick's delay reads as a stuck turn.
                self.run_pass();
            }
            Err(refusal) => self.note(format!("▲ {card} 无法答复：{refusal}")),
        }
        // Everything user-visible goes to CHAT through the shell's own
        // ring: a returned line is dropped by the next snapshot.
        String::new()
    }

    /// `x` in SIDE on a scheduled task: remove the timer.
    ///
    /// Reaches the same `unschedule` `/schedule unschedule` does, so
    /// the panel and the command line cannot disagree about which
    /// timers exist. A timer that is not there is reported as such:
    /// printing "removed" for a typo would leave the person watching
    /// a job that will still fire.
    fn unschedule(&mut self, id: &str) -> String {
        match self.client_command_ok(|client| client.unschedule(id)) {
            Ok(true) => {
                self.note(format!("◷ 已取消定时任务 {id}"));
                self.persist();
                self.run_pass();
            }
            Ok(false) => self.note(format!("▲ 没有 {id} 这个定时任务")),
            Err(refusal) => self.note(format!("▲ {id} 无法取消：{refusal}")),
        }
        String::new()
    }

    /// `x` in SIDE: stop the running worker.
    ///
    /// A session stop, not a ticket end: the turn is cancelled and the
    /// session stays on the board, resumable from its result card. Using
    /// the ticket-level `stop` here ended the row for good, so a person
    /// who stopped a mistaken turn had no way back to it.
    fn stop_session(&mut self, id: &str) -> String {
        let session = self.ticket_of_label(id);
        match self.client_command(|client| client.stop_session(&session)) {
            Ok(()) => {
                self.note(aish_i18n::t_with_args(
                    "shell.board.action_stopped",
                    &session_args(id),
                ));
                self.persist();
                self.run_pass();
            }
            Err(refusal) => self.note(aish_i18n::t_with_args(
                "shell.board.stop_failed",
                &session_args_err(id, &refusal),
            )),
        }
        String::new()
    }

    /// `d` in SIDE: remove the session for good.
    ///
    /// Not a stronger stop: the ticket, its durable row, its assignment
    /// history and its live row all go, with no tombstone, so there is
    /// nothing left to resume. The panel asked twice and said so; this
    /// side only has to name the label the person pressed and hand the
    /// ticket id to the same client a stop uses, so local and daemon
    /// mode land in one supervisor command.
    fn delete_session(&mut self, id: &str) -> String {
        let session = self.ticket_of_label(id);
        match self.client_command(|client| client.delete_session(&session)) {
            Ok(()) => {
                self.note(aish_i18n::t_with_args(
                    "shell.board.deleted_ok",
                    &session_args(id),
                ));
                self.persist();
                self.run_pass();
            }
            Err(refusal) => self.note(aish_i18n::t_with_args(
                "shell.board.deleted_fail",
                &session_args_err(id, &refusal),
            )),
        }
        String::new()
    }

    /// `r` in the hub: revive a settled session from its result card.
    fn revive_session(&mut self, id: &str) -> String {
        let session = self.ticket_of_label(id);
        match self.client_command_ok(|client| client.resume_session(&session)) {
            Ok(resumed) => {
                self.note(aish_i18n::t_with_args(
                    "shell.board.action_revived",
                    &session_args(&short_id(&resumed)),
                ));
                self.persist();
                self.run_pass();
            }
            Err(refusal) => self.note(aish_i18n::t_with_args(
                "shell.board.revive_failed",
                &session_args_err(id, &refusal),
            )),
        }
        String::new()
    }

    /// `a` on a `◆ 等回答` row: the answer the person typed reaches the
    /// worker through `Supervisor::answer` — the same `Answer` request
    /// the wire carries — and the next turn runs with it as its input.
    fn answer_session(&mut self, id: &str, text: &str) -> String {
        let session = self.ticket_of_label(id);
        match self.client_command(|client| client.answer(&session, text)) {
            Ok(()) => {
                self.note(aish_i18n::t_with_args(
                    "shell.board.action_answered",
                    &session_args(&short_id(&session)),
                ));
                self.persist();
                self.run_pass();
            }
            Err(refusal) => self.note(aish_i18n::t_with_args(
                "shell.board.answer_failed",
                &session_args_err(id, &refusal),
            )),
        }
        String::new()
    }

    /// The hub dialog's `i`: another turn in the same worker session.
    ///
    /// Goes through the client seam like every other panel action. The
    /// worker belongs to whoever owns the tickets — this process in
    /// local mode, the daemon in daemon mode — and the client is what
    /// reaches the right one. Reaching for `self.runtime` directly sent
    /// the message nowhere in daemon mode, because this process holds no
    /// handle to a worker the daemon spawned.
    fn converse_session(&mut self, id: &str, text: &str) -> bool {
        let session = self.ticket_of_label(id);
        let delivered = match self.client_command_ok(|client| client.converse(&session, text)) {
            Ok(delivered) => delivered,
            Err(refusal) => {
                self.note(aish_i18n::t_with_args(
                    "shell.board.answer_failed",
                    &session_args_err(id, &refusal),
                ));
                return false;
            }
        };
        if delivered {
            self.note(aish_i18n::t_with_args(
                "shell.board.action_conversed",
                &session_args(&short_id(&session)),
            ));
            self.persist();
            self.run_pass();
        }
        delivered
    }

    /// `a` on a `◆ 待验收` row: accept the finished work. Ends the
    /// ticket and releases its dependents — the same `Accept` the
    /// autonomous review runs, but from the person's hand.
    fn accept_session(&mut self, id: &str) -> String {
        let session = self.ticket_of_label(id);
        match self.client_command(|client| client.accept(&session)) {
            Ok(()) => {
                self.note(aish_i18n::t_with_args(
                    "shell.board.action_accepted",
                    &session_args(&short_id(&session)),
                ));
                self.persist();
                self.run_pass();
            }
            Err(refusal) => self.note(aish_i18n::t_with_args(
                "shell.board.accept_failed",
                &session_args_err(id, &refusal),
            )),
        }
        String::new()
    }

    /// How many acceptance criteria the ticket behind `id` promised.
    ///
    /// `a` accepts finished work, and the contract it is judged
    /// against lives on the ticket, not on the row: the board's label
    /// is one line, so the count has to travel with the acceptance
    /// reply or the person agrees to an unnamed job. The ticket row is
    /// the first source; a session whose ticket already left the board
    /// still carries the same contract on its result card. Neither
    /// means the host genuinely does not know — `None`, never a zero
    /// that would read as "no criteria".
    fn review_criteria(&self, id: &str) -> Option<usize> {
        let ticket = self.ticket_of_label(id);
        let (view, console) = self.console_state();
        if let Some(row) = view.rows().iter().find(|row| row.id == ticket) {
            return Some(row.acceptance.len());
        }
        console
            .hub
            .iter()
            .find(|session| session.id == ticket)
            .and_then(|session| session.card.as_ref())
            .map(|card| card.acceptance.len())
    }

    /// The hub inspector's `Output` section: the worker's recent lines.
    ///
    /// In daemon mode the ring lives on the daemon's side, so the read
    /// goes through the same client every other panel read uses; the
    /// in-process fallback reads the shared ring directly.
    fn output_tail(&self, id: &str) -> Vec<String> {
        let session = self.ticket_of_label(id);
        match self.client.as_ref() {
            Some(client) => client.output_tail(&session, aish_tui::hub::OUTPUT_TAIL),
            None => {
                let guard = self.output.lock();
                guard
                    .get(&session)
                    .map(|buf| {
                        buf.iter()
                            .rev()
                            .take(aish_tui::hub::OUTPUT_TAIL)
                            .rev()
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default()
            }
        }
    }

    /// The hub inspector's structured transcript.
    ///
    /// Same seam as `output_tail`: daemon mode reads the blocks the
    /// cached `View` carried, local mode the shared ring. The budget is
    /// the ring's own per-ticket cap, so opening a long session shows
    /// as much of it as the inspector can hold.
    fn output_blocks(&self, id: &str) -> Vec<aish_core::OutputBlock> {
        let session = self.ticket_of_label(id);
        match self.client.as_ref() {
            Some(client) => client.output_blocks(&session, aish_core::WORKER_BLOCK_LINES),
            None => {
                let guard = self.blocks.lock();
                guard
                    .get(&session)
                    .map(|ring| ring.iter().cloned().collect())
                    .unwrap_or_default()
            }
        }
    }

    /// The durable result card for the selected session, shown under
    /// Result / Acceptance / Artifacts in the agent hub inspector.
    fn output_result(&self, id: &str) -> Option<aish_tui::SessionResult> {
        let ticket = self.ticket_of_label(id);
        let (_, console) = self.console_state();
        console
            .hub
            .iter()
            .find(|session| session.id == ticket)
            .and_then(|session| session.card.as_ref())
            .map(|card| aish_tui::SessionResult {
                body: card.body.clone(),
                acceptance: card.acceptance.clone(),
                artifacts: card.artifacts.clone(),
            })
    }

    fn open_detail(&self, id: &str) -> Option<aish_tui::Detail> {
        let (view, console) = self.console_state();
        if let Some(decision) = console.decisions.iter().find(|card| card.id == id) {
            return Some(decision_detail(
                decision,
                &self.session_name(&decision.ticket),
            ));
        }
        if let Some(timer) = console.schedule.iter().find(|timer| timer.id == id) {
            // A timer's thread is not a board session; labeling it
            // here would mint a number nothing keeps alive.
            return Some(schedule_detail(timer, ""));
        }
        // SESSIONS rows are named by their minted label, so the id
        // arrives as `s1` and has to be resolved to the ticket behind
        // it before the table can be searched.
        let ticket = self.ticket_of_label(id);
        if let Some(row) = console.sessions.iter().find(|row| row.ticket == ticket) {
            // The durable half comes from the hub projection: a live
            // row cannot say what card the session left, and the
            // overlay is where a person checks exactly that before
            // resuming it.
            let hub = console.hub.iter().find(|session| session.id == ticket);
            return Some(session_detail(row, id, hub));
        }
        // A session with no live row (idle, done) still has a record,
        // and SESSIONS lists it: opening it must show that record
        // rather than "no details".
        if let Some(session) = console.hub.iter().find(|session| session.id == ticket) {
            let acceptance = view
                .rows()
                .iter()
                .find(|row| row.id == ticket)
                .map(|row| row.acceptance.as_slice())
                .unwrap_or(&[]);
            return Some(hub_session_detail(session, id, acceptance));
        }
        if let Some(row) = view.rows().iter().find(|row| row.id == id) {
            return Some(ticket_detail(row));
        }
        console
            .watch
            .iter()
            .find(|item| item.id == id)
            .map(watch_detail)
    }

    fn proactive_feedback(
        &mut self,
        signal: &str,
        kind: aish_tui::ProactiveFeedbackKind,
    ) -> String {
        let wire_kind = match kind {
            aish_tui::ProactiveFeedbackKind::Useful => {
                aish_supervisor::proactive::ProactiveFeedbackKind::Useful
            }
            aish_tui::ProactiveFeedbackKind::NotUseful => {
                aish_supervisor::proactive::ProactiveFeedbackKind::NotUseful
            }
            aish_tui::ProactiveFeedbackKind::NotNow => {
                aish_supervisor::proactive::ProactiveFeedbackKind::NotNow
            }
            aish_tui::ProactiveFeedbackKind::MuteCategory => {
                aish_supervisor::proactive::ProactiveFeedbackKind::MuteCategory
            }
            aish_tui::ProactiveFeedbackKind::UnmuteCategory => {
                aish_supervisor::proactive::ProactiveFeedbackKind::UnmuteCategory
            }
        };
        match self.client_command_ok(|client| client.proactive_feedback(signal, wire_kind.as_str()))
        {
            Ok(()) => {
                let line = aish_tui::text::proactive_feedback_ok(kind);
                self.note(line.clone());
                self.persist();
                line
            }
            Err(error) => {
                let line = aish_tui::text::proactive_feedback_failed(&error);
                self.note(line.clone());
                line
            }
        }
    }
}

/// The three review commands, over the same client a key press uses.
///
/// Local and daemon mode both land in one supervisor command, so a
/// verdict cannot mean one thing on the panel and another over a socket.
/// The in-process fallback exists for the same reason it does everywhere
/// else: a scratch supervisor (no daemon, no socket) still reviews.
struct ClientReviewSink<'a> {
    client: Option<Arc<dyn crate::supervisor_client::SupervisorClient>>,
    supervisor: &'a Arc<aish_supervisor::Supervisor>,
    output: &'a WorkerOutput,
    cwd: &'a str,
}

impl ClientReviewSink<'_> {
    fn with<T>(
        &self,
        action: impl FnOnce(
            &dyn crate::supervisor_client::SupervisorClient,
        ) -> Result<T, crate::supervisor_client::ClientError>,
    ) -> Result<T, String> {
        match &self.client {
            Some(client) => action(client.as_ref()).map_err(|e| e.to_string()),
            None => action(&crate::supervisor_client::InProcessClient::new(
                Arc::clone(self.supervisor),
                Arc::clone(self.output),
            ))
            .map_err(|e| e.to_string()),
        }
    }
}

impl crate::board_review::ReviewSink for ClientReviewSink<'_> {
    fn accept(&self, ticket: &str) -> Result<(), String> {
        self.with(|client| client.accept(ticket))
    }

    fn send_back(&self, ticket: &str, text: &str) -> Result<(), String> {
        self.with(|client| client.say(ticket, text))
    }

    fn plan(
        &self,
        thread: &str,
        goal: &str,
        steps: &[aish_supervisor::PlanStep],
    ) -> Result<Vec<String>, String> {
        let thread = aish_supervisor::domain::ThreadKey(thread.to_owned());
        let goal = aish_supervisor::with_working_directory_hint(goal, self.cwd);
        self.with(|client| client.accept_plan(&thread, &goal, steps))
    }

    fn accept_review(
        &self,
        event: &crate::board_review::ReviewEvent,
        card_acceptance: Vec<String>,
    ) -> Result<(), String> {
        // The resident daemon owns its tickets and the panel does not
        // review in daemon mode; only the in-process supervisor has a
        // card here to update atomically.
        if self.client.is_some() {
            return self.accept(&event.ticket);
        }
        crate::board_review::accept_review_on(self.supervisor.as_ref(), event, card_acceptance)
    }
}
