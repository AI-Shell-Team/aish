use super::super::dialogs::{
    drain_stdin_trailing, handle_ask_user_interaction, screen_injected_command,
};
use super::super::ssh_output::close_unclosed_heredoc;

pub(super) fn process_idle_pending_response(
    pending_response: &mut Option<crate::AiResponse>,
    ai_cancelled: &mut bool,
    skip_leading_newline: &mut bool,
    stdin_fd: libc::c_int,
    master_fd: libc::c_int,
    interceptor: &crate::SessionInterceptor,
    secret_vault: &Option<std::sync::Arc<std::sync::Mutex<aish_security::secret::SecretVault>>>,
    show: &dyn Fn(&str),
    skip_echo_cmd: &mut Option<String>,
    followup_captured: &mut Vec<u8>,
    followup_capturing: &mut bool,
    followup_prompt_seen: &mut bool,
    pending_followup: &mut Option<Box<crate::FollowupCallback>>,
    idle_poll_count: &mut u32,
) {
    // Process pending AI response (multi-round chaining).
    // Must happen here — the `continue` below skips the
    // normal pending_response block after the master-fd read.
    // Guard: if a previous Ctrl+C hard-aborted, skip all further
    // pending responses and return to the shell prompt.
    if *ai_cancelled {
        // Consume and discard any pending response; fire-and-forget
        // the followup so the LLM thread receives output instead of
        // "Channel closed" when the output_sender is dropped.
        if let Some(response) = pending_response.take() {
            if let Some(followup) = response.followup {
                std::thread::spawn(move || {
                    let _ = followup("Command cancelled by user");
                });
            }
            *skip_leading_newline = true;
            unsafe {
                libc::write(master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
            }
        }
        return;
    }
    if let Some(response) = pending_response.take() {
        // Handle ask_user first — it may produce a new pending_response
        if let Some((request, channel)) = response.ask_user {
            let aborted = handle_ask_user_interaction(
                request,
                channel,
                stdin_fd,
                master_fd,
                pending_response,
                &interceptor,
            );
            if aborted {
                *ai_cancelled = true;
                *pending_response = None;
                *skip_leading_newline = true;
                unsafe {
                    libc::write(master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
                }
            }
            // If ask_user produced a final response, fall through
            // to process it on the next iteration.
            return;
        }
        if let Some(ref cmd) = response.command {
            let tool_text = aish_i18n::t_with_args("shell.session.tool_bash", &{
                let mut m = std::collections::HashMap::new();
                m.insert("command".to_string(), cmd.clone());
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
            let approved =
                match unsafe { libc::read(stdin_fd, ans.as_mut_ptr() as *mut libc::c_void, 1) } {
                    1 => {
                        // Ctrl+C: hard abort — skip followup entirely
                        if ans[0] == 0x03 {
                            show("^C\r\n");
                            drain_stdin_trailing(stdin_fd, master_fd);
                            *ai_cancelled = true;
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
                            show(std::str::from_utf8(echo).unwrap_or("y\r\n"));
                            // Drain trailing newline/CR so it doesn't leak
                            // into the next read cycle.
                            drain_stdin_trailing(stdin_fd, master_fd);
                            ans[0] == b'y' || ans[0] == b'Y' || ans[0] == b'\r' || ans[0] == b'\n'
                        }
                    }
                    _ => false,
                };
            if approved {
                // InputGuard: AI-generated commands must clear
                // the same safety gate as user-typed ones,
                // even after the generic Y/n approval. Screen
                // the placeholder form (still contains <SECRET>
                // tokens) so any InputGuard display message
                // never leaks real secret values.
                if !screen_injected_command(&interceptor, stdin_fd, master_fd, cmd) {
                    if let Some(followup) = response.followup {
                        std::thread::spawn(move || {
                            let _ = followup("Command cancelled by user");
                        });
                    }
                    *ai_cancelled = true;
                    *skip_leading_newline = true;
                    unsafe {
                        libc::write(master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
                    }
                    return;
                }
                // Restore secret placeholders in the AI-generated command
                let mut cmd_restored = cmd.clone();
                if let Some(ref vault) = secret_vault {
                    let vault_guard = vault.lock().unwrap();
                    let (restored, count) = vault_guard.restore(cmd);
                    if count > 0 {
                        let mut rargs = std::collections::HashMap::new();
                        rargs.insert("count".to_string(), count.to_string());
                        let msg = aish_i18n::t_with_args("shell.security.secret.restored", &rargs);
                        let info = format!("\x1b[2m{}\x1b[0m\r\n", msg);
                        unsafe {
                            libc::write(
                                libc::STDOUT_FILENO,
                                info.as_ptr() as *const libc::c_void,
                                info.len(),
                            );
                        }
                        cmd_restored = restored;
                    }
                }
                // Show "Running..." feedback
                let running_msg = format!(
                    "\x1b[90m{}\x1b[0m\r\n",
                    aish_i18n::t("shell.session.running")
                );
                show(&running_msg);
                let safe_cmd = close_unclosed_heredoc(&cmd_restored);
                *skip_echo_cmd = Some(safe_cmd.clone());
                let mut inject = safe_cmd.as_bytes().to_vec();
                inject.push(b'\r');
                unsafe {
                    libc::write(
                        master_fd,
                        inject.as_ptr() as *const libc::c_void,
                        inject.len(),
                    );
                }
                if response.followup.is_some() {
                    followup_captured.clear();
                    *followup_capturing = true;
                    *followup_prompt_seen = false;
                    *pending_followup = response.followup;
                    // Reset idle counter so the new command
                    // gets a fresh grace period instead of
                    // inheriting the stale count from the
                    // previous followup round.
                    *idle_poll_count = 0;
                }
            } else if *ai_cancelled {
                // Hard abort: print cancel and return to shell.
                // Fire-and-forget the followup so the LLM thread
                // receives output instead of "Channel closed".
                let cancel_msg = format!(
                    "\x1b[33m{}\x1b[0m\r\n",
                    aish_i18n::t("shell.command_cancelled")
                );
                show(&cancel_msg);
                unsafe {
                    libc::write(master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
                }
                if let Some(followup) = response.followup {
                    std::thread::spawn(move || {
                        let _ = followup("Command cancelled by user");
                    });
                }
                *skip_leading_newline = true;
            } else {
                let cancel_msg = format!(
                    "\x1b[33m{}\x1b[0m\r\n",
                    aish_i18n::t("shell.command_cancelled")
                );
                show(&cancel_msg);
                unsafe {
                    libc::write(master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
                }
                // User rejected the command — terminate the
                // entire tool chain, not just this command.
                // Fire-and-forget the followup so the LLM
                // thread receives output instead of "Channel
                // closed" when the sender is dropped.
                if let Some(followup) = response.followup {
                    std::thread::spawn(move || {
                        let _ = followup("Command rejected by user. Stop calling bash tools and adjust your approach.");
                    });
                }
                *skip_leading_newline = true;
            }
        } else {
            if !response.display_text.is_empty() {
                let mut msg = response.display_text.clone();
                msg.push_str("\r\n");
                show(&msg);
            }
            unsafe {
                libc::write(master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
            }
        }
    }
}

pub(super) fn process_pending_response(
    pending_response: &mut Option<crate::AiResponse>,
    ai_cancelled: &mut bool,
    skip_leading_newline: &mut bool,
    stdin_fd: libc::c_int,
    master_fd: libc::c_int,
    interceptor: &crate::SessionInterceptor,
    secret_vault: &Option<std::sync::Arc<std::sync::Mutex<aish_security::secret::SecretVault>>>,
    show: &dyn Fn(&str),
    on_output: &Option<Box<dyn Fn(&str) + Send>>,
    skip_echo_cmd: &mut Option<String>,
    followup_captured: &mut Vec<u8>,
    followup_capturing: &mut bool,
    followup_prompt_seen: &mut bool,
    pending_followup: &mut Option<Box<crate::FollowupCallback>>,
    idle_poll_count: &mut u32,
) -> bool {
    // Process pending AI response (from TriggerAi or followup chain).
    if let Some(response) = pending_response.take() {
        // Guard: if a previous Ctrl+C hard-aborted, skip all further
        // pending responses and return to the shell prompt.
        if *ai_cancelled {
            if let Some(followup) = response.followup {
                std::thread::spawn(move || {
                    let _ = followup("Command cancelled by user");
                });
            }
            *skip_leading_newline = true;
            unsafe {
                libc::write(master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
            }
            return true;
        }
        // Handle ask_user first
        if let Some((request, channel)) = response.ask_user {
            let aborted = handle_ask_user_interaction(
                request,
                channel,
                stdin_fd,
                master_fd,
                pending_response,
                &interceptor,
            );
            if aborted {
                *ai_cancelled = true;
                *pending_response = None;
                *skip_leading_newline = true;
                unsafe {
                    libc::write(master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
                }
            }
            // pending_response may now contain the final AI response
            // which will be processed on the next loop iteration.
        } else if let Some(ref cmd) = response.command {
            // Show tool indicator matching local aish style
            let tool_text = aish_i18n::t_with_args("shell.session.tool_bash", &{
                let mut m = std::collections::HashMap::new();
                m.insert("command".to_string(), cmd.clone());
                m
            });
            let tool_line = format!("\x1b[36m{}\x1b[0m\r\n", tool_text);
            // Display directly (terminal cursor is already on a new line
            // after user input).  Record with leading \r\n so the cast
            // replay starts the indicator on a fresh line.
            let _ = unsafe {
                libc::write(
                    libc::STDOUT_FILENO,
                    tool_line.as_ptr() as *const libc::c_void,
                    tool_line.len(),
                )
            };
            if let Some(ref cb) = on_output {
                cb(&format!("\r\n{}", tool_line));
            }

            // Confirmation prompt before execution
            let confirm = format!(
                "\x1b[33m{}\x1b[0m ",
                aish_i18n::t("shell.session.confirm_execute")
            );
            show(&confirm);

            // Read one byte for confirmation (raw mode)
            let mut ans = [0u8; 1];
            let approved =
                match unsafe { libc::read(stdin_fd, ans.as_mut_ptr() as *mut libc::c_void, 1) } {
                    1 => {
                        // Ctrl+C: hard abort — skip followup entirely
                        if ans[0] == 0x03 {
                            show("^C\r\n");
                            drain_stdin_trailing(stdin_fd, master_fd);
                            *ai_cancelled = true;
                            false
                        } else {
                            let echo = if ans[0] == b'y'
                                || ans[0] == b'Y'
                                || ans[0] == b'\r'
                                || ans[0] == b'\n'
                            {
                                "y\r\n"
                            } else {
                                "n\r\n"
                            };
                            show(echo);
                            drain_stdin_trailing(stdin_fd, master_fd);
                            ans[0] == b'y' || ans[0] == b'Y' || ans[0] == b'\r' || ans[0] == b'\n'
                        }
                    }
                    _ => false,
                };

            if approved {
                // InputGuard: AI-generated commands must clear the
                // same safety gate as user-typed ones, even after
                // the generic Y/n approval. Screen the placeholder
                // form so any display message keeps secret tokens.
                if !screen_injected_command(&interceptor, stdin_fd, master_fd, cmd) {
                    if let Some(followup) = response.followup {
                        std::thread::spawn(move || {
                            let _ = followup("Command cancelled by user");
                        });
                    }
                    *ai_cancelled = true;
                    *skip_leading_newline = true;
                    unsafe {
                        libc::write(master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
                    }
                    return true;
                }
                // Show "Running..." feedback
                let running_msg = format!(
                    "\x1b[90m{}\x1b[0m\r\n",
                    aish_i18n::t("shell.session.running")
                );
                show(&running_msg);
                // Restore secret placeholders before execution.
                let mut cmd_restored = cmd.clone();
                if let Some(ref vault) = secret_vault {
                    let (restored, count) = vault.lock().unwrap().restore(cmd);
                    if count > 0 {
                        let mut rargs = std::collections::HashMap::new();
                        rargs.insert("count".to_string(), count.to_string());
                        let msg = aish_i18n::t_with_args("shell.security.secret.restored", &rargs);
                        let info = format!("\x1b[2m{}\x1b[0m\r\n", msg);
                        show(&info);
                        cmd_restored = restored;
                    }
                }
                let safe_cmd = close_unclosed_heredoc(&cmd_restored);
                *skip_echo_cmd = Some(safe_cmd.clone());
                let mut inject = safe_cmd.as_bytes().to_vec();
                inject.push(b'\r');
                unsafe {
                    libc::write(
                        master_fd,
                        inject.as_ptr() as *const libc::c_void,
                        inject.len(),
                    );
                }
                if response.followup.is_some() {
                    followup_captured.clear();
                    *followup_capturing = true;
                    *followup_prompt_seen = false;
                    *pending_followup = response.followup;
                    // Reset idle counter for the new command
                    // (see the other injection site for rationale).
                    *idle_poll_count = 0;
                }
            } else if *ai_cancelled {
                // Hard abort: print cancel and return to shell.
                // Fire-and-forget the followup so the LLM thread
                // receives output instead of "Channel closed".
                let cancel_msg = format!(
                    "\x1b[33m{}\x1b[0m\r\n",
                    aish_i18n::t("shell.command_cancelled")
                );
                show(&cancel_msg);
                unsafe {
                    libc::write(master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
                }
                if let Some(followup) = response.followup {
                    std::thread::spawn(move || {
                        let _ = followup("Command cancelled by user");
                    });
                }
                *skip_leading_newline = true;
            } else {
                let cancel_msg = format!(
                    "\x1b[33m{}\x1b[0m\r\n",
                    aish_i18n::t("shell.command_cancelled")
                );
                show(&cancel_msg);
                unsafe {
                    libc::write(master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
                }
                // User rejected the command — terminate the
                // entire tool chain.  Fire-and-forget so the
                // LLM thread receives output instead of
                // "Channel closed".
                if let Some(followup) = response.followup {
                    std::thread::spawn(move || {
                        let _ = followup("Command rejected by user. Stop calling bash tools and adjust your approach.");
                    });
                }
                *skip_leading_newline = true;
            }
        } else {
            // AI returned explanation only (no command)
            unsafe {
                libc::write(master_fd, b"\r".as_ptr() as *const libc::c_void, 1);
            }
        }
    }
    false
}
