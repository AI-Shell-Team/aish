use super::*;

impl AishShell {
    /// Security gate: check AI input for secrets and prompt the user.
    /// Returns `true` to continue, `false` if the user aborted (caller should skip).
    /// When secrets are detected and the user chooses "Redact", `question` is
    /// updated in-place with the redacted version.
    /// Display a yellow InputGuard warning and ask y/N confirmation.
    /// Returns `true` if the user explicitly confirms (y/yes).
    pub(super) fn confirm_action(reason: &str, prompt_label: &str) -> bool {
        eprintln!("{}", theme::warning(reason));
        print!("{} [y/N] ", prompt_label);
        let _ = std::io::stdout().flush();

        // The shell prompt is in canonical mode with ISIG enabled, so a
        // bare std::io::stdin().read_line() would let Ctrl+C raise SIGINT
        // and kill aish.  Switch to raw mode for a single keystroke so we
        // can interpret Ctrl+C (0x03) as "cancel" instead of dying.
        let stdin_fd = libc::STDIN_FILENO;
        let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(stdin_fd) };
        let saved = nix::sys::termios::tcgetattr(borrowed).ok();
        if let Some(ref saved) = saved {
            let mut raw = saved.clone();
            nix::sys::termios::cfmakeraw(&mut raw);
            raw.output_flags |=
                nix::sys::termios::OutputFlags::OPOST | nix::sys::termios::OutputFlags::ONLCR;
            let _ =
                nix::sys::termios::tcsetattr(borrowed, nix::sys::termios::SetArg::TCSANOW, &raw);
        }

        let response = read_confirm_keystroke(stdin_fd);

        // Drain any trailing typeahead (Enter after `y`, full `yes<Enter>`,
        // etc.) before restoring the terminal. Leftover bytes would
        // otherwise be consumed by the next prompt as a fresh command.
        drain_stdin_trailing(stdin_fd);

        if let Some(ref saved) = saved {
            let _ =
                nix::sys::termios::tcsetattr(borrowed, nix::sys::termios::SetArg::TCSADRAIN, saved);
        }

