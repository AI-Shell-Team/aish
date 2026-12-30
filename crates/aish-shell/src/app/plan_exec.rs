use super::*;

impl AishShell {
    /// Present the pending approval prompt after a plan exits or on user retry.
    /// Returns whether a plan was awaiting review.
    pub(super) fn review_pending_plan(&mut self) -> bool {
        let plan_state = self.ai_handler.plan_state();
        if plan_state.phase != aish_core::PlanPhase::Normal
            || plan_state.approval_status != aish_core::PlanApprovalStatus::AwaitingUser
            || plan_state.plan_id.is_none()
        {
            return false;
        }

        let Some(artifact_path) = plan_state.artifact_path.as_ref() else {
            eprintln!(
                "{}",
                theme::error("Cannot review the plan because its artifact path is missing.")
            );
            println!("The plan remains awaiting approval; restore its artifact and run `/plan review` to retry.");
            return true;
        };
        let artifact_text = match std::fs::read_to_string(artifact_path) {
            Ok(text) => text,
            Err(error) => {
                eprintln!(
                    "{}",
                    theme::error(&format!(
                        "Could not read plan artifact {}: {error}",
                        artifact_path
                    ))
                );
                println!("The plan remains awaiting approval; fix the artifact access problem and run `/plan review` to retry.");
                return true;
            }
        };

        use crate::wizard::plan_approval::{PlanApprovalDecision, PlanApprovalFlow};
        let Some(decision) = PlanApprovalFlow::review_plan_if_input_available(
            &artifact_text,
            plan_state.summary.as_deref(),
            (plan_state.draft_revision > 0).then_some(plan_state.draft_revision),
        ) else {
            println!("No user input is available. The plan remains awaiting approval; run /plan review to decide.");
            self.persist_session_snapshot();
            return true;
        };

        match decision {
            PlanApprovalDecision::Approved => {
                let snapshot_result = {
                    let plan_state_lock = self.ai_handler.plan_state_ptr();
                    let mut state = plan_state_lock.lock().unwrap();
                    aish_core::plan::create_approved_snapshot(&mut state)
                };
                match snapshot_result {
                    Ok(_) => {
                        println!("{}", theme::success(&t("shell.plan_approved")));
                        println!(
                            "  {}",
                            theme::faint(&t_with_args(
                                "shell.plan_approved_hint",
                                &std::collections::HashMap::new()
                            ))
                        );
                    }
                    Err(error) => {
                        eprintln!(
                            "{}",
                            theme::error(&format!(
                                "Could not save the approved plan snapshot: {error}"
                            ))
                        );
                        println!("The plan remains awaiting approval. Fix the file or storage issue, then run `/plan review` to retry.");
                    }
                }
            }
            PlanApprovalDecision::ChangesRequested { feedback } => {
                println!("{}", theme::warning(&t("shell.plan_changes_requested")));
                let (safe_feedback, redacted_count) = {
                    let mut vault = self.secret_vault.lock().unwrap();
                    redact_plan_review_feedback(
                        &mut vault,
                        self.security_manager.secret_scanner(),
                        &feedback,
                    )
                };
                if redacted_count > 0 {
                    println!(
                        "{}",
                        theme::warning(
                            "Sensitive values were redacted before sending plan feedback to AI."
                        )
                    );
                }
                self.ai_handler.enter_plan_mode(&self.session_uuid);

                {
                    let plan_state_lock = self.ai_handler.plan_state_ptr();
                    let mut state = plan_state_lock.lock().unwrap();
                    apply_plan_change_request(&mut state, &plan_state, &safe_feedback);
                }

                if !safe_feedback.is_empty() {
                    let feedback_msg = format!(
                        "[Plan Review Feedback]\nThe user requested changes to the plan:\n{}\n\nPlease revise the plan accordingly and use exit_plan_mode when ready.",
                        safe_feedback
                    );
                    self.ai_handler.add_shell_context(&feedback_msg);
                    println!("  {}", theme::faint(&t("shell.plan_feedback_sent")));
                }
            }
            PlanApprovalDecision::Cancelled => {
                let plan_state_lock = self.ai_handler.plan_state_ptr();
                plan_state_lock.lock().unwrap().approval_status =
                    aish_core::PlanApprovalStatus::Cancelled;
                println!("{}", theme::warning(&t("shell.plan_review_cancelled")));
                println!("{}", theme::faint(&t("shell.plan_review_hint")));
            }
        }

        self.persist_session_snapshot();
        true
    }

