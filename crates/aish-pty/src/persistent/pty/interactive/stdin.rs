//! Stdin event loop for interactive commands (key forwarding, input guard,
//! AI/status triggers, and nested SSH detection from keystrokes).

use std::sync::{Arc, Mutex};
use std::time::Instant;

use tracing::debug;

use super::super::super::child::is_session_command;
use super::super::super::dialogs::{read_confirm_raw, show_secret_dialog, SshSecretChoice};
use super::super::super::remote::{
    handle_dossier_command, inject_ssh_connect_timeout, parse_ssh_command, SshCommandInfo,
    DEFAULT_SSH_CONNECT_TIMEOUT,
};
use super::super::super::ssh_output::extract_isearch_command;
use super::super::io::execute_remote_command;
use super::super::PersistentPty;
use super::FOLLOWUP_INTERRUPT_GRACE;

/// Read and process a batch of stdin bytes. Returns true when the caller
/// should restart the main select loop (non-session passthrough path).
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_stdin_batch(
    pty: &PersistentPty,
    stdin_fd: libc::c_int,
    is_session: bool,
    stream_filter: &mut crate::term_stream::TerminalStreamFilter,
    idle_poll_count: &mut u32,
    write_buf: &mut Vec<u8>,
    interceptor: &mut crate::SessionInterceptor,
    stdin_shadow: &mut Vec<u8>,
    show: &dyn Fn(&str),
    skip_leading_newline: &mut bool,
    remote_info_for_probe: &mut Option<SshCommandInfo>,
    remote_host_for_probe: &mut Option<String>,
    nested_host_stack: &mut Vec<SshCommandInfo>,
    ps1_marker_done_for: &mut Option<String>,
    ps1_marker_done_stack: &mut Vec<Option<String>>,
    shared_host: &Option<Arc<Mutex<Option<String>>>>,
    probe_injected: &mut bool,
    probe_active: &mut bool,
    nested_probe_pending: &mut bool,
    session_command_just_sent: &mut bool,
    probe_sections: &mut Vec<String>,
    probe_current_section: &mut String,
    probe_start: &mut Option<Instant>,
    output_ssh_scan: &mut String,
    nested_confirm_buf: &mut String,
    at_password_prompt: &mut bool,
    in_search_mode: &mut bool,
    stdin_in_search: &mut bool,
    followup_capturing: &mut bool,
    ai_cancelled: &mut bool,
    followup_captured: &mut Vec<u8>,
    pending_followup: &mut Option<Box<crate::FollowupCallback>>,
    followup_interrupt_countdown: &mut Option<u32>,
    secret_check: &Option<Arc<dyn Fn(&str) -> Option<crate::SshSecretCheckResult> + Send + Sync>>,
    secret_vault: &Option<Arc<Mutex<aish_security::secret::SecretVault>>>,
    pending_response: &mut Option<crate::AiResponse>,
    probe_for_ai: &mut bool,
    pending_ai_question: &mut Option<String>,
) -> bool {
    let master_fd = pty.master_fd;
    let mut tmp = [0u8; 1024];
    match unsafe { libc::read(stdin_fd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len()) } {
        n if n > 0 => {
            let data = &tmp[..n as usize];
            *idle_poll_count = 0;

            // Non-session: forward the bytes, minus terminal reports
            // that leaked back from the real terminal. A line-oriented
            // child that never asked for them would echo/execute them;
            // the filter disarms once the child shows TUI behaviour
            // (see term_stream). Ctrl+C is forwarded verbatim so the
            // PTY line discipline delivers SIGINT to the *foreground*
            // job — do not `kill_pg(pty.child_pid)`, that signals
            // bash's own process group and makes bash emit a blank
            // line before the next aish prompt (see
            // force_cancel_pty_foreground / execute_command which
            // intentionally never signal bash).
            if !is_session {
                let forward = stream_filter.filter(data);
                if !forward.is_empty() {
                    write_buf.extend_from_slice(&forward);
                }
                return true;
            }

            // Session command: route through interceptor
            for &byte in data {
                match interceptor.feed_stdin(byte) {
                    crate::StdinAction::Blocked(reason) => {
                        // InputGuard blocked the line.
                        // Cancel the echoed line on the PTY
                        // (Ctrl+C) by sending immediately —
                        // don't queue, otherwise the byte sits
                        // in write_buf until after display().
                        // Also drop any forward bytes from the
                        // same intercepted line so they don't
                        // leak through after the cancel.
                        if interceptor.take_cancel_pty_line() {
                            write_buf.clear();
                            let cancel = [0x03u8];
                            unsafe {
                                libc::write(
                                    pty.master_fd,
                                    cancel.as_ptr() as *const libc::c_void,
                                    cancel.len(),
                                );
                            }
                        }
                        // Keep stdin_shadow in sync with the
                        // interceptor's line_shadow (both just
                        // got cleared on Block).
                        stdin_shadow.clear();
                        // Clear the current line first to erase
                        // Tab/completion readline redraw artifacts
                        // that the remote shell leaves on the
                        // current line. Without this, the redrawn
                        // `[root@... ~]# <cmd>` visually clashes
                        // with the BLOCKED message below it.
                        show(&format!("\r\x1b[2K\r\n\x1b[31m{}\x1b[0m\r\n", reason));
                        (*skip_leading_newline) = true;
                        // N3: discard any remaining bytes in this
                        // stdin batch. Typeahead like
                        // `<destructive cmd>\n<next cmd>` would
                        // otherwise continue through feed_stdin
                        // after the block, leaking the next
                        // command past the just-cancelled line.
                        break;
                    }
                    crate::StdinAction::NeedConfirm { reason, line } => {
                        // InputGuard wants user confirmation.
                        // Cancel the echoed line on PTY first,
                        // flushing Ctrl+C immediately so the
                        // remote readline is reset before we
                        // prompt / re-inject.
                        if interceptor.take_cancel_pty_line() {
                            write_buf.clear();
                            let cancel = [0x03u8];
                            unsafe {
                                libc::write(
                                    pty.master_fd,
                                    cancel.as_ptr() as *const libc::c_void,
                                    cancel.len(),
                                );
                            }
                        }
                        let confirmed = read_confirm_raw(stdin_fd, master_fd, &reason);
                        if confirmed {
                            // Mirror Forward-branch nested
                            // session detection so a confirmed
                            // ssh/telnet keeps probe targeting
                            // up to date.
                            let line_str = String::from_utf8_lossy(&line);
                            if let Some(info) = parse_ssh_command(line_str.trim()) {
                                if is_session_command(line_str.trim()) {
                                    const MAX_NESTING: usize = 8;
                                    if nested_host_stack.len() < MAX_NESTING {
                                        if let Some(cur_info) = remote_info_for_probe.take() {
                                            nested_host_stack.push(cur_info);
                                            // Keep ps1_marker_done_stack in sync with
                                            // nested_host_stack so disconnect can restore
                                            // the outer marker state. Without this push
                                            // the pop on disconnect returns None and the
                                            // outer session's PS1 gets re-injected,
                                            // stacking duplicate [ssh:...] markers.
                                            ps1_marker_done_stack.push(ps1_marker_done_for.take());
                                        }
                                        // Keep legacy host string and structured info
                                        // in sync — both come from the same parse and
                                        // are consumed by the injection block below.
                                        let host = info.dest_raw.clone();
                                        *remote_info_for_probe = Some(info);
                                        *remote_host_for_probe = Some(host.clone());
                                        if let Some(ref sh) = *shared_host {
                                            let prev = sh.lock().unwrap().clone();
                                            *sh.lock().unwrap() = Some(host.clone());
                                            tracing::debug!(
                                                "stdin_scan: updated shared_host {:?} -> {:?}",
                                                prev,
                                                &host
                                            );
                                        }
                                        (*probe_injected) = false;
                                        (*probe_active) = false;
                                        (*nested_probe_pending) = true;
                                        (*session_command_just_sent) = true;
                                        probe_sections.clear();
                                        probe_current_section.clear();
                                        *probe_start = None;
                                        output_ssh_scan.clear();
                                        nested_confirm_buf.clear();
                                        (*at_password_prompt) = false;
                                        (*in_search_mode) = false;
                                        (*stdin_in_search) = false;
                                    }
                                }
                            }
                            // Re-inject the line into PTY.
                            // If the confirmed line is an ssh
                            // invocation, inject ConnectTimeout
                            // so an unreachable target fails in
                            // seconds rather than the kernel's
                            // ~127s SYN retry window (during which
                            // SIGINT can't abort the in-kernel
                            // `connect()`). `inject_*` is a no-op
                            // for non-ssh lines and when the user
                            // already specified ConnectTimeout.
                            let injected_line = if let Ok(s) = std::str::from_utf8(&line) {
                                inject_ssh_connect_timeout(s, DEFAULT_SSH_CONNECT_TIMEOUT)
                                    .into_bytes()
                            } else {
                                line.clone()
                            };
                            write_buf.extend_from_slice(&injected_line);
                            write_buf.push(b'\r');
                        } else {
                            show("\r\n\x1b[33mCancelled\x1b[0m\r\n");
                        }
                        // Declined or confirmed, the shadow
                        // line is fully consumed either way.
                        stdin_shadow.clear();
                        (*skip_leading_newline) = true;
                        // N3: discard remaining bytes in this
                        // stdin batch — same rationale as the
                        // Blocked branch above. Typeahead after
                        // a confirmation prompt must not leak
                        // through unscreened. NOTE: confirmed
                        // commands also discard typeahead, so
                        // if the user typed
                        // `<destructive>\n<safe_next>\n` and
                        // then approves the destructive one,
                        // `<safe_next>` is dropped — they must
                        // re-enter it after the confirmed
                        // command finishes. This is the
                        // conservative trade-off: silently
                        // running queued commands right after a
                        // confirmation would be surprising
                        // (and easy to miss).
                        break;
                    }
                    crate::StdinAction::Forward => {
                        if *followup_capturing && byte == 0x03 {
                            // Hard abort: Ctrl+C during
                            // followup capturing.  Cancel
                            // the followup and return to
                            // shell immediately — do NOT
                            // send the partial output back
                            // to the LLM (which causes it
                            // to loop with retries).
                            (*ai_cancelled) = true;
                            (*followup_capturing) = false;
                            followup_captured.clear();
                            if let Some(followup) = pending_followup.take() {
                                std::thread::spawn(move || {
                                    let _ = followup("Command cancelled by user");
                                });
                            }
                            // Forward Ctrl+C to remote PTY
                            write_buf.push(byte);
                            let cancel_msg = format!(
                                "\r\n\x1b[33m{}\x1b[0m\r\n",
                                aish_i18n::t("shell.command_cancelled"),
                            );
                            show(&cancel_msg);
                            (*skip_leading_newline) = true;
                        } else if *followup_capturing && byte == 0x1b {
                            // ESC during followup capturing —
                            // check for standalone ESC vs
                            // arrow/function key sequence.
                            let mut ffds: libc::fd_set = unsafe { std::mem::zeroed() };
                            unsafe {
                                libc::FD_ZERO(&mut ffds);
                                libc::FD_SET(stdin_fd, &mut ffds);
                            }
                            let mut ftv = libc::timeval {
                                tv_sec: 0,
                                tv_usec: 50_000,
                            };
                            let fsel = unsafe {
                                libc::select(
                                    stdin_fd + 1,
                                    &mut ffds,
                                    std::ptr::null_mut(),
                                    std::ptr::null_mut(),
                                    &mut ftv,
                                )
                            };
                            if fsel == 0 {
                                // Standalone ESC — hard abort
                                (*ai_cancelled) = true;
                                (*followup_capturing) = false;
                                followup_captured.clear();
                                if let Some(followup) = pending_followup.take() {
                                    std::thread::spawn(move || {
                                        let _ = followup("Command cancelled by user");
                                    });
                                }
                                let cancel_msg = format!(
                                    "\r\n\x1b[33m{}\x1b[0m\r\n",
                                    aish_i18n::t("shell.command_cancelled"),
                                );
                                show(&cancel_msg);
                                (*skip_leading_newline) = true;
                            } else {
                                // Follow-up bytes exist (arrow/function
                                // key) — consume and discard them.
                                let mut discard = [0u8; 16];
                                unsafe {
                                    libc::read(
                                        stdin_fd,
                                        discard.as_mut_ptr() as *mut libc::c_void,
                                        discard.len(),
                                    );
                                }
                            }
                        } else if *followup_capturing && byte == 0x1A {
                            // Ctrl+Z: keep countdown behavior
                            *followup_interrupt_countdown = Some(FOLLOWUP_INTERRUPT_GRACE);
                            write_buf.push(byte);
                        } else {
                            write_buf.push(byte);
                            // Track stdin for nested session
                            // command detection (ssh, telnet).
                            // This detects commands typed
                            // character-by-character reliably,
                            // unlike the PTY-output scanner
                            // which can miss readline echoes.
                            match byte {
                                b'\r' | b'\n' => {
                                    if *stdin_in_search {
                                        (*stdin_in_search) = false;
                                        stdin_shadow.clear();
                                        let nested_cmd = extract_isearch_command(&output_ssh_scan);
                                        if let Some(ref line_str) = nested_cmd {
                                            if let Some(info) = parse_ssh_command(line_str.trim()) {
                                                if is_session_command(line_str.trim()) {
                                                    let host = info.dest_raw.clone();
                                                    debug!(
                                                        "stdin: nested session \
                                                         (Ctrl+R): {:?} -> {}",
                                                        remote_host_for_probe, host,
                                                    );
                                                    const MAX_NESTING: usize = 8;
                                                    if nested_host_stack.len() < MAX_NESTING {
                                                        if let Some(cur_info) =
                                                            remote_info_for_probe.take()
                                                        {
                                                            nested_host_stack.push(cur_info);
                                                            ps1_marker_done_stack
                                                                .push(ps1_marker_done_for.take());
                                                        }
                                                        *remote_info_for_probe = Some(info);
                                                        *remote_host_for_probe = Some(host.clone());
                                                        if let Some(ref sh) = shared_host {
                                                            *sh.lock().unwrap() = Some(host);
                                                        }
                                                        (*probe_injected) = false;
                                                        (*probe_active) = false;
                                                        (*nested_probe_pending) = true;
                                                        (*session_command_just_sent) = true;
                                                        probe_sections.clear();
                                                        probe_current_section.clear();
                                                        *probe_start = None;
                                                        output_ssh_scan.clear();
                                                        nested_confirm_buf.clear();
                                                        (*at_password_prompt) = false;
                                                        (*in_search_mode) = false;
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        let line = String::from_utf8_lossy(&stdin_shadow);
                                        if let Some(info) = parse_ssh_command(line.trim()) {
                                            if is_session_command(line.trim()) {
                                                let host = info.dest_raw.clone();
                                                debug!(
                                                    "stdin: nested session \
                                                     detected: {:?} -> {}",
                                                    remote_host_for_probe, host,
                                                );
                                                const MAX_NESTING: usize = 8;
                                                if nested_host_stack.len() < MAX_NESTING {
                                                    if let Some(cur_info) =
                                                        remote_info_for_probe.take()
                                                    {
                                                        nested_host_stack.push(cur_info);
                                                        ps1_marker_done_stack
                                                            .push(ps1_marker_done_for.take());
                                                    }
                                                    // Mirror the line-level branch:
                                                    // update both the legacy host
                                                    // string and the structured info
                                                    // so the injection block sees
                                                    // the new SSH destination.
                                                    *remote_info_for_probe = Some(info);
                                                    *remote_host_for_probe = Some(host.clone());
                                                    if let Some(ref sh) = *shared_host {
                                                        *sh.lock().unwrap() = Some(host);
                                                    }
                                                    (*probe_injected) = false;
                                                    (*probe_active) = false;
                                                    (*nested_probe_pending) = true;
                                                    (*session_command_just_sent) = true;
                                                    probe_sections.clear();
                                                    probe_current_section.clear();
                                                    *probe_start = None;
                                                    output_ssh_scan.clear();
                                                    nested_confirm_buf.clear();
                                                    (*at_password_prompt) = false;
                                                    (*in_search_mode) = false;
                                                }
                                            }
                                        }
                                        stdin_shadow.clear();
                                    }
                                }
                                0x12 | 0x13 => {
                                    // Ctrl+R / Ctrl+S: enter reverse/forward
                                    // incremental search.  Characters typed
                                    // from here until Enter are search keys,
                                    // not command input.
                                    (*stdin_in_search) = true;
                                    stdin_shadow.clear();
                                }
                                0x03 | 0x15 => {
                                    (*stdin_in_search) = false;
                                    stdin_shadow.clear();
                                }
                                0x7F | 0x08 => {
                                    crate::pop_last_utf8_char(stdin_shadow);
                                }
                                0x1B => {
                                    (*stdin_in_search) = false;
                                    stdin_shadow.clear();
                                }
                                0x00..=0x1F => {
                                    // Any control char other than
                                    // Ctrl+R/Ctrl+S (handled above)
                                    // exits bash's incremental search.
                                    // Even if it doesn't, the
                                    // `!in_search_mode` guard in the
                                    // `_ =>` branch prevents false
                                    // accumulation.
                                    if *stdin_in_search {
                                        (*stdin_in_search) = false;
                                    }
                                }
                                _ => {
                                    if !(*stdin_in_search) && !(*in_search_mode) {
                                        stdin_shadow.push(byte);
                                    }
                                }
                            }
                        }
                    }
                    crate::StdinAction::EchoLocally => unsafe {
                        libc::write(
                            libc::STDOUT_FILENO,
                            &byte as *const u8 as *const libc::c_void,
                            1,
                        );
                    },
                    crate::StdinAction::TriggerAi(mut question) => {
                        // Reset hard-cancel flag for a fresh AI session
                        (*ai_cancelled) = false;
                        // Clear stdin shadow — the AI prefix
                        // text is not a session command.
                        stdin_shadow.clear();
                        // When triggered from line-level detection, the
                        // PTY has already echoed the input line.  Send
                        // Ctrl+C to cancel it on the remote side.
                        if interceptor.take_cancel_pty_line() {
                            unsafe {
                                libc::write(
                                    pty.master_fd,
                                    b"\x03".as_ptr() as *const libc::c_void,
                                    1,
                                );
                            }
                            // Drain PTY output from Ctrl+C (^C + new prompt).
                            // Must consume it NOW before calling the blocking
                            // AI callback, otherwise it appears after the AI
                            // response and confirmation prompt.
                            let mut drain_buf = [0u8; 4096];
                            loop {
                                let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
                                unsafe {
                                    libc::FD_ZERO(&mut rfds);
                                    libc::FD_SET(pty.master_fd, &mut rfds);
                                }
                                let mut tv = libc::timeval {
                                    tv_sec: 0,
                                    tv_usec: 100_000, // 100ms
                                };
                                let sel = unsafe {
                                    libc::select(
                                        pty.master_fd + 1,
                                        &mut rfds,
                                        std::ptr::null_mut(),
                                        std::ptr::null_mut(),
                                        &mut tv,
                                    )
                                };
                                if sel > 0 && unsafe { libc::FD_ISSET(pty.master_fd, &rfds) } {
                                    let n = unsafe {
                                        libc::read(
                                            pty.master_fd,
                                            drain_buf.as_mut_ptr() as *mut libc::c_void,
                                            drain_buf.len(),
                                        )
                                    };
                                    if n <= 0 {
                                        break;
                                    }
                                    let data = &drain_buf[..n as usize];
                                    interceptor.feed_pty_output(data);
                                    continue;
                                }
                                break;
                            }
                        }

                        // Move to a new line (preserve user's input line)
                        unsafe {
                            libc::write(
                                libc::STDOUT_FILENO,
                                b"\r\n".as_ptr() as *const libc::c_void,
                                2,
                            );
                        }

                        // Security gate: secret detection in AI input
                        if let Some(ref checker) = *secret_check {
                            if let Some(result) = checker(&question) {
                                let choice =
                                    show_secret_dialog(&result.warning, libc::STDIN_FILENO);
                                match choice {
                                    SshSecretChoice::Abort => {
                                        let abort_msg = format!(
                                            "\x1b[33m{}\x1b[0m\r\n",
                                            aish_i18n::t("shell.security.secret.aborted")
                                        );
                                        unsafe {
                                            libc::write(
                                                libc::STDOUT_FILENO,
                                                abort_msg.as_ptr() as *const libc::c_void,
                                                abort_msg.len(),
                                            );
                                            libc::write(
                                                pty.master_fd,
                                                b"\r".as_ptr() as *const libc::c_void,
                                                1,
                                            );
                                        }
                                        interceptor.finish_ai();
                                        continue;
                                    }
                                    SshSecretChoice::Redact => {
                                        if let Some(ref vault) = *secret_vault {
                                            let mut vault_guard = vault.lock().unwrap();
                                            let redacted = vault_guard
                                                .redact(&result.detected_secrets, &question);
                                            let count = result.detected_secrets.len();
                                            let mut rargs = std::collections::HashMap::new();
                                            rargs.insert("count".to_string(), count.to_string());
                                            let msg = aish_i18n::t_with_args(
                                                "shell.security.secret.redacted",
                                                &rargs,
                                            );
                                            let info = format!("\x1b[33m{}\x1b[0m\r\n", msg);
                                            unsafe {
                                                libc::write(
                                                    libc::STDOUT_FILENO,
                                                    info.as_ptr() as *const libc::c_void,
                                                    info.len(),
                                                );
                                            }
                                            // Replace question with redacted version
                                            question = redacted;
                                        } else {
                                            // Cannot honor "Redact" safely without vault support.
                                            interceptor.finish_ai();
                                            continue;
                                        }
                                    }
                                    SshSecretChoice::Allow => {
                                        // Proceed with original question unchanged
                                    }
                                }
                            }
                        }

                        // Check for dossier commands before invoking AI
                        let question_trimmed = question.trim().to_string();
                        let dossier_result = handle_dossier_command(
                            &question_trimmed,
                            remote_host_for_probe.as_deref(),
                        );
                        let dossier_was_handled = dossier_result.is_some();
                        let resp = if let Some(response) = dossier_result {
                            // Dossier command handled, display result directly
                            if !response.is_empty() {
                                let msg = format!("\x1b[36m{}\x1b[0m\r\n", response);
                                unsafe {
                                    libc::write(
                                        libc::STDOUT_FILENO,
                                        msg.as_ptr() as *const libc::c_void,
                                        msg.len(),
                                    );
                                }
                            }
                            None
                        } else {
                            // Not a dossier command — check if
                            // we need to probe the host first.
                            debug!(
                                "TriggerAi: remote_host_for_probe={:?}, \
                                 probe_injected={}, probe_active={}, \
                                 nested_probe_pending={}, stack={:?}",
                                remote_host_for_probe,
                                (*probe_injected),
                                (*probe_active),
                                (*nested_probe_pending),
                                nested_host_stack,
                            );
                            let needs_probe =
                                remote_host_for_probe.as_ref().is_some_and(|host_key| {
                                    match aish_hosts::load_profile(host_key) {
                                        None => true,
                                        Some(p) => p.probe_is_stale(),
                                    }
                                });
                            debug!(
                                "TriggerAi: needs_probe={}, host={:?}",
                                needs_probe, remote_host_for_probe,
                            );
                            if needs_probe && remote_host_for_probe.is_some() {
                                // Defer AI: inject probe now, call
                                // AI after probe completes.
                                debug!("TriggerAi: injecting on-demand probe");
                                let probe_cmd = format!("{}\n", aish_hosts::probe_command(),);
                                let status = format!(
                                    "\r\x1b[90m{}\x1b[0m\r\n",
                                    aish_i18n::t("shell.session.probing"),
                                );
                                show(&status);
                                unsafe {
                                    libc::write(
                                        pty.master_fd,
                                        probe_cmd.as_ptr() as *const libc::c_void,
                                        probe_cmd.len(),
                                    );
                                }
                                (*probe_active) = true;
                                *probe_start = Some(std::time::Instant::now());
                                probe_sections.clear();
                                probe_current_section.clear();
                                *pending_ai_question = Some(question);
                                (*probe_for_ai) = true;
                                // Don't call finish_ai() yet —
                                // keep interceptor in AiProcessing
                                // so probe output is suppressed.
                                (*skip_leading_newline) = true;
                                continue;
                            } else {
                                // No probe needed, call AI now.
                                let ec = pty.command_state.last_exit_code();
                                interceptor.call_ai(question, ec, secret_vault.as_ref())
                            }
                        };
                        interceptor.finish_ai();
                        (*skip_leading_newline) = true;
                        if let Some(response) = resp {
                            *pending_response = Some(response);
                        } else if !dossier_was_handled {
                            // AI returned None (cancelled or error)
                            let cancel_msg = format!(
                                "\x1b[33m{}\x1b[0m\r\n",
                                aish_i18n::t("shell.session.ai_cancelled")
                            );
                            show(&cancel_msg);
                            unsafe {
                                libc::write(
                                    pty.master_fd,
                                    b"\r".as_ptr() as *const libc::c_void,
                                    1,
                                );
                            }
                        } else {
                            // Dossier command handled — just refresh the prompt
                            unsafe {
                                libc::write(
                                    pty.master_fd,
                                    b"\r".as_ptr() as *const libc::c_void,
                                    1,
                                );
                            }
                        }
                    }
                    crate::StdinAction::TriggerStatus => {
                        (*ai_cancelled) = false;
                        stdin_shadow.clear();

                        // Cancel the echoed /status line on the remote side
                        if interceptor.take_cancel_pty_line() {
                            unsafe {
                                libc::write(
                                    pty.master_fd,
                                    b"\x03".as_ptr() as *const libc::c_void,
                                    1,
                                );
                            }
                            let mut drain_buf = [0u8; 4096];
                            loop {
                                let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
                                unsafe {
                                    libc::FD_ZERO(&mut rfds);
                                    libc::FD_SET(pty.master_fd, &mut rfds);
                                }
                                let mut tv = libc::timeval {
                                    tv_sec: 0,
                                    tv_usec: 100_000,
                                };
                                let sel = unsafe {
                                    libc::select(
                                        pty.master_fd + 1,
                                        &mut rfds,
                                        std::ptr::null_mut(),
                                        std::ptr::null_mut(),
                                        &mut tv,
                                    )
                                };
                                if sel > 0 && unsafe { libc::FD_ISSET(pty.master_fd, &rfds) } {
                                    let n = unsafe {
                                        libc::read(
                                            pty.master_fd,
                                            drain_buf.as_mut_ptr() as *mut libc::c_void,
                                            drain_buf.len(),
                                        )
                                    };
                                    if n <= 0 {
                                        break;
                                    }
                                    interceptor.feed_pty_output(&drain_buf[..n as usize]);
                                    continue;
                                }
                                break;
                            }
                        }

                        // Newline after user's input
                        unsafe {
                            libc::write(
                                libc::STDOUT_FILENO,
                                b"\r\n".as_ptr() as *const libc::c_void,
                                2,
                            );
                        }

                        // Execute remote status collection via callback
                        if interceptor.has_status_callback() {
                            let master_fd = pty.master_fd;
                            let mut exec_fn: Box<crate::RemoteExecFn> =
                                Box::new(move |cmd: &str| execute_remote_command(master_fd, cmd));

                            let rendered = interceptor.invoke_status_callback(&mut *exec_fn);

                            let msg = format!("{}\r\n", rendered);
                            unsafe {
                                libc::write(
                                    libc::STDOUT_FILENO,
                                    msg.as_ptr() as *const libc::c_void,
                                    msg.len(),
                                );
                            }
                        }

                        interceptor.finish_ai();
                        (*skip_leading_newline) = true;
                        unsafe {
                            libc::write(pty.master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    false
}
