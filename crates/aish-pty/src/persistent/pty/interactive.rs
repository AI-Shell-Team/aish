use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use nix::sys::termios::{cfmakeraw, tcgetattr, tcsetattr, OutputFlags, SetArg};
use tracing::debug;

use crate::types::CommandSource;

use super::super::child::is_session_command;
use super::super::dialogs::truncate_to_tail;
use super::super::remote::{
    parse_ssh_command, probe_remote_command, RemoteContextSnapshot, ShellKind, SshCommandInfo,
};
use super::super::ssh_output::{
    scan_output_for_disconnect, scan_output_for_ssh_failure, scan_output_for_ssh_host,
    scan_output_for_ssh_success, strip_ansi_escapes,
};
use super::super::terminal::{
    build_ps1_echo_suppressor, build_ps1_marker_command, follow_terminal_resize,
    last_line_is_remote_prompt, strip_ps1_echo, stripped_last_line, write_all_with_retry,
    write_stdout_all, Ps1EchoSuppressor,
};
use super::interactive_response::process_pending_response;
use super::PersistentPty;

mod control;
mod idle;
mod stdin;

use self::control::{flush_deferred_control_events, handle_control_pipe};
use self::idle::handle_idle_timeout;
use self::stdin::handle_stdin_batch;

const DEFERRED_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(10);
const FOLLOWUP_PROMPT_IDLE: u32 = 10; // 500 ms after prompt detected
const FOLLOWUP_INTERRUPT_GRACE: u32 = 10; // 500 ms
const IDLE_THRESHOLD: u32 = 3;
const FOLLOWUP_IDLE_GRACE: u32 = 100; // 5 s at 50 ms per poll
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const PROBE_MARKER_COUNT: usize = 5;
const SESSION_CMD_IDLE_GRACE: u32 = 20; // extra idle polls for session commands (1 second at 50ms)

impl PersistentPty {
    /// Send a user command and enter raw stdin forwarding mode until
    /// prompt_ready is received. Returns (exit_code, cwd, output).
    pub fn send_command_interactive(
        &mut self,
        command: &str,
        ai_callback: Option<Box<crate::AiCallback>>,
        status_callback: Option<Box<crate::StatusCallback>>,
        shared_host: Option<std::sync::Arc<std::sync::Mutex<Option<String>>>>,
        secret_check: Option<
            std::sync::Arc<dyn Fn(&str) -> Option<crate::SshSecretCheckResult> + Send + Sync>,
        >,
        secret_vault: Option<std::sync::Arc<std::sync::Mutex<aish_security::secret::SecretVault>>>,
        on_output: Option<Box<dyn Fn(&str) + Send>>,
        input_guard_enabled: bool,
        enable_remote_git_prompt: bool,
        remote_rich_prompt: bool,
        remote_danger_patterns: Vec<String>,
        remote_show_venv: bool,
        remote_show_container: bool,
        remote_show_kube: bool,
    ) -> aish_core::Result<(i32, String, String)> {
        let is_session = is_session_command(command);
        // Interactive sessions (ssh/telnet/...) forward every stdin byte: their
        // child is by definition waiting for the terminal's answers. Plain
        // commands start with terminal-report filtering armed and disarm as soon
        // as the child shows full-screen behaviour (see term_stream).
        let mut stream_filter = if is_session {
            crate::term_stream::TerminalStreamFilter::passthrough()
        } else {
            crate::term_stream::TerminalStreamFilter::new()
        };
        // Seeded empty so the first poll pushes the terminal's current size to
        // the PTY unconditionally: the pre-command sync in the shell races with a
        // resize, and callers that never pre-sync (the bash tool's
        // execute_command) would otherwise start with a stale geometry.
        let mut last_terminal_size: Option<(u16, u16)> = None;
        let mut next_resize_check = Instant::now();
        debug!(
            "send_command_interactive ENTER: cmd={:?}, is_session={}, master_fd={}, control_fd={}",
            command, is_session, self.master_fd, self.control_fd
        );
        let master_fd = self.master_fd;
        // Compile per call: patterns may change between calls (hot reload,
        // different profile), so a process-wide cache would be wrong.
        let compiled_danger_patterns =
            aish_config::compile_remote_danger_patterns(&remote_danger_patterns);
        let mut interceptor = if is_session {
            crate::SessionInterceptor::new(ai_callback, status_callback, input_guard_enabled)
        } else {
            crate::SessionInterceptor::new(None, None, input_guard_enabled)
        };

        // Drain stale data from both the PTY master fd and the control
        // pipe BEFORE registering the new command.  A stale PromptReady
        // left in the control pipe (e.g. from bash's initial prompt or
        // from a previous command whose event arrived late) would be
        // matched with the new command's submission, producing a wrong
        // exit code (the classic off-by-one shift).
        self.drain_master_silent();
        self.drain_control_pipe_raw();

        self.command_state
            .register_command(command, CommandSource::User, None);

        // Write command to bash.  Prepend Ctrl-U (NAK) to clear any
        // stale input in the PTY line discipline canonical buffer so
        // that leftover keystrokes from a previous interactive session
        // are not prepended to the actual command.
        let mut payload = vec![0x15];
        payload.extend_from_slice(command.as_bytes());
        payload.push(b'\n');
        self.write_master(&payload)?;

        // Save and set terminal to raw mode.
        let stdin_fd = libc::STDIN_FILENO;
        let stdin_borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(stdin_fd) };
        let saved_termios = tcgetattr(stdin_borrowed).ok();
        if let Some(ref saved) = saved_termios {
            let mut raw = saved.clone();
            cfmakeraw(&mut raw);
            // Re-enable output processing so that \n in PTY output is
            // converted to \r\n by the terminal driver.  Without this,
            // interactive sessions (ssh, telnet) display prompts
            // concatenated on the same line because the terminal emulator
            // only moves the cursor down for bare \n without returning to
            // column 0.
            raw.output_flags |= OutputFlags::OPOST | OutputFlags::ONLCR;
            let _ = tcsetattr(stdin_borrowed, SetArg::TCSANOW, &raw);
        }