        match response {
            ConfirmResponse::Yes => {
                println!("y");
                true
            }
            ConfirmResponse::Cancel => {
                println!("^C");
                false
            }
            ConfirmResponse::No => {
                println!("n");
                false
            }
        }
    }

    /// Run InputGuard on `input` and handle the verdict uniformly:
    /// - Allow → proceed (return true)
    /// - Confirm / Unknown → ask user via confirm_action; return whether they confirmed
    /// - Block → reject (return false)
    ///
    /// On Block or user-decline: prints the verdict in red and, when
    /// `record_on_block` is true, records the input to history with
    /// exit code 1 (matching prior inline behavior at command sites).
    /// Returns false in both cases so the caller can `continue`.
    pub(super) fn screen_input(
        &self,
        input: &str,
        context: aish_security::input_guard::InputContext,
        prompt_label: &str,
        record_on_block: bool,
    ) -> bool {
        let verdict = self.input_guard.check(input, context);
        match &verdict {
            aish_security::input_guard::InputVerdict::Block { .. } => {
                eprintln!("{}", theme::error(&verdict.format_display()));
                if record_on_block {
                    self.record_history(input, 1);
                }
                false
            }
            aish_security::input_guard::InputVerdict::Confirm { .. }
            | aish_security::input_guard::InputVerdict::Unknown { .. } => {
                let display = verdict.format_display();
                if !Self::confirm_action(&display, prompt_label) {
                    if record_on_block {
                        self.record_history(input, 1);
                    }
                    false
                } else {
                    true
                }
            }
            aish_security::input_guard::InputVerdict::Allow => true,
        }
    }

    /// Pre-screen an AI-bound prompt. Does not record history on Block
    /// (AI prompts aren't shell commands).
    pub(super) fn screen_ai_prompt(&self, input: &str) -> bool {
        self.screen_input(
            input,
            aish_security::input_guard::InputContext::AiPrompt,
            &t("shell.security.input_guard.confirm.send_to_ai"),
            false,
        )
    }

    /// True when automatic NL routing is enabled for this local session.
    pub(super) fn auto_nl_mode_active(&self) -> bool {
        self.config.auto_detect_nl
            && self
                .current_remote_host
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
    }

    /// Ask the live shell whether the input's first word resolves to a
    /// command. `None` means the probe could not run.
    pub(super) fn shell_resolves_command_word(&self, input: &str) -> Option<bool> {
        let word = crate::nl_detect::first_bash_word(input)?;
        let mut pty = self.lock_pty();
        if !pty.is_running() {
            return None;
        }
        crate::shell_session::resolve_command_word(&mut pty, word)
    }

    /// Decide automatic natural-language routing for a command-intent line.
    /// `nl_verdict` is evaluated once by the caller so the expensive shell
    /// probe runs at most once per submission.
    pub(super) fn auto_nl_route(&self, input: &str, nl_verdict: bool) -> AutoNlRoute {
        if !nl_verdict || !self.auto_nl_mode_active() {
            return AutoNlRoute::Legacy;
        }
        if !crate::nl_detect::is_plain_prose(input) {
            return AutoNlRoute::Shell;
        }
        match self.shell_resolves_command_word(input) {
            Some(true) => AutoNlRoute::Shell,
            Some(false) => AutoNlRoute::Ai,
            None => AutoNlRoute::Legacy,
        }
    }

    /// History/recorder text for an AI submission: preserve an explicit
    /// `;`/`；` trigger prefix, otherwise store the screened (possibly
    /// redacted) question without inventing a prefix.
    pub(super) fn ai_history_text(input: &str, question: &str) -> String {
        if input.starts_with('\u{ff1b}') {
            format!("\u{ff1b}{}", question)
        } else if input.starts_with(';') {
            format!(";{}", question)
        } else {
            question.to_string()
        }
    }

    /// Record AI-bound input for cast replay.
    pub(super) fn record_ai_input(&self, input: &str, question: &str) {
        crate::recorder::shared_record_input(
            &self.shared_recorder,
            &format!("{}\n", Self::ai_history_text(input, question)),
        );
    }

    /// Pre-screen a shell command. Records history with exit code 1 when
    /// the user declines so the failed attempt shows up in `history`.
    pub(super) fn screen_shell_command(&self, input: &str) -> bool {
        self.screen_input(
            input,
            aish_security::input_guard::InputContext::ShellCommand,
            &t("shell.security.input_guard.confirm.execute"),
            true,
        )
    }

    pub(super) fn check_security_gate(&self, question: &mut String) -> bool {
        let decision = self.security_manager.check_ai_input(question);
        if !decision.require_confirmation {
            return true;
        }
        let reasons = decision
            .analysis
            .detected_secrets
            .as_ref()
            .map(|s| {
                s.iter()
                    .map(|m| m.format_reason())
                    .collect::<Vec<_>>()
                    .join("\n  ")
            })
            .unwrap_or_default();
        let mut args = std::collections::HashMap::new();
        args.insert("reasons".to_string(), reasons);
        let title = t("shell.security.secret.title");
        let message = t_with_args("shell.security.secret.detected", &args);
        let choice = crate::tui::show_secret_dialog_tui(&title, &message);
        match choice {
            crate::tui::SecretDialogChoice::Abort => {
                let aborted = t("shell.security.secret.aborted");
                println!("{}", theme::warning(&aborted));
                false
            }
            crate::tui::SecretDialogChoice::Redact => {
                if let Some(secrets) = decision.analysis.detected_secrets {
                    let count = secrets.len();
                    let redacted = self.secret_vault.lock().unwrap().redact(&secrets, question);
                    let mut rargs = std::collections::HashMap::new();
                    rargs.insert("count".to_string(), count.to_string());
                    let msg = t_with_args("shell.security.secret.redacted", &rargs);
                    println!("{}", theme::warning(&msg));
                    *question = redacted;
                }
                true
            }
            crate::tui::SecretDialogChoice::Allow => true,
        }
    }

    /// Lock the PTY mutex, recovering from poison if a previous holder
    /// panicked. A poisoned PTY is still usable — the lock just means
    /// a prior operation failed, not that the PTY state is corrupt.
    pub(super) fn lock_pty(&self) -> std::sync::MutexGuard<'_, aish_pty::PersistentPty> {
        match self.pty.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// User's response to a single-key `[y/N]` confirmation prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfirmResponse {
    /// User pressed `y` / `Y`.
    Yes,
    /// User pressed `n`, Enter, or any non-confirming key.
    No,
    /// User pressed Ctrl+C or ESC — cancel and stay in the shell.
    Cancel,
}

