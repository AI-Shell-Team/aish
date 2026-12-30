use super::*;

#[test]
fn test_strip_ansi_and_prompt_preserves_output_without_prompt() {
    assert_eq!(strip_ansi_and_prompt("file1\nfile2\n"), "file1\nfile2");
    assert_eq!(strip_ansi_and_prompt("hello world"), "hello world");
}

#[test]
fn test_strip_ansi_and_prompt_removes_only_detected_prompt_suffix() {
    assert_eq!(
        strip_ansi_and_prompt("file1\nfile2\n[user@host ~]$ \n"),
        "file1\nfile2"
    );
    assert_eq!(
        strip_ansi_and_prompt("value\r[user@host ~]$ "),
        "value",
        "output sharing the line with the prompt must be preserved"
    );
    assert_eq!(strip_ansi_and_prompt("[root@host ~]# "), "");
    assert_eq!(
        strip_ansi_and_prompt("value\n[ssh:user@host] [user@host ~]$ "),
        "value",
        "injected SSH marker must be removed with the prompt"
    );
    let long_prompt = format!("output\n[user@host /{}\u{2003}dir]$ ", "a".repeat(80));
    assert!(strip_ansi_and_prompt(&long_prompt).starts_with("output"));
}

#[test]
fn test_scan_output_ignores_ssh_in_reverse_isearch() {
    // Ctrl+R search display should NOT trigger detection
    let output = "(reverse-i-search)`ssh': ssh -l root 10.10.17.243\r\n";
    let host = scan_output_for_ssh_host(output);
    assert_eq!(host, None);
}

#[test]
fn test_is_plausible_ssh_host_accepts_ipv4() {
    assert!(is_plausible_ssh_host("10.10.17.243"));
    assert!(is_plausible_ssh_host("192.168.1.1"));
    assert!(is_plausible_ssh_host("root@10.10.17.243"));
}

#[test]
fn test_is_plausible_ssh_host_accepts_hostname() {
    assert!(is_plausible_ssh_host("example.com"));
    assert!(is_plausible_ssh_host("build-ssh-01.prod.example.com"));
    assert!(is_plausible_ssh_host("localhost"));
    assert!(is_plausible_ssh_host("user@build-ssh-01"));
}

#[test]
fn test_is_plausible_ssh_host_rejects_glued_digit_letter() {
    // The corruption pattern: output_ssh_scan concatenates partial
    // typing across chunks (e.g. `ssh 10.10.17.243` followed by `ssh`
    // while reverse-i-search is in flight), producing a line like
    // `ssh 10.10.17.243ssh`. parse_ssh_command returns the trailing
    // token verbatim; the validator must reject it.
    assert!(!is_plausible_ssh_host("10.10.17.243ssh"));
    assert!(!is_plausible_ssh_host("10.10.17.243abc"));
    assert!(!is_plausible_ssh_host("192.168.1.1xyz"));
}

#[test]
fn test_is_plausible_ssh_host_rejects_empty_and_garbage() {
    assert!(!is_plausible_ssh_host(""));
    assert!(!is_plausible_ssh_host("@"));
    assert!(!is_plausible_ssh_host("user@"));
    assert!(!is_plausible_ssh_host("-bad.example.com"));
    assert!(!is_plausible_ssh_host("bad-.example.com"));
}

#[test]
fn test_is_plausible_ssh_host_rejects_invalid_ipv4() {
    // 4 all-numeric labels that fail strict IPv4 validation must NOT
    // fall through to the general hostname check (each label is
    // alphanumeric). Without this rejection they would be accepted
    // and poison remote_host_for_probe with an impossible address.
    assert!(!is_plausible_ssh_host("999.999.999.999"));
    assert!(!is_plausible_ssh_host("256.256.256.256"));
    assert!(!is_plausible_ssh_host("1.2.3.256"));
}

#[test]
fn test_scan_output_rejects_glued_corruption() {
    // Simulates the buffer state when output_ssh_scan has accumulated
    // partial typing from the user. The line `ssh 10.10.17.243ssh`
    // would be extracted by parse_ssh_command but must be rejected by
    // the plausibility check so the host in remote_host_for_probe
    // does not get poisoned.
    let output = "ssh 10.10.17.243ssh\r\n";
    let host = scan_output_for_ssh_host(output);
    assert_eq!(host, None);
}

#[test]
fn test_scan_output_rejects_ssh_in_command_output() {
    // `w | grep ssh` prints lines describing active SSH sessions —
    // the `ssh` token appears in the middle of the line as data, not
    // as a command being executed. Picking it up would update
    // remote_host_for_probe and re-trigger PS1 injection, stacking
    // multiple `[ssh:...]` markers in the prompt.
    let output =
            "root     pts/1    10.10.73.60      086月26 14days  0.06s  0.05s ssh -l root 10.10.17.243\r\n";
    let host = scan_output_for_ssh_host(output);
    assert_eq!(host, None);
}