    /// Handle `/readonly [exit|quit|off]` — manual read-only mode control.
    pub(super) fn handle_readonly_command(&mut self, parts: &[&str]) {
        use aish_llm::WritePolicy;
        match parse_readonly_command(parts) {
            ReadOnlyCommandAction::Enable => {
                let already = self.ai_handler.write_policy() == WritePolicy::ReadOnly;
                self.ai_handler.set_write_policy(WritePolicy::ReadOnly);
                let key = if already {
                    "shell.readonly.already_enabled"
                } else {
                    "shell.readonly.enabled"
                };
                println!("{}", theme::accent(&aish_i18n::t(key)));
            }
            ReadOnlyCommandAction::Disable => {
                let was = self.ai_handler.write_policy() == WritePolicy::ReadOnly;
                self.ai_handler.set_write_policy(WritePolicy::Allow);
                let key = if was {
                    "shell.readonly.disabled"
                } else {
                    "shell.readonly.already_disabled"
                };
                println!("{}", theme::warning(&aish_i18n::t(key)));
            }
            ReadOnlyCommandAction::Help => {
                println!("{}", theme::accent(&aish_i18n::t("shell.readonly.usage")));
            }
            ReadOnlyCommandAction::Invalid => {
                let mut args = std::collections::HashMap::new();
                args.insert(
                    "arg".to_string(),
                    parts.get(1).copied().unwrap_or("").to_string(),
                );
                eprintln!(
                    "{}",
                    theme::error(&aish_i18n::t_with_args("shell.readonly.invalid", &args))
                );
            }
        }
    }

    /// Handle `/plan [start|status|exit|review]` — plan mode lifecycle.
    pub(super) fn handle_plan_command(&mut self, parts: &[&str]) {
        use aish_core::PlanPhase;

        if parts.len() > 1 && (parts[1] == "--help" || parts[1] == "-h") {
            println!(
                "{}",
                theme::accent("Usage: /plan [start|status|exit|review]")
            );
            return;
        }

        let plan_state = self.ai_handler.plan_state();
        let current_phase = self.ai_handler.plan_phase();
        let subcommand = parts.get(1).copied().unwrap_or("");

        // Reject unknown subcommands
        if !subcommand.is_empty() && !["start", "status", "exit", "review"].contains(&subcommand) {
            eprintln!(
                "{}",
                theme::error(&format!("Unknown /plan subcommand: {}", subcommand))
            );
            return;
        }

        match current_phase {
            PlanPhase::Planning => {
                match subcommand {
                    "exit" => {
                        self.ai_handler.exit_plan_mode();
                        println!("{}", theme::warning("Exited plan mode."));
                    }
                    "review" => {
                        eprintln!(
                            "{}",
                            theme::error("Exit plan mode before reviewing its approval.")
                        );
                    }
                    _ => {
                        // Bare `/plan` or `/plan status` while planning → show status
                        let plan_id = plan_state.plan_id.as_deref().unwrap_or("unknown");
                        println!("{}", theme::accent(&theme::bold("Plan Mode (active)")));
                        println!("  Plan ID: {}", plan_id);
                        println!("  Approval: {}", plan_state.approval_status);
                        println!(
                            "  Artifact: {}",
                            plan_state.artifact_path.as_deref().unwrap_or("-")
                        );
                    }
                }
            }
            PlanPhase::Normal => {
                match subcommand {
                    "exit" => {
                        println!("mode=shell, approval_status=draft, artifact=-");
                    }
                    "review" => {
                        if !self.review_pending_plan() {
                            println!("No plan is awaiting approval.");
                        }
                    }
                    _ => {
                        // `/plan` or `/plan start` from shell mode → enter planning
                        self.ai_handler.enter_plan_mode(&self.session_uuid);
                        let plan_state = self.ai_handler.plan_state();
                        let plan_id = plan_state.plan_id.as_deref().unwrap_or("unknown");
                        println!("{}", theme::accent(&theme::bold("=== Plan Mode ===")));
                        println!("{}", theme::faint(&format!("Plan ID: {}", plan_id)));
                        println!(
                            "{}",
                            theme::faint(&format!(
                                "Plan artifact: {}",
                                plan_state.artifact_path.as_deref().unwrap_or("-")
                            ))
                        );
                        println!("{}", theme::faint("During planning, the AI has access to read-only tools and write_file/edit_file for the plan artifact."));
                        println!(
                            "{}",
                            theme::faint("Type ; followed by your planning request to start.")
                        );
                    }
                }
            }
        }
    }

