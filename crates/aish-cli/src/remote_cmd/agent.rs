use std::io::Write;

/// Canonical action name for the agent-side identity gate. Each `--remote-*`
/// entry maps to one stable action string; the client signs exactly this
/// string, the agent verifies against it.
pub fn agent_action_name(
    sessions: bool,
    attach: bool,
    policy_show: bool,
    policy_install: bool,
    session_rename: bool,
    session_kill: bool,
    session_replay: bool,
    audit_events: bool,
    diagnose: bool,
) -> &'static str {
    if sessions {
        "sessions.list"
    } else if attach {
        "session.attach"
    } else if policy_show {
        "policy.show"
    } else if policy_install {
        "policy.install"
    } else if session_rename {
        "session.rename"
    } else if session_kill {
        "session.kill"
    } else if session_replay {
        "session.replay"
    } else if audit_events {
        "audit.events"
    } else if diagnose {
        "diagnose.run"
    } else {
        "unknown"
    }
}

/// `--remote-sessions`: print local PTY sessions as JSON lines with a
/// liveness flag per session.
pub fn agent_list_sessions() {
    for s in aish_pty::discover_sessions() {
        let alive = aish_pty::check_daemon_alive(&s.socket_path);
        // The shell (bash inside the PTY) is a child of the daemon: its
        // /proc entry distinguishes "attached/exited" states.
        let shell_running = if s.child_pid == 0 {
            None
        } else {
            Some(std::path::Path::new(&format!("/proc/{}", s.child_pid)).exists())
        };
        let record = serde_json::json!({
            "session_id": s.session_id,
            "name": s.name,
            "cwd": s.cwd,
            "model": s.model,
            "daemon_pid": s.daemon_pid,
            "child_pid": s.child_pid,
            "started_at": s.started_at,
            "alive": alive,
            "shell_running": shell_running,
            "controller": s.controller,
            "controller_stale": s.controller_stale,
        });
        println!("{}", serde_json::to_string(&record).unwrap_or_default());
    }
}

/// `--remote-session-rename <id> <name>`: rename a local session.
pub fn agent_session_rename(session_id: &str, name: &str) -> Result<(), String> {
    aish_pty::rename_session(session_id, name).map_err(|e| e.to_string())
}

/// `--remote-session-kill <id>`: kill a local session and its worker tree.
pub fn agent_session_kill(session_id: &str) -> Result<(), String> {
    let sessions = aish_pty::discover_sessions();
    let info = sessions
        .iter()
        .find(|s| s.session_id == session_id)
        .ok_or_else(|| format!("session {session_id} not found"))?;
    aish_pty::kill_session(&info.socket_path).map_err(|e| e.to_string())
}

/// Resolve a session selector (full UUID, name, or unique prefix) to a UUID.
pub fn resolve_session_id(selector: &str) -> Result<String, String> {
    let sessions = aish_pty::discover_sessions();
    if let Some(s) = sessions.iter().find(|s| s.session_id == selector) {
        return Ok(s.session_id.clone());
    }
    let named: Vec<&aish_pty::DaemonSessionInfo> = sessions
        .iter()
        .filter(|s| s.name.as_deref() == Some(selector))
        .collect();
    if named.len() == 1 {
        return Ok(named[0].session_id.clone());
    }
    let prefixed: Vec<&aish_pty::DaemonSessionInfo> = sessions
        .iter()
        .filter(|s| s.session_id.starts_with(selector))
        .collect();
    if prefixed.len() == 1 {
        return Ok(prefixed[0].session_id.clone());
    }
    Err(if sessions.is_empty() {
        "no sessions on this host".to_string()
    } else if named.len() > 1 || prefixed.len() > 1 {
        format!("session selector '{selector}' is ambiguous")
    } else {
        format!("session '{selector}' not found")
    })
}

