use super::*;

impl AishShell {
    /// Create a new shell instance from the given configuration.
    ///
    /// `config_source` is the path the config was actually loaded from
    /// (`--config` or the resolved default); the welcome panel displays it
    /// instead of a hardcoded `~/.config/aish/config.yaml`.
    pub fn new(
        config: ConfigModel,
        config_source: Option<&std::path::Path>,
    ) -> aish_core::Result<Self> {
        // Set terminal defaults and load bash environment
        environment::ensure_terminal_defaults();
        let _new_vars = environment::load_bash_env();
        // Honor config.output_language for AI responses (overrides LANG).
        crate::ai_handler::set_output_language_override(config.output_language.clone());

        let state = ShellState::new();

        // Initialize LLM session
        let mut llm_session = llm_session_from_config(&config);
        let context_budget_policy = context_budget_policy_from_config(&config);
        llm_session.set_context_budget_policy(context_budget_policy.clone());

        // Initialize Langfuse observability if configured
        if config.enable_langfuse {
            if let Some(lf_config) = LangfuseConfig::from_parts(
                config.langfuse_public_key.as_deref(),
                config.langfuse_secret_key.as_deref(),
                config.langfuse_host.as_deref(),
            ) {
                llm_session.set_langfuse(LangfuseClient::new(lf_config));
                tracing::info!("Langfuse observability enabled");
            }
        }

        // Initialize security manager (before tool registration).
        // security_policy.yaml is the sole authority for security globals.
        let policy = load_policy(None);
        let security_manager = SecurityManager::new(policy.clone());
        llm_session.set_tool_output_scanner(security_manager.secret_scanner().clone());
        let input_guard =
            aish_security::input_guard::InputGuard::from_policy(security_manager.policy());
        // Live policy slot shared with BashTool preflight (same effective values
        // as SecurityManager; updated again on `/setting` Security edits).
        let policy_slot: aish_tools::bash::PolicySlot =
            std::sync::Arc::new(std::sync::Mutex::new(Some(policy)));

        // Register tools. The set itself lives in `aish_tools::build_tools`, so
        // the shell, the supervisor daemon and the verification turn cannot
        // drift apart; this block only wires the shell's live slots into it.
        let mut tool_registry = ToolRegistry::new();
        // Shared PTY slot — will be populated after PersistentPty starts.
        let pty_slot: aish_tools::bash::PtySlot = std::sync::Arc::new(std::sync::Mutex::new(None));
        // Shared secret vault slot — populated after AishShell construction.
        let vault_slot: aish_tools::bash::VaultSlot =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let snapshot_store: aish_tools::fs::SharedSnapshotStore =
            std::sync::Arc::new(std::sync::Mutex::new(aish_tools::fs::SnapshotStore::new()));
        let tool_slots = aish_tools::build::ToolSlots::interactive(
            pty_slot.clone(),
            policy_slot.clone(),
            vault_slot.clone(),
            snapshot_store.clone(),
            Arc::new(crate::tui::run_ask_user_request),
            llm_session.cancellation_token_arc(),
        );
        for tool in aish_tools::build::build_tools(
            &config,
            &tool_slots,
            aish_tools::build::ToolProfile::Shell,
        ) {
            tool_registry.register(tool);
        }
        // AgentTool is registered after skill loading so the parent session already
        // has SkillTool when general-purpose / troubleshoot inherit the tool pool.

        // Resolve the configured session database path once (including
        // leading `~`) so the primary store, transcript recorder, and turn
        // checkpointer all open the same file.
        let session_db_path: Option<std::path::PathBuf> = config
            .session_db_path
            .as_ref()
            .map(|path| std::path::PathBuf::from(shellexpand::tilde(path).into_owned()));

        // Open session store (best-effort) — moved before memory tool
        // registration so the session UUID and host are available to the
        // memory store callback as provenance metadata.
        let session_store = match &session_db_path {
            Some(path) => SessionStore::open(Some(path)).ok(),
            None => SessionStore::open(None).ok(),
        };
        let session_uuid = if let Some(ref store) = session_store {
            // Daemon-mode children inherit the PTY session id via
            // AISH_SESSION_ID; reusing it as the persisted session UUID lets
            // `aish -c` correlate live sessions with their history counts.
            // Standalone shells have no such var, and nested shells (aish
            // launched inside a daemon PTY) hit a taken row, both of which
            // fall back to a fresh UUID so no foreign session is hijacked.
            let daemon_session_id = std::env::var("AISH_SESSION_ID")
                .ok()
                .filter(|id| !id.is_empty());
            match store.create_session_with_uuid(
                daemon_session_id.as_deref().unwrap_or_default(),
                &config.model,
                Some(&config.api_base),
            ) {
                Ok(record) => record.session_uuid,
                Err(_) => uuid::Uuid::new_v4().to_string(),
            }
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        // OpenCode Go routes requests by conversation; reuse the persisted
        // session UUID so prompt caching stays stable across turns.
        llm_session.set_opencode_session_id(format!("ses_{session_uuid}"));
        let agent_bridge = crate::agent_bridge::AgentBridge::from_env();
        if let Some(bridge) = &agent_bridge {
            let cwd = std::env::current_dir()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            bridge.set_session(&session_uuid, &cwd, &config.model, &config.api_base);
        }
        let audit_host = sysinfo::System::host_name();
        // Initialize shared memory manager (best-effort)
        let memory_manager: SharedMemoryManager = Arc::new(Mutex::new(
            MemoryManager::new(MemoryManager::default_path()).ok(),
        ));
        // The supervisor's own memory, next to `config.yaml` and `MEMORY.md`.
        // Built here so the panel, the prompt loop and the worker path share
        // one handle; a config directory that cannot be written yields `None`
        // and the board simply runs without memory (`AISH_CONFIG_DIR` is
        // honoured by `ConfigLoader::config_dir`, so an isolated profile never
        // writes into the real one).
        let supervisor_memory: Option<aish_supervisor::memory::SharedSupervisorMemory> =
            match aish_supervisor::memory::SupervisorMemory::open(
                &aish_config::ConfigLoader::config_dir(),
                security_manager.secret_scanner().clone(),
            ) {
                Ok(memory) => Some(Arc::new(parking_lot::Mutex::new(memory))),
                Err(error) => {
                    tracing::warn!(%error, "supervisor memory unavailable");
                    None
                }
            };

        // The memory tool's callbacks live in `aish_tools` so the shell, the
        // supervisor daemon and its workers share one implementation.
        let memory_tool = aish_tools::MemoryTool::wire(aish_tools::MemoryWiring {
            mm: memory_manager.clone(),
            session_uuid: Some(session_uuid.clone()),
            audit_host: audit_host.clone(),
            scanner: Some(security_manager.secret_scanner().clone()),
        });
        tool_registry.register(Box::new(memory_tool));
        // Load skills (passive SKILL.md content, not executable scripts).
        // Skills always load regardless of `enable_scripts` — that flag only
        // gates lifecycle hooks and .aish script execution.
        let mut skill_manager = SkillManager::new();
        let _ = skill_manager.load_all_skills();
        let skill_count = skill_manager.list_skills().len();
        let seed_migration_notice = skill_manager.take_seed_migration_notice();

        // One shared catalogue: the AI turn reads it, the SkillTool reads it,
        // and the background hot-reloader updates it on its own thread. The
        // prompt loop never touches either side of that reload.
        // Watch configured roots even when they do not exist yet: the first
        // runtime skill install creates the user root, and the watcher must
        // discover it without requiring a restart.
        let skill_dirs = skill_manager.get_skill_dirs();
        let skill_manager = Arc::new(Mutex::new(skill_manager));
        let skill_hot_reloader = if skill_dirs.is_empty() {
            None
        } else {
            let reloader = SkillHotReloader::new(skill_dirs, Arc::clone(&skill_manager));
            reloader.start();
            Some(reloader)
        };

        // Wire SkillTool to the live manager (not a startup snapshot) so a
        // hot-reloaded skill is immediately available to the model's tool.
        let skill_tool = {
            let lookup_manager = Arc::clone(&skill_manager);
            let lookup = Box::new(move |name: &str| {
                let manager = lookup_manager.lock().unwrap_or_else(|e| e.into_inner());
                manager
                    .get_skill(name)
                    .filter(|s| !s.quarantined)
                    .map(|s| aish_tools::SkillInfo {
                        name: s.metadata.name.clone(),
                        content: s.content.clone(),
                        description: s.metadata.description.clone(),
                        base_dir: s.base_dir.clone(),
                        context: s.metadata.context,
                        agent: s.metadata.agent.clone(),
                        allowed_tools: s.metadata.allowed_tools.clone(),
                        quarantined: s.quarantined,
                    })
            });
            let list_manager = Arc::clone(&skill_manager);
            let list = Box::new(move || {
                let manager = list_manager.lock().unwrap_or_else(|e| e.into_inner());
                manager
                    .list_skills()
                    .iter()
                    .filter(|s| !s.quarantined)
                    .map(|s| s.metadata.name.clone())
                    .collect()
            });
            aish_tools::SkillTool::new(lookup, list)
        };
        tool_registry.register(Box::new(skill_tool));
        tool_registry.register(Box::new(aish_tools::AgentTool::new()));
        // Register skill registry tools (search + install) from config.
        {
            let registry_configs: Vec<aish_skills::registry::RegistryConfig> = config
                .skills
                .registries
                .iter()
                .map(|r| aish_skills::registry::RegistryConfig {
                    name: r.name.clone(),
                    registry_type: r.registry_type.clone(),
                    enabled: r.enabled,
                    url: r.url.clone(),
                })
                .collect();
            tool_registry.register(Box::new(aish_tools::SkillSearchTool::new(
                registry_configs.clone(),
            )));
            tool_registry.register(Box::new(aish_tools::SkillInstallTool::new(
                registry_configs,
            )));
            tool_registry.register(Box::new(aish_tools::SkillTrustTool));
        }

        // MCP client: resolve the `mcp:` section, surface config warnings once
        // at startup, then register one gateway tool per enabled server. These
        // are only registered for the main session — restricted SSH-followup /
        // channel sessions build their own reduced tool sets and must stay
        // MCP-free.
        let mut mcp_manager: Option<std::sync::Arc<aish_mcp::McpManager>> = None;
        // Names of the gateway tools registered below, so a later `/mcp`
        // reconfiguration can unregister exactly those and rebuild them.
        let mut mcp_tool_names: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        {
            let (mcp_settings, warnings) = aish_mcp::resolve_settings(&config.mcp);
            for warning in &warnings {
                let mut args = std::collections::HashMap::new();
                args.insert("warning".to_string(), warning.clone());
                println!("{}", t_with_args("shell.mcp.config_warning", &args));
            }
            if !mcp_settings.is_inactive() {
                let existing_names: std::collections::HashSet<String> = tool_registry
                    .tool_names()
                    .into_iter()
                    .map(str::to_string)
                    .collect();
                let manager = aish_mcp::McpManager::new(mcp_settings);
                for tool in aish_mcp::gateway_tools(&manager) {
                    let name = tool.name().to_string();
                    if existing_names.contains(&name) {
                        tracing::warn!(
                            "MCP gateway tool `{name}` collides with an existing tool; skipping"
                        );
                        continue;
                    }
                    mcp_tool_names.insert(name);
                    tool_registry.register(tool);
                }
                mcp_manager = Some(manager);
            }
        }

        // Server names offered by `/mcp <sub> <server>` completion: whatever
        // the runtime knows, plus everything in the config so a name completes
        // before its server connected and after it was disabled.
        let mcp_completion_names = std::sync::Arc::new(std::sync::Mutex::new(
            collect_mcp_completion_names(mcp_manager.as_ref(), &config.mcp),
        ));

        let tools: Vec<(String, Box<dyn aish_llm::Tool>)> = tool_registry.drain_tools();
        for (_name, tool) in tools {
            llm_session.register_tool(tool);
        }

        // Open audit store when audit is enabled in the security policy.
        let audit_enabled = security_manager.policy().audit_enabled;
        let audit_store = if audit_enabled {
            let audit_path = security_manager
                .policy()
                .audit_log_path
                .as_deref()
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    config
                        .session_db_path
                        .as_ref()
                        .map(|s| std::path::PathBuf::from(s))
                });
            let open_result = match audit_path {
                Some(ref p) => aish_session::AuditStore::open(Some(p)),
                None => aish_session::AuditStore::open(None),
            };
            match open_result {
                Ok(store) => Some(std::sync::Arc::new(store)),
                Err(e) => {
                    let msg = format!(
                        "audit is enabled in security policy but the audit store failed to open: {e}"
                    );
                    tracing::error!("{msg}");
                    eprintln!("WARNING: {msg}");
                    None
                }
            }
        } else {
            None
        };
        let audit_user = current_user_name();

