use super::*;

/// Cached regex for stripping complete XML tags from tool output.
pub(super) static TOOL_XML_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
/// Cached regex for removing trailing tool metadata blocks.
pub(super) static TOOL_XML_TRAILING_METADATA_RE: std::sync::OnceLock<regex::Regex> =
    std::sync::OnceLock::new();
/// Cached regex for removing incomplete tags from truncation.
pub(super) static TOOL_XML_INCOMPLETE_RE: std::sync::OnceLock<regex::Regex> =
    std::sync::OnceLock::new();

/// Cached regex identifying an AI-prompt line in `.aish` scripts. Only
/// strict quoted form (`ai "..."` / `ai '...'`) qualifies; anything else
/// starting with `ai` (e.g. `ai $(rm -rf /)`) is treated as a shell
/// command and routed through InputGuard. Hoisted to module scope + cached
/// so it can be unit-tested directly and isn't recompiled per script run.
pub(super) static AI_CALL_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();

/// Returns the shared `AI_CALL_RE`, compiling it on first use.
pub(super) fn ai_call_re() -> &'static regex::Regex {
    AI_CALL_RE.get_or_init(|| {
        regex::Regex::new(r#"^\s*ai\s+["']([^"']+)["']\s*$"#).expect("AI_CALL_RE pattern is valid")
    })
}

/// Returns true iff `line` is a strict AI-prompt line (`ai "..."`/`ai '...'`).
/// Used by `execute_script`'s pre-screen skip and inline-execution dispatch
/// so the two decisions cannot drift apart (N2 defense).
pub(super) fn is_ai_call_line(line: &str) -> bool {
    ai_call_re().is_match(line)
}

#[cfg(test)]
mod ai_call_line_tests {
    use super::is_ai_call_line;

    // --- N2 regression: malformed `ai ...` lines must NOT be flagged as
    //     AI prompts. If they were, they'd skip InputGuard pre-screening
    //     AND fall through to bash, executing the destructive payload. ---

    #[test]
    fn rejects_command_substitution_form() {
        // The headline N2 bypass: `ai $(rm -rf /)` looks like an AI call
        // under a loose `starts_with("ai ")` check, but is a destructive
        // shell command. Must be rejected so InputGuard screens it.
        assert!(!is_ai_call_line("ai $(rm -rf /)"));
    }

    #[test]
    fn rejects_unquoted_payload() {
        // No quotes → not a strict AI prompt → must screen.
        assert!(!is_ai_call_line("ai rm -rf /"));
    }

    #[test]
    fn rejects_trailing_content_after_close_quote() {
        // `ai "x" ; rm -rf /` would be a two-statement attack if accepted
        // as an AI line. Must reject so the second statement is screened.
        assert!(!is_ai_call_line("ai \"x\" ; rm -rf /"));
    }

    #[test]
    fn rejects_lookalike_commands() {
        // `aid` and `aim` are real shell commands, not AI prompts.
        assert!(!is_ai_call_line("aid --help"));
        assert!(!is_ai_call_line("aim commit"));
    }

    // --- Positive cases: legitimate strict-quoted AI prompts MUST be
    //     recognized so they reach the LLM, not bash. ---

    #[test]
    fn accepts_double_quoted_prompt() {
        assert!(is_ai_call_line("ai \"summarize this\""));
    }

    #[test]
    fn accepts_single_quoted_prompt() {
        assert!(is_ai_call_line("ai 'summarize this'"));
    }

