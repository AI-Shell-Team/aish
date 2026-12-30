use tracing::debug;

use super::ssh_output::{close_unclosed_heredoc, strip_ansi_and_prompt};

// ---- secret detection confirmation for SSH sessions ----

/// Render the warning + options + help into a byte buffer.
/// Returns the buffer and the exact number of `\r\n` sequences it contains,
/// which equals the number of cursor-up moves needed to return to the first row.
fn render_secret_confirmation(warning: &str, options: &[&str], cursor: usize) -> (Vec<u8>, usize) {
    let mut out = Vec::new();

    // Warning message — replace \n with \r\n for terminal correctness
    let warning_display = warning.replace('\n', "\r\n");
    out.extend_from_slice(warning_display.as_bytes());
    out.extend_from_slice(b"\r\n");

    // Options with cursor highlight (inquire-style)
    for (i, opt) in options.iter().enumerate() {
        if i == cursor {
            out.extend_from_slice(b"\x1b[36m> \x1b[1m");
        } else {
            out.extend_from_slice(b"  ");
        }
        out.extend_from_slice(opt.as_bytes());
        out.extend_from_slice(b"\x1b[0m\r\n");
    }

    // Help line (no trailing \r\n — cursor stays on this row)
    let esc_hint = aish_i18n::t("shell.security.secret.option_esc");
    out.extend_from_slice(b"\x1b[2m");
    out.extend_from_slice(esc_hint.as_bytes());
    out.extend_from_slice(b"\x1b[0m");

    // Count \r\n occurrences = exact up-movement needed from last row to first row
    let up_moves = out.windows(2).filter(|w| w == b"\r\n").count();

    (out, up_moves)
}

/// Choice for SSH secret dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SshSecretChoice {
    Redact,
    Allow,
    Abort,
}

/// Display a three-option secret dialog with up/down selection (SSH path).
pub(super) fn show_secret_dialog(warning: &str, stdin_fd: libc::c_int) -> SshSecretChoice {
    let option_redact = aish_i18n::t("shell.security.secret.redact");
    let option_allow = aish_i18n::t("shell.security.secret.allow");
    let option_abort = aish_i18n::t("shell.security.secret.abort");
    let options = [
        option_redact.as_str(),
        option_allow.as_str(),
        option_abort.as_str(),
    ];
    let choice_values = [
        SshSecretChoice::Redact,
        SshSecretChoice::Allow,
        SshSecretChoice::Abort,
    ];
    // Default cursor on "Redact" (index 0, safest)
    let mut cursor: usize = 0;

    let (buf, _) = render_secret_confirmation(warning, &options, cursor);
    unsafe {
        libc::write(
            libc::STDOUT_FILENO,
            buf.as_ptr() as *const libc::c_void,
            buf.len(),
        );
    }

    loop {
        match read_byte(stdin_fd) {
            Some(byte) => match byte {
                0x03 => {
                    unsafe {
                        libc::write(
                            libc::STDOUT_FILENO,
                            b"^C\r\n".as_ptr() as *const _,
                            b"^C\r\n".len(),
                        );
                    }
                    return SshSecretChoice::Abort;
                }
                0x1B => {
                    if stdin_poll(stdin_fd, 50_000) {
                        let next = read_byte(stdin_fd);
                        if next == Some(b'[') {
                            if let Some(final_byte) = consume_csi(stdin_fd) {
                                match final_byte {
                                    b'A' if cursor > 0 => {
                                        cursor = cursor.saturating_sub(1);
                                    }
                                    b'B' if cursor < options.len() - 1 => {
                                        cursor += 1;
                                    }
                                    _ => {}
                                }
                                let (buf, up) =
                                    render_secret_confirmation(warning, &options, cursor);
                                let mut redraw = Vec::new();
                                redraw
                                    .extend_from_slice(format!("\x1b[{}A\r\x1b[J", up).as_bytes());
                                redraw.extend_from_slice(&buf);
                                unsafe {
                                    libc::write(
                                        libc::STDOUT_FILENO,
                                        redraw.as_ptr() as *const libc::c_void,
                                        redraw.len(),
                                    );
                                }
                            }
                            continue;
                        }
                    }
                    unsafe {
                        libc::write(libc::STDOUT_FILENO, b"\r\n".as_ptr() as *const _, 2);
                    }
                    return SshSecretChoice::Abort;
                }
                b'\r' | b'\n' => {
                    unsafe {
                        libc::write(libc::STDOUT_FILENO, b"\r\n".as_ptr() as *const _, 2);
                    }
                    return choice_values[cursor];
                }
                _ => {}
            },
            None => return SshSecretChoice::Abort,
        }
    }
}

// ---- ask_user helpers for SSH sessions ----

