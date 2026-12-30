use super::*;

impl AishShell {
    /// Run the fullscreen supervisor UI until the user leaves it.
    ///
    /// The alternate screen is entered and left inside `aish_tui::run`, so the
    /// user's scrollback comes back untouched. This is a pure view: it reads
    /// the supervisor's projection and never mutates shell state.
    pub(super) fn run_fullscreen_mode(&mut self) {
        self.run_fullscreen_mode_with_proactive(false);
    }

    /// Run the fullscreen supervisor UI, optionally opening the proactive
    /// panel before the first frame.
    ///
    /// `/proactive` enters the same supervisor view with the proactive overlay
    /// already open; closing that overlay returns to the supervisor console,
    /// and only `Ctrl+C` returns to the shell.
    pub(super) fn run_fullscreen_mode_with_proactive(&mut self, open_proactive: bool) {
        // Shift+Tab must answer with a friendly line rather than a crash or a
        // silent no-op when the feature is switched off: the board is the
        // supervisor's view, and there is nothing to view — nor any daemon to
        // spawn — while `supervisor.enabled` is false. Say where to turn it
        // back on and why data stays safe (tickets are persisted, not
        // dropped).
        if !self.config.supervisor_enabled() {
            println!("{}", theme::warning(&t("shell.supervisor.disabled_hint")));
            println!("{}", theme::faint(&t("shell.supervisor.disabled_open")));
            return;
        }
        let daemon_mode = self.supervisor_client.is_some();
        let runtime = self.supervisor_runtime.clone();
        if !daemon_mode && runtime.is_none() {
            tracing::warn!("fullscreen UI needs the supervisor runtime; none was built");
            return;
        }
        let handle = match self.tokio_runtime_for_ui.clone() {
            Some(handle) => handle,
            None => {
                tracing::warn!("fullscreen UI needs the tokio runtime; none was built");
                return;
            }
        };
        // The local ladder, built only when a local executor will use it. In
        // daemon mode the daemon dispatches and publishes its own ladder on
        // `View`, so a probe here would be a second, unused answer — and with
        // `AISH_AGENT_PREFLIGHT=1` a *billable* one, because the opt-in runs
        // every agent found once.
        let agents: Option<Arc<aish_supervisor::escalate::EscalatingExecutor>> = if daemon_mode {
            None
        } else {
            // The local ladder writes into this shell's own rings, so an
            // in-process panel shows an external agent's transcript exactly as
            // it shows the shell worker's.
            let agents = Arc::new(
                aish_supervisor::escalate::EscalatingExecutor::probe(self.supervisor_work_root())
                    .with_blocks(self.worker_blocks.clone())
                    .with_output(self.worker_output.clone()),
            );
            // The approval policy reaches the external rung as a permission
            // level: these processes cannot ask, so `ask`/`off` must mean
            // read-only there.
            aish_supervisor_exec::apply_agent_consent(&agents, &self.config);
            Some(agents)
        };
        let executor: Arc<dyn aish_supervisor::Executor> = if daemon_mode {
            Arc::new(aish_supervisor::daemon::NoopExecutor)
        } else {
            let base = Arc::new(self.ai_handler.worker_session());
            Arc::new(
                aish_supervisor_exec::apply_autonomy(
                    DetachedExecutor::new(
                        Arc::clone(&base),
                        Arc::new(self.ai_handler.worker_tools_for_ui()),
                        handle.clone(),
                        self.supervisor_work_root(),
                        // Present exactly when this branch is: see `agents`.
                        agents
                            .clone()
                            .expect("a local executor always has a local ladder"),
                        Arc::new(self.ai_handler.read_only_tools()),
                        self.worker_output.clone(),
                        Some(Arc::new(aish_supervisor::approvals::SupervisorApprovals {
                            supervisor: self.supervisor.clone(),
                            timeout: self.config.supervisor.stall_timeout(),
                        })),
                    ),
                    &self.config,
                    base,
                    handle.clone(),
                )
                .with_worker_memory(self.supervisor_memory.clone())
                .with_blocks(self.worker_blocks.clone())
                .with_sessions(self.supervisor.sessions())
                .with_session_generations(self.supervisor.session_generations())
                // Only the in-process supervisor has a local runtime to
                // register process workers with; daemon mode's pass loop lives
                // in the daemon and registers there.
                .with_optional_runtime(runtime.clone()),
            )
        };
        let _ = &self.ai_handler;
        // Daemon mode has no local runtime: the pass loop lives in the daemon.
        // `Hooks.runtime` must still name something; with `daemon_mode` true
        // `run_pass` never touches it, so an empty runtime satisfies the type.
        static DAEMON_PANEL_RUNTIME: LazyLock<Arc<aish_supervisor::Runtime>> =
            LazyLock::new(|| {
                Arc::new(aish_supervisor::Runtime::new(std::sync::Arc::new(
                    aish_supervisor::Supervisor::new(),
                )))
            });
        let runtime_ref: &Arc<aish_supervisor::Runtime> = match runtime.as_ref() {
            Some(runtime) => runtime,
            None => &DAEMON_PANEL_RUNTIME,
        };
        // The archive for compressed dialogue lives in the session database,
        // next to the transcript but in its own table: a summary may only
        // replace turns once they are written there (§1.2 of the board spec).
        // Attaching is idempotent, so re-opening the panel reuses the handle.
        if !self.board_conversation.has_archive() {
            let archive: Option<Arc<dyn crate::board_brain::ArchiveSink>> =
                crate::board_archive::SupervisorArchive::open(
                    self.config
                        .session_db_path
                        .as_ref()
                        .map(|path| std::path::Path::new(path)),
                    self.transcript_session.clone(),
                )
                .map(|archive| archive as Arc<dyn crate::board_brain::ArchiveSink>);
            if archive.is_none() {
                tracing::warn!(
                    "supervisor dialogue archive unavailable; the panel will not compress"
                );
            }
            self.board_conversation.attach_archive(archive);
        }

        let hooks = Hooks {
            supervisor: std::sync::Arc::clone(&self.supervisor),
            runtime: Arc::clone(runtime_ref),
            daemon_mode,
            client: self.supervisor_client.clone(),
            conversation: &mut self.board_conversation,
            pending: crate::board_brain::PendingInputs::default(),
            planning: None,
            compressing: None,
            pending_request: None,
            compression_rounds: 0,
            // `supervisor.autonomy: off` means nothing acts without a person, so
            // an autonomous round would contradict the setting. `ask` still
            // reviews: the person is already asked about risky tool calls, and
            // summarising a finished result authorizes nothing.
            reviewer: crate::board_review::ReviewLedger::with_enabled(!matches!(
                self.config.supervisor.autonomy,
                aish_config::SupervisorAutonomy::Off
            )),
            // The daemon owns the tickets and runs the round itself, so this
            // panel must not also spend a review per card. Local mode has no
            // daemon and is the one place the panel reviews.
            reviews_here: !daemon_mode,
            budget_reported: ReportOnce::default(),
            reviewing: None,
            goal: String::new(),
            reactor: handle,
            handler: &self.ai_handler,
            executor: &executor,
            // The local ladder. Daemon mode has none by construction (the
            // probe is skipped there), and the snapshot reads the daemon's own
            // chain instead.
            backends: agents
                .as_ref()
                .map(|agents| agents.backend_chain())
                .unwrap_or_default(),
            notices: Vec::new(),
            thread: self.session_uuid.as_str(),
            cwd: self.state.cwd.clone(),
            memory: self.supervisor_memory.clone(),
            labels: &self.supervisor_labels,
            proactive_card_signals: &self.proactive_card_signals,
            acted: false,
            store: self.supervisor_store.clone(),
            write_fault: self.supervisor_write_fault.as_ref(),
            store_guard: self.supervisor_store_guard.as_ref(),
            output: self.worker_output.clone(),
            blocks: self.worker_blocks.clone(),
            stall_timeout: self.config.supervisor.stall_timeout(),
            max_attempts: self.config.supervisor.max_attempts,
            enabled: self.config.supervisor_enabled(),
            // The prompt's own guard and scanner, borrowed rather than
            // rebuilt: one policy, one rule set, so the panel cannot drift
            // from what the `;` path enforces.
            input_guard: &self.input_guard,
            scanner: self.security_manager.secret_scanner(),
        };
        let result = if open_proactive {
            aish_tui::run_proactive(hooks)
        } else {
            aish_tui::run(hooks)
        };
        if let Err(err) = result {
            tracing::warn!(%err, "fullscreen supervisor UI failed");
        }
    }