    #[test]
    fn accepts_leading_whitespace() {
        assert!(is_ai_call_line("   ai \"hi\""));
        assert!(is_ai_call_line("\tai \"hi\""));
    }
}
/// Strip XML tags from tool output to extract plain text content for terminal display.
/// Handles multi-line <offload>JSON</offload> blocks, <return_code>, <stdout>,
/// <stderr>, and any incomplete tags from truncation.
pub(super) fn strip_tool_output_xml(output: &str) -> String {
    let re_trailing_metadata = TOOL_XML_TRAILING_METADATA_RE.get_or_init(|| {
        regex::Regex::new(
            r"(?ms)(?:^|\n)<(?:offload|return_code|exit-code)>\n.*?\n</(?:offload|return_code|exit-code)>\s*$",
        )
        .unwrap()
    });
    let mut cleaned = output.trim().to_string();
    loop {
        let next = re_trailing_metadata.replace(&cleaned, "").to_string();
        if next == cleaned {
            break;
        }
        cleaned = next.trim_end().to_string();
    }
    // A truncated preview can end inside a metadata body, leaving its value
    // (e.g. the "0" of return_code) with no closing tag. Drop that incomplete
    // block so it is not mistaken for command output. Metadata follows the
    // stream wrappers: a literal opener inside stdout/stderr is command
    // output and must stay.
    let stream_close = [cleaned.rfind("</stdout>"), cleaned.rfind("</stderr>")]
        .into_iter()
        .flatten()
        .max();
    let metadata_start = match stream_close {
        Some(end) => end + "</stdout>".len(),
        // The preview stopped inside a stream, so no metadata block follows
        // it; anything opener-shaped before the end is literal output.
        None if cleaned.contains("<stdout>") || cleaned.contains("<stderr>") => cleaned.len(),
        None => 0,
    };
    for tag in ["offload", "return_code", "exit-code"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let rest = &cleaned[metadata_start..];
        if let Some(rel) = rest.rfind(&open) {
            if !rest[rel..].contains(&close) {
                cleaned.truncate(metadata_start + rel);
                cleaned = cleaned.trim_end().to_string();
            }
        }
    }
    // Remove incomplete tags (e.g. "<stdo" from truncation)
    let re_incomplete =
        TOOL_XML_INCOMPLETE_RE.get_or_init(|| regex::Regex::new(r"<[^>]*$").unwrap());
    let cleaned = re_incomplete.replace_all(&cleaned, "").to_string();
    // Remove remaining single-line XML tags
    let re = TOOL_XML_RE.get_or_init(|| {
        regex::Regex::new(r"</?(?:stdout|stderr|return_code|exit-code)/?>").unwrap()
    });
    let cleaned = re.replace_all(&cleaned, "").to_string();
    // Trim leading/trailing whitespace but preserve blank lines
    // (they are part of the original output, e.g. YAML section breaks)
    cleaned.trim().to_string()
}

/// The fold line a bash card draws under its preview, if any.
///
/// The card shows the first [`aish_core::TOOL_RESULT_LINES_SHOWN`] preview
/// lines. Output is folded when whole lines overflow that height, and also
/// when the byte-limited preview dropped content: a long one- or two-line
/// result has no extra line to count, yet still loses its tail.
pub(super) fn bash_fold_hint(total_lines: usize, preview_truncated: bool) -> Option<String> {
    if total_lines > aish_core::TOOL_RESULT_LINES_SHOWN {
        Some(format!(
            "{} lines hidden",
            total_lines - aish_core::TOOL_RESULT_LINES_SHOWN
        ))
    } else if preview_truncated {
        Some("output truncated".to_string())
    } else {
        None
    }
}

/// Collapse output to first N lines for terminal display, matching Python's
/// `_collapse_output_lines` behavior: show first `max_lines` lines and append
/// " ..." if truncated.
pub(super) fn collapse_display_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        return text.to_string();
    }
    let collapsed: Vec<&str> = lines.iter().take(max_lines).copied().collect();
    format!("{} ...", collapsed.join("\n"))
}