/// Drain trailing bytes (e.g. `\n` or `\r`) from stdin after a single-byte
/// confirmation read so they don't leak into the next input cycle.
pub(super) fn drain_stdin_trailing(stdin_fd: libc::c_int, master_fd: libc::c_int) {
    // Drain up to 256 bytes with a 100ms timeout to handle cases where
    // the user typed ahead (e.g. started typing the next command while
    // the confirmation was being processed).
    //
    // Control characters (Ctrl+C, Ctrl+Z, Ctrl+\, Ctrl+D) are NOT drained:
    // they are written straight to `master_fd` so the remote PTY sees them
    // immediately. Otherwise a user who confirms a destructive command and
    // immediately hits Ctrl+C to abort would have the cancel silently
    // swallowed by this drain — the command runs anyway and the user has
    // to press Ctrl+C repeatedly while the remote ssh keeps retrying.
    let mut discard = [0u8; 256];
    loop {
        let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
        unsafe {
            libc::FD_ZERO(&mut rfds);
            libc::FD_SET(stdin_fd, &mut rfds);
        }
        let mut tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 100_000, // 100ms
        };
        let sel = unsafe {
            libc::select(
                stdin_fd + 1,
                &mut rfds,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut tv,
            )
        };
        if sel <= 0 {
            break;
        }
        let n = unsafe {
            libc::read(
                stdin_fd,
                discard.as_mut_ptr() as *mut libc::c_void,
                discard.len(),
            )
        };
        if n <= 0 {
            break;
        }
        let n = n as usize;
        for &b in &discard[..n] {
            if matches!(b, 0x03 | 0x1a | 0x1c | 0x04) {
                // Forward control characters straight to the PTY so the
                // remote has a chance to react before the queued command.
                unsafe {
                    libc::write(master_fd, &b as *const u8 as *const libc::c_void, 1);
                }
            }
        }
        if n < discard.len() {
            break;
        }
    }
}

/// Truncate a string to `max` bytes, respecting UTF-8 boundaries.
fn truncate_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Keep only the last `max` bytes of `buf`, cutting on a UTF-8 char
/// boundary and, when possible, at a line start.
///
/// The line-start snap serves the line-anchored consumers of these
/// buffers (`scan_output_for_ssh_success` and friends): a truncated
/// half-line at the head could never match anyway. The snap is capped at
/// `MAX_LINE_OVERSHOOT` bytes so the kept tail is hard-bounded by
/// `max + MAX_LINE_OVERSHOOT` regardless of how long a single line the
/// remote emits (a giant unterminated MOTD line must not balloon the
/// buffer). When the snap would exceed the cap, the char-boundary cut is
/// used instead and the head line stays split — the consumer merely
/// misses one unmatchable line.
///
/// `String::split_off` panics on a non-boundary index, which is exactly
/// what happened when multi-byte output (e.g. a Chinese MOTD) straddled
/// the old `buf.len() - 8 * 1024` cut (issue #497).
pub(super) fn truncate_to_tail(buf: &mut String, max: usize) {
    const MAX_LINE_OVERSHOOT: usize = 4 * 1024;
    if buf.len() <= max {
        return;
    }
    let mut start = buf.len() - max;
    while start > 0 && !buf.is_char_boundary(start) {
        start -= 1;
    }
    if let Some(pos) = buf[..start].rfind('\n') {
        let line_start = pos + 1;
        if buf.len() - line_start <= max + MAX_LINE_OVERSHOOT {
            start = line_start;
        }
    }
    let mut truncated = buf.split_off(start);
    std::mem::swap(&mut truncated, buf);
}

/// Debug helper: describe the answer kind without exposing the value.
fn answer_kind(answer: &crate::AskUserAnswer) -> &'static str {
    match answer {
        crate::AskUserAnswer::Response(_) => "Response",
        crate::AskUserAnswer::Cancelled => "Cancelled",
    }
}

/// How many lines the ask_user display occupies (so we can erase/redraw).
fn count_display_lines(request: &crate::AskUserRequest) -> usize {
    let mut lines = 1; // Header
    if request.kind == "choice_or_text" {
        if let Some(ref options) = request.options {
            lines += options.len() + 1; // options + custom input
        }
    }
    if request.default.is_some() {
        lines += 1;
    }
    lines += 1; // Help line
                // Prompt line "> " only for text_input mode
    if request.kind != "choice_or_text" {
        lines += 1;
    }
    lines
}

