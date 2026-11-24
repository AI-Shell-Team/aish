//! End-to-end tests for the resident supervisor daemon: a real `aish
//! --supervisor-daemon` process, a real socket, the real protocol.
//!
//! These are the T2 layer of docs/supervisor-daemon.md §8: they run the
//! shipped binary against a temp sandbox, so everything from socket binding
//! to store persistence is exercised. What they do not do is call a model —
//! tasks are dispatched and stopped before any worker turn can make
//! progress, and the built-in worker's failures (a fake endpoint) are
//! themselves part of the assertions.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a test waits for the daemon socket to appear.
const READY_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Serializes the daemon tests: each spawns real processes that bind sockets
/// and share the machine's clock; two at once can starve a readiness window.
/// A file lock keeps them one-at-a-time without #[ignore].
static SERIAL: Mutex<()> = Mutex::new(());

/// A daemon on a temp sandbox, killed (and shut down) on drop.
struct Daemon {
    child: Child,
    socket: PathBuf,
    root: PathBuf,
}

impl Daemon {
    /// Start `aish --supervisor-daemon` in a fresh sandbox.
    fn start(case: &str) -> Self {
        let bin = aish_binary();
        let root = std::env::temp_dir().join(format!("aish-sv-{}-{case}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = root.join("config/aish");
        let run = root.join("run");
        for dir in [
            &config,
            &run,
            &root.join("data"),
            &root.join("state"),
            &root.join("work"),
        ] {
            std::fs::create_dir_all(dir).expect("sandbox dirs");
        }
        // The socket dir must be private: the daemon refuses a group/world
        // accessible XDG_RUNTIME_DIR (same rule the PTY daemon enforces).
        std::fs::set_permissions(&run, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("run perms");
        std::fs::write(
            config.join("config.yaml"),
            "model: probe-model\napi_key: probe-key\napi_base: http://127.0.0.1:9/v1\n\
             check_update_on_startup: false\n",
        )
        .expect("config");
        let socket = run.join("supervisor.sock");
        let child = Command::new(&bin)
            .arg("--supervisor-daemon")
            .arg("--supervisor-socket")
            .arg(&socket)
            .env("AISH_SUPERVISOR_WORK_ROOT", root.join("work"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", &run)
            .env("RUST_LOG", "off")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(root.join("daemon.log")).expect("log"))
            .current_dir(&root)
            .process_group(0)
            .spawn()
            .expect("spawn daemon");
        let daemon = Self {
            child,
            socket,
            root,
        };
        daemon.wait_ready();
        daemon
    }

    /// Poll until the socket answers Ping (or time out).
    fn wait_ready(&self) {
        let deadline = Instant::now() + READY_TIMEOUT;
        while Instant::now() < deadline {
            if let Ok(mut client) = Client::connect(&self.socket) {
                if client.ping() {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        panic!(
            "daemon never became ready at {:?}; child exited: {:?}; log: {}",
            self.socket,
            // SAFETY: WNOHANG waitpid is non-destructive liveness probing.
            if unsafe { libc::waitpid(self.child.id() as i32, std::ptr::null_mut(), libc::WNOHANG) }
                == 0
            {
                "alive"
            } else {
                "exited"
            },
            std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default()
        );
    }

    fn client(&self) -> Client {
        Client::connect(&self.socket).expect("connect")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Before anything is cleaned: leave the log where a failing test can
        // print it (the root is removed below, so read it first).
        let log = std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default();
        if !log.is_empty() {
            eprintln!("daemon log [{}]: {log}", self.root.display());
        }
        // Best-effort clean shutdown, then SIGKILL the whole group so a hung
        // daemon cannot leak into the next test.
        if let Ok(mut client) = Client::connect(&self.socket) {
            client.shutdown();
        }
        // SAFETY: child's pid is valid until wait.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGKILL) };
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn aish_binary() -> PathBuf {
    if let Ok(explicit) = std::env::var("AISH_TEST_BIN") {
        return PathBuf::from(explicit);
    }
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../target/debug/aish"
    ))
}

/// A newline-JSON client, mirroring what the shell's DaemonClient does.
struct Client {
    stream: UnixStream,
}

impl Client {
    fn connect(socket: &Path) -> std::io::Result<Self> {
        let stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
        stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
        Ok(Self { stream })
    }

    fn call(&mut self, op: &str, args: serde_json::Value) -> serde_json::Value {
        // Unit variants (Ping/View/Shutdown) must not carry an `args` key:
        // serde's content-tagging rejects a map content on a unit variant.
        let req = if args.is_null() {
            serde_json::json!({ "op": op })
        } else {
            serde_json::json!({ "op": op, "args": args })
        };
        let request = serde_json::json!({ "id": "t", "req": req });
        self.stream
            .write_all(format!("{request}\n").as_bytes())
            .expect("write");
        self.stream.flush().ok();
        let mut reader = BufReader::new(self.stream.try_clone().expect("clone"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read");
        serde_json::from_str(line.trim_end()).expect("valid response")
    }

    fn ping(&mut self) -> bool {
        self.call("Ping", serde_json::Value::Null)["ok"] == "Yes"
    }

    fn view_rows(&mut self) -> Vec<serde_json::Value> {
        let response = self.call("View", serde_json::Value::Null);
        response["payload"]["rows"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn delegate(&mut self, id: &str, text: &str, thread: &str) {
        let trigger = serde_json::json!({
            "id": id, "kind": "UserAsk", "actor": "User",
            "text": text, "thread": thread, "at": 0,
        });
        let response = self.call("Delegate", serde_json::json!({ "trigger": trigger }));
        assert_eq!(response["ok"], "Yes", "delegate refused: {response}");
    }

    fn stop(&mut self, ticket: &str) {
        let response = self.call("Stop", serde_json::json!({ "ticket": ticket }));
        assert_eq!(response["ok"], "Yes", "stop refused: {response}");
    }

    fn shutdown(&mut self) {
        self.call("Shutdown", serde_json::Value::Null);
    }
}

fn wait_for(predicate: impl Fn() -> bool, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    predicate()
}

#[test]
fn delegate_view_reports_worker_output_tail() {
    let daemon = Daemon::start("output");
    let mut client = daemon.client();

    client.delegate("task-1", "probe task", "sess-1");
    let rows = wait_for(
        || {
            let mut c = daemon.client();
            c.view_rows()
                .iter()
                .any(|r| r["output_tail"].as_array().is_some_and(|t| !t.is_empty()))
        },
        Duration::from_secs(10),
    )
    .then(|| daemon.client().view_rows())
    .expect("row with output tail");
    let row = rows.iter().find(|r| r["id"] == "tk-task-1").expect("row");
    let tail: Vec<String> = row["output_tail"]
        .as_array()
        .expect("output_tail array")
        .iter()
        .map(|l| l.as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        tail.iter().any(|l| l.starts_with("[worker] start:")),
        "output tail must contain the worker start line: {tail:?}"
    );
    client.stop("tk-task-1");
}

#[test]
fn delegate_view_stop_flow_over_a_real_socket() {
    let daemon = Daemon::start("flow");
    let mut client = daemon.client();

    // A delegation creates a ticket the panel can see.
    client.delegate("task-1", "probe task", "sess-1");
    let rows = wait_for(
        || {
            let mut c = daemon.client();
            !c.view_rows().is_empty()
        },
        Duration::from_secs(5),
    )
    .then(|| daemon.client().view_rows())
    .expect("ticket appears");
    assert_eq!(rows[0]["id"], "tk-task-1");
    assert_eq!(rows[0]["title"], "probe task");

    // The built-in worker fails against the fake endpoint and the daemon
    // escalates through the ladder; either way the ticket never crashes the
    // daemon and stays addressable.
    let mut after = daemon.client();
    after.stop("tk-task-1");
    let rows = daemon.client().view_rows();
    let row = rows.iter().find(|r| r["id"] == "tk-task-1").expect("row");
    assert_eq!(row["stage"], "Ended");

    // A duplicate trigger is refused, not silently duplicated.
    let mut c = daemon.client();
    let request = serde_json::json!({
        "id": "t", "req": { "op": "Delegate", "args": { "trigger": {
            "id": "task-1", "kind": "UserAsk", "actor": "User",
            "text": "probe task", "thread": "sess-1", "at": 0,
        }}}
    });
    c.stream
        .write_all(format!("{request}\n").as_bytes())
        .unwrap();
    use std::io::BufRead;
    let mut line = String::new();
    BufReader::new(c.stream.try_clone().unwrap())
        .read_line(&mut line)
        .unwrap();
    let response: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
    assert_eq!(
        response["ok"], "No",
        "duplicate must be refused: {response}"
    );
}

#[test]
fn state_survives_a_daemon_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = std::env::temp_dir().join(format!("aish-sv-{}-restart", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let config = root.join("config/aish");
    let run = root.join("run");
    for dir in [
        &config,
        &run,
        &root.join("data"),
        &root.join("state"),
        &root.join("work"),
    ] {
        std::fs::create_dir_all(dir).expect("dirs");
    }
    std::fs::set_permissions(&run, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .expect("run perms");
    std::fs::write(
        config.join("config.yaml"),
        "model: probe-model\napi_key: probe-key\napi_base: http://127.0.0.1:9/v1\n\
         check_update_on_startup: false\n",
    )
    .unwrap();
    let socket = run.join("supervisor.sock");
    let bin = aish_binary();

    let spawn = || {
        Command::new(&bin)
            .arg("--supervisor-daemon")
            .arg("--supervisor-socket")
            .arg(&socket)
            .env("AISH_SUPERVISOR_WORK_ROOT", root.join("work"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", &run)
            .env("RUST_LOG", "off")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn")
    };
    let mut first = spawn();
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if Instant::now() > deadline {
            panic!("first daemon not ready");
        }
        if let Ok(mut c) = Client::connect(&socket) {
            if c.ping() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    // Delegate and let the daemon persist.
    {
        let mut c = Client::connect(&socket).unwrap();
        let trigger = serde_json::json!({
            "id": "keep-1", "kind": "UserAsk", "actor": "User",
            "text": "survive the restart", "thread": "sess-r", "at": 0,
        });
        let _ = c.call("Delegate", serde_json::json!({ "trigger": trigger }));
    }

    // Kill -9: the store must hold what was accepted.
    unsafe { libc::kill(first.id() as i32, libc::SIGKILL) };
    first.wait().unwrap();
    let _ = std::fs::remove_file(&socket);

    // Second daemon restores from the store.
    let mut second = spawn();
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if Instant::now() > deadline {
            panic!("second daemon not ready");
        }
        if let Ok(mut c) = Client::connect(&socket) {
            if c.ping() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let mut c = Client::connect(&socket).unwrap();
    let rows = c.view_rows();
    assert!(
        rows.iter().any(|r| r["id"] == "tk-keep-1"),
        "ticket must survive the restart: {rows:?}"
    );
    unsafe { libc::kill(second.id() as i32, libc::SIGKILL) };
    second.wait().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn scheduled_task_fires_and_creates_a_ticket() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start("timer");
    let mut client = daemon.client();

    // Register a 1s timer due now.
    let timer = serde_json::json!({
        "id": "sched-1", "task": "tick the clock", "every_seconds": 1,
        "thread": "sess-t",
        "next_due": 0,
    });
    let response = client.call("Schedule", serde_json::json!({ "timer": timer }));
    assert_eq!(response["ok"], "Yes");

    // The pass loop fires it within a couple of ticks.
    let appeared = wait_for(
        || {
            let mut c = daemon.client();
            c.view_rows().iter().any(|r| {
                r["id"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("tk-timer-sched-1")
            })
        },
        Duration::from_secs(6),
    );
    assert!(appeared, "the timer must create its ticket");

    // Unschedule stops future fires; the slot id changes with time, so give
    // it a couple of periods and confirm no second ticket appears.
    let response = client.call("Unschedule", serde_json::json!({ "timer_id": "sched-1" }));
    assert_eq!(response["ok"], "Yes");
    std::thread::sleep(Duration::from_millis(2500));
    let mut c = daemon.client();
    let count = c
        .view_rows()
        .iter()
        .filter(|r| {
            r["id"]
                .as_str()
                .unwrap_or("")
                .starts_with("tk-timer-sched-1")
        })
        .count();
    assert!(
        count <= 1,
        "unscheduled timer must not keep firing: {count}"
    );
}