/// Reload the security policy from disk and swap it into the live
/// [`aish_tools::bash::PolicySlot`]. Returns the number of effective rules.
///
/// Public entry point for hot-swapping a policy received at runtime (e.g. a
/// remote policy install in a future C/S flow). `config_path` follows
/// [`aish_security::load_policy`] semantics: `None` resolves the user-level
/// policy file, an explicit path overrides it (tests / custom locations).
///
/// Note: the `/setting` Security path does **not** go through here — it edits
/// the in-memory policy in place and publishes the clone, then syncs the file
/// separately. Loading from disk there would drop not-yet-persisted panel
/// edits, so the two paths intentionally stay distinct.
pub fn reload_policy_slot(
    policy_slot: &aish_tools::bash::PolicySlot,
    config_path: Option<&Path>,
) -> Result<usize, String> {
    let policy = match aish_security::try_load_policy(config_path) {
        Ok(policy) => policy,
        Err(e) => return Err(e.to_string()),
    };
    let rule_count = policy.rules.len();
    aish_tools::bash::BashTool::publish_live_policy(policy_slot, policy);
    Ok(rule_count)
}

/// Collapse long output for display, showing first/last N lines with a truncation notice.
pub fn collapse_output(
    output: &str,
    offload_path: Option<&str>,
    threshold_lines: usize,
    context_lines: usize,
) -> String {
    let all_lines: Vec<&str> = output.lines().collect();
    if all_lines.len() <= threshold_lines {
        return output.to_string();
    }

    let first: Vec<&str> = all_lines.iter().take(context_lines).copied().collect();
    let last: Vec<&str> = all_lines
        .iter()
        .rev()
        .take(context_lines)
        .rev()
        .copied()
        .collect();
    let omitted = all_lines.len() - first.len() - last.len();

    let mut result = first.join("\n");
    result.push_str(&format!(
        "\n{}",
        theme::faint(&format!(
            "... ({} lines truncated{})",
            omitted,
            offload_path
                .map(|p| format!(", see {}", p))
                .unwrap_or_default(),
        ))
    ));
    result.push('\n');
    result.push_str(&last.join("\n"));

    result
}

#[cfg(test)]
mod submitted_line_tests {
    use super::format_user_submitted_line;

    #[test]
    fn submitted_line_includes_prompt_and_command() {
        let line = format_user_submitted_line("◆ aish ", "/help");
        assert_eq!(line, "◆ aish /help");
    }
}

#[cfg(test)]
mod collapsing_tests {
    use super::*;
    use aish_core::preview_dropped_output;

    #[test]
    fn test_strip_tool_output_xml_removes_return_code_block() {
        let output = "<stdout>\nconfig.yaml\n</stdout>\n<return_code>\n0\n</return_code>";
        assert_eq!(strip_tool_output_xml(output), "config.yaml");
    }

    #[test]
    fn test_strip_tool_output_xml_preserves_return_code_text_in_stdout() {
        let output = "<stdout>\nliteral <return_code>\n0\n</return_code> block\n</stdout>\n<return_code>\n0\n</return_code>";
        assert_eq!(strip_tool_output_xml(output), "literal \n0\n block");
    }

    #[test]
    fn test_collapse_output_short() {
        let output = "line1\nline2\nline3";
        let result = collapse_output(output, None, 20, 5);
        assert_eq!(result, output);
    }

    #[test]
    fn test_collapse_output_long() {
        let lines: Vec<String> = (0..30).map(|i| format!("line {}", i)).collect();
        let output = lines.join("\n");
        let result = collapse_output(&output, None, 20, 5);
        assert!(result.contains("line 0"));
        assert!(result.contains("line 29"));
        assert!(result.contains("truncated"));
        assert!(!result.contains("line 10"));
    }

    #[test]
    fn test_collapse_output_with_offload() {
        let lines: Vec<String> = (0..30).map(|i| format!("line {}", i)).collect();
        let output = lines.join("\n");
        let result = collapse_output(&output, Some("/tmp/offload.raw"), 20, 5);
        assert!(result.contains("/tmp/offload.raw"));
    }

    #[test]
    fn long_one_or_two_line_output_gets_a_truncation_hint() {
        // The event preview is cut at 512 bytes. With one or two lines there
        // is no hidden line to count, but the card still lost the tail, so it
        // must say so and offer Ctrl+O.
        assert_eq!(bash_fold_hint(1, true).as_deref(), Some("output truncated"));
        assert_eq!(bash_fold_hint(2, true).as_deref(), Some("output truncated"));
    }