/// Map a raw keystroke byte from a `[y/N]` prompt to a [`ConfirmResponse`].
/// Kept as a pure function so it can be unit-tested without touching termios.
pub(crate) fn interpret_confirm_byte(byte: u8) -> ConfirmResponse {
    match byte {
        b'y' | b'Y' => ConfirmResponse::Yes,
        0x03 | 0x1b => ConfirmResponse::Cancel,
        _ => ConfirmResponse::No,
    }
}

/// Read one raw byte from `stdin_fd` with EINTR retry, then classify it.
pub(super) fn read_confirm_keystroke(stdin_fd: libc::c_int) -> ConfirmResponse {
    loop {
        let mut byte = [0u8; 1];
        let n = unsafe { libc::read(stdin_fd, byte.as_mut_ptr() as *mut libc::c_void, 1) };
        match n {
            1 => return interpret_confirm_byte(byte[0]),
            -1 => {
                // Portable errno access (mirrors persistent.rs:61). Avoids
                // glibc/musl-specific `__errno_location`.
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return ConfirmResponse::No;
            }
            _ => return ConfirmResponse::No,
        }
    }
}

/// Drain any trailing typeahead from stdin (e.g. user typed `yes<Enter>`
/// but we only consumed the `y`). Without this, the leftover bytes are
/// consumed by the next prompt as a fresh command.
pub(super) fn drain_stdin_trailing(stdin_fd: libc::c_int) {
    let mut buf = [0u8; 64];
    loop {
        let mut fds: libc::fd_set = unsafe { std::mem::zeroed() };
        unsafe {
            libc::FD_ZERO(&mut fds);
            libc::FD_SET(stdin_fd, &mut fds);
        }
        let mut tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 10_000,
        };
        let ready = unsafe {
            libc::select(
                stdin_fd + 1,
                &mut fds,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut tv,
            )
        };
        if ready <= 0 {
            break;
        }
        let n = unsafe { libc::read(stdin_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
    }
}
pub(super) fn read_byte_from_fd(fd: libc::c_int) -> io::Result<Option<u8>> {
    let mut byte = [0u8; 1];
    loop {
        // SAFETY: `fd` is a valid open descriptor and `byte` is a live
        // 1-byte buffer for the duration of the call.
        let n = unsafe { libc::read(fd, byte.as_mut_ptr().cast::<libc::c_void>(), byte.len()) };
        if n == 1 {
            return Ok(Some(byte[0]));
        }
        if n == 0 {
            return Ok(None);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

/// Drain bytes already queued on `fd` within `timeout`.
///
/// The readiness check and the read use the same raw descriptor, matching
/// [`read_byte_from_fd`]. A single quiet `timeout` ends the drain so a later
/// keystroke is not captured.
pub(super) fn drain_fd_pending(fd: libc::c_int, timeout: Duration) {
    let mut buf = [0u8; 64];
    loop {
        let mut fds: libc::fd_set = unsafe { std::mem::zeroed() };
        // SAFETY: zeroed `fd_set` is valid; `fd` is below FD_SETSIZE.
        unsafe {
            libc::FD_ZERO(&mut fds);
            libc::FD_SET(fd, &mut fds);
        }
        let mut tv = libc::timeval {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_usec: timeout.subsec_micros() as libc::suseconds_t,
        };
        // SAFETY: `fds` and `tv` are valid for the call; only stdin is polled.
        let sel = unsafe {
            libc::select(
                fd + 1,
                &mut fds,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut tv,
            )
        };
        if sel <= 0 {
            break;
        }
        // SAFETY: `fd` is valid and `buf` is a live mutable array.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n > 0 {
            continue;
        }
        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break;
    }
}

/// Read a single-byte confirmation from stdin in raw mode.
///
/// Acquires the interactive input guard (pauses esc_watcher), reads one
/// byte, and drains any trailing bytes (e.g. `\r` after `y`).  Returns
/// `true` for 'y', 'Y', Enter.
pub(super) fn read_raw_confirmation() -> bool {
    let _ig = aish_tools::bash::acquire_interactive_input_guard();

    let approved = match read_byte_from_fd(libc::STDIN_FILENO) {
        Ok(Some(ch)) => {
            println!();
            ch == b'y' || ch == b'Y' || ch == b'\r' || ch == b'\n'
        }
        _ => false,
    };
    // Drain trailing bytes with timeout (e.g. \r after 'y').
    drain_fd_pending(libc::STDIN_FILENO, Duration::from_millis(10));
    approved
}

/// How long a privileged confirmation that can only be answered remotely may
/// wait before the shell refuses it.
pub(super) const EXPLICIT_REMOTE_APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

/// Where an explicit confirmation may read its human answer from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExplicitApprovalInput {
    LocalOrRemote,
    RemoteOnly,
    Deny,
}

/// A local terminal can answer an explicit confirmation only when stdin is a
/// tty and belongs to the current foreground process group.
pub(super) fn explicit_local_terminal_available() -> bool {
    let fd = libc::STDIN_FILENO;
    if unsafe { libc::isatty(fd) } != 1 {
        return false;
    }
    let foreground = unsafe { libc::tcgetpgrp(fd) };
    let current = unsafe { libc::getpgrp() };
    foreground >= 0 && foreground == current
}

pub(super) fn explicit_approval_input(
    requires_explicit: bool,
    local_terminal: bool,
    raw_mode_ready: bool,
    remote_available: bool,
) -> ExplicitApprovalInput {
    if !requires_explicit {
        return ExplicitApprovalInput::LocalOrRemote;
    }
    if local_terminal && raw_mode_ready {
        ExplicitApprovalInput::LocalOrRemote
    } else if remote_available {
        ExplicitApprovalInput::RemoteOnly
    } else {
        ExplicitApprovalInput::Deny
    }
}

pub(super) fn map_remote_approval_decision(
    decision: aish_agent::ApprovalDecision,
    requires_explicit: bool,
    remember_allowed: bool,
) -> (u8, aish_llm::ApprovalChoice) {
    match decision {
        aish_agent::ApprovalDecision::Approve => (b'y', aish_llm::ApprovalChoice::Once),
        aish_agent::ApprovalDecision::RememberSession if requires_explicit || !remember_allowed => {
            // Privileged-preview and shell confirmations are one-shot.
            (b'y', aish_llm::ApprovalChoice::Once)
        }
        aish_agent::ApprovalDecision::RememberSession => {
            (b'a', aish_llm::ApprovalChoice::RememberSession)
        }
        aish_agent::ApprovalDecision::ReplyToAi => (b'r', aish_llm::ApprovalChoice::ReplyToAi),
        aish_agent::ApprovalDecision::Deny => (b'n', aish_llm::ApprovalChoice::Deny),
    }
}

/// Read a single-byte approval choice from stdin in raw mode.
///
/// Returns the raw byte the user pressed plus the mapped [`ApprovalChoice`].
/// The caller owns echo and newline rendering so the choice can be shown
/// inside the confirmation panel. Reads exactly one byte, then drains any
/// trailing bytes (e.g. \r after 'y') with a short timeout, like
/// [`read_raw_confirmation`].
///
/// Explicit confirmations (for example an unpreviewed sudo command) are only
/// read from a foreground local terminal; piped or background stdin is never
/// interpreted as consent. Without a terminal, only a request-bound remote
/// human decision is accepted, and timeout/disconnect denies.
pub(super) fn take_remote_approval_decision(
    remote_bridge: Option<&crate::agent_bridge::AgentBridge>,
    approval_request_id: Option<&str>,
) -> Option<aish_agent::ApprovalDecision> {
    let bridge = remote_bridge?;
    let request_id = approval_request_id?;
    bridge.take_external_approval_decision(request_id)
}

pub(super) fn map_local_approval_byte(
    ch: u8,
    requires_explicit: bool,
    remember_allowed: bool,
) -> aish_llm::ApprovalChoice {
    match ch {
        b'y' | b'Y' => aish_llm::ApprovalChoice::Once,
        b'a' | b'A' if requires_explicit || !remember_allowed => aish_llm::ApprovalChoice::Deny,
        b'a' | b'A' => aish_llm::ApprovalChoice::RememberSession,
        b'r' | b'R' => aish_llm::ApprovalChoice::ReplyToAi,
        _ => aish_llm::ApprovalChoice::Deny,
    }
}

pub(super) fn read_approval_choice(
    remote_bridge: Option<&crate::agent_bridge::AgentBridge>,
    requires_explicit: bool,
    remember_allowed: bool,
    approval_request_id: Option<&str>,
) -> (u8, aish_llm::ApprovalChoice, bool) {
    let _ig = aish_tools::bash::acquire_interactive_input_guard();
    let local_terminal = if requires_explicit {
        explicit_local_terminal_available()
    } else {
        true
    };
    // Enter input-raw mode only when there is a real local channel. For an
    // explicit confirmation the terminal must be usable and foreground; a
    // failed or ignored raw-mode setup must not fall back to reading stdin.
    let _raw = if requires_explicit && !local_terminal {
        None
    } else {
        crate::keyboard::InputRawGuard::enter().ok()
    };
    let remote_available = approval_request_id.is_some()
        && remote_bridge.is_some_and(crate::agent_bridge::AgentBridge::can_receive_approvals);

    match explicit_approval_input(
        requires_explicit,
        local_terminal,
        _raw.is_some(),
        remote_available,
    ) {
        ExplicitApprovalInput::Deny => {
            return (0, aish_llm::ApprovalChoice::Deny, false);
        }
        ExplicitApprovalInput::RemoteOnly => {
            let deadline = Instant::now() + EXPLICIT_REMOTE_APPROVAL_TIMEOUT;
            loop {
                if let Some(decision) =
                    take_remote_approval_decision(remote_bridge, approval_request_id)
                {
                    let (pressed, choice) =
                        map_remote_approval_decision(decision, requires_explicit, remember_allowed);
                    return (pressed, choice, true);
                }
                if approval_request_id.is_none()
                    || !remote_bridge.is_some_and(|bridge| bridge.can_receive_approvals())
                    || Instant::now() >= deadline
                {
                    return (0, aish_llm::ApprovalChoice::Deny, false);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        ExplicitApprovalInput::LocalOrRemote => {}
    }

    let stdin_fd = libc::STDIN_FILENO;
    let (pressed, choice, from_remote) = loop {
        if let Some(decision) = take_remote_approval_decision(remote_bridge, approval_request_id) {
            let (pressed, choice) =
                map_remote_approval_decision(decision, requires_explicit, remember_allowed);
            break (pressed, choice, true);
        }
        let mut fds: libc::fd_set = unsafe { std::mem::zeroed() };
        unsafe {
            libc::FD_ZERO(&mut fds);
            libc::FD_SET(stdin_fd, &mut fds);
        }
        let mut tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 50_000,
        };
        let sel = unsafe {
            libc::select(
                stdin_fd + 1,
                &mut fds,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut tv,
            )
        };
        if sel == 0 {
            continue;
        }
        if sel < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break (0, aish_llm::ApprovalChoice::Deny, false);
        }
        break match read_byte_from_fd(stdin_fd) {
            Ok(Some(ch)) => {
                let choice = map_local_approval_byte(ch, requires_explicit, remember_allowed);
                (ch, choice, false)
            }
            _ => (0, aish_llm::ApprovalChoice::Deny, false),
        };
    };
    // Drain trailing bytes with timeout (e.g. \r after 'y').
    drain_fd_pending(stdin_fd, Duration::from_millis(10));
    (pressed, choice, from_remote)
}

/// Render markdown-formatted text to the terminal using richrs.
/// Print markdown with recording support.
/// Extract the first ```bash code block from AI response text.
/// Extract the remote host from an SSH/telnet command.
/// Forward-parsing version that correctly skips SSH options with arguments.
/// e.g. "ssh -p 2222 user@example.com" → "user@example.com"
/// e.g. "ssh -o StrictHostKeyChecking=no root@host" → "root@host"
pub(super) fn extract_remote_host(command: &str) -> Option<String> {
    let parts: Vec<&str> = command.split_whitespace().collect();
    if parts.is_empty() {
        return None;
    }
    let cmd = parts[0];
    if !matches!(cmd, "ssh" | "telnet" | "mosh" | "sftp" | "nc" | "netcat") {
        return None;
    }
    let opts_with_arg: &[&str] = &[
        "-D", "-E", "-F", "-I", "-J", "-L", "-O", "-Q", "-R", "-S", "-W", "-b", "-c", "-e", "-i",
        "-l", "-m", "-o", "-p", "-w",
    ];
    let mut iter = parts.iter().skip(1).peekable();
    while let Some(part) = iter.next() {
        if part.starts_with('-') {
            let opt_name = if part.contains('=') {
                part.split('=').next().unwrap()
            } else {
                *part
            };
            if opts_with_arg.contains(&opt_name) && !part.contains('=') {
                iter.next();
            }
            continue;
        }
        return Some(part.to_string());
    }
    None
}

#[cfg(test)]
mod extract_remote_host_tests {
    use super::extract_remote_host;

    #[test]
    fn ssh_history_truncation_keeps_question_and_complete_pairs() {
        use super::truncate_ssh_history;
        use aish_llm::{ChatMessage, ToolCall};

        let mut history = vec![ChatMessage::user("check host")];
        for i in 0..20 {
            let mut assistant = ChatMessage::assistant("");
            assistant.content = None;
            assistant.tool_calls = Some(vec![ToolCall {
                id: format!("c{i}"),
                name: "bash".into(),
                arguments: "{}".into(),
                provider_metadata: None,
            }]);
            history.push(assistant);
            history.push(ChatMessage::tool_result(format!("c{i}"), format!("out{i}")));
        }
        history.push(ChatMessage::assistant(
            "[turn interrupted by user cancellation]",
        ));

        truncate_ssh_history(&mut history);
        assert!(history.len() <= super::SSH_CONTEXT_CAP);
        assert_eq!(
            history.first().and_then(|m| m.text_content()),
            Some("check host")
        );
        let called: Vec<String> = history
            .iter()
            .filter(|m| m.role == "assistant")
            .flat_map(|m| m.tool_calls.iter().flatten().map(|c| c.id.clone()))
            .collect();
        let answered: Vec<String> = history
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.tool_call_id.clone())
            .collect();
        assert_eq!(called, answered, "truncation must not leave dangling calls");

        let mut huge = vec![ChatMessage::user("many probes")];
        let calls: Vec<ToolCall> = (0..45)
            .map(|i| ToolCall {
                id: format!("h{i}"),
                name: "bash".into(),
                arguments: "{}".into(),
                provider_metadata: None,
            })
            .collect();
        let mut assistant = ChatMessage::assistant("");
        assistant.content = None;
        assistant.tool_calls = Some(calls);
        huge.push(assistant);
        for i in 0..45 {
            huge.push(ChatMessage::tool_result(format!("h{i}"), "result"));
        }
        truncate_ssh_history(&mut huge);
        assert!(huge.len() <= super::SSH_CONTEXT_CAP);
        assert_eq!(
            huge.first().and_then(|m| m.text_content()),
            Some("many probes")
        );
        let called: Vec<String> = huge
            .iter()
            .filter(|m| m.role == "assistant")
            .flat_map(|m| m.tool_calls.iter().flatten().map(|c| c.id.clone()))
            .collect();
        let answered: Vec<String> = huge
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.tool_call_id.clone())
            .collect();
        assert_eq!(called, answered, "huge round compaction must stay paired");
        assert!(
            !called.is_empty(),
            "question and a subset of probes survive"
        );
    }

    /// Issue #779 remote-session helper: a cancelled turn's completed
    /// tool round must be appended to the shared SSH history with the
    /// original user question, paired call/result, and a cancellation note.
    #[test]
    fn remote_cancelled_turn_appends_paired_evidence_and_note() {
        use std::sync::{Arc, Mutex};

        let history: Arc<Mutex<Vec<aish_llm::ChatMessage>>> = Arc::new(Mutex::new(Vec::new()));
        let partial = [
            aish_llm::ChatMessage::user("check host"),
            {
                let mut assistant = aish_llm::ChatMessage::assistant("");
                assistant.content = None;
                assistant.tool_calls = Some(vec![aish_llm::ToolCall {
                    id: "call_779".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"hostname"}"#.into(),
                    provider_metadata: None,
                }]);
                assistant
            },
            aish_llm::ChatMessage::tool_result("call_779", "xzxserver"),
        ];

        super::AishShell::append_remote_partial_turn(
            &history,
            "check host",
            &partial,
            crate::ai_handler::TURN_NOTE_CANCELLED,
        );
        let h = history.lock().unwrap();
        let roles: Vec<&str> = h.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
        assert_eq!(h[0].text_content(), Some("check host"));
        assert_eq!(h[2].tool_call_id.as_deref(), Some("call_779"));
        let note = h[3].text_content().unwrap_or_default();
        assert!(crate::ai_handler::is_turn_note(&note), "{note}");
        assert!(note.contains("cancellation"), "{note}");
        drop(h);

        // An empty partial slice (no completed tool evidence) is a no-op.
        let before = history.lock().unwrap().len();
        super::AishShell::append_remote_partial_turn(
            &history,
            "no evidence",
            &[],
            crate::ai_handler::TURN_NOTE_CANCELLED,
        );
        assert_eq!(history.lock().unwrap().len(), before);
    }

    // Regression: ssh -q is the quiet flag (no argument). Treating -q as an
    // option-with-arg caused `ssh -q host` to skip `host` and return None,
    // disabling the [ssh:host] banner and remote PS1 marker.
    #[test]
    fn ssh_quiet_flag_does_not_consume_host() {
        assert_eq!(
            extract_remote_host("ssh -q 10.10.17.243"),
            Some("10.10.17.243".to_string())
        );
        assert_eq!(
            extract_remote_host("ssh -q user@host"),
            Some("user@host".to_string())
        );
    }

    #[test]
    fn ssh_port_option_still_consumes_argument() {
        assert_eq!(
            extract_remote_host("ssh -p 2222 user@host"),
            Some("user@host".to_string())
        );
    }

    #[test]
    fn ssh_flags_and_argument_options_parse_host() {
        // -K (GSSAPI auth) is a flag — host must be found, not consumed.
        assert_eq!(
            extract_remote_host("ssh -K root@host uptime"),
            Some("root@host".to_string())
        );
        // -Q takes a query_option argument.
        assert_eq!(
            extract_remote_host("ssh -Q cipher root@host"),
            Some("root@host".to_string())
        );
        // -D (dynamic forward) takes a port argument.
        assert_eq!(
            extract_remote_host("ssh -D 1080 root@host"),
            Some("root@host".to_string())
        );
    }
}
#[cfg(test)]
mod confirm_action_tests {
    use super::*;

