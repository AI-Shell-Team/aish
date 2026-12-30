use super::*;

#[test]
fn test_danger_level_max() {
    assert!(matches!(
        DangerLevel::None.max(DangerLevel::None),
        DangerLevel::None
    ));
    assert!(matches!(
        DangerLevel::Danger.max(DangerLevel::None),
        DangerLevel::Danger
    ));
    assert!(matches!(
        DangerLevel::None.max(DangerLevel::Danger),
        DangerLevel::Danger
    ));
    assert!(matches!(
        DangerLevel::Danger.max(DangerLevel::Danger),
        DangerLevel::Danger
    ));
}

#[test]
fn test_parse_ssh_command_simple_host() {
    let info = parse_ssh_command("ssh host").expect("ssh host should parse");
    assert_eq!(info.host, "host");
    assert_eq!(info.user, None);
    assert!(info.jump_chain.is_empty());
    assert_eq!(info.dest_raw, "host");
}

#[test]
fn test_parse_ssh_command_user_at_host() {
    let info = parse_ssh_command("ssh root@10.10.17.130").unwrap();
    assert_eq!(info.user.as_deref(), Some("root"));
    assert_eq!(info.host, "10.10.17.130");
    assert_eq!(info.dest_raw, "root@10.10.17.130");
}

#[test]
fn test_parse_ssh_command_preserves_jump_chain() {
    let info = parse_ssh_command("ssh -J bastion root@host").unwrap();
    assert_eq!(info.user.as_deref(), Some("root"));
    assert_eq!(info.host, "host");
    assert_eq!(info.jump_chain, vec!["bastion".to_string()]);
}

#[test]
fn test_parse_ssh_command_multiple_jumps() {
    let info = parse_ssh_command("ssh -J j1,j2 user@host").unwrap();
    assert_eq!(info.jump_chain, vec!["j1".to_string(), "j2".to_string()]);
}

#[test]
fn test_parse_ssh_command_combined_options() {
    let info = parse_ssh_command("ssh -J b -p 2222 root@host").unwrap();
    assert_eq!(info.user.as_deref(), Some("root"));
    assert_eq!(info.jump_chain, vec!["b".to_string()]);
}

#[test]
fn test_parse_ssh_command_equals_form_option() {
    let info = parse_ssh_command("ssh -oFoo=bar user@host").unwrap();
    assert_eq!(info.user.as_deref(), Some("user"));
}

#[test]
fn test_parse_ssh_command_rejects_non_session() {
    assert!(parse_ssh_command("vim file").is_none());
    assert!(parse_ssh_command("ls -la").is_none());
}

#[test]
fn test_parse_ssh_command_rejects_scp() {
    // scp is NOT in the session command allowlist.
    assert!(parse_ssh_command("scp user@host:src dst").is_none());
}

#[test]
fn test_inject_ssh_connect_timeout_simple_host() {
    let out = inject_ssh_connect_timeout("ssh host", 5);
    assert_eq!(out, "ssh -o ConnectTimeout=5 host");
}

#[test]
fn test_inject_ssh_connect_timeout_with_options() {
    let out = inject_ssh_connect_timeout("ssh -l root 10.10.17.242", 5);
    assert_eq!(out, "ssh -o ConnectTimeout=5 -l root 10.10.17.242");
}

#[test]
fn test_inject_ssh_connect_timeout_preserves_existing() {
    // User already specified ConnectTimeout — must not double-inject.
    let inp = "ssh -o ConnectTimeout=10 host";
    let out = inject_ssh_connect_timeout(inp, 5);
    assert_eq!(out, inp);
}

#[test]
fn test_inject_ssh_connect_timeout_preserves_user_at_host() {
    let out = inject_ssh_connect_timeout("ssh root@host", 8);
    assert_eq!(out, "ssh -o ConnectTimeout=8 root@host");
}

#[test]
fn test_inject_ssh_connect_timeout_non_ssh_unchanged() {
    // Non-ssh commands must not be touched.
    for cmd in ["ls -la", "scp file host:/tmp", "echo ssh host", "vim file"] {
        assert_eq!(inject_ssh_connect_timeout(cmd, 5), cmd);
    }
}