    #[test]
    fn short_output_with_a_complete_preview_has_no_fold_hint() {
        // A short single line reads directly; three lines fold by line count.
        assert_eq!(bash_fold_hint(1, false), None);
        assert_eq!(bash_fold_hint(2, false), None);
        assert_eq!(bash_fold_hint(3, false).as_deref(), Some("1 lines hidden"));
    }

    #[test]
    fn a_preview_cut_only_inside_the_xml_wrapper_is_not_reported_as_truncated() {
        // 500 bytes of stdout plus the bash wrapper crosses 512 bytes, so the
        // raw preview is cut; stripping leaves the complete 500-byte output.
        let content = "x".repeat(500);
        let tagged_preview = format!("<stdout>\n{content}\n</stdout>\n<retur");
        let stripped_preview = strip_tool_output_xml(&tagged_preview);
        let full = format!("<stdout>\n{content}\n</stdout>\n<return_code>\n0\n</return_code>");
        let stripped_full = strip_tool_output_xml(&full);
        assert_eq!(stripped_preview, stripped_full);
        assert!(!preview_dropped_output(
            Some(&stripped_full),
            &stripped_preview,
            true
        ));
    }

    #[test]
    fn a_literal_metadata_opener_inside_stdout_is_kept() {
        // The command itself printed "<offload>TAIL"; it is not wrapper
        // metadata and must not truncate the result.
        let raw = "<stdout>\nhead\nliteral <offload>TAIL\nend\n</stdout>\n<return_code>\n0\n</return_code>";
        assert_eq!(
            strip_tool_output_xml(raw),
            "head\nliteral <offload>TAIL\nend"
        );
    }

    #[test]
    fn a_cut_inside_the_return_code_body_is_not_reported_as_truncated() {
        // 477 x's fill the preview to the "0" of <return_code>; the stdout is
        // complete and the leftover value must not look like lost output.
        let raw = format!(
            "<stdout>\n{}\n</stdout>\n<return_code>\n0\n</return_code>",
            "x".repeat(477)
        );
        let preview = &raw[..512];
        assert!(preview.ends_with("<return_code>\n0"));
        let stripped_preview = strip_tool_output_xml(preview);
        let stripped_full = strip_tool_output_xml(&raw);
        assert_eq!(stripped_preview, "x".repeat(477));
        assert_eq!(stripped_preview, stripped_full);
        assert!(!preview_dropped_output(
            Some(&stripped_full),
            &stripped_preview,
            true
        ));
    }

    #[test]
    fn a_preview_short_of_the_full_output_is_reported_as_truncated() {
        let full = "x".repeat(600);
        let preview = &full[..503];
        assert!(preview_dropped_output(Some(&full), preview, true));
    }

    #[test]
    fn an_incomparable_full_output_keeps_the_event_flag() {
        // Offloaded stdout can be shorter than a preview that also holds
        // stderr; the comparison cannot prove completeness.
        assert!(preview_dropped_output(
            Some("stdout only"),
            "stdout and more",
            true
        ));
        assert!(preview_dropped_output(None, "preview", true));
    }
}

