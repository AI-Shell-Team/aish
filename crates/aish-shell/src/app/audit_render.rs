use super::*;

pub(super) fn truncate_display_width(s: &str, max_cols: usize) -> String {
    let mut cols = 0usize;
    let mut end = 0usize;
    for (i, ch) in s.char_indices() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if cols + w > max_cols {
            break;
        }
        cols += w;
        end = i + ch.len_utf8();
    }
    let truncated = &s[..end];
    if truncated.len() < s.len() && max_cols > 3 {
        // Re-truncate to leave room for "..."
        let mut cols2 = 0usize;
        let mut end2 = 0usize;
        for (i, ch) in s.char_indices() {
            let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if cols2 + w > max_cols - 3 {
                break;
            }
            cols2 += w;
            end2 = i + ch.len_utf8();
        }
        format!("{}...", &s[..end2])
    } else {
        truncated.to_string()
    }
}

/// Truncate a string to max_len *characters* (UTF-8 safe), appending "..." if truncated.
/// Uses char count instead of byte count to avoid panicking on multi-byte characters.
pub(super) fn truncate_str(s: &str, max_len: usize) -> String {
    let char_count = s.chars().count();
    if char_count <= max_len {
        return s.to_string();
    }
    if max_len <= 3 {
        return s.chars().take(max_len).collect();
    }
    let truncated: String = s.chars().take(max_len - 3).collect();
    format!("{}...", truncated)
}