        // Resolve memory config (use defaults if not specified)
        let memory_config = config.memory.clone().unwrap_or_default();

        // Track whether content was streamed for display coordination
        let streamed_content = Arc::new(AtomicBool::new(false));

        // Shared animation controlled by event callback
        let animation: Arc<SharedAnimation> = Arc::new(SharedAnimation::new());
        // Shared recorder for terminal session recording
        let shared_recorder = crate::recorder::new_shared_recorder();
        // Shared renderer for streaming markdown re-rendering
        let renderer = Arc::new(Mutex::new(ShellRenderer::new()));
        renderer
            .lock()
            .unwrap()
            .set_shared_recorder(shared_recorder.clone());
        let renderer_ref = renderer.clone();

        // Set up LLM event callback for real-time streaming display
        let streamed_flag = streamed_content.clone();
        let content_started = Arc::new(AtomicBool::new(false));
        let content_started_flag = content_started.clone();
        let reasoning_buf = Arc::new(Mutex::new(String::new()));
        let reasoning_buf_ref = reasoning_buf.clone();
        let animation_ref = animation.clone();
        // TTFT tracking state
        let thinking_start: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let ttft_recorded = Arc::new(AtomicBool::new(false));
        let ttft_value: Arc<Mutex<f64>> = Arc::new(Mutex::new(0.0));
        let thinking_start_ref = thinking_start.clone();
        let ttft_recorded_ref = ttft_recorded.clone();
        let ttft_value_ref = ttft_value.clone();
        // Reasoning display state: whether reasoning overlay is on-screen
        // and a frame counter for the spinner.
        let reasoning_active = Arc::new(AtomicBool::new(false));
        let reasoning_active_ref = reasoning_active.clone();
        let reasoning_frame = Arc::new(AtomicUsize::new(0));
        let reasoning_frame_ref = reasoning_frame.clone();
        let reasoning_lines_displayed = Arc::new(AtomicUsize::new(0));
        let reasoning_lines_displayed_ref = reasoning_lines_displayed.clone();
        let compaction_active = Arc::new(AtomicBool::new(false));
        let compaction_active_ref = compaction_active.clone();
        let compaction_notice_shown = Arc::new(AtomicBool::new(false));
        let compaction_notice_shown_ref = compaction_notice_shown.clone();
        let sub_agent_active_count = Arc::new(AtomicU32::new(0));
        let sub_agent_active_count_ref = sub_agent_active_count.clone();
        let sub_agent_animation = Arc::new(SubAgentThinkingAnimation::new());
        let sub_agent_animation_ref = sub_agent_animation.clone();
        let ai_op_generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let ai_op_generation_cb = ai_op_generation.clone();
        // Stable per-spawn ordinals (#1, #2, …) so interleaved sub-agent
        // tool rows pair deterministically with their start rows.
        let spawn_ordinals = crate::llm_event_ui::new_shared_spawn_ordinals();
        let spawn_ordinals_ref = spawn_ordinals.clone();

        // Shared history of collapsed bash outputs for Ctrl+O browsing.
        let expand_history = Arc::new(Mutex::new(crate::expand_history::ExpandHistory::new()));
        let expand_history_ref = expand_history.clone();
        // Snapshot of (file_path, old_content) captured at ToolExecutionStart
        // for write_file/edit_file, used to render a colored diff at end.
        let file_edit_snapshot: Arc<parking_lot::Mutex<Option<(String, String)>>> =
            Arc::new(parking_lot::Mutex::new(None));
        let file_edit_snapshot_ref = file_edit_snapshot.clone();