/// Format tool arguments for display in the streaming output.
/// Skips large fields like content, shows single values for single-key dicts,
/// and truncates long strings.
pub(super) fn format_tool_args_for_display(tool_name: &str, args: &serde_json::Value) -> String {
    // For write_file, skip the content field
    if tool_name == "write_file" {
        if let Some(obj) = args.as_object() {
            let display: serde_json::Map<String, serde_json::Value> = obj
                .iter()
                .filter(|(k, _)| *k != "content")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            return truncate_str(&serde_json::Value::Object(display).to_string(), 120);
        }
    }

    // For single-key dicts, show just the value
    if let Some(obj) = args.as_object() {
        if obj.len() == 1 {
            if let Some(v) = obj.values().next() {
                let s = match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                return truncate_str(&s, 120);
            }
        }
    }

    if let Some(obj) = args.as_object() {
        let primary = match tool_name {
            "bash" | "secure_bash" => "command",
            "read_file" | "edit_file" => "path",
            "grep" | "glob" => "pattern",
            "WebFetch" | "web_fetch" => "url",
            "ask_user" | "agent" => "prompt",
            _ => "",
        };
        if !primary.is_empty() {
            if let Some(val) = obj.get(primary) {
                let main = match val {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                let extras: Vec<String> = obj
                    .iter()
                    .filter(|(k, _)| *k != primary && *k != "content")
                    .filter_map(|(k, v)| {
                        let s = match v {
                            serde_json::Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        if s.is_empty() {
                            None
                        } else {
                            Some(format!("{}={}", k, truncate_str(&s, 30)))
                        }
                    })
                    .collect();
                if extras.is_empty() {
                    return truncate_str(&main, 120).to_string();
                }
                return format!("{} ({})", truncate_str(&main, 80), extras.join(", "));
            }
        }
    }

    truncate_str(&args.to_string(), 120)
}

#[cfg(test)]
mod webfetch_display_tests {
    use super::format_tool_args_for_display;

    #[test]
    fn webfetch_display_shows_url() {
        let args = serde_json::json!({
            "url": "https://example.com/page",
            "prompt": "summarize"
        });
        let shown = format_tool_args_for_display("WebFetch", &args);
        assert!(shown.contains("https://example.com/page"), "{shown}");
    }
}

/// Truncate a string to max_len *display columns*, accounting for CJK double-width chars.
pub(super) fn summary_preview_from_context(messages: &[SessionContextMessage]) -> Option<String> {
    messages
        .iter()
        .rev()
        .find_map(|message| {
            if message.content.starts_with("<conversation-summary") {
                first_summary_line(&message.content)
            } else {
                None
            }
        })
        .or_else(|| {
            messages.iter().rev().find_map(|message| {
                (message.memory_type == aish_core::MemoryType::Llm && message.role == "user")
                    .then(|| truncate_resume_field(&message.content, 120))
            })
        })
}

/// Emit an OSC 5151 escape sequence to signal the outer PTY client.
/// The sequence is invisible (stripped by the outer client's scanner)
/// and triggers session switch/new/detach operations.
pub(super) fn emit_osc(op: &str) {
    use std::io::Write;
    // OSC 5151 ; <op> BEL
    let _ = write!(std::io::stdout(), "\x1b]5151;{}\x07", op);
    let _ = std::io::stdout().flush();
}

/// Apply one rollback action to disk and format a user-facing message.
/// Returns `(ok, message)`. `tolerate_missing` lets a delete of an
/// already-absent file succeed (idempotent retry after a partial batch).
pub(super) fn apply_restore_action(
    result: &aish_tools::fs::UndoResult,
    tolerate_missing: bool,
    force: bool,
) -> (bool, String) {
    use aish_tools::fs::{ApplyError, ApplyOutcome};
    use std::collections::HashMap;

    let mut args = HashMap::new();
    args.insert("path".to_string(), result.path.display().to_string());
    match result.apply_to_disk_checked(tolerate_missing, force) {
        Ok(ApplyOutcome::Restored) => (true, aish_i18n::t_with_args("shell.undo.restored", &args)),
        Ok(ApplyOutcome::Removed) => (true, aish_i18n::t_with_args("shell.undo.removed", &args)),
        Err(ApplyError::Drifted) => (
            false,
            aish_i18n::t_with_args("shell.undo.drift_blocked", &args),
        ),
        Err(ApplyError::Io(e)) => {
            args.insert("error".to_string(), e.to_string());
            let key = if result.content.is_some() {
                "shell.undo.restore_failed"
            } else {
                "shell.undo.remove_failed"
            };
            (false, aish_i18n::t_with_args(key, &args))
        }
    }
}

/// Display a drift warning showing the current on-disk content versus what
/// the restore would write. Used before asking for confirmation.
pub(super) fn display_drift_warning(
    result: &aish_tools::fs::UndoResult,
    drift: &aish_tools::fs::DriftStatus,
) {
    let path_display = result.path.display().to_string();
    println!("{}", theme::warning(&format!("⚠ {path_display}")));
    match drift {
        aish_tools::fs::DriftStatus::Fresh => {}
        aish_tools::fs::DriftStatus::Drifted { current } => {
            // When the restore action deletes the file (content is None),
            // there is no "restore content" to diff against — just note it.
            if result.content.is_none() {
                if current.is_some() {
                    println!("  {}", theme::dim(&aish_i18n::t("shell.undo.will_delete")));
                } else {
                    println!(
                        "  {}",
                        theme::dim(&aish_i18n::t("shell.undo.drift_deleted"))
                    );
                }
                return;
            }
            let restore_text = result
                .content
                .as_deref()
                .and_then(|b| std::str::from_utf8(b).ok())
                .unwrap_or("<binary content>");
            let current_text = current
                .as_deref()
                .and_then(|b| std::str::from_utf8(b).ok())
                .unwrap_or("<file deleted or binary>");
            let diff = theme::render_diff(current_text, restore_text, 20);
            if !diff.is_empty() {
                let rail = theme::dim(theme::TOOL_BOX_MID);
                let diff_ansi: String = diff
                    .lines()
                    .map(|l| format!("{}   {}", rail, l))
                    .collect::<Vec<_>>()
                    .join("\n");
                println!("{}", diff_ansi);
            } else if current.is_none() {
                // File deleted on disk but restore expects it to exist.
                println!(
                    "  {}",
                    theme::dim(&aish_i18n::t("shell.undo.drift_deleted"))
                );
            }
        }
    }
}

/// Display a diff of the restore's net effect: current disk content → the
/// content the restore will write. Used when there is no drift (content
/// matches expected) but we still want to show the user what will change.
pub(super) fn display_restore_diff(result: &aish_tools::fs::UndoResult) {
    let path_display = result.path.display().to_string();

    // When the restore action deletes the file (content is None), show a
    // note instead of a diff — there is no "restore content" to diff to.
    if result.content.is_none() {
        println!(
            "  {} ({})",
            theme::dim(&path_display),
            theme::dim(&aish_i18n::t("shell.undo.will_delete"))
        );
        return;
    }

    let current = match std::fs::read_to_string(&result.path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // File doesn't exist yet — restore will create it.
            println!(
                "  {} ({})",
                theme::dim(&path_display),
                theme::dim(&aish_i18n::t("shell.undo.will_create"))
            );
            return;
        }
        Err(_) => {
            // File exists but cannot be read as UTF-8 (binary).
            println!(
                "  {} ({})",
                theme::dim(&path_display),
                theme::dim(&aish_i18n::t("shell.undo.binary_or_unreadable"))
            );
            return;
        }
    };
    let restore_text = result
        .content
        .as_deref()
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("<binary content>");
    let diff = theme::render_diff(&current, restore_text, 20);
    if !diff.is_empty() {
        let rail = theme::dim(theme::TOOL_BOX_MID);
        let diff_ansi: String = diff
            .lines()
            .map(|l| format!("{}   {}", rail, l))
            .collect::<Vec<_>>()
            .join("\n");
        println!("{}", diff_ansi);
    }
}

/// Format a duration in seconds as a localized "N s/min/h ago" string.
pub(super) fn format_age(secs: u64) -> String {
    use aish_i18n::t_with_args;
    let mut args = std::collections::HashMap::new();
    if secs < 60 {
        args.insert("seconds".to_string(), secs.to_string());
        t_with_args("shell.time.seconds_ago", &args)
    } else if secs < 3600 {
        args.insert("minutes".to_string(), (secs / 60).to_string());
        t_with_args("shell.time.minutes_ago", &args)
    } else {
        args.insert("hours".to_string(), (secs / 3600).to_string());
        t_with_args("shell.time.hours_ago", &args)
    }
}

/// `{error}` binding for the report's i18n lookups.
pub(super) fn error_args(
    error: &impl std::fmt::Display,
) -> std::collections::HashMap<String, String> {
    let mut args = std::collections::HashMap::new();
    args.insert("error".to_string(), error.to_string());
    args
}
/// Build a single-entry `{age => val}` map for `t_with_args`.
pub(super) fn age_args(age: String) -> std::collections::HashMap<String, String> {
    let mut args = std::collections::HashMap::new();
    args.insert("age".to_string(), age);
    args
}

pub(super) fn first_summary_line(content: &str) -> Option<String> {
    content
        .lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty()
                && !line.starts_with("<conversation-summary")
                && !line.starts_with("</conversation-summary")
                && *line != "Summary:"
        })
        .map(|line| line.trim_start_matches("- "))
        .map(|line| truncate_resume_field(line, 120))
}

