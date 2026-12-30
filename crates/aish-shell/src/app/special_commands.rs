use super::*;

impl AishShell {
    /// Handle special slash commands (/model, /setup, /plan, etc.).
    pub(super) fn handle_special_command(&mut self, input: &str) -> bool {
        let parts: Vec<&str> = input.split_whitespace().collect();
        match parts.first().copied() {
            Some("/help") => {
                let args: Vec<&str> = if parts.len() > 1 {
                    parts[1..].to_vec()
                } else {
                    vec![]
                };
                let result = self.state.handle_builtin("help", &args);
                if let Some(output) = result.output {
                    println!("{}", output);
                }
            }
            Some("/quit") => {
                self.state.should_exit = true;
                return false;
            }
            Some("/model") => self.handle_model_command(&parts),
            Some("/effort") => self.handle_effort_command(&parts),
            Some("/setting") | Some("/settings") => self.handle_setting_command(),
            Some("/setup") => self.run_setup_wizard(),
            Some("/plan") => self.handle_plan_command(&parts),
            Some("/readonly") => self.handle_readonly_command(&parts),
            Some("/compact") => self.handle_compact_command(&parts),
            Some("/token") => self.handle_token_command(),
            Some("/resume") => {
                self.handle_resume_command(&parts);
                return false;
            }
            Some("/feedback") => {
                crate::feedback::run_feedback(&self.config.model, &self.config.api_base);
            }
            Some("/record") => self.handle_record_command(&parts),
            Some("/doctor") => self.handle_doctor_command(&parts),
            Some("/diagnose") => self.handle_failure_diagnose_command(),
            Some("/status") => self.handle_status_command(),
            Some("/delegate") => self.handle_delegate_command(&parts),
            Some("/proactive") => self.handle_proactive_command(),
            Some("/supervisor") => self.handle_supervisor_command(),
            Some("/schedule") => self.handle_schedule_command(&parts),
            Some("/mcp") => self.handle_mcp_command(&parts),
            Some("/live_sessions") => self.handle_live_sessions_command(),
            Some("/kill_live_sessions") => self.handle_kill_live_sessions_command(&parts),
            Some("/undo") => {
                let path = parts
                    .iter()
                    .skip(1)
                    .find(|p| **p != "--force" && **p != "-f")
                    .copied();
                let force = parts.iter().any(|p| *p == "--force" || *p == "-f");
                // Peek without consuming — commit only after the disk restore
                // succeeds, so a failed IO does not lose the snapshot.
                let peeked = {
                    let store = self
                        .snapshot_store
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    match path {
                        Some(p) => store.peek_undo_last_for(std::path::Path::new(p)),
                        None => store.peek_undo_last(),
                    }
                };
                let msg = match peeked {
                    None => aish_i18n::t("shell.undo.nothing_to_undo"),
                    Some(result) => {
                        use aish_tools::fs::DriftStatus;
                        let drift = result.check_drift();
                        let proceed = match (&drift, force) {
                            (DriftStatus::Fresh, _) => true,
                            (DriftStatus::Drifted { .. }, false) => {
                                display_drift_warning(&result, &drift);
                                Self::confirm_action(
                                    &aish_i18n::t("shell.undo.drift_warning"),
                                    &aish_i18n::t("shell.undo.force_prompt"),
                                )
                            }
                            (DriftStatus::Drifted { .. }, true) => {
                                // --force still shows the drift warning and
                                // requires a final y/N confirmation — it is
                                // an explicit advanced option, not a silent
                                // bypass. The difference is that --force uses
                                // a stronger prompt to make the user aware
                                // they are overriding a drift.
                                display_drift_warning(&result, &drift);
                                Self::confirm_action(
                                    &aish_i18n::t("shell.undo.drift_warning"),
                                    &aish_i18n::t("shell.undo.force_confirm"),
                                )
                            }
                        };
                        if !proceed {
                            aish_i18n::t("shell.undo.cancelled")
                        } else {
                            // A delete restore whose file is already gone is
                            // classified Fresh by check_drift, so tolerate the
                            // absence here — otherwise the undo reports an
                            // error and the snapshot is never consumed.
                            // Once the user has confirmed an override of a
                            // detected drift, the apply step must not re-run
                            // the same check and reject it again.
                            let apply_force = force || matches!(drift, DriftStatus::Drifted { .. });
                            let (ok, m) = apply_restore_action(
                                &result,
                                result.content.is_none(),
                                apply_force,
                            );
                            if ok {
                                let mut store = self
                                    .snapshot_store
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                match path {
                                    Some(p) => store.commit_undo_last_for(
                                        std::path::Path::new(p),
                                        result.snapshot_id,
                                    ),
                                    None => store.commit_undo_last(result.snapshot_id),
                                };
                            }
                            m
                        }
                    }
                };
                println!("{}", msg);
            }
            Some("/rollback") => {
                // AI file-edit history (newest first). Selecting one rolls
                // back to before that change, discarding it and all later
                // changes.
                let items: Vec<aish_ui::SearchSelectItem> = {
                    let store = self
                        .snapshot_store
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    store
                        .history()
                        .iter()
                        .rev()
                        .map(|s| {
                            let prior = s.prior_content.as_deref().map(|c| c.len()).unwrap_or(0);
                            aish_ui::SearchSelectItem::new(
                                s.id.to_string(),
                                format!(
                                    "#{} {:>5} {} ({}B prior)",
                                    s.id,
                                    s.op,
                                    s.path.display(),
                                    prior
                                ),
                            )
                        })
                        .collect()
                };
                if items.is_empty() {
                    println!("{}", aish_i18n::t("shell.rollback.empty"));
                } else {
                    let panel = aish_ui::ChoicePanel::new(
                        aish_i18n::t("shell.rollback.title"),
                        aish_i18n::t("shell.rollback.prompt"),
                        items,
                    );
                    let _guard = aish_tools::bash::acquire_interactive_input_guard();
                    let outcome = aish_ui::PanelRuntime::new().run(panel);
                    if let Ok(aish_ui::PanelOutcome::Submitted(aish_ui::ChoiceOutcome::Selected(
                        value,
                    ))) = outcome
                    {
                        if let Ok(id) = value.parse::<u64>() {
                            // Peek -> drift preflight -> show diff -> confirm
                            // -> disk restore -> commit only on success.
                            let peeked = {
                                let store = self
                                    .snapshot_store
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                store.peek_restore(id)
                            };
                            if let Some(actions) = peeked {
                                // Preflight: check drift before touching any
                                // file. A path may have multiple actions in
                                // the batch (one per mutation); only the
                                // FIRST action for a path (the newest
                                // mutation, which the disk should match) is
                                // a valid drift probe — intermediate actions
                                // carry older expected tags that the current
                                // disk content can never match, so checking
                                // them would false-report drift without any
                                // external change.
                                use aish_tools::fs::DriftStatus;
                                use std::collections::HashSet;
                                let mut seen_paths: HashSet<std::path::PathBuf> = HashSet::new();
                                let drifted: Vec<(usize, DriftStatus)> = actions
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(i, a)| {
                                        if !seen_paths.insert(a.path.clone()) {
                                            // Older action for an
                                            // already-checked path.
                                            return None;
                                        }
                                        match a.check_drift() {
                                            DriftStatus::Fresh => None,
                                            d @ DriftStatus::Drifted { .. } => Some((i, d)),
                                        }
                                    })
                                    .collect();

                                let proceed = if !drifted.is_empty() {
                                    // Display impact summary.
                                    let mut summary_args = std::collections::HashMap::new();
                                    summary_args
                                        .insert("count".to_string(), actions.len().to_string());
                                    summary_args
                                        .insert("drifted".to_string(), drifted.len().to_string());
                                    println!(
                                        "{}",
                                        theme::warning(&aish_i18n::t_with_args(
                                            "shell.rollback.drift_summary",
                                            &summary_args,
                                        )),
                                    );
                                    for (idx, drift) in &drifted {
                                        display_drift_warning(&actions[*idx], drift);
                                    }
                                    Self::confirm_action(
                                        &aish_i18n::t("shell.rollback.drift_warning"),
                                        &aish_i18n::t("shell.rollback.confirm"),
                                    )
                                } else {
                                    // No drift, but still show a summary diff
                                    // of what will change before asking.
                                    let mut summary_args = std::collections::HashMap::new();
                                    summary_args
                                        .insert("count".to_string(), actions.len().to_string());
                                    println!(
                                        "{}",
                                        aish_i18n::t_with_args(
                                            "shell.rollback.impact_summary",
                                            &summary_args,
                                        ),
                                    );
                                    for action in &actions {
                                        display_restore_diff(action);
                                    }
                                    Self::confirm_action(
                                        &aish_i18n::t("shell.rollback.confirm_overwrite"),
                                        &aish_i18n::t("shell.rollback.confirm"),
                                    )
                                };

                                if !proceed {
                                    println!("{}", aish_i18n::t("shell.rollback.cancelled"));
                                } else {
                                    // Re-preflight after confirmation: the user
                                    // may have sat on the y/N prompt for minutes,
                                    // and an external change (editor autosave,
                                    // config management) during that window must
                                    // not be silently overwritten. Same per-path
                                    // dedup as the preflight above — only each
                                    // path's newest action is a valid probe.
                                    // Paths the user already saw and accepted
                                    // at preflight must not be re-blocked here;
                                    // only NEW drift from the confirmation
                                    // window aborts the restore.
                                    let confirmed_drift: HashSet<std::path::PathBuf> = drifted
                                        .iter()
                                        .map(|(i, _)| actions[*i].path.clone())
                                        .collect();
                                    let drifted_paths: Vec<String> = {
                                        use aish_tools::fs::DriftStatus;
                                        use std::collections::HashSet;
                                        let mut recheck_seen: HashSet<std::path::PathBuf> =
                                            HashSet::new();
                                        actions
                                            .iter()
                                            .filter(|a| {
                                                recheck_seen.insert(a.path.clone())
                                                    && !confirmed_drift.contains(&a.path)
                                                    && matches!(
                                                        a.check_drift(),
                                                        DriftStatus::Drifted { .. }
                                                    )
                                            })
                                            .map(|a| a.path.display().to_string())
                                            .collect()
                                    };
                                    if !drifted_paths.is_empty() {
                                        let mut args = std::collections::HashMap::new();
                                        args.insert("path".to_string(), drifted_paths.join(", "));
                                        println!(
                                            "{}",
                                            theme::warning(&aish_i18n::t_with_args(
                                                "shell.undo.drift_blocked",
                                                &args,
                                            )),
                                        );
                                    } else {
                                        // Apply every rollback action (reverse order:
                                        // newest first); commit only if all succeed.
                                        let mut all_ok = true;
                                        let mut msgs: Vec<String> = Vec::new();
                                        let mut success_count = 0usize;
                                        for action in &actions {
                                            let (ok, msg) =
                                                apply_restore_action(action, true, true);
                                            msgs.push(msg);
                                            if ok {
                                                success_count += 1;
                                            } else {
                                                all_ok = false;
                                                break;
                                            }
                                        }
                                        if all_ok {
                                            let mut store = self
                                                .snapshot_store
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner());
                                            store.commit_restore(id);
                                        } else {
                                            // Report partial state: which files
                                            // were restored and which were not.
                                            let mut args = std::collections::HashMap::new();
                                            args.insert(
                                                "restored".to_string(),
                                                success_count.to_string(),
                                            );
                                            args.insert(
                                                "total".to_string(),
                                                actions.len().to_string(),
                                            );
                                            println!(
                                                "{}",
                                                theme::warning(&aish_i18n::t_with_args(
                                                    "shell.rollback.partial",
                                                    &args,
                                                )),
                                            );
                                        }
                                        println!("{}", msgs.join("\n"));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Some("/forget-approvals") => self.handle_forget_approvals(),
            Some("/instructions") => self.handle_instructions_command(&parts),
            Some("/audit") => self.handle_audit_command(&parts),
            Some("/memory") => self.handle_memory_command(&parts),
            Some("/skill") => self.handle_skill_command(&parts),
            Some("/export") => self.handle_export_command(&parts),
            Some("/report") => self.handle_report_command(&parts),
            Some("/fork") => self.handle_fork_command(),
            Some("/sessions") => self.handle_sessions_command(),
            _ => {
                eprintln!("{}", {
                    let mut args = std::collections::HashMap::new();
                    args.insert("command".to_string(), input.to_string());
                    t_with_args("shell.unknown_command", &args)
                });
            }
        }
        true
    }

    /// Handle `/forget-approvals` — clear session-scoped command and Host key
    /// approvals so previously remembered confirmations prompt again.
    pub(super) fn handle_forget_approvals(&mut self) {
        let count = {
            let mut memory = self.approval_memory.lock();
            let n = memory.len();
            memory.clear();
            n
        };
        let mut args = std::collections::HashMap::new();
        args.insert("count".to_string(), count.to_string());
        println!(
            "\x1b[36m{}\x1b[0m",
            t_with_args("shell.forget_approvals_cleared", &args)
        );
    }

    /// `/instructions` — session-level toggle for project `AGENTS.md`
    /// instruction loading (issue #562, for troubleshooting).
    ///
    /// Subcommands:
    /// - `/instructions` or `/instructions status` — show the current state
    /// - `/instructions off` — disable for THIS session: clears the
    ///   discovered state AND every project-instruction block from the
    ///   context so no stale rules stay active
    /// - `/instructions on` — re-enable; the next AI turn re-discovers
    pub(super) fn handle_instructions_command(&mut self, parts: &[&str]) {
        let sub = parts.get(1).copied().unwrap_or("status");
        match sub {
            "on" | "off" => {
                let enabled = self
                    .ai_handler
                    .set_project_instructions_session_enabled(sub == "on");
                let state_str = if enabled {
                    t("shell.setting.on")
                } else {
                    t("shell.setting.off")
                };
                let mut args = std::collections::HashMap::new();
                args.insert("state".to_string(), state_str);
                println!(
                    "{}",
                    theme::accent(&t_with_args("shell.instructions_toggled", &args))
                );
            }
            "status" => {
                let enabled = self.ai_handler.project_instructions_enabled();
                let state = self.ai_handler.project_instructions_state();
                let loaded = state.files.len();
                let status = if !enabled {
                    t("shell.setting.off")
                } else if loaded == 0 {
                    t("status.instructions_none")
                } else {
                    let mut args = std::collections::HashMap::new();
                    args.insert("count".to_string(), loaded.to_string());
                    t_with_args("status.instructions_loaded", &args)
                };
                println!("{}: {}", theme::accent(&t("status.instructions")), status);
                crate::status::render_project_instructions(state, enabled)
                    .into_iter()
                    .for_each(|l| println!("{}", l));
            }
            // Unknown subcommands fall through to the status display.
            _ => {
                let enabled = self.ai_handler.project_instructions_enabled();
                let state = self.ai_handler.project_instructions_state();
                crate::status::render_project_instructions(state, enabled)
                    .into_iter()
                    .for_each(|l| println!("{}", l));
            }
        }
    }

    /// `/memory` — view, verify, or forget long-term memories.
    ///
    /// Subcommands:
    /// - `/memory` or `/memory list` — list all entries (active + expired)
    /// - `/memory verify <id>` — re-verify an entry (renews last_verified_at, clears expiry)
    /// - `/memory forget <id>` — delete an entry by ID
    /// - `/memory clear-expired` — remove all expired entries
    pub(super) fn handle_memory_command(&mut self, parts: &[&str]) {
        let sub = parts.get(1).copied().unwrap_or("list");
        let mut guard = self.memory_manager.lock().unwrap();
        let Some(mm) = guard.as_mut() else {
            eprintln!("{}", t("tools.memory.not_available"));
            return;
        };
        match sub {
            "list" => {
                let entries = mm.list();
                if entries.is_empty() {
                    println!("\x1b[36m{}\x1b[0m", t("tools.memory.empty"));
                    return;
                }
                println!("\x1b[36m{}\x1b[0m", t("tools.memory.list_header"));
                for e in entries.iter().rev() {
                    let cat = format!("{:?}", e.category).to_lowercase();
                    let scope = format_scope_short(&e.scope);
                    let mut line = format!("  #{} [{}] {} [{}]", e.id, cat, e.content, scope);
                    if !e.source.is_empty() {
                        line.push_str(&format!(" ({})", e.source));
                    }
                    if let Some(created) = &e.created_at {
                        line.push_str(&format!(" @{}", created));
                    }
                    if aish_memory::MemoryManager::is_expired(e) {
                        line.push_str(&format!(
                            " \x1b[31m[{}]\x1b[0m",
                            t("tools.memory.expired_tag")
                        ));
                    } else if let Some(exp) = &e.expires_at {
                        line.push_str(&format!(" ({}: {})", t("tools.memory.field_expires"), exp));
                    }
                    println!("{}", line);
                }
            }
            "verify" => {
                let id_str = match parts.get(2) {
                    Some(s) => s,
                    None => {
                        eprintln!("{}", t("tools.memory.verify_usage"));
                        return;
                    }
                };
                let id: i64 = match id_str.parse() {
                    Ok(v) => v,
                    Err(_) => {
                        let mut args = std::collections::HashMap::new();
                        args.insert("id".to_string(), id_str.to_string());
                        eprintln!("{}", t_with_args("tools.memory.invalid_id", &args));
                        return;
                    }
                };
                match mm.verify(id, None) {
                    Ok(true) => {
                        let mut args = std::collections::HashMap::new();
                        args.insert("id".to_string(), id.to_string());
                        println!(
                            "\x1b[36m{}\x1b[0m",
                            t_with_args("tools.memory.verified", &args)
                        );
                    }
                    Ok(false) => {
                        let mut args = std::collections::HashMap::new();
                        args.insert("id".to_string(), id.to_string());
                        eprintln!("{}", t_with_args("tools.memory.not_found", &args));
                    }
                    Err(e) => {
                        let mut args = std::collections::HashMap::new();
                        args.insert("error".to_string(), e.to_string());
                        eprintln!("{}", t_with_args("shell.general_error", &args));
                    }
                }
            }
            "forget" => {
                let id_str = match parts.get(2) {
                    Some(s) => s,
                    None => {
                        eprintln!("{}", t("tools.memory.forget_usage"));
                        return;
                    }
                };
                let id: i64 = match id_str.parse() {
                    Ok(v) => v,
                    Err(_) => {
                        let mut args = std::collections::HashMap::new();
                        args.insert("id".to_string(), id_str.to_string());
                        eprintln!("{}", t_with_args("tools.memory.invalid_id", &args));
                        return;
                    }
                };
                match mm.remove(id) {
                    Ok(true) => {
                        let mut args = std::collections::HashMap::new();
                        args.insert("id".to_string(), id.to_string());
                        println!(
                            "\x1b[36m{}\x1b[0m",
                            t_with_args("tools.memory.forgot", &args)
                        );
                    }
                    Ok(false) => {
                        let mut args = std::collections::HashMap::new();
                        args.insert("id".to_string(), id.to_string());
                        eprintln!("{}", t_with_args("tools.memory.not_found", &args));
                    }
                    Err(e) => {
                        let mut args = std::collections::HashMap::new();
                        args.insert("error".to_string(), e.to_string());
                        eprintln!("{}", t_with_args("shell.general_error", &args));
                    }
                }
            }
            "clear-expired" => {
                let expired_ids = mm.expired_entry_ids();
                if expired_ids.is_empty() {
                    println!("\x1b[36m{}\x1b[0m", t("tools.memory.no_expired"));
                    return;
                }
                let count = expired_ids.len();
                for id in &expired_ids {
                    let _ = mm.remove(*id);
                }
                let mut args = std::collections::HashMap::new();
                args.insert("count".to_string(), count.to_string());
                println!(
                    "\x1b[36m{}\x1b[0m",
                    t_with_args("tools.memory.cleared_expired", &args)
                );
            }
            _ => {
                let mut args = std::collections::HashMap::new();
                args.insert("subcommand".to_string(), sub.to_string());
                eprintln!("{}", t_with_args("tools.memory.unknown_subcommand", &args));
            }
        }
    }

    /// `/export [md] [--raw]` — export the current session (AI conversation
    /// + command history) to a Markdown file for postmortem or sharing.
    ///
    /// Default behavior is safe-by-default: all content passes the Secret
    /// Scanner before writing, a preview (path, message/command counts,
    /// redaction hits) is shown and must be confirmed, and the artifact
    /// embeds a machine-readable `redacted:` marker. `--raw` skips
    /// redaction but always requires an explicit high-risk confirmation —
    /// it cannot be pre-approved or remembered.
    pub(super) fn handle_export_command(&self, parts: &[&str]) {
        let Some(opts) = parse_export_args(parts) else {
            eprintln!("{}", t("shell.export.usage"));
            return;
        };
        let Some(store) = self.session_store.as_ref() else {
            eprintln!("{}", t("shell.export.store_unavailable"));
            return;
        };
        let uuid = &self.session_uuid;
        let record = match store.get_session(uuid) {
            Ok(Some(r)) => r,
            Ok(None) => {
                eprintln!("{}", t("shell.export.not_found"));
                return;
            }
            Err(e) => {
                eprintln!(
                    "{}",
                    t_with_args("shell.export.load_failed", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("error".to_string(), e.to_string());
                        args
                    })
                );
                return;
            }
        };
        // Export the full history. The 100k cap is effectively unbounded for
        // any real session, so a long-lived archive is never silently truncated.
        let history = match store.get_history(uuid, 100_000) {
            Ok(h) => h,
            Err(e) => {
                eprintln!(
                    "{}",
                    t_with_args("shell.export.load_failed", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("error".to_string(), e.to_string());
                        args
                    })
                );
                return;
            }
        };
        let snap = record.state_snapshot();

        // Issue #530: prefer the append-only AI transcript, which keeps the
        // full conversation even after micro/full compaction rewrote the
        // context snapshot. Sessions persisted by older builds have no
        // transcript rows yet — fall back to the (compacted) snapshot there.
        let ai_messages = match store.get_ai_messages(uuid) {
            Ok(messages) if !messages.is_empty() => messages,
            Ok(_) => snap.context_messages_snapshot.clone(),
            Err(e) => {
                eprintln!(
                    "{}",
                    t_with_args("shell.export.load_failed", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("error".to_string(), e.to_string());
                        args
                    })
                );
                return;
            }
        };
        // Surface transcript write failures: once the transcript is
        // non-empty it is the export source, so failed appends are silent
        // permanent gaps unless warned about here (issue #530 review).
        if let Some(failed) = self.ai_handler.transcript_failed_appends() {
            if failed > 0 {
                eprintln!(
                    "{}",
                    t_with_args("shell.export.incomplete_warning", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("failed".to_string(), failed.to_string());
                        args
                    })
                );
            }
        }

        // Scan and (by default) redact every exportable chunk. `--raw`
        // skips this, but only after the high-risk confirmation below.
        let redact_enabled = !opts.raw;
        let sections = build_redacted_export_sections(
            &ai_messages,
            &history,
            self.security_manager.secret_scanner(),
            redact_enabled,
        );

        // High-risk confirmation for raw export. Deliberately uses the
        // per-call confirm dialog so "remember this session/choice" paths
        // can never pre-approve it (issue #467).
        if opts.raw {
            let warn = t_with_args("shell.export.raw_warning", &{
                let mut args = std::collections::HashMap::new();
                args.insert("msgs".to_string(), ai_messages.len().to_string());
                args.insert("cmds".to_string(), history.len().to_string());
                args
            });
            if !Self::confirm_action(&warn, &t("shell.export.raw_confirm")) {
                eprintln!("{}", t("shell.export.cancelled"));
                return;
            }
        }

        // Preview before writing: target path, content counts, redaction
        // hits, and embedded metadata. Anything sensitive refused → cancel.
        let fname = format!("aish-session-{}.md", &uuid[..8.min(uuid.len())]);
        let preview = t_with_args("shell.export.preview", &{
            let mut args = std::collections::HashMap::new();
            args.insert("file".to_string(), fname.clone());
            args.insert("msgs".to_string(), ai_messages.len().to_string());
            args.insert("cmds".to_string(), history.len().to_string());
            // `{hits}` stays numeric in both modes; raw mode appends a
            // separate status clause below so "not scanned" never lands
            // inside the count slot.
            args.insert("hits".to_string(), sections.total_hits.to_string());
            args
        });
        let preview = if redact_enabled {
            preview
        } else {
            format!("{preview} — {}", t("shell.export.not_scanned"))
        };
        let hits_note = if redact_enabled && sections.total_hits > 0 {
            t_with_args("shell.export.preview_hits", &{
                let mut args = std::collections::HashMap::new();
                args.insert("hits".to_string(), sections.total_hits.to_string());
                args
            })
        } else {
            String::new()
        };
        eprintln!("{preview}");
        if !hits_note.is_empty() {
            eprintln!("{}", theme::warning(&hits_note));
        }
        let confirm_label = t("shell.export.confirm");
        if !Self::confirm_action(&confirm_label, "") {
            eprintln!("{}", t("shell.export.cancelled"));
            return;
        }

        let mut md = String::new();
        md.push_str(&format!("{}\n\n", t("shell.export.md_header")));
        // Machine-readable marker so receivers can tell redacted exports
        // from raw ones (issue #467).
        md.push_str(&export_redaction_banner(redact_enabled));
        md.push('\n');
        md.push_str(&format!(
            "{}\n",
            t_with_args("shell.export.session_label", &{
                let mut args = std::collections::HashMap::new();
                args.insert("uuid".to_string(), uuid.to_string());
                args
            })
        ));
        md.push_str(&format!(
            "{}\n",
            t_with_args("shell.export.model_label", &{
                let mut args = std::collections::HashMap::new();
                args.insert("model".to_string(), record.model.clone());
                args
            })
        ));
        if let Some(base) = &record.api_base {
            md.push_str(&format!(
                "{}\n",
                t_with_args("shell.export.api_base_label", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("base".to_string(), base.clone());
                    args
                })
            ));
        }
        md.push_str(&format!(
            "{}\n",
            t_with_args("shell.export.created_label", &{
                let mut args = std::collections::HashMap::new();
                args.insert(
                    "created".to_string(),
                    record
                        .created_at
                        .format("%Y-%m-%d %H:%M:%S UTC")
                        .to_string(),
                );
                args
            })
        ));
        if let Some(cwd) = &snap.cwd {
            md.push_str(&format!(
                "\n{}\n",
                t_with_args("shell.export.working_dir", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("cwd".to_string(), cwd.clone());
                    args
                })
            ));
        }

