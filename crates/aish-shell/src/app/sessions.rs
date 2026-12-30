use super::*;

pub(super) const RESUME_LIST_LIMIT: usize = 20;

impl AishShell {
    pub(super) fn select_recent_session(&mut self) {
        let Some(store) = self.session_store.as_ref() else {
            eprintln!("{}", t("shell.resume.session_store_unavailable"));
            return;
        };

        let sessions = match store.list_sessions(RESUME_LIST_LIMIT) {
            Ok(sessions) if sessions.is_empty() => {
                println!("{}", t("shell.resume.no_sessions"));
                return;
            }
            Ok(sessions) => sessions,
            Err(err) => {
                eprintln!(
                    "{}",
                    t_with_args("shell.resume.list_failed", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("error".to_string(), err.to_string());
                        args
                    })
                );
                return;
            }
        };
        let items: Vec<ResumeSessionItem> = sessions
            .iter()
            .map(|session| ResumeSessionItem::from_record(session, &self.session_uuid))
            .collect();
        match select_resume_session(&items) {
            Ok(Some(session_id)) => self.resume_session(&session_id),
            Ok(None) => {}
            Err(_) => self.print_recent_sessions(),
        }
    }

    pub(super) fn print_recent_sessions(&self) {
        let Some(store) = self.session_store.as_ref() else {
            eprintln!("{}", t("shell.resume.session_store_unavailable"));
            return;
        };

        match store.list_sessions(RESUME_LIST_LIMIT) {
            Ok(sessions) if sessions.is_empty() => {
                println!("{}", t("shell.resume.no_sessions"));
            }
            Ok(sessions) => {
                println!(
                    "{}",
                    t_with_args("shell.resume.recent_header", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("limit".to_string(), RESUME_LIST_LIMIT.to_string());
                        args
                    })
                );
                for session in sessions {
                    println!("{}", format_resume_session_row(&session));
                }
                println!("{}", t("shell.resume.list_hint"));
            }
            Err(err) => eprintln!(
                "{}",
                t_with_args("shell.resume.list_failed", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("error".to_string(), err.to_string());
                    args
                })
            ),
        }
    }

    pub(super) fn resume_session(&mut self, session_id: &str) {
        if let Err(err) = self.resume_session_with_options(session_id, true, true) {
            eprintln!("{}", err);
        }
    }

    pub(super) fn resume_session_with_options(
        &mut self,
        session_id: &str,
        persist_current: bool,
        print_success: bool,
    ) -> aish_core::Result<()> {
        if persist_current {
            self.persist_session_snapshot();
        }

        let store = match self.session_store.as_ref() {
            Some(s) => s,
            None => {
                return Err(aish_core::AishError::Session(t(
                    "shell.resume.session_store_unavailable",
                )));
            }
        };

        let session = match store.get_session(session_id) {
            Ok(Some(session)) => session,
            Ok(None) => {
                return Err(aish_core::AishError::Session(t_with_args(
                    "shell.resume.not_found",
                    &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("session_id".to_string(), session_id.to_string());
                        args
                    },
                )))
            }
            Err(err) => return Err(err),
        };

        let snapshot = session.state_snapshot();
        let saved_cwd = snapshot.cwd.clone();
        // Issue #530: kept for the transcript seed below — the recorder
        // wants the snapshot as context messages, the restore path wants
        // the session-model variant.
        let restored_context = snapshot
            .context_messages_snapshot
            .iter()
            .map(|message| aish_context::ContextMessage {
                role: message.role.clone(),
                content: message.content.clone(),
                memory_type: message.memory_type.clone(),
                name: message.name.clone(),
                tool_call_id: message.tool_call_id.clone(),
                tool_calls: message.tool_calls.clone(),
                reasoning_content: message.reasoning_content.clone(),
            })
            .collect::<Vec<_>>();
        self.ai_handler
            .restore_context_messages(restored_context.clone());

        // Issue #530: a legacy session (snapshot but no transcript rows)
        // resumed here must not let its first new turn become the only
        // exported message — seed the snapshot into the transcript once.
        let transcript_is_empty =
            matches!(store.get_ai_messages(&session.session_uuid), Ok(m) if m.is_empty());
        if transcript_is_empty {
            self.resumed_snapshot_for_seed = Some(restored_context.clone());
        }
        if self.config.model != session.model
            || session.api_base.as_deref() != Some(&self.config.api_base)
        {
            self.config.model = session.model.clone();
            if let Some(api_base) = session.api_base.clone() {
                self.config.api_base = api_base;
            }
            self.ai_handler.update_model(
                &self.config.model,
                Some(&self.config.api_base),
                Some(&self.config.api_key),
            );
            self.refresh_config_dependent_tools();
        }

        let target_cwd = saved_cwd
            .filter(|cwd| std::path::Path::new(cwd).is_dir())
            .unwrap_or_else(|| {
                if let Some(missing) = session.state_snapshot().cwd {
                    eprintln!(
                        "{}",
                        t_with_args("shell.resume.cwd_missing", &{
                            let mut args = std::collections::HashMap::new();
                            args.insert("cwd".to_string(), missing);
                            args
                        })
                    );
                }
                self.state.cwd.clone()
            });

        self.session_uuid = session.session_uuid.clone();
        self.ai_handler
            .set_audit_session_uuid(session.session_uuid.clone());
        let opencode_session_id = format!("ses_{}", session.session_uuid);
        self.ai_handler
            .set_opencode_session_id(opencode_session_id.clone());
        if let Some(ai) = &self.inline_ai {
            ai.update_opencode_session_id(&opencode_session_id);
        }
        self.transcript_session.set(session.session_uuid.clone());
        // The supervisor's dialogue belongs to the session being left. Reset it
        // here, in the same block that retargets the transcript/archive handle,
        // so `/resume`, `/fork` and `/sessions` all start from the new
        // session's own turns instead of the previous one's.
        // Durable supervisor memory is deliberately *not* reset: it is
        // board-scoped, so facts outlive a session switch.
        self.board_conversation.reset();
        if transcript_is_empty {
            if let Some(snapshot_messages) = self.resumed_snapshot_for_seed.take() {
                self.ai_handler
                    .seed_transcript_from_snapshot(&snapshot_messages);
            }
        }
        // Issue #748: a snapshot ending on a completed tool round means the
        // previous process terminated mid-turn; annotate the restored evidence
        // before the next model call.
        self.ai_handler.recover_interrupted_turn();
        if target_cwd != self.state.cwd {
            self.state.prev_cwd = Some(self.state.cwd.clone());
            self.state.cwd = target_cwd.clone();
            let _ = std::env::set_current_dir(&target_cwd);
        }
        if let Some(bridge) = &self.agent_bridge {
            bridge.set_session(
                &self.session_uuid,
                &self.state.cwd,
                &self.config.model,
                &self.config.api_base,
            );
        }

        self.restart_pty_with_notice(false)?;
        self.persist_session_snapshot();
        if print_success {
            let message = if restored_context.is_empty() {
                "shell.resume.resumed_empty"
            } else {
                "shell.resume.resumed"
            };
            println!(
                "{}",
                t_with_args(message, &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("session_id".to_string(), self.session_uuid.clone());
                    args
                })
            );
        }
        Ok(())
    }

    /// Handle `/model [name]` — show current model or switch to a new one.
    pub(super) fn refresh_config_dependent_tools(&mut self) {
        self.ai_handler
            .register_tool(Box::new(aish_tools::WebFetchTool::new(
                &self.config.api_base,
                &self.config.api_key,
                &self.config.model,
                Some(self.config.temperature),
                self.config.max_tokens,
            )));
        self.ai_handler
            .register_tool(Box::new(aish_tools::WebSearchTool::from_config(
                &aish_tools::WebSearchConfig::from_env(),
            )));
    }

    pub(super) fn handle_record_command(&mut self, parts: &[&str]) {
        let subcmd = parts.get(1).copied().unwrap_or("");
        let mut guard = self
            .shared_recorder
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        match subcmd {
            "start" => {
                if guard.is_some() {
                    eprintln!("{}", theme::warning(&t("shell.record.already_recording")));
                    return;
                }
                let term_size = crossterm::terminal::size().unwrap_or((80, 24));
                let file_path = crate::recorder::Recorder::generate_file_path();
                match crate::recorder::Recorder::new(file_path.clone(), term_size) {
                    Ok(recorder) => {
                        *guard = Some(recorder);
                        println!(
                            "{}",
                            theme::success(&t_with_args("shell.record.started", &{
                                let mut args = std::collections::HashMap::new();
                                args.insert("path".to_string(), file_path.display().to_string());
                                args
                            }))
                        );
                    }
                    Err(e) => {
                        eprintln!(
                            "{}",
                            theme::error(&t_with_args("shell.record.start_failed", &{
                                let mut args = std::collections::HashMap::new();
                                args.insert("error".to_string(), e.to_string());
                                args
                            }))
                        );
                    }
                }
            }
            "stop" => {
                let elapsed = guard.as_ref().map(|r| r.elapsed()).unwrap_or_default();
                if let Some(mut rec) = guard.take() {
                    let path = rec.file_path().to_path_buf();
                    let _ = rec.flush();
                    let metadata = std::fs::metadata(&path).ok();
                    let size = metadata.map(|m| m.len()).unwrap_or(0);
                    let secs = elapsed.as_secs();
                    let size_str = if size < 1024 {
                        format!("{} B", size)
                    } else {
                        format!("{:.1} KB", size as f64 / 1024.0)
                    };
                    println!(
                        "{}",
                        theme::success(&t_with_args("shell.record.stopped", &{
                            let mut args = std::collections::HashMap::new();
                            args.insert("path".to_string(), path.display().to_string());
                            args.insert("duration".to_string(), secs.to_string());
                            args.insert("size".to_string(), size_str);
                            args
                        }))
                    );
                } else {
                    eprintln!("{}", theme::warning(&t("shell.record.not_recording")));
                }
            }
            _ => {
                if let Some(ref rec) = *guard {
                    let elapsed = rec.elapsed();
                    let path = rec.file_path().display().to_string();
                    let secs = elapsed.as_secs();
                    println!(
                        "{}",
                        theme::warning(&t_with_args("shell.record.recording_status", &{
                            let mut args = std::collections::HashMap::new();
                            args.insert("path".to_string(), path);
                            args.insert("duration".to_string(), secs.to_string());
                            args
                        }))
                    );
                } else {
                    println!("{}", t("shell.record.usage"));
                }
            }
        }
    }
}