    #[test]
    fn yes_lower_confirms() {
        assert_eq!(interpret_confirm_byte(b'y'), ConfirmResponse::Yes);
    }

    #[test]
    fn yes_upper_confirms() {
        assert_eq!(interpret_confirm_byte(b'Y'), ConfirmResponse::Yes);
    }

    #[test]
    fn no_rejects() {
        assert_eq!(interpret_confirm_byte(b'n'), ConfirmResponse::No);
    }

    #[test]
    fn ctrl_c_cancels() {
        assert_eq!(interpret_confirm_byte(0x03), ConfirmResponse::Cancel);
    }

    #[test]
    fn esc_cancels() {
        assert_eq!(interpret_confirm_byte(0x1b), ConfirmResponse::Cancel);
    }

    #[test]
    fn enter_rejects() {
        // Default action is No: bare Enter must not confirm.
        assert_eq!(interpret_confirm_byte(b'\r'), ConfirmResponse::No);
        assert_eq!(interpret_confirm_byte(b'\n'), ConfirmResponse::No);
    }

    #[test]
    fn arbitrary_byte_rejects() {
        assert_eq!(interpret_confirm_byte(b'x'), ConfirmResponse::No);
        assert_eq!(interpret_confirm_byte(b' '), ConfirmResponse::No);
    }
}