    /// Handle `/compact [focus]` — manually compact the persistent AI context,
    /// optionally steering the summary with focus instructions. Mirrors the
    /// reference implementation's flow: pre-validate, run the compaction with
    /// an ESC/cancel guard, then report tokens before -> after (saved N).
    /// Any failure keeps the context untouched (rollback lives in
    /// `AiHandler::compact_manual`).
    pub(super) fn handle_compact_command(&mut self, parts: &[&str]) {
        let focus = parts.iter().skip(1).copied().collect::<Vec<_>>().join(" ");
        let focus = focus.trim().to_string();
        let focus = if focus.is_empty() { None } else { Some(focus) };

        // Cancel any in-flight AI operation and block re-entry, mirroring the
        // compaction-is-exclusive contract of the reference implementation.
        self.ai_handler.cancel();
        let old_sigint = self.install_ai_sigint_handler();
        let mut esc_watcher = CrosstermEscWatcher::start(self.ai_handler.cancellation_token_arc());
        let token_ptr = self.ai_handler.cancellation_token() as *const aish_llm::CancellationToken;

        // Shimmer spinner with elapsed time while the summary request runs.
        // Started here directly rather than through the event callback: the
        // callback's generation guard rejects ContextCompactionStart because
        // the manual path never emits OpStart to sync op_gen after the bump
        // in install_ai_sigint_handler above.
        self.animation.start(&t("shell.compact.started"));
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(err) => {
                self.animation.stop();
                esc_watcher.stop();
                Self::restore_ai_sigint_handler(old_sigint);
                eprintln!("{}", theme::error(&err.to_string()));
                return;
            }
        };
        let result = rt.block_on(async {
            tokio::select! {
                r = self.ai_handler.compact_manual(focus.as_deref()) => r,
                _ = poll_cancelled(token_ptr) => {
                    Err(aish_core::AishError::Cancelled)
                }
            }
        });

        esc_watcher.stop();
        Self::restore_ai_sigint_handler(old_sigint);
        self.animation.stop();
        self.sub_agent_animation.stop();

