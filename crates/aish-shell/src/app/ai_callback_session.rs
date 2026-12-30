use super::*;

impl AishShell {
    pub(super) fn build_session_ai_callback(
        config: &aish_config::ConfigModel,
        animation: &Arc<crate::animation::SharedAnimation>,
        shared_host: Arc<Mutex<Option<String>>>,
        shared_recorder: crate::recorder::SharedRecorder,
        audit_sink: Option<Arc<dyn AuditSink>>,
        audit_redactor: Option<Arc<dyn Fn(&str) -> String + Send + Sync>>,
        audit_session_uuid: String,
        audit_user: Option<String>,
        usage_merge: Option<Arc<dyn Fn(&aish_llm::TokenStats) + Send + Sync>>,
        secret_scanner: aish_security::secret::SecretScanner,
        write_policy: aish_llm::WritePolicy,
    ) -> Option<Box<aish_pty::AiCallback>> {
        let api_base = config.api_base.clone();
        let api_key = config.api_key.clone();
        let model = config.model.clone();
        let api = config.api;
        let codex_auth_path = config.codex_auth_path.clone();
        let temperature = config.temperature;
        let max_tokens = config.max_tokens;
        let animation = animation.clone();
        let shared_recorder = shared_recorder.clone();
        let audit_sink_cb = audit_sink;
        let audit_redactor_cb = audit_redactor;
        let audit_session_uuid_cb = audit_session_uuid;
        let audit_user_cb = audit_user;
        let usage_merge_cb = usage_merge;
        // Load skills snapshot for SSH sessions (same as local session).
        let (ssh_skills_snapshot, ssh_skill_names, ssh_skills_description) = {
            let mut sm = aish_skills::SkillManager::new();
            let _ = sm.load_all_skills();
            // Keep the prompt catalog in the same deterministic name order as
            // the local session instead of HashMap iteration order.
            let ordered: Vec<(String, aish_tools::SkillInfo)> = sm
                .list_skills()
                .iter()
                .filter(|s| !s.quarantined)
                .map(|s| {
                    (
                        s.metadata.name.clone(),
                        aish_tools::SkillInfo {
                            name: s.metadata.name.clone(),
                            content: s.content.clone(),
                            description: s.metadata.description.clone(),
                            base_dir: s.base_dir.clone(),
                            context: s.metadata.context,
                            agent: s.metadata.agent.clone(),
                            allowed_tools: s.metadata.allowed_tools.clone(),
                            quarantined: s.quarantined,
                        },
                    )
                })
                .collect();
            let names: Vec<String> = ordered.iter().map(|(name, _)| name.clone()).collect();
            let description = ordered
                .iter()
                .map(|(_, s)| format!("- **{}**: {}", s.name, s.description))
                .collect::<Vec<String>>()
                .join("\n");
            let snapshot: std::sync::Arc<std::collections::HashMap<String, aish_tools::SkillInfo>> =
                std::sync::Arc::new(ordered.into_iter().collect());
            (snapshot, names, description)
        };

        // Build oracle system prompt with remote host context
        let mut prompt_manager = aish_prompts::PromptManager::default_dir();
        prompt_manager.load_all();
        let role_prompt = prompt_manager.get("role").to_string();
        let mut vars = std::collections::HashMap::new();
        vars.insert("role_prompt".to_string(), role_prompt);
        vars.insert("uname_info".to_string(), crate::ai_handler::uname_info());
        vars.insert("user_nickname".to_string(), crate::ai_handler::whoami());
        vars.insert("os_info".to_string(), crate::ai_handler::os_info());
        vars.insert(
            "basic_env_info".to_string(),
            crate::ai_handler::basic_env_info(),
        );
        vars.insert(
            "output_language".to_string(),
            crate::ai_handler::output_language(),
        );
        vars.insert("cwd".to_string(), "~".to_string());
        // Static base prompt — SSH context and dossier are built dynamically
        // inside the closure so nested SSH host changes are reflected.
        let system_msg_base = prompt_manager.render("oracle", &vars);

        // Shared host reference — updated by the forwarding loop when
        // nested SSH connections are detected or disconnected.
        let dossier_host = shared_host.clone();

        // Pre-compute static values for error correction template
        let ec_role_prompt = {
            let mut pm = aish_prompts::PromptManager::default_dir();
            pm.load_all();
            pm.get("role").to_string()
        };
        let ec_uname_info = crate::ai_handler::uname_info();
        let ec_user_nickname = crate::ai_handler::whoami();
        let ec_os_info = crate::ai_handler::os_info();
        let ec_basic_env_info = crate::ai_handler::basic_env_info();
        let ec_output_language = crate::ai_handler::output_language();
        let conversation_history: Arc<Mutex<Vec<ChatMessage>>> = Arc::new(Mutex::new(Vec::new()));

        Some(Box::new(move |query: aish_pty::AiQuery| {
            // Detect error correction mode: user typed just `;` with no
            // question after a command failure.  In this case, the recent
            // output contains the error and we use a dedicated prompt.
            let is_error_correction = query.question.is_empty() && !query.recent_output.is_empty();

            // Build SSH context + dossier dynamically using the current host.
            // This ensures nested SSH host changes are reflected immediately.
            let current_host = dossier_host.lock().unwrap().clone();
            let mut system_msg_with_dossier = system_msg_base.clone();
            let remote_file_guidance = if write_policy == aish_llm::WritePolicy::ReadOnly {
                "- **For reading/searching files on the REMOTE host:** use `bash` tool with `cat`, `head`, `tail`, `grep`, `find`, `awk`, etc. Do not write files.".to_string()
            } else {
                "- **For reading/writing/searching files on the REMOTE host:** use `bash` tool with `cat`, `head`, `tail`, `echo`, `tee`, `grep`, `find`, `awk`, etc.\n- **For editing remote files:** use `bash` with `sed -i` for replacements, or `bash` with heredoc (`cat > file << 'EOF'`) for creating/overwriting files.".to_string()
            };
            if let Some(ref host) = current_host {
                system_msg_with_dossier.push_str(&format!(
                    "\n\n**SSH Remote Session Context (overrides tool list above):** \
                     \n- The user is connected to a remote host **{host}** via SSH. \
                     \n- **Available tools:** `bash`, `ask_user`, `host_note`, `read_file`, `skill`, and `Agent`. \
                     \n- **DO NOT** call python_exec, write_file, edit_file, \
                     grep, glob, or any other tool — they do NOT exist in this session. \
                     \n- `bash` tool runs commands on the remote host. The command will be \
                     shown to the user for confirmation before execution. After execution, \
                     the output will be automatically returned to you for analysis. \
                     \n- `read_file` reads files on the LOCAL machine (where aish runs). \
                     Use it to read offload paths when bash output was offloaded to a local file. \
                     Do NOT use it for files on the remote host — use `bash` with `cat` for those. \
                     \n- `ask_user` asks the user a clarifying question (text_input or choice). \
                     \n- `host_note` tool saves, lists, or deletes notes about this remote host. \
                     When the user shares durable facts about this server (deployed services, \
                     known issues, key paths, assets, important warnings), \
                     proactively call `host_note` with action `store` to save them. These notes \
                     persist across sessions — next time the user connects to this host, you will \
                     automatically see them in the host dossier above. \
                     Do NOT save transient info like current directory, running process PIDs, \
                     or temporary file contents. \
                     \n- `skill` tool invokes a loaded skill plugin by name (use `skill_name` parameter). \
                     Do NOT use 'list' as a skill name — list the skills below instead. \
                     When the user's request matches a skill, invoke it BEFORE generating any other response. \
                     Skills configured with `context: subagent` run in an isolated sub-agent automatically. \
                     Use `Agent(subagent_type=troubleshoot)` for open-ended remote system diagnosis when no more specific skill applies. \
                     \n- **Available skills:**\n{ssh_skills_description} \
                     \n{remote_file_guidance}\
                     \n- **IMPORTANT about offload:** when bash output is offloaded (status=offloaded), \
                     the file path is on the LOCAL machine. You MUST use `read_file` tool to read it. \
                     NEVER use `bash` to cat/wc/tail an offload path — that file does NOT exist on the remote host. \
                     \n- When the user asks to run a command, execute it, or check something, \
                     call the `bash` tool directly — do NOT just show the command in a code block."
                ));

                // Load host dossier on each invocation so notes added via
                // ;remember during this session are visible immediately.
                if let Some(profile) = aish_hosts::load_profile(host) {
                    let dossier = profile.format_for_prompt();
                    if !dossier.is_empty() {
                        system_msg_with_dossier.push_str(&format!("\n\n{}", dossier));
                    }
                }
            }
            if write_policy == aish_llm::WritePolicy::ReadOnly {
                system_msg_with_dossier.push_str("\n\n");
                system_msg_with_dossier.push_str(aish_llm::READ_ONLY_MODE_REMINDER);
            }

            let (context, effective_system_msg) = if is_error_correction {
                // Use aish's cmd_error template (same as local aish error correction)
                let mut pm = aish_prompts::PromptManager::default_dir();
                pm.load_all();

                // Extract the actual failed command from bash error output
                let failed_cmd = extract_failed_command(&query.recent_output);

                let mut ec_vars = std::collections::HashMap::new();
                ec_vars.insert("role_prompt".to_string(), ec_role_prompt.clone());
                ec_vars.insert("uname_info".to_string(), ec_uname_info.clone());
                ec_vars.insert("user_nickname".to_string(), ec_user_nickname.clone());
                ec_vars.insert("os_info".to_string(), ec_os_info.clone());
                ec_vars.insert("basic_env_info".to_string(), ec_basic_env_info.clone());
                ec_vars.insert("output_language".to_string(), ec_output_language.clone());
                ec_vars.insert("exit_code".to_string(), query.exit_code.to_string());

                // Add remote host environment info for SSH sessions
                let remote_env_info = if let Some(ref host) = current_host {
                    format!(
                        "\n- **Remote host:** {} (commands run on the remote host; analyze and correct based on the remote environment)",
                        host
                    )
                } else {
                    String::new()
                };
                ec_vars.insert("remote_env_info".to_string(), remote_env_info);

                let mut sys = pm.render("cmd_error", &ec_vars);
                if write_policy == aish_llm::WritePolicy::ReadOnly {
                    sys.push_str("\n\n");
                    sys.push_str(aish_llm::READ_ONLY_MODE_REMINDER);
                }

                // Include recent_output in the user message so LLM has the actual error
                let ctx = format!(
                    "<command_result>\nCommand: {}\nExit code: {}\n</command_result>\n\n\
                     Recent terminal output:\n{}\n\n\
                     Please analyze the error and suggest a fix.",
                    failed_cmd, query.exit_code, query.recent_output
                );
                (ctx, sys)
            } else if query.recent_output.is_empty() {
                (query.question.clone(), system_msg_with_dossier.clone())
            } else {
                // Put user question first, recent output as reference context
                let ctx = format!(
                    "{}\n\nFor reference, recent terminal output:\n{}",
                    query.question, query.recent_output
                );
                (ctx, system_msg_with_dossier.clone())
            };

            // Start thinking spinner
            animation.start(&t("shell.status.thinking"));
            let thinking_start =
                std::sync::Arc::new(std::sync::Mutex::new(Some(std::time::Instant::now())));

            // Channel for ask_user communication between LLM thread and callback
            let (event_tx, event_rx) = std::sync::mpsc::channel::<aish_pty::AiEvent>();
            let (answer_tx, answer_rx) = std::sync::mpsc::channel::<aish_pty::AskUserAnswer>();

            // Channel to send the session's cancellation token back to the
            // main thread so Ctrl+C can cancel the in-flight LLM request.
            let (token_tx, token_rx) =
                std::sync::mpsc::channel::<std::sync::Arc<CancellationToken>>();
            let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cancelled_t = cancelled.clone();
            let cancelled_fu = cancelled.clone();
            let history_committed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

            // Done signal: LLM thread sends when all rendering is complete.
            // The followup closure waits on this so the forwarding loop only
            // requests a new PTY prompt AFTER the LLM output is on screen.
            let (llm_done_tx, llm_done_rx) = std::sync::mpsc::channel::<()>();

            // Shared reasoning state — needed by both the LLM event callback
            // (inside the thread) and the main thread (to clear residual
            // reasoning lines before ask_user / normal completion).
            let reasoning_active_main =
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let reasoning_lines_main = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let reasoning_active_cb = reasoning_active_main.clone();
            let reasoning_lines_cb = reasoning_lines_main.clone();

            let api_base_t = api_base.clone();
            let api_t = api;
            let codex_auth_path_t = codex_auth_path.clone();
            let api_key_f = api_key.clone();
            let model_f = model.clone();
            let animation_t = animation.clone();
            let thinking_start_thread = thinking_start.clone();
            let context_messages_t = conversation_history.lock().unwrap().clone();
            let context_for_thread = context.clone();
            let conversation_history_t = conversation_history.clone();
            let system_msg_t = effective_system_msg.clone();
            let query_question_t = query.question.clone();
            let codex_auth_path_th = codex_auth_path.clone();
            let api_base_th = api_base.clone();
            let api_th = api;
            let api_key_th = api_key.clone();
            let model_th = model.clone();
            let animation_th = animation.clone();
            let conversation_history_th = conversation_history.clone();
            let system_msg_th = effective_system_msg.clone();
            let shared_host_th = dossier_host.clone();
            let skills_snapshot_th = ssh_skills_snapshot.clone();
            let skill_names_th = ssh_skill_names.clone();
            let shared_recorder_th = shared_recorder.clone();
            let audit_sink_th = audit_sink_cb.clone();
            let audit_redactor_th = audit_redactor_cb.clone();
            let audit_session_uuid_th = audit_session_uuid_cb.clone();
            let audit_user_th = audit_user_cb.clone();
            let audit_host_th = dossier_host.clone();
            let usage_merge_th = usage_merge_cb.clone();
            let secret_scanner_th = secret_scanner.clone();
            let history_committed_th = history_committed.clone();

            std::thread::spawn(move || {
                let rt = tokio::runtime::Runtime::new().unwrap();
                let (result, partial) = rt.block_on(async {
                    let mut session = LlmSession::with_context(
                        stream_context_from_parts(
                            &api_base_t,
                            &api_key_f,
                            &model_f,
                            codex_auth_path_t.as_deref(),
                            api_t,
                        ),
                        Some(temperature),
                        max_tokens,
                    );
                    session
                        .set_tool_execution_policy(aish_llm::ToolExecutionPolicy { write_policy });
                    session.set_tool_output_scanner(secret_scanner_th.clone());

                    if let Some(ref sink) = audit_sink_th {
                        session.set_audit_context(
                            sink.clone(),
                            audit_redactor_th.clone(),
                            audit_session_uuid_th.clone(),
                            audit_user_th.clone(),
                            Some(audit_host_th.clone()),
                        );
                    }

                    // Send cancellation token to main thread
                    let _ = token_tx.send(session.cancellation_token_arc());
                    let channel_cancel_token = session.cancellation_token_arc();
                    // Streaming event callback: only show reasoning overlay,
                    // collect content for formatted rendering after completion
                    let anim = animation_t.clone();
                    let cancelled_cb = cancelled_t.clone();
                    let reasoning_active = reasoning_active_cb.clone();
                    let reasoning_frame =
                        std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let reasoning_lines_displayed = reasoning_lines_cb.clone();
                    let reasoning_buf = std::sync::Mutex::new(String::new());
                    let compaction_active =
                        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let compaction_notice_shown =
                        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let thinking_start_r = thinking_start_thread.clone();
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
                                reasoning_lines_displayed
                                    .store(0, std::sync::atomic::Ordering::SeqCst);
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
                                if let Some(delta) =
                                    event.data.get("delta").and_then(|d| d.as_str())
                                {
                                    if !delta.is_empty() {
                                        anim.stop();
                                        clear_reasoning();
                                    }
                                }
                            }
                            LlmEventType::ReasoningDelta => {
                                if let Some(delta) =
                                    event.data.get("delta").and_then(|d| d.as_str())
                                {
                                    if !delta.is_empty() {
                                        anim.stop();
                                        if !reasoning_active
                                            .load(std::sync::atomic::Ordering::SeqCst)
                                        {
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
                                        let elapsed_str = thinking_start_r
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
                                                format!(
                                                    " {}",
                                                    aish_i18n::t("shell.session.thinking")
                                                )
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
                                let error_msg = event
                                    .data
                                    .get("error")
                                    .or_else(|| event.data.get("error_message"))
                                    .and_then(|e| e.as_str())
                                    .unwrap_or("Unknown error");
                                eprintln!("{}", theme::error(&format!("LLM error: {}", error_msg)));
                            }
                            LlmEventType::ToolExecutionStart => {
                                let tool_name = event
                                    .data
                                    .get("tool_name")
                                    .and_then(|t| t.as_str())
                                    .unwrap_or("unknown");
                                if tool_name == "read_file" {
                                    anim.stop();
                                    clear_reasoning();
                                    let path = event
                                        .data
                                        .get("tool_args")
                                        .and_then(|a| a.get("path"))
                                        .and_then(|p| p.as_str())
                                        .unwrap_or("?");
                                    use std::io::Write;
                                    println!(
                                        "{} {}({})",
                                        crate::theme::accent(crate::theme::TOOL_PREFIX),
                                        crate::theme::muted("read_file"),
                                        path
                                    );
                                    let _ = std::io::stdout().flush();
                                }
                            }
                            LlmEventType::ToolExecutionEnd => {
                                let tool_name = event
                                    .data
                                    .get("tool_name")
                                    .and_then(|t| t.as_str())
                                    .unwrap_or("unknown");
                                if tool_name == "read_file" {
                                    let ok = event
                                        .data
                                        .get("ok")
                                        .and_then(|b| b.as_bool())
                                        .unwrap_or(false);
                                    if !ok {
                                        let preview = event
                                            .data
                                            .get("output_preview")
                                            .and_then(|p| p.as_str())
                                            .unwrap_or("error");
                                        use std::io::Write;
                                        println!("{}", theme::error(preview));
                                        let _ = std::io::stdout().flush();
                                    }
                                }
                            }
                            _ => {}
                        }
                        None
                    }));
                    // Register channel-based tools for SSH sessions
                    session.register_tool(Box::new(
                        aish_tools::ChannelBashTool::new(event_tx.clone())
                            .with_cancellation_token(std::sync::Arc::clone(&channel_cancel_token)),
                    ));
                    session.register_tool(Box::new(aish_tools::ChannelAskUserTool::new(
                        event_tx.clone(),
                        answer_rx,
                    )));
                    // Register host_note tool for SSH sessions
                    session.register_tool(Self::make_host_note_tool(shared_host_th.clone()));
                    // Register read_file (restricted to offload paths) for
                    // reading LOCAL offload files in SSH sessions.
                    session.register_tool(Box::new(aish_tools::fs::SshReadFileTool::new()));
                    // Register skill tool with loaded skills snapshot
                    {
                        let snap = skills_snapshot_th.clone();
                        let names = skill_names_th.clone();
                        let lookup = Box::new(move |name: &str| snap.get(name).cloned());
                        let list = Box::new(move || names.clone());
                        session.register_tool(Box::new(aish_tools::SkillTool::new(lookup, list)));
                    }
                    session.register_tool(Box::new(aish_tools::AgentTool::new()));

                    let user_msg_t = ChatMessage::user(&context_for_thread);
                    let result = session
                        .process_input(&user_msg_t, &context_messages_t, Some(&system_msg_t), true)
                        .await;
                    // Report this auxiliary session's cumulative usage so the
                    // main-session footer reflects the real consumption.
                    let aux_stats = session.token_stats();
                    if let Some(merge) = &usage_merge_th {
                        merge(&aux_stats);
                    }
                    let partial = session.take_last_partial_turn();
                    (result, partial)
                });
                if cancelled_t.load(std::sync::atomic::Ordering::SeqCst) {
                    if !partial.is_empty() {
                        Self::append_remote_partial_turn(
                            &conversation_history_t,
                            &context_for_thread,
                            &partial,
                            crate::ai_handler::TURN_NOTE_CANCELLED,
                        );
                    } else if let Ok(pr) = &result {
                        // An Agent short-circuit cancel returns Ok with the
                        // parent-side tool call plus the sub-agent's completed
                        // evidence inside the tool result. Keep that pair in
                        // history so the next turn can answer from it.
                        Self::append_remote_history_tail(
                            &conversation_history_t,
                            &context_for_thread,
                            &pr.new_messages,
                            Some(crate::ai_handler::TURN_NOTE_CANCELLED),
                        );
                    }
                    history_committed_th.store(true, std::sync::atomic::Ordering::SeqCst);
                    return;
                }
                let process_result = result.ok();
                let text = process_result.as_ref().map(|r| r.text.clone());

                // Update conversation history
                {
                    let mut h = conversation_history_t.lock().unwrap();
                    h.push(ChatMessage::user(&context_for_thread));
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
                                crate::ai_handler::TURN_NOTE_PROVIDER_ERROR,
                            ));
                        }
                    }
                    truncate_ssh_history(&mut h);
                }
                history_committed_th.store(true, std::sync::atomic::Ordering::SeqCst);

