use super::*;

impl AishShell {
    /// Run the main REPL loop.
    pub fn run(&mut self) -> aish_core::Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;

        // MCP: connect servers on the shell's runtime in the background, and
        // remember the handle so `/mcp reload|reconnect` can block on it.
        if let Some(manager) = self.mcp_manager.clone() {
            manager.start(runtime.handle());
        }
        self.mcp_runtime = Some(runtime.handle().clone());

        // With a live runtime, re-sync the MCP tool set: servers configured
        // with `expose: tools` get their per-tool schemas here (the catalogue
        // is fetched with a short bounded wait), and everything else stays as
        // registered during construction.
        if self.mcp_manager.is_some() {
            self.sync_mcp_tools();
        }

        // Set up SIGTERM handler for graceful shutdown
        let sigterm_exit = Arc::new(AtomicBool::new(false));
        let sigterm_flag = sigterm_exit.clone();
        let mcp_for_sigterm = self.mcp_manager.clone();
        runtime.spawn(async move {
            let mut sigterm_stream =
                match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                    Ok(s) => s,
                    Err(_) => return,
                };
            sigterm_stream.recv().await;
            sigterm_flag.store(true, Ordering::SeqCst);
            // Best-effort: close MCP connections and kill child processes
            // before the process exits. Runs in the background so the signal
            // handler never blocks.
            if let Some(manager) = mcp_for_sigterm {
                manager.shutdown().await;
            }
        });
        // omp-style async update check: fire-and-forget, never blocks startup.
        let update_notice = Arc::new(parking_lot::Mutex::new(
            crate::update_check::UpdateNotice::Pending,
        ));
        if self.config.check_update_on_startup
            && std::io::IsTerminal::is_terminal(&std::io::stdout())
        {
            let notice = update_notice.clone();
            let current = self.version.clone();
            runtime.handle().spawn(async move {
                let res = tokio::task::spawn_blocking(move || {
                    crate::update_check::probe_update(&current)
                })
                .await;
                *notice.lock() = match res {
                    Ok(Some(info)) => crate::update_check::UpdateNotice::Available(info),
                    _ => crate::update_check::UpdateNotice::Done,
                };
            });
        }

        // Build the shared AutoSuggest engine up here, before ShellReadline::new.
        let autosuggest = Arc::new(Mutex::new(crate::autosuggest::AutoSuggest::new(5000)));
        let runtime_handle = runtime.handle().clone();

        // Restore durable state first: the runtime's report hook needs the
        // store, so the store has to exist before the runtime is built.
        //
        // Daemon mode skips all of it: the resident daemon owns supervisor.db,
        // and two writers on one SQLite file is corruption waiting to happen.
        //
        // Local mode is not automatically the only writer either. A second
        // shell, a daemon that lost its socket, or a leftover process all want
        // the same file, and `Store::save` rewrites every table: the loser of
        // that race erases the winner's tickets and approval cards. So the
        // in-process supervisor only gets a store handle after taking an
        // exclusive lease on the file, and only after a *complete* read — a
        // partial read must never be written back over the rows it did not see.
        let supervisor_mode = self.config.supervisor.mode();
        // The master switch decides before the mode does: a disabled feature
        // neither discovers nor spawns a daemon, so the shell keeps no client
        // and no local runtime below.
        self.supervisor_client = if self.config.supervisor_enabled() {
            self.build_supervisor_client(supervisor_mode)
        } else {
            None
        };
        let daemon_mode = self.supervisor_client.is_some();
        if daemon_mode {
            tracing::info!("supervisor: resident daemon owns ticket state");
        } else if self.supervisor_spawn_unconfirmed {
            // A spawn that never answered: the safest reading is "a daemon may
            // own this store any moment". Memory-only, and say so.
            tracing::warn!("supervisor: unconfirmed daemon; keeping this board in memory");
            if crate::animation::animation_allowed() {
                println!("{}", theme::warning(&unconfirmed_daemon_notice()));
                let _ = io::stdout().flush();
            }
        } else if let Some(notice) = self.open_local_supervisor_store() {
            // A non-interactive caller wants the answer and nothing else; the
            // notice is for the person at the terminal.
            if crate::animation::animation_allowed() {
                println!("{}", notice.render());
                let _ = io::stdout().flush();
            }
        }

        // The resident supervisor. A pass runs inline at each prompt iteration
        // and on every panel tick, so persistent work advances whether or not
        // the user types.
        //
        // In daemon mode the whole local runtime is skipped: the daemon's pass
        // loop advances tickets, and a local pass would start duplicate worker
        // turns for effects the daemon already dispatched.
        //
        // The report hook saves whenever a worker finishes: the shell is
        // blocked on input at that moment, so nothing else would, and a
        // finished turn would otherwise sit in memory until the next keystroke.
        let hook: Arc<dyn Fn() + Send + Sync> = {
            let store_for_hook = self.supervisor_store.clone();
            let supervisor_for_hook = std::sync::Arc::clone(&self.supervisor);
            let fault = Arc::clone(&self.supervisor_write_fault);
            let guard = Arc::clone(&self.supervisor_store_guard);
            Arc::new(move || {
                // A daemon that took the store over must not be overwritten by
                // a worker finishing in this process either.
                if !guard.writable() {
                    return;
                }
                if let Some(store) = store_for_hook.as_ref() {
                    match supervisor_for_hook.save(store) {
                        Ok(()) => fault.clear(),
                        Err(err) => {
                            // Only latch here: this runs on a worker thread, and
                            // printing from it would land in the middle of the
                            // prompt. The prompt loop's own persist runs on the
                            // next iteration and reports the latch once, with
                            // the prompt free to redraw.
                            fault.record();
                            tracing::debug!(%err, "failed to persist after a worker report");
                        }
                    }
                }
            })
        };
        if daemon_mode {
            self.supervisor_runtime = None;
        } else {
            self.supervisor_runtime = Some(Arc::new(
                aish_supervisor::Runtime::new(std::sync::Arc::clone(&self.supervisor))
                    .with_report_hook(hook),
            ));
        }
        self.tokio_runtime_for_ui = Some(runtime.handle().clone());

        let inline_ai: Option<Arc<crate::inline_completion::InlineCompleter>> = {
            let cfg = &self.config.inline_completion;
            if !cfg.enabled {
                None
            } else {
                let llm_client = Arc::new(
                    aish_llm::LlmClient::new(
                        &self.config.api_base,
                        &self.config.api_key,
                        &self.config.model,
                    )
                    .with_opencode_session_id(Some(format!("ses_{}", self.session_uuid))),
                );
                let provider = crate::inline_completion::build_default_provider(
                    llm_client,
                    cfg.disable_thinking,
                    cfg.enforce_json,
                );
                let completer = crate::inline_completion::InlineCompleter::new(
                    provider,
                    autosuggest.clone(),
                    cfg.clone(),
                    runtime_handle,
                );
                let supported = inline_completion_supported(&self.config);
                completer.set_supported(supported);
                if !supported {
                    tracing::info!(
                        "inline_completion disabled for the current protocol/key; it re-enables after /setup selects a supported endpoint"
                    );
                }
                Some(completer)
            }
        };

        // Store inline_ai on self so `/model` can update its model at runtime.
        self.inline_ai = inline_ai.clone();

        // Initialize readline with history, tab completion, and line editing
        let mut rl = ShellReadline::new(
            self.pty.clone(),
            self.mcp_completion_names.clone(),
            autosuggest,
            inline_ai,
            self.config.history_size,
            self.config.auto_suggest,
        )
        .map_err(|e| {
            let mut args = std::collections::HashMap::new();
            args.insert("error".to_string(), e.to_string());
            aish_core::AishError::Config(t_with_args("shell.readline_init_failed", &args))
        })?;

        // Load history from default location
        let history_path = dirs::data_local_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("aish")
            .join("history.txt");
        if let Some(parent) = history_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        rl.load_history(&history_path);

        // Load recent history from SQLite across all sessions
        if let Some(ref store) = self.session_store {
            if let Ok(sessions) = store.list_sessions(5) {
                for session in sessions.iter() {
                    if let Ok(entries) = store.get_history(&session.session_uuid, 200) {
                        for entry in entries.iter().rev() {
                            rl.add_history_entry(&entry.command);
                        }
                    }
                }
            }
        }

        self.set_phase(ShellPhase::Editing);

        loop {
            if self.state.should_exit {
                break;
            }
            if sigterm_exit.load(Ordering::SeqCst) {
                break;
            }

            // Drain the one-shot update notice once the background probe lands.
            {
                let drained = {
                    let mut guard = update_notice.lock();
                    std::mem::replace(&mut *guard, crate::update_check::UpdateNotice::Done)
                };
                if let crate::update_check::UpdateNotice::Available(info) = drained {
                    prompt::print_update_available(&info.latest);
                    let _ = io::stdout().flush();
                }
            }

            // Periodic live-session resource check: warn when another
            // detached session hogs CPU or memory.
            self.check_live_session_resources();

            // One resident pass per prompt iteration: drain effects, start or
            // report workers, then read the next line. Running it here rather
            // than on a background thread is what lets a worker borrow the AI
            // handler, which is neither `Send` nor `Sync`.
            //
            // Daemon mode skips this: the daemon's own pass loop advances the
            // tickets, and dispatching the same effects twice would run every
            // worker turn twice.
            //
            // A disabled supervisor skips it as well: no dispatch, no
            // watchdog, no store writes — the in-memory state (if any) stays
            // frozen until the feature is re-enabled.
            if !daemon_mode && self.config.supervisor_enabled() {
                if let Some(supervisor_runtime) = self.supervisor_runtime.clone() {
                    // Worker output is the only liveness signal between a
                    // dispatch and its report, so the watchdog's clock advances
                    // from the rings the executors already write into — before
                    // the reap, so a turn that just printed is not reaped. Both
                    // are observed: a worker streaming tool calls moves the
                    // block ring even when no new line is retained.
                    self.supervisor.observe_output(&self.worker_output);
                    self.supervisor.observe_blocks(&self.worker_blocks);
                    // The watchdog, from the same config the daemon reads: a
                    // worker that has gone quiet past the stall timeout is
                    // stopped and relaunched instead of spinning forever.
                    let supervisor_config = &self.config.supervisor;
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let reaped = self.supervisor.reap_stalled(
                        now,
                        supervisor_config.stall_timeout(),
                        supervisor_config.max_attempts,
                    );
                    if !reaped.is_empty() {
                        tracing::warn!(tickets = ?reaped, "supervisor: reaped stalled tickets");
                    }
                    // Same executor as the panel: one code path means the
                    // unexecuted-tool-call check applies whether work was
                    // started from the prompt or from inside the fullscreen UI.
                    let base = Arc::new(self.ai_handler.worker_session());
                    let agents = Arc::new(
                        aish_supervisor::escalate::EscalatingExecutor::probe(
                            self.supervisor_work_root(),
                        )
                        .with_blocks(self.worker_blocks.clone())
                        .with_output(self.worker_output.clone()),
                    );
                    // One policy for both worker kinds: see
                    // `apply_agent_consent`.
                    aish_supervisor_exec::apply_agent_consent(&agents, &self.config);
                    let executor: Arc<dyn aish_supervisor::Executor> = Arc::new(
                        aish_supervisor_exec::apply_autonomy(
                            DetachedExecutor::new(
                                Arc::clone(&base),
                                Arc::new(self.ai_handler.worker_tools_for_ui()),
                                runtime.handle().clone(),
                                self.supervisor_work_root(),
                                agents,
                                Arc::new(self.ai_handler.read_only_tools()),
                                self.worker_output.clone(),
                                Some(Arc::new(aish_supervisor::approvals::SupervisorApprovals {
                                    supervisor: self.supervisor.clone(),
                                    timeout: supervisor_config.stall_timeout(),
                                })),
                            ),
                            &self.config,
                            base,
                            runtime.handle().clone(),
                        )
                        .with_worker_memory(self.supervisor_memory.clone())
                        .with_blocks(self.worker_blocks.clone())
                        .with_sessions(self.supervisor.sessions())
                        .with_session_generations(self.supervisor.session_generations())
                        .with_optional_runtime(Some(Arc::clone(&supervisor_runtime))),
                    );
                    supervisor_runtime.pass_detached(executor);
                }
                self.persist_supervisor();
            }

            // Prompt reminder: one yellow line, only when something new needs a
            // person. Running work is not a request for anything and stays in
            // the panel; each item is announced once, and the line names the
            // panel because that is the only front end that can act on it.
            //
            // The HUD is a projection of the supervisor, so it must not depend
            // on which process owns it: local mode used to print nothing, which
            // made the one place a person sees background work disappear
            // exactly when the daemon was not running.
            let hud_client = self.supervisor_client.clone().unwrap_or_else(|| {
                std::sync::Arc::new(crate::supervisor_client::InProcessClient::new(
                    std::sync::Arc::clone(&self.supervisor),
                    std::sync::Arc::clone(&self.worker_output),
                ))
            });
            if let Some(line) =
                crate::supervisor_hud::refresh(hud_client.as_ref(), &self.supervisor_labels)
            {
                println!("{}", theme::warning(&line));
            }

            // Render prompt and read input via rustyline
            let mode = match self.ai_handler.plan_phase() {
                aish_core::PlanPhase::Planning => "plan",
                aish_core::PlanPhase::Normal
                    if self.ai_handler.write_policy() == aish_llm::WritePolicy::ReadOnly =>
                {
                    "readonly"
                }
                aish_core::PlanPhase::Normal => "aish",
            };
            let recording = self
                .shared_recorder
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some();
            let prompt_str = prompt::render_prompt(
                &self.state.cwd,
                &self.config.model,
                self.state.last_exit_code,
                mode,
                recording,
                self.config.prompt_style.as_deref(),
                self.ai_handler.reasoning_effort(),
            );
            // Record prompt output if recording is active.
            // \r\x1b[2K clears the current line so re-rendered prompts
            // overwrite the previous one instead of appending after it.
            {
                crate::recorder::shared_record_output(
                    &self.shared_recorder,
                    &format!("\r\x1b[2K{}", prompt_str),
                );
            }
            if let Some(bridge) = &self.agent_bridge {
                bridge.set_prompt_idle(true);
            }
            let read_result = rl.read_line(&prompt_str);
            if let Some(bridge) = &self.agent_bridge {
                bridge.set_prompt_idle(false);
            }
            let input = match read_result {
                Ok(Some(line)) => {
                    // Flush new readline entries to disk after every accepted
                    // line: save() is a no-op when nothing is new, and this
                    // keeps the history file current even if the process dies
                    // abruptly (e.g. the terminal-death watchdog, #538).
                    rl.save_history(&history_path);
                    line
                }
                Ok(None) => break, // EOF (Ctrl-D)
                Err(e) => {
                    // Shift+Tab switches the front end. It is checked first
                    // because both keys report through `Interrupted`: plan
                    // mode must never be toggled by the layout chord.
                    if matches!(e, rustyline::error::ReadlineError::Interrupted)
                        && rl.was_ui_mode_toggle_requested()
                    {
                        self.run_fullscreen_mode();
                        // The alternate screen restored the pre-switch screen,
                        // so the prompt has to be repainted rather than
                        // assumed intact.
                        continue;
                    }
                    // Check if F2 triggered the interrupt (plan-mode toggle)
                    if matches!(e, rustyline::error::ReadlineError::Interrupted)
                        && rl.was_mode_toggle_requested()
                    {
                        let new_phase = self.ai_handler.toggle_plan_mode(&self.session_uuid);
                        match new_phase {
                            aish_core::PlanPhase::Planning => {
                                println!(
                                    "{}",
                                    theme::bold(&theme::warning(&t("shell.plan_mode_enabled")))
                                );
                                println!("{}", theme::faint(&t("shell.plan_mode_hint")));
                            }
                            aish_core::PlanPhase::Normal => {
                                println!("{}", theme::warning(&t("shell.plan_mode_disabled")));
                            }
                        }
                        continue;
                    }
                    // Check if Ctrl+O was pressed (expand collapsed output)
                    if matches!(e, rustyline::error::ReadlineError::Interrupted)
                        && rl.was_ctrl_o_requested()
                    {
                        if !self.expand_history.lock().unwrap().is_empty() {
                            self.show_expand_panel();
                        }
                        continue;
                    }
                    // Check if `/` on empty line triggered slash command popup
                    if matches!(e, rustyline::error::ReadlineError::Interrupted)
                        && rl.was_slash_requested()
                    {
                        match self.run_slash_input_session(&prompt_str) {
                            aish_ui::SlashInputOutcome::Command(cmd) => {
                                self.apply_slash_popup_command(&mut rl, &prompt_str, &cmd);
                            }
                            aish_ui::SlashInputOutcome::Fill(text) => {
                                // Fill returns the bare command; the trailing
                                // space separates it from arguments the user
                                // types next.
                                let filled = format!("{text} ");
                                if self.read_line_after_slash_dismiss(&mut rl, &prompt_str, &filled)
                                {
                                    break;
                                }
                            }
                            aish_ui::SlashInputOutcome::Dismissed(text) => {
                                if self.read_line_after_slash_dismiss(&mut rl, &prompt_str, &text) {
                                    break;
                                }
                            }
                            aish_ui::SlashInputOutcome::Cancelled(restore) => {
                                if !restore.is_empty()
                                    && restore != "/"
                                    && self.read_line_after_slash_dismiss(
                                        &mut rl,
                                        &prompt_str,
                                        &restore,
                                    )
                                {
                                    break;
                                }
                            }
                        }
                        continue;
                    }
                    // Check if `@` inside an AI prompt triggered the file-mention popup
                    if matches!(e, rustyline::error::ReadlineError::Interrupted)
                        && rl.was_at_file_requested()
                    {
                        if let Some((line, at_pos)) = crate::readline::take_at_file_context() {
                            match self.run_file_mention_session(&prompt_str, &line, at_pos) {
                                aish_ui::FileMentionOutcome::Selected(path) => {
                                    let before = &line[..at_pos];
                                    let after = &line[at_pos..];
                                    let new_line = format!("{before}@{path} {after}");
                                    if self.read_line_after_at_file(&mut rl, &prompt_str, &new_line)
                                    {
                                        break;
                                    }
                                }
                                aish_ui::FileMentionOutcome::Cancelled => {
                                    if self.read_line_after_at_file(&mut rl, &prompt_str, &line) {
                                        break;
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    // Interrupt (Ctrl-C) — handle double-press exit
                    if matches!(e, rustyline::error::ReadlineError::Interrupted) {
                        // Record newline so cast replay moves cursor to next line
                        // instead of filling the current line with spaces via \x1b[2K.
                        crate::recorder::shared_record_output(&self.shared_recorder, "\r\n");
                        if self.handle_ctrl_c() {
                            break;
                        }
                        continue;
                    }
                    eprintln!("{}", {
                        let mut args = std::collections::HashMap::new();
                        args.insert("error".to_string(), e.to_string());
                        t_with_args("shell.readline_error", &args)
                    });
                    break;
                }
            };
            let input = input.trim();

            if input.is_empty() {
                continue;
            }

            // The user reached a real command: the upgrade changelog summary
            // (if any) has now been on screen, so its marker can advance.
            // Transient launches that exit before this point stay pending.
            if let Some(v) = self.pending_changelog_marker.take() {
                prompt::commit_last_changelog_version(&v);
            }

            // Add to history
            self.state.history.push(input.to_string());

            // Reset streamed-content flag before each AI call
            self.streamed_content.store(false, Ordering::SeqCst);

            // Classify and route. In auto mode a natural-language line that
            // is not a shell command takes the AI branch without a leading ';'.
            let classified = input::classify_input(input);
            let nl_verdict = matches!(
                classified,
                crate::types::InputIntent::Command | crate::types::InputIntent::OperatorCommand
            ) && crate::nl_detect::detect(input).is_natural_language;
            let nl_route = self.auto_nl_route(input, nl_verdict);
            let intent = match nl_route {
                AutoNlRoute::Ai => crate::types::InputIntent::Ai,
                _ => classified,
            };
            match intent {
                crate::types::InputIntent::Empty => {}
                crate::types::InputIntent::Ai => {
                    let mut question = input::extract_ai_question(input);

                    // If just ";" with no question and there's a pending error,
                    // trigger error correction instead of a normal AI query.
                    if question.is_empty() && self.state.can_correct_error {
                        crate::recorder::shared_record_input(&self.shared_recorder, ";\n");
                        if let Some(ref cmd) = self.state.last_command.clone() {
                            // Spawn-only turn: no main-session OpStart will
                            // re-sync op_gen, so keep the generation unchanged
                            // or every sub-agent progress event is rejected.
                            let old_sigint = self.install_ai_sigint_handler_opts(false);
                            let mut esc_watcher = CrosstermEscWatcher::start(
                                self.ai_handler.cancellation_token_arc(),
                            );
                            let token_ptr =
                                self.ai_handler.cancellation_token() as *const CancellationToken;
                            // Redact secrets before the failed command and its
                            // output enter the diagnosis prompt.
                            let (safe_cmd, _) =
                                self.secret_vault.lock().unwrap().redact_output(cmd);
                            let (safe_output, _) = self
                                .secret_vault
                                .lock()
                                .unwrap()
                                .redact_output(&self.state.last_output);
                            let exit_code = self.state.last_exit_code;
                            let result = runtime.block_on(async {
                                tokio::select! {
                                    r = self.ai_handler.handle_error_correction(
                                        &safe_cmd,
                                        exit_code,
                                        &safe_output,
                                    ) => r,
                                    _ = poll_cancelled(token_ptr) => {
                                        Err(aish_core::AishError::Cancelled)
                                    }
                                }
                            });
                            esc_watcher.stop();
                            Self::restore_ai_sigint_handler(old_sigint);

                            match result {
                                Ok(correction) => {
                                    match &correction.command {
                                        Some(corrected) if corrected.trim() == safe_cmd.trim() => {
                                            // Issue #545: the model echoed the
                                            // original failed command back as the
                                            // "fix". Re-running a command that
                                            // just failed unchanged is never a fix.
                                            // Compare against `safe_cmd` (the
                                            // redacted form the AI actually saw)
                                            // — otherwise a command containing a
                                            // secret placeholder never matches and
                                            // the guard silently fails for exactly
                                            // the commands most likely to need it.
                                            let warn_line = theme::warning(&format!(
                                                "\u{26a0} {}",
                                                t("shell.error_correction.same_as_failed")
                                            ));
                                            println!("{}", warn_line);
                                            crate::recorder::shared_record_output(
                                                &self.shared_recorder,
                                                &format!("{}\r\n", warn_line),
                                            );
                                            self.state.can_correct_error = false;
                                        }
                                        Some(corrected) => {
                                            // Display corrected command and description
                                            let corrected_line = format!(
                                                "{} {}",
                                                t("shell.error_correction.corrected_command_title"),
                                                theme::accent(&theme::bold(corrected))
                                            );
                                            println!("{}", corrected_line);
                                            crate::recorder::shared_record_output(
                                                &self.shared_recorder,
                                                &format!("{}\r\n", corrected_line),
                                            );
                                            if let Some(ref desc) = correction.description {
                                                if !desc.is_empty() {
                                                    println!("   {}", desc);
                                                    crate::recorder::shared_record_output(
                                                        &self.shared_recorder,
                                                        &format!("   {}\r\n", desc),
                                                    );
                                                }
                                            }
                                            // Ask user confirmation: Y/n
                                            let prompt = format!(
                                                "{}{}{}",
                                                t("shell.error_correction.confirm_execute_prefix"),
                                                theme::accent(&theme::bold(corrected)),
                                                t("shell.error_correction.confirm_execute_suffix")
                                            );
                                            print!("{}", prompt);
                                            crate::recorder::shared_record_output(
                                                &self.shared_recorder,
                                                &prompt,
                                            );
                                            let _ = std::io::stdout().flush();
                                            let mut answer = String::new();
                                            if std::io::stdin().read_line(&mut answer).is_err() {
                                                continue;
                                            }
                                            crate::recorder::shared_record_input(
                                                &self.shared_recorder,
                                                &answer,
                                            );
                                            let answer = answer.trim().to_lowercase();
                                            if answer == "y" || answer == "yes" || answer.is_empty()
                                            {
                                                // InputGuard: AI-corrected commands must
                                                // clear the same gate as user-typed ones,
                                                // even after the Y/n approval above.
                                                if self.screen_shell_command(corrected) {
                                                    let exit_code =
                                                        self.execute_external_command(corrected);
                                                    self.record_history(corrected, exit_code);
                                                }
                                            }
                                            self.state.can_correct_error = false;
                                        }
                                        None => {
                                            // No valid command, show description if available
                                            let warn_line = theme::warning(&format!(
                                                "\u{26a0} {}",
                                                t("shell.error_correction.no_valid_command")
                                            ));
                                            println!("{}", warn_line);
                                            crate::recorder::shared_record_output(
                                                &self.shared_recorder,
                                                &format!("{}\r\n", warn_line),
                                            );
                                            if let Some(ref desc) = correction.description {
                                                let clean = desc
                                                    .split("Insufficient context")
                                                    .next()
                                                    .unwrap_or(desc)
                                                    .trim();
                                                if !clean.is_empty() {
                                                    println!("   {}", clean);
                                                    crate::recorder::shared_record_output(
                                                        &self.shared_recorder,
                                                        &format!("   {}\r\n", clean),
                                                    );
                                                }
                                            }
                                            let hint_line = format!(
                                                "   {}",
                                                theme::accent(&t(
                                                    "shell.error_correction.retry_hint"
                                                ))
                                            );
                                            println!("{}", hint_line);
                                            crate::recorder::shared_record_output(
                                                &self.shared_recorder,
                                                &format!("{}\r\n", hint_line),
                                            );
                                        }
                                    }
                                }
                                Err(aish_core::AishError::Cancelled) => {
                                    self.animation.stop();
                                    self.sub_agent_animation.stop();
                                    crate::recorder::shared_record_output(
                                        &self.shared_recorder,
                                        &format!("{}\r\n", theme::warning("Interrupted")),
                                    );
                                    println!("{}", theme::warning("Interrupted"));
                                }
                                Err(e) => {
                                    self.animation.stop();
                                    // Errors are already displayed via the LlmEventType::Error
                                    // event callback — avoid printing twice. Only handle
                                    // non-LLM errors that bypass the event system.
                                    if !matches!(
                                        e,
                                        aish_core::AishError::Llm(_)
                                            | aish_core::AishError::IterationLimit
                                            | aish_core::AishError::EmptyResponse
                                            | aish_core::AishError::IncompleteResponse
                                    ) {
                                        let msg = t("shell.error.llm_error_message")
                                            .replace("{error}", &e.to_string());
                                        eprintln!("{}", theme::error(&msg));
                                    }
                                }
                            }
                            continue;
                        }
                    }

                    // InputGuard pre-check for AI prompts
                    if !self.screen_ai_prompt(&question) {
                        continue;
                    }

                    // Security gate: detect secrets in AI input
                    if !self.check_security_gate(&mut question) {
                        continue;
                    }

                    // Record sanitized user input after security check passes.
                    // The helper preserves explicit trigger prefixes and
                    // records the (possibly redacted) question for auto-routed
                    // input.
                    self.record_ai_input(input, &question);

                    let old_sigint = self.install_ai_sigint_handler();
                    let mut esc_watcher =
                        CrosstermEscWatcher::start(self.ai_handler.cancellation_token_arc());
                    let token_ptr =
                        self.ai_handler.cancellation_token() as *const CancellationToken;
                    let ai_start = std::time::Instant::now();
                    let result = runtime.block_on(await_ai_with_cancel(
                        self.ai_handler.handle_question(&question),
                        token_ptr,
                    ));
                    let ai_elapsed = ai_start.elapsed().as_secs_f64();
                    esc_watcher.stop();
                    Self::restore_ai_sigint_handler(old_sigint);
                    self.sync_state_from_pty_cwd();

                    let did_stream = self.streamed_content.load(Ordering::SeqCst);

                    match result {
                        Ok(response) => {
                            if self.ai_handler.cancellation_token().is_cancelled() {
                                self.sub_agent_animation.stop();
                                // Agent short-circuit cancel returns Ok("") — show the same
                                // user-facing line as Err(Cancelled). Do not treat as success
                                // (no plan approval / history-as-ok).
                                println!("{}", theme::warning(&t("shell.interrupted")));
                                if !self.report_partial_turn_saved() {
                                    self.persist_session_snapshot();
                                }
                            } else {
                                if !did_stream && !response.trim().is_empty() {
                                    // Non-streaming fallback: print full response with formatting
                                    let mut sep_renderer = ShellRenderer::new();
                                    sep_renderer.set_shared_recorder(self.shared_recorder.clone());
                                    sep_renderer.render_separator();
                                    print_md_with_recording(&response, &self.shared_recorder);
                                    sep_renderer.render_separator();
                                } else if did_stream {
                                    // Streaming display already handled by event callback
                                    // No additional output needed here.
                                }

                                // Fold auxiliary sessions' reported usage
                                // (SSH followups / remote queries) into the
                                // main totals so the footer shows real
                                // consumption.
                                let mut stats = self.ai_handler.session_token_stats();
                                {
                                    let aux = self
                                        .auxiliary_usage
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    stats.merge_totals(&aux);
                                }
                                // oh-my-pi anchors the status-line context% on
                                // the provider's real prompt-token count (actual
                                // wire consumption of this request); the local
                                // bytes/4 estimate is only the fallback.
                                let ctx_tokens = if stats.last_prompt_tokens > 0 {
                                    stats.last_prompt_tokens
                                } else {
                                    self.ai_handler.last_prompt_estimate()
                                };
                                let ctx_window = self.ai_handler.context_window_tokens() as u64;
                                let ctx_percent = ctx_tokens
                                    .checked_mul(100)
                                    .and_then(|v| v.checked_div(ctx_window))
                                    .unwrap_or(0)
                                    .min(100)
                                    as u8;
                                let compaction = self.ai_handler.last_turn_compaction();
                                let footer = theme::response_footer(
                                    &self.config.model,
                                    stats.total_tokens(),
                                    stats.total_output,
                                    ctx_percent,
                                    ctx_window,
                                    compaction,
                                    Some(ai_elapsed),
                                );
                                crate::recorder::shared_record_output(
                                    &self.shared_recorder,
                                    &format!("{}\n", footer),
                                );
                                println!("{}", footer);
                                let _ = std::io::stdout().flush();

                                self.persist_session_snapshot();

                                self.review_pending_plan();

                                let history = Self::ai_history_text(input, &question);
                                self.record_history(&history, 0);
                            }
                        }
                        Err(aish_core::AishError::Cancelled) => {
                            self.animation.stop();
                            self.sub_agent_animation.stop();
                            self.ai_handler.commit_cancelled_turn();
                            println!("{}", theme::warning(&t("shell.interrupted")));
                            self.report_partial_turn_saved();
                        }
                        Err(e) => {
                            if !matches!(
                                e,
                                aish_core::AishError::Llm(_)
                                    | aish_core::AishError::IterationLimit
                                    | aish_core::AishError::EmptyResponse
                                    | aish_core::AishError::IncompleteResponse
                            ) {
                                let msg = t("shell.error.llm_error_message")
                                    .replace("{error}", &e.to_string());
                                eprintln!("{}", theme::error(&msg));
                            }
                            // Issue #452: if the failure happened mid-turn
                            // after tools ran, the partial evidence was just
                            // committed to the context — tell the user it
                            // survived and persist the snapshot to disk.
                            self.report_partial_turn_saved();
                            let history = Self::ai_history_text(input, &question);
                            self.record_history(&history, 1);
                        }
                    }
                }
                crate::types::InputIntent::Help => {
                    let result = self.state.handle_builtin("help", &[]);
                    if let Some(output) = result.output {
                        println!("{}", output);
                        if !output.is_empty() {
                            crate::recorder::shared_record_output(
                                &self.shared_recorder,
                                &format!("{}\n", output),
                            );
                        }
                    }
                    self.record_history(input, 0);
                }
                crate::types::InputIntent::BuiltinCommand => {
                    if self.dispatch_builtin_line(input) {
                        break;
                    }
                }
                crate::types::InputIntent::SpecialCommand => {
                    if self.handle_special_command(input) {
                        self.record_history(input, 0);
                    }
                }
                crate::types::InputIntent::OperatorCommand | crate::types::InputIntent::Command => {
                    // NL detection runs BEFORE shell screening. Otherwise
                    // NL-looking input like "how do I kill a process?" would
                    // hit shell Confirm rules (kill) before the user gets a
                    // chance to route it to AI, where Confirm rules are
                    // intentionally skipped.
                    //
                    // In auto mode, shell-shaped input (or plain text whose
                    // first word resolves in the live shell) goes straight to
                    // the shell; only genuinely ambiguous prose keeps the Y/n
                    // confirmation prompt. With auto_detect_nl=false this is
                    // false and the legacy behaviour is unchanged.
                    if nl_verdict && nl_route != AutoNlRoute::Shell {
                        let prompt_msg = t("shell.nl_detection.confirm_ask_ai");
                        print!("{} ", prompt_msg);
                        let _ = std::io::stdout().flush();
                        let mut answer = String::new();
                        if std::io::stdin().read_line(&mut answer).is_err() {
                            // Fall through to command execution on read error
                        } else {
                            let ans = answer.trim().to_lowercase();
                            if ans != "n" && ans != "no" {
                                // Route to AI
                                let mut question = input.trim().to_string();

                                // InputGuard pre-check for NL-routed AI input
                                if !self.screen_ai_prompt(input) {
                                    continue;
                                }

                                // Security gate: same secret check as the normal AI path
                                if !self.check_security_gate(&mut question) {
                                    continue;
                                }

                                // Record the approved (possibly redacted) prompt.
                                self.record_ai_input(input, &question);

                                let old_sigint = self.install_ai_sigint_handler();
                                let mut esc_watcher = CrosstermEscWatcher::start(
                                    self.ai_handler.cancellation_token_arc(),
                                );
                                let token_ptr = self.ai_handler.cancellation_token()
                                    as *const CancellationToken;
                                let result = runtime.block_on(await_ai_with_cancel(
                                    self.ai_handler.handle_question(&question),
                                    token_ptr,
                                ));
                                esc_watcher.stop();
                                Self::restore_ai_sigint_handler(old_sigint);
                                self.sync_state_from_pty_cwd();

                                let did_stream = self.streamed_content.load(Ordering::SeqCst);
                                match result {
                                    Ok(response) => {
                                        if self.ai_handler.cancellation_token().is_cancelled() {
                                            self.sub_agent_animation.stop();
                                            // Same as Err(Cancelled): do not persist/history as success.
                                            println!("{}", theme::warning(&t("shell.interrupted")));
                                            if !self.report_partial_turn_saved() {
                                                self.persist_session_snapshot();
                                            }
                                        } else {
                                            if !did_stream && !response.trim().is_empty() {
                                                let mut sep_renderer = ShellRenderer::new();
                                                sep_renderer.set_shared_recorder(
                                                    self.shared_recorder.clone(),
                                                );
                                                sep_renderer.render_separator();
                                                print_md_with_recording(
                                                    &response,
                                                    &self.shared_recorder,
                                                );
                                                sep_renderer.render_separator();
                                            }
                                            self.persist_session_snapshot();
                                            // Plan review first: the approval
                                            // prompt needs the finished turn.
                                            self.review_pending_plan();
                                            let history = Self::ai_history_text(input, &question);
                                            self.record_history(&history, 0);
                                        }
                                    }
                                    Err(aish_core::AishError::Cancelled) => {
                                        self.animation.stop();
                                        self.sub_agent_animation.stop();
                                        self.ai_handler.commit_cancelled_turn();
                                        println!("{}", theme::warning(&t("shell.interrupted")));
                                        self.report_partial_turn_saved();
                                    }
                                    Err(e) => {
                                        if !matches!(
                                            e,
                                            aish_core::AishError::Llm(_)
                                                | aish_core::AishError::IterationLimit
                                                | aish_core::AishError::EmptyResponse
                                                | aish_core::AishError::IncompleteResponse
                                        ) {
                                            let msg = t("shell.error.llm_error_message")
                                                .replace("{error}", &e.to_string());
                                            eprintln!("{}", theme::error(&msg));
                                        }
                                        self.report_partial_turn_saved();
                                    }
                                }
                                continue;
                            }
                        }
                    }

                    // InputGuard pre-check for the (now confirmed) shell
                    // execution path. NL routing above already ran the AI
                    // variant; we only get here when the input will really
                    // execute as a shell command.
                    if !self.screen_shell_command(input) {
                        continue;
                    }

                    self.set_phase(ShellPhase::Running);
                    let exit_code = self.execute_external_command(input);
                    self.set_phase(ShellPhase::Editing);
                    self.record_history(input, exit_code);
                    self.reset_interruption();

                    self.track_command_failure_state(input, exit_code);
                }
                crate::types::InputIntent::ScriptCall => {
                    let exit_code = self.execute_script(input);
                    self.record_history(input, exit_code);
                    self.track_command_failure_state(input, exit_code);
                }
            }
        }

        // Save history on exit
        rl.save_history(&history_path);
        self.persist_session_snapshot();

        // Auto-stop recording if active
        {
            let mut guard = self
                .shared_recorder
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut rec) = *guard {
                let path = rec.file_path().to_path_buf();
                let _ = rec.flush();
                *guard = None;
                println!(
                    "{}",
                    theme::warning(&t_with_args("shell.record.auto_saved", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("path".to_string(), path.display().to_string());
                        args
                    }))
                );
            }
        }

        println!(
            "{}",
            t_with_args("shell.resume.exit_command", &{
                let mut args = std::collections::HashMap::new();
                args.insert("session_id".to_string(), self.session_uuid.clone());
                args
            })
        );
        // In daemon mode, remind the user about Ctrl+Q detach + aish -c reconnect.
        if std::env::var("AISH_DAEMON_MODE")
            .map(|v| v == "1")
            .unwrap_or(false)
        {
            println!("{}", crate::theme::dim(&t("shell.exit_daemon_hint")));
        }

        drop(rl);

        // Close MCP connections and kill child processes before exiting. The
        // manager bounds the wait, so a wedged server cannot hang shutdown.
        if let Some(manager) = &self.mcp_manager {
            runtime.block_on(manager.shutdown());
        }

        self.shutdown();

        Ok(())
    }

    /// Echo prompt + submitted command the way rustyline would after Enter.
    pub(super) fn echo_user_submitted_line(&self, prompt: &str, command: &str) {
        use std::io::Write;
        print!("{}", format_user_submitted_line(prompt, command));
        println!();
        let _ = std::io::stdout().flush();
        crate::recorder::shared_record_input(&self.shared_recorder, &format!("{command}\n"));
    }

    /// Execute a slash command selected from the popup (echo, history, handler).
    pub(super) fn apply_slash_popup_command(
        &mut self,
        rl: &mut ShellReadline,
        prompt: &str,
        cmd: &str,
    ) {
        let input = cmd.trim();
        if input.is_empty() {
            return;
        }
        self.echo_user_submitted_line(prompt, input);
        if let Some(v) = self.pending_changelog_marker.take() {
            prompt::commit_last_changelog_version(&v);
        }
        rl.add_history_entry(input);
        self.state.history.push(input.to_string());
        if self.handle_special_command(input) {
            self.record_history(input, 0);
        }
    }

    /// Record Tab-dismissed popup text for cast replay (e.g. `/model ` after completion).
    pub(super) fn record_slash_popup_dismissed(&self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        crate::recorder::shared_record_input(&self.shared_recorder, &format!("{text}\n"));
    }

    /// After slash popup dismisses into readline, read/edit/submit (supports nested `/`).
    /// Returns `true` when the main shell loop should exit.
    pub(super) fn read_line_after_slash_dismiss(
        &mut self,
        rl: &mut ShellReadline,
        prompt: &str,
        initial: &str,
    ) -> bool {
        self.record_slash_popup_dismissed(initial);
        let mut prefill = initial.to_string();
        loop {
            match rl.read_line_with_initial(prompt, (&prefill, "")) {
                Ok(Some(line)) => return self.process_readline_submission(&line),
                Ok(None) => return false,
                Err(ref e) if matches!(e, rustyline::error::ReadlineError::Interrupted) => {
                    if rl.was_slash_requested() {
                        match self.run_slash_input_session(prompt) {
                            aish_ui::SlashInputOutcome::Command(cmd) => {
                                self.apply_slash_popup_command(rl, prompt, &cmd);
                                return false;
                            }
                            aish_ui::SlashInputOutcome::Fill(text) => {
                                self.record_slash_popup_dismissed(&text);
                                prefill = format!("{text} ");
                            }
                            aish_ui::SlashInputOutcome::Dismissed(text) => {
                                self.record_slash_popup_dismissed(&text);
                                prefill = text;
                            }
                            aish_ui::SlashInputOutcome::Cancelled(restore) => {
                                if restore.is_empty() || restore == "/" {
                                    return false;
                                }
                                prefill = restore;
                            }
                        }
                    } else {
                        crate::recorder::shared_record_output(&self.shared_recorder, "\r\n");
                        return self.handle_ctrl_c();
                    }
                }
                Err(_) => return false,
            }
        }
    }

    /// After the file-mention popup closes, re-enter readline with the
    /// spliced text pre-filled. Supports nested `@` and `/` popups.
    /// Returns `true` when the main shell loop should exit.
    pub(super) fn read_line_after_at_file(
        &mut self,
        rl: &mut ShellReadline,
        prompt: &str,
        initial: &str,
    ) -> bool {
        let mut prefill = initial.to_string();
        loop {
            match rl.read_line_with_initial(prompt, (&prefill, "")) {
                Ok(Some(line)) => return self.process_readline_submission(&line),
                Ok(None) => return false,
                Err(rustyline::error::ReadlineError::Interrupted) => {
                    if rl.was_at_file_requested() {
                        if let Some((line2, at_pos)) = crate::readline::take_at_file_context() {
                            match self.run_file_mention_session(prompt, &line2, at_pos) {
                                aish_ui::FileMentionOutcome::Selected(path) => {
                                    let before = &line2[..at_pos];
                                    let after = &line2[at_pos..];
                                    prefill = format!("{before}@{path} {after}");
                                }
                                aish_ui::FileMentionOutcome::Cancelled => {
                                    prefill = line2;
                                }
                            }
                        }
                    } else if rl.was_slash_requested() {
                        match self.run_slash_input_session(prompt) {
                            aish_ui::SlashInputOutcome::Command(cmd) => {
                                self.apply_slash_popup_command(rl, prompt, &cmd);
                                return false;
                            }
                            aish_ui::SlashInputOutcome::Fill(text) => {
                                prefill = format!("{text} ");
                            }
                            aish_ui::SlashInputOutcome::Dismissed(text) => {
                                prefill = text;
                            }
                            aish_ui::SlashInputOutcome::Cancelled(restore) => {
                                if restore.is_empty() || restore == "/" {
                                    return false;
                                }
                                prefill = restore;
                            }
                        }
                    } else {
                        crate::recorder::shared_record_output(&self.shared_recorder, "\r\n");
                        return self.handle_ctrl_c();
                    }
                }
                Err(_) => return false,
            }
        }
    }

    /// Record last command outcome for `;` quick-fix and `/diagnose`.
    pub(super) fn track_command_failure_state(&mut self, command: &str, exit_code: i32) {
        use aish_i18n::t;
        self.state.last_command = Some(command.to_string());
        self.state.last_exit_code = exit_code;
        self.state.can_correct_error = exit_code != 0 && exit_code != 130;
        // The `cmdfail` watch measures the person's own shell, so this is the
        // one place an outcome belongs: a worker's failing test runs on its own
        // session and never passes through the prompt's command tracking.
        self.report_command_outcome(exit_code == 0);
        if exit_code != 0 && exit_code != 130 {
            let hint = t(crate::failure_hint::hint_key(
                command,
                &self.state.last_output,
            ));
            let hint_str = format!("{}\n", theme::muted(&format!("<{}>", hint)));
            crate::recorder::shared_record_output(&self.shared_recorder, &hint_str);
            eprintln!("{}", theme::muted(&format!("<{}>", hint)));
        }
    }

    /// Run a builtin from the main readline loop and from slash / `@` popup
    /// recovery. Returns `true` when the shell should exit.
    ///
    /// `sudo` / `su` execute the original line once and record the PTY exit
    /// code. A blocked or declined command is not recorded as success.
    pub(super) fn dispatch_builtin_line(&mut self, input: &str) -> bool {
        let first = input.split_whitespace().next().unwrap_or("");
        if first == "setup" {
            self.run_setup_wizard();
            self.record_history(input, 0);
            return false;
        }
        let result = self.state.handle_builtin_line(input);
        if let Some(ref output) = result.output {
            println!("{}", output);
            if !output.is_empty() {
                crate::recorder::shared_record_output(
                    &self.shared_recorder,
                    &format!("{}\n", output),
                );
            }
        }
        if result.should_exit {
            self.record_history(input, 0);
            return true;
        }
        if result.route_to_pty {
            let Some(command) = result.pty_command.clone() else {
                return false;
            };
            if !self.screen_shell_command(&command) {
                return false;
            }
            self.set_phase(ShellPhase::Running);
            let exit_code = self.execute_external_command(&command);
            self.set_phase(ShellPhase::Editing);
            self.record_history(input, exit_code);
            self.reset_interruption();
            self.track_command_failure_state(input, exit_code);
            return false;
        }

        let builtin_output = result.output.clone().unwrap_or_default();
        let entry = format!(
            "[Shell] {}\n<returncode>0</returncode>\n<output>{}</output>",
            input, builtin_output
        );
        self.ai_handler.add_shell_context(&entry);
        self.record_history(input, 0);
        false
    }

    /// Classify and run a readline submission. Returns `true` to break the main loop.
    pub(super) fn process_readline_submission(&mut self, line: &str) -> bool {
        let input = line.trim();
        if input.is_empty() {
            return false;
        }
        // Popup-recovery submissions count as real interaction too: commit
        // the pending upgrade-changelog marker exactly like the main loop.
        if let Some(v) = self.pending_changelog_marker.take() {
            prompt::commit_last_changelog_version(&v);
        }
        self.state.history.push(input.to_string());
        let classified = input::classify_input(input);
        let nl_verdict = self.auto_nl_mode_active()
            && matches!(
                classified,
                crate::types::InputIntent::Command | crate::types::InputIntent::OperatorCommand
            )
            && crate::nl_detect::detect(input).is_natural_language;
        let intent = if self.auto_nl_route(input, nl_verdict) == AutoNlRoute::Ai {
            crate::types::InputIntent::Ai
        } else {
            classified
        };
        match intent {
            crate::types::InputIntent::SpecialCommand => {
                if self.handle_special_command(input) {
                    self.record_history(input, 0);
                }
                false
            }
            crate::types::InputIntent::Command | crate::types::InputIntent::OperatorCommand => {
                // InputGuard: slash-popup-dismissed submissions must
                // clear the same gate as main-loop submissions.
                if !self.screen_shell_command(input) {
                    return false;
                }
                self.set_phase(ShellPhase::Running);
                let exit_code = self.execute_external_command(input);
                self.set_phase(ShellPhase::Editing);
                self.record_history(input, exit_code);
                self.reset_interruption();
                self.track_command_failure_state(input, exit_code);
                false
            }
            crate::types::InputIntent::BuiltinCommand => self.dispatch_builtin_line(input),
            crate::types::InputIntent::Help => {
                let result = self.state.handle_builtin("help", &[]);
                if let Some(output) = result.output {
                    println!("{}", output);
                }
                self.record_history(input, 0);
                false
            }
            crate::types::InputIntent::ScriptCall => {
                // InputGuard: scripts run shell commands internally; gate
                // the call the same way as a direct shell command.
                if !self.screen_shell_command(input) {
                    return false;
                }
                let exit_code = self.execute_script(input);
                self.record_history(input, exit_code);
                self.track_command_failure_state(input, exit_code);
                false
            }
            crate::types::InputIntent::Ai => {
                // Popup-recovery AI path: the line was assembled inside a
                // slash/@ popup and submitted via `read_line_with_initial`,
                // so it does not flow through the main loop's Ai branch.
                // Mirror that branch's essentials (InputGuard, security
                // gate, handle_question, streaming/non-streaming render,
                // cancellation, history) so `@file` mentions reach the LLM.
                let mut question = input::extract_ai_question(input);
                if question.is_empty() {
                    return false;
                }
                if !self.screen_ai_prompt(&question) {
                    return false;
                }
                if !self.check_security_gate(&mut question) {
                    return false;
                }
                self.record_ai_input(input, &question);
                let old_sigint = self.install_ai_sigint_handler();
                let mut esc_watcher =
                    CrosstermEscWatcher::start(self.ai_handler.cancellation_token_arc());
                let token_ptr = self.ai_handler.cancellation_token() as *const CancellationToken;
                let runtime = match tokio::runtime::Runtime::new() {
                    Ok(rt) => rt,
                    Err(err) => {
                        esc_watcher.stop();
                        Self::restore_ai_sigint_handler(old_sigint);
                        eprintln!("{}", theme::error(&format!("runtime error: {err}")));
                        return false;
                    }
                };
                let result = runtime.block_on(await_ai_with_cancel(
                    self.ai_handler.handle_question(&question),
                    token_ptr,
                ));
                esc_watcher.stop();
                Self::restore_ai_sigint_handler(old_sigint);
                self.sync_state_from_pty_cwd();
                let did_stream = self.streamed_content.load(Ordering::SeqCst);
                match result {
                    Ok(response) => {
                        if self.ai_handler.cancellation_token().is_cancelled() {
                            self.sub_agent_animation.stop();
                            println!("{}", theme::warning(&t("shell.interrupted")));
                            if !self.report_partial_turn_saved() {
                                self.persist_session_snapshot();
                            }
                        } else {
                            if !did_stream && !response.trim().is_empty() {
                                let mut sep = ShellRenderer::new();
                                sep.set_shared_recorder(self.shared_recorder.clone());
                                sep.render_separator();
                                print_md_with_recording(&response, &self.shared_recorder);
                                sep.render_separator();
                            }
                            self.persist_session_snapshot();
                            self.review_pending_plan();
                            let history = Self::ai_history_text(input, &question);
                            self.record_history(&history, 0);
                        }
                    }
                    Err(aish_core::AishError::Cancelled) => {
                        self.sub_agent_animation.stop();
                        self.ai_handler.commit_cancelled_turn();
                        println!("{}", theme::warning(&t("shell.interrupted")));
                        self.report_partial_turn_saved();
                    }
                    Err(e) => {
                        if !matches!(
                            e,
                            aish_core::AishError::Llm(_)
                                | aish_core::AishError::IterationLimit
                                | aish_core::AishError::EmptyResponse
                                | aish_core::AishError::IncompleteResponse
                        ) {
                            let msg = t("shell.error.llm_error_message")
                                .replace("{error}", &e.to_string());
                            eprintln!("{}", theme::error(&msg));
                        }
                        self.report_partial_turn_saved();
                        let history = Self::ai_history_text(input, &question);
                        self.record_history(&history, 1);
                    }
                }
                false
            }
            _ => {
                eprintln!("Unknown: {}", input);
                false
            }
        }
    }

    pub(super) fn record_history(&self, command: &str, returncode: i32) {
        self.record_history_sourced(command, "user", returncode);
    }

    pub(super) fn record_history_sourced(&self, command: &str, source: &str, returncode: i32) {
        if let Some(ref store) = self.session_store {
            let now = chrono::Utc::now();
            let _ = store.add_history_entry(&aish_session::HistoryEntry {
                id: None,
                session_uuid: self.session_uuid.clone(),
                command: command.to_string(),
                source: source.to_string(),
                returncode: Some(returncode),
                stdout: None,
                stderr: None,
                created_at: now,
            });
            let snapshot = self.session_state_snapshot(now);
            let _ = store.update_session_state(&self.session_uuid, &snapshot);
        }

        if let Some(ref audit) = self.audit_store {
            if self.security_manager.policy().audit_include_commands {
                let redacted = aish_security::secret::redact_secrets(
                    command,
                    self.security_manager.secret_scanner(),
                );
                let remote = self
                    .current_remote_host
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let host = remote
                    .as_deref()
                    .map(|h| h.split_once('@').map_or(h, |(_, host)| host).to_string())
                    .or_else(|| self.audit_host.clone());
                let user = remote
                    .as_deref()
                    .and_then(|h| h.split_once('@').map(|(u, _)| u.to_string()))
                    .or_else(|| self.audit_user.clone());
                audit.record(aish_core::AuditEvent::command(
                    chrono::Utc::now(),
                    Some(self.session_uuid.clone()),
                    user,
                    host,
                    redacted,
                    source.to_string(),
                    returncode,
                ));
            }
        }
    }

    pub(super) fn persist_session_snapshot(&self) {
        if let Some(ref store) = self.session_store {
            let snapshot = self.session_state_snapshot(chrono::Utc::now());
            let _ = store.update_session_state(&self.session_uuid, &snapshot);
        }
    }

    /// Issue #452: after a mid-turn provider failure, if the handler just
    /// committed partial-turn tool evidence, tell the user it survived and
    /// persist the snapshot so `/resume` sees consistent evidence. Shared
    /// by every `handle_question` / `handle_error_correction` error branch.
    /// Returns `true` when evidence was found (callers may want to skip
    /// double-persisting on paths that follow up anyway).
    pub(super) fn report_partial_turn_saved(&mut self) -> bool {
        let saved_steps = self.ai_handler.last_partial_turn_step_count();
        if saved_steps == 0 {
            return false;
        }
        // Issue #572: a deliberate iteration-limit stop is not a failure;
        // use the matching hint so the saved evidence is not misdescribed.
        let key = if self.ai_handler.last_partial_turn_stopped_at_limit() {
            "shell.error.partial_turn_saved_limit"
        } else if self.ai_handler.last_partial_turn_stopped_by_cancel() {
            "shell.error.partial_turn_saved_cancelled"
        } else {
            "shell.error.partial_turn_saved"
        };
        let msg = t(key).replace("{steps}", &saved_steps.to_string());
        println!("{}", theme::warning(&msg));
        self.persist_session_snapshot();
        true
    }

    pub(super) fn session_state_snapshot(
        &self,
        updated_at: chrono::DateTime<chrono::Utc>,
    ) -> SessionStateSnapshot {
        let context_messages = self.ai_handler.export_session_context_snapshot();
        SessionStateSnapshot {
            cwd: Some(self.state.cwd.clone()),
            summary_preview: summary_preview_from_context(&context_messages),
            context_messages_snapshot: context_messages,
            updated_at: Some(updated_at),
        }
    }
}