#[cfg(test)]
mod explicit_approval_input_tests {
    use super::{
        explicit_approval_input, map_local_approval_byte, map_remote_approval_decision,
        ExplicitApprovalInput,
    };
    use aish_llm::ApprovalChoice;

    #[test]
    fn explicit_confirmation_never_reads_noninteractive_stdin() {
        // Pipe/file/background/raw-mode failure without a remote human: deny.
        assert_eq!(
            explicit_approval_input(true, false, false, false),
            ExplicitApprovalInput::Deny
        );
        assert_eq!(
            explicit_approval_input(true, true, false, false),
            ExplicitApprovalInput::Deny
        );
        // No local terminal, but a live remote channel: remote-only wait.
        assert_eq!(
            explicit_approval_input(true, false, false, true),
            ExplicitApprovalInput::RemoteOnly
        );
        assert_eq!(
            explicit_approval_input(true, true, false, true),
            ExplicitApprovalInput::RemoteOnly
        );
        // Foreground local terminal still asks normally.
        assert_eq!(
            explicit_approval_input(true, true, true, false),
            ExplicitApprovalInput::LocalOrRemote
        );
        // Ordinary confirmations keep the legacy input path.
        assert_eq!(
            explicit_approval_input(false, false, false, false),
            ExplicitApprovalInput::LocalOrRemote
        );
    }