#[test]
fn test_scan_output_rejects_log_line_with_ssh() {
    // System log lines that mention ssh are not user-typed commands.
    let output = "Jun 23 02:00:00 host sshd[1234]: Accepted publickey for root from 10.0.0.5\r\n";
    let host = scan_output_for_ssh_host(output);
    assert_eq!(host, None);
}

#[test]
fn test_scan_output_ignores_ssh_in_forward_isearch() {
    let output = "(i-search)`ssh': ssh user@192.168.1.1\r\n";
    let host = scan_output_for_ssh_host(output);
    assert_eq!(host, None);
}

#[test]
fn test_scan_output_rejects_bare_ssh_at_line_start() {
    // A bare `ssh ...` at the start of a line is the outer session's
    // own command echo (no prompt prefix). Treating it as a nested
    // session would push a fake stack frame and re-enable PS1
    // injection after the outer session disconnects. Only the
    // `<prompt> ssh ...` shape is accepted.
    let output = "ssh -l root 10.10.17.243\r\n";
    let host = scan_output_for_ssh_host(output);
    assert_eq!(host, None);
}

#[test]
fn test_scan_output_detects_ssh_after_remote_prompt() {
    // User pressed Up-arrow to recall an ssh command from inside an
    // already-connected remote bash. Bash redraws the line with the
    // prompt prefix, then echoes it on Enter. The scan must see the
    // prompt-terminated shape and detect the nested SSH target.
    let output = "[ssh:10.10.17.130] [root@xzxserver ~]# ssh -l root 10.10.17.243\r\n";
    let host = scan_output_for_ssh_host(output);
    assert_eq!(host, Some("10.10.17.243".to_string()));
}

#[test]
fn test_scan_output_detects_ssh_after_bare_prompt() {
    // Same shape without our own marker prefix (e.g. right after SSH,
    // before PS1 injection completed).
    let output = "[root@host ~]# ssh user@10.0.0.5\r\n";
    let host = scan_output_for_ssh_host(output);
    assert_eq!(host, Some("user@10.0.0.5".to_string()));
}

#[test]
fn test_scan_output_ignores_non_ssh_isearch() {
    let output = "(reverse-i-search)`ls': ls -la\r\n";
    let host = scan_output_for_ssh_host(output);
    assert_eq!(host, None);
}

#[test]
fn test_scan_output_for_ssh_success_detects_password_prompt() {
    // OpenSSH password prompt — connection succeeded, auth starting.
    let cases = [
        "root@10.10.17.242's password:",
        "user@host's password: ",
        "Password:",
        "Password: ",
        "password for root@10.10.17.242:",
    ];
    for c in &cases {
        assert!(
            scan_output_for_ssh_success(c),
            "expected success detection for: {:?}",
            c
        );
    }
}

#[test]
fn test_scan_output_for_ssh_success_detects_last_login_motd() {
    // OpenSSH default MOTD line — session fully established.
    let cases = [
        "Last login: Fri Jun 26 14:23:01 2026 from 10.0.0.5\r\n",
        "last login: Wed Apr  1 09:00:00 2026\r\n",
    ];
    for c in &cases {
        assert!(
            scan_output_for_ssh_success(c),
            "expected success detection for: {:?}",
            c
        );
    }
}

#[test]
fn test_scan_output_for_ssh_success_ignores_normal_output() {
    // Normal prompts, errors, MOTD-without-login must NOT trigger.
    let benign = [
        "[root@v25 ~]# ",
        "user@host:~$ ",
        "Welcome to Ubuntu 22.04 LTS\r\n",
        "ssh: connect to host 10.10.17.242 port 22: Connection timed out\r\n",
        "# I will password: protect this\r\n",
        "echo 'last login: never'\r\n",
    ];
    for c in &benign {
        assert!(
            !scan_output_for_ssh_success(c),
            "false positive on benign output: {:?}",
            c
        );
    }
}

#[test]
fn test_scan_output_for_ssh_failure_detects_common_errors() {
    // Each realistic OpenSSH error line must trigger failure detection.
    let cases = [
        "ssh: connect to host 10.10.17.242 port 22: Connection timed out\r\n",
        "ssh: connect to host 10.10.17.242 port 22: No route to host\r\n",
        "ssh: connect to host 10.10.17.242 port 22: Connection refused\r\n",
        "ssh: Could not resolve hostname badhost.xyz: Name or service not known\r\n",
        "kex_exchange_identification: read: Connection reset by peer\r\n",
        "received disconnect from 10.10.17.242 port 22:2: Too many authentication failures\r\n",
        "root@10.10.17.242: Permission denied (publickey,password).\r\n",
    ];
    for c in &cases {
        assert!(
            scan_output_for_ssh_failure(c).is_some(),
            "expected failure detection for: {:?}",
            c
        );
    }
}

