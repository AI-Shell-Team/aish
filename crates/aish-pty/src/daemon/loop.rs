//! Select wrapper and shell-mode daemon main loop.

use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::time::Duration;

use aish_core::{AishError, Result};
use libc::{self, c_int};

use crate::daemon_protocol::{
    ClientRole, Frame, RoleNotify, TYPE_ATTACH, TYPE_CLAIM_INPUT, TYPE_DETACH, TYPE_INPUT,
    TYPE_KILL_SESSION, TYPE_RELEASE_INPUT, TYPE_RESIZE, TYPE_TAKEOVER_CONFIRM,
};
use crate::scrollback::ScrollbackBuffer;

use super::registry::{remove_session_file, write_session_file, DaemonSessionInfo};
use super::role::{
    broadcast_role_notify, do_resize, handle_claim_input, req_from_frame, shell_daemon_handshake,
    ClientConnection, ClientRoleState, ClientState, ConfirmDecision, RoleArbiter,
};
use super::signal::{set_fd_cloexec, set_fd_nonblocking, strip_osc_5151, SigchldPipe};

// ---------------------------------------------------------------------------
// Select wrapper
// ---------------------------------------------------------------------------

struct SelectResult {
    readable: Vec<RawFd>,
    writable: Vec<RawFd>,
}

fn select_multi(
    read_fds: &[RawFd],
    write_fds: &[RawFd],
    timeout: Option<Duration>,
) -> Result<SelectResult> {
    // SAFETY: [Category 4 — Uninitialized memory] `fd_set` is a POD C struct
    // (bitmask of fds). `zeroed()` produces a valid all-zero instance. All
    // `FD_*` macros below operate on these initialised sets in-place.
    let mut read_set: libc::fd_set = unsafe { std::mem::zeroed() };
    let mut write_set: libc::fd_set = unsafe { std::mem::zeroed() };

    // SAFETY: [Category 8 — FFI] `FD_ZERO` clears the fd_set to empty.
    unsafe {
        libc::FD_ZERO(&mut read_set);
        libc::FD_ZERO(&mut write_set);
    }

    let mut max_fd: c_int = -1;
    for &fd in read_fds {
        if fd as usize >= libc::FD_SETSIZE {
            return Err(AishError::Pty(format!("fd {} exceeds FD_SETSIZE", fd)));
        }
        // SAFETY: [Category 8 — FFI] `FD_SET` adds `fd` to the set. `fd` is
        // below FD_SETSIZE (checked above) and `read_set` is initialised.
        unsafe { libc::FD_SET(fd, &mut read_set) };
        if fd > max_fd {
            max_fd = fd;
        }
    }
    for &fd in write_fds {
        if fd as usize >= libc::FD_SETSIZE {
            return Err(AishError::Pty(format!("fd {} exceeds FD_SETSIZE", fd)));
        }
        // SAFETY: [Category 8 — FFI] Same as the read_fds FD_SET above.
        unsafe { libc::FD_SET(fd, &mut write_set) };
        if fd > max_fd {
            max_fd = fd;
        }
    }

    let timeout_val = match timeout {
        Some(d) => libc::timeval {
            tv_sec: d.as_secs() as libc::time_t,
            tv_usec: d.subsec_micros() as libc::suseconds_t,
        },
        None => libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
    };

    let timeout_ptr = if timeout.is_some() {
        &timeout_val as *const libc::timeval
    } else {
        std::ptr::null()
    };

    // SAFETY: [Category 8 — FFI] `select()` polls the fd_sets for readiness.
    // `max_fd+1` is the nfds argument, `read_set`/`write_set` are initialised,
    // `timeout_ptr` is null (infinite) or points to a valid `timeval`.
    let ret = unsafe {
        libc::select(
            max_fd + 1,
            &mut read_set,
            &mut write_set,
            std::ptr::null_mut(),
            timeout_ptr as *mut libc::timeval,
        )
    };

    if ret < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return Ok(SelectResult {
                readable: Vec::new(),
                writable: Vec::new(),
            });
        }
        return Err(AishError::Pty(format!("select: {err}")));
    }

    let mut readable = Vec::new();
    let mut writable = Vec::new();

    for &fd in read_fds {
        // SAFETY: [Category 8 — FFI] `FD_ISSET` tests membership of `fd` in
        // the post-select `read_set`. The set was initialised and passed to
        // select; `fd` is below FD_SETSIZE.
        if unsafe { libc::FD_ISSET(fd, &read_set) } {
            readable.push(fd);
        }
    }
    for &fd in write_fds {
        // SAFETY: [Category 8 — FFI] Same as the FD_ISSET above for write_set.
        if unsafe { libc::FD_ISSET(fd, &write_set) } {
            writable.push(fd);
        }
    }

    Ok(SelectResult { readable, writable })
}