    #[test]
    fn local_remember_key_is_denied_when_confirmation_is_not_rememberable() {
        assert_eq!(
            map_local_approval_byte(b'a', false, false),
            ApprovalChoice::Deny
        );
        assert_eq!(
            map_local_approval_byte(b'a', true, true),
            ApprovalChoice::Deny
        );
        assert_eq!(
            map_local_approval_byte(b'a', false, true),
            ApprovalChoice::RememberSession
        );
        assert_eq!(
            map_local_approval_byte(b'y', false, false),
            ApprovalChoice::Once
        );
        assert_eq!(
            map_local_approval_byte(b'r', false, false),
            ApprovalChoice::ReplyToAi
        );
    }

    #[test]
    fn explicit_remote_remember_is_downgraded_to_once() {
        assert_eq!(
            map_remote_approval_decision(aish_agent::ApprovalDecision::RememberSession, true, true),
            (b'y', ApprovalChoice::Once)
        );
        assert_eq!(
            map_remote_approval_decision(
                aish_agent::ApprovalDecision::RememberSession,
                false,
                false
            ),
            (b'y', ApprovalChoice::Once)
        );
        assert_eq!(
            map_remote_approval_decision(
                aish_agent::ApprovalDecision::RememberSession,
                false,
                true
            ),
            (b'a', ApprovalChoice::RememberSession)
        );
        assert_eq!(
            map_remote_approval_decision(aish_agent::ApprovalDecision::Deny, true, true),
            (b'n', ApprovalChoice::Deny)
        );
    }
}

