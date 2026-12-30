use super::*;

use crate::persistent::remote::{DangerLevel, RemoteContextSnapshot, ShellKind, SshCommandInfo};
use crate::persistent::test_support::{make_minimal_snapshot, make_simple_info};

#[test]
fn test_looks_like_remote_prompt_bash_bracket_root() {
    assert!(looks_like_remote_prompt(b"[root@host ~]# "));
}

#[test]
fn test_looks_like_remote_prompt_bash_bracket_user() {
    assert!(looks_like_remote_prompt(b"[user@host dir]$ "));
}

#[test]
fn test_looks_like_remote_prompt_with_ansi_color() {
    assert!(looks_like_remote_prompt(
        b"\x1b[01;31mroot@host\x1b[00m:\x1b[01;34m~\x1b[00m# "
    ));
}

#[test]
fn test_looks_like_remote_prompt_with_osc_title_prefix() {
    // Bash's default PS1 on RHEL/Fedora emits an OSC title-setting
    // sequence before the visible prompt. Detection must see through it.
    assert!(looks_like_remote_prompt(
        b"\x1b]0;root@xzxserver:~\x07\x1b[?1034h[root@xzxserver ~]# "
    ));
}

#[test]
fn test_strip_ansi_handles_csi_osc_and_single_char() {
    assert_eq!(strip_ansi(b"abc"), "abc");
    assert_eq!(strip_ansi(b"\x1b[31mred\x1b[0m"), "red");
    // OSC with BEL terminator
    assert_eq!(strip_ansi(b"\x1b]0;title\x07rest"), "rest");
    // OSC with ST (\x1b\\) terminator
    assert_eq!(strip_ansi(b"\x1b]0;title\x1b\\rest"), "rest");
    // Single-char escape (save cursor)
    assert_eq!(strip_ansi(b"\x1b7X"), "X");
}

#[test]
fn test_looks_like_remote_prompt_rejects_long_output() {
    // A 200-char line ending in `# ` should be rejected as it is almost
    // certainly command output, not a prompt.
    let long_line = format!("{}# ", "x".repeat(200));
    assert!(!looks_like_remote_prompt(long_line.as_bytes()));
}

#[test]
fn test_looks_like_remote_prompt_rejects_plain_text() {
    // No prompt structure punctuation -> reject.
    assert!(!looks_like_remote_prompt(b"hello world# "));
    assert!(!looks_like_remote_prompt(b"done$ "));
}

#[test]
fn test_looks_like_remote_prompt_rejects_no_terminator() {
    assert!(!looks_like_remote_prompt(b"[root@host ~]"));
    assert!(!looks_like_remote_prompt(b"[root@host ~]#"));
    assert!(!looks_like_remote_prompt(b"[root@host ~] #"));
}

#[test]
fn test_looks_like_remote_prompt_accepts_zsh_bare_percent() {
    // zsh's default prompt is often just `host% ` with no `@`/`[`/`]`.
    // Without explicit support these would be rejected and PS1
    // injection never fired on plain zsh prompts.
    assert!(looks_like_remote_prompt(b"host% "));
    assert!(looks_like_remote_prompt(b"build-01% "));
}

#[test]
fn test_looks_like_remote_prompt_rejects_percent_with_garbage_stem() {
    // Trailing `% ` only counts as a zsh prompt when the stem looks
    // like a bare hostname — free-form text ending in `% ` is still
    // command output, not a prompt.
    assert!(!looks_like_remote_prompt(b"some output text% "));
    assert!(!looks_like_remote_prompt(b"50% "));
    assert!(!looks_like_remote_prompt(b"foo bar% "));
}

#[test]
fn test_last_line_is_remote_prompt_plain_prompt() {
    assert!(last_line_is_remote_prompt(b"[root@host ~]# "));
}

#[test]
fn test_last_line_is_remote_prompt_after_output() {
    assert!(last_line_is_remote_prompt(b"file1\nfile2\n[root@host ~]# "));
}

#[test]
fn test_last_line_is_remote_prompt_rejects_command_echo() {
    // Prompt followed by partial user input must not trigger — we'd be
    // interrupting the user mid-type.
    assert!(!last_line_is_remote_prompt(b"[root@host ~]# pwd"));
    assert!(!last_line_is_remote_prompt(b"[root@host ~]# ls"));
}

#[test]
fn test_last_line_is_remote_prompt_rejects_plain_output() {
    assert!(!last_line_is_remote_prompt(b"file1\nfile2\nfile3\n"));
    assert!(!last_line_is_remote_prompt(b"hello world"));
}

#[test]
fn test_build_ps1_marker_command_contains_zero_width_markers() {
    let info = make_simple_info("10.10.17.130");
    let snap = make_minimal_snapshot();
    let cmd = build_ps1_marker_command(&info, &snap, DangerLevel::None, false, true, true, true);
    let s = String::from_utf8(cmd).expect("valid UTF-8");
    assert!(s.starts_with(' '), "must start with space for HISTCONTROL");
    assert!(
        s.contains("\\[\\e[33m\\]"),
        "missing \\[ before yellow color"
    );
    assert!(s.contains("\\[\\e[0m\\]"), "missing \\[ before reset");
    assert!(s.contains("[ssh:10.10.17.130"), "missing marker text");
    assert!(s.ends_with('\r'), "must end with CR");
    assert!(s.contains("\"$PS1\""));
    assert!(
        s.contains("printf '\\33[A\\33[J'"),
        "missing echo-clearing printf"
    );
}

#[test]
fn test_build_ps1_marker_command_danger_uses_red_bold() {
    let info = make_simple_info("prod-web-03");
    let snap = make_minimal_snapshot();
    let cmd = build_ps1_marker_command(&info, &snap, DangerLevel::Danger, false, true, true, true);
    let s = String::from_utf8_lossy(&cmd);
    assert!(s.contains("\\[\\e[31;1m\\]"), "Danger must use red+bold");
    assert!(!s.contains("\\[\\e[33m\\]"), "Danger must not use yellow");
}