        match result {
            Ok(report) => {
                // The compaction events render the spinner/notice; the slash
                // command itself reports the concrete token delta.
                let mut args = std::collections::HashMap::new();
                args.insert("before".to_string(), report.before_tokens.to_string());
                args.insert("after".to_string(), report.after_tokens.to_string());
                args.insert(
                    "saved".to_string(),
                    report
                        .before_tokens
                        .saturating_sub(report.after_tokens)
                        .to_string(),
                );
                println!(
                    "\x1b[32m{}\x1b[0m",
                    t_with_args("shell.compact.completed", &args)
                );
                // Persist immediately so /resume sees the compacted context.
                self.persist_session_snapshot();
            }
            Err(aish_core::AishError::Cancelled) => {
                println!("{}", theme::warning(&t("shell.compact.cancelled")));
            }
            Err(e) => {
                eprintln!(
                    "{}",
                    theme::error(&t_with_args("shell.compact.failed", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("error".to_string(), e.to_string());
                        args
                    }))
                );
            }
        }
    }

    /// Handle `/token` — show cumulative token usage statistics (last 7 days).
    pub(super) fn handle_token_command(&self) {
        let stats = self.ai_handler.token_stats();
        let total = stats.total_input + stats.total_output;
        println!();
        println!("{}", aish_i18n::t("shell.token.title"));
        println!(
            "  {}  {}",
            aish_i18n::t("shell.token.input_tokens"),
            format_number(stats.total_input)
        );
        println!(
            "  {} {}",
            aish_i18n::t("shell.token.output_tokens"),
            format_number(stats.total_output)
        );
        if stats.cached_input > 0 {
            println!(
                "  {} {}",
                aish_i18n::t("shell.token.cached"),
                format_number(stats.cached_input)
            );
        }
        println!(
            "  {}     {}",
            aish_i18n::t("shell.token.total"),
            format_number(total)
        );
        println!(
            "  {}  {}",
            aish_i18n::t("shell.token.api_calls"),
            format_number(stats.request_count)
        );
        println!();
    }

    /// Interactive setup wizard for configuring provider, API key, model, etc.
    pub(super) fn run_setup_wizard(&mut self) {
        // The wizard reads and writes the same file later `/setting` saves
        // target — a `--config` session must not split its setup result
        // across two files.
        let config_file = self.config_save_path();

        let mut wizard = crate::wizard::SetupWizard::new(config_file);
        match wizard.run() {
            Ok(new_config) => {
                self.config = crate::wizard::apply_setup_result(&self.config, new_config);
                // Update LLM session with new config
                self.ai_handler.update_model(
                    &self.config.model,
                    Some(&self.config.api_base),
                    Some(&self.config.api_key),
                );
                self.ai_handler.update_api(self.config.api);
                // The wizard may have changed the endpoint or credential too;
                // keep inline completion on the same host + key.
                if let Some(ai) = &self.inline_ai {
                    ai.update_endpoint(
                        &self.config.model,
                        &self.config.api_base,
                        &self.config.api_key,
                    );
                    ai.set_supported(inline_completion_supported(&self.config));
                }
                self.refresh_config_dependent_tools();
                let mut args = std::collections::HashMap::new();
                args.insert("model".to_string(), self.config.model.clone());
                println!(
                    "\n{}",
                    theme::success(&t_with_args("shell.setup.applied", &args))
                );
            }
            Err(aish_core::AishError::Cancelled) => {
                self.sub_agent_animation.stop();
                eprintln!("{}", theme::warning(&t("shell.setup.cancelled")));
            }
            Err(e) => {
                eprintln!("{}", theme::error(&e.to_string()));
            }
        }
    }

    /// Execute an external command via the persistent PTY session.
    pub(super) fn execute_external_command(&mut self, command: &str) -> i32 {
        // Record user command input before execution
        crate::recorder::shared_record_input(&self.shared_recorder, &format!("{}\n", command));

        // Sync terminal size before each command. Skipped when resize following
        // is disabled (`terminal_resize_mode: off`), which freezes the geometry
        // for troubleshooting; the per-command loop keeps following from there.
        if self.lock_pty().follows_resize() {
            if let Ok((cols, rows)) = crossterm::terminal::size() {
                self.lock_pty().resize(rows, cols);
            }
        }

        // Ensure the PTY is alive before sending a command.
        if !self.lock_pty().is_running() {
            self.restart_pty();
        }

        // Send command via PTY (release the lock inside the block so the
        // MutexGuard is dropped before any potential restart_pty() call).
        //
        // For session commands (ssh, telnet) the PTY output must be recorded
        // in real-time so that the cast file reflects the correct timing and
        // order.  For normal (short-lived) commands, real-time recording would
        // suppress output during the AI processing window inside
        // send_command_interactive, so we fall back to post-return recording
        // instead.
        let is_session = aish_pty::is_interactive_command(command);
        let remote_host = extract_remote_host(command);

        // Session entry banner: when the user runs ssh/telnet/mosh/etc, the
        // remote shell's own prompt (e.g. bash's `[root@host ~]#`) gives no
        // hint that the terminal has crossed into a remote session. Print a
        // yellow marker just before handing control to the PTY so the user
        // can see which host they are about to enter.
        if is_session {
            if let Some(host) = remote_host.as_deref() {
                let marker = theme::warning(&format!("[ssh:{}]", host));
                eprintln!("{}", marker);
                // Mirror to the session recorder so cast replay shows the
                // same banner as the live terminal — without this, replay
                // silently drops the marker and diverges from what the user
                // actually saw when entering the session.
                crate::recorder::shared_record_output(
                    &self.shared_recorder,
                    &format!("{}\r\n", marker),
                );
            }
        }

        let result = {
            let mut pty = self.lock_pty();
            if is_session {
                if let Some(ref host) = remote_host {
                    *self
                        .current_remote_host
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(host.clone());
                }
            }
            let shared_host = self.current_remote_host.clone();
            let ai_cb = Self::build_session_ai_callback(
                &self.config,
                &self.animation,
                shared_host.clone(),
                self.shared_recorder.clone(),
                self.audit_store.clone().map(|s| s as Arc<dyn AuditSink>),
                {
                    let scanner = self.security_manager.secret_scanner().clone();
                    Some(Arc::new(move |text: &str| {
                        aish_security::secret::redact_secrets(text, &scanner)
                    })
                        as Arc<dyn Fn(&str) -> String + Send + Sync>)
                },
                self.session_uuid.clone(),
                self.audit_user.clone(),
                Some(self.usage_merge_slot.clone()),
                self.security_manager.secret_scanner().clone(),
                self.ai_handler.write_policy(),
            );
            let on_output: Option<Box<dyn Fn(&str) + Send>> = if is_session {
                let recorder = self.shared_recorder.clone();
                Some(Box::new(move |data: &str| {
                    crate::recorder::shared_record_output(&recorder, data);
                }))
            } else {
                None
            };
            let version_for_status = self.version.clone();
            let session_for_status = self.session_uuid.clone();
            let model_for_status = self.config.model.clone();
            let status_cb: Option<Box<aish_pty::StatusCallback>> = if is_session {
                Some(Box::new(move |exec: &mut aish_pty::RemoteExecFn| {
                    crate::status::run_status_remote(
                        exec,
                        &version_for_status,
                        &session_for_status,
                        &model_for_status,
                    )
                }))
            } else {
                None
            };
            pty.send_command_interactive(
                command,
                ai_cb,
                status_cb,
                Some(shared_host),
                Some(self.secret_check_closure.clone()),
                Some(self.secret_vault.clone()),
                on_output,
                self.input_guard.enabled(),
                self.config.enable_remote_git_prompt,
                self.config.remote_rich_prompt,
                self.config.remote_danger_patterns.clone(),
                self.config.remote_show_venv,
                self.config.remote_show_container,
                self.config.remote_show_kube,
            )
        };

        if is_session {
            *self
                .current_remote_host
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }

        let (exit_code, cwd, output) = match result {
            Ok(result) => result,
            Err(e) => {
                let message = {
                    let mut args = std::collections::HashMap::new();
                    args.insert("error".to_string(), e.to_string());
                    aish_i18n::t_with_args("shell.error.pty_error", &args)
                };
                eprintln!("{}", message);
                self.state.last_output = message;
                // PTY may have died, try restart
                self.restart_pty();
                return 1;
            }
        };

        // Store captured output for error correction and LLM context
        self.state.last_output = output.clone();

        // For normal (non-session) commands, record output after the PTY call
        // returns.  Session commands are recorded in real-time via on_output.
        if !is_session && !output.is_empty() {
            crate::recorder::shared_record_output(&self.shared_recorder, &output);
        }

        // Track whether CWD changed so we can include it in the context entry
        let mut cwd_changed_to: Option<String> = None;

        // Update CWD from PTY event
        if !cwd.is_empty() && cwd != self.state.cwd {
            cwd_changed_to = Some(cwd.clone());
            self.state.prev_cwd = Some(self.state.cwd.clone());
            self.state.cwd = cwd.clone();
            // Sync the actual process CWD so that any spawned subprocesses
            // (e.g., via AI tool execution) inherit the correct directory.
            let _ = std::env::set_current_dir(&cwd);
        }

        // Inject command result into LLM context so AI can reference
        // previous command output in follow-up questions.
        let output_preview = if output.len() > 4096 {
            // Safe UTF-8 truncation: find nearest char boundary
            let end = {
                let mut j = 4096;
                while j > 0 && !output.is_char_boundary(j) {
                    j -= 1;
                }
                j
            };
            &output[..end]
        } else {
            &output
        };

        // Redact secrets from shell context before injecting into LLM context.
        let (safe_output, _) = self
            .secret_vault
            .lock()
            .unwrap()
            .redact_output(output_preview);
        let (safe_command, _) = self.secret_vault.lock().unwrap().redact_output(command);

        let mut entry = format!(
            "[Shell] {}\n<returncode>{}</returncode>\n<output>{}</output>",
            safe_command, exit_code, safe_output
        );
        if let Some(ref new_cwd) = cwd_changed_to {
            entry.push_str(&format!("\n<cwd>{}</cwd>", new_cwd));
        }
        self.ai_handler.add_shell_context(&entry);

        if crate::shell_session::needs_full_shell_state(command) {
            let probed = {
                let mut pty = self.lock_pty();
                if pty.is_running() {
                    crate::shell_session::probe(&mut pty)
                } else {
                    None
                }
            };
            if let Some(probed) = probed {
                crate::shell_session::adopt(&mut self.state, probed);
            }
        }

        // Check if PTY is still running, restart if not
        if !self.lock_pty().is_running() {
            self.restart_pty();
        }

        exit_code
    }

    pub(super) fn sync_state_from_pty_cwd(&mut self) {
        if !self.lock_pty().is_running() {
            return;
        }

        let result =
            self.lock_pty()
                .execute_command("pwd", std::time::Duration::from_secs(2), None, false);

        let Ok((_output, _exit_code, cwd)) = result else {
            return;
        };

        if !cwd.is_empty() && cwd != self.state.cwd {
            self.state.prev_cwd = Some(self.state.cwd.clone());
            self.state.cwd = cwd.clone();
            let _ = std::env::set_current_dir(&cwd);
        }
    }

    /// Restart the PTY session (e.g., after bash exits or crashes).
    pub(super) fn restart_pty(&mut self) {
        let _ = self.restart_pty_with_notice(true);
    }

    pub fn shutdown(&mut self) {
        self.set_phase(ShellPhase::Exiting);
        self.lock_pty().stop();
        self.animation.stop();
        self.sub_agent_animation.stop();
    }

    pub(super) fn restart_pty_with_notice(&mut self, show_notice: bool) -> aish_core::Result<()> {
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        match aish_pty::PersistentPty::start(&self.state.cwd, rows, cols) {
            Ok(mut new_pty) => {
                new_pty.set_follow_resize(
                    aish_config::TerminalResizeMode::parse(&self.config.terminal_resize_mode)
                        .follows_pty_commands(),
                );
                *self.lock_pty() = new_pty;
                if show_notice {
                    println!("{}", theme::warning("bash session restarted"));
                }
                Ok(())
            }
            Err(e) => {
                eprintln!("{}", {
                    let mut args = std::collections::HashMap::new();
                    args.insert("error".to_string(), e.to_string());
                    aish_i18n::t_with_args("shell.error.restart_bash_failed", &args)
                });
                self.state.should_exit = true;
                Err(e)
            }
        }
    }

    /// Get the current shell phase.
    pub fn phase(&self) -> &ShellPhase {
        &self.phase
    }

    /// Transition to a new phase.
    pub fn set_phase(&mut self, phase: ShellPhase) {
        tracing::debug!("Shell phase: {} → {}", self.phase, phase);
        self.phase = phase;
    }

    /// Handle a Ctrl+C interruption.
    /// Returns true if the shell should exit.
    pub fn handle_ctrl_c(&mut self) -> bool {
        let now = std::time::Instant::now();

        match self.interruption {
            InterruptionState::Normal | InterruptionState::Inputting => {
                self.interruption = InterruptionState::ClearPending;
                self.last_ctrl_c = Some(now);
                let msg = format!(
                    "{}\r\n",
                    theme::warning(&format!("({})", aish_i18n::t("shell.ctrl_c_again")))
                );
                crate::recorder::shared_record_output(&self.shared_recorder, &msg);
                println!(
                    "{}",
                    theme::warning(&format!("({})", aish_i18n::t("shell.ctrl_c_again")))
                );
                false
            }
            InterruptionState::ClearPending => {
                if let Some(last) = self.last_ctrl_c {
                    if now.duration_since(last).as_secs() < 1 {
                        self.interruption = InterruptionState::ExitPending;
                        let msg = format!("{}\r\n", theme::warning(&aish_i18n::t("shell.exiting")));
                        crate::recorder::shared_record_output(&self.shared_recorder, &msg);
                        println!("{}", theme::warning(&aish_i18n::t("shell.exiting")));
                        return true;
                    }
                }
                self.interruption = InterruptionState::ClearPending;
                self.last_ctrl_c = Some(now);
                let msg = format!(
                    "{}\r\n",
                    theme::warning(&format!("({})", aish_i18n::t("shell.ctrl_c_again")))
                );
                crate::recorder::shared_record_output(&self.shared_recorder, &msg);
                println!(
                    "{}",
                    theme::warning(&format!("({})", aish_i18n::t("shell.ctrl_c_again")))
                );
                false
            }
            InterruptionState::ExitPending => true,
        }
    }

    /// Reset interruption state to normal.
    pub fn reset_interruption(&mut self) {
        self.interruption = InterruptionState::Normal;
        self.last_ctrl_c = None;
    }
}

