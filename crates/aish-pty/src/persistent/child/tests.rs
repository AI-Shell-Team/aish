use super::*;

#[test]
fn test_write_rcfile_temp_in_creates_unique_private_file() {
    use std::os::unix::fs::PermissionsExt;

    let base = std::env::temp_dir().join(format!("aish-rc-base-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&base).expect("create base");

    let path = write_rcfile_temp_in(&base).expect("write should succeed");
    assert_eq!(path.parent(), Some(base.as_path()));
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    assert!(
        name.starts_with(&format!("aish-rc-{}-", getuid())) && name.ends_with(".sh"),
        "unexpected rc path: {}",
        path.display()
    );
    assert!(path.exists());
    let mode = std::fs::metadata(&path)
        .expect("file meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    assert!(
        !base.join(format!("aish-rc-{}", getuid())).exists(),
        "should not create a per-user directory"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn test_write_rcfile_temp_in_ignores_legacy_shared_dir() {
    let base = std::env::temp_dir().join(format!("aish-rc-legacy-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&base).expect("create base");
    let legacy = base.join("aish-rc");
    std::fs::create_dir_all(&legacy).expect("create legacy dir");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o555))
        .expect("chmod legacy dir");

    let path = write_rcfile_temp_in(&base).expect("should not use legacy aish-rc dir");
    assert_eq!(path.parent(), Some(base.as_path()));
    assert!(!path.starts_with(&legacy));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn test_is_interactive_command() {
    assert!(is_interactive_command("vim file.txt"));
    assert!(is_interactive_command("ssh user@host"));
    assert!(is_interactive_command("htop"));
    assert!(!is_interactive_command("ls -la"));
    assert!(!is_interactive_command("echo hello"));
}

#[test]
fn test_is_session_command() {
    assert!(is_session_command("ssh user@host"));
    assert!(is_session_command("telnet example.com"));
    assert!(!is_session_command("vim file.txt"));
    assert!(!is_session_command("ls"));
}

#[test]
fn test_shell_quote_escape() {
    assert_eq!(shell_quote_escape("ls -la"), "'ls -la'");
    assert_eq!(shell_quote_escape("it's"), "'it'\\''s'");
}

#[test]
fn test_backend_pager_override_lines_are_syntax_independent() {
    let (prefix, suffix) = backend_pager_override();

    // Issue #541 contract: prefix and suffix are standalone lines. They
    // must never fuse with a user command ending in `&` or a heredoc
    // terminator. Case A: pager vars set beforehand.
    let script_a = format!(
        "export PAGER=mypager SYSTEMD_PAGER=mysys GIT_PAGER=mygit\n\
{prefix}\n\
echo \"DURING:$PAGER:$SYSTEMD_PAGER:$GIT_PAGER\"\n\
true &\n\
touch /tmp/aish-541-\x24\x24 && true 2>&1 &\n\
cat > /tmp/aish-541-hd <<'EOF'\nhello\nEOF\n\
{suffix}\n\
echo \"AFTER:$PAGER:$SYSTEMD_PAGER:${{GIT_PAGER+x}}\""
    );
    let out_a = std::process::Command::new("bash")
        .args(["-n"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(script_a.as_bytes())?;
            child.wait_with_output()
        })
        .expect("bash -n should run");
    assert!(
        out_a.status.success(),
        "multi-line payload must parse: {script_a}\nstderr: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );

    // Functional check (no PTY): run the full payload in a fresh bash.
    let out_run = std::process::Command::new("bash")
        .args(["-c", &script_a])
        .output()
        .expect("bash should run");
    assert!(
        out_run.status.success(),
        "payload must execute: stderr: {}",
        String::from_utf8_lossy(&out_run.stderr)
    );
    let stdout_a = String::from_utf8_lossy(&out_run.stdout).into_owned();
    let lines_a: Vec<&str> = stdout_a.trim().lines().collect();
    assert_eq!(lines_a[0], "DURING:cat:cat:cat", "snippet: {script_a}");
    assert_eq!(lines_a[1], "AFTER:mypager:mysys:x", "snippet: {script_a}");
    let hd = std::fs::read_to_string("/tmp/aish-541-hd").expect("heredoc file");
    assert_eq!(hd, "hello\n", "heredoc terminator must not be corrupted");
    // The background touch target uses $$ (child PID literal), so
    // assert via glob-free existence of any aish-541- file in /tmp.
    let bg_ran = std::fs::read_dir("/tmp")
        .expect("list /tmp")
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().starts_with("aish-541-"));
    assert!(bg_ran, "background command must have run");
    let _ = std::fs::remove_file("/tmp/aish-541-hd");
    for entry in std::fs::read_dir("/tmp").expect("list /tmp").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("aish-541-") {
            let _ = std::fs::remove_file(entry.path());
        }
    }

    // Case B: pager vars unset beforehand -> `cat` during, unset after.
    let script_b = format!(
        "unset PAGER SYSTEMD_PAGER GIT_PAGER\n\
{prefix}\n\
echo \"DURING:$PAGER:$SYSTEMD_PAGER:$GIT_PAGER\"\n\
{suffix}\n\
echo \"AFTER:${{PAGER+x}}:${{SYSTEMD_PAGER+x}}:${{GIT_PAGER+x}}\""
    );
    let out_b = std::process::Command::new("bash")
        .args(["-c", &script_b])
        .output()
        .expect("bash should run");
    assert!(
        out_b.status.success(),
        "snippet: {script_b}\nstderr: {}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    let stdout_b = String::from_utf8_lossy(&out_b.stdout).into_owned();
    let lines_b: Vec<&str> = stdout_b.trim().lines().collect();
    assert_eq!(lines_b[0], "DURING:cat:cat:cat", "snippet: {script_b}");
    assert_eq!(lines_b[1], "AFTER:::", "snippet: {script_b}");
}