        // Set global Ctrl+O live handler for bash output viewing during
        // PTY command execution.
        aish_pty::ctrl_o::set_handler(Box::new(|buffer: &[u8]| {
            let content = String::from_utf8_lossy(buffer);
            let lines = content.lines().count();
            let title = format!("Live output ({} lines)", lines);
            let panel = aish_ui::ExpandPanel::new(&title, &content);
            let _ = aish_ui::PanelRuntime::new().run(panel);
        }));

        // Set global Ctrl+O browse handler for viewing collapsed output
        // history during AI streaming (called from the EscWatcher thread).
        {
            let history = expand_history_ref.clone();
            aish_pty::ctrl_o::set_browse_handler(Box::new(move || {
                // Clone data first to avoid holding MutexGuard during blocking TUI.
                let snapshot: Vec<crate::expand_history::ExpandRecord> = {
                    let hist = history.lock().unwrap();
                    if hist.is_empty() {
                        return;
                    }
                    hist.clone_records()
                };
                let records: Vec<aish_ui::HistoryRecord> = snapshot
                    .iter()
                    .map(|r| aish_ui::HistoryRecord {
                        command: r.command.clone(),
                        line_count: r.line_count,
                        time: r.time.clone(),
                    })
                    .collect();
                let mut panel_args = std::collections::HashMap::new();
                panel_args.insert("count".into(), records.len().to_string());
                let title = aish_i18n::t_with_args("shell.panel.history_title", &panel_args);
                let panel = aish_ui::HistoryPanel::new(&title, records)
                    .with_footer_hint(aish_i18n::t("shell.panel.history_footer"))
                    .with_lines_label(aish_i18n::t("shell.panel.lines_label"));
                if let Ok(aish_ui::PanelOutcome::Submitted(outcome)) =
                    aish_ui::PanelRuntime::new().run(panel)
                {
                    let idx = outcome.selected_index.min(snapshot.len().saturating_sub(1));
                    let rec = &snapshot[idx];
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
            }));
        }

        let shared_recorder_cb = shared_recorder.clone();
        // Live ticket state for the fullscreen front end. It is filled by the
        // supervisor's own commands (a ticket per accepted request), not by
        // scraping LLM events: a raw event stream has no ticket to attach to.
        let supervisor = Arc::new(aish_supervisor::Supervisor::new());
        // The same budget and backoff the daemon installs, so a ticket retried
        // by the in-process supervisor waits exactly as long as one retried by
        // the daemon for the same config.
        supervisor.set_retry_policy(aish_supervisor::RetryPolicy::new(
            config.supervisor.max_attempts,
            config.supervisor.retry_backoff_secs,
        ));
        supervisor.set_proactive_policy(crate::board_proactive::effective_proactive_policy(
            &config.supervisor,
        ));
        // The result card's token budget is process-wide, so the in-process
        // supervisor installs the same value the daemon does: a config or env
        // override must not apply to only one of the two hosts. The first
        // install wins, which is why both call sites use the same reader.
        aish_supervisor::card::set_token_budget(
            aish_supervisor::card::token_budget_from_env() as usize
        );
        // Capture the cancellation token so the event callback can check
        // is_cancelled() before starting animations — late LLM events
        // arriving after Ctrl+C would otherwise restart the animation
        // thread, leaking it.
        let cancel_token_for_cb = llm_session.cancellation_token_arc();

        // Per-operation generation: the callback captures the generation
        // at OpStart and rejects events whose generation is stale (from a
        // prior cancelled operation whose token was reset).
        let op_gen = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let ai_op_generation_cb_ref = ai_op_generation_cb.clone();

        let agent_bridge_cb = agent_bridge.clone();
        let event_callback: Arc<dyn Fn(LlmEvent) -> Option<LlmCallbackResult> + Send + Sync> =
            Arc::new(move |event: LlmEvent| {
                // Reject events from a stale (older) operation whose token
                // was reset by a newer operation.
                let is_stale = || {
                    op_gen.load(Ordering::SeqCst) != ai_op_generation_cb_ref.load(Ordering::SeqCst)
                };
                if let Some(bridge) = &agent_bridge_cb {
                    if !is_stale() && !crate::llm_event_ui::sub_agent_llm_event(&event) {
                        bridge.on_llm_event(&event);
                    }
                }
                // This callback exists to draw: tool panels, streaming text,
                // spinners. On a pipe or a file — `aish --exec`, a caller
                // capturing the answer, output redirected to a log — those
                // drawings are not the answer, they are noise wrapped around
                // it, and the caller cannot tell the two apart. So when stdout
                // is not a terminal the whole presentation is skipped. The
                // callback is pure output: every branch returns `None`, so
                // returning early changes nothing but what is printed.
                if !crate::animation::animation_allowed() {
                    return None;
                }

                // Helper: clear multi-line reasoning overlay and reset state.
                let clear_reasoning = || {
                    let prev = reasoning_lines_displayed_ref.swap(0, Ordering::SeqCst);
                    if prev > 0 {
                        print!("\x1b[{}A", prev);
                        for _ in 0..prev {
                            print!("\r\x1b[K\n");
                        }
                        print!("\x1b[{}A", prev);
                        let _ = io::stdout().flush();
                    }
                    reasoning_active_ref.store(false, Ordering::SeqCst);
                };

                // Start `anim` with label only if the operation has not been
                // cancelled and is not stale.  Re-check after start() to
                // close the TOCTOU window between is_cancelled() and start().
                let guarded_start = |anim: &SharedAnimation, label: &str| {
                    if !cancel_token_for_cb.is_cancelled() && !is_stale() {
                        anim.start(label);
                        if cancel_token_for_cb.is_cancelled() {
                            anim.stop();
                        }
                    }
                };
                // Same guard for sub-agent animation (two-arg start).
                let guarded_start_sub =
                    |anim: &SubAgentThinkingAnimation, prefix: &str, label: &str| {
                        if !cancel_token_for_cb.is_cancelled() && !is_stale() {
                            anim.start(prefix, label);
                            if cancel_token_for_cb.is_cancelled() {
                                anim.stop();
                            }
                        }
                    };

                match event.event_type {
                    LlmEventType::OpStart => {
                        // Operation begins — start thinking animation
                        *thinking_start_ref.lock().unwrap() = Some(Instant::now());
                        ttft_recorded_ref.store(false, Ordering::SeqCst);
                        *ttft_value_ref.lock().unwrap() = 0.0;
                        reasoning_frame_ref.store(0, Ordering::SeqCst);
                        reasoning_lines_displayed_ref.store(0, Ordering::SeqCst);
                        reasoning_active_ref.store(false, Ordering::SeqCst);
                        compaction_active_ref.store(false, Ordering::SeqCst);
                        compaction_notice_shown_ref.store(false, Ordering::SeqCst);
                        op_gen.store(
                            ai_op_generation_cb_ref.load(Ordering::SeqCst),
                            Ordering::SeqCst,
                        );
                        guarded_start(&animation_ref, &t("shell.status.thinking"));
                    }
                    LlmEventType::OpEnd if crate::llm_event_ui::sub_agent_llm_event(&event) => {
                        // A sub-agent OpEnd marks one sub-session finishing, not the
                        // parent turn end. Ignore it so a fast-finishing sibling does
                        // not reset the active count (or stop the spinner) while other
                        // sub-agents are still running. The count is decremented via
                        // ToolExecutionEnd's saturating subtraction instead.
                    }
                    LlmEventType::OpEnd => {
                        // Operation ends — stop animation and show timing
                        sub_agent_active_count_ref.store(0, Ordering::SeqCst);
                        // New parent turn: restart spawn numbering at #1.
                        crate::llm_event_ui::reset_spawn_ordinals(&spawn_ordinals_ref);
                        animation_ref.stop();
                        let ttft = *ttft_value_ref.lock().unwrap();
                        if ttft >= 0.1 {
                            let mut ttft_args = std::collections::HashMap::new();
                            ttft_args.insert("time".to_string(), format!("{:.1}", ttft));
                            println!(
                                "{}",
                                theme::faint(&aish_i18n::t_with_args(
                                    "shell.thinking_time",
                                    &ttft_args
                                ))
                            );
                        }
                        *thinking_start_ref.lock().unwrap() = None;
                    }
                    LlmEventType::ContextCompactionStart
                        if !compaction_active_ref.swap(true, Ordering::SeqCst) =>
                    {
                        guarded_start(&animation_ref, &t("shell.status.compacting_context"));
                    }
                    LlmEventType::ContextCompactionEnd => {
                        compaction_active_ref.store(false, Ordering::SeqCst);
                        animation_ref.stop();
                        if !compaction_notice_shown_ref.swap(true, Ordering::SeqCst) {
                            if let Some(message) = context_compaction_notice(&event) {
                                println!("{}", theme::faint(&message));
                            }
                        }
                    }
                    LlmEventType::GenerationStart
                        if crate::llm_event_ui::sub_agent_llm_event(&event) =>
                    {
                        animation_ref.stop();
                        clear_reasoning();
                        // Late sub-agent events arriving after Ctrl+C would
                        // restart the animation thread — bail out instead.
                        if cancel_token_for_cb.is_cancelled() || is_stale() {
                            sub_agent_animation_ref.stop();
                            return None;
                        }
                        if let Some(prefix) =
                            crate::llm_event_ui::sub_agent_thinking_animation_prefix(&event)
                        {
                            guarded_start_sub(
                                &sub_agent_animation_ref,
                                &prefix,
                                &t("shell.sub_agent.thinking"),
                            );
                        }
                    }
                    LlmEventType::GenerationStart => {
                        compaction_active_ref.store(false, Ordering::SeqCst);
                        animation_ref.stop();
                        clear_reasoning();
                        // Reset streamed flag so it only reflects the CURRENT
                        // generation, not a previous iteration that included
                        // tool calls with interleaved content.  Without this
                        // reset, tool-call preview text sets the flag to true,
                        // and the final text-only response is never printed.
                        streamed_flag.store(false, Ordering::SeqCst);
                        content_started_flag.store(false, Ordering::SeqCst);
                        reasoning_buf_ref.lock().unwrap().clear();
                        reasoning_frame_ref.store(0, Ordering::SeqCst);
                        renderer_ref.lock().unwrap().reset();
                        if sub_agent_active_count_ref.load(Ordering::SeqCst) == 0 {
                            guarded_start(&animation_ref, &t("shell.status.thinking"));
                        }
                    }
                    LlmEventType::GenerationEnd if react_agent_llm_event(&event) => {}
                    LlmEventType::GenerationEnd
                        if crate::llm_event_ui::sub_agent_llm_event(&event) =>
                    {
                        sub_agent_animation_ref.stop();
                    }
                    LlmEventType::GenerationEnd => {
                        animation_ref.stop();
                        clear_reasoning();
                        // Finalize streaming display (newline + reset)
                        if content_started_flag.load(Ordering::SeqCst) {
                            renderer_ref.lock().unwrap().finalize_stream();
                        }
                    }
                    LlmEventType::ContentDelta
                        if crate::llm_event_ui::sub_agent_llm_event(&event) => {}
                    LlmEventType::ContentDelta => {
                        if let Some(delta) = event.data.get("delta").and_then(|d| d.as_str()) {
                            if !delta.is_empty() {
                                animation_ref.stop();
                                if !ttft_recorded_ref.load(Ordering::SeqCst) {
                                    if let Some(start) = *thinking_start_ref.lock().unwrap() {
                                        let elapsed = start.elapsed().as_secs_f64();
                                        *ttft_value_ref.lock().unwrap() = elapsed;
                                        ttft_recorded_ref.store(true, Ordering::SeqCst);
                                    }
                                }
                                streamed_flag.store(true, Ordering::SeqCst);
                                clear_reasoning();
                                // Robot emoji prefix on first content chunk
                                if !content_started_flag.load(Ordering::SeqCst) {
                                    content_started_flag.store(true, Ordering::SeqCst);
                                    renderer_ref.lock().unwrap().render_separator();
                                    let ai_prefix = theme::muted("🤖 ");
                                    crate::recorder::shared_record_output(
                                        &shared_recorder_cb,
                                        &ai_prefix,
                                    );
                                    print!("{}", ai_prefix);
                                }
                                // Accumulate delta and print raw text
                                renderer_ref.lock().unwrap().append_delta(delta);
                            }
                        }
                    }
                    LlmEventType::ReasoningStart => {
                        animation_ref.stop();
                        reasoning_active_ref.store(true, Ordering::SeqCst);
                        reasoning_frame_ref.store(0, Ordering::SeqCst);
                        reasoning_lines_displayed_ref.store(0, Ordering::SeqCst);
                        reasoning_buf_ref.lock().unwrap().clear();
                    }
                    LlmEventType::ReasoningDelta => {
                        if let Some(delta) = event.data.get("delta").and_then(|d| d.as_str()) {
                            if !delta.is_empty() {
                                animation_ref.stop();
                                let mut buf = reasoning_buf_ref.lock().unwrap();
                                buf.push_str(delta);

                                // Get last 2 non-empty lines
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

                                let max_cols = crossterm::terminal::size()
                                    .map(|(_, cols)| cols as usize)
                                    .unwrap_or(80)
                                    .max(20)
                                    .saturating_sub(4);

                                let frame = reasoning_frame_ref.fetch_add(1, Ordering::SeqCst);
                                let spinner = crate::theme::spinner_frame(
                                    crate::theme::SPINNER_STATUS,
                                    frame,
                                );
                                let spinner = crate::theme::accent(spinner);

                                // Elapsed time for header
                                let elapsed_str = thinking_start_ref
                                    .lock()
                                    .unwrap()
                                    .map(|s| {
                                        let e = s.elapsed().as_secs_f64();
                                        if e >= 1.0 {
                                            let mut args = std::collections::HashMap::new();
                                            args.insert("elapsed".to_string(), format!("{:.1}", e));
                                            format!(
                                                " {}",
                                                aish_i18n::t_with_args(
                                                    "shell.session.thinking_elapsed",
                                                    &args
                                                )
                                            )
                                        } else {
                                            format!(" {}", aish_i18n::t("shell.session.thinking"))
                                        }
                                    })
                                    .unwrap_or_else(|| {
                                        format!(" {}", aish_i18n::t("shell.session.thinking"))
                                    });

                                let prev = reasoning_lines_displayed_ref.load(Ordering::SeqCst);
                                let new_count = 1 + display_lines.len();

                                // Move cursor up to overwrite previous display
                                if prev > 0 {
                                    print!("\x1b[{}A", prev);
                                }

                                // Header line
                                if display_lines.is_empty() {
                                    print!("\r\x1b[K{}{}...\n", spinner, elapsed_str);
                                } else {
                                    print!("\r\x1b[K{}{}\n", spinner, elapsed_str);
                                }

                                // Content lines
                                for line in &display_lines {
                                    let truncated = truncate_display_width(line.trim(), max_cols);
                                    print!("\r\x1b[K{}\n", crate::theme::muted(&truncated));
                                }

                                // Clear leftover lines from previous larger display
                                for _ in new_count..prev {
                                    print!("\r\x1b[K\n");
                                }

                                // Move cursor back up from extra cleared lines
                                if prev > new_count {
                                    print!("\x1b[{}A", prev - new_count);
                                }

                                reasoning_lines_displayed_ref.store(new_count, Ordering::SeqCst);
                                reasoning_active_ref.store(true, Ordering::SeqCst);
                                let _ = io::stdout().flush();
                            }
                        }
                    }
                    LlmEventType::ReasoningEnd => {
                        clear_reasoning();
                        reasoning_buf_ref.lock().unwrap().clear();
                    }
                    LlmEventType::ToolExecutionStart => {
                        if crate::llm_event_ui::is_parent_agent_spawn_tool_event(&event) {
                            sub_agent_active_count_ref.fetch_add(1, Ordering::SeqCst);
                            animation_ref.stop();
                            sub_agent_animation_ref.stop();
                            clear_reasoning();
                        } else if let Some(name) =
                            event.data.get("tool_name").and_then(|n| n.as_str())
                        {
                            let is_sub_agent =
                                crate::llm_event_ui::sub_agent_context(&event).is_some();
                            if is_sub_agent {
                                sub_agent_animation_ref.stop();
                                animation_ref.stop();
                                clear_reasoning();
                            } else if !react_agent_llm_event(&event) {
                                animation_ref.stop();
                                clear_reasoning();
                            }
                            let args_preview = event
                                .data
                                .get("tool_args")
                                .map(|a| format_tool_args_for_display(name, a))
                                .unwrap_or_default();
                            // Snapshot old file content for write_file/edit_file
                            // so we can render a colored diff at ToolExecutionEnd.
                            if name == "write_file" || name == "edit_file" {
                                let path = event
                                    .data
                                    .get("tool_args")
                                    .and_then(|a| a.get("path"))
                                    .and_then(|p| p.as_str());
                                // Always reset the snapshot slot: Some on
                                // success / new-file, None on failure or when
                                // the tool call lacks a path argument.
                                *file_edit_snapshot_ref.lock() = match path {
                                    Some(path) => match read_diff_preview(Path::new(path)) {
                                        Ok(Some(c)) => Some((path.to_string(), c)),
                                        Ok(None) => None,
                                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                            Some((path.to_string(), String::new()))
                                        }
                                        Err(_) => None,
                                    },
                                    None => None,
                                };
                            }
                            // Ensure we're on a fresh line after content streaming
                            if content_started_flag.load(Ordering::SeqCst) {
                                println!();
                            }
                            let tool_line =
                                if let Some(ctx) = crate::llm_event_ui::sub_agent_context(&event) {
                                    crate::llm_event_ui::format_sub_agent_tool_line(
                                        &ctx,
                                        name,
                                        &args_preview,
                                        &spawn_ordinals_ref,
                                    )
                                } else {
                                    format!(
                                        "{} {} {} {}",
                                        theme::dim(theme::TOOL_BOX_TOP),
                                        theme::accent(theme::TOOL_PREFIX),
                                        theme::accent(name),
                                        theme::muted(&format!("({})", args_preview))
                                    )
                                };
                            crate::recorder::shared_record_output(
                                &shared_recorder_cb,
                                &format!("{}\n", tool_line),
                            );
                            println!("{}", tool_line);
                            let _ = io::stdout().flush();
                            // Start progress spinner for non-interactive tools.
                            // Skip animation when the tool needs interactive
                            // terminal input (sudo password, ssh, TUI apps) —
                            // the spinner's \r\x1b[K would erase the prompt.
                            let is_interactive_tool = matches!(name, "ask_user" | "resolve");
                            let bash_needs_tty = name == "bash"
                                && event
                                    .data
                                    .get("tool_args")
                                    .and_then(|a| a.get("command"))
                                    .and_then(|c| c.as_str())
                                    .is_some_and(aish_tools::bash::command_needs_interactive);
                            if crate::llm_event_ui::sub_agent_context(&event).is_none()
                                && !react_agent_llm_event(&event)
                                && !is_interactive_tool
                                && !bash_needs_tty
                            {
                                guarded_start(&animation_ref, &theme::tool_status_label(name));
                            }
                        }
                    }
                    LlmEventType::ToolExecutionEnd => {
                        if crate::llm_event_ui::is_parent_agent_spawn_tool_event(&event) {
                            // Decrement; saturating so a stray End (no matching Start,
                            // e.g. after an OpEnd reset) cannot underflow the count.
                            sub_agent_active_count_ref
                                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                                    Some(v.saturating_sub(1))
                                })
                                .ok();
                        }
                        // Stop progress spinner started at ToolExecutionStart.
                        animation_ref.stop();
                        // Also stop the sub-agent thinking animation so its
                        // background thread does not keep overwriting the
                        // terminal line with \r\x1b[K while we print the
                        // tool result and status indicator below.
                        sub_agent_animation_ref.stop();
                        let tool_ok = event
                            .data
                            .get("ok")
                            .and_then(|b| b.as_bool())
                            .unwrap_or(true);
                        if let Some(preview) =
                            event.data.get("output_preview").and_then(|p| p.as_str())
                        {
                            // Display collapsed output (first 2 lines) for bash tool,
                            // matching Python's _collapse_output_lines behavior.
                            let tool_name = event
                                .data
                                .get("tool_name")
                                .and_then(|n| n.as_str())
                                .unwrap_or("");
                            let interactive_bash = tool_name == "bash"
                                && event
                                    .data
                                    .get("tool_args")
                                    .and_then(|args| args.get("command"))
                                    .and_then(|command| command.as_str())
                                    .is_some_and(aish_tools::bash::command_needs_interactive);
                            if tool_name == "bash" && !preview.is_empty() && !interactive_bash {
                                let content = strip_tool_output_xml(preview);
                                if !content.is_empty() {
                                    // Use actual total line count from the full
                                    // output (not the truncated preview) for the
                                    // collapse hint.
                                    let total_lines = event
                                        .data
                                        .get("output_total_lines")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or_else(|| content.lines().count() as u64)
                                        as usize;
                                    let mut preview_truncated = event
                                        .data
                                        .get("output_preview_truncated")
                                        .and_then(|v| v.as_bool())
                                        .unwrap_or(false);
                                    // The 512-byte preview may cut only the
                                    // trailing XML wrapper, which stripping
                                    // removes: the preview then holds the whole
                                    // result and must not claim truncation.
                                    let full_output = if preview_truncated
                                        || total_lines > aish_core::TOOL_RESULT_LINES_SHOWN
                                    {
                                        event
                                            .data
                                            .get("output_full")
                                            .and_then(|v| v.as_str())
                                            .map(strip_tool_output_xml)
                                    } else {
                                        None
                                    };
                                    if preview_truncated {
                                        preview_truncated = aish_core::preview_dropped_output(
                                            full_output.as_deref(),
                                            &content,
                                            true,
                                        );
                                    }
                                    let fold_hint = bash_fold_hint(total_lines, preview_truncated);
                                    let offload_paths: Vec<String> = event
                                        .data
                                        .get("output_offload_paths")
                                        .and_then(|v| v.as_array())
                                        .map(|paths| {
                                            paths
                                                .iter()
                                                .filter_map(|p| p.as_str().map(str::to_owned))
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    let rail = theme::dim(theme::TOOL_BOX_MID);
                                    let collapsed = collapse_display_lines(
                                        &content,
                                        aish_core::TOOL_RESULT_LINES_SHOWN,
                                    );
                                    let mut preview_ansi = collapsed
                                        .lines()
                                        .map(|l| format!("{}   {}", rail, theme::dim(l)))
                                        .collect::<Vec<_>>()
                                        .join("\n");
                                    let ctrl_o = theme::bold(&theme::accent("Ctrl+O"));
                                    if let Some(hint) = &fold_hint {
                                        preview_ansi.push_str(&format!(
                                            "\n{}   {}{} ─── {}{}",
                                            rail,
                                            theme::dim("... "),
                                            theme::dim(hint),
                                            ctrl_o,
                                            theme::dim(" to expand ...")
                                        ));
                                        // Ctrl+O keeps 64 KiB; name the file
                                        // holding the complete output when the
                                        // record will be capped.
                                        if !offload_paths.is_empty()
                                            && full_output.as_ref().is_some_and(|full| {
                                                full.len() > crate::expand_history::MAX_OUTPUT_BYTES
                                            })
                                        {
                                            preview_ansi.push_str(&format!(
                                                "\n{}   {}{}",
                                                rail,
                                                theme::dim("full output: "),
                                                theme::dim(&offload_paths.join(", "))
                                            ));
                                        }
                                    }
                                    preview_ansi.push('\n');
                                    if let Some(ctx) =
                                        crate::llm_event_ui::sub_agent_context(&event)
                                    {
                                        preview_ansi =
                                            crate::llm_event_ui::indent_sub_agent_output_block(
                                                &ctx,
                                                preview_ansi.trim_end(),
                                            );
                                        preview_ansi.push('\n');
                                    }
                                    crate::recorder::shared_record_output(
                                        &shared_recorder_cb,
                                        &preview_ansi,
                                    );
                                    print!("{}", preview_ansi);
                                    let _ = io::stdout().flush();
                                    // Only record to expand history when output
                                    // is actually collapsed: whole lines over
                                    // the card height, or a truncated preview.
                                    if fold_hint.is_some() {
                                        let command = event
                                            .data
                                            .get("tool_args")
                                            .and_then(|args| args.get("command"))
                                            .and_then(|c| c.as_str())
                                            .unwrap_or("bash")
                                            .to_string();
                                        let full_output = full_output.unwrap_or(content);
                                        expand_history_ref.lock().unwrap().add(
                                            command,
                                            full_output,
                                            offload_paths,
                                        );
                                    }
                                }
                            }
                        }
                        // Render colored diff for write_file/edit_file tools.
                        // Only consume the snapshot when this End event matches
                        // a write_file/edit_file call — otherwise leave it for
                        // the paired End event of the tool that stored it.
                        let end_tool = event
                            .data
                            .get("tool_name")
                            .and_then(|n| n.as_str())
                            .unwrap_or("");
                        if end_tool == "write_file" || end_tool == "edit_file" {
                            let diff_snapshot = file_edit_snapshot_ref.lock().take();
                            if let Some((path, old_content)) = diff_snapshot {
                                if let Ok(Some(new_content)) = read_diff_preview(Path::new(&path)) {
                                    let diff = theme::render_diff(&old_content, &new_content, 20);
                                    if !diff.is_empty() {
                                        let rail = theme::dim(theme::TOOL_BOX_MID);
                                        let diff_ansi: String = diff
                                            .lines()
                                            .map(|l| format!("{}   {}", rail, l))
                                            .collect::<Vec<_>>()
                                            .join("\n");
                                        println!("{}", diff_ansi);
                                        let _ = io::stdout().flush();
                                    }
                                }
                            }
                        }
                        // Always print completion indicator with box bottom
                        // corner. Include the tool name (and sub-agent child
                        // indent) so Start/End rows pair deterministically.
                        {
                            let mut status_line = crate::llm_event_ui::format_tool_end_line(
                                &event,
                                end_tool,
                                tool_ok,
                                &spawn_ordinals_ref,
                            );
                            // Truncate to the terminal width (ANSI-aware) so
                            // long tool names stay on one line on narrow
                            // terminals instead of wrapping.
                            let max_cols = crossterm::terminal::size()
                                .map(|(cols, _)| cols as usize)
                                .unwrap_or(80);
                            if max_cols > 0 {
                                status_line = truncate_ansi_display_width(&status_line, max_cols);
                            }
                            crate::recorder::shared_record_output(
                                &shared_recorder_cb,
                                &format!("{}\n", status_line),
                            );
                            println!("{}", status_line);
                            let _ = io::stdout().flush();
                        }
                    }
                    LlmEventType::Error => {
                        sub_agent_animation_ref.stop();
                        animation_ref.stop();
                        clear_reasoning();
                        let error_msg = event
                            .data
                            .get("error")
                            .or_else(|| event.data.get("error_message"))
                            .and_then(|e| e.as_str())
                            .unwrap_or("Unknown error");
                        let msg = {
                            let mut args = std::collections::HashMap::new();
                            args.insert("error".to_string(), error_msg.to_string());
                            t_with_args("shell.error.llm_error_message", &args)
                        };
                        eprintln!("{}", theme::error(&msg));
                    }
                    LlmEventType::Cancelled => {
                        sub_agent_animation_ref.stop();
                        animation_ref.stop();
                        clear_reasoning();
                        // Outer AI handlers print `shell.interrupted` once; avoid a second line.
                    }
                    LlmEventType::ToolConfirmationRequired => {
                        // Handled by separate confirmation_callback
                    }
                    LlmEventType::InteractionRequired => {
                        let prompt_text = event
                            .data
                            .get("prompt")
                            .and_then(|p| p.as_str())
                            .unwrap_or("");
                        if !prompt_text.is_empty() {
                            println!("{}", theme::accent(prompt_text));
                        }
                    }
                    _ => {}
                }
                None // Always continue
            });