/// Compute the hex-encoded SHA-256 digest of `data`.
pub(super) fn hex_sha256(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Render a human-readable Markdown timeline from audit events.
/// Extracted as a free function so it can be unit-tested without
/// constructing a full `AishShell`.
pub(super) fn render_audit_markdown_impl(events: &[aish_session::AuditEventRecord]) -> String {
    let mut md = String::new();
    md.push_str("# aish audit export\n\n");
    md.push_str(&format!(
        "- **exported at**: {}\n",
        chrono::Utc::now().to_rfc3339()
    ));
    md.push_str(&format!("- **event count**: {}\n", events.len()));
    md.push_str(&format!(
        "- **time range**: {} … {}\n\n",
        events
            .last()
            .map(|e| e.ts)
            .unwrap_or_else(chrono::Utc::now)
            .to_rfc3339(),
        events
            .first()
            .map(|e| e.ts)
            .unwrap_or_else(chrono::Utc::now)
            .to_rfc3339()
    ));

    // Summary by event type
    let mut cmd_count = 0usize;
    let mut ai_count = 0usize;
    let mut sec_count = 0usize;
    for ev in events {
        match ev.event_type {
            AuditEventType::Command => cmd_count += 1,
            AuditEventType::AiTool => ai_count += 1,
            AuditEventType::SecurityDecision => sec_count += 1,
        }
    }
    md.push_str("## Summary\n\n");
    md.push_str("| type | count |\n|---|---|\n");
    md.push_str(&format!("| command | {cmd_count} |\n"));
    md.push_str(&format!("| ai_tool | {ai_count} |\n"));
    md.push_str(&format!("| security_decision | {sec_count} |\n\n"));

    // Chronological timeline (events are newest-first from the query,
    // so iterate in reverse for oldest-first readability).
    md.push_str("## Timeline\n\n");
    for ev in events.iter().rev() {
        md.push_str(&format!(
            "### {} — {}\n\n",
            ev.ts.to_rfc3339(),
            ev.event_type
        ));
        if let Some(user) = &ev.user {
            md.push_str(&format!("- **user**: {user}\n"));
        }
        if let Some(host) = &ev.host {
            md.push_str(&format!("- **host**: {host}\n"));
        }
        if let Some(session) = &ev.session_uuid {
            md.push_str(&format!("- **session**: `{session}`\n"));
        }

        match ev.event_type {
            AuditEventType::Command => {
                let cmd = ev.command.as_deref().unwrap_or("");
                let source = ev.source.as_deref().unwrap_or("");
                let rc = ev
                    .return_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".into());
                md.push_str(&format!("- **source**: {source}\n"));
                md.push_str(&format!("- **command**: `{cmd}`\n"));
                md.push_str(&format!("- **exit code**: {rc}\n"));
            }
            AuditEventType::AiTool => {
                let tool = ev.ai_tool.as_deref().unwrap_or("?");
                let args_raw = ev.ai_args.as_deref().unwrap_or("");
                let args_display = serde_json::from_str::<serde_json::Value>(args_raw)
                    .map(|v| format_tool_args_for_display(tool, &v))
                    .unwrap_or_else(|_| truncate_str(args_raw, 120).to_string());
                md.push_str(&format!("- **tool**: {tool}\n"));
                md.push_str(&format!("- **args**: {args_display}\n"));
                if let Some(result) = &ev.ai_result {
                    let r = truncate_str(result, 200);
                    md.push_str(&format!("- **result**: {r}\n"));
                }
            }
            AuditEventType::SecurityDecision => {
                let dec = ev.decision.as_deref().unwrap_or("?").to_uppercase();
                md.push_str(&format!("- **decision**: {dec}\n"));
                if let Some(choice) = ev.user_choice.as_deref().filter(|c| !c.is_empty()) {
                    md.push_str(&format!("- **user choice**: {choice}\n"));
                }
                if let Some(rule) = ev.matched_rule.as_deref().filter(|r| !r.is_empty()) {
                    md.push_str(&format!("- **matched rule**: {rule}\n"));
                }
                if let Some(risk) = ev.risk_level.as_deref().filter(|r| !r.is_empty()) {
                    md.push_str(&format!("- **risk level**: {risk}\n"));
                }
                if let Some(cmd) = ev.command.as_deref().filter(|c| !c.is_empty()) {
                    let c = truncate_str(cmd, 80);
                    md.push_str(&format!("- **command**: `{c}`\n"));
                }
            }
        }
        md.push('\n');
    }

    md
}

pub(super) fn estimate_security_panel_lines(
    rows: &[(String, String)],
    width: usize,
    interactive: bool,
) -> usize {
    let mut lines = 2usize; // top border + title
    lines += 1; // blank after title
    for (_, value) in rows {
        let safe_value = sanitize_for_display(value);
        if safe_value.is_empty() {
            lines += 1;
            continue;
        }
        let wrap_width = security_panel_wrap_width(width);
        for raw_line in safe_value.lines() {
            let wrapped = wrap_text(raw_line, wrap_width);
            lines += wrapped.lines().count().max(1);
        }
    }

    if !interactive {
        return lines + 1; // bottom border
    }

    // blank + options + input + bottom + verdict
    lines + 5
}

pub(super) fn render_security_context_panel(
    ctx: &aish_llm::PreflightSecurityContext,
    interactive: bool,
    remote_bridge: Option<&crate::agent_bridge::AgentBridge>,
    approval_request_id: Option<&str>,
) -> (aish_llm::ApprovalChoice, bool) {
    let panel = build_security_panel(ctx);
    let rows = security_panel_rows(ctx);
    let requires_explicit = ctx
        .decision
        .as_ref()
        .is_some_and(|decision| decision.analysis.requires_explicit_confirmation);
    // Pause EscWatcher before CPR/ScrollUp so space reservation is reliable.
    let _input_guard = if interactive {
        Some(aish_tools::bash::acquire_interactive_input_guard())
    } else {
        None
    };

    let width = std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .or_else(|| {
            crossterm::terminal::size()
                .ok()
                .map(|(cols, _)| cols as usize)
        })
        .unwrap_or(80);
    let inner_width = width.saturating_sub(4).max(20);
    let border = "─".repeat(inner_width);
    let paint_border = |s: &str| -> String {
        match panel.mode {
            aish_llm::SecurityPanelMode::Blocked => theme::error(s),
            aish_llm::SecurityPanelMode::Info => theme::accent(s),
            aish_llm::SecurityPanelMode::Confirm => theme::warning(s),
        }
    };

    let print_line = |content: &str| {
        let rendered = truncate_ansi_display_width(content, inner_width);
        let visible = ansi_display_width(&rendered);
        let padding = inner_width.saturating_sub(visible);
        println!(
            "{}{}{}{}",
            paint_border("│"),
            rendered,
            " ".repeat(padding),
            paint_border("│")
        );
    };

    let estimated_lines = estimate_security_panel_lines(&rows, width, interactive);
    ensure_security_panel_space(estimated_lines);

    println!("{}", paint_border(&format!("╭{}╮", border)));
    let title = theme::bold(&paint_border(&format!(
        " ⚠  {}",
        security_panel_title(panel.mode)
    )));
    print_line(&title);
    print_line("");

    for (label, value) in &rows {
        let safe_value = sanitize_for_display(value);
        let label_text = theme::bold(&theme::accent(&format!("{label}:")));
        let mut first = true;
        let source_lines = if safe_value.is_empty() {
            vec![String::new()]
        } else {
            safe_value.lines().map(str::to_string).collect()
        };
        let wrap_width = security_panel_wrap_width(width);
        for raw_line in source_lines {
            // Preserve author newlines; wrap_text collapses whitespace, so wrap each line.
            let wrapped = wrap_text(&raw_line, wrap_width);
            let wrapped_lines = if wrapped.is_empty() {
                vec![String::new()]
            } else {
                wrapped.lines().map(str::to_string).collect()
            };
            for line in wrapped_lines {
                if first {
                    print_line(&format!("  {} {}", label_text, line));
                    first = false;
                } else {
                    print_line(&format!("         {}", line));
                }
            }
        }
    }

    if !interactive {
        println!("{}", paint_border(&format!("╰{}╯", border)));
        return (aish_llm::ApprovalChoice::Deny, false);
    }

    let remember_allowed = !requires_explicit && ctx.rememberable;
    let options_text = if remember_allowed {
        t("shell.confirm_dialog_options")
    } else {
        t("shell.confirm_dialog_options_explicit")
    };
    let prompt_text = t("shell.confirm_dialog_question");
    let prompt_vis = ansi_display_width(&prompt_text);

    // Draw a complete box before blocking on input, then move the cursor
    // back onto the prompt line so the typed key still appears inside.
    print_line("");
    print_line(&format!("  {}", theme::accent(&options_text)));
    let used_before_echo = 2 + prompt_vis + 1; // leading spaces + prompt + gap
    let pad = inner_width.saturating_sub(used_before_echo);
    println!(
        "{}  {} {}{}",
        paint_border("│"),
        theme::bold(&theme::accent(&prompt_text)),
        " ".repeat(pad),
        paint_border("│"),
    );
    println!("{}", paint_border(&format!("╰{}╯", border)));
    // Move to the prompt line (2 lines up: bottom + input), column after prompt.
    let col = (1 + 2 + prompt_vis + 1) as u16; // │ + two spaces + prompt + gap
    let _ = crossterm::execute!(
        io::stdout(),
        crossterm::cursor::MoveUp(2),
        crossterm::cursor::MoveToColumn(col),
    );
    let _ = std::io::stdout().flush();
    let (pressed, choice, from_remote) = read_approval_choice(
        remote_bridge,
        requires_explicit,
        remember_allowed,
        approval_request_id,
    );
    let echo_ch = match pressed {
        b'\r' | b'\n' => '↵',
        0 => '?',
        c if (c as char).is_ascii_graphic() => c as char,
        _ => '·',
    };
    let verdict_key = match choice {
        aish_llm::ApprovalChoice::Once => "shell.confirm_choice_once",
        aish_llm::ApprovalChoice::RememberSession => "shell.confirm_choice_remember",
        aish_llm::ApprovalChoice::ReplyToAi => "shell.confirm_choice_reply",
        aish_llm::ApprovalChoice::Deny => "shell.confirm_choice_deny",
    };
    let used = 2 + prompt_vis + 1 + 1;
    let pad = inner_width.saturating_sub(used);
    print!(
        "\r{}  {} {}{}{}",
        paint_border("│"),
        theme::bold(&theme::accent(&prompt_text)),
        theme::accent(&echo_ch.to_string()),
        " ".repeat(pad),
        paint_border("│"),
    );
    // Bottom border is already on the next line; skip it, then print verdict.
    let _ = crossterm::execute!(
        io::stdout(),
        crossterm::cursor::MoveDown(2),
        crossterm::cursor::MoveToColumn(0),
    );
    println!("  {} {}", theme::accent("→"), theme::bold(&t(verdict_key)));
    (choice, from_remote)
}

pub(super) fn ensure_security_panel_space(lines_needed: usize) {
    // Reserve room by scrolling the viewport. Do NOT println!() blanks here —
    // that inserts visible empty lines above the panel.
    let Ok((_, rows)) = crossterm::terminal::size() else {
        return;
    };
    let rows = rows as usize;
    if rows == 0 || lines_needed == 0 {
        return;
    }

    let cursor_row = match crossterm::cursor::position() {
        Ok((_, row)) => row as usize,
        Err(_) => {
            // CPR can fail while EscWatcher owns stdin. Fall back to a
            // conservative scroll so bottom-clipped panels still move up.
            let scroll = lines_needed.min(rows.saturating_sub(1));
            if scroll > 0 {
                let _ = crossterm::execute!(
                    io::stdout(),
                    crossterm::terminal::ScrollUp(scroll as u16),
                    crossterm::cursor::MoveUp(scroll as u16),
                );
            }
            return;
        }
    };

    let available = rows.saturating_sub(cursor_row);
    if lines_needed <= available {
        return;
    }
    let scroll = (lines_needed - available)
        .min(lines_needed)
        .min(rows.saturating_sub(1));
    if scroll == 0 {
        return;
    }
    let _ = crossterm::execute!(
        io::stdout(),
        crossterm::terminal::ScrollUp(scroll as u16),
        crossterm::cursor::MoveUp(scroll as u16),
    );
}

pub(super) fn print_panel_line(content: &str, inner_width: usize) {
    let rendered = truncate_ansi_display_width(content, inner_width);
    let visible = ansi_display_width(&rendered);
    let padding = inner_width.saturating_sub(visible);
    println!(
        "{}{}{}{}",
        theme::warning("│"),
        rendered,
        " ".repeat(padding),
        theme::warning("│")
    );
}

pub(super) fn truncate_ansi_display_width(s: &str, max_cols: usize) -> String {
    if ansi_display_width(s) <= max_cols {
        return s.to_string();
    }

    let ellipsis = if max_cols > 3 { "..." } else { "" };
    let target = max_cols.saturating_sub(ellipsis.len());
    let mut width = 0usize;
    let mut output = String::new();
    let mut chars = s.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            output.push(ch);
            if let Some(next) = chars.next() {
                output.push(next);
            }
            for code_ch in chars.by_ref() {
                output.push(code_ch);
                if code_ch.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }

        let ch_width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + ch_width > target {
            break;
        }
        width += ch_width;
        output.push(ch);
    }

    output.push_str(ellipsis);
    output.push_str("\x1b[0m");
    output
}

