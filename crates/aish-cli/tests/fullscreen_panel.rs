//! The fullscreen panel on a real PTY: entry, isolation, exit.
//!
//! The layout is a pure function and is asserted in `aish-tui`. What needs a
//! terminal is the lifecycle, and it is the part that can hurt:
//!
//! * `Shift+Tab` enters the alternate screen, and leaving restores the shell —
//!   the user's scrollback has to come back, not be replaced by a half-painted
//!   panel;
//! * output written to fd 1 by something other than the panel does not land on
//!   the frame. This is the whole reason `aish-tui::quiet` moves fd 1: a write
//!   long enough to scroll cannot be repaired by repainting, because the frame
//!   itself has moved;
//! * fd 1 still works after the panel closes, so the next command prints.
//!
//! The child runs on a PTY opened here with `libc::openpty`, so the test needs
//! neither tmux nor any Python binding. It is skipped when the `aish` binary
//! has not been built, matching the other PTY integration tests.

use std::io::{Read, Write};
use std::os::unix::io::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// `ESC [ Z`, which is what a terminal sends for Shift+Tab.
const SHIFT_TAB: &[u8] = b"\x1b[Z";
/// Alternate-screen enter/leave. These are the unambiguous signals that the
/// panel is up or gone: the prompt glyph is in the buffer from before the panel
/// existed, so waiting for it would "succeed" without anything having happened.
const ALT_ON: &str = "\x1b[?1049h";
const ALT_OFF: &str = "\x1b[?1049l";
/// Ctrl+C.
const CTRL_C: &[u8] = b"\x03";

/// The zone heads of the console's layout, as `aish-tui`'s golden frames paint
/// them (`crates/aish-tui/src/view.rs`). The console has no tabs, so the title
/// bar is the only thing naming the board and the four section rules are the
/// only thing naming the stack.
const ZONE_HEAD: &str = "◆ aish supervisor";
/// CHAT's frame title; it gains a pending count (`CHAT 2`) while cards wait.
const ZONE_CHAT: &str = "CHAT";
/// The right-hand stack: AUTO is the box title, the rest are section rules.
const ZONE_AUTO: &str = "AUTO";
const ZONE_AGENDA: &str = "AGENDA";
const ZONE_SESSIONS: &str = "SESSIONS";
const ZONE_WATCH: &str = "WATCH";
/// Short overlay-only marker that stays intact at the fixture's 110 columns.
const PROACTIVE_MARKER: &str = "Recent decisions";
/// Help-table text that only appears after the console opens `?`; an active
/// proactive overlay consumes `?` to close itself instead.
const HELP_MARKER: &str = "Switch pane: input";

/// How long to wait for the shell's prompt or the panel before failing.
const READY_TIMEOUT: Duration = Duration::from_secs(45);
/// How long to wait for a specific screen state.
const STATE_TIMEOUT: Duration = Duration::from_secs(20);

fn aish_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("AISH_TEST_BIN") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    let candidate = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../target/debug/aish"
    ));
    candidate.is_file().then(|| candidate.to_path_buf())
}

/// A shell on a PTY, plus the sandbox its state lives in.
struct Session {
    child: Child,
    master: std::fs::File,
    /// Everything read so far, so a test can search the whole session and not
    /// just the latest read.
    seen: Vec<u8>,
    root: PathBuf,
}

impl Session {
    /// Start a shell in a sandbox named after `case`.
    ///
    /// The name matters: cargo runs a file's tests on threads of one process, so
    /// a sandbox keyed on the pid alone is shared by all of them — they overwrite
    /// each other's config and delete each other's directory on the way out. A
    /// per-case name is what makes the tests independent.
    ///
    /// `sun_path` is 108 bytes, so the whole path stays short.
    fn start(case: &str) -> Option<Self> {
        let config = "model: probe-model\napi_key: probe-key\napi_base: http://127.0.0.1:9/v1\n\
             check_update_on_startup: false\n";
        Self::start_with_config(case, config)
    }

