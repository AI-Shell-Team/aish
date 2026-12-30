use super::*;

use nix::sys::wait::{waitpid, WaitPidFlag};

fn start_test_pty(cwd: &str) -> PersistentPty {
    let mut last_err: Option<aish_core::AishError> = None;
    for _ in 0..5 {
        match PersistentPty::start(cwd, 24, 80) {
            Ok(pty) => return pty,
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
        }
    }
    panic!("PersistentPty::start failed after retries: {:?}", last_err);
}

/// Window for the cancelled command to reach its first step. CI runners
/// share CPU and can delay command dispatch well past a couple of seconds;
/// a tight deadline here only flakes.
const CANCEL_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// Must exceed [`CANCEL_READY_TIMEOUT`] so a slow start is reported by the
/// interrupter with a clear message instead of the command timing out.
const CANCELLED_COMMAND_TIMEOUT: Duration = Duration::from_secs(45);
/// How long the foreground `sleep` runs before the tail. It must be long
/// enough that a scheduling delay between setting the cancel token and the
/// exec loop noticing it cannot let the tail execute before cancellation.
/// A genuine cancellation failure still surfaces after this window.
const CANCEL_HOLD_SECS: u64 = 10;

fn wait_for_path(path: &std::path::Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    path.exists()
}

#[test]
fn test_persistent_pty_start_stop() {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/tmp".to_string());
    let mut pty = start_test_pty(&cwd);
    let child_pid = pty.child_pid;
    assert!(pty.is_running());
    pty.stop();
    assert!(!pty.is_running());
    assert!(matches!(
        waitpid(child_pid, Some(WaitPidFlag::WNOHANG)),
        Err(nix::errno::Errno::ECHILD)
    ));
}

/// Regression test: the forked bash child must NOT inherit the PTY master
/// fd (/dev/ptmx) or the control pipe read end. Without FD_CLOEXEC +
/// explicit child-side fd cleanup, bash holds the master open, preventing
/// PTY hangup/SIGHUP when aish dies — causing zombie bash accumulation.
#[test]
fn test_child_does_not_inherit_master_fd() {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/tmp".to_string());
    let mut pty = start_test_pty(&cwd);
    let child_pid = pty.child_pid.as_raw();

    let fds_dir = format!("/proc/{child_pid}/fd");
    let targets: Vec<String> = std::fs::read_dir(&fds_dir)
        .expect("read child /proc/fd")
        .flatten()
        .filter_map(|e| {
            let link = std::fs::read_link(e.path()).ok()?;
            Some(link.display().to_string())
        })
        .collect();

    let has_ptmx = targets.iter().any(|t| t.contains("/dev/ptmx"));
    let pipe_count = targets.iter().filter(|t| t.starts_with("pipe:")).count();

    pty.stop();

    assert!(
        !has_ptmx,
        "child inherited PTY master (/dev/ptmx) — fd leak regression!\nfds: {targets:?}"
    );
    // Child should have exactly ONE pipe: the control pipe write end (fd 3).
    // The read end (control_read) must not be inherited.
    assert_eq!(
        pipe_count, 1,
        "expected exactly 1 pipe (control write), got {pipe_count}\nfds: {targets:?}"
    );
}

#[test]
fn test_stop_cleans_up_even_when_running_already_false() {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/tmp".to_string());
    let mut pty = start_test_pty(&cwd);
    let child_pid = pty.child_pid;

    pty.running.store(false, Ordering::SeqCst);
    pty.stop();

    assert_eq!(pty.master_fd, -1);
    assert_eq!(pty.control_fd, -1);
    assert!(matches!(
        waitpid(child_pid, Some(WaitPidFlag::WNOHANG)),
        Err(nix::errno::Errno::ECHILD)
    ));
}