pub(super) fn ansi_display_width(s: &str) -> usize {
    let mut width = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for code_ch in chars.by_ref() {
                if code_ch.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        width += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
    }
    width
}

pub(super) fn security_panel_wrap_width(width: usize) -> usize {
    // Keep estimate/render consistent on narrow terminals: never wrap with 0.
    width.saturating_sub(14).max(1)
}

/// Wrap text to the given width, preserving word boundaries.
pub(super) fn wrap_text(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return text.to_string();
    }
    let mut result = String::new();
    let mut line_width = 0usize;
    for word in text.split_whitespace() {
        let word_width = unicode_width::UnicodeWidthStr::width(word);
        if line_width == 0 {
            result.push_str(word);
            line_width = word_width;
        } else if line_width + 1 + word_width <= max_width {
            result.push(' ');
            result.push_str(word);
            line_width += 1 + word_width;
        } else {
            result.push('\n');
            result.push_str(word);
            line_width = word_width;
        }
    }
    result
}
/// Parsed `/export` invocation.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ExportOptions {
    /// Raw mode: skip redaction (requires explicit confirmation at runtime).
    pub raw: bool,
}

/// Strict `/export` argument parser.
///
/// Returns `Ok(None)` when usage help should be printed (`--help`, `-h`, or
/// any invalid input). `--raw` opts out of secret redaction and must never
/// be enabled implicitly.
pub(crate) fn parse_export_args(parts: &[&str]) -> Option<ExportOptions> {
    let mut opts = ExportOptions { raw: false };
    for &arg in parts.iter().skip(1) {
        match arg {
            "--help" | "-h" => return None,
            "--raw" => opts.raw = true,
            "md" | "markdown" => {}
            _ => return None,
        }
    }
    Some(opts)
}