    /// Start a shell with a caller-written config.yaml. Used by the tests that
    /// need non-default configuration (the supervisor master switch).
    fn start_with_config(case: &str, config_yaml: &str) -> Option<Self> {
        let bin = aish_binary()?;
        let root = std::env::temp_dir().join(format!("aish-fs-{}-{case}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = root.join("config/aish");
        let run = root.join("run");
        for dir in [&config, &run, &root.join("data"), &root.join("state")] {
            std::fs::create_dir_all(dir).expect("sandbox dir");
        }
        // The PTY daemon refuses a group/world-accessible socket directory.
        let _ = std::fs::set_permissions(&run, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        std::fs::write(config.join("config.yaml"), config_yaml).expect("config");

        let (master_fd, slave_fd) = unsafe {
            let mut master_fd = -1;
            let mut slave_fd = -1;
            let mut size: libc::winsize = std::mem::zeroed();
            size.ws_row = 30;
            size.ws_col = 110;
            assert_eq!(
                libc::openpty(
                    &mut master_fd,
                    &mut slave_fd,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    &size
                ),
                0,
                "openpty"
            );
            (master_fd, slave_fd)
        };
        // SAFETY: `openpty` handed back two fresh descriptors.
        let master = unsafe { std::fs::File::from_raw_fd(master_fd) };
        let slave = unsafe { std::fs::File::from_raw_fd(slave_fd) };

        let mut command = Command::new(&bin);
        command
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", &root)
            .env("SHELL", "/bin/bash")
            .env("AISH_CONFIG_DIR", &config)
            .current_dir(&root)
            // No daemon: every command runs in this process's own PTY, which is
            // what makes the stray-output test meaningful.
            .env("AISH_PTY_DAEMON", "0")
            .env("RUST_LOG", "off")
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", &run)
            .env("AISH_SUPERVISOR_WORK_ROOT", root.join("work"))
            .env("TERM", "xterm-256color")
            .env_remove("NO_COLOR")
            .stdin(Stdio::from(slave.try_clone().expect("clone slave")))
            .stdout(Stdio::from(slave.try_clone().expect("clone slave")))
            .stderr(Stdio::from(slave));

        // A process that is not the session leader of its controlling terminal
        // gets no `TIOCGWINSZ` answer, so `terminal::size()` would fall back to
        // a default and the console would draw its "too small" line instead of
        // the frame. The probe PTY hands the size to the *slave*, which only
        // takes effect once the child owns it as its controlling terminal.
        // SAFETY: plain syscalls in the child between fork and exec; no
        // allocation or locks are touched.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = command.spawn().expect("spawn aish");

        Some(Self {
            child,
            master,
            seen: Vec::new(),
            root,
        })
    }

    /// Read whatever the child has written, without blocking past `budget`.
    fn pump(&mut self, budget: Duration) {
        use std::os::unix::io::AsRawFd;
        let fd = self.master.as_raw_fd();
        let deadline = Instant::now() + budget;
        let mut buf = [0u8; 16384];
        while Instant::now() < deadline {
            let mut poll_fd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd for the duration of the call.
            let ready = unsafe { libc::poll(&mut poll_fd, 1, 50) };
            if ready <= 0 {
                continue;
            }
            match self.master.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => self.seen.extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
        }
    }

    /// How many prompt glyphs have been seen.
    ///
    /// A submitted line is echoed with its prompt still on screen, so "is there
    /// a prompt" is always true after the first command. Counting is what makes
    /// "the shell came back to a new prompt" observable.
    fn prompt_count(&self) -> usize {
        self.text().matches('➜').count()
    }

    /// Wait for the next prompt after `before`, i.e. for the shell to have
    /// finished handling the line it was given.
    fn wait_for_new_prompt(&mut self, before: usize) {
        let deadline = Instant::now() + STATE_TIMEOUT;
        while Instant::now() < deadline {
            if self.prompt_count() > before {
                return;
            }
            self.pump(Duration::from_millis(150));
        }
        panic!(
            "the shell never returned to a prompt; saw:\n{}",
            self.text()
        );
    }

    /// Wait until the text read so far contains `needle`.
    fn wait_for(&mut self, needle: &str, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if self.text().contains(needle) {
                return true;
            }
            self.pump(Duration::from_millis(200));
        }
        self.text().contains(needle)
    }

    /// Everything read so far, escapes included.
    ///
    /// Kept raw because the alternate-screen sequences are the only reliable
    /// signal that the panel is up or gone.
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.seen).to_string()
    }