/// Erase the current ask_user display and redraw with the cursor at
/// `cursor` (only meaningful for choice_or_text).
fn redraw_ask_user(request: &crate::AskUserRequest, prev_lines: usize, cursor: usize) {
    let mut out = Vec::new();

    // Move up and clear
    if prev_lines > 0 {
        out.extend_from_slice(format!("\x1b[{}A", prev_lines).as_bytes());
    }
    out.extend_from_slice(b"\x1b[J"); // Clear from cursor to end of screen

    // Header — match local aish's inquire style
    out.extend_from_slice(b"\x1b[36m? \x1b[1m");
    if let Some(ref title) = request.title {
        out.extend_from_slice(title.as_bytes());
        out.extend_from_slice(b": ");
    }
    out.extend_from_slice(request.prompt.as_bytes());
    out.extend_from_slice(b"\x1b[0m\r\n");

    // Options with cursor highlight for choice_or_text
    if request.kind == "choice_or_text" {
        if let Some(ref options) = request.options {
            for (i, opt) in options.iter().enumerate() {
                // Use inquire-style cursor: ">" for selected, " " for others
                if i == cursor {
                    out.extend_from_slice(b"\x1b[36m> \x1b[1m");
                } else {
                    out.extend_from_slice(b"  ");
                }
                out.extend_from_slice(opt.label.as_bytes());
                if let Some(ref desc) = opt.description {
                    out.extend_from_slice(format!(" - {}", desc).as_bytes());
                }
                out.extend_from_slice(b"\x1b[0m\r\n");
            }
            // Custom input entry at the bottom — same label as local aish
            let custom_label = aish_i18n::t("shell.session.ask_user.custom_input_label");
            if cursor == options.len() {
                out.extend_from_slice(b"\x1b[36m> \x1b[1m");
            } else {
                out.extend_from_slice(b"  ");
            }
            out.extend_from_slice(format!("({})", custom_label).as_bytes());
            out.extend_from_slice(b"\x1b[0m\r\n");
        }
    }

    // Default hint — match local aish's [default: xxx] format
    if let Some(ref default) = request.default {
        let default_hint = aish_i18n::t_with_args("shell.session.ask_user.default_hint", &{
            let mut m = std::collections::HashMap::new();
            m.insert("default".to_string(), default.clone());
            m
        });
        out.extend_from_slice(b"\x1b[2m");
        out.extend_from_slice(default_hint.as_bytes());
        out.extend_from_slice(b"\x1b[0m\r\n");
    }

    // Help message — match local aish's style
    if request.allow_cancel {
        let help = aish_i18n::t("shell.session.ask_user.help_with_cancel");
        out.extend_from_slice(b"\x1b[2m");
        out.extend_from_slice(help.as_bytes());
        out.extend_from_slice(b"\x1b[0m\r\n");
    } else {
        let help = aish_i18n::t("shell.session.ask_user.help_no_cancel");
        out.extend_from_slice(b"\x1b[2m");
        out.extend_from_slice(help.as_bytes());
        out.extend_from_slice(b"\x1b[0m\r\n");
    }

    // Prompt (only for text_input mode)
    if request.kind != "choice_or_text" {
        out.extend_from_slice(b"\x1b[33m> \x1b[0m");
    }

    unsafe {
        libc::write(
            libc::STDOUT_FILENO,
            out.as_ptr() as *const libc::c_void,
            out.len(),
        );
    }
}

/// Initial display — ensure we start on a fresh line.
fn display_ask_user(request: &crate::AskUserRequest) {
    // Move to a new line to avoid garbling with previous AI output
    unsafe {
        libc::write(
            libc::STDOUT_FILENO,
            b"\r\n".as_ptr() as *const libc::c_void,
            2,
        );
    }
    redraw_ask_user(request, 0, 0);
}
/// Display a yellow warning and prompt `[y/N]`, then read one raw key.
/// Returns `true` only when the user presses `y` or `Y`.
pub(super) fn read_confirm_raw(
    stdin_fd: libc::c_int,
    master_fd: libc::c_int,
    reason: &str,
) -> bool {
    let msg = format!(
        "\r\n\x1b[33m{}\x1b[0m\r\n{} [y/N] ",
        reason,
        aish_i18n::t("shell.security.input_guard.confirm.execute")
    );
    unsafe {
        libc::write(libc::STDOUT_FILENO, msg.as_ptr() as *const _, msg.len());
    }
    let result = match read_byte(stdin_fd) {
        Some(b'y' | b'Y') => {
            unsafe {
                libc::write(libc::STDOUT_FILENO, b"y\r\n".as_ptr() as *const _, 3);
            }
            true
        }
        Some(0x03) => {
            // Ctrl+C
            unsafe {
                libc::write(libc::STDOUT_FILENO, b"^C\r\n".as_ptr() as *const _, 4);
            }
            false
        }
        Some(0x1b) => {
            // ESC could be a standalone keypress (cancel) or the start
            // of a CSI sequence (arrow keys, etc.).  Poll briefly: if no
            // more bytes arrive within 10ms, it was a standalone ESC.
            if stdin_poll(stdin_fd, 10_000) {
                if let Some(next) = read_byte(stdin_fd) {
                    if next == b'[' {
                        let _ = consume_csi(stdin_fd);
                    }
                }
            }
            false
        }
        Some(_) => {
            // Any other key (n, Enter, etc.) → reject
            unsafe {
                libc::write(libc::STDOUT_FILENO, b"n\r\n".as_ptr() as *const _, 3);
            }
            false
        }
        None => false,
    };
    // Drain any trailing typeahead (e.g. user typed `y<Enter>` — the
    // Enter would otherwise be forwarded to the remote PTY as the
    // start of a new command). Control characters are forwarded to
    // the PTY by the helper instead of being drained.
    drain_stdin_trailing(stdin_fd, master_fd);
    result
}