        md.push_str(&format!("\n{}\n\n", t("shell.export.conversation_header")));
        md.push_str(&sections.conversation_md);

        md.push_str(&format!("\n{}\n\n", t("shell.export.history_header")));
        md.push_str(&sections.history_md);

        // Owner-only from the moment of creation: the archive contains the
        // full conversation and command history, so the file must never be
        // briefly world-readable between write and chmod (race window).
        let write_result = {
            #[cfg(unix)]
            {
                use std::io::Write;
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    // `mode(0o600)` makes a *newly created* file owner-only
                    // at creation (no window where the umask default leaks
                    // in); `set_permissions` below handles the pre-existing
                    // file case, which `mode()` alone never touches.
                    .mode(0o600)
                    .open(&fname)
                    .and_then(|mut f| {
                        // `OpenOptions::mode()` only applies when this call
                        // creates the file; the export path is deterministic
                        // per session, so a pre-existing file with loosened
                        // permissions must be forced back to owner-only
                        // before any content is written into it.
                        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
                        f.write_all(md.as_bytes())
                    })
            }
            #[cfg(not(unix))]
            std::fs::write(&fname, &md)
        };
        match write_result {
            Ok(_) => {
                println!(
                    "\x1b[32m{}\x1b[0m",
                    t_with_args("shell.export.exported", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("file".to_string(), fname);
                        args.insert("msgs".to_string(), ai_messages.len().to_string());
                        args.insert("cmds".to_string(), history.len().to_string());
                        args
                    })
                )
            }
            Err(e) => eprintln!(
                "{}",
                t_with_args("shell.export.write_failed", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("file".to_string(), fname);
                    args.insert("error".to_string(), e.to_string());
                    args
                })
            ),
        }
    }

    /// `/report` — write the last answer to an openable HTML page.
    ///
    /// Reads only the recorded transcript: no command is re-executed and no
    /// model call is made. On a local graphical session the page is opened in
    /// the browser; SSH and headless shells print the path and how to fetch it.
    pub(super) fn handle_report_command(&self, parts: &[&str]) {
        if let Some(arg) = parts.get(1) {
            if matches!(*arg, "--help" | "-h") {
                println!("{}", t("shell.report.usage"));
            } else {
                eprintln!("{}", t("shell.report.usage"));
            }
            return;
        }
        if let Some(path) = self.write_report() {
            self.announce_report(&path);
        }
    }

    /// Render the session's last recorded answer into `report.html`.
    pub(super) fn write_report(&self) -> Option<PathBuf> {
        let Some(store) = self.session_store.as_ref() else {
            eprintln!("{}", t("shell.report.store_unavailable"));
            return None;
        };
        let uuid = &self.session_uuid;
        let record = match store.get_session(uuid) {
            Ok(Some(record)) => record,
            Ok(None) => {
                eprintln!("{}", t("shell.report.not_found"));
                return None;
            }
            Err(e) => {
                eprintln!(
                    "{}",
                    t_with_args("shell.report.load_failed", &error_args(&e))
                );
                return None;
            }
        };
        // Same source preference as /export (issue #530): the append-only
        // transcript survives compaction, the snapshot is the legacy fallback.
        let messages = match store.get_ai_messages(uuid) {
            Ok(messages) if !messages.is_empty() => messages,
            Ok(_) => record.state_snapshot().context_messages_snapshot.clone(),
            Err(e) => {
                eprintln!(
                    "{}",
                    t_with_args("shell.report.load_failed", &error_args(&e))
                );
                return None;
            }
        };
        // Answer and evidence come from one slice, so the page cannot pair a
        // turn's conclusion with another turn's tool calls.
        let Some(turn) =
            crate::report::collect_turn(&messages, self.security_manager.secret_scanner())
        else {
            eprintln!("{}", t("shell.report.no_answer"));
            return None;
        };
        let created_at = record
            .created_at
            .format("%Y-%m-%d %H:%M:%S UTC")
            .to_string();
        let html = crate::report::render_page(
            &t("shell.report.html.title"),
            &[
                (&t("shell.report.html.session"), uuid),
                (&t("shell.report.html.model"), &record.model),
                (&t("shell.report.html.created"), &created_at),
            ],
            &turn.answer,
            &turn.evidence,
        );

        let path = crate::report::reports_dir(uuid).join("report.html");
        if let Err(e) = crate::report::write_private_file(&path, html.as_bytes()) {
            let mut args = std::collections::HashMap::new();
            args.insert("file".to_string(), path.display().to_string());
            args.insert("error".to_string(), e.to_string());
            eprintln!("{}", t_with_args("shell.report.write_failed", &args));
            return None;
        }
        Some(path)
    }

    /// Print where the page landed and open it when a desktop is reachable.
    pub(super) fn announce_report(&self, path: &Path) {
        let mut args = std::collections::HashMap::new();
        args.insert("file".to_string(), path.display().to_string());
        println!(
            "{}",
            theme::success(&t_with_args("shell.report.generated", &args))
        );

        // SSH and headless shells never launch a browser: give the path and
        // how to get the file instead.
        let remote = crate::report::is_remote_session();
        if remote || !crate::report::has_graphical_session() {
            let key = if remote {
                "shell.report.hint_remote"
            } else {
                "shell.report.hint_local"
            };
            println!("  {}", theme::faint(&t_with_args(key, &args)));
            return;
        }

        println!(
            "  {}",
            theme::faint(&t_with_args("shell.report.opening", &args))
        );
        // A detached spawn returns immediately; only a failed spawn is
        // reported, and the file is already on disk either way.
        if let Err(e) = open::that_detached(path) {
            let mut error = std::collections::HashMap::new();
            error.insert("error".to_string(), e.to_string());
            eprintln!("{}", t_with_args("shell.report.open_failed", &error));
            println!(
                "  {}",
                theme::faint(&t_with_args("shell.report.hint_local", &args))
            );
        }
    }

    /// `/fork` — branch the current session into a new one (copied context),
    /// then switch into the fork so the original is preserved at its branch point.
    pub(super) fn handle_fork_command(&mut self) {
        // Persist the current context first so the fork copies the latest state.
        self.persist_session_snapshot();
        let parent_uuid = self.session_uuid.clone();
        let new_uuid = uuid::Uuid::new_v4().to_string();

        // fork_session borrows the store immutably; keep that borrow in a block so
        // the later `&mut self` resume call is not blocked by the live reference.
        let fork_result = {
            let Some(store) = self.session_store.as_ref() else {
                eprintln!("{}", t("shell.fork.store_unavailable"));
                return;
            };
            store.fork_session(&parent_uuid, None, &new_uuid)
        };

        let new_short = &new_uuid[..8.min(new_uuid.len())];
        let parent_short = &parent_uuid[..8.min(parent_uuid.len())];
        match fork_result {
            Ok(_) => {
                println!(
                    "\x1b[32m{}\x1b[0m",
                    t_with_args("shell.fork.forked", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("short".to_string(), new_short.to_string());
                        args.insert("parent".to_string(), parent_short.to_string());
                        args
                    })
                );
                if let Err(e) = self.resume_session_with_options(&new_uuid, false, true) {
                    eprintln!(
                        "{}",
                        t_with_args("shell.fork.switch_failed", &{
                            let mut args = std::collections::HashMap::new();
                            args.insert("error".to_string(), e.to_string());
                            args
                        })
                    );
                    eprintln!(
                        "{}",
                        t_with_args("shell.fork.switch_manual", &{
                            let mut args = std::collections::HashMap::new();
                            args.insert("session_id".to_string(), new_uuid.clone());
                            args
                        })
                    );
                }
            }
            Err(e) => eprintln!(
                "{}",
                t_with_args("shell.fork.failed", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("error".to_string(), e.to_string());
                    args
                })
            ),
        }
    }

    /// `/sessions` — browse the session tree in an interactive panel (instead of
    /// flooding the screen) and switch to the chosen session on submit.
    pub(super) fn handle_sessions_command(&mut self) {
        let Some(store) = self.session_store.as_ref() else {
            eprintln!("{}", t("shell.resume.session_store_unavailable"));
            return;
        };
        let roots = match store.session_roots() {
            Ok(r) => r,
            Err(e) => {
                eprintln!(
                    "{}",
                    t_with_args("shell.sessions.list_failed", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("error".to_string(), e.to_string());
                        args
                    })
                );
                return;
            }
        };
        if roots.is_empty() {
            println!("{}", t("shell.sessions.none"));
            return;
        }

        // Walk the full session forest depth-first so nested forks stay visible
        // without dumping every node to stdout.
        let mut items: Vec<aish_ui::SearchSelectItem> = Vec::new();
        for root in &roots {
            self.collect_session_tree(store, root, 0, &mut items);
        }

        let panel = aish_ui::SearchSelectPanel::new(
            aish_i18n::t("shell.resume.selector_title"),
            aish_i18n::t("shell.resume.search_placeholder"),
            items,
        );
        if let Ok(aish_ui::PanelOutcome::Submitted(aish_ui::SearchSelectOutcome::Selected(id))) =
            aish_ui::PanelRuntime::new().run(panel)
        {
            if id != self.session_uuid {
                if let Err(e) = self.resume_session_with_options(&id, true, true) {
                    eprintln!(
                        "{}",
                        t_with_args("shell.sessions.switch_failed", &{
                            let mut args = std::collections::HashMap::new();
                            args.insert("error".to_string(), e.to_string());
                            args
                        })
                    );
                }
            }
        }
    }

    /// Build one panel row for a session node, indenting forks beneath roots.
    pub(super) fn session_tree_item(
        &self,
        session: &aish_session::SessionRecord,
        depth: usize,
    ) -> aish_ui::SearchSelectItem {
        let indent = if depth > 0 {
            format!("{}└ ", "  ".repeat(depth))
        } else {
            String::new()
        };
        let short = &session.session_uuid[..8.min(session.session_uuid.len())];
        let when = session.created_at.format("%m-%d %H:%M");
        let cur = if session.session_uuid == self.session_uuid {
            " *"
        } else {
            ""
        };
        let label = format!("{}{} {} {}{}", indent, short, session.model, when, cur);
        let snap = session.state_snapshot();
        let preview: String = snap
            .summary_preview
            .as_deref()
            .unwrap_or("")
            .chars()
            .take(60)
            .collect();
        let search = format!("{} {} {}", short, session.model, preview);
        let mut item = aish_ui::SearchSelectItem::new(session.session_uuid.clone(), label)
            .with_search_text(search);
        if !preview.is_empty() {
            item = item.with_detail(preview);
        }
        item
    }

    /// Depth-first walk of the session tree: push `node` then recurse into its
    /// children. The fork model guarantees acyclic parent links (a parent always
    /// exists before its fork), so recursion terminates without a visited set.
    pub(super) fn collect_session_tree(
        &self,
        store: &aish_session::SessionStore,
        node: &aish_session::SessionRecord,
        depth: usize,
        items: &mut Vec<aish_ui::SearchSelectItem>,
    ) {
        items.push(self.session_tree_item(node, depth));
        if let Ok(children) = store.list_children(&node.session_uuid) {
            for child in &children {
                self.collect_session_tree(store, child, depth + 1, items);
            }
        }
    }
}
