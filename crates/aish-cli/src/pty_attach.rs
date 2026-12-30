//! PTY daemon launch and raw terminal attach.

use crate::session_cmd::{
    open_session_store, record_session_use, show_session_picker, SessionAction,
};
use crate::{get_terminal_size, print_observer_notice, run_shell_normal};

/// Configuration captured by the CLI for daemon launches and later `/new` actions.
#[derive(Clone, Debug, Default)]
pub(crate) struct PtyDaemonLaunchConfig {
    config_path: Option<String>,
    model_override: Option<String>,
    api_base_override: Option<String>,
    api_key_override: Option<String>,
    api_override: Option<String>,
}

impl PtyDaemonLaunchConfig {
    /// Capture only explicit CLI overrides before terminal attachment.
    pub(crate) fn from_cli_overrides(
        config_path: Option<&str>,
        model_override: Option<&str>,
        api_base_override: Option<&str>,
        api_key_override: Option<&str>,
        api_override: Option<&str>,
    ) -> Self {
        Self {
            config_path: config_path.map(str::to_owned),
            model_override: model_override.map(str::to_owned),
            api_base_override: api_base_override.map(str::to_owned),
            api_key_override: api_key_override.map(str::to_owned),
            api_override: api_override.map(str::to_owned),
        }
    }
}