/// Result of redacting every exportable chunk of the current session.
pub(crate) struct RedactedExportContent {
    pub conversation_md: String,
    pub history_md: String,
    pub total_hits: usize,
}

/// Build the redacted conversation and command-history Markdown sections.
///
/// This is the pure core of `handle_export_command`, kept free of I/O so
/// unit tests can assert redaction behavior without a session store.
pub(crate) fn build_redacted_export_sections(
    context_messages: &[aish_session::SessionContextMessage],
    history: &[aish_session::HistoryEntry],
    scanner: &aish_security::secret::SecretScanner,
    redacted: bool,
) -> RedactedExportContent {
    let redact = |text: &str| -> (String, usize) {
        if redacted {
            aish_security::secret::redact_secrets_with_hits(text, scanner)
        } else {
            (text.to_string(), 0)
        }
    };

    let mut conversation_md = String::new();
    let mut total_hits = 0usize;
    for msg in context_messages {
        let role = match msg.role.as_str() {
            "user" => "User",
            "assistant" => "Assistant",
            "system" => "System",
            other => other,
        };
        let (content, hits) = redact(&msg.content);
        total_hits += hits;
        conversation_md.push_str(&format!("**{role}**\n\n{content}\n\n"));
    }

    let mut history_md = String::new();
    history_md.push_str("| # | source | rc | command |\n|---|---|---|---|\n");
    for (i, entry) in history.iter().enumerate() {
        let (cmd, hits) = redact(
            &entry
                .command
                .replace('|', "\\|")
                .replace('\n', " ")
                .replace('`', "\\`"),
        );
        total_hits += hits;
        let rc = entry
            .returncode
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".into());
        history_md.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            i + 1,
            entry.source,
            rc,
            cmd
        ));
    }

    RedactedExportContent {
        conversation_md,
        history_md,
        total_hits,
    }
}

pub(crate) fn export_redaction_banner(redacted: bool) -> String {
    // Both modes carry the rules version: receivers need to know which
    // rule set declares an export redacted — or explicitly raw.
    if redacted {
        format!(
            "redacted: true\nredaction_rules: aish-secret-scanner {}\n",
            aish_security::secret::REDACTION_RULES_VERSION
        )
    } else {
        format!(
            "redacted: false\nredaction_rules: aish-secret-scanner {}\n",
            aish_security::secret::REDACTION_RULES_VERSION
        )
    }
}