/// Popup recovery (`process_readline_submission`) is the shared path for
/// slash and `@` dismissals. These tests drive that entry on Linux.
#[cfg(all(test, target_os = "linux"))]
mod privilege_dispatch_tests {
    use super::*;

    struct EnvGuard {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvGuard {
        fn apply(vars: &[(&'static str, std::path::PathBuf)]) -> Self {
            let mut saved = Vec::with_capacity(vars.len());
            for (key, value) in vars {
                saved.push((*key, std::env::var_os(key)));
                std::env::set_var(key, value);
            }
            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, prev) in &self.saved {
                match prev {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    /// Shell whose config and policy paths stay inside `tmp`. Caller must hold
    /// `env_test_lock` and drop `shell` before `_env`.
    fn open_test_shell() -> (tempfile::TempDir, EnvGuard, AishShell) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let config_dir = tmp.path().join("config");
        let data_dir = tmp.path().join("data");
        let cache_dir = tmp.path().join("cache");
        for dir in [&home, &config_dir, &data_dir, &cache_dir] {
            std::fs::create_dir_all(dir).expect("create temp dir");
        }
        let env = EnvGuard::apply(&[
            ("HOME", home),
            ("XDG_CONFIG_HOME", config_dir.clone()),
            ("XDG_DATA_HOME", data_dir),
            ("XDG_CACHE_HOME", cache_dir.clone()),
            ("AISH_CONFIG_DIR", config_dir.join("aish")),
            (
                "AISH_BUILTIN_SKILLS_CACHE",
                cache_dir.join("builtin-skills"),
            ),
            (
                "AISH_SYSTEM_POLICY_PATH",
                tmp.path().join("absent-system-policy.yaml"),
            ),
        ]);
        let db_path = tmp.path().join("aish").join("sessions.db");
        std::fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");
        let config = ConfigModel {
            model: "test-model".into(),
            api_base: "http://127.0.0.1:1/v1".into(),
            api_key: "test-key".into(),
            session_db_path: Some(db_path.display().to_string()),
            ..Default::default()
        };
        let shell = AishShell::new(config, None).expect("shell construction");
        (tmp, env, shell)
    }

    #[test]
    fn apt_failure_hint_preserves_the_error_and_does_not_start_ai() {
        let _lock = crate::env_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        use std::os::unix::fs::PermissionsExt;

        let fake_root = tempfile::tempdir().expect("fake command directory");
        let fake_bin = fake_root.path().join("bin");
        std::fs::create_dir_all(&fake_bin).expect("create fake bin");
        let fake_apt = fake_bin.join("apt");
        std::fs::write(
            &fake_apt,
            "#!/bin/sh\nprintf '%s\\n' 'E: Could not open lock file (13: Permission denied)' >&2\nexit 100\n",
        )
        .expect("write fake apt command");
        std::fs::set_permissions(&fake_apt, std::fs::Permissions::from_mode(0o755))
            .expect("make fake apt executable");
        let original_path = std::env::var_os("PATH").unwrap_or_default();
        let path = format!("{}:{}", fake_bin.display(), original_path.to_string_lossy());
        let _path_env = EnvGuard::apply(&[("PATH", std::path::PathBuf::from(path))]);

        let (_tmp, _env, mut shell) = open_test_shell();
        let hint_path = fake_root.path().join("apt-failure.cast");
        *shell.shared_recorder.lock().unwrap() = Some(
            crate::recorder::Recorder::new(hint_path.clone(), (80, 24))
                .expect("create hint recording"),
        );
        let exit_code = shell.execute_external_command("apt update");
        assert_eq!(exit_code, 100);
        assert!(shell.state.last_output.contains("Permission denied"));
        let context_before = shell.ai_handler.context_messages_snapshot().len();

        shell.track_command_failure_state("apt update", exit_code);

        assert_eq!(shell.state.last_command.as_deref(), Some("apt update"));
        assert_eq!(shell.state.last_exit_code, exit_code);
        assert!(shell.state.can_correct_error);
        assert_eq!(
            shell.ai_handler.context_messages_snapshot().len(),
            context_before
        );
        shell
            .shared_recorder
            .lock()
            .unwrap()
            .as_mut()
            .expect("hint recorder")
            .flush()
            .expect("flush hint recording");
        let recording = std::fs::read_to_string(hint_path).expect("read hint recording");
        let expected_hint = aish_i18n::t("shell.error_correction.apt_permission_hint");
        assert!(
            recording.contains(expected_hint.as_str()),
            "recording should contain the localized permission hint: {recording}"
        );
    }

    #[test]
    fn sudo_apt_failure_tracks_a_hint_on_the_pty_path() {
        let _lock = crate::env_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        use std::os::unix::fs::PermissionsExt;

        let fake_root = tempfile::tempdir().expect("fake command directory");
        let fake_bin = fake_root.path().join("bin");
        std::fs::create_dir_all(&fake_bin).expect("create fake bin");
        let fake_sudo = fake_bin.join("sudo");
        std::fs::write(
            &fake_sudo,
            "#!/bin/sh\nprintf '%s\\n' 'E: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 1234 (apt-get)' >&2\nexit 100\n",
        )
        .expect("write fake sudo command");
        std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755))
            .expect("make fake sudo executable");
        let original_path = std::env::var_os("PATH").unwrap_or_default();
        let path = format!("{}:{}", fake_bin.display(), original_path.to_string_lossy());
        let _path_env = EnvGuard::apply(&[("PATH", std::path::PathBuf::from(path))]);

        let (_tmp, _env, mut shell) = open_test_shell();
        shell.input_guard.set_enabled(false);
        let hint_path = fake_root.path().join("sudo-apt-failure.cast");
        *shell.shared_recorder.lock().unwrap() = Some(
            crate::recorder::Recorder::new(hint_path.clone(), (80, 24))
                .expect("create hint recording"),
        );

        assert!(!shell.dispatch_builtin_line("sudo apt install curl"));
        assert_eq!(
            shell.state.last_command.as_deref(),
            Some("sudo apt install curl")
        );
        assert_eq!(shell.state.last_exit_code, 100);
        assert!(shell.state.can_correct_error);
        shell
            .shared_recorder
            .lock()
            .unwrap()
            .as_mut()
            .expect("hint recorder")
            .flush()
            .expect("flush hint recording");
        let recording = std::fs::read_to_string(hint_path).expect("read hint recording");
        let expected_hint = aish_i18n::t("shell.error_correction.package_manager_lock_hint");
        assert!(
            recording.contains(expected_hint.as_str()),
            "recording should contain the localized lock hint: {recording}"
        );
    }

    #[test]
    fn popup_recovery_blocks_privilege_command_without_recording_success() {
        let _lock = crate::env_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_tmp, _env, mut shell) = open_test_shell();

        let blocked = "sudo rm -rf /";
        assert!(
            !shell.process_readline_submission(blocked),
            "a blocked command must not exit the shell"
        );
        let history = shell
            .session_store
            .as_ref()
            .expect("session store")
            .get_history(&shell.session_uuid, 10)
            .expect("history");
        let matches: Vec<_> = history.iter().filter(|e| e.command == blocked).collect();
        assert_eq!(
            matches.len(),
            1,
            "blocked command recorded once: {history:?}"
        );
        assert_eq!(matches[0].returncode, Some(1));
        let mentioned = shell
            .ai_handler
            .context_messages_snapshot()
            .iter()
            .any(|m| m.content.contains(blocked));
        assert!(
            !mentioned,
            "a blocked privilege command must not be injected as a completed shell turn"
        );

        // A blocked state-modifying builtin must not gain a success row.
        // `screen_shell_command` records exit 1; the dispatcher must not
        // append exit 0 afterwards.
        let blocked_export = "export FOO=$(rm -rf /)";
        assert!(!shell.process_readline_submission(blocked_export));
        let history = shell
            .session_store
            .as_ref()
            .expect("session store")
            .get_history(&shell.session_uuid, 10)
            .expect("history");
        let export_rows: Vec<_> = history
            .iter()
            .filter(|e| e.command == blocked_export)
            .collect();
        assert_eq!(
            export_rows.len(),
            1,
            "blocked export recorded once: {history:?}"
        );
        assert_eq!(export_rows[0].returncode, Some(1));
    }