                // Build AiResponse from text
                let ai_response = match text {
                    Some(ref t) if is_error_correction => {
                        // Render description
                        let mut ec_result = crate::ai_handler::parse_error_correction_response(t);
                        // Issue #545: never offer the original failed command
                        // back as the "fix" — re-running it unchanged is not a
                        // correction. Drop it so the PTY layer has nothing to
                        // confirm or execute.
                        {
                            let failed_cmd = extract_failed_command(&query.recent_output);
                            if let Some(c) = &ec_result.command {
                                if c.trim() == failed_cmd.trim() {
                                    ec_result.command = None;
                                }
                            }
                        }
                        if let Some(ref desc) = ec_result.description {
                            if !desc.trim().is_empty() {
                                let _ = std::io::stdout().flush();
                                let mut renderer = crate::renderer::ShellRenderer::new();
                                renderer.set_shared_recorder(shared_recorder_th.clone());
                                renderer.render_separator();
                                renderer.render_markdown(desc);
                                let _ = std::io::stdout().flush();
                            }
                        }
                        Some(aish_pty::AiResponse {
                            command: ec_result.command,
                            display_text: String::new(),
                            followup: None,
                            ask_user: None,
                        })
                    }
                    Some(t) => {
                        // Render formatted markdown
                        if !t.trim().is_empty() {
                            let _ = std::io::stdout().flush();
                            let mut renderer = crate::renderer::ShellRenderer::new();
                            renderer.set_shared_recorder(shared_recorder_th.clone());
                            renderer.render_separator();
                            renderer.render_markdown(t.trim());
                            let elapsed = thinking_start_thread
                                .lock()
                                .unwrap()
                                .map(|s| s.elapsed().as_secs_f64())
                                .unwrap_or(0.0);
                            if elapsed >= 0.1 {
                                let mut elapsed_args = std::collections::HashMap::new();
                                elapsed_args.insert("time".to_string(), format!("{:.1}", elapsed));
                                println!(
                                    "{}",
                                    theme::faint(&aish_i18n::t_with_args(
                                        "shell.thinking_time",
                                        &elapsed_args
                                    ))
                                );
                            }
                            renderer.render_separator();
                            let _ = std::io::stdout().flush();
                        }
                        let command = extract_bash_command(&t);
                        let followup = command.as_ref().map(|_cmd| {
                            Self::build_followup_closure(
                                &api_base_th,
                                &api_key_th,
                                &model_th,
                                codex_auth_path_th.as_deref(),
                                api_th,
                                Some(temperature),
                                max_tokens,
                                &system_msg_th,
                                &query_question_t,
                                &animation_th,
                                &conversation_history_th,
                                shared_host_th.clone(),
                                shared_recorder_th.clone(),
                                usage_merge_th.clone(),
                                secret_scanner_th.clone(),
                                write_policy,
                            )
                        });
                        Some(aish_pty::AiResponse {
                            command,
                            display_text: String::new(),
                            followup,
                            ask_user: None,
                        })
                    }
                    None => Some(aish_pty::AiResponse {
                        command: None,
                        display_text: theme::warning(&aish_i18n::t("shell.session.ai_error")),
                        followup: None,
                        ask_user: None,
                    }),
                };
                let _ = event_tx.send(aish_pty::AiEvent::Done(ai_response));
                let _ = llm_done_tx.send(()); // signal rendering complete
            });

            // Wait for result with Ctrl+C cancellation support
            // Also handles ask_user events from the LLM thread
            enum CallbackEvent {
                Done(Option<aish_pty::AiResponse>),
                AskUser(aish_pty::AskUserRequest, aish_pty::AskUserChannel),
                BashExec {
                    command: String,
                    output_sender: std::sync::mpsc::Sender<aish_pty::BashExecResult>,
                    event_receiver: std::sync::mpsc::Receiver<aish_pty::AiEvent>,
                },
            }
            // Receive the session's cancellation token (sent by the LLM thread)
            let session_cancel_token = token_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .ok();
            let cb_event = loop {
                match event_rx.try_recv() {
                    Ok(aish_pty::AiEvent::Done(ai_response)) => {
                        break Some(CallbackEvent::Done(ai_response));
                    }
                    Ok(aish_pty::AiEvent::AskUser(request)) => {
                        break Some(CallbackEvent::AskUser(
                            request,
                            aish_pty::AskUserChannel {
                                answer_sender: answer_tx.clone(),
                                event_receiver: event_rx,
                            },
                        ));
                    }
                    Ok(aish_pty::AiEvent::BashExec {
                        command,
                        output_sender,
                    }) => {
                        break Some(CallbackEvent::BashExec {
                            command,
                            output_sender,
                            event_receiver: event_rx,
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
                }; // 100ms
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
                            // Ctrl+C pressed — cancel the LLM request
                            cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                            if let Some(ref token) = session_cancel_token {
                                token.cancel();
                            }
                            animation.stop();
                            println!("{}", theme::warning(&t("shell.command_cancelled")));
                            break None;
                        } else if byte[0] == 0x1b {
                            // ESC — check for follow-up bytes (arrow/function
                            // keys send ESC + additional bytes).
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
                                cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                                if let Some(ref token) = session_cancel_token {
                                    token.cancel();
                                }
                                animation.stop();
                                println!("\r\n{}", theme::warning(&t("shell.command_cancelled")));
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
                        // Other bytes during AI processing — discard.
                    }
                }
                // Check timeout (60s)
                if thinking_start
                    .lock()
                    .unwrap()
                    .is_some_and(|s| s.elapsed() > std::time::Duration::from_secs(60))
                {
                    animation.stop();
                    eprintln!("{}", theme::error("LLM timeout (60s)"));
                    break None;
                }
            };

            animation.stop();

            // Clear any residual reasoning lines left on screen (the LLM
            // event callback may have shown reasoning deltas that were not
            // erased because GenerationEnd / ReasoningEnd haven't fired yet).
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

            // Handle the callback event
            match cb_event {
                // Ask_user — return response with ask_user channel
                Some(CallbackEvent::AskUser(request, channel)) => Some(aish_pty::AiResponse {
                    command: None,
                    display_text: String::new(),
                    followup: None,
                    ask_user: Some((request, channel)),
                }),
                // Bash_exec — return command for execution on remote host,
                // with multi-round chaining support.
                Some(CallbackEvent::BashExec {
                    command,
                    output_sender,
                    event_receiver,
                }) => {
                    let shared_event_rx =
                        std::sync::Arc::new(std::sync::Mutex::new(Some(event_receiver)));
                    let shared_done_rx =
                        std::sync::Arc::new(std::sync::Mutex::new(Some(llm_done_rx)));
                    let answer_tx_f = answer_tx.clone();

                    fn make_chain_followup(
                        event_rx: std::sync::Arc<
                            std::sync::Mutex<Option<std::sync::mpsc::Receiver<aish_pty::AiEvent>>>,
                        >,
                        done_rx: std::sync::Arc<
                            std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
                        >,
                        answer_tx: std::sync::mpsc::Sender<aish_pty::AskUserAnswer>,
                        output_sender: std::sync::mpsc::Sender<aish_pty::BashExecResult>,
                        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
                        cancel_token: Option<std::sync::Arc<CancellationToken>>,
                        history_committed: std::sync::Arc<std::sync::atomic::AtomicBool>,
                        animation: std::sync::Arc<crate::animation::SharedAnimation>,
                    ) -> Box<aish_pty::FollowupCallback> {
                        Box::new(
                            move |captured_output: &str| -> Option<aish_pty::AiResponse> {
                                // When the forwarding loop hard-aborts (Ctrl+C
                                // during bashexec) or the user rejects the
                                // command, cancel the LLM session and stop
                                // the tool chain immediately.
                                if captured_output.contains("cancelled by user")
                                    || captured_output.contains("rejected by user")
                                {
                                    cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                                    let _ = output_sender.send(aish_pty::BashExecResult {
                                        output: captured_output.to_string(),
                                    });
                                    if let Some(ref token) = cancel_token {
                                        token.cancel();
                                    }
                                    // Drain remaining events so the LLM thread
                                    // can finish cleanly.
                                    if let Some(rx) = event_rx.lock().unwrap().take() {
                                        drop(rx);
                                    }
                                    AishShell::wait_for_remote_history_commit(&history_committed);
                                    return None;
                                }
                                let _ = output_sender.send(aish_pty::BashExecResult {
                                    output: captured_output.to_string(),
                                });

                                let rx = match event_rx.lock().unwrap().take() {
                                    Some(rx) => rx,
                                    None => return None,
                                };

                                let chain_start = std::time::Instant::now();
                                let chain_timeout = std::time::Duration::from_secs(120);
                                let mut chain_result: Option<Option<aish_pty::AiResponse>> = None;
                                while chain_start.elapsed() < chain_timeout {
                                    match rx.try_recv() {
                                        Ok(aish_pty::AiEvent::BashExec {
                                            command,
                                            output_sender: new_sender,
                                        }) => {
                                            *event_rx.lock().unwrap() = Some(rx);
                                            chain_result = Some(Some(aish_pty::AiResponse {
                                                command: Some(command),
                                                display_text: String::new(),
                                                followup: Some(make_chain_followup(
                                                    event_rx.clone(),
                                                    done_rx.clone(),
                                                    answer_tx.clone(),
                                                    new_sender,
                                                    cancelled.clone(),
                                                    cancel_token.clone(),
                                                    history_committed.clone(),
                                                    animation.clone(),
                                                )),
                                                ask_user: None,
                                            }));
                                            break;
                                        }
                                        Ok(aish_pty::AiEvent::AskUser(request)) => {
                                            chain_result = Some(Some(aish_pty::AiResponse {
                                                command: None,
                                                display_text: String::new(),
                                                followup: None,
                                                ask_user: Some((
                                                    request,
                                                    aish_pty::AskUserChannel {
                                                        answer_sender: answer_tx.clone(),
                                                        event_receiver: rx,
                                                    },
                                                )),
                                            }));
                                            break;
                                        }
                                        Ok(aish_pty::AiEvent::Done(_)) => {
                                            if let Some(drx) = done_rx.lock().unwrap().take() {
                                                let done_start = std::time::Instant::now();
                                                loop {
                                                    if drx.try_recv().is_ok() {
                                                        break;
                                                    }
                                                    if done_start.elapsed() >= chain_timeout {
                                                        break;
                                                    }
                                                    let mut dfds: nix::libc::fd_set =
                                                        unsafe { std::mem::zeroed() };
                                                    unsafe {
                                                        nix::libc::FD_ZERO(&mut dfds);
                                                        nix::libc::FD_SET(
                                                            nix::libc::STDIN_FILENO,
                                                            &mut dfds,
                                                        );
                                                    }
                                                    let mut dtv = nix::libc::timeval {
                                                        tv_sec: 0,
                                                        tv_usec: 100_000,
                                                    };
                                                    let dsel = unsafe {
                                                        nix::libc::select(
                                                            nix::libc::STDIN_FILENO + 1,
                                                            &mut dfds,
                                                            std::ptr::null_mut(),
                                                            std::ptr::null_mut(),
                                                            &mut dtv,
                                                        )
                                                    };
                                                    if dsel > 0 {
                                                        let mut byte = [0u8; 1];
                                                        if unsafe {
                                                            nix::libc::read(
                                                                nix::libc::STDIN_FILENO,
                                                                byte.as_mut_ptr()
                                                                    as *mut nix::libc::c_void,
                                                                1,
                                                            )
                                                        } == 1
                                                        {
                                                            if byte[0] == 0x03 {
                                                                cancelled.store(
                                                                    true,
                                                                    std::sync::atomic::Ordering::SeqCst,
                                                                );
                                                                if let Some(ref token) =
                                                                    cancel_token
                                                                {
                                                                    token.cancel();
                                                                }
                                                                animation.stop();
                                                                let msg = format!(
                                                                    "\r{}\r\n",
                                                                    theme::warning(&t(
                                                                        "shell.command_cancelled"
                                                                    ))
                                                                );
                                                                unsafe {
                                                                    nix::libc::write(
                                                                        nix::libc::STDOUT_FILENO,
                                                                        msg.as_ptr()
                                                                            as *mut nix::libc::c_void,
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
                                                                    cancelled.store(
                                                                        true,
                                                                        std::sync::atomic::Ordering::SeqCst,
                                                                    );
                                                                    if let Some(ref token) =
                                                                        cancel_token
                                                                    {
                                                                        token.cancel();
                                                                    }
                                                                    animation.stop();
                                                                    let msg = format!(
                                                                        "\r{}\r\n",
                                                                        theme::warning(&t("shell.command_cancelled"))
                                                                    );
                                                                    unsafe {
                                                                        nix::libc::write(
                                                                            nix::libc::STDOUT_FILENO,
                                                                            msg.as_ptr()
                                                                                as *mut nix::libc::c_void,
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
                                            }
                                            chain_result = Some(None);
                                            break;
                                        }
                                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                            chain_result = Some(None);
                                            break;
                                        }
                                        Err(std::sync::mpsc::TryRecvError::Empty) => {}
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
                                                cancelled.store(
                                                    true,
                                                    std::sync::atomic::Ordering::SeqCst,
                                                );
                                                if let Some(ref token) = cancel_token {
                                                    token.cancel();
                                                }
                                                animation.stop();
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
                                                chain_result = Some(None);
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
                                                    cancelled.store(
                                                        true,
                                                        std::sync::atomic::Ordering::SeqCst,
                                                    );
                                                    if let Some(ref token) = cancel_token {
                                                        token.cancel();
                                                    }
                                                    animation.stop();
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
                                                    chain_result = Some(None);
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
                                let result = chain_result.unwrap_or(None);
                                if cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                                    AishShell::wait_for_remote_history_commit(&history_committed);
                                }
                                result
                            },
                        )
                    }

                    let followup = make_chain_followup(
                        shared_event_rx,
                        shared_done_rx,
                        answer_tx_f,
                        output_sender,
                        cancelled_fu,
                        session_cancel_token,
                        history_committed.clone(),
                        animation.clone(),
                    );
                    Some(aish_pty::AiResponse {
                        command: Some(command),
                        display_text: String::new(),
                        followup: Some(followup),
                        ask_user: None,
                    })
                }
                // Normal completion — AiResponse already built by LLM thread
                Some(CallbackEvent::Done(ai_response)) => ai_response,
                None => {
                    if cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                        AishShell::wait_for_remote_history_commit(&history_committed);
                    }
                    None
                }
            }
        }))
    }
}
