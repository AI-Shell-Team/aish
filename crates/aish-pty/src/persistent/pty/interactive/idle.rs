//! Select-timeout handling for interactive commands: probe timeout, idle
//! detection, followup dispatch, and pending AI response continuation.

use std::sync::atomic::Ordering;
use std::time::Instant;

use tracing::debug;

use super::super::super::remote::SshCommandInfo;
use super::super::super::ssh_output::{looks_like_continuation_prompt, strip_ansi_and_prompt};
use super::super::super::terminal::Ps1EchoSuppressor;
use super::super::interactive_response::process_idle_pending_response;
use super::super::PersistentPty;
use super::{
    FOLLOWUP_IDLE_GRACE, FOLLOWUP_PROMPT_IDLE, IDLE_THRESHOLD, PROBE_TIMEOUT,
    SESSION_CMD_IDLE_GRACE,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_idle_timeout(
    pty: &PersistentPty,
    idle_poll_count: &mut u32,
    draining: bool,
    done: &mut bool,
    nested_host_stack: &[SshCommandInfo],
    remote_host_for_probe: &Option<String>,
    ps1_marker_done_for: &Option<String>,
    probe_active: &mut bool,
    probe_start: &Option<Instant>,
    probe_sections: &mut Vec<String>,
    probe_current_section: &mut String,
    skip_leading_newline: &mut bool,
    probe_for_ai: &mut bool,
    pending_ai_question: &mut Option<String>,
    interceptor: &mut crate::SessionInterceptor,
    secret_vault: &Option<std::sync::Arc<std::sync::Mutex<aish_security::secret::SecretVault>>>,
    pending_response: &mut Option<crate::AiResponse>,
    show: &dyn Fn(&str),
    session_command_just_sent: bool,
    followup_capturing: &mut bool,
    followup_prompt_seen: &mut bool,
    followup_interrupt_countdown: &mut Option<u32>,
    ps1_echo_suppressor: &mut Option<Ps1EchoSuppressor>,
    ps1_pending_flush: &mut Vec<u8>,
    probe_injected: &mut bool,
    at_password_prompt: bool,
    in_search_mode: bool,
    nested_probe_pending: &mut bool,
    followup_captured: &mut Vec<u8>,
    pending_followup: &mut Option<Box<crate::FollowupCallback>>,
    ai_cancelled: &mut bool,
    stdin_fd: libc::c_int,
    skip_echo_cmd: &mut Option<String>,
) {
    let master_fd = pty.master_fd;
    // Timeout -- during drain phase this means all output has
    // been delivered.  During normal phase increment the idle
    // counter to require consecutive empty polls before acting.
    if (*idle_poll_count).checked_rem(20) == Some(0) && *idle_poll_count > 0 {
        debug!(
            "select timeout (idle_poll={}, draining={}, done={}, running={}, \
             nested_stack={}, remote_host={:?}, ps1_done={:?}, probe_active={}, \
             nested_probe_pending={}",
            (*idle_poll_count),
            draining,
            (*done),
            pty.running.load(Ordering::SeqCst),
            nested_host_stack.len(),
            remote_host_for_probe,
            ps1_marker_done_for,
            (*probe_active),
            (*nested_probe_pending),
        );
    }
    (*idle_poll_count) += 1;

    // Safety net: abort probe if it hasn't completed in time
    if *probe_active {
        if let Some(start) = probe_start {
            if start.elapsed() > PROBE_TIMEOUT {
                debug!(
                    "probe: TIMEOUT after {:?}, sections={}",
                    start.elapsed(),
                    probe_sections.len(),
                );
                (*probe_active) = false;
                // Save a minimal profile so the host is tracked
                // even if the probe data is incomplete.
                if let Some(ref host_key) = remote_host_for_probe {
                    let mut profile = aish_hosts::get_or_create_profile(host_key);
                    profile.last_updated = chrono::Utc::now();
                    let _ = aish_hosts::save_profile(&profile);
                    debug!("probe: saved minimal profile for {} on timeout", host_key);
                }
                probe_sections.clear();
                probe_current_section.clear();
                // Refresh the prompt so the user isn't stuck.
                unsafe {
                    libc::write(pty.master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
                }
                (*skip_leading_newline) = true;

                // If this probe was triggered on-demand by
                // AI, invoke the callback even on timeout
                // (with minimal profile data).
                if *probe_for_ai {
                    (*probe_for_ai) = false;
                    if let Some(question) = pending_ai_question.take() {
                        let ec = pty.command_state.last_exit_code();
                        let resp = interceptor.call_ai(question, ec, secret_vault.as_ref());
                        interceptor.finish_ai();
                        if let Some(response) = resp {
                            *pending_response = Some(response);
                        } else {
                            let cancel_msg = format!(
                                "\x1b[33m{}\x1b[0m\r\n",
                                aish_i18n::t("shell.session.ai_cancelled"),
                            );
                            show(&cancel_msg);
                        }
                    }
                }
            }
        }
    }

    if draining {
        debug!("drain phase complete, exiting main loop");
        (*done) = true;
    }
    // Only treat the shell as idle after N consecutive timeouts
    // to avoid false positives from brief SSH network gaps.
    // For session commands (ssh, telnet), we add extra grace polls
    // to give the remote server time to display auth prompts before
    // we inject the probe.
    let idle_threshold = if session_command_just_sent {
        IDLE_THRESHOLD + SESSION_CMD_IDLE_GRACE
    } else if *followup_capturing {
        if *followup_prompt_seen {
            IDLE_THRESHOLD + FOLLOWUP_PROMPT_IDLE
        } else {
            IDLE_THRESHOLD + FOLLOWUP_IDLE_GRACE
        }
    } else {
        IDLE_THRESHOLD
    };
    // Countdown triggered by Ctrl+Z/Ctrl+C during
    // followup_capturing.  Only decrements on idle polls so
    // that suspension/termination output from the remote
    // shell is captured before the followup fires.
    if let Some(ref mut count) = followup_interrupt_countdown {
        *count = count.saturating_sub(1);
        if *count == 0 {
            *followup_interrupt_countdown = None;
            (*idle_poll_count) = idle_threshold;
        }
    }
    // Drop stale PS1 echo suppressor. If both echoes haven't
    // arrived within TIMEOUT, assume the SSH connection died
    // mid-handshake (or the remote shell never echoed) and
    // release the suppressor so it doesn't accidentally match
    // a future user-typed PS1=... line.
    if let Some(ref sup) = ps1_echo_suppressor {
        let elapsed = sup.started.elapsed();
        if elapsed >= Ps1EchoSuppressor::TIMEOUT {
            debug!(
                "ps1 echo suppressor timed out after {:?}, dropping",
                elapsed
            );
            if !sup.pending.is_empty() {
                ps1_pending_flush.extend_from_slice(&sup.pending);
            }
            *ps1_echo_suppressor = None;
        }
    }

    if *idle_poll_count >= idle_threshold {
        // No data for N * 50ms — the remote shell is idle and
        // sitting at a prompt waiting for input.
        // Mark probe as injected so we don't auto-inject on idle.
        // Actual probing is deferred to the first AI invocation
        // (`;` trigger) to avoid false positives from Ctrl+R
        // history search and other SSH mentions in output.
        if !(*probe_injected) && !at_password_prompt && !in_search_mode {
            debug!(
                "idle: marking probe_injected=true, \
                 was nested_probe_pending={}, host={:?}, stack={:?}",
                (*nested_probe_pending),
                remote_host_for_probe,
                nested_host_stack,
            );
            (*probe_injected) = true;
            (*nested_probe_pending) = false;
        }
        // If we were capturing output for followup analysis, the
        // command has finished — invoke the followup callback.
        if *followup_capturing {
            // Detect stuck state: shell is showing a PS2 continuation
            // prompt (e.g. unclosed heredoc/quote). Send Ctrl+C to
            // cancel and skip the followup.
            if looks_like_continuation_prompt(&followup_captured) {
                unsafe {
                    libc::write(pty.master_fd, b"\x03".as_ptr() as *const libc::c_void, 1);
                }
                (*followup_capturing) = false;
                // Fire-and-forget so the LLM thread gets output
                // instead of "Channel closed".
                if let Some(followup) = pending_followup.take() {
                    std::thread::spawn(move || {
                        let _ = followup("");
                    });
                }
                followup_captured.clear();
            } else {
                (*followup_capturing) = false;
                if let Some(followup) = pending_followup.take() {
                    let output = String::from_utf8_lossy(&followup_captured).to_string();
                    let clean = strip_ansi_and_prompt(&output);
                    // Full output is passed in memory; offload temp
                    // files are created only by the tool's gated path.
                    let next_response = followup(&clean);
                    if let Some(resp) = next_response {
                        *pending_response = Some(resp);
                    } else {
                        unsafe {
                            libc::write(pty.master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
                        }
                        (*skip_leading_newline) = true;
                    }
                }
                followup_captured.clear();
            }
        }
    }
    process_idle_pending_response(
        pending_response,
        ai_cancelled,
        skip_leading_newline,
        stdin_fd,
        master_fd,
        interceptor,
        secret_vault,
        show,
        skip_echo_cmd,
        followup_captured,
        followup_capturing,
        followup_prompt_seen,
        pending_followup,
        idle_poll_count,
    );
}