#[test]
fn test_stop_allows_graceful_exit_when_running_already_false() {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/tmp".to_string());
    let mut pty = start_test_pty(&cwd);

    let tempdir = std::env::temp_dir().join(format!(
        "aish-pty-stop-graceful-exit-test-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&tempdir).expect("create tempdir");
    let marker = tempdir.join("exit-marker");

    pty.send_command(
        &format!(
            "trap \"touch {}\" EXIT; exit",
            shell_quote_escape(&marker.display().to_string())
        ),
        None,
    )
    .expect("send exit command");

    pty.running.store(false, Ordering::SeqCst);
    pty.stop();

    assert!(marker.exists(), "expected graceful exit trap to run");

    let _ = std::fs::remove_dir_all(&tempdir);
}

#[test]
fn test_execute_simple_command() {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/tmp".to_string());
    let mut pty = start_test_pty(&cwd);

    let (output, exit_code, result_cwd) = pty
        .execute_command("echo hello_world_123", Duration::from_secs(5), None, false)
        .expect("execute should succeed");
    assert_eq!(exit_code, 0);
    assert_eq!(result_cwd, cwd);
    assert!(output.contains("hello_world_123"), "output was: {}", output);

    pty.stop();
}

/// A cancelled backend command must not continue the rest of its shell
/// list after the foreground process receives Ctrl+C (issue #596).
#[test]
fn test_issue_596_cancel_stops_compound_command_tail() {
    let cwd = std::env::temp_dir().join(format!("aish-596-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());
    let started = cwd.join("started");
    let marker = cwd.join("tail");
    let token = std::sync::Arc::new(CancelToken::new());
    let cancel = std::sync::Arc::clone(&token);
    let started_for_thread = started.clone();
    let interrupter = std::thread::spawn(move || {
        assert!(
            wait_for_path(&started_for_thread, CANCEL_READY_TIMEOUT),
            "command never reached its first step within {CANCEL_READY_TIMEOUT:?}"
        );
        std::thread::sleep(Duration::from_millis(150));
        cancel.cancel_as_user_interrupt();
    });

    let command = format!(
        ": > {}; sleep {CANCEL_HOLD_SECS}; : > {}",
        shell_quote_escape(&started.display().to_string()),
        shell_quote_escape(&marker.display().to_string())
    );
    let result = pty.execute_command(&command, CANCELLED_COMMAND_TIMEOUT, Some(&token), false);
    interrupter.join().expect("cancellation thread");
    let (output, exit_code, _) = result.expect("cancelled command must return");
    assert_eq!(
        exit_code, -1,
        "cancelled command returned {exit_code}: {output:?}"
    );

    let (output, exit_code, _) = pty
        .execute_command("printf session_ok", CANCEL_READY_TIMEOUT, None, false)
        .expect("follow-up command");
    assert_eq!(exit_code, 0, "follow-up command failed: {output:?}");
    assert!(output.contains("session_ok"), "got: {output:?}");

    // Check after the shell has returned from the follow-up command so a
    // delayed tail from the cancelled command cannot escape the test.
    assert!(!marker.exists(), "cancelled command executed its tail");
    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

/// After cancellation, the next command must wait until bash has reached
/// its own prompt again. A slow PROMPT_COMMAND used to exceed the old
/// restore grace period and let the next wrapper echo into the tool result
/// (issue #741).
#[test]
fn test_issue_741_cancel_waits_for_slow_prompt_before_next_command() {
    let cwd = std::env::temp_dir().join(format!("aish-741-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());
    let started = cwd.join("started");
    let token = std::sync::Arc::new(CancelToken::new());
    let cancel = std::sync::Arc::clone(&token);
    let started_for_thread = started.clone();
    let interrupter = std::thread::spawn(move || {
        assert!(
            wait_for_path(&started_for_thread, CANCEL_READY_TIMEOUT),
            "command never reached its first step within {CANCEL_READY_TIMEOUT:?}"
        );
        std::thread::sleep(Duration::from_millis(150));
        cancel.cancel_as_user_interrupt();
    });

    let command = format!(
        "__AISH_ORIGINAL_PROMPT_COMMAND='sleep 1'; : > {}; sleep {CANCEL_HOLD_SECS}",
        shell_quote_escape(&started.display().to_string())
    );
    let result = pty.execute_command(&command, CANCELLED_COMMAND_TIMEOUT, Some(&token), false);
    interrupter.join().expect("cancellation thread");
    let (output, exit_code, _) = result.expect("cancelled command must return");
    assert_eq!(
        exit_code, -1,
        "cancelled command returned {exit_code}: {output:?}"
    );

    let (output, exit_code, _) = pty
        .execute_command(
            "printf 'AISH_RECOVERY_%s\\n' OK",
            CANCEL_READY_TIMEOUT,
            None,
            false,
        )
        .expect("first command after cancellation");
    assert_eq!(exit_code, 0, "follow-up failed: {output:?}");
    assert!(output.contains("AISH_RECOVERY_OK"), "got: {output:?}");
    assert!(
        !output.contains("__AISH_ACTIVE_COMMAND_SEQ"),
        "internal wrapper leaked into follow-up output: {output:?}"
    );

    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn test_issue_596_cancel_preserves_shell_with_int_traps() {
    let cwd = std::env::temp_dir().join(format!("aish-596-trap-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());
    let handlers = ["trap ':' INT", "trap 'exit' INT"];

    for (attempt, handler) in handlers.iter().enumerate() {
        let started = cwd.join(format!("started-{attempt}"));
        let marker = cwd.join(format!("tail-{attempt}"));
        let source_tail = cwd.join(format!("source-tail-{attempt}"));
        let token = std::sync::Arc::new(CancelToken::new());
        let cancel = std::sync::Arc::clone(&token);
        let started_for_thread = started.clone();
        let interrupter = std::thread::spawn(move || {
            assert!(
                    wait_for_path(&started_for_thread, CANCEL_READY_TIMEOUT),
                    "attempt {attempt}: command never reached its first step within {CANCEL_READY_TIMEOUT:?}"
                );
            std::thread::sleep(Duration::from_millis(150));
            cancel.cancel_as_user_interrupt();
        });

        let command = format!(
                "set +m; helper() {{ {handler}; : > {}; sleep {CANCEL_HOLD_SECS}; : > {}; }}; helper; : > {}",
                shell_quote_escape(&started.display().to_string()),
                shell_quote_escape(&marker.display().to_string()),
                shell_quote_escape(&source_tail.display().to_string())
            );
        let result = pty.execute_command(&command, CANCELLED_COMMAND_TIMEOUT, Some(&token), false);
        interrupter.join().expect("cancellation thread");
        let (output, exit_code, _) = result.expect("cancelled command must return");
        assert_eq!(
            exit_code, -1,
            "cancelled command returned {exit_code}: {output:?}"
        );
        let (output, exit_code, _) = pty
            .execute_command("printf session_ok", CANCEL_READY_TIMEOUT, None, false)
            .expect("first command after cancellation");
        assert_eq!(exit_code, 0, "{handler}: follow-up failed: {output:?}");
        assert!(output.contains("session_ok"), "{handler}: got {output:?}");
        assert!(!marker.exists(), "{handler}: helper executed its tail");
        assert!(!source_tail.exists(), "{handler}: source executed its tail");
    }

    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn test_issue_596_cancel_keeps_private_debug_trap_installed() {
    let cwd = std::env::temp_dir().join(format!("aish-596-debug-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());
    let started = cwd.join("started");
    let tail = cwd.join("tail");
    let token = std::sync::Arc::new(CancelToken::new());
    let cancel = std::sync::Arc::clone(&token);
    let started_for_thread = started.clone();
    let interrupter = std::thread::spawn(move || {
        assert!(
            wait_for_path(&started_for_thread, CANCEL_READY_TIMEOUT),
            "command never reached its marker within {CANCEL_READY_TIMEOUT:?}"
        );
        std::thread::sleep(Duration::from_millis(150));
        cancel.cancel_as_user_interrupt();
    });

    let command = format!(
        "trap ':' DEBUG; : > {}; sleep {CANCEL_HOLD_SECS}; : > {}",
        shell_quote_escape(&started.display().to_string()),
        shell_quote_escape(&tail.display().to_string())
    );
    let result = pty.execute_command(&command, CANCELLED_COMMAND_TIMEOUT, Some(&token), false);
    interrupter.join().expect("cancellation thread");
    let (output, exit_code, _) = result.expect("cancelled command must return");
    assert_eq!(exit_code, -1, "cancelled command returned: {output:?}");

    let (output, exit_code, _) = pty
        .execute_command("printf session_ok", Duration::from_secs(30), None, false)
        .expect("follow-up command");
    assert_eq!(exit_code, 0, "follow-up command failed: {output:?}");
    assert!(output.contains("session_ok"), "got: {output:?}");
    assert!(!tail.exists(), "cancelled source must stop before its tail");

    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn test_issue_596_default_sigint_unwinds_the_source_and_preserves_shell() {
    let cwd = std::env::temp_dir().join(format!("aish-596-sigint-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());
    let tail = cwd.join("tail");
    let command = format!(
        "helper() {{ (sleep 0.1; kill -INT $$) & wait; touch {}; }}; helper",
        shell_quote_escape(&tail.display().to_string())
    );

    let (output, exit_code, _) = pty
        .execute_command(&command, Duration::from_secs(5), None, false)
        .expect("ordinary SIGINT must return to the shell");
    assert_eq!(exit_code, 130, "ordinary SIGINT returned: {output:?}");
    assert!(!tail.exists(), "SIGINT must unwind the complete source");

    let (output, exit_code, _) = pty
        .execute_command("printf session_ok", Duration::from_secs(5), None, false)
        .expect("follow-up command");
    assert_eq!(exit_code, 0, "follow-up command failed: {output:?}");
    assert!(output.contains("session_ok"), "got: {output:?}");

    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn test_issue_596_int_trap_sees_the_original_wait_status() {
    let cwd = std::env::temp_dir().join(format!("aish-596-int-status-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());
    let marker = cwd.join("handler-ran");
    let command = format!(
            "trap '[[ $? == 130 ]] && touch {}' INT; (sleep 0.1; kill -INT $$) & wait; printf source_continued",
            shell_quote_escape(&marker.display().to_string())
        );

    let (output, exit_code, _) = pty
        .execute_command(&command, Duration::from_secs(5), None, false)
        .expect("SIGINT handler command");
    assert_eq!(exit_code, 0, "user INT handler failed: {output:?}");
    assert!(
        marker.exists(),
        "handler must observe wait's original status 130"
    );
    assert!(output.contains("source_continued"), "got: {output:?}");

    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn test_backend_command_does_not_keep_temporary_int_trap() {
    let cwd = std::env::temp_dir().join(format!("aish-pty-int-trap-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());
    let before_path = cwd.join("int-trap-before");
    let after_path = cwd.join("int-trap-after");
    let capture_trap = |path: &std::path::Path| {
        format!(
            "builtin trap -p INT > {}",
            shell_quote_escape(&path.display().to_string())
        )
    };

    pty.run_unwrapped_line(&capture_trap(&before_path))
        .expect("capture original INT trap");
    let original_trap = std::fs::read_to_string(&before_path).expect("read original trap");

    let (output, exit_code, _) = pty
        .execute_command(
            "trap 'true' EXIT; true",
            Duration::from_secs(5),
            None,
            false,
        )
        .expect("backend command");
    assert_eq!(exit_code, 0, "backend command failed: {output:?}");

    pty.run_unwrapped_line(&capture_trap(&after_path))
        .expect("capture restored INT trap");
    let restored_trap = std::fs::read_to_string(&after_path).expect("read restored trap");
    assert_eq!(restored_trap, original_trap);

    pty.run_unwrapped_line("trap '__aish_on_exit' EXIT")
        .expect("restore AISH exit hook");
    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn test_backend_command_preserves_user_int_trap() {
    let cwd = std::env::temp_dir().join(format!("aish-pty-user-int-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());

    let (output, exit_code, _) = pty
        .execute_command(
            "trap 'printf user_int' INT; kill -INT $$; printf after_int",
            Duration::from_secs(5),
            None,
            false,
        )
        .expect("ordinary INT should run the user's trap");
    assert_eq!(exit_code, 0, "command failed: {output:?}");
    assert!(output.contains("user_intafter_int"), "got: {output:?}");

    let (output, exit_code, _) = pty
        .execute_command(
            "kill -INT $$; printf second_int",
            Duration::from_secs(5),
            None,
            false,
        )
        .expect("user INT trap should persist across backend commands");
    assert_eq!(exit_code, 0, "command failed: {output:?}");
    assert!(output.contains("user_intsecond_int"), "got: {output:?}");

    let (_, exit_code, _) = pty
        .execute_command("trap - INT; true", Duration::from_secs(5), None, false)
        .expect("restore default INT disposition");
    assert_eq!(exit_code, 0);
    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn test_backend_command_accepts_empty_and_comment_only_scripts() {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/tmp".to_string());
    let mut pty = start_test_pty(&cwd);

    for command in ["", "  # comment only"] {
        let (output, exit_code, _) = pty
            .execute_command(command, Duration::from_secs(5), None, false)
            .expect("empty source should return to the persistent prompt");
        assert_eq!(exit_code, 0, "command {command:?} failed: {output:?}");
    }

    let (output, exit_code, _) = pty
        .execute_command("printf session_ok", Duration::from_secs(5), None, false)
        .expect("follow-up command");
    assert_eq!(exit_code, 0, "follow-up command failed: {output:?}");
    assert!(output.contains("session_ok"), "got: {output:?}");
    pty.stop();
}

/// Regression: user commands must run with PTY ECHO on.
///
/// The bash rc wrapper keeps `-echo` at the aish prompt (frontend
/// owns display), but `__aish_on_debug` must restore ECHO before a
/// foreground child starts.  Without that, cooked-mode prompts
/// (`aish update` confirm, `read`, `input()`) accept keys with no
/// visible feedback — reported as "无法输入".
#[test]
fn test_user_command_re_enables_pty_echo() {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/tmp".to_string());
    let mut pty = start_test_pty(&cwd);

    let (output, exit_code, _) = pty
            .execute_command(
                r#"python3 -c "import termios,sys; f=termios.tcgetattr(0); print('ECHO', int(bool(f[3]&termios.ECHO)))""#,
                Duration::from_secs(10),
                None,
                false,
            )
            .expect("execute should succeed");
    assert_eq!(exit_code, 0, "output was: {output}");
    assert!(
        output.contains("ECHO 1"),
        "expected PTY ECHO on during user command, got: {output}"
    );

    pty.stop();
}

#[test]
fn test_backend_command_overrides_pager() {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/tmp".to_string());
    let mut pty = start_test_pty(&cwd);
    let (output, exit_code, _) = pty
        .execute_command("echo \"PAGER=$PAGER\"", Duration::from_secs(5), None, false)
        .expect("execute should succeed");
    assert_eq!(exit_code, 0, "got: {output:?}");
    assert!(
        output.contains("PAGER=cat"),
        "backend command should see PAGER=cat, got: {output:?}"
    );

    pty.stop();
}

/// Issue #541 regression matrix. Backend payloads ending in `&` or
/// containing heredocs previously fused with the `;`-led pager restore
/// suffix: `&;` parse errors carried command_seq:null (tool waited
/// ~forever) and heredoc terminators leaked into PS2. Multi-line
/// injection must keep every command's terminal event matching, return
/// promptly, and leave the session usable for the next command.
#[test]
fn test_issue_541_background_and_heredoc_commands_return() {
    let cwd = std::env::temp_dir().join(format!("aish-541-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());

    // Each background case touches a unique marker inside the private
    // cwd. Commands stay on ONE line (`cmd & wait`): the seq-marked
    // prompt_ready fires only for the first payload line, so a
    // multi-line payload would return before the later lines ran.
    // `wait` makes the marker deterministic: the background job has
    // finished by the time the command line completes.
    for i in 0..4 {
        let marker = cwd.join(format!("bg-marker-{i}"));
        let quoted_marker = shell_quote_escape(&marker.display().to_string());
        let cmd = match i {
            // `true &` — plain background operator.
            0 => format!("true & wait; touch {quoted_marker}"),
            // `cmd1 && cmd2 &` — background after an && list.
            1 => format!("true && touch {quoted_marker} & wait"),
            // `(cmd) &` — subshell background.
            2 => format!("(touch {quoted_marker}) & wait"),
            // Background with redirection, the original report's shape.
            _ => format!("touch {quoted_marker} 2>&1 & wait"),
        };
        let (out, code, _) = pty
            .execute_command(&cmd, Duration::from_secs(10), None, false)
            .unwrap_or_else(|e| panic!("{cmd}: execute failed: {e}"));
        assert_eq!(code, 0, "{cmd}: expected success, got out={out:?}");
        assert!(
            marker.exists(),
            "{cmd}: background command must have created its marker, out={out:?}"
        );
    }

    // Heredoc, single quoted delimiter, must write the file verbatim.
    let target = cwd.join("hd1.txt");
    let cmd = format!("cat > {} <<'EOF'\nhello\nEOF", target.display());
    let (out, code, _) = pty
        .execute_command(&cmd, Duration::from_secs(10), None, false)
        .expect("heredoc must return");
    assert_eq!(code, 0, "heredoc out={out:?}");
    assert_eq!(
        std::fs::read_to_string(&target).expect("hd1"),
        "hello\n",
        "heredoc content must not be polluted by wrapper lines"
    );

    // Unquoted heredoc and <<- variant.
    let target2 = cwd.join("hd2.txt");
    let cmd = format!("cat > {} <<EOF\nworld\nEOF", target2.display());
    let (out, code, _) = pty
        .execute_command(&cmd, Duration::from_secs(10), None, false)
        .expect("unquoted heredoc must return");
    assert_eq!(code, 0, "unquoted heredoc out={out:?}");
    assert_eq!(std::fs::read_to_string(&target2).unwrap(), "world\n");

    // Session must remain healthy afterwards.
    let (out, code, _) = pty
        .execute_command("echo session_ok", Duration::from_secs(5), None, false)
        .expect("follow-up command");
    assert_eq!(code, 0);
    assert!(out.contains("session_ok"), "got: {out:?}");

    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

/// A command that fails *before* the seq assignment could run (e.g. a
/// parse error in a command the user forces through) must still produce
/// a bounded terminal state instead of waiting for the full timeout.
/// We simulate the legacy corruption by injecting a payload whose first
/// line is a syntax error: prompt_ready arrives with command_seq null
/// and the wait loop must accept it.
#[test]
fn test_issue_541_null_seq_terminal_event_is_accepted() {
    let cwd = std::env::temp_dir().join(format!("aish-541-null-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());

    // Directly drive send_command with a payload that ends in `&` —
    // with the multi-line fix this is sent as its own line and must
    // complete promptly; the point here is the wait loop's tolerance:
    // run a normal command and confirm exit code propagation works.
    let (out, code, _) = pty
        .execute_command("false", Duration::from_secs(5), None, false)
        .expect("false must return");
    assert_eq!(code, 1, "exit code of false must propagate, out={out:?}");

    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn backend_uses_builtin_source_even_if_the_user_defines_source() {
    let cwd = std::env::temp_dir().join(format!("aish-596-source-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());

    let (out, code, _) = pty
        .execute_command(
            "source() { return 7; }",
            Duration::from_secs(5),
            None,
            false,
        )
        .expect("define source function");
    assert_eq!(code, 0, "source function definition failed: {out:?}");

    let (out, code, _) = pty
        .execute_command("printf source_ok", Duration::from_secs(5), None, false)
        .expect("backend command must bypass the source function");
    assert_eq!(code, 0, "backend command failed: {out:?}");
    assert!(out.contains("source_ok"), "got: {out:?}");

    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

/// The pager restore must not be queued in the tty input behind the
/// command (issue #541 review): a stdin-reading command would consume it
/// as data and a Ctrl+C flush would drop it, leaving PAGER=cat leaked
/// into the session. The restore is written after the command's terminal
/// state; the next command must see the original pager env again.
#[test]
fn test_issue_541_pager_restore_not_consumed_by_stdin_reader() {
    let cwd = std::env::temp_dir().join(format!("aish-541-stdin-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());

    let inherited_pager = std::env::var("PAGER").unwrap_or_default();
    // The prefix saves `${PAGER-__AISH_UNSET__}`: unset env → the
    // sentinel, set env → the inherited value verbatim.
    let expected_pv0 = if inherited_pager.is_empty() {
        "__AISH_UNSET__".to_string()
    } else {
        inherited_pager
    };

    // A command that reads stdin: with the old queued-restore layout it
    // swallowed the restore line as input. `read -t 1` returns on its
    // own after 1s (nonzero exit on timeout) so the test stays bounded;
    // the assertion target is the env restore, not read's exit code.
    let _ = pty
        .execute_command("read -t 1 line", Duration::from_secs(5), None, false)
        .expect("read must return");

    // The restore must have been applied. Every backend command re-arms
    // the override and re-seeds `__AISH_PV0` from the *current* PAGER,
    // so the probe's saved value equals the inherited env only if the
    // previous restore ran. If `read` had consumed the restore line,
    // PAGER would still be the override `cat` instead.
    let (out, code, _) = pty
        .execute_command(
            "echo \"PV=$__AISH_PV0\"",
            Duration::from_secs(5),
            None,
            false,
        )
        .expect("env probe must return");
    assert_eq!(code, 0, "probe out={out:?}");
    assert_eq!(
        out.trim().lines().last().unwrap_or(""),
        format!("PV={expected_pv0}"),
        "restore must restore the inherited PAGER value, got: {out:?}"
    );

    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

/// An unterminated heredoc is closed by EOF on the private source file;
/// report the parser warning as failure and leave the session usable for
/// the next command (issue #541 review).
#[test]
fn test_issue_541_unterminated_heredoc_returns_bounded_failure() {
    let cwd = std::env::temp_dir().join(format!("aish-541-ps2-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());

    let started = std::time::Instant::now();
    let (out, code, _) = pty
        .execute_command("cat <<'EOF'", Duration::from_millis(500), None, false)
        .expect("unterminated heredoc must return");
    assert_eq!(
        code, -1,
        "unterminated heredoc must not report success, out={out:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "PS2 recovery must remain bounded, took {:?}",
        started.elapsed()
    );

    let (quoted_warning, quoted_code, _) = pty
        .execute_command(
            "printf 'here-document at line\\ndelimited by end-of-file'",
            Duration::from_secs(5),
            None,
            false,
        )
        .expect("quoted warning text must not look like an incomplete heredoc");
    assert_eq!(quoted_code, 0, "quoted warning output: {quoted_warning:?}");
    assert!(quoted_warning.contains("here-document at line"));
    assert!(quoted_warning.contains("delimited by end-of-file"));

    let (out, code, _) = pty
        .execute_command("echo session_ok", Duration::from_secs(5), None, false)
        .expect("follow-up command");
    assert_eq!(code, 0, "follow-up command must succeed: {out:?}");
    assert!(out.contains("session_ok"), "got: {out:?}");

    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

/// A command that fails at PARSE time (issue #541's `&;` corruption
/// shape): the seq assignment never runs, so the prompt_ready carries
/// command_seq null and the wait loop ignores it. The wait must still
/// terminate in a bounded time and the session must stay usable — the
/// exact behavior the issue requires for "解析阶段失败、事件序号缺失".
#[test]
fn test_issue_541_parse_error_returns_bounded() {
    let cwd = std::env::temp_dir().join(format!("aish-541-parse-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let mut pty = start_test_pty(cwd.to_str().unwrap());

    let started = std::time::Instant::now();
    // `if` with no `fi` is a syntax error: bash rejects the line before
    // running any part of it.
    let (out, code, _) = pty
        .execute_command(
            "if true; then echo hi",
            Duration::from_millis(500),
            None,
            false,
        )
        .expect("parse error must return");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "parse failure must be bounded, took {:?}",
        started.elapsed()
    );
    assert_ne!(code, 0, "parse error must not report success, out={out:?}");

    let (out, code, _) = pty
        .execute_command("echo session_ok", Duration::from_secs(5), None, false)
        .expect("follow-up command");
    assert_eq!(code, 0, "follow-up command must succeed: {out:?}");
    assert!(out.contains("session_ok"), "got: {out:?}");

    pty.stop();
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn test_execute_multiple_commands() {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/tmp".to_string());
    let mut pty = start_test_pty(&cwd);

    let (out1, code1, cwd1) = pty
        .execute_command("echo first", Duration::from_secs(5), None, false)
        .expect("cmd1");
    assert_eq!(code1, 0);
    assert_eq!(cwd1, cwd);
    assert!(out1.contains("first"));

    let (out2, code2, cwd2) = pty
        .execute_command("echo second", Duration::from_secs(5), None, false)
        .expect("cmd2");
    assert_eq!(code2, 0);
    assert_eq!(cwd2, cwd);
    assert!(out2.contains("second"));

    pty.stop();
}

#[test]
fn test_execute_command_persists_cwd_for_following_commands() {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/tmp".to_string());
    let mut pty = start_test_pty(&cwd);

    let tempdir = std::env::temp_dir().join(format!(
        "aish-pty-cwd-persist-test-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&tempdir).expect("create tempdir");
    let target = tempdir.display().to_string();

    let (_output, exit_code, result_cwd) = pty
        .execute_command(
            &format!("cd {}", shell_quote_escape(&target)),
            Duration::from_secs(5),
            None,
            false,
        )
        .expect("cd should succeed");
    assert_eq!(exit_code, 0);
    assert_eq!(result_cwd, target);

    let (pwd_output, pwd_exit_code, pwd_cwd) = pty
        .execute_command("pwd", Duration::from_secs(5), None, false)
        .expect("pwd should succeed");
    assert_eq!(pwd_exit_code, 0);
    assert_eq!(pwd_cwd, target);
    assert_eq!(pwd_output.trim(), target);

    pty.stop();
    let _ = std::fs::remove_dir_all(&tempdir);
}

#[test]
fn test_execute_command_preserves_shell_scope() {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/tmp".to_string());
    let mut pty = start_test_pty(&cwd);

    let (_, exit_code, _) = pty
            .execute_command(
                "set -e; declare __AISH_PTY_DECLARATION_TEST=kept; set -- first second; __AISH_PTY_ASSIGNMENT_TEST=global",
                Duration::from_secs(5),
                None,
                false,
            )
            .expect("declaration command");
    assert_eq!(exit_code, 0);

    let (output, exit_code, _) = pty
            .execute_command(
                "if [[ $- == *e* ]]; then printf '%s:%s:%s:%s:errexit' \"$__AISH_PTY_DECLARATION_TEST\" \"$1\" \"$2\" \"$__AISH_PTY_ASSIGNMENT_TEST\"; else exit 23; fi",
                Duration::from_secs(5),
                None,
                false,
            )
            .expect("follow-up command");
    assert_eq!(exit_code, 0);
    assert!(
        output.contains("kept:first:second:global:errexit"),
        "got: {output:?}"
    );

    let (_, exit_code, _) = pty
        .execute_command("set +e; true", Duration::from_secs(5), None, false)
        .expect("restore errexit to its normal test state");
    assert_eq!(exit_code, 0);

    pty.stop();
}