pub(super) fn format_resume_session_row(session: &SessionRecord) -> String {
    let snapshot = session.state_snapshot();
    let updated_at = snapshot.updated_at.unwrap_or(session.created_at);
    let cwd = snapshot.cwd.as_deref().unwrap_or("-");
    let summary = snapshot.summary_preview.as_deref().unwrap_or("-");
    format!(
        "{}  {}  {}  {}  {}",
        updated_at.format("%Y-%m-%d %H:%M:%S UTC"),
        session.session_uuid,
        session.model,
        truncate_resume_field(cwd, 48),
        truncate_resume_field(summary, 96)
    )
}

pub(super) fn truncate_resume_field(value: &str, max_chars: usize) -> String {
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max_chars {
        return normalized;
    }
    let mut truncated: String = normalized
        .chars()
        .take(max_chars.saturating_sub(3))
        .collect();
    truncated.push_str("...");
    truncated
}

/// Format a MemoryScope as a short lowercase string for display.
pub(super) fn format_scope_short(scope: &MemoryScope) -> &'static str {
    match scope {
        MemoryScope::User => "user",
        MemoryScope::Host => "host",
        MemoryScope::Project => "project",
    }
}

/// Format a number with thousand separators.
pub(super) fn format_number(n: u64) -> String {
    let s = n.to_string();
    let mut result = String::new();
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            result.push(',');
        }
        result.push(c);
    }
    result.chars().rev().collect()
}