        llm_session.set_event_callback(event_callback.clone());

        // Set up confirmation callback for tool approval flow
        let agent_bridge_confirm = agent_bridge.clone();
        let confirmation_callback: Arc<
            dyn Fn(&aish_llm::PreflightSecurityContext) -> aish_llm::ApprovalChoice + Send + Sync,
        > = Arc::new(move |ctx: &aish_llm::PreflightSecurityContext| {
            let request_id = agent_bridge_confirm
                .as_ref()
                .map(|bridge| bridge.request_approval(ctx));
            let (choice, from_external) = render_security_context_panel(
                ctx,
                true,
                agent_bridge_confirm.as_deref(),
                request_id.as_deref(),
            );
            if !from_external {
                if let (Some(bridge), Some(request_id)) =
                    (agent_bridge_confirm.as_ref(), request_id.as_deref())
                {
                    let decision = match &choice {
                        aish_llm::ApprovalChoice::Once => aish_agent::ApprovalDecision::Approve,
                        aish_llm::ApprovalChoice::RememberSession => {
                            aish_agent::ApprovalDecision::RememberSession
                        }
                        aish_llm::ApprovalChoice::ReplyToAi => {
                            aish_agent::ApprovalDecision::ReplyToAi
                        }
                        aish_llm::ApprovalChoice::Deny => aish_agent::ApprovalDecision::Deny,
                    };
                    bridge.resolve_approval(request_id, decision);
                }
            }
            choice
        });