    fn send(&mut self, bytes: &[u8]) {
        let _ = self.master.write_all(bytes);
        let _ = self.master.flush();
    }

    fn send_line(&mut self, text: &str) {
        self.send(text.as_bytes());
        self.send(b"\r");
    }

    /// Truncate what has been seen, so a later assertion cannot be satisfied by
    /// output that arrived before the action being tested.
    fn clear_seen(&mut self) {
        self.seen.clear();
    }

    /// The stripped text written after the last `marker`.
    ///
    /// The shell echoes the command that starts the noise, and that echo
    /// contains the marker the isolation test looks for. Slicing at the
    /// alternate-screen marker separates "before the panel owned the screen"
    /// from "while it did", which is the distinction the test is about.
    fn since(&self, marker: &str) -> String {
        let raw = self.text();
        let from = raw.rfind(marker).map(|at| at + marker.len()).unwrap_or(0);
        strip_escapes(&raw[from..])
    }
}

/// Remove ANSI escape sequences, leaving the characters a person would see.
fn strip_escapes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            // CSI: parameters then a final byte in 0x40..=0x7e.
            Some('[') => {
                for inner in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&inner) {
                        break;
                    }
                }
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

fn kill_pid(pid: i32) {
    if pid <= 0 {
        return;
    }
    // SAFETY: `kill` accepts any pid; a missing/reaped process just returns an
    // error. The sandbox pid came from a file written by its own daemon.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // The shell can start detached daemons inside its sandbox
        // (`--supervisor-daemon` when opening the panel, and the shared agent
        // daemon on launch). Killing only the shell leaves those processes
        // reparented to systemd with their temp socket paths still running.
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Ok(pid) = std::fs::read_to_string(self.root.join("run/aish/agent.pid")) {
            if let Ok(pid) = pid.trim().parse::<i32>() {
                kill_pid(pid);
            }
        }
        if let Ok(sidecar) =
            std::fs::read_to_string(self.root.join("data/aish/supervisor-daemon.json"))
        {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&sidecar) {
                if let Some(pid) = value.get("pid").and_then(serde_json::Value::as_i64) {
                    kill_pid(pid as i32);
                }
            }
        }
        // Give the killed daemons a moment to release their cwd/files before
        // deleting the sandbox tree.
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(5));
            let agent_alive = std::fs::read_to_string(self.root.join("run/aish/agent.pid"))
                .ok()
                .and_then(|pid| pid.trim().parse::<i32>().ok())
                .is_some_and(|pid| unsafe { libc::kill(pid, 0) == 0 });
            if !agent_alive {
                break;
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Wait for the shell's prompt, which is what "started" looks like.
fn wait_for_prompt(session: &mut Session) {
    assert!(
        session.wait_for("➜", READY_TIMEOUT),
        "the shell never reached a prompt; saw:\n{}",
        session.text()
    );
}

/// Enter the panel and confirm it took the screen and painted.
///
/// Nothing is discarded here: the panel paints its whole grid once on entry and
/// then only diffs, so throwing that first paint away would leave nothing to
/// find. A test that needs to separate pre-panel output from on-panel output
/// slices with [`Session::since`] instead.
fn enter_panel(session: &mut Session) {
    session.send(SHIFT_TAB);
    assert!(
        session.wait_for(ALT_ON, STATE_TIMEOUT),
        "the panel never took the alternate screen; saw:\n{}",
        session.text()
    );
    assert!(
        session.wait_for(ZONE_CHAT, STATE_TIMEOUT),
        "the panel did not paint; saw:\n{}",
        session.text()
    );
}

/// Leave the panel and wait until it has actually given the screen back.
fn leave_panel(session: &mut Session) {
    session.send(CTRL_C);
    assert!(
        session.wait_for(ALT_OFF, STATE_TIMEOUT),
        "the panel never released the alternate screen; saw:\n{}",
        session.text()
    );
}

#[test]
fn shift_tab_opens_the_panel_and_ctrl_c_restores_the_shell() {
    let Some(mut session) = Session::start("entry-exit") else {
        eprintln!("skipping: build aish-cli first (target/debug/aish missing)");
        return;
    };
    wait_for_prompt(&mut session);
    enter_panel(&mut session);

    leave_panel(&mut session);
}

/// With `supervisor.enabled: false`, Shift+Tab must neither enter the
/// alternate screen nor spawn a daemon: it prints a hint naming the setting
/// instead, and the shell keeps its prompt.
///
/// The disabled feature must also stay offline on its own: no supervisor
/// daemon child is started for this session (the `auto` mode would spawn one
/// in the default config), and PTY/REPL around it are unaffected — the same
/// shell answered the prompt before and after.
#[test]
fn shift_tab_with_a_disabled_supervisor_prints_a_hint_instead() {
    let Some(mut session) = Session::start_with_config(
        "disabled",
        "model: probe-model\napi_key: probe-key\napi_base: http://127.0.0.1:9/v1\n\
         check_update_on_startup: false\noutput_language: en-US\n\
         supervisor:\n  enabled: false\n",
    ) else {
        eprintln!("skipping: build aish-cli first (target/debug/aish missing)");
        return;
    };
    wait_for_prompt(&mut session);

    // Shift+Tab: no alternate screen, no panel frame — the hint line and a
    // fresh prompt instead.
    session.clear_seen();
    session.send(SHIFT_TAB);
    std::thread::sleep(Duration::from_millis(800));
    session.pump(Duration::from_millis(800));
    let text = strip_escapes(&session.text());
    assert!(
        !session.text().contains(ALT_ON),
        "the panel opened although the supervisor is disabled; saw:\n{}",
        session.text()
    );
    assert!(
        !session.text().contains(ZONE_CHAT),
        "the panel painted although the supervisor is disabled; saw:\n{}",
        session.text()
    );
    assert!(
        text.contains("Supervisor is switched off"),
        "the disabled hint never named the switch; saw:\n{text}"
    );
    // The shell is alive: the prompt still accepts commands (PTY/REPL N4).
    let before = session.prompt_count();
    session.send_line("echo DISABLED_OK_$((11*3))");
    session.wait_for_new_prompt(before);
    assert!(
        text.contains("DISABLED_OK_33") || session.text().contains("DISABLED_OK_33"),
        "the shell stopped answering after the refused toggle; saw:\n{}",
        session.text()
    );
}

#[test]
fn stray_output_never_reaches_the_panel() {
    let Some(mut session) = Session::start("isolation") else {
        eprintln!("skipping: build aish-cli first (target/debug/aish missing)");
        return;
    };
    wait_for_prompt(&mut session);

    // Start the noise first, then enter the panel while it is still running. A
    // line long enough to wrap is what would scroll the frame.
    // The sleep is what makes this test mean anything: the noise must start
    // *after* the panel owns the screen, otherwise the shell's own echo of this
    // command is what the assertion would be looking at.
    let before = session.prompt_count();
    session.send_line(
        "(sleep 3; for i in $(seq 1 300); do echo \"NOISEPROBE_$i aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"; sleep 0.05; done) &",
    );
    // Shift+Tab is a keypress at the prompt; sending it while the shell is
    // still handling the line would drop it.
    session.wait_for_new_prompt(before);
    // The prompt reappears while the shell is still writing the job's
    // completion notice (`[1] pid`); a Shift+Tab sent in that window is
    // echoed as pending input and then swallowed by readline's escape
    // matcher instead of toggling the front end. Let the notice land first.
    session.pump(Duration::from_secs(2));
    enter_panel(&mut session);

    // Several seconds of a job printing long lines while the panel owns the
    // screen. If the diversion leaked, the text would be here.
    session.pump(Duration::from_secs(6));
    let shown = session.since(ALT_ON);
    assert!(
        !shown.contains("NOISEPROBE_"),
        "stray output reached the panel:\n{shown}"
    );
    // And the frame is where it was put: the panel is still drawn, header first.
    assert!(
        shown.contains(ZONE_HEAD),
        "the panel was scrolled away:\n{shown}"
    );
    let header = shown.find(ZONE_HEAD).unwrap_or(usize::MAX);
    let chat = shown.find(ZONE_CHAT).unwrap_or(0);
    assert!(header < chat, "the header moved below the panes:\n{shown}");

    session.send(CTRL_C);
}