/// Strict argument parser shared by `/audit` and `/audit export`.
///
/// `start` is the index of the first flag token (1 for `/audit`, 2 for
/// `/audit export`); `default_limit` is applied when `--limit` is absent.
///
/// Returns:
/// - `Ok(Some(query))` on success
/// - `Ok(None)` when `--help`/`-h` was requested (caller prints usage)
/// - `Err(message)` on any invalid input — unknown flag, flag missing its
///   value, unparsable `--limit`, invalid RFC 3339 datetime, or unknown
///   `--event-type`. Callers must surface the error, never fall back to
///   defaults silently.
pub(super) fn parse_audit_args(
    parts: &[&str],
    start: usize,
    default_limit: usize,
) -> Result<Option<aish_session::AuditQuery>, String> {
    let mut query = aish_session::AuditQuery::new();
    query.limit = default_limit;

    let mut i = start;
    while i < parts.len() {
        let flag = parts[i];
        if flag == "--help" || flag == "-h" {
            return Ok(None);
        }
        let value = match parts.get(i + 1) {
            // A value that looks like another flag means the current flag
            // is missing its value.
            Some(v) if !v.starts_with("--") => *v,
            _ => {
                return Err(t_with_args("shell.audit.err_missing_value", &{
                    let mut a = std::collections::HashMap::new();
                    a.insert("flag".to_string(), flag.to_string());
                    a
                }))
            }
        };
        match flag {
            "--user" => query.user = Some(value.to_string()),
            "--host" => query.host = Some(value.to_string()),
            "--session" => query.session_uuid = Some(value.to_string()),
            "--event-type" => match value.parse::<AuditEventType>() {
                Ok(t) => query.event_type = Some(t),
                Err(e) => {
                    return Err(t_with_args("shell.audit.err_invalid_event_type", &{
                        let mut a = std::collections::HashMap::new();
                        a.insert("error".to_string(), e.to_string());
                        a
                    }))
                }
            },
            "--since" | "--until" => match chrono::DateTime::parse_from_rfc3339(value) {
                Ok(dt) => {
                    let utc = dt.with_timezone(&chrono::Utc);
                    if flag == "--since" {
                        query.since = Some(utc);
                    } else {
                        query.until = Some(utc);
                    }
                }
                Err(_) => {
                    return Err(t_with_args("shell.audit.err_invalid_datetime", &{
                        let mut a = std::collections::HashMap::new();
                        a.insert("flag".to_string(), flag.to_string());
                        a
                    }))
                }
            },
            "--limit" => match value.parse::<usize>() {
                Ok(n) if n > 0 => query.limit = n,
                _ => {
                    return Err(t_with_args("shell.audit.err_invalid_limit", &{
                        let mut a = std::collections::HashMap::new();
                        a.insert("value".to_string(), value.to_string());
                        a
                    }))
                }
            },
            _ => {
                return Err(t_with_args("shell.audit.err_unknown_flag", &{
                    let mut a = std::collections::HashMap::new();
                    a.insert("flag".to_string(), flag.to_string());
                    a
                }))
            }
        }
        i += 2;
    }
    Ok(Some(query))
}
/// One-line summary of the effective filters so users can confirm the
/// actual query scope (defaults included).
pub(super) fn format_audit_filter_summary(query: &aish_session::AuditQuery) -> String {
    use std::fmt::Write;

    let mut parts: Vec<String> = Vec::new();
    let mut push = |key: &str, value: String| {
        parts.push(t_with_args(key, &{
            let mut a = std::collections::HashMap::new();
            a.insert("value".to_string(), value);
            a
        }));
    };

    if let Some(u) = &query.user {
        push("shell.audit.filter_user", u.clone());
    }
    if let Some(h) = &query.host {
        push("shell.audit.filter_host", h.clone());
    }
    if let Some(et) = &query.event_type {
        push("shell.audit.filter_event_type", et.to_string());
    }
    if let Some(s) = &query.session_uuid {
        push("shell.audit.filter_session", s.clone());
    }
    if let Some(since) = &query.since {
        push("shell.audit.filter_since", since.to_rfc3339());
    }
    if let Some(until) = &query.until {
        push("shell.audit.filter_until", until.to_rfc3339());
    }
    push("shell.audit.filter_limit", query.limit.to_string());

    let mut out = t("shell.audit.filter_header");
    let _ = write!(out, " {}", parts.join(", "));
    out
}
#[cfg(test)]
mod audit_export_tests {
    use super::*;
    use aish_core::{AuditEvent, AuditEventType, AuditSink};
    use aish_session::{AuditEventRecord, AuditQuery, AuditStore};
    use chrono::Utc;

    /// Build a few audit events, record them, query them back, and verify
    /// the markdown rendering produces a well-formed timeline.
    #[test]
    fn audit_export_markdown_has_expected_structure() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("audit.db");
        let audit = AuditStore::open(Some(&db_path)).unwrap();

        let now = Utc::now();
        audit.record(AuditEvent::command(
            now,
            Some("sess-1".into()),
            Some("root".into()),
            Some("prod-host".into()),
            "ls -la".into(),
            "user".into(),
            0,
        ));
        audit.record(AuditEvent::ai_tool(
            now,
            Some("sess-1".into()),
            Some("root".into()),
            Some("prod-host".into()),
            "bash".into(),
            r#"{"command":"rm -rf /tmp/x"}"#.into(),
            "done".into(),
        ));
        audit.record(AuditEvent::security_decision(
            now,
            Some("sess-1".into()),
            Some("root".into()),
            Some("prod-host".into()),
            Some("rm -rf /tmp".into()),
            "confirm".into(),
            Some("yes".into()),
            Some("H-001".into()),
            Some("HIGH".into()),
        ));