    pub(super) fn show_expand_panel(&self) {
        // Clone data out of the mutex before running the blocking TUI panel,
        // so the EscWatcher thread can still acquire the lock.
        let records: Vec<crate::expand_history::ExpandRecord> = {
            let history = self.expand_history.lock().unwrap();
            if history.is_empty() {
                return;
            }
            history.clone_records()
        };
        let history_records: Vec<aish_ui::HistoryRecord> = records
            .iter()
            .map(|r| aish_ui::HistoryRecord {
                command: r.command.clone(),
                line_count: r.line_count,
                time: r.time.clone(),
            })
            .collect();
        let mut panel_args = std::collections::HashMap::new();
        panel_args.insert("count".into(), history_records.len().to_string());
        let title = aish_i18n::t_with_args("shell.panel.history_title", &panel_args);
        let panel = aish_ui::HistoryPanel::new(&title, history_records)
            .with_footer_hint(aish_i18n::t("shell.panel.history_footer"))
            .with_lines_label(aish_i18n::t("shell.panel.lines_label"));
        if let Ok(aish_ui::PanelOutcome::Submitted(outcome)) =
            aish_ui::PanelRuntime::new().run(panel)
        {
            let idx = outcome.selected_index.min(records.len().saturating_sub(1));
            let rec = &records[idx];
            let mut expand_args = std::collections::HashMap::new();
            expand_args.insert("command".into(), rec.command.clone());
            expand_args.insert("count".into(), rec.line_count.to_string());
            let title = aish_i18n::t_with_args("shell.panel.expand_title", &expand_args);
            let expand = aish_ui::ExpandPanel::with_footer(
                &title,
                &rec.output,
                aish_i18n::t("shell.panel.expand_footer"),
            );
            let _ = aish_ui::PanelRuntime::new().run(expand);
        }
    }