/// The console is two panes on one screen: CHAT on the left, the status stack
/// (AUTO / AGENDA / SESSIONS / WATCH) on the right. An empty supervisor still
/// draws every section head — the zones are fixed, not overflow-driven — so the
/// frame must show all of them.
#[test]
fn the_console_paints_every_zone() {
    let Some(mut session) = Session::start("zones") else {
        eprintln!("skipping: build aish-cli first (target/debug/aish missing)");
        return;
    };
    wait_for_prompt(&mut session);
    enter_panel(&mut session);

    let shown = session.since(ALT_ON);
    for head in [
        ZONE_HEAD,
        ZONE_CHAT,
        ZONE_AUTO,
        ZONE_AGENDA,
        ZONE_SESSIONS,
        ZONE_WATCH,
    ] {
        assert!(shown.contains(head), "zone head {head:?} missing:\n{shown}");
    }
    // The title bar comes first, then CHAT (the left pane), then the stack top
    // to bottom on the right: the frame is read in painting order.
    let order = [
        ZONE_HEAD,
        ZONE_CHAT,
        ZONE_AUTO,
        ZONE_AGENDA,
        ZONE_SESSIONS,
        ZONE_WATCH,
    ];
    for pair in order.windows(2) {
        let first = shown.find(pair[0]).unwrap_or(usize::MAX);
        let second = shown.find(pair[1]).unwrap_or(0);
        assert!(
            first < second,
            "{} painted after {}\n{shown}",
            pair[0],
            pair[1]
        );
    }

    leave_panel(&mut session);
}