        // Forwarding loop.
        let mut write_buf: Vec<u8> = Vec::new();
        let mut result_cwd = String::new();
        let mut result_exit_code: i32 = -1;
        let mut output_buf: Vec<u8> = Vec::new();
        let mut done = false;
        // After receiving PromptReady, keep draining master_fd until a full
        // select timeout passes with no new data.  The control pipe may
        // deliver PromptReady before the kernel has flushed all PTY output
        // to master_fd, causing intermittent missing output for fast
        // commands.
        let mut draining = false;
        let mut deferred_control_events: Vec<crate::control::BackendControlEvent> = Vec::new();
        // Wall-clock budget for the deferred-event replay loop. If the polkit
        // heuristic keeps returning true longer than this budget — e.g. a
        // translated polkit banner that no longer matches the hard-coded
        // English strings, or some future regression in
        // `polkit_auth_in_progress` — we abandon the deferral and flush the
        // events through `handle_event`. This converts the failure mode from
        // "shell hangs forever" (the bug this path once caused) to "shell
        // pauses for ~10 s, then proceeds".
        //
        // A wall-clock deadline (rather than an iteration count) is required
        // because `select` returns immediately when PTY/control/stdin has
        // data ready — under password entry with keystroke echoes or chatty
        // PTY output, the loop can blow through an iteration budget in a
        // fraction of the intended window and flush `PromptReady` while
        // polkit auth is genuinely still in progress.
        let mut deferred_since: Option<std::time::Instant> = None;
        // The PTY may emit a bare leading newline from stale prompt
        // rendering.  Only skip a leading CR-LF or LF at the very start
        // of the first chunk -- never consume actual command output.
        let mut skip_leading_newline = true;
        // When a command is injected, the remote shell echoes it back.
        // Store the command here so the echo can be stripped from output.
        let mut skip_echo_cmd: Option<String> = None;
        // Followup callback state: after AI injects a command, capture its
        // output and call the followup when the shell goes idle.
        let mut pending_followup: Option<Box<crate::FollowupCallback>> = None;
        let mut followup_captured: Vec<u8> = Vec::new();
        let mut followup_capturing = false;
        // Set to true when output that looks like a remote shell prompt
        // (ending with "# " or "$ ") is seen during followup_capturing.
        // Once detected the idle threshold is reduced so the followup
        // fires quickly instead of waiting the full FOLLOWUP_IDLE_GRACE.
        let mut followup_prompt_seen = false;
        // When the user presses Ctrl+Z or Ctrl+C during followup_capturing,
        // start a short countdown. The followup fires once the countdown
        // reaches 0 (after FOLLOWUP_INTERRUPT_GRACE consecutive idle polls),
        // which captures any suspension/termination output but avoids waiting
        // for the full FOLLOWUP_IDLE_GRACE period.
        let mut followup_interrupt_countdown: Option<u32> = None;
        // Pending AI response — shared between TriggerAi handler and
        // followup handler for multi-round tool chaining.
        let mut pending_response: Option<crate::AiResponse> = None;
        // Consecutive idle poll count — require N empty polls before treating
        // the shell as truly idle (prevents premature followup triggers over
        // SSH where brief network gaps can exceed 50ms).
        let mut idle_poll_count: u32 = 0;
        // Extra idle grace for bashexec followup capturing. Commands like
        // `for i in {1..N}; do echo $i; sleep 1; done` produce intermittent
        // output with multi-second gaps. Without extra grace the followup
        // fires after only 150 ms of silence (IDLE_THRESHOLD * 50 ms).

        // Host probe state
        let mut probe_active = false;
        let mut probe_sections: Vec<String> = Vec::new();
        let mut probe_current_section = String::new();
        let mut probe_injected = false;
        let mut probe_start: Option<std::time::Instant> = None;
        let mut remote_info_for_probe: Option<SshCommandInfo> = if is_session {
            parse_ssh_command(command)
        } else {
            None
        };
        // `remote_host_for_probe` mirrors `remote_info_for_probe.dest_raw`.
        // Kept because `ps1_marker_done_for` and the nested-SSH stack key on
        // the bare destination string.
        let mut remote_host_for_probe: Option<String> =
            remote_info_for_probe.as_ref().map(|i| i.dest_raw.clone());
        // Nested SSH tracking: scan PTY output (not keystrokes) for
        // SSH commands so history/recall/paste all work correctly. The
        // stack stores the OUTER session's full `SshCommandInfo` so a pop
        // restores user/port/jumps — previously it stored only the dest
        // string and synthesized an info with `user: None`, which dropped
        // the `root` flag on rollback and mis-rendered the danger color.
        let mut nested_host_stack: Vec<SshCommandInfo> = Vec::new();
        let mut output_ssh_scan = String::new();
        let mut nested_probe_pending = false;
        // Accumulator for ssh success-signal detection across PTY chunks.
        // Cleared on y-confirmation, appended every chunk while a nested
        // session is pending, scanned by `scan_output_for_ssh_success` at
        // PS1-inject time. Without this, a multi-chunk MOTD (where the
        // `Last login:` line arrives in an earlier chunk than the final
        // bash prompt) defeats the success-signal gate and PS1 inject
        // never fires for legitimate nested sessions.
        let mut nested_confirm_buf: String = String::new();
        // Stdin shadow: track user keystrokes to detect session commands
        // (ssh, telnet) typed character-by-character.  The PTY-output
        // scanner relies on the remote shell echo format which can be
        // unreliable (readline redraws with \r, ANSI escapes, etc.).
        // This shadow gives a clean, format-independent detection path.
        let mut stdin_shadow: Vec<u8> = Vec::with_capacity(4096);
        // Track if we're at a password prompt. SSH shows "password:" before
        // authentication. The probe command would corrupt password input
        // because the PTY line discipline buffers keystrokes until newline.
        // Clear this flag when we see a shell prompt (# or $) indicating
        // successful authentication.
        let mut at_password_prompt = false;
        // Track if we're in history search mode (Ctrl+R or Ctrl+S). The probe
        // should not be injected during search - it would corrupt the search
        // input. Clear when we see a shell prompt indicating search ended.
        let mut in_search_mode = false;
        // Mirrors `in_search_mode` but is set from the *stdin* side (Ctrl+R
        // / Ctrl+S keypress) rather than the PTY-output echo.  This fires
        // immediately — before the PTY has time to echo `^R` — so the very
        // first search characters don't pollute `stdin_shadow`.  Without this,
        // `stdin_shadow` accumulates search characters (e.g. "ss" for "ssh")
        // and `parse_ssh_command` on Enter sees a truncated string instead of
        // the full command that bash actually executes.
        let mut stdin_in_search = false;
        // Tracks the remote host for which we have already baked the
        // `[ssh:host]` marker into PS1. Reset (to None) implicitly by
        // comparing against `remote_host_for_probe` — when the user enters
        // a nested SSH, the new host triggers a fresh injection.
        let mut ps1_marker_done_for: Option<String> = None;
        // Saved ps1_marker_done_for values for outer SSH sessions, parallel
        // to nested_host_stack. When the user enters a nested SSH we push
        // the current value (and clear ps1_marker_done_for so the new bash
        // gets its own injection); when they exit the nested session we
        // pop and restore. Without this, returning to the outer session
        // would look like a host change and trigger a second PS1 injection,
        // stacking two `[ssh:...]` markers in front of the prompt.
        let mut ps1_marker_done_stack: Vec<Option<String>> = Vec::new();
        // Active PS1-echo suppressor. Installed when we inject a PS1 marker
        // command, used to strip the local PTY echo + remote bash echo of the
        // command bytes before they reach the user's terminal. See Task docs
        // in `strip_ps1_echo` for the full rationale.
        let mut ps1_echo_suppressor: Option<Ps1EchoSuppressor> = None;
        // Bytes pulled out of a timed-out PS1 echo suppressor's `pending`
        // buffer. Prepended to the next PTY read so held-back output is
        // displayed instead of disappearing with the suppressor.
        let mut ps1_pending_flush: Vec<u8> = Vec::new();
        // When a probe is triggered on-demand by the AI trigger (`;`),
        // the AI question is saved here and invoked after the probe completes.
        let mut pending_ai_question: Option<String> = None;
        let mut probe_for_ai: bool = false;
        // Track when a session command was just sent (ssh, telnet, etc.).
        // When a session command is executing, SSH may show password prompts
        // after the PTY briefly goes idle. We need extra idle polls before
        // injecting the probe to give SSH time to display auth prompts.
        let mut session_command_just_sent = is_session;
        // Hard-cancel flag: Ctrl+C during confirmation sets this to true,
        // preventing further followup/tool chaining until the next AI trigger.
        let mut ai_cancelled: bool = false;