        let security_notice_callback: Arc<
            dyn Fn(&aish_llm::PreflightSecurityContext) + Send + Sync,
        > = Arc::new(|ctx: &aish_llm::PreflightSecurityContext| {
            let _ = render_security_context_panel(ctx, false, None, None);
        });

        llm_session.set_confirmation_callback(confirmation_callback);
        llm_session.set_security_notice_callback(security_notice_callback);

        // Session-scoped approval memory: when the user approves a command with
        // "remember", equivalent commands (same host + normalized text) skip
        // confirmation — and the sandbox preflight — for the rest of the session.
        let approval_memory: Arc<parking_lot::Mutex<aish_llm::ApprovalMemory>> =
            Arc::new(parking_lot::Mutex::new(aish_llm::ApprovalMemory::new()));
        llm_session.set_approval_memory(approval_memory.clone());

        if let Some(ref audit) = audit_store {
            let scanner = security_manager.secret_scanner().clone();
            let redactor: Arc<dyn Fn(&str) -> String + Send + Sync> =
                Arc::new(move |text: &str| aish_security::secret::redact_secrets(text, &scanner));
            llm_session.set_audit_context(
                audit.clone() as Arc<dyn aish_core::AuditSink>,
                Some(redactor),
                session_uuid.clone(),
                audit_user.clone(),
                Some(Arc::new(Mutex::new(audit_host.clone()))),
            );
        }