    #[test]
    fn popup_recovery_executes_sudo_text_once() {
        let _lock = crate::env_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_tmp, _env, mut shell) = open_test_shell();
        // Skip the confirm prompt so the PTY receives the original line.
        shell.input_guard.set_enabled(false);

        let line = "sudo -n printf '%s\\n' 'a  b'";
        assert!(!shell.process_readline_submission(line));

        let context = shell.ai_handler.context_messages_snapshot();
        let shell_turn = context
            .iter()
            .find(|m| {
                m.content
                    .starts_with(&format!("[Shell] {line}\n<returncode>"))
            })
            .unwrap_or_else(|| panic!("missing original command in context: {context:?}"));
        let collapsed = "sudo -n printf '%s\\n' 'a b'";
        assert!(
            !shell_turn
                .content
                .contains(&format!("[Shell] {collapsed}\n")),
            "token rejoin collapsed the quoted spaces: {}",
            shell_turn.content
        );
        let code_at = shell_turn
            .content
            .find("<returncode>")
            .expect("returncode tag");
        let code_text = &shell_turn.content[code_at + "<returncode>".len()..];
        let code_text = code_text.split("</returncode>").next().expect("close tag");
        let exit_code: i32 = code_text.trim().parse().expect("exit code");

        let history = shell
            .session_store
            .as_ref()
            .expect("session store")
            .get_history(&shell.session_uuid, 10)
            .expect("history");
        let matches: Vec<_> = history.iter().filter(|e| e.command == line).collect();
        assert_eq!(
            matches.len(),
            1,
            "sudo executed and recorded once: {history:?}"
        );
        assert_eq!(matches[0].returncode, Some(exit_code));
    }
}
#[cfg(test)]
mod plan_review_follow_up_tests {
    use super::{apply_plan_change_request, redact_plan_review_feedback};
    use aish_core::{PlanApprovalStatus, PlanModeState, PlanPhase};
    use aish_security::secret::{SecretScanner, SecretVault};