#[test]
fn test_inject_ssh_connect_timeout_preserves_leading_ws() {
    // Leading whitespace (common when commands are re-injected into the
    // PTY after readline rendering) must be preserved.
    let out = inject_ssh_connect_timeout("  ssh host", 5);
    assert_eq!(out, "  ssh -o ConnectTimeout=5 host");
}

#[test]
fn test_inject_ssh_connect_timeout_with_full_path() {
    // /usr/bin/ssh should also be detected.
    let out = inject_ssh_connect_timeout("/usr/bin/ssh host", 5);
    assert_eq!(out, "/usr/bin/ssh -o ConnectTimeout=5 host");
}

#[test]
fn test_inject_ssh_connect_timeout_empty_line() {
    assert_eq!(inject_ssh_connect_timeout("", 5), "");
    assert_eq!(inject_ssh_connect_timeout("   \n", 5), "   \n");
}

#[test]
fn test_ssh_command_info_display_jumps() {
    let no_jumps = SshCommandInfo {
        user: None,
        host: "h".into(),
        jump_chain: vec![],
        dest_raw: "h".into(),
    };
    assert_eq!(no_jumps.display_jumps(), "");

    let with_jumps = SshCommandInfo {
        user: None,
        host: "h".into(),
        jump_chain: vec!["j1".into(), "j2".into()],
        dest_raw: "h".into(),
    };
    assert_eq!(with_jumps.display_jumps(), " ⤴ j1,j2");
}

#[test]
fn test_ssh_command_info_danger_static_root_user() {
    let info = SshCommandInfo {
        user: Some("root".into()),
        host: "anyhost".into(),
        jump_chain: vec![],
        dest_raw: "root@anyhost".into(),
    };
    assert!(matches!(info.danger_static(&[]), DangerLevel::Danger));
}

#[test]
fn test_ssh_command_info_danger_static_prod_hostname() {
    let info = SshCommandInfo {
        user: None,
        host: "prod-web-03".into(),
        jump_chain: vec![],
        dest_raw: "prod-web-03".into(),
    };
    let patterns = vec!["^prod-".to_string()];
    let compiled = aish_config::compile_remote_danger_patterns(&patterns);
    assert!(matches!(info.danger_static(&compiled), DangerLevel::Danger));
}

#[test]
fn test_ssh_command_info_danger_static_dev_box() {
    let info = SshCommandInfo {
        user: None,
        host: "dev-box".into(),
        jump_chain: vec![],
        dest_raw: "dev-box".into(),
    };
    let patterns = vec!["^prod-".to_string()];
    let compiled = aish_config::compile_remote_danger_patterns(&patterns);
    assert!(matches!(info.danger_static(&compiled), DangerLevel::None));
}

#[test]
fn test_parse_probe_output_complete() {
    let raw = "@@aish_ctx_start@@\n1000\ndocker\nprod-cluster\n@@aish_ctx_end@@\n";
    let snap = parse_probe_output(raw).expect("complete probe must parse");
    assert_eq!(snap.container.as_deref(), Some("docker"));
    assert!(matches!(snap.shell_type, ShellKind::Bash));
    assert_eq!(snap.kube_context.as_deref(), Some("prod-cluster"));
    assert!(
        snap.is_kube_prod,
        "prod-cluster must be flagged is_kube_prod via prod/prd/production substring"
    );
}

#[test]
fn test_parse_probe_output_kube_missing() {
    let raw = "@@aish_ctx_start@@\n1000\ndocker\n\n@@aish_ctx_end@@\n";
    let snap = parse_probe_output(raw).unwrap();
    assert_eq!(snap.kube_context, None);
}

#[test]
fn test_parse_probe_output_flags_prod_kube_context() {
    let raw = "@@aish_ctx_start@@\n1000\ndocker\nprod-cluster\n@@aish_ctx_end@@\n";
    let snap = parse_probe_output(raw).expect("must parse");
    assert!(
        snap.is_kube_prod,
        "prod-cluster must be flagged is_kube_prod"
    );
    assert!(matches!(snap.kube_danger(), DangerLevel::Danger));
}

#[test]
fn test_parse_probe_output_does_not_flag_benign_kube_context() {
    let raw = "@@aish_ctx_start@@\n1000\ndocker\nminikube\n@@aish_ctx_end@@\n";
    let snap = parse_probe_output(raw).unwrap();
    assert!(!snap.is_kube_prod, "minikube must not be flagged");
}