/// Spawn a detached PTY daemon process (via exec of the current binary) and
/// return its session info. The daemon survives client disconnects and keeps
/// the underlying bash PTY alive. Blocks up to 8 seconds waiting for the
/// daemon's Unix socket to accept connections.
///
/// `child_pid` is left as 0 here because the real bash child pid lives inside
/// the daemon process; callers that need it should read the persisted session
/// file via `aish_pty::discover_sessions()`.
fn spawn_pty_daemon(
    cwd: &str,
    launch_config: &PtyDaemonLaunchConfig,
) -> Result<aish_pty::DaemonSessionInfo, Box<dyn std::error::Error>> {
    use uuid::Uuid;

    // A daemon-created "new session" inherits the config selected by the
    // shell process inside the PTY. Ordinary CLI launches pass the path
    // explicitly and never consult this internal daemon-only variable.
    let daemon_child = std::env::var("AISH_DAEMON_MODE").as_deref() == Ok("1");
    let config_path = resolve_pty_daemon_config_path(
        launch_config.config_path.as_deref(),
        daemon_child,
        std::env::var("AISH_DAEMON_CONFIG").ok(),
        std::path::Path::new(cwd),
    );

    let session_id = Uuid::new_v4().to_string();
    let socket_dir = aish_pty::pty_socket_dir().map_err(|e| e.to_string())?;
    let socket_path = socket_dir.join(format!("pty-{}.sock", &session_id[..8]));

    // Spawn daemon process
    let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new(&current_exe);
    cmd.arg("--pty-daemon")
        .arg("--pty-socket")
        .arg(&socket_path)
        .arg("--pty-session")
        .arg(&session_id);

    forward_pty_daemon_config(
        &mut cmd,
        config_path.as_deref(),
        launch_config.model_override.as_deref(),
        launch_config.api_base_override.as_deref(),
        launch_config.api_key_override.as_deref(),
        launch_config.api_override.as_deref(),
        daemon_child,
    );

    // Pass the original working directory and executable to the daemon.
    cmd.env("AISH_DAEMON_CWD", cwd);
    // The daemon runs the aish binary itself inside a PTY, so the full
    // AishShell UI (prompt, AI mode, completions) is preserved.
    cmd.env("AISH_DAEMON_SHELL_EXE", &current_exe);

    // Detach: redirect stdio so the daemon does not touch our terminal.
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    // Put daemon in a new process group so terminal SIGHUP doesn't kill it.
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);

    // Start process
    cmd.spawn().map_err(|e| e.to_string())?;

    // Wait for socket to be ready (aish takes longer to start than bare bash)
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while std::time::Instant::now() < deadline {
        if aish_pty::check_daemon_alive(&socket_path) {
            return Ok(aish_pty::DaemonSessionInfo {
                controller: None,
                controller_stale: false,
                session_id,
                socket_path,
                daemon_pid: 0, // real pid is in session JSON written by daemon
                child_pid: 0,
                started_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                cwd: cwd.to_string(),
                model: launch_config.model_override.clone(),
                api_base: launch_config.api_base_override.clone(),
                name: None,
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    Err(format!(
        "PTY daemon failed to start within 8 seconds (socket: {:?})",
        socket_path
    )
    .into())
}

/// Forward the selected config and effective overrides to the hidden daemon.
/// The API key travels in the environment, never in process arguments.
pub(crate) fn forward_pty_daemon_config(
    cmd: &mut std::process::Command,
    config_path: Option<&str>,
    model: Option<&str>,
    api_base: Option<&str>,
    api_key: Option<&str>,
    api: Option<&str>,
    inherit_daemon_config: bool,
) {
    if !inherit_daemon_config {
        for name in [
            "AISH_DAEMON_CONFIG",
            "AISH_DAEMON_MODEL",
            "AISH_DAEMON_API_BASE",
            "AISH_DAEMON_API_KEY",
            "AISH_DAEMON_API",
        ] {
            cmd.env_remove(name);
        }
    }
    if let Some(path) = config_path {
        cmd.arg("--config")
            .arg(path)
            .env("AISH_DAEMON_CONFIG", path);
    }
    if let Some(model) = model {
        cmd.env("AISH_DAEMON_MODEL", model);
    }
    if let Some(api_base) = api_base {
        cmd.env("AISH_DAEMON_API_BASE", api_base);
    }
    if let Some(api_key) = api_key {
        cmd.env("AISH_DAEMON_API_KEY", api_key);
    }
    if let Some(api) = api {
        cmd.env("AISH_DAEMON_API", api);
    }
}

pub(crate) fn resolve_pty_daemon_config_path(
    explicit: Option<&str>,
    daemon_child: bool,
    inherited: Option<String>,
    cwd: &std::path::Path,
) -> Option<String> {
    explicit
        .map(str::to_owned)
        .or_else(|| daemon_child.then_some(inherited).flatten())
        .map(|path| {
            let path = std::path::Path::new(&path);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            }
            .to_string_lossy()
            .into_owned()
        })
}

/// Whether PTY daemon mode is active: enabled in config *and* not
/// suppressed by `AISH_PTY_DAEMON=0` (set inside daemon children to
/// prevent infinite recursion).
pub(crate) fn is_daemon_mode(config: &aish_config::ConfigModel) -> bool {
    config.pty_daemon_enabled
        && std::env::var("AISH_PTY_DAEMON")
            .map(|v| v != "0" && v != "false" && v != "no")
            .unwrap_or(true)
}

/// Spawn a fresh PTY daemon session from the current executable and
/// attach to it.  Returns `true` on successful attach (caller returns),
/// `false` if spawning or attaching failed (caller falls back).
pub(crate) fn spawn_daemon_and_attach(launch_config: &PtyDaemonLaunchConfig) -> bool {
    let cwd = std::env::current_dir()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    match spawn_pty_daemon(&cwd, launch_config) {
        Ok(info) => run_pty_raw_attach(
            &info.socket_path.to_string_lossy(),
            &info.session_id,
            launch_config,
        ),
        Err(e) => {
            eprintln!("\x1b[33m[aish] PTY daemon failed: {}\x1b[0m", e);
            false
        }
    }
}

/// Attach to a live session or create a daemon using the current CLI settings.
pub(crate) fn run_shell_continue(
    config: aish_config::ConfigModel,
    launch_config: &PtyDaemonLaunchConfig,
) {
    if !is_daemon_mode(&config) {
        run_shell_normal(config);
        return;
    }

    let sessions = aish_pty::discover_sessions();

    if !sessions.is_empty() {
        let session_store = open_session_store(&config);
        match show_session_picker(sessions, session_store.as_ref()) {
            SessionAction::Attach(s) => {
                let short = &s.session_id[..8.min(s.session_id.len())];
                eprintln!("\x1b[32m[aish] Attaching to session {short}\x1b[0m");
                if run_pty_raw_attach(
                    &s.socket_path.to_string_lossy(),
                    &s.session_id,
                    launch_config,
                ) {
                    record_session_use(&s.session_id);
                    return;
                }
                eprintln!("\x1b[33m[aish] Attach failed.\x1b[0m");
            }
            SessionAction::New => {}
            SessionAction::Cancel => return,
        }
    }

    if !spawn_daemon_and_attach(launch_config) {
        eprintln!("\x1b[33m[aish] Falling back to standalone shell.\x1b[0m");
        run_shell_normal(config);
    }
}

/// True when a session currently has no live input controller (fresh session
/// or the previous controller detached and left a stale marker).
fn session_needs_input_claim(session_id: &str) -> bool {
    aish_pty::discover_sessions()
        .into_iter()
        .find(|s| s.session_id == session_id)
        .is_some_and(|s| s.controller.is_none() || s.controller_stale)
}

fn write_stdout_raw(stdout_fd: i32, text: &str) {
    // SAFETY: [Category 8 — FFI] write() to a valid stdout fd with a live
    // byte slice.
    unsafe {
        libc::write(stdout_fd, text.as_ptr() as *const _, text.len());
    }
}

/// Update local role state from a daemon RoleNotify.
///
/// When this attach was started against a session without a live controller
/// (for example `aish -c` after Ctrl+Q detach), claim input automatically the
/// first time the daemon reports us as observer, so reattach is usable
/// without requiring an extra keypress.
fn handle_role_notice(
    backend: &mut aish_pty::AttachedBackend,
    role: aish_pty::daemon_protocol::ClientRole,
    message: String,
    auto_claim_pending: &mut bool,
    is_controller: &mut bool,
    stdout_fd: i32,
) {
    match role {
        aish_pty::daemon_protocol::ClientRole::Controller => {
            *is_controller = true;
            *auto_claim_pending = false;
        }
        aish_pty::daemon_protocol::ClientRole::Observer => {
            *is_controller = false;
            if *auto_claim_pending {
                *auto_claim_pending = false;
                if backend.claim_input().is_err() {
                    print_observer_notice(stdout_fd, &message);
                }
            } else {
                print_observer_notice(stdout_fd, &message);
            }
        }
    }
}

/// A controller received a takeover request from another client. In raw mode
/// there is no line editor, so read a single keypress: y approves, anything
/// else denies. The daemon's 10s timeout denies by default.
fn prompt_local_takeover(
    backend: &mut aish_pty::AttachedBackend,
    req: &aish_pty::daemon_protocol::TakeoverRequest,
    stdin_fd: libc::c_int,
    stdout_fd: i32,
) {
    let msg = format!(
        "\r\n[aish] client '{}' requests input takeover. Allow? (y/N): ",
        req.client_description
    );
    write_stdout_raw(stdout_fd, &msg);
    let mut key = [0u8; 1];
    // SAFETY: [Category 8 — FFI] read() one byte from valid stdin in raw mode.
    let n = unsafe { libc::read(stdin_fd, key.as_mut_ptr().cast(), 1) };
    let approved = n == 1 && (key[0] == b'y' || key[0] == b'Y');
    let _ = backend.confirm_takeover(&req.request_id, approved);
    let reply = if approved {
        "\r\n[aish] takeover granted; you are now an observer (Ctrl+G to reclaim).\r\n"
    } else {
        "\r\n[aish] takeover denied.\r\n"
    };
    write_stdout_raw(stdout_fd, reply);
}

/// Raw terminal passthrough: attach to a PTY daemon and relay stdin/stdout.
///
/// This is a simple terminal forwarder that connects to the daemon's Unix
/// socket and passes bytes back and forth. It demonstrates the detach/reattach
/// lifecycle: exiting this function (via Ctrl+Q) detaches from the daemon
/// without killing the underlying bash process.
pub(crate) fn run_pty_raw_attach(
    socket_path: &str,
    session_id: &str,
    launch_config: &PtyDaemonLaunchConfig,
) -> bool {
    use aish_pty::PtyBackend;
    use std::os::fd::AsRawFd;

    let (mut rows, mut cols) = get_terminal_size();
    let initial_auto_claim = session_needs_input_claim(session_id);

    let mut backend = match aish_pty::AttachedBackend::attach(
        std::path::Path::new(socket_path),
        session_id,
        rows,
        cols,
    ) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("\x1b[33m[aish] Failed to attach: {}\x1b[0m", e);
            return false;
        }
    };

    // Save terminal state and switch to raw mode
    let stdin_fd = std::io::stdin().as_raw_fd();
    // SAFETY: [Category 4 — Uninitialized memory] `termios` is a POD C struct;
    // `zeroed()` produces a valid instance filled by tcgetattr below.
    let mut orig_termios: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: [Category 8 — FFI] `tcgetattr` reads the terminal attributes
    // into `orig_termios`. `stdin_fd` is stdin (a valid open fd). Non-zero
    // return means stdin is not a terminal.
    if unsafe { libc::tcgetattr(stdin_fd, &mut orig_termios) } != 0 {
        eprintln!("\x1b[31m[aish] Failed to get terminal attributes\x1b[0m");
        std::process::exit(1);
    }
    let mut raw = orig_termios;
    // SAFETY: [Category 8 — FFI] `cfmakeraw` mutates the `termios` struct
    // in place to set raw mode flags. `raw` is a valid initialised struct.
    unsafe { libc::cfmakeraw(&mut raw) };
    raw.c_iflag &= !libc::IXON;
    raw.c_cc[libc::VMIN] = 1;
    raw.c_cc[libc::VTIME] = 0;
    // SAFETY: [Category 8 — FFI] `tcsetattr(TCSANOW)` applies the raw-mode
    // attributes immediately. `stdin_fd` is stdin (valid). `&raw` points to
    // the initialised struct.
    if unsafe { libc::tcsetattr(stdin_fd, libc::TCSANOW, &raw) } != 0 {
        eprintln!("\x1b[31m[aish] Failed to set raw mode\x1b[0m");
        std::process::exit(1);
    }

    let stdout_fd = std::io::stdout().as_raw_fd();
    let mut is_controller = false;
    let mut auto_claim_pending = initial_auto_claim;
    let mut osc = OscScanner::new();
    // When true, OSC 5151 commands extracted from PTY output are ignored.
    // Set after every session switch so that stale OSC sequences surviving
    // in the scrollback replay (defence-in-depth: the daemon should have
    // stripped them, but TYPE_PTY_OUTPUT frames that arrive during the
    // attach handshake are also buffered as scrollback) don't re-trigger
    // a switch. Cleared after the first `drain_events` call consumes the
    // buffered scrollback.
    let mut skip_osc_commands = false;

    // Flush scrollback immediately. The attach handshake consumed all
    // scrollback bytes from the socket into `pending_events`, so the
    // kernel socket buffer is now empty. Without this explicit drain,
    // select() would not report the socket readable and the buffered
    // scrollback (including the prompt) would never be displayed until
    // the user presses a key to generate new output.
    let mut initial_exit = false;
    // Track whether any PTY output was actually received during scrollback
    // replay. When the inner shell exits immediately without producing any
    // output (e.g. PersistentPty::start failed before the welcome banner),
    // we return false so the caller can fall back to standalone mode.
    let mut had_output = false;
    if let Ok(events) = backend.drain_events() {
        for event in events {
            match event {
                aish_pty::PtyEvent::Output(bytes) => {
                    if !bytes.is_empty() {
                        let (clean, _cmds) = osc.process(&bytes);
                        if !clean.is_empty() {
                            had_output = true;
                            // SAFETY: [Category 8 — FFI] `write()` to stdout.
                            // `stdout_fd` is valid; `clean` is a Vec whose
                            // buffer is valid for the duration of the call.
                            unsafe {
                                libc::write(stdout_fd, clean.as_ptr() as *const _, clean.len());
                            }
                        }
                    }
                }
                aish_pty::PtyEvent::Control(evt) => {
                    if matches!(evt, aish_pty::BackendControlEvent::ShellExiting { .. }) {
                        initial_exit = true;
                    }
                }
                aish_pty::PtyEvent::RoleNotice(role, message) => {
                    handle_role_notice(
                        &mut backend,
                        role,
                        message,
                        &mut auto_claim_pending,
                        &mut is_controller,
                        stdout_fd,
                    );
                }
                aish_pty::PtyEvent::TakeoverRequest(req) => {
                    prompt_local_takeover(&mut backend, &req, stdin_fd, stdout_fd);
                }
            }
        }
    }
    // Discard any partial OSC bytes the scanner may have buffered from
    // scrollback so they don't leak into live-output processing.
    osc.clear();

    if initial_exit || !backend.is_running() {
        let _ = backend.detach();
        // SAFETY: [Category 8 — FFI] `tcsetattr` restores the original
        // terminal attributes saved at attach time. `stdin_fd` is valid.
        unsafe {
            libc::tcsetattr(stdin_fd, libc::TCSANOW, &orig_termios);
        }
        // If the inner shell exited without producing any output, the user
        // saw a blank screen. Return false so the caller falls back to
        // standalone mode and shows the welcome banner.
        // When output was produced (banner/prompt visible), return true —
        // the user already saw what they need and the session is done.
        return had_output;
    }
    let mut stdin_buf = [0u8; 1024];
    // True when the inner shell sent ShellExiting (user typed `exit`/`logout`).
    // Distinguishes a true detach (Ctrl+Q — session still alive) from a shell
    // exit (session is dying, nothing to reattach to).
    let mut shell_exited = false;

    loop {
        let socket_fd = backend.readable_fds()[0];

        // SAFETY: [Category 4 — Uninitialized memory] `fd_set` is a POD C
        // struct; `zeroed()` produces a valid instance. FD_ZERO/FD_SET below
        // populate it.
        let mut read_set: libc::fd_set = unsafe { std::mem::zeroed() };
        // SAFETY: [Category 8 — FFI] FD_ZERO clears, FD_SET adds stdin and the
        // socket fd. Both fds are below FD_SETSIZE (stdin=0, socket is a
        // UnixStream fd allocated by the kernel, well within FD_SETSIZE).
        unsafe {
            libc::FD_ZERO(&mut read_set);
            libc::FD_SET(stdin_fd, &mut read_set);
            libc::FD_SET(socket_fd, &mut read_set);
        }
        let max_fd = stdin_fd.max(socket_fd);
        let mut tv = libc::timeval {
            tv_sec: 1,
            tv_usec: 0,
        };

        // SAFETY: [Category 8 — FFI] `select()` polls stdin and the socket for
        // readability. `max_fd+1` is nfds, `read_set` is initialised, the
        // other sets are null, `&mut tv` is a valid 1-second timeout.
        let ret = unsafe {
            libc::select(
                max_fd + 1,
                &mut read_set,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut tv,
            )
        };

        if ret < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        // stdin → daemon
        // SAFETY: [Category 8 — FFI] `FD_ISSET` tests if stdin is in the
        // post-select `read_set`. `stdin_fd` and `read_set` are valid.
        if unsafe { libc::FD_ISSET(stdin_fd, &read_set) } {
            // SAFETY: [Category 8 — FFI] `read()` from stdin into `stdin_buf`.
            // `stdin_fd` is valid; `stdin_buf` is a 1024-byte stack array;
            // the pointer and length are within bounds.
            let n =
                unsafe { libc::read(stdin_fd, stdin_buf.as_mut_ptr() as *mut _, stdin_buf.len()) };
            if n > 0 {
                let data = &stdin_buf[..n as usize];
                if let Some(qpos) = data.iter().position(|&b| b == 0x11) {
                    if qpos > 0 {
                        let _ = backend.write_input(&data[..qpos]);
                    }
                    // Ctrl+Q detaches. Restore cooked terminal mode and, when
                    // the current session is still unnamed, prompt for a note
                    // so it stays identifiable in `aish -c`.
                    // SAFETY: tcsetattr restores `orig_termios` saved at attach.
                    unsafe {
                        libc::tcsetattr(stdin_fd, libc::TCSANOW, &orig_termios);
                    }
                    ctrl_q_detach_nudge(session_id);
                    break;
                }
                if data.len() == 1 && data[0] == 0x04 {
                    break;
                }
                if let Some(gpos) = data.iter().position(|&b| b == 0x07) {
                    if gpos > 0 {
                        let _ = backend.write_input(&data[..gpos]);
                    }
                    if !is_controller {
                        if backend.claim_input().is_err() {
                            write_stdout_raw(stdout_fd, "\r\n[aish] claim input failed.\r\n");
                        } else {
                            write_stdout_raw(
                                stdout_fd,
                                "\r\n[aish] input takeover requested; waiting for the controller to confirm...\r\n",
                            );
                        }
                    } else if data.len() > gpos + 1 {
                        let _ = backend.write_input(&data[gpos + 1..]);
                    }
                    continue;
                }
                if let Err(e) = backend.write_input(data) {
                    eprint!("\r\n[aish] write error: {}\r\n", e);
                    break;
                }
            } else if n == 0 {
                // EOF: terminal side is gone.
                break;
            } else if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                // EIO etc.: the pty master died (terminal closed). Without
                // this branch the select loop would spin exactly like the
                // crossterm bug this PR fixes. Detach through the normal
                // break path so the backend and termios are restored.
                eprintln!(
                    "\r\n[aish] terminal I/O error: {}",
                    std::io::Error::last_os_error()
                );
                break;
            }
        }

        // socket → stdout (with OSC scanning)
        // SAFETY: [Category 8 — FFI] `FD_ISSET` tests if the socket is in the
        // post-select `read_set`. `socket_fd` and `read_set` are valid.
        if unsafe { libc::FD_ISSET(socket_fd, &read_set) } {
            match backend.drain_events() {
                Ok(events) => {
                    let mut should_exit = false;
                    let mut osc_action: Option<String> = None;
                    for event in events {
                        match event {
                            aish_pty::PtyEvent::Output(bytes) => {
                                if bytes.is_empty() {
                                    continue;
                                }
                                let (clean, cmds) = osc.process(&bytes);
                                if !clean.is_empty() {
                                    had_output = true;
                                    // SAFETY: [Category 8 — FFI] `write()` to
                                    // stdout. `stdout_fd` is valid; `clean`
                                    // is a Vec whose buffer is valid.
                                    unsafe {
                                        libc::write(
                                            stdout_fd,
                                            clean.as_ptr() as *const _,
                                            clean.len(),
                                        );
                                    }
                                }
                                // Ignore OSC commands while draining scrollback
                                // (the first drain_events after attach/switch).
                                if !skip_osc_commands {
                                    for cmd in cmds {
                                        osc_action = Some(cmd);
                                    }
                                }
                            }
                            aish_pty::PtyEvent::Control(evt) => {
                                if matches!(evt, aish_pty::BackendControlEvent::ShellExiting { .. })
                                {
                                    should_exit = true;
                                    shell_exited = true;
                                }
                            }
                            aish_pty::PtyEvent::RoleNotice(role, message) => {
                                handle_role_notice(
                                    &mut backend,
                                    role,
                                    message,
                                    &mut auto_claim_pending,
                                    &mut is_controller,
                                    stdout_fd,
                                );
                            }
                            aish_pty::PtyEvent::TakeoverRequest(req) => {
                                prompt_local_takeover(&mut backend, &req, stdin_fd, stdout_fd);
                            }
                        }
                    }

                    // First drain after attach/switch consumed all buffered
                    // scrollback — re-enable OSC command extraction and clear
                    // any partial OSC bytes the scanner may have buffered.
                    if skip_osc_commands {
                        skip_osc_commands = false;
                        osc.clear();
                    }

                    // Handle OSC command (session switch/new/detach)
                    if let Some(action) = osc_action {
                        match handle_osc_action(
                            &mut backend,
                            &action,
                            &mut rows,
                            &mut cols,
                            stdout_fd,
                            launch_config,
                        ) {
                            OscResult::Continue => {
                                // Clear scanner buffer after switch
                                osc.clear();
                                // Ignore OSC from the next drain (scrollback
                                // replay of the newly-attached session).
                                skip_osc_commands = true;
                                // The new backend starts its own role
                                // negotiation; auto-claim if the target
                                // session has no live controller.
                                is_controller = false;
                                auto_claim_pending =
                                    session_needs_input_claim(backend.session_id());
                                // Trigger prompt redraw in new session
                                use aish_pty::PtyBackend;
                                let _ = backend.write_input(b"\n");
                            }
                            OscResult::Exit => break,
                        }
                    }

                    if should_exit {
                        break;
                    }
                }
                Err(e) => {
                    eprint!("\r\n\x1b[31m[aish] connection lost: {}\x1b[0m\r\n", e);
                    break;
                }
            }
        }

        if !backend.is_running() {
            break;
        }

        // Terminal resize polling
        let (cur_rows, cur_cols) = get_terminal_size();
        if cur_rows != rows || cur_cols != cols {
            rows = cur_rows;
            cols = cur_cols;
            let _ = backend.resize(rows, cols);
        }
    }

    let _ = backend.detach();
    // SAFETY: [Category 8 — FFI] `tcsetattr` restores the original terminal
    // attributes saved at attach time. `stdin_fd` is valid.
    unsafe {
        libc::tcsetattr(stdin_fd, libc::TCSANOW, &orig_termios);
    }
    // Only show the reattach hint when the session is actually still alive
    // (Ctrl+Q/Ctrl+D detach). When the inner shell typed `exit`, the daemon
    // sends EXIT_NOTICE which sets running=false — nothing to reattach to.
    if !shell_exited && backend.is_running() {
        eprintln!("\x1b[32m[aish] {}\x1b[0m", aish_i18n::t("cli.detach_hint"));
    }
    // The inner shell exited during the live loop: apply the same
    // blank-screen rule as the initial drain — success only if output
    // was actually shown, otherwise let the caller fall back.
    if shell_exited {
        return had_output;
    }
    true
}