/// `--remote-session-replay <id> [--tail N]`: stream a session's recorded
/// terminal output. Each cast line is decoded (preferring raw_b64 for
/// non-UTF-8 chunks) and printed verbatim; the consumer sees exactly the
/// bytes the shell wrote, in order.
pub fn agent_session_replay(session_id: &str, tail: Option<usize>) -> Result<(), String> {
    let uuid = resolve_session_id(session_id)?;
    let path = aish_pty::session_recording::SessionRecorder::cast_path(&uuid)
        .ok_or("cannot resolve session directory")?;
    if !path.exists() {
        return Err(format!(
            "no recording for session {uuid} (recording starts when a session is created by this build)"
        ));
    }
    // Rotation: `.cast.1` holds the pre-rotation segment (older), the
    // current `.cast` the newest. Replay the old segment first so the
    // output stays chronological.
    let mut text = String::new();
    let rotated = path.with_extension("cast.1");
    if rotated.exists() {
        text.push_str(
            &std::fs::read_to_string(&rotated)
                .map_err(|e| format!("cannot read recording: {e}"))?,
        );
    }
    text.push_str(
        &std::fs::read_to_string(&path).map_err(|e| format!("cannot read recording: {e}"))?,
    );
    let mut chunks: Vec<Vec<u8>> = text
        .lines()
        .filter_map(|line| {
            let v: serde_json::Value = serde_json::from_str(line).ok()?;
            if let Some(b64) = v.get("raw_b64").and_then(|x| x.as_str()) {
                aish_pty::session_recording::decode_raw_b64(b64)
            } else {
                v.get("data")
                    .and_then(|x| x.as_str())
                    .map(|s| s.as_bytes().to_vec())
            }
        })
        .collect();
    if let Some(n) = tail {
        let start = chunks.len().saturating_sub(n);
        chunks = chunks[start..].to_vec();
    }
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for chunk in chunks {
        let _ = out.write_all(&chunk);
    }
    Ok(())
}