#[test]
fn test_parse_probe_output_kube_prefix_match_excludes_false_positives() {
    // Regression: `starts_with`-only matching must NOT flag contexts
    // that merely contain a `prod`/`prd`/`production` token somewhere
    // in the middle — those usually denote preprod/staging environments.
    let benign_contexts = [
        "preprod-green",
        "staging-prd-blue",
        "qa-production-mirror",
        "eu-west-1-preprod",
        "my-prod-cluster-test",
    ];
    for ctx in &benign_contexts {
        let raw = format!(
            "@@aish_ctx_start@@\n1000\ndocker\n{}\n@@aish_ctx_end@@\n",
            ctx
        );
        let snap = parse_probe_output(&raw).expect("must parse");
        assert!(
            !snap.is_kube_prod,
            "context {:?} must NOT be flagged danger (would false-positive on preprod/staging)",
            ctx
        );
    }
}

#[test]
fn test_parse_probe_output_kube_prefix_match_catches_true_prod() {
    // True prod contexts must still be flagged.
    let prod_contexts = ["prod-cluster", "prd-blue", "production-west", "prod", "prd"];
    for ctx in &prod_contexts {
        let raw = format!(
            "@@aish_ctx_start@@\n1000\ndocker\n{}\n@@aish_ctx_end@@\n",
            ctx
        );
        let snap = parse_probe_output(&raw).expect("must parse");
        assert!(
            snap.is_kube_prod,
            "context {:?} must be flagged danger",
            ctx
        );
    }
}

#[test]
fn test_parse_probe_output_container_missing() {
    let raw = "@@aish_ctx_start@@\n1000\n\nprod-cluster\n@@aish_ctx_end@@\n";
    let snap = parse_probe_output(raw).unwrap();
    assert_eq!(snap.container, None);
    assert_eq!(snap.kube_context.as_deref(), Some("prod-cluster"));
}

#[test]
fn test_parse_probe_output_echo_leak_with_cr() {
    // PTY OPOST turns \n into \r\n. Parser must tolerate trailing \r.
    let raw = "@@aish_ctx_start@@\r\n1000\r\ndocker\r\nprod\r\n@@aish_ctx_end@@\r\n";
    let snap = parse_probe_output(raw).unwrap();
    assert_eq!(snap.container.as_deref(), Some("docker"));
}

#[test]
fn test_parse_probe_output_skips_echo_to_pick_last_start_marker() {
    // On a real PTY with ECHO on, bash echoes the typed probe command
    // (which contains the markers as literal text) BEFORE executing it.
    // The parser MUST skip the echo and parse the real marker body —
    // i.e. use `rfind` for the start marker (last occurrence wins).
    // Pure-function replacement for the old PTY-based
    // `test_probe_remote_command_parses_with_echo_enabled` which was
    // racy: line-discipline echo ordering vs the test's slave-side
    // writes was nondeterministic, flipping rfind's choice under load.
    let raw = " echo @@aish_ctx_start@@; id -u 2>/dev/null; echo @@aish_ctx_end@@\r\
                   @@aish_ctx_start@@\r\n\
                   1000\r\n\
                   docker\r\n\
                   prod-cluster\r\n\
                   @@aish_ctx_end@@\r\n";
    let snap = parse_probe_output(raw).expect("must skip echo and parse real body");
    assert_eq!(snap.container.as_deref(), Some("docker"));
    assert_eq!(snap.kube_context.as_deref(), Some("prod-cluster"));
    assert!(snap.is_kube_prod);
}

#[test]
fn test_parse_probe_output_no_markers() {
    assert!(parse_probe_output("just some output\n").is_none());
}

#[test]
fn test_parse_probe_output_partial_missing_end() {
    let raw = "@@aish_ctx_start@@\n1000\n";
    assert!(parse_probe_output(raw).is_none());
}

#[test]
fn test_remote_context_snapshot_minimal() {
    let snap = RemoteContextSnapshot::minimal(ShellKind::Bash);
    assert!(matches!(snap.shell_type, ShellKind::Bash));
    assert_eq!(snap.container, None);
    assert_eq!(snap.kube_context, None);
    assert!(!snap.is_kube_prod);
}