/// Ctrl+Q detach nudge: when the current session has no user note, prompt for
/// one so it stays identifiable in `aish -c` after detach. Enter saves &
/// detaches; Esc (or an empty submit) detaches without naming. The caller
/// must restore cooked terminal mode first so the panel can render.
fn ctrl_q_detach_nudge(session_id: &str) {
    use aish_i18n::t;
    use aish_ui::{ChoiceOutcome, ChoicePanel, PanelOutcome, PanelRuntime};

    let needs_note = aish_pty::discover_sessions()
        .into_iter()
        .find(|s| s.session_id == session_id)
        .map(|s| s.name.as_deref().unwrap_or("").trim().is_empty())
        .unwrap_or(false);
    if !needs_note {
        return;
    }

    let panel = ChoicePanel::new(
        t("shell.live_sessions.exit_no_note_title"),
        t("shell.live_sessions.exit_no_note_hint"),
        Vec::new(),
    )
    .with_custom_label(t("shell.live_sessions.rename_input_label"))
    .with_allow_cancel(true)
    .with_allow_empty_custom_input(true)
    .with_footer(t("shell.live_sessions.exit_no_note_footer"));

    if let Ok(PanelOutcome::Submitted(ChoiceOutcome::CustomInput(name))) =
        PanelRuntime::new().run(panel)
    {
        if !name.trim().is_empty() {
            let _ = aish_pty::rename_session(session_id, &name);
        }
    }
}