/// Screen an AI-injected or BashExec command via InputGuard before it
/// reaches the remote PTY. Returns true when the command may proceed
/// (Allow, or Confirm/Unknown that the user explicitly acknowledged);
/// false when the command is blocked or the user declined.
///
/// `placeholder_cmd` is the command WITH secret placeholders still in
/// place — screening this form keeps real secret values out of any
/// InputGuard display message.
pub(super) fn screen_injected_command(
    interceptor: &crate::SessionInterceptor,
    stdin_fd: libc::c_int,
    master_fd: libc::c_int,
    placeholder_cmd: &str,
) -> bool {
    use aish_security::input_guard::InputVerdict;
    let verdict = interceptor.screen_command(placeholder_cmd);
    match &verdict {
        InputVerdict::Allow => true,
        InputVerdict::Block { .. } => {
            let msg = format!("\r\n\x1b[31m{}\x1b[0m\r\n", verdict.format_display());
            unsafe {
                libc::write(
                    libc::STDOUT_FILENO,
                    msg.as_ptr() as *const libc::c_void,
                    msg.len(),
                );
            }
            false
        }
        InputVerdict::Confirm { .. } | InputVerdict::Unknown { .. } => {
            read_confirm_raw(stdin_fd, master_fd, &verdict.format_display())
        }
    }
}

/// Read one raw byte from stdin with EINTR retry.
/// Returns the byte on success, or None on EOF/error.
fn read_byte(stdin_fd: libc::c_int) -> Option<u8> {
    loop {
        let mut byte = [0u8; 1];
        let n = unsafe { libc::read(stdin_fd, byte.as_mut_ptr() as *mut libc::c_void, 1) };
        match n {
            1 => return Some(byte[0]),
            -1 => {
                let errno = unsafe { *libc::__errno_location() };
                if errno == libc::EINTR {
                    continue;
                }
                debug!("read_byte: error, errno={}", errno);
                return None;
            }
            0 => {
                debug!("read_byte: EOF");
                return None;
            }
            _ => {
                debug!("read_byte: unexpected return {}", n);
                continue;
            }
        }
    }
}

/// Check whether stdin has data available within `timeout_us` microseconds.
fn stdin_poll(stdin_fd: libc::c_int, timeout_us: i64) -> bool {
    let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
    unsafe {
        libc::FD_ZERO(&mut rfds);
        libc::FD_SET(stdin_fd, &mut rfds);
    }
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: timeout_us as _,
    };
    let sel = unsafe {
        libc::select(
            stdin_fd + 1,
            &mut rfds,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut tv,
        )
    };
    sel > 0
}

/// Consume a CSI escape sequence (already read `\x1b[`).
/// CSI format: parameters (0x30-0x3F)* intermediate (0x20-0x2F)* final (0x40-0x7E)
/// Returns the final byte (e.g. 'A' for up arrow) or None on error.
fn consume_csi(stdin_fd: libc::c_int) -> Option<u8> {
    loop {
        match read_byte(stdin_fd) {
            Some(b) if (0x40..=0x7E).contains(&b) => return Some(b),
            Some(_) => continue, // parameter or intermediate byte
            None => return None,
        }
    }
}