#[cfg(test)]
mod approval_fd_read_tests {
    use super::{drain_fd_pending, read_byte_from_fd};
    use std::time::Duration;

    #[test]
    fn drain_consumes_trailing_bytes_kept_in_the_kernel_queue() {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is a live two-element array for pipe().
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let payload = b"y\r";
        // SAFETY: writing the payload to the pipe's write end.
        assert_eq!(
            unsafe {
                libc::write(
                    fds[1],
                    payload.as_ptr().cast::<libc::c_void>(),
                    payload.len(),
                )
            },
            payload.len() as isize
        );
        // Closing the write end makes a later read report EOF instead of blocking.
        // SAFETY: `fds[1]` is the pipe write end.
        assert_eq!(unsafe { libc::close(fds[1]) }, 0);

        // One unbuffered read returns only the choice; the trailing \r stays in
        // the kernel queue, where select/drain can still see and consume it.
        assert_eq!(read_byte_from_fd(fds[0]).unwrap(), Some(b'y'));
        drain_fd_pending(fds[0], Duration::from_millis(10));
        assert_eq!(read_byte_from_fd(fds[0]).unwrap(), None);

        // SAFETY: `fds[0]` is the pipe read end.
        assert_eq!(unsafe { libc::close(fds[0]) }, 0);
    }
}