    /// Show inline slash command popup with real-time filtering.
    pub(super) fn run_slash_input_session(&self, prompt: &str) -> aish_ui::SlashInputOutcome {
        let group_labels: Vec<String> = crate::readline::SlashGroup::ALL
            .iter()
            .map(|g| aish_i18n::t(&format!("shell.slash_group.{}", g.key())))
            .collect();
        let entries: Vec<aish_ui::SlashCommandEntry> = crate::readline::SLASH_COMMANDS
            .iter()
            .map(|c| {
                let cmd = c
                    .name
                    .strip_prefix('/')
                    .expect("slash commands must start with /");
                aish_ui::SlashCommandEntry {
                    name: c.name.to_string(),
                    desc: aish_i18n::t(&format!("shell.slash.{cmd}")),
                    keywords: c.keywords.iter().map(|s| s.to_string()).collect(),
                    group_index: crate::readline::SlashGroup::ALL
                        .iter()
                        .position(|g| *g == c.group)
                        .unwrap_or(0),
                    fill_only: matches!(c.enter, crate::readline::EnterPolicy::Fill),
                    status: Some(self.slash_command_status(c.name)),
                }
            })
            .collect();
        let session = aish_ui::SlashInputSession::new(entries, group_labels, prompt.to_string());
        // When triggered by Tab on a `/` prefix, pre-fill the popup with
        // the text the user had already typed.
        let session = {
            let prefill = crate::readline::take_slash_prefill();
            if prefill.is_empty() {
                session
            } else {
                session.with_input(prefill)
            }
        };
        session
            .run()
            .unwrap_or(aish_ui::SlashInputOutcome::Cancelled(String::new()))
    }