// ---------------------------------------------------------------------------
// Shell-mode daemon: runs aish inside a PTY (full UI preserved)
// ---------------------------------------------------------------------------

/// Build the argv passed to the interactive shell inside a daemon PTY.
pub(super) fn shell_exec_args(
    shell_exe: &str,
    config_path: Option<&str>,
) -> Result<Vec<std::ffi::CString>> {
    let mut args = vec![std::ffi::CString::new(shell_exe)
        .map_err(|e| AishError::Pty(format!("shell executable contains NUL: {e}")))?];
    if let Some(config_path) = config_path {
        args.push(std::ffi::CString::new("--config").expect("static argument has no NUL"));
        args.push(
            std::ffi::CString::new(config_path)
                .map_err(|e| AishError::Pty(format!("config path contains NUL: {e}")))?,
        );
    }
    Ok(args)
}

/// Run a PTY daemon that executes `shell_exe` (typically the aish binary)
/// inside a PTY. The daemon holds the PTY master fd, serves clients via
/// Unix socket, and replays scrollback on reattach.
///
/// This mode runs the FULL aish process inside the PTY — preserving all UI
/// features (prompt, AI mode, slash commands, completions, status bar).
pub fn run_pty_daemon_shell(
    cwd: &str,
    rows: u16,
    cols: u16,
    socket_path: &Path,
    session_id: &str,
    shell_exe: &str,
    config_path: Option<&str>,
) -> Result<()> {
    use nix::unistd::ForkResult;

    // Build argv before fork. The child only needs to exec the selected binary
    // with the same config path as the CLI that created this daemon.
    let shell_args = shell_exec_args(shell_exe, config_path)?;
    let shell_argv: Vec<&std::ffi::CStr> = shell_args.iter().map(|arg| arg.as_c_str()).collect();

    // Ignore SIGHUP so daemon survives terminal disconnects.
    // SAFETY: [Category 4 — Uninitialized memory] [Category 8 — FFI]
    // `sigaction` is zeroed then set to SIG_IGN. `sigaction(SIGHUP, …)`
    // installs the ignore disposition. Runs before any threads exist (the
    // daemon is single-threaded), so no race.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = libc::SIG_IGN;
        libc::sigaction(libc::SIGHUP, &sa, std::ptr::null_mut());
    }

    let sigchld = SigchldPipe::install()?;

    // Create PTY pair
    // SAFETY: [Category 4 — Uninitialized memory] `winsize` is a POD C struct;
    // `zeroed()` produces a valid instance. We set `ws_row`/`ws_col` before use.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    ws.ws_row = rows;
    ws.ws_col = cols;
    let mut master_pty: libc::c_int = -1;
    let mut slave_pty: libc::c_int = -1;
    // SAFETY: [Category 8 — FFI] `openpty()` allocates a PTY pair and writes
    // the master/slave fds into `master_pty`/`slave_pty`. The pointers are
    // valid (stack locals), name buffer is null (we don't need the tty name),
    // and `&ws` points to the initialised winsize. Returns 0 on success.
    let ret = unsafe {
        libc::openpty(
            &raw mut master_pty,
            &raw mut slave_pty,
            std::ptr::null_mut(),
            std::ptr::null(),
            &raw const ws,
        )
    };
    if ret != 0 {
        return Err(AishError::Pty(format!(
            "openpty failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    set_fd_nonblocking(master_pty)?;
    set_fd_cloexec(master_pty)?;

    // Fork
    // SAFETY: [Category 8 — FFI] `fork()` duplicates the process. In the
    // child, only async-signal-safe calls are used (setsid, ioctl, dup2,
    // close, setenv, execvp) before `_exit`. The parent continues with the
    // master fd. `nix::unistd::fork` is a thin safe wrapper that returns
    // the `ForkResult` enum.
    match unsafe { nix::unistd::fork() } {
        Ok(ForkResult::Child) => {
            // Child: set up slave as terminal and exec aish
            // SAFETY: [Category 8 — FFI] All calls here are async-signal-safe
            // post-fork: `setsid()` creates a new session, `ioctl(TIOCSCTTY)`
            // makes the slave the controlling terminal, `dup2` duplicates it
            // onto stdin/stdout/stderr, `close` drops the originals, `setenv`
            // sets environment variables. `slave_pty` and `master_pty` are
            // valid fds from `openpty` above. After `execvp`, only `_exit`
            // runs if exec failed.
            unsafe {
                libc::setsid();
                libc::ioctl(slave_pty, libc::TIOCSCTTY, 0);
                libc::dup2(slave_pty, 0);
                libc::dup2(slave_pty, 1);
                libc::dup2(slave_pty, 2);
                if slave_pty > 2 {
                    libc::close(slave_pty);
                }
                libc::close(master_pty);
                crate::fd_util::close_inherited_fds_from(3);
                // Raw libc calls: `std::env::set_var` / `set_current_dir` take
                // process locks a forked child can inherit in a held state,
                // which would deadlock it before `execvp`.
                // SAFETY: single-threaded child; all strings are
                // NUL-terminated literals or valid UTF-8.
                let term = c"TERM";
                let xterm = c"xterm-256color";
                libc::setenv(term.as_ptr(), xterm.as_ptr(), 1);
                let daemon_key = c"AISH_PTY_DAEMON";
                let daemon_val = c"0";
                libc::setenv(daemon_key.as_ptr(), daemon_val.as_ptr(), 1);
                let session_key = c"AISH_SESSION_ID";
                let session_c = std::ffi::CString::new(session_id).unwrap_or_default();
                libc::setenv(session_key.as_ptr(), session_c.as_ptr(), 1);
                let mode_key = c"AISH_DAEMON_MODE";
                let mode_val = c"1";
                libc::setenv(mode_key.as_ptr(), mode_val.as_ptr(), 1);
                let cwd_c = std::ffi::CString::new(cwd).unwrap_or_default();
                libc::chdir(cwd_c.as_ptr());
            }
            {
                let err = nix::unistd::execvp(&shell_args[0], &shell_argv);
                eprintln!("exec failed: {:?}", err);
            }
            // SAFETY: [Category 8 — FFI] `_exit(127)` terminates the child
            // immediately after exec failure. Must not run destructors (no
            // `std::process::exit`) because the forked address space may be
            // in an inconsistent state.
            unsafe {
                libc::_exit(127);
            }
        }
        Ok(ForkResult::Parent { child }) => {
            // SAFETY: [Category 8 — FFI] `close(slave_pty)` — the parent does
            // not need the slave end. `slave_pty` is a valid fd from openpty
            // and is not owned by any `OwnedFd`.
            unsafe {
                libc::close(slave_pty);
            }
            let child_pid = child.as_raw() as u32;

            // Bind listener
            if let Some(parent) = socket_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::remove_file(socket_path);
            let listener = UnixListener::bind(socket_path)
                .map_err(|e| AishError::Pty(format!("bind socket: {e}")))?;
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600));
            listener
                .set_nonblocking(true)
                .map_err(|e| AishError::Pty(format!("listener nonblocking: {e}")))?;

            let session_info = DaemonSessionInfo {
                session_id: session_id.to_string(),
                socket_path: socket_path.to_path_buf(),
                daemon_pid: std::process::id(),
                child_pid,
                started_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                cwd: cwd.to_string(),
                model: None,
                api_base: None,
                name: None,
                controller: None,
                controller_stale: false,
            };
            write_session_file(&session_info);
            tracing::info!(session_id, child_pid, "shell daemon started");

            let mut scrollback = ScrollbackBuffer::with_default_size();
            let mut clients: Vec<ClientConnection> = Vec::new();
            let mut arbiter = RoleArbiter::new();
            let mut child_exited = false;
            // Terminal recording: every PTY output byte lands in the session's
            // .cast file (asciinema-compatible JSON lines) for replay. Prune
            // old recordings so disk usage stays bounded (keeps the newest
            // 20; this session's file was just created, so it survives).
            // Never prune a live session's recording: this daemon's own
            // session plus any other running daemon's sessions.
            let mut active: std::collections::HashSet<String> =
                [session_id.to_string()].into_iter().collect();
            for s in crate::discover_sessions() {
                if crate::check_daemon_alive(&s.socket_path) {
                    active.insert(s.session_id);
                }
            }
            crate::session_recording::prune_recordings(20, &active);
            let mut recorder = crate::session_recording::SessionRecorder::start(session_id);

            loop {
                let sigchld_fd = sigchld.read_fd();
                let listener_fd = listener.as_raw_fd();

                let mut read_fds = vec![master_pty, sigchld_fd, listener_fd];
                let mut write_fds = Vec::new();
                for client in &clients {
                    read_fds.push(client.fd());
                    if client.has_pending_writes() {
                        write_fds.push(client.fd());
                    }
                }

                let timeout = Duration::from_millis(50);
                let mut newly_live: Vec<RawFd> = Vec::new();
                match select_multi(&read_fds, &write_fds, Some(timeout)) {
                    Ok(SelectResult {
                        readable, writable, ..
                    }) => {
                        if readable.contains(&sigchld_fd) {
                            sigchld.drain();
                            if sigchld.reap_children() {
                                child_exited = true;
                            }
                        }

                        // PTY output → scrollback + broadcast
                        if readable.contains(&master_pty) {
                            let mut buf = [0u8; 8192];
                            loop {
                                match nix::unistd::read(master_pty, &mut buf) {
                                    Ok(0) => {
                                        child_exited = true;
                                        break;
                                    }
                                    Ok(n) => {
                                        let data = &buf[..n];
                                        // Terminal recording (before any
                                        // broadcast so recording never sees
                                        // client-induced backpressure).
                                        recorder.record_output(data);
                                        // Forward raw bytes to live clients (the
                                        // outer client needs OSC 5151 to detect
                                        // session switches).
                                        for client in &mut clients {
                                            if client.state == ClientState::Live {
                                                for chunk in data.chunks(
                                                    crate::daemon_protocol::MAX_FRAME_PAYLOAD,
                                                ) {
                                                    client.queue_frame(&Frame::pty_output(chunk));
                                                }
                                            }
                                        }
                                        // Store OSC-stripped bytes in scrollback
                                        // so re-attach does not replay stale OSC
                                        // commands (which would cause an infinite
                                        // switch loop).
                                        let clean = strip_osc_5151(data);
                                        if !clean.is_empty() {
                                            scrollback.push(&clean);
                                        }
                                    }
                                    Err(nix::errno::Errno::EAGAIN) => break,
                                    Err(nix::errno::Errno::EINTR) => continue,
                                    Err(nix::errno::Errno::EIO) => {
                                        child_exited = true;
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }

                        // Client I/O
                        let mut to_remove = Vec::new();
                        for i in (0..clients.len()).rev() {
                            let fd = clients[i].fd();
                            let mut remove = false;

                            if readable.contains(&fd) {
                                let alive = match clients[i].do_read() {
                                    Ok(true) => true,
                                    Ok(false) => false,
                                    Err(_) => false,
                                };
                                if !alive {
                                    remove = true;
                                } else {
                                    let frames = clients[i].drain_frames().unwrap_or_default();
                                    for frame in frames {
                                        // KillSession allowed from any state
                                        if frame.frame_type == TYPE_KILL_SESSION {
                                            // Kill the REPL AND its worker tree
                                            // (bash + running tools); signalling
                                            // only the direct child leaves
                                            // orphaned CPU burners behind.
                                            crate::resource::kill_process_tree(
                                                child.as_raw() as u32
                                            );
                                            child_exited = true;
                                            remove = true;
                                            break;
                                        }
                                        if clients[i].state == ClientState::Handshaking {
                                            if frame.frame_type == TYPE_ATTACH {
                                                shell_daemon_handshake(
                                                    &mut clients[i],
                                                    &scrollback,
                                                    &req_from_frame(&frame),
                                                    master_pty,
                                                    child_pid,
                                                    session_id,
                                                    cwd,
                                                    child_exited,
                                                    &arbiter,
                                                );
                                            }
                                            continue;
                                        }
                                        match frame.frame_type {
                                            TYPE_INPUT
                                                // Only the controller's keystrokes
                                                // reach the PTY; observers are
                                                // silently dropped.
                                                if arbiter.role_of(clients[i].fd())
                                                    == ClientRoleState::Controller
                                                => {
                                                    // Write to PTY master, retry on EAGAIN
                                                    let data = &frame.payload;
                                                    let mut written = 0;
                                                    while written < data.len() {
                                                        // SAFETY: [Category 8 — FFI]
                                                        // `write(master_pty, …)` forwards
                                                        // user input to the PTY. `master_pty`
                                                        // is a valid open fd. The slice
                                                        // `data[written..]` is valid (written
                                                        // <= data.len, checked by the while
                                                        // condition). On EAGAIN we retry
                                                        // after a brief sleep; on real error
                                                        // we log and drop the remaining data.
                                                        let n = unsafe {
                                                            libc::write(
                                                                master_pty,
                                                                data[written..].as_ptr()
                                                                    as *const _,
                                                                data.len() - written,
                                                            )
                                                        };
                                                        if n < 0 {
                                                            let err =
                                                                std::io::Error::last_os_error();
                                                            if err.kind()
                                                                == std::io::ErrorKind::WouldBlock
                                                            {
                                                                // PTY buffer full, wait briefly and retry
                                                                std::thread::sleep(
                                                                    Duration::from_millis(1),
                                                                );
                                                                continue;
                                                            }
                                                            if err.kind()
                                                                == std::io::ErrorKind::Interrupted
                                                            {
                                                                continue;
                                                            }
                                                            // Real error, drop remaining data
                                                            tracing::warn!(
                                                                "PTY write error: {}",
                                                                err
                                                            );
                                                            break;
                                                        }
                                                        written += n as usize;
                                                    }
                                                }
                                            TYPE_RESIZE
                                                // Resizes are only honoured from
                                                // the controller.
                                                if arbiter.role_of(clients[i].fd())
                                                    == ClientRoleState::Controller
                                                => {
                                                    if let Ok(r) = frame.as_resize_request() {
                                                        clients[i].rows = r.rows;
                                                        clients[i].cols = r.cols;
                                                        do_resize(master_pty, r.rows, r.cols);
                                                    }
                                                }
                                            TYPE_DETACH => remove = true,
                                            TYPE_CLAIM_INPUT => {
                                                handle_claim_input(&mut arbiter, &mut clients, i, session_id);
                                            }
                                            TYPE_RELEASE_INPUT => {
                                                let fd = clients[i].fd();
                                                if arbiter.handle_release(fd) {
                                                    broadcast_role_notify(&mut clients, &arbiter, session_id);
                                                }
                                            }
                                            TYPE_TAKEOVER_CONFIRM => {
                                                if let Ok(c) = frame.as_takeover_confirm() {
                                                    let fd = clients[i].fd();
                                                    match arbiter.handle_confirm(
                                                        fd,
                                                        &c.request_id,
                                                        c.approved,
                                                    ) {
                                                        ConfirmDecision::Ignore => {}
                                                        ConfirmDecision::Approved { .. }
                                                        | ConfirmDecision::Denied { .. } => {
                                                            broadcast_role_notify(
                                                                &mut clients,
                                                                &arbiter,
                                                                session_id,
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                            TYPE_KILL_SESSION => {
                                                // Kill the whole worker tree, not
                                                // just the direct child (see the
                                                // early KillSession branch above).
                                                crate::resource::kill_process_tree(
                                                    child.as_raw() as u32
                                                );
                                                child_exited = true;
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                            if writable.contains(&fd) && !remove {
                                let _ = clients[i].do_write();
                            }
                            if remove {
                                let fd = clients[i].fd();
                                arbiter.on_disconnect(fd);
                                to_remove.push(i);
                            }
                        }
                        // A disconnect can change the controller state
                        // (controller → stale); keep the sidecar current.
                        if !to_remove.is_empty() {
                            broadcast_role_notify(&mut clients, &arbiter, session_id);
                        }
                        for i in to_remove {
                            let r = clients.swap_remove(i);
                            tracing::info!(
                                fd = r.fd(),
                                remaining = clients.len(),
                                "client removed"
                            );
                        }

                        // Timeout handshakes
                        let now = std::time::Instant::now();
                        for i in (0..clients.len()).rev() {
                            if clients[i].state == ClientState::Handshaking {
                                if let Some(dl) = clients[i].handshake_deadline {
                                    if now > dl {
                                        let fd = clients[i].fd();
                                        arbiter.on_disconnect(fd);
                                        clients.swap_remove(i);
                                    }
                                }
                            }
                        }

                        // Timeout pending takeover requests (auto-deny).
                        if let Some(requester_fd) = arbiter.pending_expired(now) {
                            if let Some(c) = clients.iter_mut().find(|c| c.fd() == requester_fd) {
                                let notify = RoleNotify {
                                    role: ClientRole::Observer,
                                    message: "takeover denied".to_string(),
                                };
                                c.queue_frame(&Frame::role_notify(&notify));
                            }
                        }

                        // Accept
                        if readable.contains(&listener_fd) {
                            if let Ok((stream, _)) = listener.accept() {
                                if clients.len() < 8 {
                                    clients.push(ClientConnection::new(stream));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("select error: {e}");
                    }
                }

                // Replay continuation
                for client in &mut clients {
                    if client.state == ClientState::Replaying {
                        if !client.scrollback_queue.is_empty() {
                            client.flush_scrollback_to_write_buf();
                        }
                        if client.scrollback_queue.is_empty() {
                            client.state = ClientState::Live;
                            newly_live.push(client.fd());
                        }
                    }
                }
                // Role promotion: only clients that just reached Live state are
                // considered (calling on_client_live repeatedly would re-insert
                // and oscillate the role every loop iteration). The first
                // newly-live client without an existing controller/stale slot
                // becomes controller.
                if !newly_live.is_empty() {
                    let mut promoted = false;
                    for fd in newly_live.drain(..) {
                        if promoted {
                            // Still register the role so later claims/notify
                            // see a consistent map; the single broadcast below
                            // tells every live client its role.
                            arbiter.register_observer(fd);
                            continue;
                        }
                        if arbiter.on_client_live(fd) {
                            promoted = true;
                        }
                    }
                    broadcast_role_notify(&mut clients, &arbiter, session_id);
                }

                if child_exited {
                    for client in &mut clients {
                        client.queue_frame(&Frame::exit_notice(0, "process exited"));
                        let _ = client.do_write();
                    }
                    break;
                }
            }

            let _ = std::fs::remove_file(socket_path);
            remove_session_file(session_id);
            // SAFETY: [Category 8 — FFI] `close(master_pty)` — the daemon is
            // exiting; `master_pty` is a valid fd from openpty not owned by
            // any `OwnedFd`.
            unsafe {
                libc::close(master_pty);
            }
            Ok(())
        }
        Err(e) => {
            // SAFETY: [Category 8 — FFI] `close()` both PTY fds on fork
            // failure. Both are valid fds from openpty, not owned by any
            // `OwnedFd`.
            unsafe {
                libc::close(master_pty);
                libc::close(slave_pty);
            }
            Err(AishError::Pty(format!("fork failed: {e}")))
        }
    }
}