/// Result of OSC action handling.
enum OscResult {
    Continue,
    Exit,
}

/// Handle an OSC 5151 command by switching/creating/detaching sessions.
/// Strategy: connect to new session FIRST, then detach old — so failures
/// don't leave the user disconnected.
fn handle_osc_action(
    backend: &mut aish_pty::AttachedBackend,
    action: &str,
    rows: &mut u16,
    cols: &mut u16,
    stdout_fd: i32,
    launch_config: &PtyDaemonLaunchConfig,
) -> OscResult {
    if action == "detach" {
        return OscResult::Exit;
    }

    if action == "new" {
        eprint!("\r\n\x1b[32m[aish] Creating new session...\x1b[0m\r\n");
        let cwd = std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let info = match spawn_pty_daemon(&cwd, launch_config) {
            Ok(info) => info,
            Err(e) => {
                eprint!(
                    "\r\n\x1b[31m[aish] Spawn failed: {} — staying on current session.\x1b[0m\r\n",
                    e
                );
                return OscResult::Continue;
            }
        };
        let new_backend = match aish_pty::AttachedBackend::attach(
            std::path::Path::new(&info.socket_path),
            &info.session_id,
            *rows,
            *cols,
        ) {
            Ok(b) => b,
            Err(e) => {
                eprint!(
                    "\r\n\x1b[31m[aish] Attach failed: {} — staying on current session.\x1b[0m\r\n",
                    e
                );
                return OscResult::Continue;
            }
        };
        // Success — switch over: detach old (ignore errors), assign new
        let _ = backend.detach();
        // SAFETY: [Category 8 — FFI] `write()` clears the terminal screen.
        // `stdout_fd` is valid; the byte slice is a static literal (7 bytes).
        unsafe {
            libc::write(stdout_fd, b"\x1b[2J\x1b[H".as_ptr() as *const _, 7);
        }
        *backend = new_backend;
        return OscResult::Continue;
    }

    if let Some(target_id) = action.strip_prefix("switch:") {
        // Find target BEFORE detaching
        let sessions = aish_pty::discover_sessions();
        let target = match sessions
            .iter()
            .find(|s| s.session_id == target_id || s.session_id.starts_with(target_id))
        {
            Some(t) => t,
            None => {
                eprint!(
                    "\r\n\x1b[31m[aish] Session {} not found — staying on current.\x1b[0m\r\n",
                    target_id
                );
                return OscResult::Continue;
            }
        };
        // Attach to target FIRST
        let new_backend = match aish_pty::AttachedBackend::attach(
            &target.socket_path,
            &target.session_id,
            *rows,
            *cols,
        ) {
            Ok(b) => b,
            Err(e) => {
                eprint!(
                    "\r\n\x1b[31m[aish] Attach failed: {} — staying on current.\x1b[0m\r\n",
                    e
                );
                return OscResult::Continue;
            }
        };
        // Success — switch over
        let _ = backend.detach();
        // SAFETY: [Category 8 — FFI] `write()` clears the terminal screen.
        // `stdout_fd` is valid; the byte slice is a static literal (7 bytes).
        unsafe {
            libc::write(stdout_fd, b"\x1b[2J\x1b[H".as_ptr() as *const _, 7);
        }
        eprint!(
            "\r\n\x1b[32m[aish] Switched to session {}.\x1b[0m\r\n",
            target_id
        );
        *backend = new_backend;
        return OscResult::Continue;
    }

    OscResult::Continue
}