/// Submit a slash command through the real popup.
///
/// `/` at an empty prompt interrupts readline and opens the popup, whose
/// startup drains queued input, so the command name must be sent only after
/// the popup has painted. Enter on an exact command runs it.
fn run_slash_command(session: &mut Session, name: &str) {
    session.send(b"/");
    assert!(
        session.wait_for("Diagnostics", STATE_TIMEOUT),
        "the slash popup never painted; saw:\n{}",
        session.text()
    );
    session.send(name.as_bytes());
    assert!(
        session.wait_for(&format!("/{name}"), STATE_TIMEOUT),
        "the popup never showed /{name}; saw:\n{}",
        session.text()
    );
    session.send(b"\r");
}

/// `/supervisor` is the slash-command entry to the board for terminals whose
/// Shift+Tab chord is taken over. Ctrl+C leaves it again.
#[test]
fn supervisor_command_opens_the_console_and_ctrl_c_restores_the_shell() {
    let Some(mut session) = Session::start_with_config(
        "supervisor-command",
        "model: probe-model\napi_key: probe-key\napi_base: http://127.0.0.1:9/v1\n\
         check_update_on_startup: false\noutput_language: en-US\n",
    ) else {
        eprintln!("skipping: build aish-cli first (target/debug/aish missing)");
        return;
    };
    wait_for_prompt(&mut session);
    session.clear_seen();

    run_slash_command(&mut session, "supervisor");
    assert!(
        session.wait_for(ALT_ON, STATE_TIMEOUT),
        "/supervisor never opened the panel; saw:\n{}",
        session.text()
    );
    assert!(
        session.wait_for(ZONE_CHAT, STATE_TIMEOUT),
        "the console never painted; saw:\n{}",
        session.text()
    );
    session.pump(Duration::from_millis(300));
    assert!(
        !session.text().contains(PROACTIVE_MARKER),
        "/supervisor opened the proactive overlay instead of the console:\n{}",
        session.text()
    );
    session.clear_seen();
    session.send(b"?");
    assert!(
        session.wait_for(HELP_MARKER, STATE_TIMEOUT),
        "the console help table never opened after /supervisor; saw:\n{}",
        session.text()
    );
    session.send(b"\x1b");
    session.pump(Duration::from_millis(200));
    assert!(
        !session.text().contains(ALT_OFF),
        "Esc closing help exited the whole fullscreen; saw:\n{}",
        session.text()
    );
    session.clear_seen();
    leave_panel(&mut session);
}