        // Set iteration limit callback: ask user whether to continue after 20 tool-call rounds
        let iteration_limit_callback: Arc<dyn Fn(u32) -> bool + Send + Sync> =
            Arc::new(|iterations: u32| {
                let width = std::env::var("COLUMNS")
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(80);
                let inner_width = width.saturating_sub(4).max(20);
                let border = "─".repeat(inner_width);
                println!();
                println!("{}", theme::warning(&format!("╭{}╮", border)));
                let iter_title = theme::bold(&theme::warning(&aish_i18n::t(
                    "shell.session.iteration_limit_title",
                )));
                print_panel_line(&format!(" {}", iter_title), inner_width);
                print_panel_line("", inner_width);
                print_panel_line(
                    &format!(
                        "  {}",
                        aish_i18n::t_with_args("shell.session.iteration_limit_reached", &{
                            let mut m = std::collections::HashMap::new();
                            m.insert("count".to_string(), iterations.to_string());
                            m
                        },)
                    ),
                    inner_width,
                );
                print_panel_line("", inner_width);
                print_panel_line(
                    &format!(
                        "  {}",
                        theme::accent(&aish_i18n::t("shell.session.iteration_continue_prompt"))
                    ),
                    inner_width,
                );
                println!("{}", theme::warning(&format!("╰{}╯", border)));
                print!("  ");
                let _ = std::io::stdout().flush();

                read_raw_confirmation()
            });

        llm_session.set_iteration_limit_callback(iteration_limit_callback);

        // Shared accumulator for auxiliary sessions (SSH followups, remote
        // queries). They cannot reach the main LlmSession (owned by AiHandler,
        // not Sync), so each auxiliary session reports its cumulative totals
        // here and `session_token_stats()` folds them in at read time.
        let auxiliary_usage: Arc<std::sync::Mutex<aish_llm::TokenStats>> =
            Arc::new(std::sync::Mutex::new(aish_llm::TokenStats::default()));
        let usage_merge_slot: Arc<dyn Fn(&aish_llm::TokenStats) + Send + Sync> = {
            let aux = auxiliary_usage.clone();
            Arc::new(move |stats: &aish_llm::TokenStats| {
                aux.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .merge_totals(stats);
            })
        };