    /// Availability of one slash command right now. Unavailable commands
    /// stay visible (greyed) with a localized reason instead of disappearing.
    pub(super) fn slash_command_status(&self, name: &str) -> aish_ui::SlashCommandStatus {
        let disabled_reason: Option<String> = match name {
            "/diagnose" if !self.state.can_correct_error => Some(aish_i18n::t(
                "shell.slash_status.reason_diagnose_no_failure",
            )),
            "/audit" if self.audit_store.is_none() => {
                Some(aish_i18n::t("shell.slash_status.reason_audit_disabled"))
            }
            "/undo" | "/rollback" => {
                let count = self
                    .snapshot_store
                    .lock()
                    .map(|store| store.history_len())
                    .unwrap_or(0);
                if count == 0 {
                    Some(aish_i18n::t("shell.slash_status.reason_undo_empty"))
                } else {
                    // Enabled rows carry a live count instead of a reason.
                    let mut args = std::collections::HashMap::new();
                    args.insert("count".to_string(), count.to_string());
                    let status_text =
                        aish_i18n::t_with_args("shell.slash_status.undo_count", &args);
                    return aish_ui::SlashCommandStatus {
                        enabled: true,
                        status_text,
                        reason: String::new(),
                    };
                }
            }
            "/plan" => {
                // Issue #473: the plan row shows the current mode live.
                let phase = self.ai_handler.plan_phase();
                let status_text = match phase {
                    aish_core::types::PlanPhase::Planning => {
                        aish_i18n::t("shell.slash_status.plan_planning")
                    }
                    aish_core::types::PlanPhase::Normal => {
                        aish_i18n::t("shell.slash_status.plan_normal")
                    }
                };
                return aish_ui::SlashCommandStatus {
                    enabled: true,
                    status_text,
                    reason: String::new(),
                };
            }
            "/readonly" => {
                let active = self.ai_handler.write_policy() == aish_llm::WritePolicy::ReadOnly;
                let status_text = if active {
                    aish_i18n::t("shell.slash_status.readonly_active")
                } else {
                    aish_i18n::t("shell.slash_status.readonly_normal")
                };
                return aish_ui::SlashCommandStatus {
                    enabled: true,
                    status_text,
                    reason: String::new(),
                };
            }
            "/live_sessions" | "/kill_live_sessions" if !self.config.pty_daemon_enabled => Some(
                aish_i18n::t("shell.slash_status.reason_pty_daemon_disabled"),
            ),
            _ => None,
        };
        match disabled_reason {
            Some(reason) => aish_ui::SlashCommandStatus {
                enabled: false,
                status_text: String::new(),
                reason,
            },
            None => aish_ui::SlashCommandStatus::available(),
        }
    }

    /// Run the `@path` file-mention popup, seeded with the readline state
    /// captured by `AtFileHandler`. `line` is the buffer without `@`;
    /// `at_pos` is where `@` was about to be inserted.
    pub(super) fn run_file_mention_session(
        &self,
        prompt: &str,
        line: &str,
        at_pos: usize,
    ) -> aish_ui::FileMentionOutcome {
        let prefix = line[..at_pos].to_string();
        let cwd = std::path::PathBuf::from(&self.state.cwd);
        let session = aish_ui::FileMentionSession::new(&cwd, prompt.to_string(), prefix);
        session
            .run()
            .unwrap_or(aish_ui::FileMentionOutcome::Cancelled)
    }
}
