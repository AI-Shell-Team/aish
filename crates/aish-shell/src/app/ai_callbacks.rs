use super::*;

impl AishShell {
    /// Execute a .aish script file.
    pub(super) fn execute_script(&mut self, input: &str) -> i32 {
        let parts: Vec<&str> = input.split_whitespace().collect();
        let script_path = match parts.first() {
            Some(p) => p,
            None => return 1,
        };

        // Try to load and parse the script
        let script =
            match aish_scripts::loader::parse_script_file(std::path::Path::new(script_path)) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("{}", {
                        let mut args = std::collections::HashMap::new();
                        args.insert("script".to_string(), script_path.to_string());
                        args.insert("error".to_string(), e.to_string());
                        aish_i18n::t_with_args("shell.error.load_script_failed", &args)
                    });
                    // Fall back to executing via bash
                    return self.execute_external_command(input);
                }
            };

        // InputGuard: pre-screen every non-comment, non-AI line in the
        // script before any of it reaches the bash executor. Scripts can
        // be downloaded (git clone) or shared, so their contents are NOT
        // trusted user input. Without this gate, an `evil.aish` containing
        // `rm -rf /etc` would execute unfiltered.
        //
        // N2: AI-prompt detection uses `is_ai_call_line` (strict quoted
        // form only). A loose `starts_with("ai ")` would let `ai $(rm -rf /)`
        // skip pre-screen AND fall through to bash, executing the
        // destructive payload.
        for line in script.content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            // Only quoted `ai "..."` lines are AI prompts — they're passed
            // to the LLM, not bash, so InputGuard skips them. Anything else
            // starting with `ai` (e.g. `ai $(rm -rf /)`) is treated as a
            // shell command and screened.
            if is_ai_call_line(trimmed) {
                continue;
            }
            if !self.screen_shell_command(trimmed) {
                // Destructive content — abort the whole script. The user
                // gets one Block message naming the offending line.
                return 1;
            }
        }

        // Collect arguments
        let args: Vec<String> = parts[1..].iter().map(|s| s.to_string()).collect();

        // Check if the script contains any AI calls (uses the same
        // strict quoted-form predicate as the pre-screen — see N2 fix).
        let has_ai_calls = script
            .content
            .lines()
            .any(|line| is_ai_call_line(line.trim()));

        if !has_ai_calls {
            // No AI calls — use ScriptExecutor directly (faster, no async needed)
            let executor = aish_scripts::ScriptExecutor::new();
            let result = executor.execute(&script, &args);

            if !result.output.is_empty() {
                print!("{}", result.output);
            }
            if !result.error.is_empty() {
                eprint!("{}", result.error);
            }

            self.state.last_output = format!("{}{}", result.output, result.error);
            self.apply_script_result(&result);
            return if result.success { 0 } else { result.returncode };
        }

        // Script has AI calls — execute line by line, handling AI calls inline.
        // `ai_call_re()` (module-level helper) is shared with the pre-screen
        // loop above so the skip decision and inline-execution dispatch
        // cannot drift apart (N2 defense).
        let mut returncode = 0;

        // Build runtime env for variable substitution
        let mut script_env: std::collections::HashMap<String, String> = std::env::vars().collect();
        script_env.insert("AISH_SCRIPT_DIR".to_string(), script.base_dir.clone());
        script_env.insert("AISH_SCRIPT_NAME".to_string(), script.metadata.name.clone());
        for (i, arg) in args.iter().enumerate() {
            script_env.insert(format!("AISH_ARG_{}", i), arg.clone());
        }

        // Accumulate non-AI lines into segments and execute as bash
        let mut bash_segment = String::new();

        for line in script.content.lines() {
            let trimmed = line.trim();

            // Skip empty lines and comments
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }

            // Check for AI call (uses the same strict quoted-form regex
            // as the pre-screen above — N2 defense).
            if let Some(caps) = ai_call_re().captures(trimmed) {
                // Flush any accumulated bash commands first
                if !bash_segment.is_empty() {
                    returncode = self.flush_bash_segment(&bash_segment, returncode);
                    bash_segment.clear();
                }

                // Execute AI call via the AI handler
                if let Some(prompt) = caps.get(1) {
                    let prompt_str = prompt.as_str();
                    let rt = tokio::runtime::Runtime::new().unwrap();
                    self.ai_handler.cancellation_token().reset();
                    match rt.block_on(self.ai_handler.handle_question(prompt_str)) {
                        Ok(response) => {
                            self.sync_state_from_pty_cwd();
                            print_md_with_recording(&response, &self.shared_recorder);
                            self.persist_session_snapshot();
                            self.review_pending_plan();
                            script_env.insert("AISH_LAST_OUTPUT".to_string(), response);
                        }
                        Err(e) => {
                            eprintln!("{}", theme::error(&format!("AI error: {}", e)));
                            returncode = 1;
                        }
                    }
                }
                continue;
            }

            // Accumulate into bash segment
            bash_segment.push_str(line);
            bash_segment.push('\n');
        }

        // Flush remaining bash commands
        if !bash_segment.is_empty() {
            returncode = self.flush_bash_segment(&bash_segment, returncode);
        }

        returncode
    }

    /// Execute accumulated bash commands from a script segment.
    pub(super) fn flush_bash_segment(&mut self, segment: &str, base_rc: i32) -> i32 {
        let (exit_code, cwd, output) = self
            .pty
            .lock()
            .unwrap()
            .send_command_interactive(
                segment,
                None,
                None,
                None,
                None,
                None,
                None,
                self.input_guard.enabled(),
                false, // not an SSH session, no git prompt injection
                self.config.remote_rich_prompt,
                self.config.remote_danger_patterns.clone(),
                self.config.remote_show_venv,
                self.config.remote_show_container,
                self.config.remote_show_kube,
            )
            .unwrap_or((-1, self.state.cwd.clone(), String::new()));

        if !output.is_empty() {
            // Basic ANSI stripping: remove escape sequences for display
            let re = regex::Regex::new(r"\x1b\[[0-9;]*[a-zA-Z]").unwrap();
            let clean = re.replace_all(&output, "").trim_end().to_string();
            if !clean.is_empty() {
                println!("{}", clean);
            }
        }

        if !cwd.is_empty() && cwd != self.state.cwd {
            self.state.prev_cwd = Some(self.state.cwd.clone());
            self.state.cwd = cwd;
        }
        self.state.last_output = output;
        self.state.last_exit_code = exit_code;

        if exit_code != 0 && base_rc == 0 {
            exit_code
        } else {
            base_rc
        }
    }

    /// Apply state changes from a ScriptExecutionResult.
    pub(super) fn apply_script_result(
        &mut self,
        result: &aish_scripts::executor::ScriptExecutionResult,
    ) {
        if let Some(ref new_cwd) = result.new_cwd {
            let path = std::path::Path::new(new_cwd);
            if path.is_dir() {
                let _ = std::env::set_current_dir(path);
                self.state.prev_cwd = Some(self.state.cwd.clone());
                self.state.cwd = new_cwd.clone();
            }
        }
        for (key, value) in &result.env_changes {
            std::env::set_var(key, value);
            self.state.env_vars.insert(key.clone(), value.clone());
        }
    }

    /// Create a HostNoteTool with shared host state for SSH sessions.
    pub(super) fn make_host_note_tool(
        current_host: Arc<Mutex<Option<String>>>,
    ) -> Box<dyn aish_llm::Tool> {
        Box::new(aish_tools::HostNoteTool::new(
            {
                let h = current_host.clone();
                Box::new(move |content: &str| {
                    let host = match h.lock().unwrap().clone() {
                        Some(h) if !h.is_empty() => h,
                        _ => return "No active remote host.".to_string(),
                    };
                    let mut profile = aish_hosts::get_or_create_profile(&host);
                    let id = profile.add_note(content.to_string());
                    match aish_hosts::save_profile(&profile) {
                        Ok(()) => {
                            let mut args = std::collections::HashMap::new();
                            args.insert("id".to_string(), id.to_string());
                            t_with_args("tools.host_note.stored", &args)
                        }
                        Err(e) => format!("Failed to save note: {}", e),
                    }
                })
            },
            {
                let h = current_host.clone();
                Box::new(move || {
                    let host = match h.lock().unwrap().clone() {
                        Some(h) if !h.is_empty() => h,
                        _ => return Vec::new(),
                    };
                    let profile = aish_hosts::get_or_create_profile(&host);
                    profile
                        .notes
                        .iter()
                        .map(|n| aish_tools::HostNoteEntry {
                            id: n.id,
                            content: n.content.clone(),
                        })
                        .collect()
                })
            },
            {
                let h = current_host.clone();
                Box::new(move |keyword: &str| {
                    let host = match h.lock().unwrap().clone() {
                        Some(h) if !h.is_empty() => h,
                        _ => return "No active remote host.".to_string(),
                    };
                    let mut profile = aish_hosts::get_or_create_profile(&host);
                    let removed = profile.remove_notes(keyword);
                    match aish_hosts::save_profile(&profile) {
                        Ok(()) if removed > 0 => {
                            let mut args = std::collections::HashMap::new();
                            args.insert("count".to_string(), removed.to_string());
                            t_with_args("tools.host_note.forgot", &args)
                        }
                        Ok(()) => t("tools.host_note.forgot_none"),
                        Err(e) => format!("Failed to save changes: {}", e),
                    }
                })
            },
        ))
    }

    /// Return the tool-loop tail of a partial slice, skipping its leading
    /// user message because callers push that entry once themselves.
    pub(super) fn partial_tail(partial: &[ChatMessage]) -> &[ChatMessage] {
        if partial.first().is_some_and(|m| m.role == "user") {
            &partial[1..]
        } else {
            partial
        }
    }

    pub(super) fn append_remote_history_tail(
        history: &Arc<Mutex<Vec<ChatMessage>>>,
        user: &str,
        tail: &[ChatMessage],
        note: Option<&str>,
    ) {
        if tail.is_empty() {
            return;
        }
        let mut h = history.lock().unwrap();
        h.push(ChatMessage::user(user));
        h.extend_from_slice(tail);
        if let Some(note) = note {
            h.push(ChatMessage::assistant(note));
        }
        truncate_ssh_history(&mut h);
    }

    /// Append a cancelled (or failed) remote-session turn's completed tool
    /// evidence to the shared SSH conversation history.
    pub(super) fn append_remote_partial_turn(
        history: &Arc<Mutex<Vec<ChatMessage>>>,
        user: &str,
        partial: &[ChatMessage],
        note: &str,
    ) {
        Self::append_remote_history_tail(history, user, Self::partial_tail(partial), Some(note));
    }

    /// Wait briefly for a detached remote LLM thread to finish committing
    /// its partial-turn history before the shell returns the prompt to the
    /// user, so an immediate follow-up sees the evidence (issue #779).
    pub(super) fn wait_for_remote_history_commit(committed: &std::sync::atomic::AtomicBool) {
        let start = std::time::Instant::now();
        while !committed.load(std::sync::atomic::Ordering::SeqCst)
            && start.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Build an AI callback for session commands (SSH, telnet).
    /// Uses the same oracle prompt as local aish (with remote host context),
    /// streaming output, thinking animation, and ShellRenderer for display.
    /// Build a followup closure that can chain itself for multi-round tool use.
    /// Each invocation: call LLM with command output → render analysis → if
    /// the LLM suggests another command, return Some(AiResponse) with another
    /// followup closure (same builder, shared history).
    pub(super) fn build_followup_closure(
        api_base: &str,
        api_key: &str,
        model: &str,
        codex_auth_path: Option<&str>,
        api: aish_core::ApiProtocol,
        temperature: Option<f64>,
        max_tokens: Option<u32>,
        system_msg: &str,
        original_question: &str,
        animation: &Arc<crate::animation::SharedAnimation>,
        history: &Arc<Mutex<Vec<ChatMessage>>>,
        shared_host: Arc<Mutex<Option<String>>>,
        shared_recorder: crate::recorder::SharedRecorder,
        usage_merge: Option<Arc<dyn Fn(&aish_llm::TokenStats) + Send + Sync>>,
        secret_scanner: aish_security::secret::SecretScanner,
        write_policy: aish_llm::WritePolicy,
    ) -> Box<aish_pty::FollowupCallback> {
        let api_base_f = api_base.to_string();
        let api_key_f = api_key.to_string();
        let model_f = model.to_string();
        let codex_auth_path_f = codex_auth_path.map(str::to_string);
        let api_f = api;
        let system_msg_f = system_msg.to_string();
        let question_f = original_question.to_string();
        let anim_f = animation.clone();
        let history_f = history.clone();
        let shared_host_f = shared_host.clone();
        let shared_recorder = shared_recorder.clone();

        Box::new(move |output: &str| -> Option<aish_pty::AiResponse> {
            let followup_prompt = format!(
                "I ran the command on the remote host. Here is the output:\n\
                ```\n{}\n```\n\n\
                Original question: {}\n\
                Please analyze the command output. If further action is needed, \
                suggest the next bash command in a ```bash code block. \
                If no further action is needed, just provide a summary.",
                output, question_f
            );

            // Channel for ask_user communication
            let (event_tx, event_rx) = std::sync::mpsc::channel::<aish_pty::AiEvent>();
            let (answer_tx, answer_rx) = std::sync::mpsc::channel::<aish_pty::AskUserAnswer>();

            // Done signal: LLM thread sends when all rendering is complete.
            let (llm_done_tx, llm_done_rx) = std::sync::mpsc::channel::<()>();

            // Cancellation support for Ctrl+C
            let (token_tx, token_rx) =
                std::sync::mpsc::channel::<std::sync::Arc<CancellationToken>>();
            let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cancelled_cb = cancelled.clone();
            let cancelled_fu = cancelled.clone();
            let cancelled_th = cancelled.clone();
            let history_committed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let history_committed_th = history_committed.clone();

            // Shared reasoning state for cleanup after cancellation
            let reasoning_active_main =
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let reasoning_lines_main = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let reasoning_active_cb = reasoning_active_main.clone();
            let reasoning_lines_cb = reasoning_lines_main.clone();

            let followup_start = std::time::Instant::now();

            anim_f.start(&t("shell.status.thinking"));
            let history_snapshot = history_f.lock().unwrap().clone();

            let usage_merge_th = usage_merge.clone();
            let api_base_th = api_base_f.clone();
            let api_th = api_f;
            let codex_auth_path_th = codex_auth_path_f.clone();
            let api_key_th = api_key_f.clone();
            let model_th = model_f.clone();
            let system_msg_th = system_msg_f.clone();
            let anim_th = anim_f.clone();
            let followup_prompt_th = followup_prompt.clone();
            let question_th = question_f.clone();
            let conversation_history_th = history_f.clone();
            let shared_host_th_f = shared_host_f.clone();
            let shared_recorder_th = shared_recorder.clone();
            let secret_scanner_th = secret_scanner.clone();

            std::thread::spawn(move || {
                let rt = match tokio::runtime::Runtime::new() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = event_tx.send(aish_pty::AiEvent::Done(None));
                        let msg = format!(
                            "\r\n{}\r\n",
                            theme::error(&format!("Followup error: {}", e))
                        );
                        unsafe {
                            nix::libc::write(
                                nix::libc::STDOUT_FILENO,
                                msg.as_ptr() as *const nix::libc::c_void,
                                msg.len(),
                            );
                        }
                        return;
                    }
                };
                let mut session = LlmSession::with_context(
                    stream_context_from_parts(
                        &api_base_th,
                        &api_key_th,
                        &model_th,
                        codex_auth_path_th.as_deref(),
                        api_th,
                    ),
                    temperature,
                    max_tokens,
                );
                session.set_tool_execution_policy(aish_llm::ToolExecutionPolicy { write_policy });
                session.set_tool_output_scanner(secret_scanner_th.clone());
                // Send cancellation token to main thread
                let _ = token_tx.send(session.cancellation_token_arc());
                let channel_cancel_token = session.cancellation_token_arc();
                let anim = anim_th.clone();
                let reasoning_active = reasoning_active_cb.clone();
                let reasoning_frame = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let reasoning_lines_displayed = reasoning_lines_cb.clone();
                let reasoning_buf = std::sync::Mutex::new(String::new());
                let compaction_active =
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let compaction_notice_shown =
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let thinking_start_followup =
                    std::sync::Arc::new(std::sync::Mutex::new(Some(std::time::Instant::now())));
                session.set_event_callback(std::sync::Arc::new(move |event| {
                    // Helper: clear reasoning overlay from terminal
                    let clear_reasoning = || {
                        if reasoning_active.swap(false, std::sync::atomic::Ordering::SeqCst) {
                            let prev = reasoning_lines_displayed
                                .swap(0, std::sync::atomic::Ordering::SeqCst);
                            if prev > 0 {
                                use std::io::Write;
                                print!("\x1b[{}A", prev);
                                for _ in 0..prev {
                                    print!("\r\x1b[K\n");
                                }
                                print!("\x1b[{}A", prev);
                                let _ = std::io::stdout().flush();
                            }
                            reasoning_buf.lock().unwrap().clear();
                        }
                    };
                    // Bail out if cancelled
                    if cancelled_cb.load(std::sync::atomic::Ordering::SeqCst) {
                        anim.stop();
                        clear_reasoning();
                        return None;
                    }
                    use aish_core::LlmEventType;
                    match event.event_type {
                        LlmEventType::ContextCompactionStart
                            if !compaction_active
                                .swap(true, std::sync::atomic::Ordering::SeqCst) =>
                        {
                            anim.start(&t("shell.status.compacting_context"));
                        }
                        LlmEventType::ContextCompactionStart => {}
                        LlmEventType::ContextCompactionEnd => {
                            compaction_active.store(false, std::sync::atomic::Ordering::SeqCst);
                            anim.stop();
                            if !compaction_notice_shown
                                .swap(true, std::sync::atomic::Ordering::SeqCst)
                            {
                                if let Some(message) = context_compaction_notice(&event) {
                                    println!("{}", theme::faint(&message));
                                }
                            }
                        }
                        LlmEventType::GenerationStart if react_agent_llm_event(&event) => {}
                        LlmEventType::GenerationStart
                            if crate::llm_event_ui::sub_agent_llm_event(&event) =>
                        {
                            crate::llm_event_ui::print_sub_agent_generation_start(&event);
                        }
                        LlmEventType::GenerationStart => {
                            compaction_active.store(false, std::sync::atomic::Ordering::SeqCst);
                            anim.stop();
                            reasoning_active.store(false, std::sync::atomic::Ordering::SeqCst);
                            reasoning_frame.store(0, std::sync::atomic::Ordering::SeqCst);
                            reasoning_lines_displayed.store(0, std::sync::atomic::Ordering::SeqCst);
                            reasoning_buf.lock().unwrap().clear();
                            anim.start(&t("shell.status.thinking"));
                        }
                        LlmEventType::GenerationEnd if react_agent_llm_event(&event) => {}
                        LlmEventType::GenerationEnd
                            if crate::llm_event_ui::sub_agent_llm_event(&event) => {}
                        LlmEventType::GenerationEnd => {
                            anim.stop();
                            clear_reasoning();
                        }
                        LlmEventType::ContentDelta
                            if crate::llm_event_ui::sub_agent_llm_event(&event) => {}
                        LlmEventType::ContentDelta => {
                            if let Some(delta) = event.data.get("delta").and_then(|d| d.as_str()) {
                                if !delta.is_empty() {
                                    anim.stop();
                                    clear_reasoning();
                                }
                            }
                        }
                        LlmEventType::ReasoningDelta => {
                            if let Some(delta) = event.data.get("delta").and_then(|d| d.as_str()) {
                                if !delta.is_empty() {
                                    anim.stop();
                                    if !reasoning_active.load(std::sync::atomic::Ordering::SeqCst) {
                                        reasoning_active
                                            .store(true, std::sync::atomic::Ordering::SeqCst);
                                    }
                                    let mut buf = reasoning_buf.lock().unwrap();
                                    buf.push_str(delta);
                                    let all_lines: Vec<&str> =
                                        buf.lines().filter(|l| !l.trim().is_empty()).collect();
                                    let display_lines: Vec<&str> = all_lines
                                        .iter()
                                        .rev()
                                        .take(2)
                                        .collect::<Vec<_>>()
                                        .into_iter()
                                        .rev()
                                        .copied()
                                        .collect();
                                    let max_cols = 76usize;
                                    let frame = reasoning_frame
                                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                    let spinner = crate::theme::spinner_frame(
                                        crate::theme::SPINNER_STATUS,
                                        frame,
                                    );
                                    let spinner = crate::theme::accent(spinner);
                                    let elapsed_str = thinking_start_followup
                                        .lock()
                                        .unwrap()
                                        .map(|s| {
                                            let e = s.elapsed().as_secs_f64();
                                            if e >= 1.0 {
                                                let mut args = std::collections::HashMap::new();
                                                args.insert(
                                                    "elapsed".to_string(),
                                                    format!("{:.1}", e),
                                                );
                                                format!(
                                                    " {}",
                                                    aish_i18n::t_with_args(
                                                        "shell.session.thinking_elapsed",
                                                        &args
                                                    )
                                                )
                                            } else {
                                                format!(
                                                    " {}",
                                                    aish_i18n::t("shell.session.thinking")
                                                )
                                            }
                                        })
                                        .unwrap_or_else(|| {
                                            format!(" {}", aish_i18n::t("shell.session.thinking"))
                                        });
                                    let prev = reasoning_lines_displayed
                                        .load(std::sync::atomic::Ordering::SeqCst);
                                    let new_count = 1 + display_lines.len();
                                    if prev > 0 {
                                        print!("\x1b[{}A", prev);
                                    }
                                    if display_lines.is_empty() {
                                        print!("\r\x1b[K{}{}...\n", spinner, elapsed_str);
                                    } else {
                                        print!("\r\x1b[K{}{}\n", spinner, elapsed_str);
                                    }
                                    for line in &display_lines {
                                        let truncated =
                                            truncate_display_width(line.trim(), max_cols);
                                        print!("\r\x1b[K{}\n", crate::theme::muted(&truncated));
                                    }
                                    for _ in new_count..prev {
                                        print!("\r\x1b[K\n");
                                    }
                                    if prev > new_count {
                                        print!("\x1b[{}A", prev - new_count);
                                    }
                                    reasoning_lines_displayed
                                        .store(new_count, std::sync::atomic::Ordering::SeqCst);
                                    reasoning_active
                                        .store(true, std::sync::atomic::Ordering::SeqCst);
                                    let _ = std::io::stdout().flush();
                                }
                            }
                        }
                        LlmEventType::ReasoningEnd => {
                            clear_reasoning();
                        }
                        LlmEventType::Error => {
                            anim.stop();
                            clear_reasoning();
                            let err = event
                                .data
                                .get("error")
                                .or_else(|| event.data.get("error_message"))
                                .and_then(|e| e.as_str())
                                .unwrap_or("Unknown error");
                            let msg = format!(
                                "\r\n{}\r\n",
                                theme::error(&format!("Followup LLM error: {}", err))
                            );
                            unsafe {
                                nix::libc::write(
                                    nix::libc::STDOUT_FILENO,
                                    msg.as_ptr() as *const nix::libc::c_void,
                                    msg.len(),
                                );
                            }
                        }
                        _ => {}
                    }
                    None
                }));
                // Register channel-based tools for SSH followup
                session.register_tool(Box::new(
                    aish_tools::ChannelBashTool::new(event_tx.clone())
                        .with_cancellation_token(std::sync::Arc::clone(&channel_cancel_token)),
                ));
                session.register_tool(Box::new(aish_tools::ChannelAskUserTool::new(
                    event_tx.clone(),
                    answer_rx,
                )));
                // Register host_note tool for SSH followup sessions
                session.register_tool(Self::make_host_note_tool(shared_host_th_f.clone()));
                let result = rt.block_on(async {
                    let user_msg = ChatMessage::user(&followup_prompt_th);
                    session
                        .process_input(&user_msg, &history_snapshot, Some(&system_msg_th), true)
                        .await
                });
                // Report this auxiliary session's cumulative usage so the
                // main-session footer reflects the real consumption.
                let fu_stats = session.token_stats();
                if let Some(merge) = &usage_merge_th {
                    merge(&fu_stats);
                }
                let process_result = result.ok();
                let text = process_result.as_ref().map(|r| r.text.clone());
                let partial = session.take_last_partial_turn();

                // Update conversation history
                {
                    let mut h = conversation_history_th.lock().unwrap();
                    h.push(ChatMessage::user(&followup_prompt));
                    if let Some(pr) = &process_result {
                        h.extend(pr.new_messages.clone());
                        if pr.new_messages.is_empty() {
                            h.push(ChatMessage::assistant(&pr.text));
                        }
                    } else if !partial.is_empty() {
                        let tail = Self::partial_tail(&partial);
                        h.extend_from_slice(tail);
                        if !tail.is_empty() {
                            h.push(ChatMessage::assistant(
                                if cancelled_th.load(std::sync::atomic::Ordering::SeqCst) {
                                    crate::ai_handler::TURN_NOTE_CANCELLED
                                } else {
                                    crate::ai_handler::TURN_NOTE_PROVIDER_ERROR
                                },
                            ));
                        }
                    }
                    truncate_ssh_history(&mut h);
                }
                history_committed_th.store(true, std::sync::atomic::Ordering::SeqCst);

                // Render analysis
                if let Some(ref t) = text {
                    if !t.trim().is_empty() {
                        let _ = std::io::stdout().flush();
                        let mut renderer = crate::renderer::ShellRenderer::new();
                        renderer.set_shared_recorder(shared_recorder_th.clone());
                        renderer.render_separator();
                        renderer.render_markdown(t);
                        let _ = std::io::stdout().flush();
                    }
                }

                // Build AiResponse with followup if another command was suggested
                let next_cmd = text.as_ref().and_then(|t| extract_bash_command(t));
                let ai_response = if next_cmd.is_some() {
                    let next_followup = Self::build_followup_closure(
                        &api_base_th,
                        &api_key_th,
                        &model_th,
                        codex_auth_path_th.as_deref(),
                        api_th,
                        temperature,
                        max_tokens,
                        &system_msg_th,
                        &question_th,
                        &anim_th,
                        &conversation_history_th,
                        shared_host_th_f.clone(),
                        shared_recorder_th.clone(),
                        usage_merge_th.clone(),
                        secret_scanner_th.clone(),
                        write_policy,
                    );
                    Some(aish_pty::AiResponse {
                        command: next_cmd,
                        display_text: String::new(),
                        followup: Some(next_followup),
                        ask_user: None,
                    })
                } else {
                    None
                };
                let _ = event_tx.send(aish_pty::AiEvent::Done(ai_response));
                let _ = llm_done_tx.send(()); // signal rendering complete
            });

            // Wait for result with Ctrl+C cancellation support
            let session_cancel_token = token_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .ok();
            let result = loop {
                match event_rx.try_recv() {
                    Ok(aish_pty::AiEvent::Done(ai_response)) => {
                        break ai_response;
                    }
                    Ok(aish_pty::AiEvent::AskUser(request)) => {
                        break Some(aish_pty::AiResponse {
                            command: None,
                            display_text: String::new(),
                            followup: None,
                            ask_user: Some((
                                request,
                                aish_pty::AskUserChannel {
                                    answer_sender: answer_tx.clone(),
                                    event_receiver: event_rx,
                                },
                            )),
                        });
                    }
                    Ok(aish_pty::AiEvent::BashExec {
                        command,
                        output_sender,
                    }) => {
                        let osender = output_sender.clone();
                        let done_rx = std::sync::Mutex::new(llm_done_rx);
                        let cancelled_f = cancelled_fu.clone();
                        let history_committed_fu = history_committed.clone();
                        let session_cancel_token_f = session_cancel_token.clone();
                        let anim_fu = anim_f.clone();
                        let followup: Box<aish_pty::FollowupCallback> = Box::new(
                            move |captured_output: &str| -> Option<aish_pty::AiResponse> {
                                // When the forwarding loop hard-aborts a
                                // followup (Ctrl+C during bashexec), it
                                // passes "Command cancelled by user".  Set
                                // the cancelled flag so the LLM event
                                // callback stops writing to stdout while
                                // the forwarding loop resumes shell I/O.
                                if captured_output.contains("cancelled by user") {
                                    cancelled_f.store(true, std::sync::atomic::Ordering::SeqCst);
                                }
                                let _ = osender.send(aish_pty::BashExecResult {
                                    output: captured_output.to_string(),
                                });
                                // Wait for LLM thread to finish rendering,
                                // monitoring stdin for Ctrl+C/ESC.
                                let wait_start = std::time::Instant::now();
                                let wait_timeout = std::time::Duration::from_secs(120);
                                loop {
                                    if done_rx.lock().unwrap().try_recv().is_ok() {
                                        break;
                                    }
                                    if wait_start.elapsed() >= wait_timeout {
                                        break;
                                    }
                                    let mut rfds: nix::libc::fd_set = unsafe { std::mem::zeroed() };
                                    unsafe {
                                        nix::libc::FD_ZERO(&mut rfds);
                                        nix::libc::FD_SET(nix::libc::STDIN_FILENO, &mut rfds);
                                    }
                                    let mut tv = nix::libc::timeval {
                                        tv_sec: 0,
                                        tv_usec: 100_000,
                                    };
                                    let sel = unsafe {
                                        nix::libc::select(
                                            nix::libc::STDIN_FILENO + 1,
                                            &mut rfds,
                                            std::ptr::null_mut(),
                                            std::ptr::null_mut(),
                                            &mut tv,
                                        )
                                    };
                                    if sel > 0 {
                                        let mut byte = [0u8; 1];
                                        if unsafe {
                                            nix::libc::read(
                                                nix::libc::STDIN_FILENO,
                                                byte.as_mut_ptr() as *mut nix::libc::c_void,
                                                1,
                                            )
                                        } == 1
                                        {
                                            if byte[0] == 0x03 {
                                                cancelled_f.store(
                                                    true,
                                                    std::sync::atomic::Ordering::SeqCst,
                                                );
                                                if let Some(ref token) = session_cancel_token_f {
                                                    token.cancel();
                                                }
                                                anim_fu.stop();
                                                let msg = format!(
                                                    "\r{}\r\n",
                                                    theme::warning(&t("shell.command_cancelled"))
                                                );
                                                unsafe {
                                                    nix::libc::write(
                                                        nix::libc::STDOUT_FILENO,
                                                        msg.as_ptr() as *mut nix::libc::c_void,
                                                        msg.len(),
                                                    );
                                                }
                                                break;
                                            } else if byte[0] == 0x1b {
                                                let mut ffds: nix::libc::fd_set =
                                                    unsafe { std::mem::zeroed() };
                                                unsafe {
                                                    nix::libc::FD_ZERO(&mut ffds);
                                                    nix::libc::FD_SET(
                                                        nix::libc::STDIN_FILENO,
                                                        &mut ffds,
                                                    );
                                                }
                                                let mut ftv = nix::libc::timeval {
                                                    tv_sec: 0,
                                                    tv_usec: 50_000,
                                                };
                                                let fsel = unsafe {
                                                    nix::libc::select(
                                                        nix::libc::STDIN_FILENO + 1,
                                                        &mut ffds,
                                                        std::ptr::null_mut(),
                                                        std::ptr::null_mut(),
                                                        &mut ftv,
                                                    )
                                                };
                                                if fsel == 0 {
                                                    cancelled_f.store(
                                                        true,
                                                        std::sync::atomic::Ordering::SeqCst,
                                                    );
                                                    if let Some(ref token) = session_cancel_token_f
                                                    {
                                                        token.cancel();
                                                    }
                                                    anim_fu.stop();
                                                    let msg = format!(
                                                        "\r{}\r\n",
                                                        theme::warning(&t(
                                                            "shell.command_cancelled"
                                                        ))
                                                    );
                                                    unsafe {
                                                        nix::libc::write(
                                                            nix::libc::STDOUT_FILENO,
                                                            msg.as_ptr() as *mut nix::libc::c_void,
                                                            msg.len(),
                                                        );
                                                    }
                                                    break;
                                                }
                                                let mut discard = [0u8; 16];
                                                unsafe {
                                                    nix::libc::read(
                                                        nix::libc::STDIN_FILENO,
                                                        discard.as_mut_ptr()
                                                            as *mut nix::libc::c_void,
                                                        discard.len(),
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                if cancelled_f.load(std::sync::atomic::Ordering::SeqCst) {
                                    Self::wait_for_remote_history_commit(&history_committed_fu);
                                }
                                None
                            },
                        );
                        break Some(aish_pty::AiResponse {
                            command: Some(command),
                            display_text: String::new(),
                            followup: Some(followup),
                            ask_user: None,
                        });
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break None,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                }
                if aish_tools::bash::interactive_input_active() {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    continue;
                }
                // Check for Ctrl+C on stdin (non-blocking)
                let mut rfds: nix::libc::fd_set = unsafe { std::mem::zeroed() };
                unsafe {
                    nix::libc::FD_ZERO(&mut rfds);
                    nix::libc::FD_SET(nix::libc::STDIN_FILENO, &mut rfds);
                }
                let mut tv = nix::libc::timeval {
                    tv_sec: 0,
                    tv_usec: 100_000,
                };
                let sel = unsafe {
                    nix::libc::select(
                        nix::libc::STDIN_FILENO + 1,
                        &mut rfds,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        &mut tv,
                    )
                };
                if sel > 0 {
                    let mut byte = [0u8; 1];
                    if unsafe {
                        nix::libc::read(
                            nix::libc::STDIN_FILENO,
                            byte.as_mut_ptr() as *mut nix::libc::c_void,
                            1,
                        )
                    } == 1
                    {
                        if byte[0] == 0x03 {
                            // Ctrl+C — cancel
                            cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                            if let Some(ref token) = session_cancel_token {
                                token.cancel();
                            }
                            anim_f.stop();
                            let msg =
                                format!("\r{}\r\n", theme::warning(&t("shell.command_cancelled")));
                            unsafe {
                                nix::libc::write(
                                    nix::libc::STDOUT_FILENO,
                                    msg.as_ptr() as *mut nix::libc::c_void,
                                    msg.len(),
                                );
                            }
                            break None;
                        } else if byte[0] == 0x1b {
                            // ESC — check for follow-up bytes to
                            // distinguish from arrow/function keys.
                            let mut ffds: nix::libc::fd_set = unsafe { std::mem::zeroed() };
                            unsafe {
                                nix::libc::FD_ZERO(&mut ffds);
                                nix::libc::FD_SET(nix::libc::STDIN_FILENO, &mut ffds);
                            }
                            let mut ftv = nix::libc::timeval {
                                tv_sec: 0,
                                tv_usec: 50_000,
                            };
                            let fsel = unsafe {
                                nix::libc::select(
                                    nix::libc::STDIN_FILENO + 1,
                                    &mut ffds,
                                    std::ptr::null_mut(),
                                    std::ptr::null_mut(),
                                    &mut ftv,
                                )
                            };
                            if fsel == 0 {
                                // Standalone ESC — cancel
                                cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                                if let Some(ref token) = session_cancel_token {
                                    token.cancel();
                                }
                                anim_f.stop();
                                let msg = format!(
                                    "\r{}\r\n",
                                    theme::warning(&t("shell.command_cancelled"))
                                );
                                unsafe {
                                    nix::libc::write(
                                        nix::libc::STDOUT_FILENO,
                                        msg.as_ptr() as *mut nix::libc::c_void,
                                        msg.len(),
                                    );
                                }
                                break None;
                            }
                            // Follow-up bytes exist (ANSI escape
                            // sequence) — consume and discard them.
                            let mut discard = [0u8; 16];
                            unsafe {
                                nix::libc::read(
                                    nix::libc::STDIN_FILENO,
                                    discard.as_mut_ptr() as *mut nix::libc::c_void,
                                    discard.len(),
                                );
                            }
                        }
                    }
                }
                // Check timeout (60s)
                if followup_start.elapsed() > std::time::Duration::from_secs(60) {
                    anim_f.stop();
                    let msg = format!("\r\n{}\r\n", theme::error("LLM timeout (60s)"));
                    unsafe {
                        nix::libc::write(
                            nix::libc::STDOUT_FILENO,
                            msg.as_ptr() as *const nix::libc::c_void,
                            msg.len(),
                        );
                    }
                    break None;
                }
            };

            anim_f.stop();

            // Clear residual reasoning overlay
            if reasoning_active_main.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let prev = reasoning_lines_main.load(std::sync::atomic::Ordering::SeqCst);
                if prev > 0 {
                    use std::io::Write;
                    print!("\x1b[{}A", prev);
                    for _ in 0..prev {
                        print!("\r\x1b[K\n");
                    }
                    print!("\x1b[{}A", prev);
                    reasoning_lines_main.store(0, std::sync::atomic::Ordering::SeqCst);
                    let _ = std::io::stdout().flush();
                }
            }

            if cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                Self::wait_for_remote_history_commit(&history_committed);
            }

            result
        })
    }

    /// Build a closure that checks AI input for secrets.
    /// Returns Some(SshSecretCheckResult) if secrets found, None if clean.
    pub(super) fn build_secret_check_closure(
        scanner: aish_security::secret::SecretScanner,
    ) -> std::sync::Arc<dyn Fn(&str) -> Option<aish_pty::SshSecretCheckResult> + Send + Sync> {
        std::sync::Arc::new(move |input: &str| {
            let secrets = scanner.scan(input);
            if secrets.is_empty() {
                return None;
            }
            let reasons = secrets
                .iter()
                .map(|s| s.format_reason())
                .collect::<Vec<_>>()
                .join("\n  ");
            let mut args = std::collections::HashMap::new();
            args.insert("reasons".to_string(), reasons);
            let title = aish_i18n::t("shell.security.secret.title");
            let message = aish_i18n::t_with_args("shell.security.secret.detected", &args);
            let warning = format!("{} {}", theme::warning(&format!("? {}:", title)), message);
            Some(aish_pty::SshSecretCheckResult {
                warning,
                detected_secrets: secrets,
            })
        })
    }
}
