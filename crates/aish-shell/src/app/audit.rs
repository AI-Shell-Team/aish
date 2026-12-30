use super::*;

impl AishShell {
    pub(super) fn handle_audit_command(&self, parts: &[&str]) {
        let Some(audit) = &self.audit_store else {
            eprintln!("{}", t("shell.audit.disabled"));
            return;
        };

        // `/audit export` delegates to the export handler, which reuses the
        // same filter parsing but defaults to a higher limit and emits a
        // directory package instead of a terminal table.
        if parts.get(1).copied() == Some("export") {
            self.handle_audit_export(parts);
            return;
        }

        // Strict parsing: unknown flags, missing values, and unparsable
        // values are hard errors — never silently fall back to defaults.
        let query = match parse_audit_args(parts, 1, 20) {
            Ok(None) => {
                println!("{}", t("shell.audit.usage"));
                return;
            }
            Ok(Some(q)) => q,
            Err(msg) => {
                eprintln!("{msg}");
                eprintln!("{}", t("shell.audit.usage"));
                return;
            }
        };

        // Access control: non-root users may not query another user's events
        // by name. Without --user, all events are shown (the user field in
        // audit records reflects the REMOTE SSH user, not the local OS user,
        // so filtering by local user would hide SSH session events).
        // SAFETY: getuid() never fails.
        let current_uid = unsafe { libc::getuid() };
        if current_uid != 0 {
            let me = self
                .audit_user
                .clone()
                .unwrap_or_else(|| current_uid.to_string());
            if let Some(requested) = &query.user {
                if requested != &me {
                    eprintln!("{}", t("shell.audit.permission_denied"));
                    return;
                }
            }
        }

        let events = match audit.query(&query) {
            Ok(events) => events,
            Err(e) => {
                eprintln!(
                    "{}",
                    t_with_args("shell.audit.query_failed", &{
                        let mut a = std::collections::HashMap::new();
                        a.insert("error".to_string(), e.to_string());
                        a
                    })
                );
                return;
            }
        };

        println!("{}", format_audit_filter_summary(&query));

        if events.is_empty() {
            println!("{}", t("shell.audit.no_events"));
            return;
        }

        println!(
            "{:<26} {:<18} {:<10} {:<12} {}",
            t("shell.audit.col_timestamp"),
            t("shell.audit.col_event"),
            t("shell.audit.col_user"),
            t("shell.audit.col_host"),
            t("shell.audit.col_details")
        );
        println!("{}", "─".repeat(100));
        for ev in &events {
            let detail = match ev.event_type {
                AuditEventType::Command => {
                    let cmd = ev.command.as_deref().unwrap_or("");
                    let source = ev.source.as_deref().unwrap_or("");
                    match ev.return_code {
                        Some(rc) if rc != 0 => format!(
                            "[{}] {} {}",
                            source,
                            t_with_args("shell.audit.label_rc", &{
                                let mut a = std::collections::HashMap::new();
                                a.insert("value".to_string(), rc.to_string());
                                a
                            }),
                            cmd
                        ),
                        _ => format!("[{}] {}", source, cmd),
                    }
                }
                AuditEventType::AiTool => {
                    let tool = ev.ai_tool.as_deref().unwrap_or("?");
                    let args_raw = ev.ai_args.as_deref().unwrap_or("");
                    let args_display = serde_json::from_str::<serde_json::Value>(args_raw)
                        .map(|v| format_tool_args_for_display(tool, &v))
                        .unwrap_or_else(|_| truncate_str(args_raw, 80).to_string());
                    format!("{} › {}", tool, args_display)
                }
                AuditEventType::SecurityDecision => {
                    let dec = ev.decision.as_deref().unwrap_or("?").to_uppercase();
                    let mut parts = vec![dec];
                    if let Some(choice) = ev.user_choice.as_deref().filter(|c| !c.is_empty()) {
                        parts.push(t_with_args("shell.audit.label_user", &{
                            let mut a = std::collections::HashMap::new();
                            a.insert("value".to_string(), choice.to_string());
                            a
                        }));
                    }
                    if let Some(rule) = ev.matched_rule.as_deref().filter(|r| !r.is_empty()) {
                        parts.push(t_with_args("shell.audit.label_rule", &{
                            let mut a = std::collections::HashMap::new();
                            a.insert("value".to_string(), rule.to_string());
                            a
                        }));
                    }
                    if let Some(cmd) = ev.command.as_deref().filter(|c| !c.is_empty()) {
                        parts.push(truncate_str(cmd, 60).to_string());
                    }
                    parts.join(" ")
                }
            };
            println!(
                "{:<26} {:<18} {:<10} {:<12} {}",
                ev.ts.format("%Y-%m-%d %H:%M:%S"),
                ev.event_type,
                ev.user.as_deref().unwrap_or("-"),
                ev.host.as_deref().unwrap_or("-"),
                detail
            );
        }
        println!(
            "\n{}",
            t_with_args("shell.audit.summary", &{
                let mut a = std::collections::HashMap::new();
                a.insert("count".to_string(), events.len().to_string());
                a
            })
        );
    }