/// Strip terminal control sequences (CSI/OSC/SS3 and other C0 control bytes)
/// from tool-provided text before rendering it, so a command containing
/// escape sequences cannot alter the terminal (clipboard, hyperlink, title)
/// before the user approves it. Common whitespace (`\n`, `\r`, `\t`) and all
/// printable characters are preserved.
pub(super) fn sanitize_for_display(s: &str) -> String {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            // OSC: ESC ] ... (BEL | ST)
            r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)",
            // CSI: ESC [ params letter
            r"|\x1b\[[0-9;?]*[A-Za-z]",
            // Other single-char ESC sequences
            r"|\x1b[@-Z\\-_]",
            // Stray C0 control bytes (excluding \t \n \r) and DEL
            r"|[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]",
        ))
        .unwrap()
    });
    RE.replace_all(s, "").to_string()
}

#[cfg(test)]
mod sanitize_for_display_tests {
    use super::sanitize_for_display;

    #[test]
    fn strips_csi_color_sequences() {
        assert_eq!(sanitize_for_display("\x1b[31mrm\x1b[0m /tmp"), "rm /tmp");
    }

    #[test]
    fn strips_osc_clipboard_sequence() {
        // OSC 52 (clipboard) must not execute on display.
        assert_eq!(
            sanitize_for_display("\x1b]52;c;Zm1lbQ==\x07echo hi"),
            "echo hi"
        );
    }