/// Session-switch audit attribution, exercised through the real resume path.
///
/// The LLM-level test covers `LlmSession::set_audit_session_uuid` in isolation;
/// this one drives `AishShell::resume_session_with_options` end to end so a
/// propagation call that is dropped or placed on the wrong object cannot pass
/// silently.
#[cfg(all(test, target_os = "linux"))]
mod resume_audit_uuid_tests {
    use super::*;
    use aish_llm::{Tool, ToolCall, ToolResult};

    /// Minimal tool whose default preflight returns `Allow`, so one execution
    /// emits exactly two audit events: `security_decision` + `ai_tool`.
    struct MockProbeTool;

    impl Tool for MockProbeTool {
        fn name(&self) -> &str {
            "audit_probe"
        }

        fn description(&self) -> &str {
            "Probe tool for audit attribution tests"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        fn execute(&self, _args: serde_json::Value) -> ToolResult {
            ToolResult::success("probe ok")
        }
    }

    /// Repoints process-global env vars and restores them on drop.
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

    #[tokio::test]
    // The env lock must span the whole test because the shell reads `HOME` /
    // `XDG_*` lazily across the awaited resume path. A `std::sync::Mutex` is
    // safe here: `#[tokio::test]` runs a current-thread runtime, so nothing on
    // this thread is needed to drive the futures, and sibling tests that want
    // the lock are sync and simply block until this test finishes.
    #[allow(clippy::await_holding_lock)]
    async fn audit_events_follow_session_switch_through_resume() {
        // `AishShell::new` resolves config/data/cache dirs and the security
        // policy from process-global env vars, so this test must not overlap
        // with any sibling test that repoints them.
        let _lock = crate::env_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let config_dir = tmp.path().join("config");
        let data_dir = tmp.path().join("data");
        let cache_dir = tmp.path().join("cache");
        for dir in [&home, &config_dir, &data_dir, &cache_dir] {
            std::fs::create_dir_all(dir).expect("create temp dir");
        }

        let _env = EnvGuard::apply(&[
            ("HOME", home.clone()),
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

        // Audit must be on for the shell to open an audit store at all. The
        // rest of the policy falls back to defaults.
        let policy_dir = config_dir.join("aish");
        std::fs::create_dir_all(&policy_dir).expect("create policy dir");
        std::fs::write(
            policy_dir.join("security_policy.yaml"),
            "audit:\n  enabled: true\n",
        )
        .expect("write policy");

        // Audit and sessions share one database so the query below sees the
        // events the shell writes.
        let db_path = tmp.path().join("aish").join("sessions.db");
        std::fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        let config = ConfigModel {
            model: "test-model".into(),
            api_base: "http://127.0.0.1:1/v1".into(),
            api_key: "test-key".into(),
            session_db_path: Some(db_path.display().to_string()),
            ..Default::default()
        };

        let mut shell = AishShell::new(config.clone(), None).expect("shell construction");
        assert!(
            shell.session_store.is_some(),
            "temp session db should open (`session_db_path`)"
        );
        assert!(
            shell.audit_store.is_some(),
            "temp policy sets `audit.enabled: true`; audit store must open"
        );

        let original_uuid = shell.session_uuid.clone();
        let other_uuid = shell
            .session_store
            .as_ref()
            .expect("session store")
            .create_session(&config.model, Some(&config.api_base))
            .expect("create second session")
            .session_uuid;
        assert_ne!(original_uuid, other_uuid);

        shell.ai_handler.register_tool(Box::new(MockProbeTool));
        let tool_call = ToolCall {
            id: "call-1".into(),
            name: "audit_probe".into(),
            arguments: "{}".into(),
            provider_metadata: None,
        };

        let before = shell
            .ai_handler
            .llm_session_for_test()
            .execute_tool_external(&tool_call)
            .await;
        assert!(before.ok, "pre-switch probe failed: {}", before.output);

        shell
            .resume_session_with_options(&other_uuid, false, false)
            .expect("resume must succeed");
        assert_eq!(shell.session_uuid, other_uuid, "shell session uuid");

        // Idempotent re-registration keeps this assertion about audit
        // attribution rather than tool availability.
        shell.ai_handler.register_tool(Box::new(MockProbeTool));

        let after = shell
            .ai_handler
            .llm_session_for_test()
            .execute_tool_external(&tool_call)
            .await;
        assert!(after.ok, "post-switch probe failed: {}", after.output);

        let events = shell
            .audit_store
            .as_ref()
            .expect("audit store")
            .query(&aish_session::AuditQuery {
                limit: 100,
                ..Default::default()
            })
            .expect("query audit events");

        // `query_audit_events` orders by second-resolution `ts`, so both events
        // of one execution may share a timestamp: compare sorted multisets.
        let bucket = |uuid: &str| -> Vec<String> {
            let mut types: Vec<String> = events
                .iter()
                .filter(|e| e.session_uuid.as_deref() == Some(uuid))
                .map(|e| e.event_type.to_string())
                .collect();
            types.sort();
            types
        };

        assert_eq!(
            bucket(&original_uuid),
            vec!["ai_tool", "security_decision"],
            "pre-switch probe must attribute to the original session; all events: {:?}",
            events
                .iter()
                .map(|e| (e.session_uuid.clone(), e.event_type.to_string()))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            bucket(&other_uuid),
            vec!["ai_tool", "security_decision"],
            "post-switch probe must attribute to the resumed session"
        );

        let probe_events = events
            .iter()
            .filter(|e| e.ai_tool.as_deref() == Some("audit_probe"))
            .count();
        assert_eq!(probe_events, 2, "expected one ai_tool event per probe");
    }

    #[tokio::test]
    // Same reason as the audit test above: `AishShell::new` reads the process
    // environment, so this test holds the shared env lock for its whole life.
    #[allow(clippy::await_holding_lock)]
    async fn a_session_switch_resets_the_dialogue_but_keeps_durable_memory() {
        let _lock = crate::env_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let config_dir = tmp.path().join("config");
        let data_dir = tmp.path().join("data");
        let cache_dir = tmp.path().join("cache");
        for dir in [&home, &config_dir, &data_dir, &cache_dir] {
            std::fs::create_dir_all(dir).expect("create temp dir");
        }

        let _env = EnvGuard::apply(&[
            ("HOME", home),
            ("XDG_CONFIG_HOME", config_dir.clone()),
            ("XDG_DATA_HOME", data_dir),
            ("XDG_CACHE_HOME", cache_dir),
            ("AISH_CONFIG_DIR", config_dir.join("aish")),
            (
                "AISH_SYSTEM_POLICY_PATH",
                tmp.path().join("absent-system-policy.yaml"),
            ),
        ]);

        let config = ConfigModel {
            model: "test-model".into(),
            api_base: "http://127.0.0.1:1/v1".into(),
            api_key: "test-key".into(),
            session_db_path: Some(
                tmp.path()
                    .join("aish")
                    .join("sessions.db")
                    .display()
                    .to_string(),
            ),
            ..Default::default()
        };

        let mut shell = AishShell::new(config.clone(), None).expect("shell construction");
        // Isolated config dir: the store was built there, not in the real one.
        let memory = shell
            .supervisor_memory
            .clone()
            .expect("supervisor memory in a writable isolated config dir");
        assert!(
            memory.lock().path().starts_with(&config_dir),
            "memory must live under AISH_CONFIG_DIR: {:?}",
            memory.lock().path()
        );

        // A turn of the old session, then a fact learned while it was active.
        shell
            .board_conversation
            .record("you", "ALPHA-SECRET-BUDGET");
        shell.board_conversation.record("sup", "noted the budget");
        memory
            .lock()
            .remember(
                aish_supervisor::memory::MemoryKind::Preference,
                "always use the staging cluster first",
                aish_supervisor::memory::MemorySource::Person,
                Some(shell.session_uuid.as_str()),
                None,
            )
            .expect("remember");

        let other_uuid = shell
            .session_store
            .as_ref()
            .expect("session store")
            .create_session(&config.model, Some(&config.api_base))
            .expect("create second session")
            .session_uuid;

        shell
            .resume_session_with_options(&other_uuid, false, false)
            .expect("resume must succeed");

        // The dialogue starts over: the planner of the new session cannot see
        // the previous session's turns (the `/fork` cross-talk defect).
        assert_eq!(shell.board_conversation.turn_count(), 0);
        assert!(
            !shell
                .board_conversation
                .recent()
                .contains("ALPHA-SECRET-BUDGET"),
            "{}",
            shell.board_conversation.recent()
        );
        // Durable memory is board-scoped: the fact outlives the switch, and it
        // is still recoverable by its own words (not by a session filter).
        let recalled: Vec<String> = memory
            .lock()
            .recall("staging cluster", 5)
            .into_iter()
            .map(|entry| entry.text.clone())
            .collect();
        assert!(
            recalled.iter().any(|text| text.contains("staging cluster")),
            "{recalled:?}"
        );
        let block = memory
            .lock()
            .context_block(aish_supervisor::memory::CONTEXT_BLOCK_BYTES);
        assert!(block.contains("staging cluster"), "{block}");
    }
}