        // Helper: write to stdout and optionally record via on_output callback.
        let show = |text: &str| {
            write_stdout_all(text.as_bytes());
            if let Some(ref cb) = on_output {
                cb(text);
            }
        };

        while !done {
            // Follow terminal resizes while the command runs. A TUI that keeps
            // drawing for a stale geometry wraps its frames on the real terminal
            // (see follow_terminal_resize); polling instead of relying on
            // SIGWINCH also covers host-driven resizes (web terminals, tmux).
            if !draining && self.follow_resize && Instant::now() >= next_resize_check {
                next_resize_check = Instant::now() + Duration::from_millis(100);
                follow_terminal_resize(self.master_fd, &mut last_terminal_size);
            }

            // A prefix held for a possible terminal report must not withhold
            // genuine input from the child for longer than the hold bound. Skip
            // the drain phase (the command is over, so released bytes would land
            // in the shell prompt); sessions never hold anything.
            if !draining && !is_session {
                let released =
                    stream_filter.release_expired(crate::term_stream::HELD_PREFIX_MAX_HOLD);
                if !released.is_empty() {
                    write_buf.extend_from_slice(&released);
                }
            }
            // Build fd sets.
            let mut read_fds: libc::fd_set = unsafe { std::mem::zeroed() };
            let mut write_fds: libc::fd_set = unsafe { std::mem::zeroed() };
            unsafe {
                libc::FD_ZERO(&mut read_fds);
                libc::FD_ZERO(&mut write_fds);
                if !draining {
                    libc::FD_SET(stdin_fd, &mut read_fds);
                    libc::FD_SET(self.control_fd, &mut read_fds);
                }
                libc::FD_SET(self.master_fd, &mut read_fds);
                if !write_buf.is_empty() {
                    libc::FD_SET(self.master_fd, &mut write_fds);
                }
            }

            let max_fd = if draining {
                self.master_fd + 1
            } else {
                self.master_fd.max(self.control_fd).max(stdin_fd) + 1
            };
            // Shorter timeout during drain phase (5ms) to avoid noticeable
            // latency after the command has already completed.
            let mut tv = libc::timeval {
                tv_sec: 0,
                tv_usec: if draining { 5_000 } else { 50_000 },
            };

            let sel = unsafe {
                libc::select(
                    max_fd,
                    &mut read_fds,
                    &mut write_fds,
                    std::ptr::null_mut(),
                    &mut tv,
                )
            };

            if sel < 0 {
                let errno = unsafe { *libc::__errno_location() };
                if errno == libc::EINTR {
                    continue;
                }
                break;
            }

            if sel == 0 {
                handle_idle_timeout(
                    self,
                    &mut idle_poll_count,
                    draining,
                    &mut done,
                    &nested_host_stack,
                    &remote_host_for_probe,
                    &ps1_marker_done_for,
                    &mut probe_active,
                    &probe_start,
                    &mut probe_sections,
                    &mut probe_current_section,
                    &mut skip_leading_newline,
                    &mut probe_for_ai,
                    &mut pending_ai_question,
                    &mut interceptor,
                    &secret_vault,
                    &mut pending_response,
                    &show,
                    session_command_just_sent,
                    &mut followup_capturing,
                    &mut followup_prompt_seen,
                    &mut followup_interrupt_countdown,
                    &mut ps1_echo_suppressor,
                    &mut ps1_pending_flush,
                    &mut probe_injected,
                    at_password_prompt,
                    in_search_mode,
                    &mut nested_probe_pending,
                    &mut followup_captured,
                    &mut pending_followup,
                    &mut ai_cancelled,
                    stdin_fd,
                    &mut skip_echo_cmd,
                );
                continue;
            }

            // Write buffered data.
            if unsafe { libc::FD_ISSET(self.master_fd, &write_fds) } && !write_buf.is_empty() {
                match unsafe {
                    libc::write(
                        self.master_fd,
                        write_buf.as_ptr() as *const libc::c_void,
                        write_buf.len(),
                    )
                } {
                    n if n > 0 => {
                        write_buf.drain(..n as usize);
                    }
                    _ => {
                        write_buf.clear();
                    }
                }
            }

            // Read stdin -> interceptor or master (only during normal phase).
            if !draining
                && unsafe { libc::FD_ISSET(stdin_fd, &read_fds) }
                && handle_stdin_batch(
                    self,
                    stdin_fd,
                    is_session,
                    &mut stream_filter,
                    &mut idle_poll_count,
                    &mut write_buf,
                    &mut interceptor,
                    &mut stdin_shadow,
                    &show,
                    &mut skip_leading_newline,
                    &mut remote_info_for_probe,
                    &mut remote_host_for_probe,
                    &mut nested_host_stack,
                    &mut ps1_marker_done_for,
                    &mut ps1_marker_done_stack,
                    &shared_host,
                    &mut probe_injected,
                    &mut probe_active,
                    &mut nested_probe_pending,
                    &mut session_command_just_sent,
                    &mut probe_sections,
                    &mut probe_current_section,
                    &mut probe_start,
                    &mut output_ssh_scan,
                    &mut nested_confirm_buf,
                    &mut at_password_prompt,
                    &mut in_search_mode,
                    &mut stdin_in_search,
                    &mut followup_capturing,
                    &mut ai_cancelled,
                    &mut followup_captured,
                    &mut pending_followup,
                    &mut followup_interrupt_countdown,
                    &secret_check,
                    &secret_vault,
                    &mut pending_response,
                    &mut probe_for_ai,
                    &mut pending_ai_question,
                )
            {
                continue;
            }

            // Read master -> stdout.
            if unsafe { libc::FD_ISSET(self.master_fd, &read_fds) } {
                let mut tmp = [0u8; 8192];
                match unsafe {
                    libc::read(
                        self.master_fd,
                        tmp.as_mut_ptr() as *mut libc::c_void,
                        tmp.len(),
                    )
                } {
                    n if n > 0 => {
                        idle_poll_count = 0;
                        let mut data = &tmp[..n as usize];
                        if skip_leading_newline {
                            // Only strip a bare leading CR-LF or LF that
                            // came from stale prompt rendering.  Do NOT
                            // discard actual command output.
                            if data.starts_with(b"\r\n") {
                                data = &data[2..];
                            } else if data.starts_with(b"\n") {
                                data = &data[1..];
                            }
                            skip_leading_newline = false;
                        }
                        // Strip the remote shell's echo of an injected command.
                        if let Some(ref echo_cmd) = skip_echo_cmd {
                            let pattern = format!("{}\r\n", echo_cmd).into_bytes();
                            if data.starts_with(&pattern) {
                                data = &data[pattern.len()..];
                            } else {
                                let pattern_cr = format!("{}\r", echo_cmd).into_bytes();
                                if data.starts_with(&pattern_cr) {
                                    data = &data[pattern_cr.len()..];
                                }
                            }
                            skip_echo_cmd = None;
                        }
                        // Drop stale PS1 echo suppressor on the read path so a
                        // long-running suppressor can't strip legitimate output
                        // containing `PS1=...` text the user types >10s after
                        // the injection. Idle-poll enforcement alone is not
                        // enough: under continuous PTY output the idle branch
                        // never runs.
                        if let Some(ref sup) = ps1_echo_suppressor {
                            if sup.started.elapsed() >= Ps1EchoSuppressor::TIMEOUT {
                                debug!(
                                    "ps1 echo suppressor timed out after {:?} (read path), dropping",
                                    sup.started.elapsed()
                                );
                                if !sup.pending.is_empty() {
                                    ps1_pending_flush.extend_from_slice(&sup.pending);
                                }
                                ps1_echo_suppressor = None;
                            }
                        }
                        // Strip PS1 marker echo into an owned buffer so the
                        // cleaned bytes flow through the rest of the pipeline
                        // (output_buf, followup_captured, ssh_scan, display)
                        // instead of leaking the raw `PS1=...` command into
                        // recorded output or LLM followup context. Prepend any
                        // bytes flushed from a suppressor that timed out
                        // mid-echo so they still reach the user.
                        let cleaned_data: Vec<u8> = if !ps1_pending_flush.is_empty() {
                            let mut v = std::mem::take(&mut ps1_pending_flush);
                            if let Some(ref mut sup) = ps1_echo_suppressor {
                                v.extend_from_slice(&strip_ps1_echo(data, sup));
                            } else {
                                v.extend_from_slice(data);
                            }
                            v
                        } else if let Some(ref mut sup) = ps1_echo_suppressor {
                            strip_ps1_echo(data, sup)
                        } else {
                            data.to_vec()
                        };
                        // Drop the suppressor once it has nothing left to strip.
                        if let Some(ref sup) = ps1_echo_suppressor {
                            if sup.remaining == 0 {
                                ps1_echo_suppressor = None;
                            }
                        }
                        let data: &[u8] = &cleaned_data;
                        if !data.is_empty() {
                            output_buf.extend_from_slice(data);
                            // A full-screen child is waiting for the real
                            // terminal's answers: stop dropping reports from
                            // stdin from here on (see term_stream).
                            stream_filter.observe_child_output(data);
                            // Clear session command grace period once we receive output.
                            // The remote has responded (password prompt, shell prompt,
                            // or other output) - no need to delay probe injection further.
                            session_command_just_sent = false;
                            // Feed interceptor for line-start tracking and output buffering
                            if is_session {
                                interceptor.feed_pty_output(data);
                            }
                            // Detect password prompt regardless of probe state.
                            // SSH shows "password:" before authentication. The probe
                            // must not be injected during this phase.
                            let text = String::from_utf8_lossy(data);
                            if text.to_lowercase().contains("password") {
                                at_password_prompt = true;
                            }
                            // Capture probe output silently.
                            // The probe command uses printf to build markers so
                            // only 5 output markers appear (no echo contamination).
                            // Sections [1..] hold the real data.
                            let was_probe_active = probe_active;
                            if probe_active {
                                let text = String::from_utf8_lossy(data);
                                let marker = aish_hosts::probe_marker();
                                let mut remaining: &str = text.as_ref();
                                while let Some(pos) = remaining.find(marker) {
                                    // Capture text before this marker within the
                                    // current chunk (e.g. shell output between
                                    // two markers that arrive in the same chunk).
                                    probe_current_section.push_str(&remaining[..pos]);
                                    probe_sections.push(std::mem::take(&mut probe_current_section));
                                    remaining = &remaining[pos + marker.len()..];
                                }
                                probe_current_section.push_str(remaining);

                                // 5 markers = 6 sections (5 in probe_sections
                                // + 1 in probe_current_section after the last
                                // marker).  Data starts at [1].
                                if probe_sections.len() >= PROBE_MARKER_COUNT {
                                    probe_active = false;
                                    // Append the trailing section (text after
                                    // the last marker, e.g. locale data).
                                    probe_sections.push(std::mem::take(&mut probe_current_section));
                                    debug!(
                                        "probe: {} sections found (incl. trailing)",
                                        probe_sections.len(),
                                    );
                                    for (i, s) in probe_sections.iter().enumerate() {
                                        debug!(
                                            "probe section[{}]: {:?}",
                                            i,
                                            &s[..s.len().min(200)]
                                        );
                                    }
                                    let data_sections = &probe_sections[1..];
                                    let info = aish_hosts::parse_probe_output(data_sections);
                                    debug!(
                                        "probe parsed: os={}, kernel={}, shell={}, user={}, home={}, locale={}",
                                        info.os, info.kernel, info.shell, info.user, info.home, info.locale,
                                    );
                                    if let Some(ref host_key) = remote_host_for_probe {
                                        let mut profile =
                                            aish_hosts::get_or_create_profile(host_key);
                                        profile.system = info;
                                        profile.last_updated = chrono::Utc::now();
                                        if let Err(e) = aish_hosts::save_profile(&profile) {
                                            debug!("probe: failed to save profile: {}", e);
                                        } else {
                                            debug!("probe: profile saved for {}", host_key);
                                        }
                                    }
                                    probe_sections.clear();
                                    probe_current_section.clear();
                                    // Send CR to refresh the remote shell prompt,
                                    // since it was swallowed by the probe guard.
                                    unsafe {
                                        libc::write(
                                            self.master_fd,
                                            b"\r".as_ptr() as *const libc::c_void,
                                            1,
                                        );
                                    }
                                    skip_leading_newline = true;

                                    // If this probe was triggered on-demand
                                    // by the AI, invoke the AI callback now.
                                    if probe_for_ai {
                                        probe_for_ai = false;
                                        if let Some(question) = pending_ai_question.take() {
                                            let ec = self.command_state.last_exit_code();
                                            let resp = interceptor.call_ai(
                                                question,
                                                ec,
                                                secret_vault.as_ref(),
                                            );
                                            interceptor.finish_ai();
                                            if let Some(response) = resp {
                                                pending_response = Some(response);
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
                            // Capture output for followup analysis
                            if followup_capturing {
                                followup_captured.extend_from_slice(data);
                                // Detect remote shell prompt to speed up
                                // followup completion.  After the command
                                // finishes the shell prints a prompt (e.g.
                                // "[root@host ~]# ").  Once seen we reduce
                                // the idle threshold from ~5 s to ~500 ms.
                                // Check the accumulated buffer tail (not just
                                // the current chunk) so prompt patterns split
                                // across SSH packets are still detected.
                                if !followup_prompt_seen && followup_captured.len() >= 2 {
                                    let tail = &followup_captured
                                        [followup_captured.len().saturating_sub(4)..];
                                    if tail.ends_with(b"# ")
                                        || tail.ends_with(b"$ ")
                                        || tail.ends_with(b"#\r")
                                        || tail.ends_with(b"$\r")
                                    {
                                        followup_prompt_seen = true;
                                    }
                                }
                            }
                            // Scan PTY output for nested SSH commands and
                            // connection-close messages.  This catches cases
                            // the keystroke buffer cannot (history, paste,
                            // reverse-i-search, etc.).
                            // Nested SSH detection: run when not currently in a probe
                            // (but NOT checking was_probe_active, so we detect immediately
                            // after a probe completes without waiting for another cycle).
                            if !probe_active && is_session && !nested_probe_pending {
                                let text = String::from_utf8_lossy(data);
                                output_ssh_scan.push_str(&text);
                                // Detect successful auth: shell prompt (# or $)
                                // means user has logged in, password phase is over.
                                if at_password_prompt
                                    && (text.contains("# ")
                                        || text.contains("$ ")
                                        || text.contains("#\r")
                                        || text.contains("$\r"))
                                {
                                    at_password_prompt = false;
                                }
                                // Detect history search mode: Ctrl+R shows "^R"
                                // and Ctrl+S shows "^S" in the PTY output.
                                // Don't inject probe during search - it would
                                // corrupt the search input. Clear on shell
                                // prompt (search cancelled/completed).
                                if text.contains("^R") || text.contains("^S") {
                                    in_search_mode = true;
                                }
                                if in_search_mode
                                    && (text.contains("# ")
                                        || text.contains("$ ")
                                        || text.contains("#\r")
                                        || text.contains("$\r"))
                                {
                                    in_search_mode = false;
                                }
                                // Trim to last complete line boundary to keep
                                // line-based scanning reliable.
                                if output_ssh_scan.len() > 2048 {
                                    let mut keep = output_ssh_scan.len() - 2048;
                                    // Align to a valid UTF-8 char boundary
                                    // to avoid panicking on multi-byte chars.
                                    while keep > 0 && !output_ssh_scan.is_char_boundary(keep) {
                                        keep -= 1;
                                    }
                                    let drain_end = output_ssh_scan[..keep]
                                        .rfind('\n')
                                        .map(|pos| pos + 1)
                                        .unwrap_or(keep);
                                    output_ssh_scan.drain(..drain_end);
                                }
                                if let Some(host) = scan_output_for_ssh_host(&output_ssh_scan) {
                                    debug!(
                                        "nested SSH detected in output: {} -> {}, scan_buf_len={}",
                                        remote_host_for_probe.as_deref().unwrap_or("?"),
                                        host,
                                        output_ssh_scan.len(),
                                    );
                                    const MAX_NESTING: usize = 8;
                                    if nested_host_stack.len() >= MAX_NESTING {
                                        debug!(
                                            "nested SSH: max nesting ({}) reached, ignoring",
                                            MAX_NESTING
                                        );
                                    } else {
                                        // Push the OUTER session's structured
                                        // info so a pop restores user/port/
                                        // jumps. If the outer info is missing
                                        // (e.g. scanner fired before any prior
                                        // parse populated it), fall back to a
                                        // synthesized minimal info so the stack
                                        // depth still matches ps1_marker_done_stack.
                                        let outer =
                                            remote_info_for_probe.take().unwrap_or_else(|| {
                                                SshCommandInfo {
                                                    user: None,
                                                    host: host.clone(),
                                                    jump_chain: Vec::new(),
                                                    dest_raw: host.clone(),
                                                }
                                            });
                                        nested_host_stack.push(outer);
                                        ps1_marker_done_stack.push(ps1_marker_done_for.take());
                                        // Output-scan path only knows the host
                                        // string for the NEW destination —
                                        // synthesize a minimal SshCommandInfo
                                        // so the injection block still has the
                                        // structured form it expects. The
                                        // outer info was already pushed above
                                        // with full fidelity.
                                        remote_info_for_probe = Some(SshCommandInfo {
                                            user: None,
                                            host: host.clone(),
                                            jump_chain: Vec::new(),
                                            dest_raw: host.clone(),
                                        });
                                        remote_host_for_probe = Some(host.clone());
                                        if let Some(ref sh) = shared_host {
                                            let prev = sh.lock().unwrap().clone();
                                            *sh.lock().unwrap() = Some(host.clone());
                                            tracing::debug!(
                                                "output_scan: updated shared_host {:?} -> {:?}",
                                                prev,
                                                host
                                            );
                                        }
                                        probe_injected = false;
                                        probe_active = false;
                                        nested_probe_pending = true;
                                        // Reset grace period for the new nested session
                                        session_command_just_sent = true;
                                        probe_sections.clear();
                                        probe_current_section.clear();
                                        probe_start = None;
                                        output_ssh_scan.clear();
                                        at_password_prompt = false;
                                        in_search_mode = false;
                                        // Do NOT inject the PS1 marker here.
                                        // Bash always shows its first prompt
                                        // BEFORE reading stdin, so the bytes
                                        // could only affect the second prompt
                                        // onwards — same as the late-injection
                                        // path below. Worse, writing here would
                                        // send the bytes across every SSH hop
                                        // in the chain (high loss probability
                                        // for nested SSH), and setting
                                        // `ps1_marker_done_for = Some(host)`
                                        // would permanently disable the
                                        // late-injection retry. Let the
                                        // late-injection block handle it: it
                                        // fires the moment the first remote
                                        // prompt arrives, and re-fires if the
                                        // first attempt's bytes are lost.
                                    }
                                } else if !output_ssh_scan.contains('\n') {
                                    // No complete line yet — skip scan
                                } else {
                                    let tail = if output_ssh_scan.len() > 500 {
                                        let start = output_ssh_scan.len() - 500;
                                        // align to char boundary
                                        let mut s = start;
                                        while s < output_ssh_scan.len()
                                            && !output_ssh_scan.is_char_boundary(s)
                                        {
                                            s += 1;
                                        }
                                        &output_ssh_scan[s..]
                                    } else {
                                        output_ssh_scan.as_str()
                                    };
                                    debug!(
                                        "SSH scan: no host found, buf_len={}, \
                                         current_host={:?}, stack_len={}, \
                                         tail={:?}",
                                        output_ssh_scan.len(),
                                        remote_host_for_probe,
                                        nested_host_stack.len(),
                                        tail,
                                    );
                                }
                                if let Some(closed_host) =
                                    scan_output_for_disconnect(&output_ssh_scan)
                                {
                                    let current_host = remote_host_for_probe
                                        .as_deref()
                                        .map(|h| h.rsplit('@').next().unwrap_or(h));
                                    let is_current = current_host.is_some_and(|h| h == closed_host);
                                    if is_current {
                                        if !nested_host_stack.is_empty() {
                                            debug!(
                                                "nested SSH disconnect (current: {:?}, closed: {})",
                                                remote_host_for_probe, closed_host
                                            );
                                            if let Some(prev_info) = nested_host_stack.pop() {
                                                // The stack stores the full outer
                                                // SshCommandInfo — restore it
                                                // directly so user/port/jumps
                                                // (and the root-user danger flag)
                                                // survive the round-trip. For the
                                                // resumed outer session the
                                                // ps1_marker_done_for is restored
                                                // below so no re-injection fires,
                                                // but keeping the structured info
                                                // correct matters if a later
                                                // nested-ssh re-pushes or if a
                                                // race clears ps1_marker_done_for.
                                                let prev_host = prev_info.dest_raw.clone();
                                                remote_info_for_probe = Some(prev_info);
                                                remote_host_for_probe = Some(prev_host.clone());
                                                // Restore the outer session's
                                                // ps1_marker_done_for so we do not
                                                // re-inject (the outer bash's PS1
                                                // still has the marker from the
                                                // initial injection).
                                                ps1_marker_done_for =
                                                    ps1_marker_done_stack.pop().flatten();
                                                if let Some(ref sh) = shared_host {
                                                    *sh.lock().unwrap() = Some(prev_host);
                                                }
                                                probe_injected = true;
                                                probe_active = false;
                                                nested_probe_pending = false;
                                                probe_sections.clear();
                                                probe_current_section.clear();
                                                ps1_echo_suppressor = None;
                                            }
                                        } else {
                                            // Non-nested disconnect: user ran
                                            // `aish` (no args) then typed ssh
                                            // manually, so nested_host_stack was
                                            // never pushed (only
                                            // remote_host_for_probe was set on
                                            // stdin-shadow detection). The ssh
                                            // child has exited; clear session
                                            // state so the next local-bash prompt
                                            // is treated as local (no PS1 marker
                                            // injection, no probe targeting a
                                            // dead host). Without this clear,
                                            // remote_host_for_probe stays
                                            // Some("host") and aish keeps waiting
                                            // for a remote PromptReady that will
                                            // never come — the UI hangs.
                                            debug!(
                                                "outer SSH disconnect (closed: {}), \
                                                 clearing session state and exiting loop",
                                                closed_host
                                            );
                                            remote_info_for_probe = None;
                                            remote_host_for_probe = None;
                                            ps1_marker_done_for = None;
                                            probe_injected = true;
                                            probe_active = false;
                                            nested_probe_pending = false;
                                            probe_sections.clear();
                                            probe_current_section.clear();
                                            ps1_echo_suppressor = None;
                                            if let Some(ref sh) = shared_host {
                                                *sh.lock().unwrap() = None;
                                            }
                                            // Exit the main loop. The ssh
                                            // session has ended — this
                                            // command is definitively done.
                                            // We must NOT rely on the next
                                            // PromptReady to drive
                                            // `command_state.handle_event`
                                            // → `draining = true`, because
                                            // `active_submission` may have
                                            // been consumed earlier in the
                                            // long ssh session (e.g. by a
                                            // spurious PromptReady from a
                                            // PROMPT_COMMAND replay), in
                                            // which case take_submission
                                            // returns None and the loop
                                            // hangs forever waiting for a
                                            // matching submission that
                                            // never comes.
                                            done = true;
                                        }
                                        output_ssh_scan.clear();
                                        nested_confirm_buf.clear();
                                    }
                                }
                            }
                            // Nested SSH failure detection — independent of
                            // the `!nested_probe_pending` gate above and also
                            // independent of `nested_probe_pending` itself.
                            // When a nested ssh was just confirmed (y-pressed)
                            // but the remote reports a connection failure
                            // (host unreachable, refused, timed out, auth
                            // failure, etc.), roll back the nested state so
                            // the PS1 injection block doesn't fire on the
                            // next outer-shell prompt. Without this, the
                            // state machine keeps the dead host as
                            // `remote_host_for_probe`, triggering
                            // `probe_remote_command` (5s blocking read) on the
                            // next prompt the outer bash emits after the
                            // failed ssh, and injecting the dead host's PS1
                            // marker in front of the outer host's marker
                            // (visible as `[ssh:dead] [ssh:outer] [prompt]`).
                            //
                            // Important: we cannot gate this on
                            // `nested_probe_pending` because the idle-detector
                            // at line ~1485 clears that flag after
                            // `SESSION_CMD_IDLE_GRACE` (~1.15s) regardless of
                            // whether ssh has finished — and ssh's
                            // ConnectTimeout can be 5s+ (DEFAULT_SSH_CONNECT_TIMEOUT).
                            // Run whenever we have a parent session on the
                            // stack; the recognized-failure patterns are
                            // specific enough that normal session output will
                            // not trip them.
                            if !probe_active && is_session && !nested_host_stack.is_empty() {
                                let text = String::from_utf8_lossy(data);
                                if scan_output_for_ssh_failure(&text).is_some() {
                                    debug!(
                                        "nested SSH failure detected (current: {:?}), \
                                         rolling back to outer session",
                                        remote_host_for_probe
                                    );
                                    if let Some(prev_info) = nested_host_stack.pop() {
                                        let prev_host = prev_info.dest_raw.clone();
                                        remote_info_for_probe = Some(prev_info);
                                        remote_host_for_probe = Some(prev_host.clone());
                                        ps1_marker_done_for = ps1_marker_done_stack.pop().flatten();
                                        if let Some(ref sh) = shared_host {
                                            *sh.lock().unwrap() = Some(prev_host);
                                        }
                                        probe_injected = true;
                                        probe_active = false;
                                        nested_probe_pending = false;
                                        probe_sections.clear();
                                        probe_current_section.clear();
                                        ps1_echo_suppressor = None;
                                        // Don't try to reuse output_ssh_scan
                                        // after rolling back: clear it so the
                                        // next outer-shell output doesn't
                                        // match a stale failure marker.
                                        output_ssh_scan.clear();
                                        nested_confirm_buf.clear();
                                    }
                                }
                            }
                            // When inside an SSH/telnet/... session, bake a
                            // `[ssh:host]` marker into the remote PS1 so it
                            // appears in front of every prompt on the same
                            // line. We do this by sending a `PS1=...` command
                            // to the remote shell once per host: bash's
                            // readline then renders the marker itself, so
                            // cursor-column tracking stays correct and
                            // arrow-key / Ctrl-R / Tab redraws don't garble
                            // the display.
                            //
                            // This block is intentionally OUTSIDE the
                            // `!probe_active && !was_probe_active` display
                            // gate below: the probe-completes chunk is exactly
                            // when the first remote prompt arrives, and we
                            // must inject on that chunk even though display
                            // of probe internals is suppressed.
                            //
                            // Conditions: only fire on a clean prompt-looking
                            // chunk (so we don't interrupt the user mid-type),
                            // skip during password entry and reverse-i-search,
                            // and only once per host so nested SSH gets its
                            // own marker.
                            //
                            // Nested-SSH success gate: when inside an outer
                            // SSH session, REQUIRE a positive success signal
                            // (password prompt or "Last login:" MOTD) before
                            // injecting the inner host's marker. Without this,
                            // a cancelled ssh (Ctrl+C before auth, which
                            // produces no error output) leaves the state
                            // machine pointing at the dead inner host, and the
                            // next outer-shell prompt triggers a stale
                            // injection — `[ssh:dead] [ssh:outer] [prompt]`.
                            //
                            // MOTD spans chunks, so we accumulate
                            // `nested_confirm_buf` across iterations but only
                            // scan it when this chunk looks like a prompt (the
                            // sole consumer) — avoids re-stripping ANSI over
                            // the whole 8KB buffer per chunk.
                            let nested_needs_success_signal = !nested_host_stack.is_empty();
                            if nested_needs_success_signal && !data.is_empty() {
                                nested_confirm_buf.push_str(&String::from_utf8_lossy(data));
                                if nested_confirm_buf.len() > 8 * 1024 {
                                    // Cap memory: keep only the last 8KB
                                    // (issue #497: byte-index truncation
                                    // used to panic inside a multi-byte
                                    // char).
                                    truncate_to_tail(&mut nested_confirm_buf, 8 * 1024);
                                }
                            }
                            if is_session
                                && !at_password_prompt
                                && !in_search_mode
                                && !interceptor.is_ai_processing()
                                && ps1_marker_done_for != remote_host_for_probe
                                && last_line_is_remote_prompt(data)
                                && (!nested_needs_success_signal
                                    || scan_output_for_ssh_success(&nested_confirm_buf))
                            {
                                // Both the structured info and the legacy host
                                // string are sourced from the same parse; gate
                                // the injection on having both (defensive —
                                // they should always be set together).
                                if let (Some(info), Some(host)) = (
                                    remote_info_for_probe.as_ref(),
                                    remote_host_for_probe.as_deref(),
                                ) {
                                    // Determine shell kind from prompt shape.
                                    // Bash default covers `$ `, `# `, and
                                    // bracketed prompts; zsh `% `; fish `> `.
                                    // Unknown (no last line) falls back to
                                    // Bash — safest default, also most common.
                                    let shell_kind = match stripped_last_line(data) {
                                        Some(s) if s.ends_with(b"% ") => ShellKind::Zsh,
                                        Some(s) if s.ends_with(b"> ") => ShellKind::Fish,
                                        Some(_) => ShellKind::Bash,
                                        None => ShellKind::Bash,
                                    };
                                    let is_bash = matches!(shell_kind, ShellKind::Bash);

                                    // Git hook only makes sense for bash; honour
                                    // the user's enable_remote_git_prompt toggle.
                                    let enable_git = enable_remote_git_prompt && is_bash;

                                    // Probe only when rich mode is on AND shell
                                    // is bash — non-bash shells can't host the
                                    // PROMPT_COMMAND hook so the segments would
                                    // never update anyway. The probe blocks the
                                    // PTY thread for up to 5s, but runs exactly
                                    // once per host on first prompt.
                                    let mut snapshot = if remote_rich_prompt && is_bash {
                                        let (probe_result, residual) =
                                            probe_remote_command(self.master_fd);
                                        // Re-inject only the TRAILING bytes that
                                        // arrived after the probe body (next
                                        // prompt, resize echoes, async output).
                                        // Bytes before the start marker — i.e.
                                        // the echoed probe command itself — are
                                        // intentionally discarded by
                                        // `compute_probe_residual` to avoid
                                        // leaking the probe literal to the UI.
                                        if !residual.is_empty() {
                                            debug!(
                                                residual_len = residual.len(),
                                                "re-injecting probe trailing bytes to UI"
                                            );
                                            write_stdout_all(&residual);
                                        }
                                        let s = probe_result.unwrap_or_else(|| {
                                            RemoteContextSnapshot::minimal(shell_kind.clone())
                                        });
                                        let mut s = s;
                                        s.shell_type = shell_kind.clone();
                                        s
                                    } else {
                                        let mut s =
                                            RemoteContextSnapshot::minimal(shell_kind.clone());
                                        s.shell_type = shell_kind.clone();
                                        s
                                    };

                                    // Apply config-driven segment visibility by
                                    // mutating the snapshot so both rich and
                                    // legacy paths share one build call.
                                    if !remote_show_container {
                                        snapshot.container = None;
                                    }
                                    if !remote_show_kube {
                                        snapshot.kube_context = None;
                                        snapshot.is_kube_prod = false;
                                    }
                                    let show_venv = remote_show_venv;

                                    let danger_static =
                                        info.danger_static(&compiled_danger_patterns);
                                    let danger = danger_static.max(snapshot.kube_danger());

                                    let cmd = build_ps1_marker_command(
                                        info,
                                        &snapshot,
                                        danger,
                                        enable_git,
                                        show_venv,
                                        remote_show_container,
                                        remote_show_kube,
                                    );
                                    debug!(
                                        "PS1 inject: host={}, enable_git={}, rich={}, shell={:?}, danger={:?}, cmd_len={}, nesting={}, done_for={:?}, last_line={:?}",
                                        host,
                                        enable_git,
                                        remote_rich_prompt,
                                        snapshot.shell_type,
                                        danger,
                                        cmd.len(),
                                        nested_host_stack.len(),
                                        ps1_marker_done_for,
                                        stripped_last_line(data).as_deref().unwrap_or(&[][..]),
                                    );
                                    let master_fd = self.master_fd;
                                    let written_all = write_all_with_retry(&cmd, |remaining| {
                                        let rc = unsafe {
                                            libc::write(
                                                master_fd,
                                                remaining.as_ptr() as *const libc::c_void,
                                                remaining.len(),
                                            )
                                        };
                                        if rc < 0 {
                                            Err(std::io::Error::last_os_error()
                                                .raw_os_error()
                                                .unwrap_or(libc::EIO))
                                        } else {
                                            Ok(rc as usize)
                                        }
                                    });
                                    // Only arm the suppressor + mark done when
                                    // the full command made it into the PTY.
                                    // On partial write / EINTR-exhaustion / EPIPE
                                    // we leave ps1_marker_done_for untouched so
                                    // the next prompt-looking chunk retries the
                                    // injection instead of silently dropping it.
                                    if written_all {
                                        debug!(
                                            "PS1 inject OK: host={}, armed suppressor, remaining=2",
                                            host
                                        );
                                        ps1_echo_suppressor = Some(build_ps1_echo_suppressor(
                                            info,
                                            &snapshot,
                                            danger,
                                            enable_git,
                                            show_venv,
                                            remote_show_container,
                                            remote_show_kube,
                                        ));
                                        ps1_marker_done_for = Some(host.to_string());
                                        // Successful injection: clear the
                                        // success-signal accumulator so the
                                        // next nested ssh starts fresh.
                                        nested_confirm_buf.clear();
                                        // Re-enable the output scanner: the
                                        // current session's PS1 is fully set
                                        // up, so any future `ssh` appearing
                                        // in PTY output (typed, pasted, or
                                        // Ctrl+R-recalled) is a *nested*
                                        // session, not a re-trigger of this
                                        // one.  Without this clear the gate
                                        // `!nested_probe_pending` blocks all
                                        // scanning and Ctrl+R-launched nested
                                        // SSH goes undetected.
                                        nested_probe_pending = false;
                                    } else {
                                        debug!(
                                            "PS1 marker write failed for host {}, will retry on next prompt",
                                            host
                                        );
                                    }
                                }
                            }
                            // Display unless AI is processing or capturing probe output.
                            // Use was_probe_active to prevent leaking the chunk where
                            // probe completes (probe_active changes to false mid-parse).
                            // PS1 echo stripping already happened above (before output_buf
                            // was extended), so `data` here is the cleaned slice.
                            if !interceptor.is_ai_processing()
                                && !probe_active
                                && !was_probe_active
                                && !data.is_empty()
                            {
                                write_stdout_all(data);
                                if let Some(ref cb) = on_output {
                                    let text = String::from_utf8_lossy(data);
                                    cb(&text);
                                }
                            }
                        }
                    }
                    0 => {
                        // EOF on master_fd means the bash slave closed --
                        // the child process exited.
                        debug!("master_fd EOF, marking not running and done");
                        self.running.store(false, Ordering::SeqCst);
                        done = true;
                    }
                    _ => {}
                }
            }

            if process_pending_response(
                &mut pending_response,
                &mut ai_cancelled,
                &mut skip_leading_newline,
                stdin_fd,
                master_fd,
                &interceptor,
                &secret_vault,
                &show,
                &on_output,
                &mut skip_echo_cmd,
                &mut followup_captured,
                &mut followup_capturing,
                &mut followup_prompt_seen,
                &mut pending_followup,
                &mut idle_poll_count,
            ) {
                continue;
            }

            // Read control pipe for events (only during normal phase).
            if !draining && unsafe { libc::FD_ISSET(self.control_fd, &read_fds) } {
                handle_control_pipe(
                    self,
                    &output_buf,
                    &mut deferred_control_events,
                    &mut deferred_since,
                    &mut result_exit_code,
                    &mut result_cwd,
                    &mut write_buf,
                    &mut draining,
                    &mut done,
                );
            }

            flush_deferred_control_events(
                self,
                &output_buf,
                &mut deferred_control_events,
                &mut deferred_since,
                &mut result_exit_code,
                &mut result_cwd,
                &mut write_buf,
                &mut draining,
            );
        }

        // Restore terminal.
        if let Some(ref saved) = saved_termios {
            let _ = tcsetattr(stdin_borrowed, SetArg::TCSANOW, saved);
        }

        // A held-back report prefix never completed. Do not inject it into the
        // next prompt as if the user had typed it.
        if !stream_filter.flush().is_empty() {
            debug!("discarded incomplete terminal report from stdin at command end");
        }

        // Decode captured output, stripping ANSI escape sequences for a clean
        // text representation suitable for LLM context.
        let raw_output = String::from_utf8_lossy(&output_buf).to_string();
        let output = strip_ansi_escapes(&raw_output);
        result_exit_code = crate::exit_code::infer_exit_code_from_output(result_exit_code, &output);

        Ok((result_exit_code, result_cwd, output))
    }
}