/// Read a line of user input in raw mode with escape-sequence handling.
/// For choice_or_text: up/down arrows navigate options (including custom
/// input slot at the bottom), Enter selects. Typing text switches to
/// custom input mode.
/// For text_input: normal text editing, Enter submits.
/// Ctrl+C always cancels. Esc cancels only if allow_cancel is true.
fn read_line_from_stdin_raw(
    stdin_fd: libc::c_int,
    request: &crate::AskUserRequest,
) -> crate::AskUserAnswer {
    let is_choice = request.kind == "choice_or_text";
    let num_options = request.options.as_ref().map_or(0, |o| o.len());
    let has_options = is_choice && num_options > 0;
    // Total selectable slots: options + 1 custom-input slot
    let total_slots = if has_options { num_options + 1 } else { 0 };

    // For choice mode, track cursor position
    let mut cursor: usize = 0;
    let mut text_buf: Vec<u8> = Vec::new();

    loop {
        match read_byte(stdin_fd) {
            Some(byte) => match byte {
                // Ctrl+C → always cancel
                0x03 => {
                    unsafe {
                        libc::write(
                            libc::STDOUT_FILENO,
                            b"^C\r\n".as_ptr() as *const _,
                            b"^C\r\n".len(),
                        );
                    }
                    return crate::AskUserAnswer::Cancelled;
                }
                // Enter → submit
                b'\r' | b'\n' => {
                    // After printing \r\n the cursor is one line below the
                    // display.  prev_lines must account for the full display
                    // height so redraw can move back to the header line.
                    let prev = count_display_lines(request) + 1; // +1 for the \r\n
                    unsafe {
                        libc::write(libc::STDOUT_FILENO, b"\r\n".as_ptr() as *const _, 2);
                    }
                    // If user typed text, treat as custom input
                    if !text_buf.is_empty() {
                        let text = String::from_utf8_lossy(&text_buf).to_string();
                        let trimmed = text.trim().to_string();
                        if trimmed.is_empty() {
                            // Empty after trim — treat like empty
                            if let Some(ref default) = request.default {
                                return crate::AskUserAnswer::Response(default.clone());
                            }
                            if request.allow_cancel {
                                return crate::AskUserAnswer::Cancelled;
                            }
                            // Required — redisplay and loop
                            redraw_ask_user(request, prev, cursor);
                            text_buf.clear();
                            continue;
                        }
                        if trimmed.len() < request.min_length {
                            let min_len_msg = aish_i18n::t_with_args(
                                "shell.session.ask_user.min_length_error",
                                &{
                                    let mut m = std::collections::HashMap::new();
                                    m.insert("min".to_string(), request.min_length.to_string());
                                    m
                                },
                            );
                            let msg = format!("\x1b[31m{}\x1b[0m\r\n", min_len_msg);
                            unsafe {
                                libc::write(
                                    libc::STDOUT_FILENO,
                                    msg.as_ptr() as *const libc::c_void,
                                    msg.len(),
                                );
                            }
                            redraw_ask_user(request, prev, cursor);
                            text_buf.clear();
                            continue;
                        }
                        return crate::AskUserAnswer::Response(trimmed);
                    }
                    // No text typed — select by cursor position
                    if has_options {
                        if cursor < num_options {
                            // Regular option selected
                            let value = request.options.as_ref().unwrap()[cursor].value.clone();
                            return crate::AskUserAnswer::Response(value);
                        } else {
                            // Custom-input slot selected with no text —
                            // stay in input mode (same as local AskUserTool
                            // which goes back to select on empty input)
                            redraw_ask_user(request, prev, cursor);
                            continue;
                        }
                    }
                    // text_input mode with empty input
                    if let Some(ref default) = request.default {
                        return crate::AskUserAnswer::Response(default.clone());
                    }
                    if request.allow_cancel {
                        return crate::AskUserAnswer::Cancelled;
                    }
                    // Required — redisplay and loop
                    redraw_ask_user(request, prev, cursor);
                    continue;
                }
                // Backspace / Delete
                0x7F | 0x08 => {
                    if !text_buf.is_empty() {
                        // Pop trailing UTF-8 continuation bytes, then leader
                        while text_buf.last().is_some_and(|b| b & 0xC0 == 0x80) {
                            text_buf.pop();
                        }
                        let leader = text_buf.pop().unwrap();
                        // Display width: ASCII=1, 2-byte=1, 3-byte(CJK)=2, 4-byte=2
                        let width = if leader < 0x80 || leader & 0xE0 == 0xC0 {
                            1
                        } else {
                            2
                        };
                        let erase = format!(
                            "{}{}{}",
                            "\x08".repeat(width),
                            " ".repeat(width),
                            "\x08".repeat(width),
                        );
                        unsafe {
                            libc::write(
                                libc::STDOUT_FILENO,
                                erase.as_ptr() as *const _,
                                erase.len(),
                            );
                        }
                    }
                }
                // Escape — could be standalone Esc or start of escape sequence
                0x1B => {
                    // Use 100ms timeout: long enough to cover SSH network
                    // latency (direction keys arrive as ESC [ A in separate
                    // packets) while still allowing standalone ESC to cancel.
                    if stdin_poll(stdin_fd, 100_000) {
                        // Escape sequence — read next byte
                        match read_byte(stdin_fd) {
                            Some(b'[') => {
                                // CSI sequence
                                match consume_csi(stdin_fd) {
                                    Some(b'A') | Some(b'k') if total_slots > 0 => {
                                        // Up arrow — navigate in choice mode
                                        if cursor > 0 {
                                            cursor -= 1;
                                        } else {
                                            cursor = total_slots - 1;
                                        }
                                        // Clear text buffer when navigating
                                        if !text_buf.is_empty() {
                                            let erase = "\x08".repeat(text_buf.len())
                                                + &" ".repeat(text_buf.len())
                                                + &"\x08".repeat(text_buf.len());
                                            unsafe {
                                                libc::write(
                                                    libc::STDOUT_FILENO,
                                                    erase.as_ptr() as *const _,
                                                    erase.len(),
                                                );
                                            }
                                            text_buf.clear();
                                        }
                                        let prev = if request.kind == "choice_or_text" {
                                            count_display_lines(request)
                                        } else {
                                            count_display_lines(request).saturating_sub(1)
                                        };
                                        redraw_ask_user(request, prev, cursor);
                                    }
                                    Some(b'B') | Some(b'j') if total_slots > 0 => {
                                        // Down arrow — navigate in choice mode
                                        if cursor + 1 < total_slots {
                                            cursor += 1;
                                        } else {
                                            cursor = 0;
                                        }
                                        if !text_buf.is_empty() {
                                            let erase = "\x08".repeat(text_buf.len())
                                                + &" ".repeat(text_buf.len())
                                                + &"\x08".repeat(text_buf.len());
                                            unsafe {
                                                libc::write(
                                                    libc::STDOUT_FILENO,
                                                    erase.as_ptr() as *const _,
                                                    erase.len(),
                                                );
                                            }
                                            text_buf.clear();
                                        }
                                        let prev = if request.kind == "choice_or_text" {
                                            count_display_lines(request)
                                        } else {
                                            count_display_lines(request).saturating_sub(1)
                                        };
                                        redraw_ask_user(request, prev, cursor);
                                    }
                                    _ => {
                                        // Other CSI sequences (Home, End, PgUp, etc.) — ignore
                                    }
                                }
                            }
                            Some(b'O') => {
                                // SS3 sequence (F-keys, etc.) — consume final byte and ignore
                                let _ = read_byte(stdin_fd);
                            }
                            Some(_) => {
                                // Other escape sequences — ignore
                            }
                            None => {
                                // Incomplete sequence — treat as Esc
                                if request.allow_cancel {
                                    unsafe {
                                        libc::write(
                                            libc::STDOUT_FILENO,
                                            b"\r\n".as_ptr() as *const _,
                                            2,
                                        );
                                    }
                                    return crate::AskUserAnswer::Cancelled;
                                }
                                // Not allowed to cancel — ignore
                            }
                        }
                    } else {
                        // Standalone Escape
                        if request.allow_cancel {
                            unsafe {
                                libc::write(libc::STDOUT_FILENO, b"\r\n".as_ptr() as *const _, 2);
                            }
                            return crate::AskUserAnswer::Cancelled;
                        }
                        // Not allowed to cancel — ignore
                    }
                }
                // Normal byte — typing text automatically switches to custom input
                _ => {
                    text_buf.push(byte);
                    // Echo
                    unsafe {
                        libc::write(
                            libc::STDOUT_FILENO,
                            &byte as *const u8 as *const libc::c_void,
                            1,
                        );
                    }
                }
            },
            None => {
                // EOF or error
                return crate::AskUserAnswer::Cancelled;
            }
        }
    }
}

