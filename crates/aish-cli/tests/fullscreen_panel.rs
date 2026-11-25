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
        std::fs::write(
            config.join("config.yaml"),
            "model: probe-model\napi_key: probe-key\napi_base: http://127.0.0.1:9/v1\n\
             check_update_on_startup: false\n",
        )
        .expect("config");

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

        let child = Command::new(&bin)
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
            .stderr(Stdio::from(slave))
            .spawn()
            .expect("spawn aish");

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

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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
        session.wait_for("TICKETS", STATE_TIMEOUT),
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
        shown.contains("TICKETS"),
        "the panel was scrolled away:\n{shown}"
    );
    let header = shown.find("aish").unwrap_or(usize::MAX);
    let tabs = shown.find("TICKETS").unwrap_or(0);
    assert!(header < tabs, "the header moved below the tabs:\n{shown}");

    session.send(CTRL_C);
}

/// The dashboard is three zones on the TICKETS tab: the ticket list on top,
/// the selected ticket's detail bottom-left and its live output bottom-right.
/// An empty supervisor still draws the section heads — the zones are fixed,
/// not overflow-driven, so the frame must show all three.
#[test]
fn the_dashboard_paints_all_three_zones() {
    let Some(mut session) = Session::start("zones") else {
        eprintln!("skipping: build aish-cli first (target/debug/aish missing)");
        return;
    };
    wait_for_prompt(&mut session);
    enter_panel(&mut session);

    let shown = session.since(ALT_ON);
    for head in ["TICKETS", "DETAIL", "OUTPUT · live"] {
        assert!(shown.contains(head), "zone head {head:?} missing:\n{shown}");
    }
    // The deck hangs below the list: DETAIL and OUTPUT live after the last
    // list row in the painted order.
    let list = shown.find("TICKETS").unwrap_or(0);
    let detail = shown.find("DETAIL").unwrap_or(usize::MAX);
    assert!(detail > list, "the deck drew above the list:\n{shown}");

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