#[test]
fn test_remote_context_snapshot_kube_danger() {
    let dangerous = RemoteContextSnapshot {
        container: None,
        shell_type: ShellKind::Bash,
        kube_context: Some("prod-cluster".into()),
        is_kube_prod: true,
    };
    assert!(matches!(dangerous.kube_danger(), DangerLevel::Danger));

    let benign = RemoteContextSnapshot {
        container: None,
        shell_type: ShellKind::Bash,
        kube_context: Some("minikube".into()),
        is_kube_prod: false,
    };
    assert!(matches!(benign.kube_danger(), DangerLevel::None));
}

/// Open a non-blocking pty pair for I/O tests. Slave ECHO disabled so
/// probe's own write doesn't get echoed back into the read buffer.
fn open_test_pty_pair_no_echo() -> (std::fs::File, std::fs::File) {
    use std::os::unix::io::FromRawFd;
    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());

    // Disable ECHO on slave so master writes don't echo back.
    // Also disable OPOST/ONLCR so slave-written "\r\n" reaches master
    // unchanged (otherwise ONLCR would translate "\n" to "\r\n" and
    // double the "\r", desynchronizing the marker line parser).
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(slave_fd, &mut tio) == 0 {
            tio.c_lflag &= !libc::ECHO;
            tio.c_oflag &= !libc::OPOST;
            libc::tcsetattr(slave_fd, libc::TCSANOW, &tio);
        }
        // Master non-blocking so probe drain loop polls rather than hangs.
        let flags = libc::fcntl(master_fd, libc::F_GETFL);
        libc::fcntl(master_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }

    let master = unsafe { std::fs::File::from_raw_fd(master_fd) };
    let slave = unsafe { std::fs::File::from_raw_fd(slave_fd) };
    (master, slave)
}

#[test]
fn test_probe_remote_command_parses_slave_output() {
    use std::os::unix::io::AsRawFd;
    let (master, slave) = open_test_pty_pair_no_echo();
    let slave_fd = slave.as_raw_fd();

    // Simulate remote bash emitting the marker body after probe sends its command.
    // (Probe writes its command first; slave picks it up via line discipline
    // but since no process reads slave, no actual exec happens. We just need
    // the marker bytes to appear at master read.)
    let output_bytes = concat!(
        "@@aish_ctx_start@@\r\n",
        "1000\r\n",
        "docker\r\n",
        "prod-cluster\r\n",
        "@@aish_ctx_end@@\r\n",
    )
    .as_bytes()
    .to_vec();
    let _writer = std::thread::spawn(move || {
        // Give probe time to write its command first.
        std::thread::sleep(std::time::Duration::from_millis(100));
        unsafe {
            libc::write(
                slave_fd,
                output_bytes.as_ptr() as *const libc::c_void,
                output_bytes.len(),
            );
        }
        // Hold slave open until probe drains.
        std::thread::sleep(std::time::Duration::from_secs(2));
    });

    let (snap_opt, _residual) = probe_remote_command(master.as_raw_fd());
    let snap = snap_opt.expect("probe must parse marker body");
    assert_eq!(snap.container.as_deref(), Some("docker"));
    assert_eq!(snap.kube_context.as_deref(), Some("prod-cluster"));
}

#[test]
fn test_probe_remote_command_returns_none_on_timeout() {
    use std::os::unix::io::AsRawFd;
    let (master, slave) = open_test_pty_pair_no_echo();
    // Slave silent — probe should hit 5s deadline and return None.
    // Hold slave open in a thread so master doesn't see EOF immediately.
    let _holder = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(6));
        drop(slave);
    });
    let start = std::time::Instant::now();
    let (result, _residual) = probe_remote_command(master.as_raw_fd());
    assert!(result.is_none(), "must return None when no markers arrive");
    // Allow slack for select() granularity.
    assert!(
        start.elapsed() < std::time::Duration::from_secs(7),
        "must respect 5s deadline (got {:?})",
        start.elapsed()
    );
}