/// Handle an ask_user interaction: display question, read answer, wait for
/// next LLM event.  Sets `pending_response` with the final AI response (or
/// None if the LLM finished without further action).
/// Returns `true` if the user pressed Ctrl+C (hard abort requested).
pub(super) fn handle_ask_user_interaction(
    request: crate::AskUserRequest,
    channel: crate::AskUserChannel,
    stdin_fd: libc::c_int,
    master_fd: libc::c_int,
    pending_response: &mut Option<crate::AiResponse>,
    interceptor: &crate::SessionInterceptor,
) -> bool {
    debug!(
        "handle_ask_user: kind={}, prompt={}",
        request.kind, request.prompt
    );

    // Show tool indicator matching local aish style
    let args_preview = match request.kind.as_str() {
        "choice_or_text" => {
            let n = request.options.as_ref().map_or(0, |o| o.len());
            let mut m = std::collections::HashMap::new();
            m.insert(
                "prompt".to_string(),
                truncate_str(&request.prompt, 60).to_string(),
            );
            m.insert("count".to_string(), n.to_string());
            aish_i18n::t_with_args("shell.session.ask_user.choice_preview", &m)
        }
        _ => {
            let mut m = std::collections::HashMap::new();
            m.insert(
                "prompt".to_string(),
                truncate_str(&request.prompt, 80).to_string(),
            );
            aish_i18n::t_with_args("shell.session.ask_user.text_preview", &m)
        }
    };
    let mut tool_args = std::collections::HashMap::new();
    tool_args.insert("preview".to_string(), args_preview);
    let tool_line = format!(
        "\x1b[36m{}\x1b[0m\r\n",
        aish_i18n::t_with_args("shell.session.ask_user.tool_banner", &tool_args)
    );
    unsafe {
        libc::write(
            libc::STDOUT_FILENO,
            tool_line.as_ptr() as *const libc::c_void,
            tool_line.len(),
        );
    }

    display_ask_user(&request);
    let answer = read_line_from_stdin_raw(stdin_fd, &request);
    debug!("handle_ask_user: got answer {:?}", answer_kind(&answer));

    if channel.answer_sender.send(answer).is_err() {
        debug!("handle_ask_user: answer channel closed");
        return false;
    }

    // Wait for next event from LLM, forwarding PTY output meanwhile.
    loop {
        match channel.event_receiver.try_recv() {
            Ok(crate::AiEvent::Done(resp)) => {
                debug!("handle_ask_user: LLM done, has_command={}", resp.is_some());
                *pending_response = resp;
                break;
            }
            Ok(crate::AiEvent::AskUser(next_req)) => {
                debug!(
                    "handle_ask_user: follow-up ask_user, prompt={}",
                    next_req.prompt
                );
                display_ask_user(&next_req);
                let answer = read_line_from_stdin_raw(stdin_fd, &next_req);
                debug!(
                    "handle_ask_user: follow-up answer {:?}",
                    answer_kind(&answer)
                );
                if channel.answer_sender.send(answer).is_err() {
                    break;
                }
                continue;
            }
            Ok(crate::AiEvent::BashExec {
                command,
                output_sender,
            }) => {
                debug!("handle_ask_user: follow-up bash_exec, cmd={}", command);
                // Show tool indicator and confirmation, then execute inline.
                let tool_text = aish_i18n::t_with_args("shell.session.tool_bash", &{
                    let mut m = std::collections::HashMap::new();
                    m.insert("command".to_string(), command.clone());
                    m
                });
                let tool_line = format!("\x1b[36m{}\x1b[0m\r\n", tool_text);
                unsafe {
                    libc::write(
                        libc::STDOUT_FILENO,
                        tool_line.as_ptr() as *const libc::c_void,
                        tool_line.len(),
                    );
                }
                let confirm = format!(
                    "\x1b[33m{}\x1b[0m ",
                    aish_i18n::t("shell.session.confirm_execute")
                );
                unsafe {
                    libc::write(
                        libc::STDOUT_FILENO,
                        confirm.as_ptr() as *const libc::c_void,
                        confirm.len(),
                    );
                }
                let mut ans = [0u8; 1];
                let mut hard_abort = false;
                let approved =
                    match unsafe { libc::read(stdin_fd, ans.as_mut_ptr() as *mut libc::c_void, 1) }
                    {
                        1 => {
                            // Ctrl+C: hard abort
                            if ans[0] == 0x03 {
                                unsafe {
                                    libc::write(
                                        libc::STDOUT_FILENO,
                                        b"^C\r\n".as_ptr() as *const libc::c_void,
                                        4,
                                    );
                                }
                                drain_stdin_trailing(stdin_fd, master_fd);
                                hard_abort = true;
                                false
                            } else {
                                let echo = if ans[0] == b'y'
                                    || ans[0] == b'Y'
                                    || ans[0] == b'\r'
                                    || ans[0] == b'\n'
                                {
                                    b"y\r\n"
                                } else {
                                    b"n\r\n"
                                };
                                unsafe {
                                    libc::write(
                                        libc::STDOUT_FILENO,
                                        echo.as_ptr() as *const libc::c_void,
                                        echo.len(),
                                    );
                                }
                                drain_stdin_trailing(stdin_fd, master_fd);
                                ans[0] == b'y'
                                    || ans[0] == b'Y'
                                    || ans[0] == b'\r'
                                    || ans[0] == b'\n'
                            }
                        }
                        _ => false,
                    };
                if approved {
                    // InputGuard: BashExec commands must clear the same
                    // safety gate as user-typed ones. If blocked or the
                    // user declines the InputGuard confirmation, return
                    // an aborted result so the AI sees a clean response
                    // and the caller stops further tool chaining.
                    if !screen_injected_command(interceptor, stdin_fd, master_fd, &command) {
                        let cancel_msg = format!(
                            "\x1b[33m{}\x1b[0m\r\n",
                            aish_i18n::t("shell.command_cancelled")
                        );
                        unsafe {
                            libc::write(
                                libc::STDOUT_FILENO,
                                cancel_msg.as_ptr() as *const libc::c_void,
                                cancel_msg.len(),
                            );
                        }
                        let _ = output_sender.send(crate::session_interceptor::BashExecResult {
                            output: format!("(cancelled: {})", command),
                        });
                        return true;
                    }
                    // Show "Running..." feedback
                    let running_msg = format!(
                        "\x1b[90m{}\x1b[0m\r\n",
                        aish_i18n::t("shell.session.running")
                    );
                    unsafe {
                        libc::write(
                            libc::STDOUT_FILENO,
                            running_msg.as_ptr() as *const libc::c_void,
                            running_msg.len(),
                        );
                    }
                    let safe_cmd = close_unclosed_heredoc(&command);
                    let mut inject = safe_cmd.as_bytes().to_vec();
                    inject.push(b'\r');
                    unsafe {
                        libc::write(
                            master_fd,
                            inject.as_ptr() as *const libc::c_void,
                            inject.len(),
                        );
                    }
                    // Wait for command output. Long-running commands are
                    // supported — prompt detection fires quickly when the
                    // shell returns to an idle prompt, otherwise a 5 s grace
                    // period is used. The user can interrupt with Ctrl+C.
                    let mut captured = Vec::new();
                    let mut idle_count: u32 = 0;
                    let mut prompt_seen = false;
                    const BASH_EXEC_PROMPT_IDLE: u32 = 10; // 500 ms after prompt
                    const BASH_EXEC_GRACE_IDLE: u32 = 100; // 5 s without prompt
                    let max_fd = master_fd.max(stdin_fd);
                    loop {
                        let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
                        unsafe {
                            libc::FD_ZERO(&mut rfds);
                            libc::FD_SET(master_fd, &mut rfds);
                            libc::FD_SET(stdin_fd, &mut rfds);
                        }
                        let mut tv = libc::timeval {
                            tv_sec: 0,
                            tv_usec: 50_000,
                        };
                        let sel = unsafe {
                            libc::select(
                                max_fd + 1,
                                &mut rfds,
                                std::ptr::null_mut(),
                                std::ptr::null_mut(),
                                &mut tv,
                            )
                        };
                        // Check stdin for Ctrl+C
                        if sel > 0 && unsafe { libc::FD_ISSET(stdin_fd, &rfds) } {
                            let mut tmp = [0u8; 1];
                            if unsafe {
                                libc::read(stdin_fd, tmp.as_mut_ptr() as *mut libc::c_void, 1)
                            } == 1
                                && tmp[0] == 0x03
                            {
                                unsafe {
                                    libc::write(
                                        master_fd,
                                        b"\x03".as_ptr() as *const libc::c_void,
                                        1,
                                    );
                                }
                                hard_abort = true;
                                break;
                            }
                        }
                        if sel > 0 && unsafe { libc::FD_ISSET(master_fd, &rfds) } {
                            let mut tmp = [0u8; 4096];
                            match unsafe {
                                libc::read(
                                    master_fd,
                                    tmp.as_mut_ptr() as *mut libc::c_void,
                                    tmp.len(),
                                )
                            } {
                                n if n > 0 => {
                                    let data = &tmp[..n as usize];
                                    captured.extend_from_slice(data);
                                    unsafe {
                                        libc::write(
                                            libc::STDOUT_FILENO,
                                            data.as_ptr() as *const libc::c_void,
                                            data.len(),
                                        );
                                    }
                                    // Detect shell prompt to end capture quickly
                                    if !prompt_seen && data.len() >= 2 {
                                        let tail = &data[data.len().saturating_sub(4)..];
                                        if tail.ends_with(b"# ")
                                            || tail.ends_with(b"$ ")
                                            || tail.ends_with(b"#\r")
                                            || tail.ends_with(b"$\r")
                                        {
                                            prompt_seen = true;
                                        }
                                    }
                                    idle_count = 0;
                                }
                                _ => break,
                            }
                        } else {
                            idle_count += 1;
                            let threshold = if prompt_seen {
                                BASH_EXEC_PROMPT_IDLE
                            } else {
                                BASH_EXEC_GRACE_IDLE
                            };
                            if idle_count >= threshold {
                                break;
                            }
                        }
                    }
                    if hard_abort {
                        // Ctrl+C during execution — cancel all tool chaining
                        let cancel_msg = format!(
                            "\x1b[33m{}\x1b[0m\r\n",
                            aish_i18n::t("shell.command_cancelled")
                        );
                        unsafe {
                            libc::write(
                                libc::STDOUT_FILENO,
                                cancel_msg.as_ptr() as *const libc::c_void,
                                cancel_msg.len(),
                            );
                        }
                        let _ = output_sender.send(crate::session_interceptor::BashExecResult {
                            output: format!("(cancelled: {})", command),
                        });
                        return true;
                    }
                    let output = String::from_utf8_lossy(&captured).to_string();
                    let clean = strip_ansi_and_prompt(&output);

                    let _ = output_sender
                        .send(crate::session_interceptor::BashExecResult { output: clean });
                } else if hard_abort {
                    // Ctrl+C hard abort: signal caller to stop all tool chaining
                    let cancel_msg = format!(
                        "\x1b[33m{}\x1b[0m\r\n",
                        aish_i18n::t("shell.command_cancelled")
                    );
                    unsafe {
                        libc::write(
                            libc::STDOUT_FILENO,
                            cancel_msg.as_ptr() as *const libc::c_void,
                            cancel_msg.len(),
                        );
                    }
                    let _ = output_sender.send(crate::session_interceptor::BashExecResult {
                        output: format!("(cancelled: {})", command),
                    });
                    return true;
                } else {
                    let cancel_msg = format!(
                        "\x1b[33m{}\x1b[0m\r\n",
                        aish_i18n::t("shell.command_cancelled")
                    );
                    unsafe {
                        libc::write(
                            libc::STDOUT_FILENO,
                            cancel_msg.as_ptr() as *const libc::c_void,
                            cancel_msg.len(),
                        );
                    }
                    let _ = output_sender.send(crate::session_interceptor::BashExecResult {
                        output: format!("(cancelled: {})", command),
                    });
                }
                continue;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                // Forward PTY output while waiting for LLM.
                // Also monitor stdin for Ctrl+C cancellation.
                let max_fd = master_fd.max(stdin_fd);
                let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
                unsafe {
                    libc::FD_ZERO(&mut rfds);
                    libc::FD_SET(master_fd, &mut rfds);
                    libc::FD_SET(stdin_fd, &mut rfds);
                }
                let mut tv = libc::timeval {
                    tv_sec: 0,
                    tv_usec: 50_000, // 50ms
                };
                let sel = unsafe {
                    libc::select(
                        max_fd + 1,
                        &mut rfds,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        &mut tv,
                    )
                };
                // Check stdin for Ctrl+C
                if sel > 0 && unsafe { libc::FD_ISSET(stdin_fd, &rfds) } {
                    let mut tmp = [0u8; 1];
                    if unsafe { libc::read(stdin_fd, tmp.as_mut_ptr() as *mut libc::c_void, 1) }
                        == 1
                        && tmp[0] == 0x03
                    {
                        unsafe {
                            libc::write(master_fd, b"\x03".as_ptr() as *const libc::c_void, 1);
                        }
                        // Signal the LLM thread to stop
                        let cancel_msg = format!(
                            "\x1b[33m{}\x1b[0m\r\n",
                            aish_i18n::t("shell.command_cancelled")
                        );
                        unsafe {
                            libc::write(
                                libc::STDOUT_FILENO,
                                cancel_msg.as_ptr() as *const libc::c_void,
                                cancel_msg.len(),
                            );
                        }
                        return true;
                    }
                }
                if sel > 0 && unsafe { libc::FD_ISSET(master_fd, &rfds) } {
                    let mut tmp = [0u8; 4096];
                    match unsafe {
                        libc::read(master_fd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len())
                    } {
                        n if n > 0 => unsafe {
                            libc::write(
                                libc::STDOUT_FILENO,
                                tmp.as_ptr() as *const libc::c_void,
                                n as usize,
                            );
                        },
                        _ => {}
                    }
                }
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
        }
    }
    false
}

#[cfg(test)]
mod tests;