/// `--remote-attach <session-id>`: connect to the session's daemon socket and
/// relay the frame protocol between our stdin/stdout and the socket.
///
/// `prefix` carries bytes already buffered from stdin by the identity auth
/// gate (its `read_line` pulls up to 8 KiB, typically swallowing the attach
/// frame the client sent right after the identity line). The relay must
/// forward them before reading fd 0 again, otherwise the daemon never sees
/// the attach handshake and the client hangs/silently exits.
pub fn agent_attach(session_id: &str, prefix: Vec<u8>) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;

    /// How long the stdin-EOF drain tail waits for further daemon output
    /// before giving up and detaching.
    const SOCK_DRAIN_IDLE_MS: u64 = 500;
    /// Hard upper bound for the whole stdin-EOF drain tail.
    const SOCK_DRAIN_BUDGET_MS: u64 = 2000;

    // Operator identity: in enforcement mode the auth gate in main() has
    // already verified the first stdin line; in open mode stdin starts
    // directly with frame traffic (unchanged single-host behavior). Nothing
    // extra to consume here — the gate runs before this entry is called.

    // Find the session and its socket path.
    let sessions = aish_pty::discover_sessions();
    let info = sessions
        .iter()
        .find(|s| s.session_id == session_id)
        .ok_or_else(|| format!("session {session_id} not found"))?;
    if !aish_pty::check_daemon_alive(&info.socket_path) {
        return Err(format!("session {session_id} daemon is not running"));
    }

    let mut stream = std::os::unix::net::UnixStream::connect(&info.socket_path)
        .map_err(|e| format!("connect failed: {e}"))?;
    stream
        .set_nonblocking(false)
        .map_err(|e| format!("socket setup failed: {e}"))?;

    // Relay loop: any side's readable bytes go to the other. Frames pass
    // through verbatim (the ssh peer performs the attach handshake itself).
    let sock_fd = stream.as_raw_fd();
    let in_fd = std::io::stdin().as_raw_fd();
    let out_fd = std::io::stdout().as_raw_fd();
    let mut buf = [0u8; 16384];

    // Forward the auth gate's over-read first: without this the attach
    // frame stays trapped in the gate's BufRead buffer and the daemon never
    // receives the handshake.
    let mut pending: Vec<u8> = prefix;
    let mut stdin_eof = false;
    let mut stdin_eof_since = std::time::Instant::now();
    use std::time::Duration;

    loop {
        // Drain pending over-read bytes into the socket before selecting.
        if !pending.is_empty() {
            stream
                .write_all(&pending)
                .map_err(|_| "socket write failed".to_string())?;
            pending.clear();
        }
        let mut fds = unsafe { std::mem::zeroed::<libc::fd_set>() };
        // SAFETY: [Category 8 — FFI] FD_ZERO/FD_SET on stack fd_set; fds are
        // small integers (stdin/stdout/socket).
        unsafe {
            libc::FD_ZERO(&mut fds);
            libc::FD_SET(sock_fd, &mut fds);
            if !stdin_eof {
                libc::FD_SET(in_fd, &mut fds);
            }
        }
        let nfds = if stdin_eof {
            sock_fd + 1
        } else {
            sock_fd.max(in_fd) + 1
        };
        // Timed wait: after stdin EOF the outer select must not block
        // indefinitely on a silent daemon — the drain budget below needs to
        // be reachable to send Detach and let the session survive.
        let mut timeout_arg = if stdin_eof {
            let elapsed = stdin_eof_since.elapsed();
            let remaining = Duration::from_millis(SOCK_DRAIN_BUDGET_MS).saturating_sub(elapsed);
            libc::timeval {
                tv_sec: remaining.as_secs() as _,
                tv_usec: remaining.subsec_micros() as _,
            }
        } else {
            libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            }
        };
        // Null timeout only while stdin is still open (block until data);
        // after EOF the drain budget bounds every wait.
        let timeout_ptr = if stdin_eof {
            &mut timeout_arg as *mut libc::timeval
        } else {
            std::ptr::null_mut()
        };
        let ret = unsafe {
            libc::select(
                nfds,
                &mut fds,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                timeout_ptr,
            )
        };
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("select failed: {err}"));
        }
        // SAFETY: [Category 8 — FFI] FD_ISSET on initialized fd_set.
        if unsafe { libc::FD_ISSET(sock_fd, &fds) } {
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                return Ok(()); // daemon closed
            }
            // SAFETY: [Category 8 — FFI] write() to stdout (valid fd).
            if unsafe { libc::write(out_fd, buf.as_ptr() as *const _, n) } < 0 {
                return Ok(());
            }
        }
        // SAFETY: [Category 8 — FFI] FD_ISSET on initialized fd_set.
        if !stdin_eof && unsafe { libc::FD_ISSET(in_fd, &fds) } {
            let n = unsafe { libc::read(in_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                // ssh stdin closed. Do NOT detach-and-exit immediately: the
                // daemon flushes the attach scrollback asynchronously (its
                // select loop polls every 50 ms), so a Detach sent right now
                // races the reply and the daemon drops the queued output —
                // the attach then appears to "silently do nothing". Stop
                // watching stdin and drain the daemon side first; the Detach
                // frame goes out in the drain tail below.
                stdin_eof = true;
                stdin_eof_since = std::time::Instant::now();
                continue;
            }
            stream
                .write_all(&buf[..n as usize])
                .map_err(|_| "socket write failed".to_string())?;
        }
        // Stdin EOF tail: keep relaying daemon output until it goes quiet
        // (SOCK_DRAIN_IDLE_MS without new bytes) or the drain budget expires,
        // then detach so the session survives for the next client. The budget
        // bounds the tail when the inner shell keeps redrawing (resize
        // repaints), which would otherwise defeat the idle check.
        if stdin_eof {
            let elapsed = stdin_eof_since.elapsed();
            if elapsed > Duration::from_millis(SOCK_DRAIN_BUDGET_MS) {
                let enc = aish_pty::daemon_protocol::encode_frame(
                    &aish_pty::daemon_protocol::Frame::detach(),
                );
                stream.write_all(&enc).ok();
                return Ok(());
            }
            let mut fds = unsafe { std::mem::zeroed::<libc::fd_set>() };
            // SAFETY: [Category 8 — FFI] FD_ZERO/FD_SET on stack fd_set.
            unsafe {
                libc::FD_ZERO(&mut fds);
                libc::FD_SET(sock_fd, &mut fds);
            }
            let mut tv = libc::timeval {
                tv_sec: 0,
                tv_usec: (SOCK_DRAIN_IDLE_MS * 1000) as libc::suseconds_t,
            };
            let ret = unsafe {
                libc::select(
                    sock_fd + 1,
                    &mut fds,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut tv,
                )
            };
            if ret <= 0 {
                // Timed out with no further output (or interrupted): done.
                let enc = aish_pty::daemon_protocol::encode_frame(
                    &aish_pty::daemon_protocol::Frame::detach(),
                );
                stream.write_all(&enc).ok();
                return Ok(());
            }
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                return Ok(()); // daemon closed the channel
            }
            // SAFETY: [Category 8 — FFI] write() to stdout (valid fd).
            if unsafe { libc::write(out_fd, buf.as_ptr() as *const _, n) } < 0 {
                return Ok(());
            }
        }
    }
}