/// Regression: bytes that arrive on the PTY AFTER the probe end marker
/// during the 5s window must be re-injected into the UI stream (next
/// prompt, async notifications). Bytes BEFORE the start marker — i.e.
/// the echoed probe command on a real PTY — must NOT be re-injected, or
/// the probe literal leaks to the user's terminal. This test seeds both
/// regions on the slave PTY and asserts only trailing bytes survive in
/// the residual.
#[test]
fn test_probe_remote_command_residual_preserves_noise_bytes() {
    use std::os::unix::io::AsRawFd;
    let (master, slave) = open_test_pty_pair_no_echo();
    let slave_fd = slave.as_raw_fd();

    // `pre_noise` simulates the echoed probe command reflected by bash
    // before execution. The literal must NOT appear in the residual.
    let pre_noise = b" echo @@aish_ctx_start@@; id -u; echo @@aish_ctx_end@@\r\n";
    let marker_body = concat!(
        "@@aish_ctx_start@@\r\n",
        "1000\r\n",
        "docker\r\n",
        "prod-cluster\r\n",
        "@@aish_ctx_end@@\r\n",
    )
    .as_bytes()
    .to_vec();
    let post_noise = b"async notification after markers\r\n";
    let pre = pre_noise.to_vec();
    let post = post_noise.to_vec();
    let _writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        unsafe {
            libc::write(slave_fd, pre.as_ptr() as *const libc::c_void, pre.len());
            libc::write(
                slave_fd,
                marker_body.as_ptr() as *const libc::c_void,
                marker_body.len(),
            );
            libc::write(slave_fd, post.as_ptr() as *const libc::c_void, post.len());
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    });

    let (snap_opt, residual) = probe_remote_command(master.as_raw_fd());
    assert!(snap_opt.is_some(), "probe must still parse marker body");

    let residual_str = String::from_utf8_lossy(&residual);
    // Trailing noise must survive.
    assert!(
        residual_str.contains("async notification after markers"),
        "post-marker noise must survive in residual; got {:?}",
        residual_str
    );
    // CRITICAL: the echoed probe command must NOT leak into residual.
    // If it does, the user sees `echo @@aish_ctx_start@@; id -u; ...`
    // printed to their terminal after the prompt.
    assert!(
        !residual_str.contains("id -u"),
        "echoed probe command must NOT leak into residual; got {:?}",
        residual_str
    );
    // Probe body itself must NOT leak into residual (it's consumed by the
    // parser). Spot-check the kube line which only appears inside markers.
    assert!(
        !residual_str.contains("prod-cluster"),
        "probe body must not be duplicated into residual; got {:?}",
        residual_str
    );
}

/// Pure unit test for the residual computation: no PTY, just string in.
/// Verifies the contract documented on `compute_probe_residual`:
///   - No markers -> empty (raw is dominated by echoed command, unsafe to return)
///   - Start only -> empty (probe failed, same reason)
///   - Full markers -> only trailing bytes survive (pre-bytes are the
///     echoed command and would leak the probe literal if returned).
#[test]
fn test_compute_probe_residual_pure() {
    // No markers at all -> empty: the raw buffer holds the echoed command
    // at most, and re-injecting it would leak the probe literal.
    let r = compute_probe_residual("echo @@aish_ctx_start@@; id -u\r\n");
    assert!(
        r.is_empty(),
        "no-marker input must return empty; got {:?}",
        r
    );

    // Start only -> empty: probe timed out, body never completed.
    let r = compute_probe_residual("noise\r\n@@aish_ctx_start@@\r\n1000");
    assert!(
        r.is_empty(),
        "start-only input must return empty; got {:?}",
        r
    );

    // Full markers -> only trailing bytes (POST), pre-bytes (PRE) dropped.
    let raw = "PRE\r\n@@aish_ctx_start@@\r\n1000\r\ndocker\r\nprod\r\n@@aish_ctx_end@@\r\nPOST\r\n";
    let r = compute_probe_residual(raw);
    let s = String::from_utf8_lossy(&r);
    assert!(
        !s.contains("PRE"),
        "pre-marker bytes (echoed command) must be dropped; got {:?}",
        s
    );
    assert!(
        s.contains("POST\r\n"),
        "trailing bytes must survive; got {:?}",
        s
    );
    assert!(
        !s.contains("Linux"),
        "body must not be duplicated; got {:?}",
        s
    );
}
