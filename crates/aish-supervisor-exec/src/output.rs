use crate::{WorkerOutput, WORKER_OUTPUT_LINES};

/// Append `text` to a ticket's window buffer, stripping ANSI and collapsing
/// blank runs to a single separator line.
///
/// The window is a transcript, not a log: a code block, a list and a paragraph
/// are told apart by their blank lines, so dropping every one of them made the
/// output look like a wall of unrelated sentences. Consecutive blanks collapse
/// into one entry, and a separator is never doubled across two calls, so the
/// ring still spends its budget on content.
pub fn record_output(out: &WorkerOutput, ticket: &str, text: &str) {
    let mut guard = out.lock();
    let buf = guard.entry(ticket.to_string()).or_default();
    for line in text.split('\n') {
        let clean = strip_ansi(line).trim_end().to_string();
        if clean.is_empty() {
            // A blank line separates blocks; keep at most one, and never one
            // at the very start of a window.
            if buf.is_empty() || buf.back().is_some_and(|last| last.is_empty()) {
                continue;
            }
        }
        buf.push_back(clean);
        while buf.len() > WORKER_OUTPUT_LINES {
            buf.pop_front();
        }
    }
}

/// The first line of a prompt, trimmed, for the window's start marker.
pub fn first_line_of(text: &str) -> &str {
    text.lines().next().unwrap_or("").trim()
}

/// Whether a failed verification sends the ticket to the next rung.
///
/// A **refuted** claim escalates: the checker looked at the work and said it is
/// not there, so another agent may do it properly. An **unreadable** check does
/// not: it says nothing about the work at all. The checker may have run out of
/// its own turns, hit a provider error or answered in prose, and the external
/// agent in fact ran and reported.
///
/// Observed live: omp created and ran `/tmp/sv-b/greet.sh`
/// correctly; the checker was told to look only at the ticket's work directory,
/// spent its eight turns discovering the artifact was elsewhere, and answered
/// nothing. Treating that as a refutation escalated the same job to codex and
/// then to the built-in worker — three agents producing the same file, two of
/// them redoing work that already existed.
pub fn escalates_on_check(verdict: &aish_supervisor::Verdict) -> bool {
    matches!(verdict, aish_supervisor::Verdict::Refuted(_))
}

/// Whether a worker's answer is really an unexecuted tool call.
///
/// Some models occasionally answer with the call as text (`<bash>ls</bash>`)
/// instead of invoking the tool. Treating that as a successful result would
/// claim work that never happened, so it is detected and fails the turn.
pub fn looks_like_unescaped_tool_call(text: &str) -> bool {
    let trimmed = text.trim_start();
    // Named tools written as XML-ish tag text.
    const MARKERS: [&str; 5] = ["<bash>", "<grep", "<read_file", "<edit_file", "<agent>"];
    if MARKERS.iter().any(|marker| trimmed.starts_with(marker)) && !trimmed.contains("```") {
        return true;
    }
    // Wrapper formats some models emit when they cannot reach the tool API:
    // `<function_calls>`/`<invoke name=...>` and DeepSeek's `<｜｜DSML｜｜…>`
    // envelope. These carry a call that never ran, so they must not be reported
    // as an answer. Matched anywhere, not only at the start: the envelope is
    // usually preceded by a sentence.
    const ENVELOPES: [&str; 5] = [
        "<function_calls>",
        "<tool_calls>",
        "<invoke name=",
        // DeepSeek's call envelope, in either the ASCII or the full-width form.
        "DSML",
        "<｜｜DSML",
    ];
    ENVELOPES.iter().any(|marker| text.contains(marker))
}

/// Keep a failing report readable in one card row.
pub fn truncate_for_report(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = one_line.chars().take(160).collect();
    if one_line.chars().count() > 160 {
        out.push('…');
    }
    out
}

/// Make a ticket id safe as a single path component.
pub fn sanitize_ticket(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "ticket".to_string()
    } else {
        trimmed
    }
}

/// Which tool a worker should run with, given its own PTY.
///
/// Split out from the executor so the decision is testable without starting a
/// real bash process: a `bash` tool must be rebound to the worker's PTY,
/// everything else keeps whatever the parent allowed.
pub fn needs_own_pty(tool_name: &str, has_worker_pty: bool) -> bool {
    has_worker_pty && tool_name == "bash"
}

/// One line of tool arguments, truncated for a card.
///
/// The panel shows a row, not a diff: the full text stays in the audit trail
/// (`args_summary` is a summary by name), and 120 characters is what fits
/// beside a tool name and a risk tag.
pub fn summarize(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut summary: String = one_line.chars().take(120).collect();
    if one_line.chars().count() > 120 {
        summary.push('…');
    }
    summary
}

/// The same summary for a whole argument object, as callers that do hold the
/// JSON (a tool's own preflight) can use.
pub fn args_summary(args: &serde_json::Value) -> String {
    summarize(&args.to_string())
}

/// The session context depth in percent, for a session card.
///
/// Zero window means "not configured", which is reported as zero rather than a
/// division by zero: a card with an unknown meter is better than a panic in a
/// worker thread.
pub fn ctx_percent(estimate: u64, window: usize) -> u8 {
    if window == 0 {
        return 0;
    }
    let percent = estimate.saturating_mul(100) / window as u64;
    percent.min(100) as u8
}

/// Strip ANSI escape sequences (CSI/OSC/two-byte forms), keeping all other
/// bytes. The window is a plain-text log; a worker's colour and cursor moves
/// must not reach it.
pub(crate) fn strip_ansi(line: &str) -> String {
    if !line.as_bytes().contains(&0x1b) {
        return line.to_string();
    }
    strip_rest(line)
}

/// Remove every escape run in `line`.
fn strip_rest(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            // CSI: parameters then a final byte in @-~.
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else if i < bytes.len() && bytes[i] == b']' {
                // OSC: terminated by BEL or ST (ESC \).
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            } else if i < bytes.len() {
                // Two-byte escapes (ESC K, ESC (B …): drop the introducer and
                // one following byte for the intermediate forms.
                i += if bytes[i] == b'(' || bytes[i] == b')' {
                    2
                } else {
                    1
                };
            }
        } else {
            // Copy one UTF-8 character whole.
            let ch_len = utf8_len(bytes[i]);
            out.push_str(&line[i..i + ch_len]);
            i += ch_len;
        }
    }
    out
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}