#[test]
fn test_build_ps1_marker_command_wraps_live_ansi_in_zero_width_markers() {
    // Live segments (venv, git, ROOT) MUST be plain text — no ANSI
    // colour escapes. Bash does not parse `\[ \]` markers from
    // variable expansion (only from literal PS1), so wrapping the
    // escapes is futile and would either:
    //   (a) leave bare ESC bytes that readline counts as visible
    //       columns — causing residual characters after Up/Down
    //       history navigation; or
    //   (b) leak literal `\[\]` glyphs into the prompt (what
    //       happens if you embed `\[` in the variable value).
    // Stripping colour from the variable avoids both. The segments
    // stay visible as plain text (`|main`, `[ROOT]`, `|venv-name`).
    let info = make_simple_info("v25");
    let snap = make_minimal_snapshot();
    let cmd = build_ps1_marker_command(&info, &snap, DangerLevel::None, true, true, true, true);
    let s = String::from_utf8(cmd).expect("valid UTF-8");
    // venv segment: plain concatenation, no $'\x1b...' ANSI-C quote.
    assert!(
        !s.contains(r"$'\x1b[36m"),
        "venv segment must not use ANSI escape; cmd={}",
        s
    );
    assert!(
        !s.contains(r"$'\x1b[35m"),
        "git segment must not use ANSI escape; cmd={}",
        s
    );
    assert!(
        !s.contains(r"$'\x1b[31m"),
        "ROOT segment must not use ANSI escape; cmd={}",
        s
    );
    // The text labels must still appear (so the feature works).
    assert!(
        s.contains("[ROOT]"),
        "ROOT badge text must be present; cmd={}",
        s
    );
    // No literal \[\] leaking.
    assert!(
        !s.contains(r"\[\]"),
        "no literal \\[\\] glyphs should appear in cmd; cmd={}",
        s
    );
}

#[test]
fn test_build_ps1_marker_command_disabled_path_is_minimal() {
    // enable_git=false produces a single-line legacy-shaped injection
    // (no hook, no PROMPT_COMMAND touch). Used for non-bash shells too.
    let info = make_simple_info("v25");
    let snap = make_minimal_snapshot();
    let cmd = build_ps1_marker_command(&info, &snap, DangerLevel::None, false, true, true, true);
    let s = String::from_utf8_lossy(&cmd);
    assert!(
        !s.contains("__aish_ctx_hook"),
        "disabled path must not install hook"
    );
    assert!(
        !s.contains("PROMPT_COMMAND"),
        "disabled path must not touch PROMPT_COMMAND"
    );
}

#[test]
fn test_build_ps1_marker_command_includes_segments() {
    let info = SshCommandInfo {
        user: Some("root".into()),
        host: "prod-web-03".into(),
        jump_chain: vec!["bastion".into()],
        dest_raw: "root@prod-web-03".into(),
    };
    let snap = RemoteContextSnapshot {
        container: Some("docker".into()),
        shell_type: ShellKind::Bash,
        kube_context: Some("prod-cluster".into()),
        is_kube_prod: true,
    };
    let cmd = build_ps1_marker_command(&info, &snap, DangerLevel::Danger, true, true, true, true);
    let s = String::from_utf8_lossy(&cmd);
    assert!(s.contains("[ssh:root@prod-web-03"), "user@host");
    assert!(s.contains("⤴ bastion"), "jump chain");
    assert!(s.contains("bash"), "shell name");
    assert!(s.contains("docker"), "container");
    assert!(s.contains("kube:prod-cluster"), "kube context");
    assert!(s.contains("__aish_ctx_hook"), "hook definition");
    assert!(
        s.contains("PROMPT_COMMAND=__aish_ctx_hook"),
        "hook installation"
    );
    assert!(s.contains("[ \"$EUID\" = 0 ]"), "live root escalation");
    assert!(s.contains("${__aish_ctx_live}"), "live var reference");
}

#[test]
fn test_build_ps1_marker_command_non_bash_omits_hook() {
    let info = make_simple_info("host");
    let mut snap = make_minimal_snapshot();
    snap.shell_type = ShellKind::Zsh;
    let cmd = build_ps1_marker_command(&info, &snap, DangerLevel::None, true, true, true, true);
    let s = String::from_utf8_lossy(&cmd);
    assert!(
        !s.contains("__aish_ctx_hook"),
        "non-bash must not install hook"
    );
    assert!(s.contains("[ssh:host"), "still has host marker");
}

#[test]
fn test_build_ps1_marker_command_hide_container_when_disabled() {
    let info = make_simple_info("host");
    let snap = RemoteContextSnapshot {
        container: Some("docker".into()),
        shell_type: ShellKind::Bash,
        kube_context: None,
        is_kube_prod: false,
    };
    let cmd = build_ps1_marker_command(&info, &snap, DangerLevel::None, true, true, false, true);
    let s = String::from_utf8_lossy(&cmd);
    assert!(
        !s.contains("| docker"),
        "container segment must hide when show_container=false"
    );
}

#[test]
fn test_build_ps1_marker_command_hide_kube_when_disabled() {
    let info = make_simple_info("host");
    let snap = RemoteContextSnapshot {
        container: None,
        shell_type: ShellKind::Bash,
        kube_context: Some("prod-cluster".into()),
        is_kube_prod: false,
    };
    let cmd = build_ps1_marker_command(&info, &snap, DangerLevel::None, true, true, true, false);
    let s = String::from_utf8_lossy(&cmd);
    assert!(
        !s.contains("kube:prod-cluster"),
        "kube segment must hide when show_kube=false"
    );
}

// Integration-shape tests covering the Task 6 injection-site decisions.
// These reproduce the gating logic of the inline block in
// `send_command_interactive` so a regression in either site is caught.

/// Mirrors the ShellKind detection performed at the PS1 injection site.
fn detect_shell_kind_from_prompt(last_line: &[u8]) -> ShellKind {
    if last_line.ends_with(b"% ") {
        ShellKind::Zsh
    } else if last_line.ends_with(b"> ") {
        ShellKind::Fish
    } else {
        // Includes `$ `, `# `, bracketed prompts, and the empty case —
        // bash is the safest default and the most common shell.
        ShellKind::Bash
    }
}