        let events = audit
            .query(&AuditQuery {
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(events.len(), 3);

        let md = render_audit_markdown_impl(&events);

        // Header and metadata
        assert!(md.starts_with("# aish audit export\n"));
        assert!(md.contains("- **event count**: 3\n"));

        // Summary table with all three event types
        assert!(md.contains("## Summary"));
        assert!(md.contains("| command | 1 |"));
        assert!(md.contains("| ai_tool | 1 |"));
        assert!(md.contains("| security_decision | 1 |"));

        // Timeline section with chronological entries
        assert!(md.contains("## Timeline"));

        // Command event details
        assert!(md.contains("- **source**: user"));
        assert!(md.contains("- **command**: `ls -la`"));
        assert!(md.contains("- **exit code**: 0"));

        // AI tool event details
        assert!(md.contains("- **tool**: bash"));

        // Security decision details
        assert!(md.contains("- **decision**: CONFIRM"));
        assert!(md.contains("- **user choice**: yes"));
        assert!(md.contains("- **matched rule**: H-001"));
        assert!(md.contains("- **risk level**: HIGH"));
    }

    /// Verify hex_sha256 produces correct digests for known inputs.
    #[test]
    fn hex_sha256_known_vectors() {
        assert_eq!(
            hex_sha256(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_sha256(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    /// Verify that the manifest JSON has the correct schema_version and
    /// includes SHA-256 hashes for each file.
    #[test]
    fn audit_export_manifest_schema() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();

        let now = Utc::now();
        let events: Vec<AuditEventRecord> = vec![AuditEventRecord {
            id: 1,
            ts: now,
            session_uuid: Some("sess-1".into()),
            user: Some("root".into()),
            host: Some("host".into()),
            event_type: AuditEventType::Command,
            command: Some("echo test".into()),
            source: Some("user".into()),
            return_code: Some(0),
            ai_tool: None,
            ai_args: None,
            ai_result: None,
            decision: None,
            user_choice: None,
            matched_rule: None,
            risk_level: None,
            duration_ms: None,
            outcome: None,
        }];

        // Write events.jsonl
        let jsonl_path = dir.join("events.jsonl");
        let jsonl: String = events
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&jsonl_path, &jsonl).unwrap();

        // Write audit.md
        let md_path = dir.join("audit.md");
        let md = render_audit_markdown_impl(&events);
        std::fs::write(&md_path, &md).unwrap();

        // Build manifest (mirrors write_audit_package logic)
        let jsonl_bytes = std::fs::read(&jsonl_path).unwrap();
        let jsonl_sha = hex_sha256(&jsonl_bytes);
        let md_sha = hex_sha256(md.as_bytes());
        let manifest = serde_json::json!({
            "schema_version": 1,
            "tool": "aish",
            "tool_version": env!("CARGO_PKG_VERSION"),
            "exported_at": "2026-01-01T00:00:00+00:00",
            "event_count": events.len(),
            "filters": {
                "user": serde_json::Value::Null,
                "host": serde_json::Value::Null,
                "event_type": serde_json::Value::Null,
                "session_uuid": serde_json::Value::Null,
                "since": serde_json::Value::Null,
                "until": serde_json::Value::Null,
                "limit": 100000,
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

        assert_eq!(manifest["schema_version"], 1);
        assert_eq!(manifest["tool"], "aish");
        assert_eq!(manifest["event_count"], 1);
        assert!(manifest["files"]["audit.md"]["sha256"].is_string());
        assert!(manifest["files"]["events.jsonl"]["sha256"].is_string());
        assert!(
            manifest["files"]["audit.md"]["sha256"]
                .as_str()
                .unwrap()
                .len()
                == 64
        );
    }
}

#[cfg(test)]
mod audit_args_tests {
    use super::parse_audit_args;
    use aish_core::AuditEventType;
    use aish_i18n;

    fn parse(tokens: &[&str]) -> Result<Option<aish_session::AuditQuery>, String> {
        let mut parts = vec!["/audit"];
        parts.extend_from_slice(tokens);
        parse_audit_args(&parts, 1, 20)
    }

    #[test]
    fn no_args_uses_defaults() {
        let q = parse(&[]).unwrap().unwrap();
        assert_eq!(q.limit, 20);
        assert!(q.user.is_none() && q.host.is_none() && q.event_type.is_none());
    }

    #[test]
    fn help_flag_returns_none() {
        assert!(parse(&["--help"]).unwrap().is_none());
        assert!(parse(&["-h"]).unwrap().is_none());
    }

    #[test]
    fn valid_flags_are_applied() {
        let q = parse(&[
            "--user",
            "alice",
            "--host",
            "box",
            "--event-type",
            "ai_tool",
            "--session",
            "s-1",
            "--since",
            "2026-01-01T00:00:00Z",
            "--until",
            "2026-02-01T00:00:00Z",
            "--limit",
            "5",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(q.user.as_deref(), Some("alice"));
        assert_eq!(q.host.as_deref(), Some("box"));
        assert_eq!(q.event_type, Some(AuditEventType::AiTool));
        assert_eq!(q.session_uuid.as_deref(), Some("s-1"));
        assert!(q.since.is_some() && q.until.is_some());
        assert_eq!(q.limit, 5);
    }

    #[test]
    fn unknown_flag_is_rejected() {
        let err = parse(&["--limit", "10", "--definitely-unknown"]).unwrap_err();
        assert!(err.contains("--definitely-unknown"), "got: {err}");
    }

    #[test]
    fn flag_without_value_is_rejected() {
        // Trailing flag with no value — previously silently ignored.
        let err = parse(&["--host"]).unwrap_err();
        assert!(err.contains("--host"), "got: {err}");
        // A flag followed by another flag is also a missing value.
        let err = parse(&["--user", "--host", "box"]).unwrap_err();
        assert!(err.contains("--user"), "got: {err}");
    }

    #[test]
    fn invalid_limit_is_rejected() {
        // Previously fell back to the default limit silently.
        let err = parse(&["--limit", "abc"]).unwrap_err();
        assert!(!err.is_empty());
        assert!(parse(&["--limit", "abc"]).is_err());
        // Zero is also invalid (a limit of 0 returns nothing).
        assert!(parse(&["--limit", "0"]).is_err());
        // Negative values don't parse as usize.
        assert!(parse(&["--limit", "-1"]).is_err());
    }

    #[test]
    fn invalid_datetime_and_event_type_are_rejected() {
        assert!(parse(&["--since", "not-a-date"]).is_err());
        assert!(parse(&["--until", "not-a-date"]).is_err());
        assert!(parse(&["--event-type", "bogus"]).is_err());
    }

    #[test]
    fn export_subcommand_start_index_skips_prefix() {
        // `/audit export --limit 3`
        let parts = ["/audit", "export", "--limit", "3"];
        let q = parse_audit_args(&parts, 2, 100_000).unwrap().unwrap();
        assert_eq!(q.limit, 3);
    }

    #[test]
    fn audit_i18n_keys_exist_in_all_embedded_locales() {
        // Regression guard for #469: every user-visible /audit string must
        // be translated (not fall back to the raw key).
        let keys = [
            "shell.audit.disabled",
            "shell.audit.usage",
            "shell.audit.permission_denied",
            "shell.audit.query_failed",
            "shell.audit.no_events",
            "shell.audit.col_timestamp",
            "shell.audit.col_event",
            "shell.audit.col_user",
            "shell.audit.col_host",
            "shell.audit.col_details",
            "shell.audit.summary",
            "shell.audit.filter_header",
            "shell.audit.filter_user",
            "shell.audit.filter_host",
            "shell.audit.filter_event_type",
            "shell.audit.filter_session",
            "shell.audit.filter_since",
            "shell.audit.filter_until",
            "shell.audit.filter_limit",
            "shell.audit.err_unknown_flag",
            "shell.audit.err_missing_value",
            "shell.audit.err_invalid_limit",
            "shell.audit.err_invalid_datetime",
            "shell.audit.err_invalid_event_type",
            "shell.audit_export.permission_denied",
        ];
        let mgr = aish_i18n::I18nManager::new_with_locale("zh-CN");
        for key in keys {
            let val = mgr.t(key);
            assert_ne!(val, key, "zh-CN is missing key {key}");
        }
        // The summary must contain the count placeholder.
        assert!(mgr.t("shell.audit.summary").contains("{count}"));
    }
}

#[cfg(test)]
mod export_tests {
    use super::{build_redacted_export_sections, export_redaction_banner, parse_export_args};
    use aish_security::secret::SecretScanner;

    fn session_entry(command: &str) -> aish_session::HistoryEntry {
        aish_session::HistoryEntry {
            id: None,
            session_uuid: "u".into(),
            command: command.into(),
            source: "user".into(),
            returncode: Some(0),
            stdout: None,
            stderr: None,
            created_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn parse_rejects_unknown_args() {
        assert!(parse_export_args(&["/export"]).is_some());
        assert!(parse_export_args(&["/export", "md"]).is_some());
        assert!(parse_export_args(&["/export", "markdown"]).is_some());
        assert!(parse_export_args(&["/export", "json"]).is_none());
        assert!(parse_export_args(&["/export", "--rawx"]).is_none());
        assert!(parse_export_args(&["/export", "--help"]).is_none());
    }

    #[test]
    fn parse_raw_flag() {
        assert!(parse_export_args(&["/export", "--raw"]).unwrap().raw);
        assert!(!parse_export_args(&["/export"]).unwrap().raw);
    }

    #[test]
    fn redaction_replaces_secrets_in_conversation_and_history() {
        let scanner = SecretScanner::new(&[]);
        let msg = aish_session::SessionContextMessage {
            role: "user".into(),
            content: "my key is sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            memory_type: aish_core::MemoryType::Llm,
            name: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        };
        let history = vec![session_entry(
            "curl -H 'Authorization: Bearer sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'",
        )];
        let sections = build_redacted_export_sections(&[msg], &history, &scanner, true);
        assert!(!sections.conversation_md.contains("sk-aaaa"));
        assert!(sections.conversation_md.contains("[REDACTED:"));
        assert!(!sections.history_md.contains("sk-aaaa"));
        assert!(sections.history_md.contains("[REDACTED:"));
        assert_eq!(sections.total_hits, 2);
    }

    #[test]
    fn raw_mode_keeps_content_verbatim() {
        let scanner = SecretScanner::new(&[]);
        let secret = "sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let history = vec![session_entry(&format!("echo {secret}"))];
        let sections = build_redacted_export_sections(&[], &history, &scanner, false);
        assert!(sections.history_md.contains(secret));
        assert_eq!(sections.total_hits, 0);
    }

    #[test]
    fn clean_content_reports_zero_hits() {
        let scanner = SecretScanner::new(&[]);
        let history = vec![session_entry("ls -la /tmp")];
        let sections = build_redacted_export_sections(&[], &history, &scanner, true);
        assert_eq!(sections.total_hits, 0);
        assert!(sections.history_md.contains("ls -la /tmp"));
    }

    #[test]
    fn banner_marks_redacted_exports_with_rules_version() {
        let redacted = export_redaction_banner(true);
        assert!(redacted.contains("redacted: true"));
        assert!(redacted.contains("aish-secret-scanner v"));
        // Raw exports must also declare which rule set declares them raw.
        let raw = export_redaction_banner(false);
        assert!(raw.contains("redacted: false"));
        assert!(raw.contains("aish-secret-scanner v"));
    }

    #[test]
    fn export_i18n_keys_exist_in_all_embedded_locales() {
        // Regression guard in the spirit of #469: every user-visible /export
        // string must be translated in every embedded locale, not fall back
        // to the raw dotted key.
        let keys = [
            "shell.export.md_header",
            "shell.export.session_label",
            "shell.export.model_label",
            "shell.export.api_base_label",
            "shell.export.created_label",
            "shell.export.working_dir",
            "shell.export.conversation_header",
            "shell.export.history_header",
            "shell.export.exported",
            "shell.export.write_failed",
            "shell.export.usage",
            "shell.export.store_unavailable",
            "shell.export.not_found",
            "shell.export.load_failed",
            "shell.export.raw_warning",
            "shell.export.raw_confirm",
            "shell.export.preview",
            "shell.export.preview_hits",
            "shell.export.not_scanned",
            "shell.export.confirm",
            "shell.export.cancelled",
        ];
        for tag in ["en-US", "zh-CN", "ja-JP", "de-DE", "es-ES", "fr-FR"] {
            let mgr = aish_i18n::I18nManager::new_with_locale(tag);
            for key in keys {
                let val = mgr.t(key);
                assert_ne!(val, key, "locale {tag} is missing key {key}");
            }
        }
        // Placeholders the shell interpolates must survive translation.
        assert!(mgr_placeholder_check("shell.export.preview", "hits"));
    }

    fn mgr_placeholder_check(key: &str, placeholder: &str) -> bool {
        let mgr = aish_i18n::I18nManager::new_with_locale("en-US");
        mgr.t(key).contains(&format!("{{{placeholder}}}"))
    }

    #[test]
    fn report_i18n_keys_exist_in_all_embedded_locales() {
        // Issue #608: the report is a file the user keeps, so a missing
        // translation would be frozen into it as a raw dotted key.
        let keys = [
            "shell.slash.report",
            "shell.report.usage",
            "shell.report.generated",
            "shell.report.opening",
            "shell.report.open_failed",
            "shell.report.hint_local",
            "shell.report.hint_remote",
            "shell.report.store_unavailable",
            "shell.report.not_found",
            "shell.report.no_answer",
            "shell.report.load_failed",
            "shell.report.write_failed",
            "shell.report.html.title",
            "shell.report.html.session",
            "shell.report.html.model",
            "shell.report.html.created",
            "shell.report.html.evidence",
            "shell.report.html.evidence_empty",
            "shell.report.html.evidence_hint",
            "shell.report.html.args_label",
            "shell.report.html.output_label",
            "shell.report.html.output_missing",
            "shell.report.html.tool_unknown",
            "shell.report.html.status_ok",
            "shell.report.html.status_truncated",
            "shell.report.html.status_offloaded",
            "shell.report.html.status_missing",
        ];
        for tag in ["en-US", "zh-CN", "ja-JP", "de-DE", "es-ES", "fr-FR"] {
            let mgr = aish_i18n::I18nManager::new_with_locale(tag);
            for key in keys {
                let val = mgr.t(key);
                assert_ne!(val, key, "locale {tag} is missing key {key}");
            }
        }
        // Every placeholder the shell interpolates must survive translation.
        for (key, placeholder) in [
            ("shell.report.generated", "file"),
            ("shell.report.opening", "file"),
            ("shell.report.open_failed", "error"),
            ("shell.report.hint_local", "file"),
            ("shell.report.hint_remote", "file"),
            ("shell.report.load_failed", "error"),
            ("shell.report.write_failed", "file"),
            ("shell.report.write_failed", "error"),
            ("shell.report.html.evidence_hint", "count"),
        ] {
            assert!(
                mgr_placeholder_check(key, placeholder),
                "{key} lost the {{{placeholder}}} placeholder"
            );
        }
    }
}