        // Build AI handler with all subsystems
        let mut ai_handler = AiHandler::new(
            llm_session,
            memory_manager.clone(),
            Arc::clone(&skill_manager),
            memory_config,
            config.max_llm_messages,
            config.max_shell_messages,
            config.context_token_budget,
            context_budget_policy,
            config.skills.auto_search,
        );
        // The same store the panel reads: a worker gets the person's standing
        // rules and the environment facts, never decisions or other threads'
        // outcomes (`aish_supervisor::memory::MemoryKind::is_work_rule`).
        ai_handler.set_supervisor_memory(supervisor_memory.clone());
        if let Some(bridge) = &agent_bridge {
            ai_handler.set_agent_bridge(Arc::clone(bridge));
        }

        // Project instruction loading (issue #562): config-driven limits and
        // enable switch; content passes the secret redactor before entering
        // the AI context (same scanner as the audit path).
        ai_handler.set_project_instructions_config(aish_prompts::ProjectInstructionsLimits {
            enabled: config.project_instructions.enabled,
            max_file_bytes: config.project_instructions.max_file_bytes,
            max_total_bytes: config.project_instructions.max_total_bytes,
        });
        {
            let scanner = security_manager.secret_scanner().clone();
            ai_handler.set_project_instructions_redactor(Arc::new(move |text: &str| {
                aish_security::secret::redact_secrets(text, &scanner)
            }));
        }

        // Redact secrets from tool outputs before they enter persistent
        // LLM context (same scanner as the audit path).
        let secret_redactor: crate::turn_checkpoint::SecretRedactor = {
            let scanner = security_manager.secret_scanner().clone();
            Arc::new(move |text: &str| aish_security::secret::redact_secrets(text, &scanner))
        };
        ai_handler.set_secret_redactor(Arc::clone(&secret_redactor));

        // Issue #530: record every context append into the append-only AI
        // transcript so `/export` survives compaction. Shares the session
        // db path (own connection; WAL allows multiple).
        let transcript_session =
            crate::session_transcript::TranscriptSessionHandle::new(session_uuid.clone());
        crate::session_transcript::SessionTranscriptRecorder::open(
            session_db_path.as_deref(),
            transcript_session.clone(),
        )
        .install(&mut ai_handler);

        // Issue #748: durably checkpoint every completed tool round before
        // the next provider await so SIGHUP/SIGKILL cannot lose evidence.
        let turn_checkpoint = Arc::new(crate::turn_checkpoint::DurableTurnCheckpoint::new(
            session_db_path.as_deref(),
            transcript_session.clone(),
            Some(secret_redactor),
        ));
        ai_handler.set_turn_checkpoint(turn_checkpoint);

        // Note: event_callback is already set on the LlmSession before AiHandler takes ownership
        // A non-interactive caller wants the answer and nothing else: the
        // banner, the tip and the changelog would all be mixed into the text it
        // captures. Gating here rather than at each `print!` keeps one flag for
        // the whole "may I talk to a human" question.
        let headless = !crate::animation::animation_allowed();
        let version = env!("CARGO_PKG_VERSION").to_string();
        // After an upgrade, show the Keep-a-Changelog range once (omp-style),
        // sourced from the CHANGELOG.md embedded in this binary. Steady-state
        // launches keep the existing current-version welcome panel.
        let upgrade_summary = prompt::take_startup_changelog_summary(&version);