/// Scanner for OSC 5151 escape sequences in PTY output.
/// Strips the sequences and extracts embedded commands.
struct OscScanner {
    pending: Vec<u8>,
}

impl OscScanner {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.pending.clear();
    }

    /// Process a chunk of output bytes. Returns (clean_bytes, osc_commands).
    fn process(&mut self, data: &[u8]) -> (Vec<u8>, Vec<String>) {
        let mut buf = Vec::with_capacity(self.pending.len() + data.len());
        buf.extend_from_slice(&self.pending);
        buf.extend_from_slice(data);
        self.pending.clear();

        let mut clean = Vec::with_capacity(buf.len());
        let mut commands = Vec::new();
        let mut i = 0;
        let prefix = b"\x1b]5151;";

        while i < buf.len() {
            if i + prefix.len() <= buf.len() && &buf[i..i + prefix.len()] == prefix {
                // Found OSC 5151 start, find terminator
                let op_start = i + prefix.len();
                let mut found = None;
                for j in op_start..buf.len() {
                    if buf[j] == 0x07 {
                        found = Some((j, 1));
                        break;
                    }
                    if j + 1 < buf.len() && buf[j] == 0x1b && buf[j + 1] == b'\\' {
                        found = Some((j, 2));
                        break;
                    }
                }
                if let Some((end, term_len)) = found {
                    let op = String::from_utf8_lossy(&buf[op_start..end]).to_string();
                    commands.push(op);
                    i = end + term_len;
                } else {
                    // Incomplete — save for next chunk
                    self.pending = buf[i..].to_vec();
                    break;
                }
            } else {
                clean.push(buf[i]);
                i += 1;
            }
        }

        (clean, commands)
    }
}