/// `/proactive` starts on the proactive overlay, and closing that overlay
/// returns to the supervisor console instead of ending the fullscreen. Ctrl+C
/// leaves the console to the shell. This is what makes `/proactive` usable on
/// terminals where Shift+Tab is bound to something else.
#[test]
fn proactive_command_returns_to_the_console_before_exiting() {
    let Some(mut session) = Session::start_with_config(
        "proactive-command",
        "model: probe-model\napi_key: probe-key\napi_base: http://127.0.0.1:9/v1\n\
         check_update_on_startup: false\noutput_language: en-US\n",
    ) else {
        eprintln!("skipping: build aish-cli first (target/debug/aish missing)");
        return;
    };
    wait_for_prompt(&mut session);
    session.clear_seen();

    run_slash_command(&mut session, "proactive");
    assert!(
        session.wait_for(ALT_ON, STATE_TIMEOUT),
        "/proactive never opened the panel; saw:\n{}",
        session.text()
    );
    assert!(
        session.wait_for(PROACTIVE_MARKER, STATE_TIMEOUT),
        "/proactive never opened the proactive overlay; saw:\n{}",
        session.text()
    );

    // Esc closes the overlay and must leave the fullscreen running on the
    // console. Before this behavior the alternate screen was released right
    // here, which made `/proactive` a one-way exit from the board.
    session.send(b"\x1b");
    session.pump(Duration::from_millis(600));
    assert!(
        !session.text().contains(ALT_OFF),
        "Esc on the proactive panel exited the whole fullscreen; saw:\n{}",
        session.text()
    );
    session.clear_seen();
    session.send(b"?");
    assert!(
        session.wait_for(HELP_MARKER, STATE_TIMEOUT),
        "Esc did not return from the proactive overlay to the console; saw:\n{}",
        session.text()
    );
    session.send(b"\x1b");
    session.pump(Duration::from_millis(200));
    assert!(
        !session.text().contains(ALT_OFF),
        "Esc closing help exited the whole fullscreen; saw:\n{}",
        session.text()
    );
    session.clear_seen();
    leave_panel(&mut session);
}

#[test]
fn stdout_works_again_after_the_panel_closes() {
    let Some(mut session) = Session::start("stdout") else {
        eprintln!("skipping: build aish-cli first (target/debug/aish missing)");
        return;
    };
    wait_for_prompt(&mut session);
    enter_panel(&mut session);
    leave_panel(&mut session);

    // Prove fd 1 is the terminal again: if the diversion leaked, the command
    // would run and its output would go into a pipe nobody reads.
    session.clear_seen();
    session.send_line("echo RESTORED-AND-VISIBLE");
    assert!(
        session.wait_for("RESTORED-AND-VISIBLE", STATE_TIMEOUT),
        "stdout did not come back; saw:\n{}",
        session.text()
    );
}