    #[test]
    fn preserves_common_whitespace_and_plain_text() {
        assert_eq!(sanitize_for_display("a\tb\nc\rd"), "a\tb\nc\rd");
        assert_eq!(
            sanitize_for_display("systemctl restart nginx"),
            "systemctl restart nginx"
        );
    }
}

/// Read one byte directly from `fd`, bypassing `std::io::stdin()`.
///
/// `std::io::stdin()` wraps fd 0 in a process-global `BufReader`. Mixing it
/// with `select(fd)` can hide trailing bytes (for example the `\r` after `y`)
/// inside the buffer, where the readiness check cannot see them and a later
/// prompt consumes them as its own input. Approval reads and their drain must
/// observe the same kernel queue, so both operate on the raw fd.
/// Render markdown-formatted text to the terminal using richrs.
/// Print markdown with recording support.
pub(super) fn print_md_with_recording(
    text: &str,
    shared_recorder: &crate::recorder::SharedRecorder,
) {
    use crate::renderer::ShellRenderer;
    let mut renderer = ShellRenderer::new();
    renderer.set_shared_recorder(shared_recorder.clone());
    renderer.render_markdown(text);
}
/// Each variant appears with and without the leading login-shell dash.
pub(super) const SHELL_ERROR_PREFIXES: &[&str] = &[
    "-bash: ", "bash: ", "-ksh: ", "ksh: ", "-zsh: ", "zsh: ", "-ash: ", "ash: ", "-dash: ",
    "dash: ", "-fish: ", "fish: ", "-csh: ", "csh: ", "-tcsh: ", "tcsh: ", "-sh: ", "sh: ",
];

/// Extract the failed command from PTY output after a command error.
/// Strategy 1: Find the full command from the prompt line just before the
/// shell error (preserves pipes, args, etc.).
/// Strategy 2: Extract the command name from the shell error message.
pub(super) fn extract_failed_command(output: &str) -> String {
    static ANSI_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = ANSI_RE.get_or_init(|| regex::Regex::new(r"\x1b\[[0-9;?]*[a-zA-Z]").unwrap());
    let clean = re.replace_all(output, "").to_string();
    let lines: Vec<&str> = clean.lines().collect();

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let is_shell_error = SHELL_ERROR_PREFIXES
            .iter()
            .any(|prefix| trimmed.starts_with(prefix));

        if is_shell_error && i > 0 {
            // Look at the line before the error — it should be the prompt + command
            let prev = lines[i - 1].trim();
            // Extract command after the last "# " or "$ " (common prompt endings)
            if let Some(idx) = prev.rfind("# ") {
                let full_cmd = prev[idx + 2..].trim();
                if !full_cmd.is_empty() {
                    return full_cmd.to_string();
                }
            }
            if let Some(idx) = prev.rfind("$ ") {
                let full_cmd = prev[idx + 2..].trim();
                if !full_cmd.is_empty() {
                    return full_cmd.to_string();
                }
            }
        }
    }

    // Fallback: extract command name from the error message itself
    for line in lines.iter().rev() {
        let trimmed = line.trim();
        let rest = SHELL_ERROR_PREFIXES
            .iter()
            .find_map(|prefix| trimmed.strip_prefix(prefix));
        if let Some(rest) = rest {
            // Use rfind to get the LAST ": " — fish errors like
            // "Unknown command: foo" have multiple colons.
            if let Some(colon_pos) = rest.rfind(": ") {
                let cmd = rest[colon_pos + 2..].trim();
                if !cmd.is_empty() {
                    return cmd.to_string();
                }
            }
        }
    }
    "(remote command)".to_string()
}

pub(super) fn extract_bash_command(text: &str) -> Option<String> {
    let marker = "```bash";
    let start = text.find(marker)?;
    let content_start = start + marker.len();
    let content_end = text[content_start..].find("```")?;
    let cmd = text[content_start..content_start + content_end]
        .trim()
        .to_string();
    if cmd.is_empty() {
        None
    } else {
        Some(cmd)
    }
}