#[test]
fn test_scan_output_for_ssh_failure_ignores_normal_output() {
    // Normal prompts and MOTD must NOT trigger failure detection.
    let benign = [
        "Last login: Fri Jun 26 04:59:52 2026 from 10.10.73.60\r\n",
        "[root@v25 ~]# ",
        "user@host:~$ ",
        "Welcome to Ubuntu 22.04 LTS\r\n",
        "ssh -l root 10.10.17.242\r\n", // echoed command line itself
    ];
    for c in &benign {
        assert!(
            scan_output_for_ssh_failure(c).is_none(),
            "false positive on benign output: {:?}",
            c
        );
    }
}

#[test]
fn test_scan_output_for_ssh_failure_ignores_remote_command_errors() {
    // Regression: phrases like "Permission denied" appearing mid-line
    // inside a legitimate nested SSH session must NOT trigger failure
    // detection. Only SSH-client-emitted line-start markers count.
    let benign = [
        // File-access error from `ls` inside the nested session.
        "ls: cannot open 'foo': Permission denied\r\n",
        // bash script invocation failure.
        "bash: ./script.sh: Permission denied\r\n",
        // sudo prompt mid-line.
        "sudo: user1 is not in the sudoers file. This incident will be reported.\r\n",
        // Generic error containing the bare phrases — must NOT match.
        "echo 'connection timed out' was the error\r\n",
        "grep -i 'no route to host' /var/log/messages\r\n",
    ];
    for c in &benign {
        assert!(
            scan_output_for_ssh_failure(c).is_none(),
            "false positive on remote command output: {:?}",
            c
        );
    }
}

#[test]
fn test_scan_output_for_ssh_failure_strips_ansi_escapes() {
    // Errors may arrive with colour escapes (e.g. from a remote shell
    // wrapper). Detection must still fire after stripping.
    let raw = "\x1b[31mssh: connect to host 10.10.17.242 port 22: \
                   Connection timed out\x1b[0m\r\n";
    assert!(scan_output_for_ssh_failure(raw).is_some());
}

#[test]
fn test_clean_pty_output() {
    let raw = "\x1b[0m\x1b[32mecho hello\x1b[0m\r\nhello world\r\n\x1b[?2004l";
    let cleaned = clean_pty_output(raw, "echo hello");
    assert_eq!(cleaned, "hello world");
}

#[test]
fn test_clean_pty_output_strips_sudo_auth_noise() {
    let raw = "sudo ls /root\r\n请输入密码：\r\n验证成功\r\nconfig.yaml\r\n";
    let cleaned = clean_pty_output(raw, "sudo ls /root");
    assert_eq!(cleaned, "config.yaml");
}

#[test]
fn heredoc_detection_ignores_arithmetic_left_shifts() {
    // `<<` inside an arithmetic context is a left shift, not a
    // here-document operator. Treating it as one marked a successful
    // command as failed and consumed the tool-failure budget.
    for source in [
        "echo A=$((1<<3))",
        "echo B=$(( 1 << 3 ))",
        "((y=1<<2)); echo Y=$y",
        "echo $[1<<3]",
        "echo $(( (1<<2) + 1 ))",
        "echo $((1<<(2+1)))",
        "if ((1<<2)); then echo yes; fi",
        "for ((i=0;i<3;i++)); do echo $i; done",
    ] {
        assert!(
            !command_has_unclosed_heredoc(source),
            "arithmetic shift misread as a here-document: {source}"
        );
    }

    // A real here-document next to an arithmetic expression is still
    // detected.
    assert!(command_has_unclosed_heredoc("echo $((1<<2)) <<EOF"));
    assert!(!command_has_unclosed_heredoc("cat <<< $((3<<2))"));
}

#[test]
fn heredoc_detection_uses_source_tokens_not_quoted_text_or_body() {
    assert!(command_has_unclosed_heredoc("cat <<'EOF'"));
    assert!(!command_has_unclosed_heredoc("cat <<'EOF'\nhello\nEOF"));
    assert!(!command_has_unclosed_heredoc("printf '<<EOF'"));
    assert!(!command_has_unclosed_heredoc(
        "cat <<EOF\nliteral <<OTHER\nEOF"
    ));
    assert!(!command_has_unclosed_heredoc("cat <<-EOF\n\tbody\n\tEOF"));
}