    /// `/audit export` — write a portable audit package (audit.md +
    /// events.jsonl + manifest.json) to a directory. Reuses the same
    /// filter flags as `/audit` plus `--until` and `--session`. The
    /// package is built in a temp directory and atomically renamed into
    /// place on success so a failure never leaves a half-written archive.
    pub(super) fn handle_audit_export(&self, parts: &[&str]) {
        // sha2/Write are used in write_audit_package, not here.

        let Some(audit) = &self.audit_store else {
            eprintln!("{}", t("shell.audit.disabled"));
            return;
        };

        // Strict parsing shared with `/audit` (see parse_audit_args).
        let query = match parse_audit_args(parts, 2, 100_000) {
            Ok(None) => {
                println!("{}", t("shell.audit_export.usage"));
                return;
            }
            Ok(Some(q)) => q,
            Err(msg) => {
                eprintln!("{msg}");
                eprintln!("{}", t("shell.audit_export.usage"));
                return;
            }
        };

        // Access control — same rule as `/audit` query.
        // SAFETY: getuid() never fails.
        let current_uid = unsafe { libc::getuid() };
        if current_uid != 0 {
            let me = self
                .audit_user
                .clone()
                .unwrap_or_else(|| current_uid.to_string());
            if let Some(requested) = &query.user {
                if requested != &me {
                    eprintln!("{}", t("shell.audit_export.permission_denied"));
                    return;
                }
            }
        }

        let events = match audit.query(&query) {
            Ok(events) => events,
            Err(e) => {
                eprintln!(
                    "{}",
                    t_with_args("shell.audit.query_failed", &{
                        let mut a = std::collections::HashMap::new();
                        a.insert("error".to_string(), e.to_string());
                        a
                    })
                );
                return;
            }
        };

        if events.is_empty() {
            eprintln!("{}", t("shell.audit_export.no_events"));
            return;
        }

        // Build the package in a temp directory, then rename atomically.
        let export_time = chrono::Utc::now();
        let export_stamp = export_time.format("%Y%m%dT%H%M%SZ").to_string();
        let export_rfc = export_time.to_rfc3339();
        let final_dir = std::path::PathBuf::from(format!("aish-audit-{export_stamp}"));
        let tmp_dir = std::path::PathBuf::from(format!("aish-audit-{export_stamp}.tmp"));

        // Clean up any stale temp dir from a previous failed attempt.
        let _ = std::fs::remove_dir_all(&tmp_dir);

        if let Err(e) = std::fs::create_dir_all(&tmp_dir) {
            eprintln!(
                "{}",
                t_with_args("shell.audit_export.mkdir_failed", &{
                    let mut a = std::collections::HashMap::new();
                    a.insert("error".to_string(), e.to_string());
                    a
                })
            );
            return;
        }

        // Restrict directory permissions — owner-only. create_dir_all uses
        // the process umask (commonly 0o755), so other local users could
        // otherwise list the export directory.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp_dir, std::fs::Permissions::from_mode(0o700));
        }