#[test]
fn test_shell_kind_detection_from_prompt_shape() {
    assert!(matches!(
        detect_shell_kind_from_prompt(b"user@host:~$ "),
        ShellKind::Bash
    ));
    assert!(matches!(
        detect_shell_kind_from_prompt(b"[root@host ~]# "),
        ShellKind::Bash
    ));
    assert!(matches!(
        detect_shell_kind_from_prompt(b"% "),
        ShellKind::Zsh
    ));
    assert!(matches!(
        detect_shell_kind_from_prompt(b"host ~> "),
        ShellKind::Fish
    ));
    // Empty / unknown → bash default.
    assert!(matches!(
        detect_shell_kind_from_prompt(b""),
        ShellKind::Bash
    ));
}

/// When remote_rich_prompt is OFF (or enable_git is OFF), the legacy path
/// must produce a `[ssh:host]` literal with NO `| bash` segment so the
/// DejaGnu opt-out test (which forbids `\|[\w]+` after the marker) keeps
/// passing.
#[test]
fn test_legacy_path_produces_minimal_marker_for_opt_out() {
    let info = make_simple_info("localhost");
    let snap = RemoteContextSnapshot::minimal(ShellKind::Bash);
    let cmd = build_ps1_marker_command(&info, &snap, DangerLevel::None, false, false, false, false);
    let s = String::from_utf8_lossy(&cmd);
    assert!(
        s.contains("[ssh:localhost]"),
        "legacy literal must be [ssh:localhost], got: {}",
        s
    );
    assert!(
        !s.contains("| bash"),
        "legacy path must NOT include shell_name segment (would trip DejaGnu opt-out)"
    );
    assert!(!s.contains("docker"), "no container in legacy");
    assert!(!s.contains("kube:"), "no kube in legacy");
}

/// Danger escalation: root user + prod kube context → Danger.
/// Validates the `max(static, kube)` expression used at injection time.
#[test]
fn test_danger_escalation_root_plus_prod_kube() {
    let info = SshCommandInfo {
        user: Some("root".into()),
        host: "host".into(),
        jump_chain: vec![],
        dest_raw: "root@host".into(),
    };
    // Static danger from root user.
    assert!(matches!(info.danger_static(&[]), DangerLevel::Danger));
    // Static danger from hostname pattern.
    let info2 = SshCommandInfo {
        user: None,
        host: "prod-web-01".into(),
        jump_chain: vec![],
        dest_raw: "prod-web-01".into(),
    };
    let patterns = vec!["^prod-".to_string()];
    let compiled = aish_config::compile_remote_danger_patterns(&patterns);
    assert!(matches!(
        info2.danger_static(&compiled),
        DangerLevel::Danger
    ));
    // kube danger.
    let snap = RemoteContextSnapshot {
        container: None,
        shell_type: ShellKind::Bash,
        kube_context: Some("prod-cluster".into()),
        is_kube_prod: true,
    };
    assert!(matches!(snap.kube_danger(), DangerLevel::Danger));
    // Combined: max(static=Danger, kube=None) → Danger.
    let combined = info.danger_static(&[]).max(snap.kube_danger());
    assert!(matches!(combined, DangerLevel::Danger));
}

/// Rich path on bash with prod kube context bakes kube segment into PS1
/// literal and selects the danger color (red+bold).
#[test]
fn test_rich_path_bakes_kube_segment_with_danger_color() {
    let info = make_simple_info("localhost");
    let snap = RemoteContextSnapshot {
        container: None,
        shell_type: ShellKind::Bash,
        kube_context: Some("prod-cluster".into()),
        is_kube_prod: true,
    };
    let cmd = build_ps1_marker_command(
        &info,
        &snap,
        DangerLevel::Danger,
        true, // enable_git
        true, // show_venv
        true, // show_container
        true, // show_kube
    );
    let s = String::from_utf8_lossy(&cmd);
    assert!(s.contains("[ssh:localhost | bash | kube:prod-cluster]"));
    assert!(
        s.contains("\\[\\e[31;1m\\]"),
        "danger color must be red+bold"
    );
}

#[test]
fn test_write_all_with_retry_retries_eintr_and_partial_writes() {
    let mut calls = Vec::new();
    let mut results = vec![Err(libc::EINTR), Ok(2usize), Ok(1usize), Ok(2usize)].into_iter();

    let fully_written = write_all_with_retry(b"hello", |chunk| {
        calls.push(String::from_utf8(chunk.to_vec()).unwrap());
        results.next().expect("expected another write result")
    });

    assert!(fully_written, "should report full write on success");
    assert_eq!(calls, vec!["hello", "hello", "llo", "lo"]);
}

#[test]
fn test_write_all_with_retry_returns_false_on_zero_write() {
    // Ok(0) signals EOF / closed fd — helper must give up and report false
    // so callers (e.g. PS1 injection) can retry on the next opportunity.
    let fully_written = write_all_with_retry(b"hello", |_| Ok(0));
    assert!(!fully_written);
}

#[test]
fn test_write_all_with_retry_returns_false_on_non_eintr_error() {
    // Non-EINTR errors abort immediately; caller sees false.
    let fully_written = write_all_with_retry(b"hello", |_| Err(libc::EIO));
    assert!(!fully_written);
}

#[test]
fn test_strip_ps1_echo_no_suppressor_returns_input_untouched() {
    // When remaining == 0, the suppressor is inert and returns data as-is.
    let mut sup = Ps1EchoSuppressor {
        pattern: build_ps1_marker_command(
            &make_simple_info("10.10.17.243"),
            &make_minimal_snapshot(),
            DangerLevel::None,
            false,
            true,
            true,
            true,
        ),
        remaining: 0,
        started: std::time::Instant::now(),
        pending: Vec::new(),
        pending_printf_erase: None,
    };
    let data = b"hello world\n";
    assert_eq!(strip_ps1_echo(data, &mut sup), data.to_vec());
}