    #[test]
    fn change_request_preserves_plan_summary_and_advances_revision() {
        let mut previous = PlanModeState::default();
        previous.phase = PlanPhase::Normal;
        previous.plan_id = Some("plan-original".to_string());
        previous.artifact_path = Some(".aish/plans/plan-original.md".to_string());
        previous.draft_revision = 4;
        previous.summary = Some("Review the deployment changes".to_string());
        previous.approval_status = PlanApprovalStatus::AwaitingUser;

        let mut current = PlanModeState::default();
        current.phase = PlanPhase::Planning;
        current.plan_id = Some("plan-recreated".to_string());
        current.artifact_path = Some(".aish/plans/plan-recreated.md".to_string());

        apply_plan_change_request(&mut current, &previous, "add rollback steps");

        assert_eq!(current.phase, PlanPhase::Planning);
        assert_eq!(current.plan_id, previous.plan_id);
        assert_eq!(current.artifact_path, previous.artifact_path);
        assert_eq!(current.summary, previous.summary);
        assert_eq!(current.draft_revision, 5);
        assert_eq!(
            current.approval_status,
            PlanApprovalStatus::ChangesRequested
        );
        assert_eq!(
            current.approval_feedback_summary.as_deref(),
            Some("add rollback steps")
        );
    }

    #[test]
    fn plan_review_feedback_is_redacted_before_storage_or_ai_context() {
        let scanner = SecretScanner::new(&[]);
        let mut vault = SecretVault::new();
        let secret = "sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let feedback = format!("Do not include OPENAI_API_KEY={secret} in the plan");

        let (safe_feedback, redacted_count) =
            redact_plan_review_feedback(&mut vault, &scanner, &feedback);

        assert!(redacted_count > 0);
        assert!(!safe_feedback.contains(secret));
        assert!(safe_feedback.contains("$SECRET_"));
    }
}