        let result = self.write_audit_package(&tmp_dir, &events, &query, &export_rfc);
        match result {
            Ok(()) => {
                // Atomic publish: rename temp dir to final. Same filesystem
                // guarantees atomicity.
                if let Err(e) = std::fs::rename(&tmp_dir, &final_dir) {
                    eprintln!(
                        "{}",
                        t_with_args("shell.audit_export.publish_failed", &{
                            let mut a = std::collections::HashMap::new();
                            a.insert("error".to_string(), e.to_string());
                            a
                        })
                    );
                    let _ = std::fs::remove_dir_all(&tmp_dir);
                    return;
                }

                let abs_path = match std::fs::canonicalize(&final_dir) {
                    Ok(p) => p.display().to_string(),
                    Err(_) => final_dir.display().to_string(),
                };
                println!(
                    "\x1b[32m{}\x1b[0m",
                    t_with_args("shell.audit_export.exported", &{
                        let mut a = std::collections::HashMap::new();
                        a.insert("path".to_string(), abs_path);
                        a.insert("events".to_string(), events.len().to_string());
                        a.insert("files".to_string(), "3".to_string());
                        a
                    })
                );
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&tmp_dir);
                eprintln!(
                    "{}",
                    t_with_args("shell.audit_export.build_failed", &{
                        let mut a = std::collections::HashMap::new();
                        a.insert("error".to_string(), e.to_string());
                        a
                    })
                );
            }
        }
    }

    /// Write audit.md, events.jsonl, and manifest.json into `dir`. All
    /// content is already redacted at audit-write time, so no further
    /// scrubbing is needed here.
    pub(super) fn write_audit_package(
        &self,
        dir: &std::path::Path,
        events: &[aish_session::AuditEventRecord],
        query: &aish_session::AuditQuery,
        exported_at: &str,
    ) -> std::io::Result<()> {
        use std::io::Write;

        // ---- events.jsonl ----
        let jsonl_path = dir.join("events.jsonl");
        let mut jsonl = std::fs::File::create(&jsonl_path)?;
        for ev in events {
            let line = serde_json::to_string(ev).unwrap_or_default();
            writeln!(jsonl, "{line}")?;
        }
        jsonl.sync_all()?;
        drop(jsonl);

        let jsonl_bytes = std::fs::read(&jsonl_path)?;
        let jsonl_sha = hex_sha256(&jsonl_bytes);

        // ---- audit.md ----
        let md_path = dir.join("audit.md");
        let md = self.render_audit_markdown(events);
        std::fs::write(&md_path, &md)?;
        let md_sha = hex_sha256(md.as_bytes());

        // ---- manifest.json ----
        let manifest = serde_json::json!({
            "schema_version": 1,
            "tool": "aish",
            "tool_version": env!("CARGO_PKG_VERSION"),
            "exported_at": exported_at,
            "event_count": events.len(),
            "filters": {
                "user": query.user,
                "host": query.host,
                "event_type": query.event_type.as_ref().map(|e| e.to_string()),
                "session_uuid": query.session_uuid,
                "since": query.since.map(|d| d.to_rfc3339()),
                "until": query.until.map(|d| d.to_rfc3339()),
                "limit": query.limit,
            },
            "files": {
                "audit.md": {
                    "sha256": md_sha,
                    "bytes": md.len(),
                },
                "events.jsonl": {
                    "sha256": jsonl_sha,
                    "bytes": jsonl_bytes.len(),
                },
            },
        });
        let manifest_path = dir.join("manifest.json");
        let manifest_str = serde_json::to_string_pretty(&manifest).unwrap_or_default();
        std::fs::write(&manifest_path, &manifest_str)?;

        // Restrict permissions on all files (owner-only).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in [&jsonl_path, &md_path, &manifest_path] {
                let _ = std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o600));
            }
        }

        Ok(())
    }

    /// Render a human-readable Markdown timeline from audit events.
    /// Delegates to the free function so the rendering logic is testable
    /// without constructing a full `AishShell`.
    pub(super) fn render_audit_markdown(
        &self,
        events: &[aish_session::AuditEventRecord],
    ) -> String {
        render_audit_markdown_impl(events)
    }

    /// Throttled live-session resource check. Warns in the current session
    /// when another live PTY session exceeds the configured CPU/RSS
    /// thresholds. Interval and thresholds come from config; interval 0
    /// disables the check.
    pub(super) fn check_live_session_resources(&mut self) {
        let interval = self.config.pty_resource_check_interval_secs;
        if interval == 0 {
            return;
        }
        let now = std::time::Instant::now();
        let due = match self.last_resource_check {
            None => true,
            Some(last) => now.duration_since(last).as_secs() >= interval,
        };
        if !due {
            return;
        }
        self.last_resource_check = Some(now);

        let current_id = std::env::var("AISH_SESSION_ID").unwrap_or_default();
        // Exclude only the current session. When the env var is unset this
        // shell is not a daemon child, so every live session counts as
        // "another" instead of silently disabling the check.
        let others: Vec<aish_pty::DaemonSessionInfo> = aish_pty::discover_sessions()
            .into_iter()
            .filter(|s| {
                !s.session_id.is_empty()
                    && (current_id.is_empty()
                        || (s.session_id != current_id && !s.session_id.starts_with(&current_id)))
            })
            .collect();
        if others.is_empty() {
            return;
        }
        for alert in self.resource_monitor.check(&others) {
            let msg = crate::resource_monitor::format_resource_alert(&alert);
            println!("{}", theme::warning(&msg));
        }
        let _ = io::stdout().flush();
    }

    pub(super) fn handle_resume_command(&mut self, parts: &[&str]) {
        match parts.len() {
            1 => self.select_recent_session(),
            2 => self.resume_session(parts[1]),
            _ => eprintln!("{}", t("shell.resume.usage")),
        }
    }

    /// List all live PTY daemon sessions with interactive selection.
    /// Enter switches/attaches, Ctrl+E renames the highlighted session (then
    /// re-shows the refreshed list), Esc cancels.
    pub(super) fn handle_live_sessions_command(&self) {
        use aish_i18n::{t, t_with_args};

        if !self.config.pty_daemon_enabled {
            eprintln!(
                "{}",
                theme::warning(&t("shell.live_sessions.daemon_disabled"))
            );
            eprintln!("{}", t("shell.live_sessions.daemon_disabled_hint"));
            return;
        }

        let current_id = std::env::var("AISH_SESSION_ID").ok();
        let home = dirs::home_dir()
            .map(|h| h.to_string_lossy().to_string())
            .unwrap_or_default();

        loop {
            let sessions = aish_pty::discover_sessions();
            if sessions.is_empty() {
                println!("{}", t("shell.live_sessions.none_active"));
                return;
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();

            // Sample CPU/RSS for every live session's process group so the
            // picker can show what each session actually costs.
            let pgids: Vec<(String, u32)> = sessions
                .iter()
                .map(|s| (s.session_id.clone(), s.daemon_pid))
                .collect();
            let resource_samples = aish_pty::sample_sessions_with_cpu(&pgids, 250);

            // Value of the current session's picker row, used to drive the
            // animated shimmer sweep on that row.
            let current_value = current_id.as_ref().and_then(|c| {
                sessions
                    .iter()
                    .enumerate()
                    .find(|(_, s)| c == &s.session_id || s.session_id.starts_with(c))
                    .map(|(i, _)| format!("session:{i}"))
            });

            let mut items: Vec<aish_ui::SearchSelectItem> = sessions
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let short = &s.session_id[..8.min(s.session_id.len())];
                    let name = s.name.as_deref().unwrap_or("");
                    let is_current = current_id
                        .as_ref()
                        .map(|c| c == &s.session_id || s.session_id.starts_with(c))
                        .unwrap_or(false);
                    let hint = self
                        .session_store
                        .as_ref()
                        .map(|store| store.live_session_hint(&s.session_id));
                    let cwd = hint
                        .as_ref()
                        .and_then(|h| h.cwd.as_deref())
                        .unwrap_or(s.cwd.as_str());
                    let cwd_display = if !home.is_empty() && cwd.starts_with(&home) {
                        format!("~{}", &cwd[home.len()..])
                    } else {
                        cwd.to_string()
                    };
                    let last_input = hint
                        .as_ref()
                        .and_then(|h| h.last_input.as_deref())
                        // Leave room for age/tag/resource on 80-120 col terminals.
                        .map(|input| aish_ui::compact_inline_text(input, 56))
                        .filter(|text| !text.is_empty());
                    let age_str = format_age(now.saturating_sub(s.started_at));
                    let started =
                        t_with_args("shell.live_sessions.started_label", &age_args(age_str));
                    // Append live CPU/RSS so runaway sessions are visible
                    // directly in the picker.
                    let resource_detail = resource_samples
                        .iter()
                        .find(|r| r.session_id == s.session_id)
                        .map(|r| {
                            crate::resource_monitor::format_resource_detail(
                                r.cpu_percent,
                                r.rss_bytes,
                            )
                        })
                        .unwrap_or_default();
                    let mut detail_parts: Vec<String> = Vec::new();
                    if let Some(input) = last_input.as_deref() {
                        detail_parts.push(input.to_string());
                    }
                    detail_parts.push(started);
                    if is_current {
                        detail_parts.push(t("shell.live_sessions.current_tag"));
                    }
                    if !resource_detail.is_empty() {
                        detail_parts.push(resource_detail);
                    }
                    let detail = detail_parts.join(" · ");
                    // Label is short id + latest cwd; a custom name (if any) is
                    // the bold green highlight prefix so it stands out at a glance.
                    let label = format!("{short} {cwd_display}");
                    let search_text = format!(
                        "{name} {short} {cwd_display} {}",
                        last_input.as_deref().unwrap_or("")
                    );
                    let mut item = aish_ui::SearchSelectItem::new(format!("session:{}", i), label)
                        .with_detail(detail)
                        .with_search_text(search_text)
                        .with_badge(if is_current {
                            "\u{25cf}".to_string()
                        } else {
                            "\u{25cb}".to_string()
                        })
                        .with_renamable();
                    if !name.is_empty() {
                        item = item.with_highlight(name);
                    }
                    item
                })
                .collect();

            items.push(aish_ui::SearchSelectItem::new(
                "new",
                t("shell.live_sessions.create_new").to_string(),
            ));

            let panel = aish_ui::SearchSelectPanel::new(
                t("shell.live_sessions.panel_title"),
                t("shell.live_sessions.search_placeholder"),
                items,
            )
            .with_footer(t("shell.live_sessions.panel_footer"))
            .with_shimmer(current_value.as_deref());

            match aish_ui::PanelRuntime::new().run(panel) {
                Ok(aish_ui::PanelOutcome::Submitted(aish_ui::SearchSelectOutcome::Selected(
                    value,
                ))) => {
                    if value == "new" {
                        emit_osc("new");
                        return;
                    }
                    if let Some(idx_str) = value.strip_prefix("session:") {
                        if let Ok(idx) = idx_str.parse::<usize>() {
                            if idx < sessions.len() {
                                let s = &sessions[idx];
                                let is_current = current_id
                                    .as_ref()
                                    .map(|c| c == &s.session_id)
                                    .unwrap_or(false);
                                if is_current {
                                    println!("{}", t("shell.live_sessions.already_current"));
                                } else {
                                    emit_osc(&format!(
                                        "switch:{}",
                                        &s.session_id[..8.min(s.session_id.len())]
                                    ));
                                }
                            }
                        }
                    }
                    return;
                }
                Ok(aish_ui::PanelOutcome::Submitted(aish_ui::SearchSelectOutcome::Rename(
                    value,
                ))) => {
                    if let Some(idx_str) = value.strip_prefix("session:") {
                        if let Ok(idx) = idx_str.parse::<usize>() {
                            if idx < sessions.len() {
                                self.rename_live_session_interactive(&sessions[idx]);
                            }
                        }
                    }
                    // Refresh so the new name shows up, then re-show the picker.
                    continue;
                }
                _ => return,
            }
        }
    }

    /// Open a text-input panel to rename a live session in place. Used by the
    /// `/live_sessions` picker (Ctrl+E).
    pub(super) fn rename_live_session_interactive(&self, session: &aish_pty::DaemonSessionInfo) {
        use aish_i18n::{t, t_with_args};
        use aish_ui::{ChoiceOutcome, ChoicePanel, PanelOutcome, PanelRuntime};
        use std::collections::HashMap;

        let short = &session.session_id[..8.min(session.session_id.len())];
        let current = session.name.as_deref().unwrap_or("");
        let mut id_args = HashMap::new();
        id_args.insert("id".to_string(), short.to_string());

        let question = if current.is_empty() {
            t("shell.live_sessions.rename_current_none")
        } else {
            let mut a = HashMap::new();
            a.insert("name".to_string(), current.to_string());
            t_with_args("shell.live_sessions.rename_current_set", &a)
        };

        let panel = ChoicePanel::new(
            t_with_args("shell.live_sessions.rename_title", &id_args),
            question,
            Vec::new(),
        )
        .with_custom_label(t("shell.live_sessions.rename_input_label"))
        .with_allow_cancel(true)
        .with_allow_empty_custom_input(true)
        .with_footer(t("shell.live_sessions.rename_input_footer"));

        if let Ok(PanelOutcome::Submitted(ChoiceOutcome::CustomInput(name))) =
            PanelRuntime::new().run(panel)
        {
            match aish_pty::rename_session(&session.session_id, &name) {
                Ok(()) => {
                    if name.trim().is_empty() {
                        println!(
                            "{}",
                            t_with_args("shell.live_sessions.rename_cleared", &id_args)
                        );
                    } else {
                        let mut a = id_args.clone();
                        a.insert("name".to_string(), name.trim().to_string());
                        println!("{}", t_with_args("shell.live_sessions.rename_done", &a));
                    }
                }
                Err(e) => {
                    let mut a = id_args.clone();
                    a.insert("err".to_string(), e.to_string());
                    eprintln!(
                        "{}",
                        theme::error(&t_with_args("shell.live_sessions.rename_failed", &a))
                    );
                }
            }
        }
    }

    /// Kill live PTY session(s) by ID prefix.
    ///
    /// - `/kill_live_sessions` with no args: list all active sessions.
    /// - `/kill_live_sessions <id> [<id> ...]`: kill each matching session.
    /// - `/kill_live_sessions all`: kill every active session except current.
    pub(super) fn handle_kill_live_sessions_command(&self, parts: &[&str]) {
        use aish_i18n::{t, t_with_args};

        if !self.config.pty_daemon_enabled {
            eprintln!(
                "{}",
                theme::warning(&t("shell.kill_live_sessions.daemon_disabled"))
            );
            eprintln!("{}", t("shell.kill_live_sessions.daemon_disabled_hint"));
            return;
        }

        let sessions = aish_pty::discover_sessions();
        if sessions.is_empty() {
            println!("{}", t("shell.kill_live_sessions.none_active"));
            return;
        }

        let current_id = std::env::var("AISH_SESSION_ID").ok();
        let home = dirs::home_dir()
            .map(|h| h.to_string_lossy().to_string())
            .unwrap_or_default();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let format_session_line = |s: &aish_pty::DaemonSessionInfo| {
            let short = &s.session_id[..8.min(s.session_id.len())];
            let name = s.name.as_deref().unwrap_or("");
            let is_current = current_id
                .as_ref()
                .map(|c| c == &s.session_id || s.session_id.starts_with(c))
                .unwrap_or(false);
            let cwd_display = if !home.is_empty() && s.cwd.starts_with(&home) {
                format!("~{}", &s.cwd[home.len()..])
            } else {
                s.cwd.clone()
            };
            let age_str = format_age(now.saturating_sub(s.started_at));
            let current = if is_current {
                format!(
                    "  {}",
                    theme::success(&t("shell.live_sessions.current_tag"))
                )
            } else {
                String::new()
            };
            // Show name (if set) before short_id; otherwise just short_id.
            if !name.is_empty() {
                format!(
                    "  {} ({}) {}  {}{}",
                    name, short, cwd_display, age_str, current
                )
            } else {
                format!("  {} {}  {}{}", short, cwd_display, age_str, current)
            }
        };

        // No args: list sessions so the user can pick an ID.
        if parts.len() < 2 {
            println!(
                "{}",
                theme::bold(&t("shell.kill_live_sessions.list_header"))
            );
            for s in &sessions {
                println!("{}", format_session_line(s));
            }
            println!(
                "\n{}",
                theme::faint(&t("shell.kill_live_sessions.usage_hint"))
            );
            return;
        }

        // `/kill_live_sessions all`
        if parts[1] == "all" {
            let targets: Vec<_> = sessions
                .iter()
                .filter(|s| {
                    !current_id
                        .as_ref()
                        .map(|c| s.session_id == *c || s.session_id.starts_with(c.as_str()))
                        .unwrap_or(false)
                })
                .collect();
            if targets.is_empty() {
                println!("{}", t("shell.kill_live_sessions.no_others"));
                return;
            }
            for s in &targets {
                let short = &s.session_id[..8.min(s.session_id.len())];
                let mut kill_args = std::collections::HashMap::new();
                kill_args.insert("id".to_string(), short.to_string());
                print!(
                    "{}",
                    t_with_args("shell.kill_live_sessions.killing", &kill_args)
                );
                match aish_pty::kill_session(&s.socket_path) {
                    Ok(()) => {
                        println!(
                            "{}",
                            theme::success(&t("shell.kill_live_sessions.kill_done"))
                        )
                    }
                    Err(e) => {
                        let mut err_args = std::collections::HashMap::new();
                        err_args.insert("error".to_string(), e.to_string());
                        println!(
                            "{}",
                            theme::error(&t_with_args(
                                "shell.kill_live_sessions.kill_failed",
                                &err_args
                            ))
                        );
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
            let mut count_args = std::collections::HashMap::new();
            count_args.insert("count".to_string(), targets.len().to_string());
            println!(
                "\n{}",
                t_with_args("shell.kill_live_sessions.all_terminated", &count_args)
            );
            return;
        }

        // Kill each specified ID prefix.
        let mut killed = 0u32;
        let mut errors = 0u32;
        for id in &parts[1..] {
            let target = sessions.iter().find(|s| {
                s.session_id == *id
                    || s.session_id.starts_with(id)
                    || s.name.as_deref() == Some(*id)
            });
            match target {
                Some(s) => {
                    let short = &s.session_id[..8.min(s.session_id.len())];
                    let is_current = current_id
                        .as_ref()
                        .map(|c| s.session_id == *c || s.session_id.starts_with(c.as_str()))
                        .unwrap_or(false);
                    if is_current {
                        let mut cur_args = std::collections::HashMap::new();
                        cur_args.insert("id".to_string(), short.to_string());
                        eprintln!(
                            "{}",
                            theme::warning(&t_with_args(
                                "shell.kill_live_sessions.is_current",
                                &cur_args
                            ))
                        );
                        errors += 1;
                        continue;
                    }
                    let mut kill_args = std::collections::HashMap::new();
                    kill_args.insert("id".to_string(), short.to_string());
                    print!(
                        "{}",
                        t_with_args("shell.kill_live_sessions.killing", &kill_args)
                    );
                    match aish_pty::kill_session(&s.socket_path) {
                        Ok(()) => {
                            println!(
                                "{}",
                                theme::success(&t("shell.kill_live_sessions.kill_done"))
                            );
                            killed += 1;
                        }
                        Err(e) => {
                            let mut err_args = std::collections::HashMap::new();
                            err_args.insert("error".to_string(), e.to_string());
                            println!(
                                "{}",
                                theme::error(&t_with_args(
                                    "shell.kill_live_sessions.kill_failed",
                                    &err_args
                                ))
                            );
                            errors += 1;
                        }
                    }
                }
                None => {
                    let mut nf_args = std::collections::HashMap::new();
                    nf_args.insert("id".to_string(), id.to_string());
                    eprintln!(
                        "{}",
                        theme::error(&t_with_args("shell.kill_live_sessions.not_found", &nf_args))
                    );
                    errors += 1;
                }
            }
        }
        if killed > 0 {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        if killed + errors > 1 {
            let mut sum_args = std::collections::HashMap::new();
            sum_args.insert("killed".to_string(), killed.to_string());
            sum_args.insert("failed".to_string(), errors.to_string());
            println!(
                "\n{}",
                t_with_args("shell.kill_live_sessions.summary", &sum_args)
            );
        }
    }

    pub(super) fn handle_doctor_command(&mut self, parts: &[&str]) {
        let doctor = crate::doctor::Doctor::new();
        let fix = parts.iter().skip(1).any(|arg| *arg == "--fix");
        let json = parts.iter().skip(1).any(|arg| *arg == "--json");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            doctor.run(fix, json).await;
        });
    }

    pub(super) fn handle_failure_diagnose_command(&mut self) {
        use crate::ai_handler::{
            effective_verify_exit_code, format_failure_diagnose_error,
            print_failure_diagnose_report, should_offer_confirm_execute,
            summarize_verification_conclusion, verify_outcome_from_execution, DiagnoseParseOutcome,
            FailureDiagnoseConclusion, VerifyOutcome, VerifyStepResult,
        };
        use aish_i18n::{t, t_with_args};
        use std::collections::HashMap;

        if !self.state.can_correct_error {
            println!("{}", t("shell.failure_diagnose.no_failure"));
            return;
        }

        let Some(ref command) = self.state.last_command.clone() else {
            println!("{}", t("shell.failure_diagnose.no_failure"));
            return;
        };

        let command = command.clone();
        let exit_code = self.state.last_exit_code;
        let output = self.state.last_output.clone();
        let cwd = self.state.cwd.clone();
        let (safe_command, _) = self.secret_vault.lock().unwrap().redact_output(&command);
        let (safe_output, _) = self.secret_vault.lock().unwrap().redact_output(&output);

        // Spawn-only turn (command-diagnose sub-agent): no main-session
        // OpStart re-syncs op_gen, so keep the generation unchanged.
        let old_sigint = self.install_ai_sigint_handler_opts(false);
        let mut esc_watcher = CrosstermEscWatcher::start(self.ai_handler.cancellation_token_arc());
        let token_ptr = self.ai_handler.cancellation_token() as *const aish_llm::CancellationToken;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let diagnose_result = rt.block_on(async {
            tokio::select! {
                r = self.ai_handler.handle_failure_diagnose(
                    &safe_command,
                    exit_code,
                    &safe_output,
                    &cwd,
                ) => r,
                _ = poll_cancelled(token_ptr) => {
                    Err(aish_core::AishError::Cancelled)
                }
            }
        });

        esc_watcher.stop();
        Self::restore_ai_sigint_handler(old_sigint);
        self.animation.stop();

        let report = match diagnose_result {
            Ok(parsed) => parsed,
            Err(aish_core::AishError::Cancelled) => {
                self.sub_agent_animation.stop();
                println!("{}", theme::warning(&t("shell.command_cancelled")));
                return;
            }
            Err(e) => {
                eprintln!("{}", theme::error(&format_failure_diagnose_error(&e)));
                return;
            }
        };

        print_failure_diagnose_report(&report);

        if report.outcome == DiagnoseParseOutcome::FormatError {
            self.state.can_correct_error = false;
            return;
        }

        let report = report.report;

        if let Some(ref fix_cmd) = report.suggested_fix {
            if !should_offer_confirm_execute(
                report.suggested_fix.as_deref(),
                report.has_alternatives,
            ) {
                if report.has_alternatives {
                    println!("{}", t("shell.failure_diagnose.fix_has_alternatives"));
                } else {
                    println!("{}", t("shell.failure_diagnose.fix_not_auto_executable"));
                }
                self.state.can_correct_error = false;
                return;
            }

            let prompt = format!(
                "{}{}{}",
                t("shell.failure_diagnose.confirm_fix_prefix"),
                theme::accent(&theme::bold(&fix_cmd)),
                t("shell.failure_diagnose.confirm_fix_suffix")
            );
            if !Self::confirm_action(&prompt, "") {
                let mut args = HashMap::new();
                args.insert("command".to_string(), fix_cmd.clone());
                println!(
                    "{}",
                    t_with_args("shell.failure_diagnose.fix_cancelled", &args)
                );
                self.state.can_correct_error = false;
                return;
            }

            if !self.screen_shell_command(fix_cmd) {
                self.state.can_correct_error = false;
                return;
            }

            let fix_exit = self.execute_external_command(fix_cmd);
            self.record_history(fix_cmd, fix_exit);

            if report.verify_commands.is_empty() {
                println!("{}", t("shell.failure_diagnose.no_verify_commands"));
                self.state.can_correct_error = false;
                return;
            }

            println!("{}", t("shell.failure_diagnose.verifying"));
            let mut steps = Vec::new();
            for verify_cmd in &report.verify_commands {
                if !self.screen_shell_command(verify_cmd) {
                    steps.push(VerifyStepResult {
                        command: verify_cmd.clone(),
                        output: String::new(),
                        exit_code: -1,
                        outcome: VerifyOutcome::Blocked,
                        block_reason: Some("input guard declined".to_string()),
                    });
                    continue;
                }

                let code = self.execute_external_command(verify_cmd);
                let step_output = self.state.last_output.clone();
                let effective_code = effective_verify_exit_code(code, &step_output);
                let outcome = verify_outcome_from_execution(code, &step_output);
                let status_key = match outcome {
                    VerifyOutcome::Passed => "shell.failure_diagnose.verify_passed",
                    VerifyOutcome::Failed => "shell.failure_diagnose.verify_failed",
                    VerifyOutcome::Blocked => "shell.failure_diagnose.verify_blocked",
                };
                println!(
                    "{}",
                    t_with_args(
                        status_key,
                        &HashMap::from([
                            ("command".to_string(), verify_cmd.clone()),
                            ("exit_code".to_string(), effective_code.to_string()),
                        ])
                    )
                );
                if !step_output.is_empty() {
                    let preview: String = step_output.chars().take(500).collect();
                    println!("   {}", preview.trim());
                }
                steps.push(VerifyStepResult {
                    command: verify_cmd.clone(),
                    output: step_output,
                    exit_code: effective_code,
                    outcome,
                    block_reason: None,
                });
            }

            let conclusion = summarize_verification_conclusion(&steps);
            let conclusion_msg = match conclusion {
                FailureDiagnoseConclusion::Fixed => t("shell.failure_diagnose.conclusion_fixed"),
                FailureDiagnoseConclusion::PartialFailure => {
                    t("shell.failure_diagnose.conclusion_partial")
                }
                FailureDiagnoseConclusion::CannotDetermine => {
                    t("shell.failure_diagnose.conclusion_unknown")
                }
            };
            println!("{}", conclusion_msg);
        }

        self.state.can_correct_error = false;
    }

    pub(super) fn handle_status_command(&mut self) {
        let live_id = std::env::var("AISH_SESSION_ID").ok();
        crate::status::run_status(
            &self.pty,
            &self.version,
            &self.session_uuid,
            live_id.as_deref(),
            &self.config.model,
        );
        crate::status::render_project_instructions(
            self.ai_handler.project_instructions_state(),
            self.config.project_instructions.enabled,
        )
        .into_iter()
        .for_each(|l| println!("{}", l));

        // One-line MCP summary, shown only when the client is configured.
        if let Some(manager) = &self.mcp_manager {
            if let Some(line) = aish_mcp::render_summary_line(manager) {
                println!("{}", line);
            }
        }
    }
}