        // Build the changelog entries + optional range title for the panel.
        // When an upgrade summary exists, the range entries are rendered
        // inside the welcome panel (not above it) so the display stays
        // visually consistent between upgrades and steady-state launches.
        // Single source of truth for the range title so the panel header
        // and the Ctrl+O expand entry can never drift apart.
        let range_title = |prev: &str| {
            let mut args = std::collections::HashMap::new();
            args.insert("current".to_string(), prev.to_string());
            args.insert("latest".to_string(), version.clone());
            aish_i18n::t_with_args("shell.welcome2.changelog_summary_title", &args)
        };
        let (changelog, changelog_title_override) =
            if let Some((_, _, ref prev, ref entries)) = upgrade_summary {
                (entries.clone(), Some(range_title(prev)))
            } else {
                (
                    aish_i18n::changelog::parse_current_changelog(&version),
                    None,
                )
            };
        // The "config:" line shows the file the session actually loaded.
        // Only the home prefix collapses to `~` — no middle-component
        // abbreviation: dot-directories would shrink to "." (`~/.config/...`
        // → `~/./a/...`), which is unreadable, and the panel has room for
        // the full path. The prefix must match on a path-component boundary
        // (`strip_prefix`): a plain string `starts_with` would turn
        // `/home/alice/x.yaml` into `~ice/x.yaml` when home is `/home/al`.
        let home_for_display = dirs::home_dir().unwrap_or_default();
        let config_path: std::borrow::Cow<'_, std::path::Path> = match config_source {
            Some(path) => std::borrow::Cow::Borrowed(path),
            None => std::borrow::Cow::Owned(aish_config::ConfigLoader::default_config_path()),
        };
        let config_path_display = match config_path.strip_prefix(&home_for_display) {
            // The path is exactly the home dir itself — no file to show.
            Ok(rest) if rest.as_os_str().is_empty() => {
                home_for_display.to_string_lossy().to_string()
            }
            Ok(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.to_string_lossy()),
            Err(_) => config_path.to_string_lossy().to_string(),
        };
        if !headless {
            print!(
                "{}",
                prompt::render_welcome(
                    &version,
                    &config.model,
                    skill_count,
                    changelog.clone(),
                    changelog_title_override.as_deref(),
                    &config_path_display,
                )
            );
            let _ = io::stdout().flush();
        }

        // One-shot tip when this launch moved legacy install-seeded skills.
        if let Some(notice) = seed_migration_notice {
            if !headless {
                eprintln!("{}", notice.user_message());
                let _ = io::stderr().flush();
            }
        }

        // Store full changelog in expand_history so Ctrl+O can show all entries
        // when the welcome panel truncates them with "and N more".
        if let Some((_, ref plain, ref prev, _)) = upgrade_summary {
            let cl_title = range_title(prev);
            expand_history.lock().unwrap().add(
                format!("[changelog] {cl_title}"),
                plain.clone(),
                Vec::new(),
            );
        } else if !changelog.is_empty() {
            // Even when there are ≤2 entries, each one is likely truncated
            // in the panel (inner_width ≈ 56 chars). Store the full text so
            // Ctrl+O can expand it.
            let full_text = prompt::format_changelog_full(&version, &changelog);
            let cl_title = prompt::changelog_title(&version);
            expand_history.lock().unwrap().add(
                format!("[changelog] {}", cl_title),
                full_text,
                Vec::new(),
            );
        }

        // The marker advances on the first real user command (see run loop),
        // not here: a transient launch must not consume the upgrade notes.
        let pending_changelog_marker = upgrade_summary.as_ref().map(|_| version.clone());

        // Initialize persistent PTY session
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        let mut pty = aish_pty::PersistentPty::start(&state.cwd, rows, cols).map_err(|e| {
            let mut args = std::collections::HashMap::new();
            args.insert(
                "error".to_string(),
                format!("failed to start persistent PTY: {e}"),
            );
            aish_core::AishError::Pty(t_with_args("shell.general_error", &args))
        })?;
        pty.set_follow_resize(
            aish_config::TerminalResizeMode::parse(&config.terminal_resize_mode)
                .follows_pty_commands(),
        );
        let pty = Arc::new(Mutex::new(pty));

        // Inject PersistentPty into the bash tool slot.
        {
            let mut slot = pty_slot.lock().unwrap();
            *slot = Some(pty.clone());
        }

        let secret_check_closure =
            Self::build_secret_check_closure(security_manager.secret_scanner().clone());

        let secret_vault = std::sync::Arc::new(std::sync::Mutex::new(
            aish_security::secret::SecretVault::new(),
        ));

        // Inject the vault into BashTool's slot so command execution can
        // restore $SECRET_* placeholders.
        {
            let mut guard = vault_slot.lock().unwrap();
            *guard = Some(secret_vault.clone());
        }
        // Read resource thresholds before `config` is moved into Self.
        let resource_thresholds = crate::resource_monitor::Thresholds {
            cpu_percent: config.pty_resource_cpu_percent,
            rss_mb: config.pty_resource_rss_mb,
        };

        // The panel's dialogue is model input and archive content, so it gets
        // the same scanner the audit path and the tool outputs get. Built
        // before the struct literal because `security_manager` is moved into
        // `Self` below.
        let board_conversation = {
            let scanner = security_manager.secret_scanner().clone();
            let mut conversation = crate::board_brain::Conversation::default();
            conversation.set_redactor(Arc::new(move |text: &str| {
                aish_security::secret::redact_secrets(text, &scanner)
            }));
            conversation
        };

        Ok(Self {
            state,
            config,
            ai_handler,
            security_manager,
            policy_slot,
            input_guard,
            secret_check_closure,
            secret_vault,
            auxiliary_usage,
            usage_merge_slot,
            session_store,
            audit_store,
            audit_user,
            audit_host,
            current_remote_host: Arc::new(Mutex::new(None)),
            skill_manager,
            skill_hot_reloader,
            memory_manager: memory_manager.clone(),
            supervisor_memory,
            version,
            operation_in_progress: false,
            pty,
            session_uuid,
            supervisor,
            supervisor_labels: parking_lot::Mutex::new(SessionLabels::default()),
            proactive_card_signals: parking_lot::Mutex::new(ProactiveCardSignals::default()),
            supervisor_client: None,
            supervisor_runtime: None,
            tokio_runtime_for_ui: None,
            board_conversation,
            supervisor_store: None,
            _supervisor_lease: None,
            supervisor_write_fault: Arc::new(StoreWriteFault::default()),
            supervisor_spawn_unconfirmed: false,
            supervisor_store_guard: Arc::new(StoreGuard::default()),
            worker_output: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            worker_blocks: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            transcript_session: transcript_session.clone(),
            resumed_snapshot_for_seed: None,
            streamed_content,
            phase: ShellPhase::Booting,
            interruption: InterruptionState::default(),
            last_ctrl_c: None,
            animation,
            sub_agent_animation: sub_agent_animation.clone(),
            ai_op_generation,
            expand_history,
            resource_monitor: crate::resource_monitor::Monitor::new(resource_thresholds),
            pending_changelog_marker,
            mcp_manager,
            mcp_runtime: None,
            mcp_tool_names,
            mcp_completion_names,
            session_model_override: false,
            session_override_baseline: None,
            last_resource_check: None,
            shared_recorder,
            inline_ai: None,
            approval_memory,
            snapshot_store,
            agent_bridge,
        })
    }

    /// Create a new shell instance and immediately restore an existing session.
    ///
    /// `config_source` follows the same rule as [`Self::new`]: the path the
    /// config was actually loaded from, shown in the welcome panel.
    pub fn resume(
        config: ConfigModel,
        session_id: &str,
        config_source: Option<&std::path::Path>,
    ) -> aish_core::Result<Self> {
        let mut shell = Self::new(config, config_source)?;
        let transient_session_uuid = shell.session_uuid.clone();
        let mut resumed = shell.resume_session_with_options(session_id, false, false);
        if resumed.is_err() && shell.import_agent_session(session_id).is_ok() {
            resumed = shell.resume_session_with_options(session_id, false, false);
        }
        if let Err(err) = resumed {
            if let Some(ref store) = shell.session_store {
                let _ = store.delete_session(&transient_session_uuid);
            }
            if let Some(bridge) = &shell.agent_bridge {
                bridge.delete_session_and_wait(
                    &transient_session_uuid,
                    std::time::Duration::from_millis(500),
                );
            }
            return Err(err);
        }
        if shell.session_uuid != transient_session_uuid {
            if let Some(store) = &shell.session_store {
                let _ = store.delete_session(&transient_session_uuid);
            }
            if let Some(bridge) = &shell.agent_bridge {
                bridge.delete_session(&transient_session_uuid);
            }
        }
        Ok(shell)
    }

    /// Seed a local shell session from a daemon-owned AI session so
    /// `aish resume <id>` can open conversations started by other clients.
    pub(super) fn import_agent_session(&mut self, session_id: &str) -> Result<(), String> {
        if !crate::agent_bridge::enabled_from_env() {
            return Err("agent bridge is disabled".into());
        }
        let socket = crate::agent_bridge::socket_from_env()
            .ok_or_else(|| "agent socket path is unavailable".to_string())?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("agent runtime: {error}"))?;
        let snapshot = runtime.block_on(async {
            let client = aish_agent::AgentClient::connect_initialized(
                &socket,
                "aish-shell-resume",
                env!("CARGO_PKG_VERSION"),
            )
            .await
            .map_err(|error| error.message)?;
            client
                .resume_session(session_id, None)
                .await
                .map_err(|error| error.message)
        })?;
        if snapshot.session.owner != aish_agent::SessionOwner::Daemon {
            return Err("session is owned by an interactive shell".into());
        }
        if snapshot.session.active_turn_id.is_some() {
            return Err("session has an active turn".into());
        }
        let store = self
            .session_store
            .as_ref()
            .ok_or_else(|| "session store is unavailable".to_string())?;
        if store
            .get_session(session_id)
            .map_err(|error| error.to_string())?
            .is_none()
        {
            store
                .create_session_with_uuid(
                    session_id,
                    &snapshot.session.model,
                    snapshot.session.api_base.as_deref(),
                )
                .map_err(|error| error.to_string())?;
        }
        let messages: Vec<aish_session::SessionContextMessage> = snapshot
            .events
            .iter()
            .filter_map(|event| {
                let role = match event.kind {
                    aish_agent::AgentEventKind::UserMessage => "user",
                    aish_agent::AgentEventKind::AssistantMessage => "assistant",
                    _ => return None,
                };
                let text = event.data.get("text").and_then(|value| value.as_str())?;
                if text.is_empty() {
                    return None;
                }
                Some(aish_session::SessionContextMessage {
                    role: role.to_string(),
                    content: text.to_string(),
                    memory_type: aish_core::MemoryType::Llm,
                    name: None,
                    tool_call_id: None,
                    tool_calls: None,
                    reasoning_content: None,
                })
            })
            .collect();
        let snapshot = SessionStateSnapshot {
            cwd: (!snapshot.session.cwd.trim().is_empty()).then(|| snapshot.session.cwd.clone()),
            summary_preview: None,
            context_messages_snapshot: messages,
            updated_at: Some(chrono::Utc::now()),
        };
        store
            .update_session_state(session_id, &snapshot)
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Install a POSIX SIGINT handler that atomically sets the LLM
    /// session's cancellation flag. Returns the previous `SigAction`
    /// so it can be restored via `restore_ai_sigint_handler`.
    pub(super) fn install_ai_sigint_handler(&self) -> Option<nix::sys::signal::SigAction> {
        self.install_ai_sigint_handler_opts(true)
    }

    /// Install the AI SIGINT handler. `bump_generation=false` is for
    /// spawn-only AI paths (`;` quick fix, `/diagnose`): the sub-agent tool
    /// loop never emits a main-session OpStart, so bumping here would leave
    /// `op_gen` unsynced and the event callback would reject every
    /// sub-agent progress event (spinner and tool lines) for the whole turn.
    pub(super) fn install_ai_sigint_handler_opts(
        &self,
        bump_generation: bool,
    ) -> Option<nix::sys::signal::SigAction> {
        use nix::sys::signal::{self, SigAction, SigHandler, SigSet, Signal};

        // Clear any leftover cancellation state from a previous operation.
        self.ai_handler.cancellation_token().reset();
        // Bump the operation generation so the event callback can reject
        // stale events from a prior (cancelled) operation.
        if bump_generation {
            self.ai_op_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let action = SigAction::new(
            SigHandler::Handler(ai_sigint_handler),
            signal::SaFlags::empty(),
            SigSet::empty(),
        );
        unsafe { signal::sigaction(Signal::SIGINT, &action) }.ok()
    }

    /// Restore the SIGINT handler saved by `install_ai_sigint_handler`.
    pub(super) fn restore_ai_sigint_handler(old: Option<nix::sys::signal::SigAction>) {
        CANCEL_TOKEN_PTR.store(std::ptr::null_mut(), Ordering::SeqCst);
        if let Some(old) = old {
            use nix::sys::signal::{self, Signal};
            let _ = unsafe { signal::sigaction(Signal::SIGINT, &old) };
        }
    }
}