#[test]
fn test_strip_ps1_echo_strips_local_echo_with_cr() {
    // Local PTY ECHO returns the exact bytes written (including trailing \r).
    let pattern = build_ps1_marker_command(
        &make_simple_info("10.10.17.243"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        false,
        true,
        true,
        true,
    );
    let mut sup = Ps1EchoSuppressor {
        pattern: pattern.clone(),
        remaining: 2,
        started: std::time::Instant::now(),
        pending: Vec::new(),
        pending_printf_erase: None,
    };
    // Construct an echoed chunk: leading banner + the echoed command (pattern
    // already ends with \r) + trailing prompt fragment.
    let mut data = b"banner line\r\n".to_vec();
    data.extend_from_slice(&pattern);
    data.extend_from_slice(b"[root@host ~]# ");
    let stripped = strip_ps1_echo(&data, &mut sup);
    assert_eq!(sup.remaining, 1, "should have consumed one echo");
    let s = String::from_utf8_lossy(&stripped);
    assert!(!s.contains("PS1="), "PS1= still in output: {}", s);
    assert!(s.contains("banner line"), "banner dropped: {}", s);
    assert!(s.contains("[root@host ~]#"), "prompt dropped: {}", s);
}

#[test]
fn test_strip_ps1_echo_strips_remote_echo_with_escape_sequence() {
    // Remote bash ECHO + printf output: the literal command (with the trailing
    // \r turning into \r\n through OPOST) followed by the actual escape bytes
    // \x1b[A\x1b[J emitted by printf.
    let pattern = build_ps1_marker_command(
        &make_simple_info("10.10.17.243"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        false,
        true,
        true,
        true,
    );
    let escape = vec![0x1b, b'[', b'A', 0x1b, b'[', b'J'];
    let mut sup = Ps1EchoSuppressor {
        pattern: pattern.clone(),
        remaining: 1, // simulating local echo already consumed
        started: std::time::Instant::now(),
        pending: Vec::new(),
        pending_printf_erase: None,
    };
    // Strip the trailing \r from pattern, simulate \r\n line ending, then escape.
    let mut data = pattern.clone();
    let cr_idx = data.len() - 1; // last byte is \r
    data[cr_idx] = b'\n';
    data.insert(cr_idx, b'\r'); // now ends with \r\n
    data.extend_from_slice(&escape);
    data.extend_from_slice(b"[ssh:10.10.17.243] [root@v25 ~]# ");
    let stripped = strip_ps1_echo(&data, &mut sup);
    assert_eq!(sup.remaining, 0, "should have consumed the remote echo");
    let s = String::from_utf8_lossy(&stripped);
    assert!(!s.contains("PS1="), "PS1= still in output: {}", s);
    // The escape bytes should now be preserved (not stripped).
    assert!(
        s.contains('\x1b'),
        "escape bytes should be present: {:?}",
        s
    );
    assert!(s.contains("[root@v25 ~]#"), "prompt dropped: {}", s);
}

#[test]
fn test_strip_ps1_echo_strips_both_echoes_in_one_chunk() {
    // Pathological case: both echoes arrive in a single read() (e.g. very
    // fast local SSH). The function must loop and strip both.
    let pattern = build_ps1_marker_command(
        &make_simple_info("10.10.17.243"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        false,
        true,
        true,
        true,
    );
    let escape = vec![0x1b, b'[', b'A', 0x1b, b'[', b'J'];
    let mut sup = Ps1EchoSuppressor {
        pattern: pattern.clone(),
        remaining: 2,
        started: std::time::Instant::now(),
        pending: Vec::new(),
        pending_printf_erase: None,
    };
    let mut data = pattern.clone(); // local echo (ends with \r)
                                    // Remote echo: pattern without trailing \r, then \r\n, then escape bytes.
    let mut remote = pattern[..pattern.len() - 1].to_vec();
    remote.push(b'\r');
    remote.push(b'\n');
    remote.extend_from_slice(&escape);
    data.extend_from_slice(&remote);
    data.extend_from_slice(b"prompt# ");
    let stripped = strip_ps1_echo(&data, &mut sup);
    assert_eq!(sup.remaining, 0, "should have consumed both echoes");
    let s = String::from_utf8_lossy(&stripped);
    assert!(!s.contains("PS1="), "PS1= leaked: {}", s);
    // The escape bytes should now be preserved (not stripped).
    assert!(s.contains('\x1b'), "escape should be present: {:?}", s);
    assert!(s.contains("prompt#"), "prompt dropped: {}", s);
}

#[test]
fn test_strip_ps1_echo_no_match_returns_input_unchanged() {
    // No pattern match → data unchanged.
    let mut sup = Ps1EchoSuppressor {
        pattern: build_ps1_marker_command(
            &make_simple_info("10.10.17.243"),
            &make_minimal_snapshot(),
            DangerLevel::None,
            false,
            true,
            true,
            true,
        ),
        remaining: 2,
        started: std::time::Instant::now(),
        pending: Vec::new(),
        pending_printf_erase: None,
    };
    let data = b"totally unrelated output\n";
    assert_eq!(strip_ps1_echo(data, &mut sup), data.to_vec());
    assert_eq!(sup.remaining, 2, "should not have consumed anything");
}

#[test]
fn test_strip_ps1_echo_buffers_split_match_across_chunks() {
    // PTY reads are not message-framed: a slow SSH link can split the
    // echoed PS1 command across two reads. The suppressor must retain
    // the trailing partial match from chunk 1 and strip the full
    // pattern once chunk 2 arrives, instead of leaking the first
    // fragment.
    let pattern = build_ps1_marker_command(
        &make_simple_info("10.10.17.243"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        false,
        true,
        true,
        true,
    );
    let mut sup = Ps1EchoSuppressor {
        pattern: pattern.clone(),
        remaining: 1,
        started: std::time::Instant::now(),
        pending: Vec::new(),
        pending_printf_erase: None,
    };
    let split_at = pattern.len() / 2;
    let chunk1 = &pattern[..split_at];
    let chunk2 = &pattern[split_at..];

    let stripped1 = strip_ps1_echo(chunk1, &mut sup);
    assert_eq!(
        sup.remaining, 1,
        "should not consume on partial match — waiting for more bytes"
    );
    // chunk1 is entirely a prefix of the pattern, so nothing is emitted.
    assert!(
        stripped1.is_empty(),
        "partial trailing suffix should be buffered, not emitted: {:?}",
        stripped1
    );
    assert_eq!(sup.pending, chunk1, "pending should hold chunk1 bytes");

    let mut chunk2_data = chunk2.to_vec();
    chunk2_data.extend_from_slice(b"\x1b[A\x1b[J[ssh:10.10.17.243] [root@v25 ~]# ");
    let stripped2 = strip_ps1_echo(&chunk2_data, &mut sup);
    assert_eq!(sup.remaining, 0, "should consume the full match on chunk2");
    let s = String::from_utf8_lossy(&stripped2);
    assert!(!s.contains("PS1="), "PS1= leaked: {}", s);
    assert!(
        s.contains('\x1b'),
        "escape bytes should be present: {:?}",
        s
    );
    assert!(s.contains("[root@v25 ~]#"), "prompt dropped: {}", s);
}

#[test]
fn test_build_ps1_echo_suppressor_constructor() {
    let info = make_simple_info("10.10.17.243");
    let snap = make_minimal_snapshot();
    let sup = build_ps1_echo_suppressor(&info, &snap, DangerLevel::None, false, true, true, true);
    assert_eq!(sup.remaining, 2);
    assert!(
        sup.pattern.starts_with(b" PS1='"),
        "pattern: {:?}",
        sup.pattern
    );
    assert!(sup.pattern.ends_with(b"\r"), "pattern must end with CR");
}

#[test]
fn test_build_ps1_marker_command_enabled_contains_git_function() {
    let info = make_simple_info("v25");
    let snap = make_minimal_snapshot();
    let cmd = build_ps1_marker_command(&info, &snap, DangerLevel::None, true, true, true, true);
    let s = String::from_utf8_lossy(&cmd);

    // Must define the context hook function.
    assert!(
        s.contains("__aish_ctx_hook()"),
        "missing function definition"
    );
    assert!(
        s.contains("git symbolic-ref --short HEAD"),
        "missing git invocation"
    );

    // Must wrap PROMPT_COMMAND (preserving any user-existing one).
    assert!(
        s.contains("__aish_orig_pc"),
        "missing PROMPT_COMMAND preservation"
    );
    assert!(
        s.contains("PROMPT_COMMAND=__aish_ctx_hook"),
        "missing PROMPT_COMMAND assignment"
    );

    // Must reference the variable in PS1 prefix.
    assert!(
        s.contains("${__aish_ctx_live}"),
        "missing variable reference in PS1"
    );

    // Must still contain the host marker.
    assert!(s.contains("[ssh:v25"), "missing host marker");

    // Must still end with the echo-suppression printf + CR.
    assert!(cmd.ends_with(b"\r"), "must end with CR");
    assert!(
        s.contains("printf '\\33[A\\33[J'"),
        "missing echo-erase printf"
    );

    // Hostile host name with single quote must NOT break out of quoting.
    let evil_info = make_simple_info("a'b");
    let evil =
        build_ps1_marker_command(&evil_info, &snap, DangerLevel::None, true, true, true, true);
    let es = String::from_utf8_lossy(&evil);
    // The single quote must be escaped via the standard '\'\\'' pattern.
    assert!(es.contains("'\\''"), "single quote in host must be escaped");
}

#[test]
fn test_build_ps1_marker_command_enabled_path_is_longer_than_disabled() {
    let info = make_simple_info("v25");
    let snap = make_minimal_snapshot();
    let off = build_ps1_marker_command(&info, &snap, DangerLevel::None, false, true, true, true);
    let on = build_ps1_marker_command(&info, &snap, DangerLevel::None, true, true, true, true);
    assert!(
        on.len() > off.len() + 100,
        "git-aware command must be substantially longer"
    );
}

#[test]
fn test_build_ps1_echo_suppressor_git_aware_pattern_matches() {
    let sup = build_ps1_echo_suppressor(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );
    let cmd = build_ps1_marker_command(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );
    assert_eq!(
        sup.pattern, cmd,
        "suppressor pattern must match the injected command byte-for-byte"
    );
    assert_eq!(
        sup.remaining, 2,
        "must expect 2 echoes (local PTY + remote bash)"
    );
}

#[test]
fn test_ps1_echo_suppressor_git_aware_split_across_chunks() {
    // The git-aware injection is ~410 bytes; under nested SSH the PTY
    // frequently splits the bash echo of that injection across reads.
    // The anchor strategy must buffer the partial echo and strip the
    // full pattern once the second half arrives, instead of leaking the
    // first fragment (regression observed on aish → ssh → ssh chains).
    let mut sup = build_ps1_echo_suppressor(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );
    let cmd = build_ps1_marker_command(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );

    // Land the split inside the start anchor: chunk1 ends with the
    // partial prefix ` __aish_ctx_hoo`, chunk2 starts with `k()...`.
    // Pending must bridge the gap so the full anchor is seen on chunk2.
    let anchor = b" __aish_ctx_hook()";
    let anchor_pos = cmd.windows(anchor.len()).position(|w| w == anchor).unwrap();
    let kept_prefix = b" __aish_ctx_hoo"; // 15 bytes — a true prefix of the anchor
    let split = anchor_pos + kept_prefix.len();
    let chunk1 = cmd[..split].to_vec();
    let chunk2 = cmd[split..].to_vec();

    let out1 = strip_ps1_echo(&chunk1, &mut sup);
    assert_eq!(sup.remaining, 2, "suppressor must stay armed while waiting");
    assert_eq!(
        sup.pending, *kept_prefix,
        "pending must hold the partial anchor"
    );
    // Bytes before the held-back prefix pass through unchanged.
    assert_eq!(
        out1,
        cmd[..anchor_pos],
        "prefix before partial anchor must pass through"
    );

    // chunk2 finishes the echo and adds the bash trailing bytes.
    let mut chunk2_data = chunk2;
    chunk2_data.extend_from_slice(b"\r\n\x1b[A\x1b[J");
    let out2 = strip_ps1_echo(&chunk2_data, &mut sup);
    // `remaining` decrements per stripped echo; the suppressor is built
    // expecting 2 echoes (local PTY + remote bash), so one strip leaves
    // it armed for the second.
    assert_eq!(
        sup.remaining, 1,
        "suppressor decrements per echo, not consumed"
    );
    let s = String::from_utf8_lossy(&out2);
    assert!(!s.contains("__aish_ctx_hook"), "echo body leaked: {}", s);
    assert!(
        !s.contains("PROMPT_COMMAND"),
        "PROMPT_COMMAND leaked: {}",
        s
    );
    assert!(
        s.contains('\x1b'),
        "erase sequence should be present: {:?}",
        s
    );
}

#[test]
fn test_ps1_echo_suppressor_git_aware_strips_both_echoes() {
    // build_ps1_echo_suppressor arms remaining = 2 because the injected
    // command can be echoed twice: once by the local PTY (ECHO termios
    // on the aish-owned pty), once by the remote bash readline. Both
    // echoes carry the same bytes and must be stripped, otherwise the
    // user sees a literal `__aish_ctx_hook()...` line on screen.
    let mut sup = build_ps1_echo_suppressor(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );
    let cmd = build_ps1_marker_command(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );

    // Simulate local PTY echo: command bytes + bash trailing sequence.
    let mut echo1 = cmd.clone();
    echo1.extend_from_slice(b"\r\n\x1b[A\x1b[J");
    // Simulate remote bash echo: same shape, possibly separated in time.
    let mut echo2 = cmd.clone();
    echo2.extend_from_slice(b"\r\n\x1b[A\x1b[J");

    let out1 = strip_ps1_echo(&echo1, &mut sup);
    assert_eq!(sup.remaining, 1, "first echo decrements remaining to 1");
    let s1 = String::from_utf8_lossy(&out1);
    assert!(!s1.contains("__aish_ctx_hook"), "echo1 body leaked: {}", s1);

    let out2 = strip_ps1_echo(&echo2, &mut sup);
    assert_eq!(sup.remaining, 0, "second echo decrements remaining to 0");
    let s2 = String::from_utf8_lossy(&out2);
    assert!(!s2.contains("__aish_ctx_hook"), "echo2 body leaked: {}", s2);
}

#[test]
fn test_ps1_echo_suppressor_git_aware_strips_both_echoes_one_chunk() {
    // Both echoes can land in the same PTY read. The strip loop must
    // consume them in a single call rather than stopping after the first.
    let mut sup = build_ps1_echo_suppressor(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );
    let cmd = build_ps1_marker_command(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );

    let mut both = Vec::with_capacity(cmd.len() * 2 + 16);
    both.extend_from_slice(&cmd);
    both.extend_from_slice(b"\r\n\x1b[A\x1b[J");
    both.extend_from_slice(&cmd);
    both.extend_from_slice(b"\r\n\x1b[A\x1b[J");

    let out = strip_ps1_echo(&both, &mut sup);
    assert_eq!(sup.remaining, 0, "both echoes must be consumed");
    let s = String::from_utf8_lossy(&out);
    assert!(
        !s.contains("__aish_ctx_hook"),
        "echo body leaked in combined chunk: {}",
        s
    );
    assert!(
        !s.contains("PROMPT_COMMAND"),
        "PROMPT_COMMAND leaked in combined chunk: {}",
        s
    );
}

#[test]
fn test_ps1_echo_suppressor_git_aware_printf_erase_split_across_chunks() {
    // Regression: when the bash echo's terminating \r\n arrives in one
    // PTY read but the printf escape sequence (\x1b[A\x1b[J) arrives in
    // the next, the suppressor must NOT commit the strip on the first
    // chunk. Committing decrements `remaining` and lets the unanchored
    // PRINTF_ERASE leak through in the next chunk — those bytes move the
    // user's cursor up one line and erase to end of screen, producing
    // wrong cursor position and "swallowed" keystrokes after SSH login.
    let mut sup = build_ps1_echo_suppressor(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );
    let cmd = build_ps1_marker_command(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );

    // Chunk 1: full echo + trailing CRLF, but NO printf erase yet.
    let mut chunk1 = cmd.clone();
    chunk1.extend_from_slice(b"\r\n");
    // Chunk 2: PRINTF_ERASE arrives, followed by the new prompt.
    let mut chunk2 = b"\x1b[A\x1b[J".to_vec();
    chunk2.extend_from_slice(b"[ssh:v25] [root@host ~]# ");

    let out1 = strip_ps1_echo(&chunk1, &mut sup);
    assert!(
        sup.remaining >= 1,
        "suppressor must stay armed (still expecting PRINTF_ERASE): out1={:?}, remaining={}",
        String::from_utf8_lossy(&out1),
        sup.remaining,
    );

    let out2 = strip_ps1_echo(&chunk2, &mut sup);
    let s = String::from_utf8_lossy(&out2);
    assert!(
        !s.contains("\x1b[A\x1b[J"),
        "PRINTF_ERASE must be stripped from chunk 2, got {:?}",
        s,
    );
}

#[test]
fn test_ps1_echo_suppressor_git_aware_printf_erase_partial_prefix_split() {
    // Edge case for the PRINTF_ERASE split fix: chunk 1 ends with a
    // partial prefix of PRINTF_ERASE (e.g. `\x1b[A` — the first 3 of 6
    // bytes). Pending must bridge the partial prefix so chunk 2 can
    // either complete PRINTF_ERASE (strip it) or refute it (emit it).
    let mut sup = build_ps1_echo_suppressor(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );
    let cmd = build_ps1_marker_command(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );

    // Chunk 1: echo + CRLF + first 3 bytes of PRINTF_ERASE.
    let mut chunk1 = cmd.clone();
    chunk1.extend_from_slice(b"\r\n\x1b[A");
    // Chunk 2: last 3 bytes of PRINTF_ERASE + new prompt.
    let mut chunk2 = b"\x1b[J".to_vec();
    chunk2.extend_from_slice(b"[ssh:v25] [root@host ~]# ");

    let out1 = strip_ps1_echo(&chunk1, &mut sup);
    let s1 = String::from_utf8_lossy(&out1);
    assert!(
        !s1.contains("\x1b[A"),
        "partial PRINTF_ERASE prefix must not leak via chunk 1: {:?}",
        s1,
    );

    let out2 = strip_ps1_echo(&chunk2, &mut sup);
    let s2 = String::from_utf8_lossy(&out2);
    assert!(
        !s2.contains("\x1b[A\x1b[J"),
        "PRINTF_ERASE must be stripped once completed in chunk 2: {:?}",
        s2,
    );
}

#[test]
fn test_ps1_echo_suppressor_git_aware_printf_erase_three_way_split() {
    // Stress the pending_printf_erase re-buffer logic: chunk 1 ends with
    // a strict prefix of PRINTF_ERASE, chunk 2 *also* ends with a strict
    // prefix (extending what chunk 1 started), and only chunk 3 completes
    // the sequence. The suppressor must keep re-buffering until it can
    // confirm or refute — without this, an intermediate chunk would
    // either leak bytes or decrement `remaining` at the wrong time.
    let mut sup = build_ps1_echo_suppressor(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );
    let cmd = build_ps1_marker_command(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );

    // Chunk 1: echo + CRLF + byte 1 of PRINTF_ERASE (\x1b).
    let mut chunk1 = cmd.clone();
    chunk1.extend_from_slice(b"\r\n\x1b");
    // Chunk 2: bytes 2-3 of PRINTF_ERASE ([A) — still a strict prefix.
    let chunk2 = b"[A".to_vec();
    // Chunk 3: bytes 4-6 of PRINTF_ERASE (\x1b[J) + new prompt.
    let mut chunk3 = b"\x1b[J".to_vec();
    chunk3.extend_from_slice(b"[ssh:v25] [root@host ~]# ");

    let out1 = strip_ps1_echo(&chunk1, &mut sup);
    assert!(
        sup.remaining >= 1,
        "after chunk 1 suppressor must stay armed: remaining={}, out={:?}",
        sup.remaining,
        String::from_utf8_lossy(&out1),
    );

    let out2 = strip_ps1_echo(&chunk2, &mut sup);
    assert!(
        sup.remaining >= 1,
        "after chunk 2 (still partial prefix) suppressor must stay armed: remaining={}, out={:?}",
        sup.remaining,
        String::from_utf8_lossy(&out2),
    );

    let out3 = strip_ps1_echo(&chunk3, &mut sup);
    let s3 = String::from_utf8_lossy(&out3);
    assert!(
        !s3.contains("\x1b[A\x1b[J"),
        "PRINTF_ERASE must be stripped once completed in chunk 3: {:?}",
        s3,
    );
}

#[test]
fn test_ps1_echo_suppressor_git_aware_printf_erase_prefix_then_refute() {
    // When chunk 1 ends with a strict prefix of PRINTF_ERASE but chunk 2
    // arrives with bytes that DON'T extend PRINTF_ERASE, the suppressor
    // must emit the buffered prefix verbatim (it's real output, not the
    // escape sequence) and decrement `remaining` exactly once for the
    // echo that was already stripped in chunk 1.
    let mut sup = build_ps1_echo_suppressor(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );
    let cmd = build_ps1_marker_command(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );

    // Chunk 1: echo + CRLF + first 3 bytes of PRINTF_ERASE (\x1b[A).
    let mut chunk1 = cmd.clone();
    chunk1.extend_from_slice(b"\r\n\x1b[A");
    // Chunk 2: NOT the rest of PRINTF_ERASE — starts with 'X' which
    // refutes the match. Followed by real prompt output.
    let mut chunk2 = b"Xreal output\n".to_vec();
    chunk2.extend_from_slice(b"[ssh:v25] [root@host ~]# ");

    let out1 = strip_ps1_echo(&chunk1, &mut sup);
    let s1 = String::from_utf8_lossy(&out1);
    assert!(
        !s1.contains("\x1b[A"),
        "partial PRINTF_ERASE prefix must not leak via chunk 1: {:?}",
        s1,
    );

    let remaining_after_1 = sup.remaining;

    let out2 = strip_ps1_echo(&chunk2, &mut sup);
    let s2 = String::from_utf8_lossy(&out2);

    // The buffered `\x1b[A` (3 bytes) must be emitted as real output
    // because the refute proves it wasn't a PRINTF_ERASE sequence.
    assert!(
        s2.contains("\x1b[A"),
        "refuted prefix bytes must be emitted as real output: {:?}",
        s2,
    );
    assert!(
        s2.contains("Xreal output"),
        "bytes after the refuted prefix must pass through: {:?}",
        s2,
    );
    // Exactly one decrement for the echo stripped in chunk 1.
    assert_eq!(
        sup.remaining,
        remaining_after_1.saturating_sub(1),
        "remaining must decrement exactly once across the refute path",
    );
}

#[test]
fn test_ps1_echo_suppressor_git_aware_pending_limit() {
    // If pending grows past PENDING_LIMIT without resolving, the
    // suppressor must give up and flush — otherwise a stray anchor
    // fragment could swallow an unbounded amount of real output.
    let mut sup = build_ps1_echo_suppressor(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );
    sup.pending.clear();

    // Feed a 2 KiB chunk that contains the anchor but no \n: pending
    // grows until it exceeds PENDING_LIMIT, then flushes.
    let mut chunk = b" __aish_ctx_hook() xyz".to_vec();
    chunk.resize(2048, b'x');

    let out = strip_ps1_echo(&chunk, &mut sup);
    assert_eq!(sup.remaining, 0, "suppressor must give up past limit");
    assert_eq!(out.len(), 2048, "all bytes flushed when giving up");
}

#[test]
fn test_strip_ps1_echo_handles_terminal_wrap_cr() {
    // Regression: bash readline inserts bare \r (no \n) at terminal
    // width boundaries when echoing a long command. The strip must
    // tolerate these wrap artifacts.
    let mut sup = build_ps1_echo_suppressor(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );
    let cmd = build_ps1_marker_command(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );

    // Simulate 80-col wrap: insert a standalone \r every 80 bytes.
    let mut wrapped = Vec::with_capacity(cmd.len() + cmd.len() / 80);
    for (i, &b) in cmd.iter().enumerate() {
        wrapped.push(b);
        if (i + 1) % 80 == 0 && i + 1 < cmd.len() {
            wrapped.push(b'\r');
        }
    }
    // Append the bytes bash emits after the command: \n then printf output.
    wrapped.extend_from_slice(b"\n\x1b[A\x1b[J");

    let stripped = strip_ps1_echo(&wrapped, &mut sup);
    let stripped_str = String::from_utf8_lossy(&stripped);

    assert!(
        !stripped_str.contains("__aish_ctx_hook"),
        "command bytes leaked through strip: {:?}",
        stripped_str
    );
    assert!(
        !stripped_str.contains("PROMPT_COMMAND"),
        "PROMPT_COMMAND text leaked through strip: {:?}",
        stripped_str
    );
    assert!(
        sup.remaining < 2,
        "suppressor did not match the wrapped echo"
    );
}

#[test]
fn test_strip_ps1_echo_handles_terminal_wrap_with_spaces() {
    // Real-world regression observed in production: bash readline on
    // 119-col terminals inserts not just \r but also SPACE bytes at
    // wrap boundaries when echoing the 410-byte git-aware injection.
    // Byte-exact pattern matching breaks because the wrap spaces are
    // indistinguishable from legitimate spaces in the command. The
    // anchor-based strip path must tolerate them.
    let mut sup = build_ps1_echo_suppressor(
        &make_simple_info("10.10.17.130"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );

    // Real echo captured from a live ssh session: the full injected
    // command but with extra spaces inserted at wrap boundaries.
    // Constructed to mirror what bash readline actually produces.
    let cmd = build_ps1_marker_command(
        &make_simple_info("10.10.17.130"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );
    let mut echo = Vec::with_capacity(cmd.len() + 16);
    // Insert a space every ~80 bytes (simulating wrap).
    for (i, &b) in cmd.iter().enumerate() {
        echo.push(b);
        if (i + 1) % 80 == 0 && i + 1 < cmd.len() {
            echo.push(b' ');
        }
    }
    // Trailing bytes: \r\n + printf output.
    echo.extend_from_slice(b"\r\n\x1b[A\x1b[J");

    let stripped = strip_ps1_echo(&echo, &mut sup);
    let stripped_str = String::from_utf8_lossy(&stripped);

    assert!(
        !stripped_str.contains("__aish_ctx_hook"),
        "command bytes leaked through anchor strip: {:?}",
        stripped_str
    );
    assert!(
        !stripped_str.contains("PROMPT_COMMAND"),
        "PROMPT_COMMAND leaked through anchor strip: {:?}",
        stripped_str
    );
    assert!(sup.remaining < 2, "anchor strip did not consume the echo");
}

#[test]
fn test_strip_ps1_echo_preserves_crlf_pairs() {
    // Sanity: \r\n pairs (normal line terminators) must NOT be stripped.
    let mut sup = build_ps1_echo_suppressor(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        false,
        true,
        true,
        true,
    );
    let cmd = build_ps1_marker_command(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        false,
        true,
        true,
        true,
    );

    // Trailing bytes after echo: \r\n + escape sequence (real-world shape).
    let mut data = cmd.clone();
    data.extend_from_slice(b"\r\n\x1b[A\x1b[J");

    let stripped = strip_ps1_echo(&data, &mut sup);
    // The command itself stripped, but \r\n + escapes preserved.
    let s = String::from_utf8_lossy(&stripped);
    assert!(
        s.contains("\r\n"),
        "CRLF pair must be preserved, got: {:?}",
        s
    );
    assert!(
        s.contains("\x1b[J"),
        "escape sequence must be preserved, got: {:?}",
        s
    );
}

#[test]
fn test_stripped_last_line_basic_bash_prompt() {
    let data = b"some output\r\n[root@host ~]# ";
    let last = stripped_last_line(data).expect("should find last line");
    assert_eq!(last, b"[root@host ~]# ");
}

#[test]
fn test_stripped_last_line_strips_ansi() {
    let data = b"\x1b[32muser@host\x1b[0m:~$ ";
    let last = stripped_last_line(data).expect("should find last line");
    assert_eq!(last, b"user@host:~$ ");
}

#[test]
fn test_stripped_last_line_zsh_percent_prompt() {
    let data = b"output\nhost% ";
    let last = stripped_last_line(data).expect("should find last line");
    assert_eq!(last, b"host% ");
}

#[test]
fn test_stripped_last_line_empty_returns_none() {
    assert!(stripped_last_line(b"").is_none());
    assert!(
        stripped_last_line(b"abc\n").is_none(),
        "trailing newline → empty last line"
    );
}

/// Regression: after the first echo is stripped, the suppressor stays
/// armed waiting for a second echo that may never come (readline-mode
/// bash produces only one echo). While armed, `strip_ps1_echo_anchor`
/// must NOT swallow the user's subsequent input — but the original
/// pending-buffer logic held back any byte that happened to be a prefix
/// of the start anchor (` __aish_ctx_hook()` starts with a space),
/// making the spacebar appear dead until the next keypress arrived.
#[test]
fn test_ps1_echo_suppressor_does_not_buffer_user_space_after_first_strip() {
    let mut sup = build_ps1_echo_suppressor(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );
    let cmd = build_ps1_marker_command(
        &make_simple_info("v25"),
        &make_minimal_snapshot(),
        DangerLevel::None,
        true,
        true,
        true,
        true,
    );

    // Simulate the single real echo (readline display) followed by the
    // trailing cursor-up erase — this is what a remote bash in readline
    // mode actually emits after the aish injection.
    let mut echo = cmd.clone();
    echo.extend_from_slice(b"\r\n\x1b[A\x1b[J");
    let out = strip_ps1_echo(&echo, &mut sup);
    assert_eq!(
        sup.remaining, 1,
        "first echo strips, second is still pending"
    );
    let s = String::from_utf8_lossy(&out);
    assert!(!s.contains("__aish_ctx_hook"), "echo body leaked: {}", s);

    // User presses SPACE. Before the fix this byte was held in
    // `sup.pending` because `' '` is a prefix of ` __aish_ctx_hook()`,
    // so the spacebar looked dead. It must pass through immediately.
    let out_space = strip_ps1_echo(b" ", &mut sup);
    assert_eq!(out_space, b" ", "user space keystroke must pass through");
}
