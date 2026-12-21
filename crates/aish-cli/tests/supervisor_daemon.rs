//! End-to-end tests for the resident supervisor daemon: a real `aish
//! --supervisor-daemon` process, a real socket, the real protocol.
//!
//! These are the T2 layer of the daemon contract: they run the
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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
    /// Whether the child is still running. Cleared by [`Daemon::crash`] before
    /// it reaps the process, so `Drop` never signals a pid that may already
    /// belong to something else.
    alive: bool,
    /// Whether this handle removes `root` when it goes away. Set by the handle
    /// that created the sandbox; [`Daemon::crash`] clears it so the store
    /// survives into the restart that reads it.
    owns_root: bool,
}

impl Daemon {
    /// Start `aish --supervisor-daemon` in a fresh sandbox.
    fn start(case: &str) -> Self {
        spawn_daemon(&fresh_sandbox(case), &[])
    }

    /// Stop the process the way a crash would and return the sandbox it leaves.
    ///
    /// SIGKILL, not a clean `Shutdown`: what a restart has to recover must come
    /// from the store, and a clean exit would persist state a crash never got
    /// to write.
    fn crash(mut self) -> PathBuf {
        self.alive = false;
        self.owns_root = false;
        // The process group, not the pid: the daemon was spawned with
        // `process_group(0)`, so its workers share the group and a crash must
        // not leave them running against the sandbox the restart now owns.
        // SAFETY: `-pid` addresses the group this handle created.
        unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
        self.root.clone()
    }

    /// Kill the process and start a new one against the same sandbox.
    ///
    /// The only state that travels is the store on disk, which is the point:
    /// whatever the assertions see afterwards was restored from persistence.
    fn restart(self) -> Daemon {
        let root = self.crash();
        spawn_daemon(&root, &[])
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
            "daemon never became ready at {:?}; process: {:?}; log: {}",
            self.socket,
            // `kill(pid, 0)` probes without reaping: a `waitpid` here would
            // consume the status `Drop` still has to wait for, and an unreaped
            // process cannot have had its group id reused.
            // SAFETY: signal 0 performs the permission/liveness check only.
            if unsafe { libc::kill(self.child.id() as i32, 0) } == 0 {
                "present"
            } else {
                "gone"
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
        // Only the handle that owns the sandbox is the end of a test: a crash
        // hands the root on, and printing its log there would report a stop
        // that is part of the test's setup. Read before anything is cleaned,
        // because the root is removed below.
        if self.owns_root {
            let log = std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default();
            if !log.is_empty() {
                eprintln!("daemon log [{}]: {log}", self.root.display());
            }
        }
        if self.alive {
            // Best-effort clean shutdown, then SIGKILL the process group so a
            // hung daemon cannot leak into the next test. The group is killed
            // rather than the pid because `spawn_daemon` put the daemon and
            // whatever it spawned in a group of its own.
            if let Ok(mut client) = Client::connect(&self.socket) {
                client.shutdown();
            }
            // SAFETY: `-pid` addresses the group this test created; the child
            // is not reaped yet, so the pgid cannot have been reused.
            unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
            let _ = self.child.wait();
        }
        if self.owns_root {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

/// A fresh sandbox directory, configured for one daemon process.
///
/// The layout is the daemon's contract with the environment: XDG dirs keep the
/// store and socket inside the sandbox, and `AISH_SUPERVISOR_WORK_ROOT` keeps
/// worker scratch space there too. A restart reuses the same root untouched —
/// only a *new* sandbox is created here.
fn fresh_sandbox(case: &str) -> PathBuf {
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
         check_update_on_startup: false\nsupervisor:\n  proactive:\n    mode: legacy\n",
    )
    .expect("config");
    root
}

/// The daemon invocation for one sandbox, with extra argv (`--supervisor-script`, …).
///
/// The environment is the daemon's contract: XDG dirs keep the store and the
/// socket inside the sandbox, and `AISH_SUPERVISOR_WORK_ROOT` keeps worker
/// scratch space there too. `RUST_LOG=off` keeps a failing start's stderr to the
/// daemon's own message.
fn daemon_command(root: &Path, extra_args: &[&std::ffi::OsStr]) -> Command {
    let config = root.join("config/aish");
    let run = root.join("run");
    let socket = run.join("supervisor.sock");
    let mut command = Command::new(aish_binary());
    command
        .arg("--supervisor-daemon")
        .arg("--supervisor-socket")
        .arg(&socket)
        .args(extra_args)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", root)
        .env("SHELL", "/bin/bash")
        .env("AISH_CONFIG_DIR", &config)
        .env("AISH_SUPERVISOR_WORK_ROOT", root.join("work"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_RUNTIME_DIR", &run)
        .env("RUST_LOG", "off")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

/// Spawn the daemon against `root` and wait until it answers Ping.
fn spawn_daemon(root: &Path, extra_args: &[&std::ffi::OsStr]) -> Daemon {
    spawn_daemon_with_env(root, extra_args, &[])
}

/// [`spawn_daemon`] with extra environment overrides applied last.
///
/// A test that has to install an externally discovered agent (a stub on
/// `PATH`, a pinned `AISH_AGENT_PATH`) cannot edit the spawning process's own
/// environment — that races every other test in this binary and the developer's
/// real shell. Overriding here is the same contract the daemon gets in
/// production, applied per test.
fn spawn_daemon_with_env(
    root: &Path,
    extra_args: &[&std::ffi::OsStr],
    envs: &[(&str, &std::ffi::OsStr)],
) -> Daemon {
    let socket = root.join("run/supervisor.sock");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("daemon.log"))
        .expect("log");
    let mut command = daemon_command(root, extra_args);
    for (key, value) in envs {
        command.env(key, value);
    }
    let child = command
        .stderr(log)
        .current_dir(root)
        .process_group(0)
        .spawn()
        .expect("spawn daemon");
    let daemon = Daemon {
        child,
        socket,
        root: root.to_path_buf(),
        alive: true,
        // The handle that spawns the process also cleans the sandbox; only
        // `crash` hands it on (see [`Daemon::restart`]).
        owns_root: true,
    };
    daemon.wait_ready();
    daemon
}

fn aish_binary() -> PathBuf {
    if let Ok(explicit) = std::env::var("AISH_TEST_BIN") {
        return PathBuf::from(explicit);
    }
    PathBuf::from(env!("CARGO_BIN_EXE_aish"))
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

/// Unix seconds, the unit every deadline on the wire uses.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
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
fn a_scripted_worker_publishes_blocks_that_the_view_carries_in_order() {
    // The whole L2 pipeline end to end: the scripted worker writes blocks into
    // the daemon's ring, the View projects them as `blocks_tail`, and the order
    // and content survive the wire. A `block` event and a `delta` pair are both
    // exercised because they take different paths into the ring (append vs.
    // replace-last).
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let script = concat!(
        r#"{"report":"ready","summary":"did the thing","blocks":["#,
        r#"{"block":{"kind":"status","text":"[worker] start: probe task"}},"#,
        r#"{"delta":{"kind":"thinking","text":"hmm"}},"#,
        r#"{"delta":{"kind":"thinking","replace":true,"text":"hmm, then more"}},"#,
        r#"{"block":{"kind":"tool_call","tool":"bash","text":"cargo test"}},"#,
        r#"{"block":{"kind":"tool_result","tool":"bash","ok":true,"text":"1 passed"}},"#,
        r#"{"block":{"kind":"text","text":"done"}}]}"#,
        "\n"
    );
    let scripted = ScriptedDaemon::start("blocks", script);
    let mut client = scripted.daemon.client();
    client.delegate("task-1", "probe task", "sess-1");

    let row = wait_for(
        || {
            let mut c = scripted.daemon.client();
            c.view_rows()
                .iter()
                .any(|r| r["blocks_tail"].as_array().is_some_and(|t| t.len() >= 5))
        },
        Duration::from_secs(20),
    )
    .then(|| {
        scripted
            .daemon
            .client()
            .view_rows()
            .into_iter()
            .find(|r| r["id"] == "tk-task-1")
    })
    .flatten()
    .expect("the ticket's blocks reach the View");
    let blocks = row["blocks_tail"].as_array().expect("blocks_tail array");
    let kinds: Vec<&str> = blocks
        .iter()
        .map(|b| b["kind"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        kinds,
        vec!["status", "thinking", "tool_call", "tool_result", "text"],
        "blocks must arrive in the order the worker produced them: {blocks:?}"
    );
    assert_eq!(blocks[0]["text"], "[worker] start: probe task");
    assert_eq!(
        blocks[1]["text"], "hmm, then more",
        "the replace=true delta must extend the thinking block in place"
    );
    assert_eq!(blocks[2]["tool"], "bash");
    assert_eq!(blocks[2]["text"], "cargo test");
    assert_eq!(blocks[3]["ok"], true);
    assert_eq!(blocks[3]["text"], "1 passed");
    assert_eq!(blocks[4]["text"], "done");
}

#[test]
fn a_daemon_discovers_a_stub_agent_and_says_why_it_dispatched_to_it() {
    // End to end, over the real socket, with the real executor: a stub `omp`
    // on the daemon's PATH must be discovered, chosen because the ticket names
    // it, and the ticket's own window must say both facts. A tool that is not
    // installed must not appear at all — the failure this guards is a board
    // that lists an agent a person never installed and then blames a ticket
    // for not using it.
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = fresh_sandbox("agents");
    let bin = root.join("agents-bin");
    std::fs::create_dir_all(&bin).expect("agents bin");
    let stub = bin.join("omp");
    // Record the argv the daemon actually used: the consent level is decided in
    // argv, so this is the only place the end-to-end contract can be checked.
    std::fs::write(
        &stub,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/omp-argv.txt\"\necho READY\n",
    )
    .expect("stub");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let path = format!("{}:/usr/local/bin:/usr/bin:/bin", bin.display());
    let daemon = spawn_daemon_with_env(&root, &[], &[("PATH", std::ffi::OsStr::new(&path))]);
    let mut client = daemon.client();

    client.delegate("task-1", "use omp to probe the build", "sess-1");
    let tail = wait_for(
        || {
            let rows = daemon.client().view_rows();
            rows.iter().any(|row| {
                row["id"] == "tk-task-1"
                    && row["output_tail"].as_array().is_some_and(|lines| {
                        lines.iter().any(|l| {
                            l.as_str()
                                .is_some_and(|l| l.contains("[worker] dispatch: omp"))
                        })
                    })
            })
        },
        Duration::from_secs(20),
    )
    .then(|| {
        daemon
            .client()
            .view_rows()
            .into_iter()
            .find(|row| row["id"] == "tk-task-1")
            .expect("row")
    })
    .expect("a dispatch line naming omp");
    let lines: Vec<String> = tail["output_tail"]
        .as_array()
        .expect("output tail")
        .iter()
        .filter_map(|line| line.as_str().map(str::to_string))
        .collect();
    let dispatch = lines
        .iter()
        .find(|line| line.contains("[worker] dispatch: omp"))
        .expect("dispatch line");
    assert!(
        dispatch.contains("names omp"),
        "the line must say why omp was chosen: {dispatch}"
    );
    // The default dispatch grants the agent's exec tools: a stub that cannot
    // use `task`/`bash` is the defect this whole path exists to avoid.
    let argv_path = bin.join("omp-argv.txt");
    assert!(
        wait_for(|| argv_path.exists(), Duration::from_secs(20)),
        "the dispatched stub never recorded its argv"
    );
    let recorded = std::fs::read_to_string(&argv_path).expect("argv file");
    let args: Vec<&str> = recorded.lines().collect();
    let at = args
        .iter()
        .position(|arg| *arg == "--approval-mode")
        .unwrap_or_else(|| panic!("no approval mode in argv: {args:?}"));
    assert_eq!(
        args.get(at + 1).copied(),
        Some("yolo"),
        "the default worker_exec must reach the child as full authority: {args:?}"
    );
    assert!(args.contains(&"-p"), "still a headless run: {args:?}");
    // "Not installed" is not a cosmetic detail: it is what a person acts on.
    assert!(
        !lines.iter().any(|line| line.contains("claude")),
        "an agent that is not on this machine must not be named: {lines:?}"
    );
    // The board's title bar reads the ladder off the same response. Daemon mode
    // is the default, so an empty `backends` here means the header is blank on a
    // stock install — and it must name the daemon's own discovery, not a guess.
    let response = client.call("View", serde_json::Value::Null);
    let backends = response["payload"]["backends"]
        .as_str()
        .expect("View must carry the ladder");
    assert!(
        backends.starts_with("omp"),
        "the ladder names what the daemon found, in escalation order: {backends}"
    );
    assert!(
        !backends.contains("claude"),
        "a rung that is not installed must not be on the ladder: {backends}"
    );
    client.stop("tk-task-1");
}

#[test]
fn the_sent_omp_task_dispatches_to_omp_and_keeps_the_full_report_for_review() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // End to end through the real daemon: the task text is the Chinese
    // "调用 omp，工作目录 …" requirement, a real `omp` process is launched from
    // PATH, its JSONL answer is verified and reviewed, and the full closing
    // report reaches the ticket's review body.
    let provider = ReviewProvider::start(vec![
        "VERIFIED\nI checked the report and found the fixed issue and test result.".to_string(),
        r#"{"message":"accepted","accept":true,"acceptance":[{"criterion":"result names fixed issue 749","met":true,"evidence":"result: fixed issue 749"},{"criterion":"tests 1 passed / 0 failed","met":true,"evidence":"tests: 1 passed / 0 failed"}],"steps":[]}"#.to_string(),
    ]);
    let root = fresh_sandbox("exact-omp-requirement");
    let config = root.join("config/aish/config.yaml");
    std::fs::write(
        &config,
        format!(
            "model: probe-model\napi_key: probe-key\napi_base: {}\ncheck_update_on_startup: false\nsupervisor:\n  proactive:\n    mode: legacy\n",
            provider.url
        ),
    )
    .expect("config");
    let bin = root.join("agents-bin");
    std::fs::create_dir_all(&bin).expect("agents bin");
    let stub = bin.join("omp");
    let report = "result: fixed issue 749\nfiles: crates/aish-llm/src/session.rs\ntests: 1 passed / 0 failed\nopen: none";
    // Build the JSONL event with serde_json so newlines in the report are
    // escaped inside the JSON string; shell interpolation would emit invalid
    // JSONL that only passes via the raw-answer fallback.
    let event = serde_json::json!({
        "type": "turn_end",
        "message": {
            "role": "assistant",
            "content": [{"type": "text", "text": report}],
        },
    })
    .to_string();
    let event = event.replace('\'', "'\\''");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/omp-argv.txt\"\nprintf '%s\\n' '{event}'\n"
        ),
    )
    .expect("stub");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let path = format!("{}:/usr/local/bin:/usr/bin:/bin", bin.display());
    let daemon = spawn_daemon_with_env(&root, &[], &[("PATH", std::ffi::OsStr::new(&path))]);
    let mut client = daemon.client();
    let task = "调用 omp，工作目录 /tmp/aish/issue-repo。步骤：(1) 用 gh issue list 拉取标题以 bug 开头的 issue，取最新 5 个并排序；(2) 只修复排第一的那个 issue；(3) 修复后运行仓库自带的测试；(4) 输出结果卡：排序清单要点、实际修复的 issue 编号与标题、改动的文件列表、测试命令与 pass/fail 数值。";
    let trigger = serde_json::json!({
        "id": "exact-1",
        "kind": "UserAsk",
        "actor": "User",
        "text": task,
        "thread": "sess-exact",
        "acceptance": ["result names fixed issue 749", "tests 1 passed / 0 failed"],
        "at": 0,
    });
    let response = client.call("Delegate", serde_json::json!({ "trigger": trigger }));
    assert_eq!(response["ok"], "Yes", "delegate refused: {response}");

    let row = if wait_for(
        || row_of(&daemon, "tk-exact-1").is_some_and(|row| row["stage"] == "Ended"),
        Duration::from_secs(30),
    ) {
        row_of(&daemon, "tk-exact-1").expect("row")
    } else {
        panic!(
            "the exact omp task never finished; row={:?}; log={}",
            row_of(&daemon, "tk-exact-1"),
            std::fs::read_to_string(root.join("daemon.log")).unwrap_or_default()
        );
    };
    assert_eq!(
        row["worker"], "omp",
        "the dispatcher must select omp: {row}"
    );
    assert_eq!(
        row["acceptance"],
        serde_json::json!(["result names fixed issue 749", "tests 1 passed / 0 failed"]),
        "acceptance reaches the ticket: {row}"
    );
    let review_body = row["review_body"].as_str().unwrap_or_default();
    assert_eq!(
        review_body.trim(),
        report,
        "the extracted closing report must equal the structured report, not a raw JSON envelope: {review_body:?}"
    );

    let argv_path = bin.join("omp-argv.txt");
    assert!(
        wait_for(|| argv_path.exists(), Duration::from_secs(20)),
        "the dispatched omp stub never ran"
    );
    let argv = std::fs::read_to_string(&argv_path).expect("argv");
    assert!(
        argv.contains("调用 omp") && argv.contains("工作目录 /tmp/aish/issue-repo"),
        "the task reached the real omp child: {argv}"
    );

    let bodies = provider.bodies();
    assert!(
        bodies.len() >= 2,
        "external omp output must pass verification and review: {bodies:?}"
    );
    let all = bodies.join("\n");
    assert!(
        all.contains("fixed issue 749") && all.contains("tests: 1 passed / 0 failed"),
        "verification/review saw the full report: {}",
        &all[..all.len().min(4000)]
    );
}

#[test]
fn a_daemon_runs_the_agent_the_earlier_path_entry_names() {
    // `PATH` order is the only thing that decides between two installs of the
    // same tool. A stub in the earlier directory leaves a marker when it runs,
    // so "which binary did the daemon actually start" is answered by the
    // filesystem rather than by a log line that either stub could print.
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = fresh_sandbox("shadow");
    let first = root.join("agents-first");
    let second = root.join("agents-second");
    std::fs::create_dir_all(&first).expect("first dir");
    std::fs::create_dir_all(&second).expect("second dir");
    use std::os::unix::fs::PermissionsExt;
    for (dir, marker) in [(&first, "first"), (&second, "second")] {
        let stub = dir.join("omp");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\n: > '{}/ran-{marker}'\necho READY\n",
                dir.display()
            ),
        )
        .expect("stub");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let path = format!(
        "{}:{}:/usr/local/bin:/usr/bin:/bin",
        first.display(),
        second.display()
    );
    let daemon = spawn_daemon_with_env(&root, &[], &[("PATH", std::ffi::OsStr::new(&path))]);
    let mut client = daemon.client();

    client.delegate("task-1", "use omp to probe the build", "sess-1");
    let ran = wait_for(
        || first.join("ran-first").exists() || second.join("ran-second").exists(),
        Duration::from_secs(20),
    );
    assert!(ran, "neither stub was started");
    assert!(
        first.join("ran-first").exists(),
        "the earlier PATH entry must win"
    );
    assert!(
        !second.join("ran-second").exists(),
        "the shadowed copy must never run"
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

    // The ticket has ended, so the same request is a new run, not a duplicate:
    // refusing it forever made a second identical delegation impossible.
    let after_end = delegate_raw(&daemon, "task-1", "probe task", "sess-1");
    assert_eq!(
        after_end["ok"], "Yes",
        "a finished ticket must not block the same request again: {after_end}"
    );

    // While that run is open, repeating it *is* a duplicate: the daemon says so
    // in the handoff (`created: false`, `effect: "duplicate"`) and names the
    // ticket the request landed on, instead of a bare "No" the panel cannot
    // explain.
    let repeated = delegate_raw(&daemon, "task-1", "probe task", "sess-1");
    assert_eq!(repeated["ok"], "Yes", "the daemon answered: {repeated}");
    assert_eq!(
        repeated["payload"]["created"], false,
        "an open ticket cannot gain a second run of the same request: {repeated}"
    );
    assert_eq!(
        repeated["payload"]["effect"], "duplicate",
        "the handoff names the swallow: {repeated}"
    );
    assert_eq!(
        repeated["payload"]["tickets"],
        serde_json::json!(["tk-task-1-2"]),
        "the handoff names the ticket that already carries it: {repeated}"
    );

    // A different request on the same thread is a follow-up, not a duplicate.
    let followup = delegate_raw(&daemon, "task-2", "another task", "sess-1");
    assert_eq!(
        followup["ok"], "Yes",
        "a different request is a follow-up: {followup}"
    );
}

/// Send one raw `Delegate` over the daemon's socket and return the response.
fn delegate_raw(daemon: &Daemon, trigger_id: &str, text: &str, thread: &str) -> serde_json::Value {
    let mut client = daemon.client();
    let request = serde_json::json!({
        "id": "t", "req": { "op": "Delegate", "args": { "trigger": {
            "id": trigger_id, "kind": "UserAsk", "actor": "User",
            "text": text, "thread": thread, "at": 0,
        }}}
    });
    client
        .stream
        .write_all(format!("{request}\n").as_bytes())
        .unwrap();
    use std::io::BufRead;
    let mut line = String::new();
    BufReader::new(client.stream.try_clone().unwrap())
        .read_line(&mut line)
        .unwrap();
    serde_json::from_str(line.trim_end()).unwrap()
}

/// Acceptance criteria stated on the wire must land on the ticket, because the
/// judge and the review card check the work against them.
#[test]
fn delegate_over_the_socket_keeps_the_stated_acceptance_criteria() {
    let daemon = Daemon::start("acceptance-wire");
    let mut client = daemon.client();
    let trigger = serde_json::json!({
        "id": "acc-1", "kind": "UserAsk", "actor": "User",
        "text": "report the disk usage", "thread": "sess-acc",
        "acceptance": ["every mount is listed", "the output is a table"],
        "at": 0,
    });
    let response = client.call("Delegate", serde_json::json!({ "trigger": trigger }));
    assert_eq!(response["ok"], "Yes", "delegate accepted: {response}");

    let rows = daemon.client().view_rows();
    let row = rows
        .iter()
        .find(|r| r["id"] == "tk-acc-1")
        .unwrap_or_else(|| panic!("ticket missing from the view: {rows:?}"));
    assert_eq!(
        row["acceptance"],
        serde_json::json!(["every mount is listed", "the output is a table"]),
        "the wire row carries the requester's criteria: {row}"
    );
    daemon.client().stop("tk-acc-1");
}

#[test]
fn state_survives_a_daemon_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start("restart");
    {
        let mut c = daemon.client();
        let trigger = serde_json::json!({
            "id": "keep-1", "kind": "UserAsk", "actor": "User",
            "text": "survive the restart", "thread": "sess-r", "at": 0,
        });
        let response = c.call("Delegate", serde_json::json!({ "trigger": trigger }));
        assert_eq!(response["ok"], "Yes", "delegate accepted: {response}");
    }

    // Crash and come back: the only state that travels is the store, so a row
    // seen now was written by the first process and read by the second.
    let daemon = daemon.restart();
    let rows = daemon.client().view_rows();
    assert!(
        rows.iter().any(|r| r["id"] == "tk-keep-1"),
        "ticket must survive the restart: {rows:?}"
    );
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

#[test]
fn a_scheduled_command_runs_directly_and_reports_its_output() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start("timercommand");
    let mut client = daemon.client();

    let timer = serde_json::json!({
        "id": "cmd-direct-1",
        "task": "echo command-e2e-42",
        "every_seconds": 3600,
        "thread": "sess-cmd",
        "next_due": 0,
        "kind": "command",
        "once": true,
    });
    let response = client.call("Schedule", serde_json::json!({ "timer": timer }));
    assert_eq!(response["ok"], "Yes", "command timer accepted: {response}");

    let reported = wait_for(
        || {
            let mut c = daemon.client();
            let payload = c.call("View", serde_json::Value::Null)["payload"].clone();
            payload["notices"].as_array().is_some_and(|notices| {
                notices.iter().any(|notice| {
                    notice["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("command-e2e-42"))
                })
            })
        },
        Duration::from_secs(8),
    );
    assert!(
        reported,
        "the direct command output must reach CHAT without a worker; log={}",
        std::fs::read_to_string(daemon.root.join("daemon.log")).unwrap_or_default()
    );
}

#[test]
fn a_proposed_watch_needs_approval_and_only_then_appears_in_view() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start("watchapprove");
    let mut client = daemon.client();

    // Propose a monitor: a card, and no row on the board. The id must be one
    // the daemon does not already sample — the defaults are seeded at startup,
    // so proposing `disk` would be refused as a duplicate.
    let spec = serde_json::json!({
        "id": "diskalert", "name": "disk / tight", "kind": "disk", "limit": 40.0,
    });
    let response = client.call(
        "ProposeWatch",
        serde_json::json!({ "spec": spec, "why": "half the disk went missing last week" }),
    );
    assert_eq!(response["ok"], "Yes", "proposal refused: {response}");
    let card = response["payload"]["decision"]
        .as_str()
        .expect("decision id")
        .to_string();

    let view = client.call("View", serde_json::Value::Null)["payload"].clone();
    let decisions = view["decisions"].as_array().cloned().unwrap_or_default();
    let card_wire = decisions
        .iter()
        .find(|d| d["id"] == card.as_str())
        .expect("the card is in the timeline");
    assert_eq!(card_wire["kind"], "proposed_watch");
    assert_eq!(card_wire["state"], "pending");
    assert_eq!(card_wire["watch"]["limit"], 40.0);
    let watch_ids = || -> Vec<String> {
        let mut c = daemon.client();
        let payload = c.call("View", serde_json::Value::Null)["payload"].clone();
        payload["watch"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|w| w["id"].as_str().unwrap_or_default().to_string())
            .collect()
    };
    assert!(
        !watch_ids().contains(&"diskalert".to_string()),
        "a pending proposal must not be sampled: the daemon's own defaults are the only rows"
    );

    // Approving is what installs it, and the daemon reports it with its origin.
    let approved = client.call(
        "Decide",
        serde_json::json!({ "decision": card, "approve": true }),
    );
    assert_eq!(approved["ok"], "Yes", "approve refused: {approved}");
    let wire = wait_for(
        || {
            let mut c = daemon.client();
            let payload = c.call("View", serde_json::Value::Null)["payload"].clone();
            payload["watch"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .any(|w| w["id"] == "diskalert" && w["origin"] == "proposed")
        },
        Duration::from_secs(10),
    );
    assert!(wire, "the approved watch must appear on the board");
}

#[test]
fn a_denied_watch_proposal_leaves_the_board_untouched() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start("watchdeny");
    let mut client = daemon.client();

    let spec = serde_json::json!({
        "id": "workalert", "name": "work disk tight", "kind": "work_disk", "limit": 1.0,
    });
    let response = client.call(
        "ProposeWatch",
        serde_json::json!({ "spec": spec, "why": "just checking" }),
    );
    assert_eq!(response["ok"], "Yes");
    let card = response["payload"]["decision"]
        .as_str()
        .expect("decision id")
        .to_string();

    let denied = client.call(
        "Decide",
        serde_json::json!({ "decision": card, "approve": false }),
    );
    assert_eq!(denied["ok"], "Yes");
    let view = client.call("View", serde_json::Value::Null)["payload"].clone();
    let ids: Vec<String> = view["watch"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|w| w["id"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        !ids.contains(&"workalert".to_string()),
        "a denied proposal installs nothing: {ids:?}"
    );
    let decisions = view["decisions"].as_array().cloned().unwrap_or_default();
    assert_eq!(
        decisions
            .iter()
            .find(|d| d["id"] == card.as_str())
            .map(|d| d["state"].clone()),
        Some(serde_json::json!("denied"))
    );
}

#[test]
fn default_watches_are_sampled_with_their_kinds() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start("watchsample");

    // The daemon samples every 2s; the first pass lands well within this budget.
    let sampled = wait_for(
        || {
            let mut c = daemon.client();
            let payload = c.call("View", serde_json::Value::Null)["payload"].clone();
            payload["watch"].as_array().is_some_and(|rows| {
                rows.iter()
                    .filter(|w| !w["pending"].as_bool().unwrap_or(false))
                    .count()
                    >= 4
            })
        },
        Duration::from_secs(15),
    );
    assert!(sampled, "the daemon must sample its default watches");

    let mut client = daemon.client();
    let payload = client.call("View", serde_json::Value::Null)["payload"].clone();
    let rows = payload["watch"].as_array().cloned().unwrap_or_default();
    let ids: Vec<String> = rows
        .iter()
        .map(|w| w["id"].as_str().unwrap_or_default().to_string())
        .collect();
    for expected in ["disk", "load", "mem", "units", "cmdfail"] {
        assert!(
            ids.iter().any(|id| id == expected),
            "{expected} missing from {ids:?}"
        );
    }
    for row in &rows {
        let history = row["history"].as_array().cloned().unwrap_or_default();
        assert!(history.len() <= 8, "the trend ring is capped: {row}");
        assert_eq!(row["origin"], "default");
        // Every row names its kind, so the pane can style and describe it.
        assert!(
            row["kind"].is_string(),
            "a sampled row carries its kind: {row}"
        );
        assert!(!row["display"].as_str().unwrap_or_default().is_empty());
    }
}

#[test]
fn a_command_outcome_reaches_the_failure_watch() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start("cmdfail");
    let mut client = daemon.client();

    // Three failures are the minimum for a rate; the next sample must show it.
    for _ in 0..3 {
        let response = client.call("RecordCommand", serde_json::json!({ "ok": false }));
        assert_eq!(response["ok"], "Yes", "record refused: {response}");
    }
    let shown = wait_for(
        || {
            let mut c = daemon.client();
            let payload = c.call("View", serde_json::Value::Null)["payload"].clone();
            payload["watch"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .any(|w| w["id"] == "cmdfail" && w["value"].as_f64() == Some(100.0))
        },
        Duration::from_secs(15),
    );
    assert!(shown, "the command failure rate must reach the watch");
}

#[test]
fn a_second_delegation_on_the_same_thread_is_accepted_after_the_first_ended() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start("rethread");
    let mut client = daemon.client();

    client.delegate("first-task", "first job", "sess-same");
    let rows = wait_for(
        || {
            let mut c = daemon.client();
            !c.view_rows().is_empty()
        },
        Duration::from_secs(10),
    )
    .then(|| daemon.client().view_rows())
    .expect("first ticket");
    let first = rows[0]["id"].as_str().unwrap().to_string();
    daemon.client().stop(&first);

    // Same session thread, a *different* task: it must be accepted, because a
    // session delegating twice is the normal way to use the board.
    let second = delegate_raw(&daemon, "second-task", "second job", "sess-same");
    assert_eq!(
        second["ok"], "Yes",
        "a different task on a live session must not be a duplicate: {second}"
    );

    // And the same task text after its ticket ended is a fresh run.
    let third = delegate_raw(&daemon, "first-task", "first job", "sess-same");
    assert_eq!(
        third["ok"], "Yes",
        "a finished request may be made again: {third}"
    );
}

#[test]
fn a_scheduled_timer_survives_a_daemon_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start("timerrestart");
    let mut client = daemon.client();

    // Two registrations with different deadlines: one that must outlive the
    // restart without firing, and one that becomes due only afterwards. The
    // second is the real test — a timer restored with its `next_due` reset
    // would fire immediately, and one restored without a scheduler would never
    // fire at all.
    let staying = serde_json::json!({
        "id": "timer-x", "task": "periodic probe", "every_seconds": 3600,
        "thread": "timer-thread", "next_due": now_secs() + 3600,
    });
    let response = client.call("Schedule", serde_json::json!({ "timer": staying }));
    assert_eq!(response["ok"], "Yes", "schedule accepted: {response}");
    let due_after_restart = serde_json::json!({
        "id": "timer-soon", "task": "fires after the restart", "every_seconds": 300,
        "thread": "timer-soon-thread", "next_due": now_secs() + 5,
    });
    let response = client.call(
        "Schedule",
        serde_json::json!({ "timer": due_after_restart }),
    );
    assert_eq!(response["ok"], "Yes", "schedule accepted: {response}");

    // Nothing has fired yet: the deadline is still ahead, so whatever fires
    // after the restart can only come from the deadline the store carried.
    let schedule_of = |client: &mut Client| -> Vec<serde_json::Value> {
        let payload = client.call("View", serde_json::Value::Null)["payload"].clone();
        payload["schedule"].as_array().cloned().unwrap_or_default()
    };
    let ids: Vec<String> = schedule_of(&mut client)
        .iter()
        .map(|row| row["id"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(ids.contains(&"timer-soon".to_string()), "{ids:?}");
    assert!(ids.contains(&"timer-x".to_string()), "{ids:?}");
    let rows_before = client.view_rows();
    assert!(
        !rows_before.iter().any(|r| {
            r["id"]
                .as_str()
                .unwrap_or("")
                .starts_with("tk-timer-timer-soon-")
        }),
        "a timer that is not yet due must not have fired before the restart"
    );

    let daemon = daemon.restart();
    let mut client = daemon.client();

    // Both registrations came back with their own metadata — the period, the
    // thread the fired ticket belongs to, the task text. A row that was merely
    // drawn from a stale default would not carry these.
    let restored = schedule_of(&mut client);
    let soon = restored
        .iter()
        .find(|row| row["id"] == "timer-soon")
        .expect("the short timer must be restored");
    assert_eq!(soon["thread"], "timer-soon-thread", "{soon}");
    assert_eq!(soon["task"], "fires after the restart", "{soon}");
    assert_eq!(soon["period"], "5m", "{soon}");
    let kept = restored
        .iter()
        .find(|row| row["id"] == "timer-x")
        .expect("the hour-long timer must be restored too");
    assert_eq!(kept["period"], "1h", "{kept}");
    assert_eq!(kept["thread"], "timer-thread", "{kept}");
    // Not yet fired, or already fired but still registered: the one thing that
    // must not happen is the timer vanishing from the scheduler after a restart.
    let already_fired = |c: &mut Client| {
        c.view_rows().iter().any(|r| {
            r["id"]
                .as_str()
                .unwrap_or("")
                .starts_with("tk-timer-timer-soon-")
        })
    };
    assert!(
        soon["due_in"].as_u64().unwrap_or(0) > 0 || already_fired(&mut client),
        "a restored timer must be either waiting for its deadline or already fired: {soon}"
    );

    // The hour-long timer is also removable, which a row that was only drawn
    // (never re-registered with the scheduler) would not be.
    let response = client.call("Unschedule", serde_json::json!({ "timer_id": "timer-x" }));
    assert_eq!(
        response["ok"], "Yes",
        "the timer must still be registered after the restart: {response}"
    );
    assert_eq!(
        response["payload"]["removed"].as_bool(),
        Some(true),
        "the restored timer must actually be removed, not just accepted: {response}"
    );

    // And the deadline that survived fires on the new process's pass loop,
    // creating its ticket from the persisted `next_due`.
    let fired = wait_for(
        || {
            let mut c = daemon.client();
            c.view_rows().iter().any(|r| {
                r["id"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("tk-timer-timer-soon-")
            })
        },
        Duration::from_secs(40),
    );
    assert!(
        fired,
        "a timer whose deadline survived the restart must still fire"
    );

    // The fired timer stays registered with its next slot pushed out, so
    // unscheduling it still reports a real removal.
    let response = client.call(
        "Unschedule",
        serde_json::json!({ "timer_id": "timer-soon" }),
    );
    assert_eq!(response["ok"], "Yes", "unschedule accepted: {response}");
    assert_eq!(
        response["payload"]["removed"].as_bool(),
        Some(true),
        "{response}"
    );
}

#[test]
fn approvals_and_monitors_survive_a_restart_without_any_tickets() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start("watchrestart");
    let mut client = daemon.client();

    // One approved monitor and one still-open card, and no ticket at all: this
    // is the state a restart used to discard, because the restore path only
    // looked at tickets.
    let spec = serde_json::json!({
        "id": "diskrestart", "name": "disk / restart", "kind": "disk", "limit": 50.0,
    });
    let approved = client.call(
        "ProposeWatch",
        serde_json::json!({ "spec": spec, "why": "low headroom" }),
    )["payload"]["decision"]
        .as_str()
        .expect("decision id")
        .to_string();
    assert_eq!(
        client.call(
            "Decide",
            serde_json::json!({ "decision": approved, "approve": true })
        )["ok"],
        "Yes"
    );
    let spec = serde_json::json!({
        "id": "loadrestart", "name": "load 1m restart", "kind": "load", "limit": 99.0,
    });
    let pending = client.call(
        "ProposeWatch",
        serde_json::json!({ "spec": spec, "why": "peak traffic" }),
    )["payload"]["decision"]
        .as_str()
        .expect("decision id")
        .to_string();

    let daemon = daemon.restart();
    let mut c = daemon.client();
    let view = c.call("View", serde_json::Value::Null)["payload"].clone();
    let watch = view["watch"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|row| row["id"] == "diskrestart")
        .expect("the approved monitor must survive the restart");
    assert_eq!(watch["origin"], "proposed");
    assert_eq!(watch["limit"], 50.0, "the approved threshold survived");
    // And it is still *sampled*: a restored monitor that nothing measures would
    // be a row the pane draws forever without a reading.
    let sampled = wait_for(
        || {
            let mut c = daemon.client();
            let payload = c.call("View", serde_json::Value::Null)["payload"].clone();
            payload["watch"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .any(|row| row["id"] == "diskrestart" && !row["pending"].as_bool().unwrap_or(true))
        },
        Duration::from_secs(15),
    );
    assert!(sampled, "a restored monitor must be sampled again");
    let cards = view["decisions"].as_array().cloned().unwrap_or_default();
    assert_eq!(
        cards
            .iter()
            .find(|d| d["id"] == pending.as_str())
            .map(|d| d["state"].clone()),
        Some(serde_json::json!("pending")),
        "an open card is still a person's to answer after a restart"
    );
}

/// A decision a person already answered must come back *answered*.
///
/// This is the half a pending-card test cannot cover: restoring only the
/// questions would make every answered card pending again, so a restart would
/// silently ask the person to approve work twice — or, worse, erase the denial
/// the exploration plugin remembers.
#[test]
fn answered_decisions_survive_a_daemon_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start("decisionrestart");
    let mut client = daemon.client();

    let propose = |client: &mut Client, id: &str, kind: &str, limit: f64| {
        let spec = serde_json::json!({
            "id": id, "name": format!("{id} probe"), "kind": kind, "limit": limit,
        });
        let response = client.call(
            "ProposeWatch",
            serde_json::json!({ "spec": spec, "why": "needs a verdict" }),
        );
        assert_eq!(response["ok"], "Yes", "proposal refused: {response}");
        response["payload"]["decision"]
            .as_str()
            .expect("decision id")
            .to_string()
    };
    let approved = propose(&mut client, "decided-ok", "disk", 42.0);
    let denied = propose(&mut client, "decided-no", "load", 88.0);
    assert_eq!(
        client.call(
            "Decide",
            serde_json::json!({ "decision": approved, "approve": true })
        )["ok"],
        "Yes"
    );
    assert_eq!(
        client.call(
            "Decide",
            serde_json::json!({ "decision": denied, "approve": false })
        )["ok"],
        "Yes"
    );

    // Crash and reload from the store: both verdicts must still be there, with
    // the states they were given.
    let daemon = daemon.restart();
    let mut client = daemon.client();
    let view = client.call("View", serde_json::Value::Null)["payload"].clone();
    let cards = view["decisions"].as_array().cloned().unwrap_or_default();
    for (id, expected) in [(approved.as_str(), "approved"), (denied.as_str(), "denied")] {
        let card = cards
            .iter()
            .find(|d| d["id"] == id)
            .unwrap_or_else(|| panic!("decision {id} must survive the restart: {cards:?}"));
        assert_eq!(
            card["state"], expected,
            "the recorded verdict must survive, not reset to pending: {card}"
        );
    }

    // And the verdict is durable in the strong sense: answering again is
    // refused, which can only be true if the store carried the answer.
    let again = client.call(
        "Decide",
        serde_json::json!({ "decision": approved, "approve": true }),
    );
    assert_eq!(
        again["ok"], "No",
        "an answered card is not answerable: {again}"
    );
    assert!(
        again["error"]
            .as_str()
            .unwrap_or_default()
            .contains("already answered"),
        "the refusal must say the card was answered: {again}"
    );

    // The approved monitor is on the board and the denied one is not: the
    // verdicts were applied, not merely remembered as text.
    let watches: Vec<String> = view["watch"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|row| row["id"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        watches.contains(&"decided-ok".to_string()),
        "the approved monitor must be installed: {watches:?}"
    );
    assert!(
        !watches.contains(&"decided-no".to_string()),
        "the denied monitor must stay off the board: {watches:?}"
    );
}

/// A store that cannot be read must stop the daemon, not be silently emptied.
///
/// The failure mode this pins down is the destructive one: starting from a
/// default `Persisted`, then saving the first pass, would write an empty board
/// over a database full of the person's tickets and decisions.
#[test]
fn a_store_that_cannot_be_opened_refuses_to_start() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = fresh_sandbox("badstore");
    // A file where SQLite expects its header: opening succeeds lazily, so the
    // failure surfaces when the schema is created or read — the exact path a
    // real corrupt database takes.
    let store_path = root.join("data/aish/supervisor.db");
    std::fs::create_dir_all(store_path.parent().expect("parent")).expect("dirs");
    let garbage = b"this is not a supervisor database\n";
    std::fs::write(&store_path, garbage).expect("corrupt store");

    // Bounded, because a daemon that *did* start would sit in its accept loop
    // and turn this test into a hang instead of a failure.
    let mut child = daemon_command(&root, &[])
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .expect("spawn daemon");
    let deadline = Instant::now() + READY_TIMEOUT;
    let status = loop {
        match child.try_wait().expect("wait") {
            Some(status) => break status,
            None if Instant::now() > deadline => {
                // SAFETY: the group is the one this test created and the child
                // is not reaped yet.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.wait();
                panic!("a daemon with an unreadable store must exit instead of serving");
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        let _ = pipe.read_to_string(&mut stderr);
    }

    assert!(
        !status.success(),
        "a daemon that cannot read its store must not run: stderr {stderr}"
    );
    assert_eq!(
        status.code(),
        Some(1),
        "a broken store is a startup failure with the daemon's exit code: {stderr}"
    );
    assert!(
        stderr.contains("store open") || stderr.contains("store load"),
        "the error must name the store, not something downstream: {stderr}"
    );
    // The listener is bound before the store is opened, so a leftover socket
    // file proves nothing: the exit status above is the proof that nothing
    // served the person's board.
    // The unreadable file is left exactly as it was: refusing to start is the
    // whole remedy, and overwriting it would destroy whatever a recovery could
    // still read.
    assert_eq!(
        std::fs::read(&store_path).expect("store still there"),
        garbage.to_vec(),
        "the failed start must not rewrite the store it could not read"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// With `supervisor.enabled: false` the daemon must refuse to start: no
/// socket take-over, no store ownership, no pass loop.
///
/// A config that says the feature is off outranks a stale `/tmp` socket or an
/// OS unit that still wants to run the daemon — an explicit refusal is the
/// honest answer, and it leaves nothing behind to clean up.
#[test]
fn a_disabled_supervisor_refuses_to_start_the_daemon() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = fresh_sandbox("switch-off");
    // The master switch goes into the config the daemon reads.
    let config_path = root.join("config/aish/config.yaml");
    std::fs::write(
        &config_path,
        "model: probe-model\napi_key: probe-key\napi_base: http://127.0.0.1:9/v1\n\
         check_update_on_startup: false\nsupervisor:\n  enabled: false\n",
    )
    .expect("config");

    // Bounded: a daemon that *did* start serves forever and this test would
    // hang instead of fail.
    let mut child = daemon_command(&root, &[])
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .expect("spawn daemon");
    let deadline = Instant::now() + READY_TIMEOUT;
    let status = loop {
        match child.try_wait().expect("wait") {
            Some(status) => break status,
            None if Instant::now() > deadline => {
                // SAFETY: the group is the one this test created and the child
                // is not reaped yet.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.wait();
                panic!("a disabled supervisor must refuse the daemon instead of serving");
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        let _ = pipe.read_to_string(&mut stderr);
    }

    assert!(
        !status.success(),
        "a disabled supervisor must not run a daemon: stderr {stderr}"
    );
    assert!(
        stderr.contains("supervisor feature is disabled"),
        "the refusal must name the switch, not something downstream: {stderr}"
    );
    // Taking nothing over means leaving nothing behind: no store, no socket.
    assert!(
        !root.join("data/aish/supervisor.db").exists(),
        "the daemon must not even create the store while disabled"
    );
    assert!(
        !root.join("run/supervisor.sock").exists(),
        "the daemon must not bind the socket while disabled"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A config that cannot be parsed must refuse the daemon too: defaulting to
/// the shipped config there would be fail-open — a broken YAML silently
/// starting the feature the user never asked for. The refusal names the
/// config, not the switch, so the person fixes the right file.
#[test]
fn a_broken_config_config_refuses_the_daemon_fail_closed() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = fresh_sandbox("config-broken");
    // Overwrite the sandbox config with unparseable YAML.
    let config_path = root.join("config/aish/config.yaml");
    std::fs::write(&config_path, "supervisor:\n  enabled: [unclosed\n").expect("broken config");

    let mut child = daemon_command(&root, &[])
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .expect("spawn daemon");
    let deadline = Instant::now() + READY_TIMEOUT;
    let status = loop {
        match child.try_wait().expect("wait") {
            Some(status) => break status,
            None if Instant::now() > deadline => {
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.wait();
                panic!("a broken config must refuse the daemon instead of serving");
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        let _ = pipe.read_to_string(&mut stderr);
    }

    assert!(
        !status.success(),
        "a broken config must not fall back to defaults and run: stderr {stderr}"
    );
    assert!(
        stderr.contains("config load failed"),
        "the refusal must attribute the failure to the config, not the switch: {stderr}"
    );
    assert!(
        !root.join("run/supervisor.sock").exists(),
        "the daemon must not bind the socket on a config-load failure"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A daemon whose worker is a scripted one (the real daemon, a deterministic
/// worker), so a multi-round conversation can be driven end to end.
struct ScriptedDaemon {
    daemon: Daemon,
}

impl ScriptedDaemon {
    fn start(case: &str, script: &str) -> Self {
        Self::start_with(case, script, None, "")
    }

    /// Start with a loopback model provider for reviews and extra config lines.
    ///
    /// The worker is scripted, but the daemon's autonomous review round is a
    /// *real* completion: it derives a tool-less session from the config and
    /// calls it. Pointing that session at a loopback provider is what lets an
    /// end-to-end test assert that a ready card is actually reviewed and the
    /// ticket ends, with no model and no network.
    fn start_with(
        case: &str,
        script: &str,
        provider: Option<&ReviewProvider>,
        config_extra: &str,
    ) -> Self {
        let root = fresh_sandbox(&format!("script-{case}"));
        let script_path = root.join("turns.jsonl");
        std::fs::write(&script_path, script).expect("script");
        if let Some(provider) = provider {
            // The sandbox config names the fake endpoint; the review session is
            // built from the same config the workers use. Proactive default-on
            // is disabled for these deterministic worker/review tests so its
            // background model call cannot consume scripted provider replies.
            let supervisor_extra = if let Some(rest) = config_extra.strip_prefix("supervisor:\n") {
                format!("supervisor:\n  proactive:\n    mode: legacy\n{rest}")
            } else {
                format!("{config_extra}supervisor:\n  proactive:\n    mode: legacy\n")
            };
            let config_path = root.join("config/aish/config.yaml");
            std::fs::write(
                &config_path,
                format!(
                    "model: probe-model\napi_key: probe-key\napi_base: {}\n\
                     check_update_on_startup: false\n{supervisor_extra}",
                    provider.url
                ),
            )
            .expect("config");
        }
        let daemon = spawn_daemon(
            &root,
            &[
                std::ffi::OsStr::new("--supervisor-script"),
                script_path.as_os_str(),
            ],
        );
        Self { daemon }
    }
}

/// A loopback OpenAI-compatible endpoint that answers a review round.
///
/// The daemon's autonomous review is one completion whose answer is a JSON
/// object (the verdict). This provider answers every request with the same
/// bodies from a queue, and captures what it was asked, so a test can assert the
/// prompt really carried the worker's card and that a verdict reached the
/// supervisor.
struct ReviewProvider {
    url: String,
    bodies: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
}

impl ReviewProvider {
    fn start(replies: Vec<String>) -> Self {
        use std::io::Read as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind review provider");
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let captured = Arc::clone(&bodies);
        let stop = Arc::clone(&shutdown);
        std::thread::spawn(move || {
            let mut queue = replies.into_iter();
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Read the request so the client does not block, then
                        // answer from the script. A request past the end gets
                        // one "accept" so a stray retry cannot wedge the test.
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 8192];
                        let header_end = loop {
                            let n = match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => n,
                            };
                            buf.extend_from_slice(&chunk[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                        };
                        let Some(header_end) = header_end else {
                            continue;
                        };
                        let length = String::from_utf8_lossy(&buf[..header_end])
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        while buf.len() < header_end + length {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        captured
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(String::from_utf8_lossy(&buf[header_end..]).to_string());
                        let content = queue.next().unwrap_or_else(|| {
                            r#"{"message":"","accept":true,"acceptance":[],"steps":[]}"#.to_string()
                        });
                        let payload = serde_json::json!({
                            "id": "chatcmpl-mock",
                            "object": "chat.completion",
                            "choices": [{
                                "index": 0,
                                "message": {"role": "assistant", "content": content},
                                "finish_reason": "stop",
                            }],
                            "usage": {"prompt_tokens": 40, "completion_tokens": 12, "total_tokens": 52},
                        })
                        .to_string();
                        let http = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(http.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/v1"),
            bodies,
            shutdown,
        }
    }

    fn bodies(&self) -> Vec<String> {
        self.bodies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Drop for ReviewProvider {
    fn drop(&mut self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A multi-round ticket against the real daemon: a worker that reports progress,
/// asks a question, is answered, and then finishes — with tool rows, context
/// depth and the resulting card all coming from the daemon's own projection.
#[test]
fn a_multi_round_ticket_goes_question_answer_finish_through_the_real_daemon() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Two turns: the worker inspects, then asks; the answer releases the second
    // round, which finishes. Written as JSON lines so the script is readable and
    // a bad line fails startup with its number.
    let script = concat!(
        r#"{"report":"waiting","question":"which branch?","context":12,"tools":[{"name":"bash","target":"git branch","ok":true}]}"#,
        "\n",
        r#"{"report":"ready","summary":"released the fix on main","context":31,"tools":[{"name":"edit_file","target":"CHANGELOG.md +4 -0","ok":true}]}"#,
        "\n",
    );
    let scripted = ScriptedDaemon::start("multiround", script);
    let mut client = scripted.daemon.client();

    client.delegate("task-1", "release the fix", "sess-1");
    // Round 1: the ticket reaches "awaiting answer" and its session row shows the
    // tool it ran and the context depth the worker reported.
    let waiting = wait_for(
        || {
            let mut c = scripted.daemon.client();
            let view = c.call("View", serde_json::Value::Null)["payload"].clone();
            view["rows"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .any(|row| row["id"] == "tk-task-1" && row["question"].as_str().is_some())
        },
        Duration::from_secs(20),
    );
    assert!(waiting, "the first round must stop and ask");

    let view = client.call("View", serde_json::Value::Null)["payload"].clone();
    let row = view["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|row| row["id"] == "tk-task-1")
        .expect("ticket");
    assert_eq!(row["question"], "which branch?");
    let session = view["sessions"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|s| s["ticket"] == "tk-task-1")
        .expect("session row");
    assert_eq!(
        session["ctx_percent"], 12,
        "the context depth the worker reported must reach the board"
    );
    let tools = session["tools"].as_array().cloned().unwrap_or_default();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "bash");
    assert_eq!(tools[0]["ok"], true);
    let tail: Vec<String> = row["output_tail"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|line| line.as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        tail.iter().any(|line| line.contains("bash")),
        "the tool call must be visible in the window: {tail:?}"
    );

    // Round 2: the answer releases the ticket, which now finishes.
    let answered = client.call(
        "Answer",
        serde_json::json!({ "ticket": "tk-task-1", "text": "main" }),
    );
    assert_eq!(answered["ok"], "Yes", "answer refused: {answered}");

    // `Ready` means "finished, awaiting review": the second round ends in
    // `Person(Review)`, which is what accepting work is for. Getting to review
    // is the observable proof that the answer released the turn.
    let reviewed = wait_for(
        || {
            let mut c = scripted.daemon.client();
            let view = c.call("View", serde_json::Value::Null)["payload"].clone();
            view["rows"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .any(|row| {
                    let stage = row["stage"].as_str().unwrap_or_default();
                    row["id"] == "tk-task-1" && (stage.starts_with("Person") || stage == "Ended")
                })
        },
        Duration::from_secs(20),
    );
    assert!(reviewed, "the answered ticket must run its second round");

    // Read the board *before* accepting: accepting ends the ticket and drops
    // its session row, which is the pane's "finished tickets stop showing a
    // worker" rule. The second round's reading is what proves the answer
    // released a *new* turn rather than the first one re-reporting.
    let view = client.call("View", serde_json::Value::Null)["payload"].clone();
    let sessions = view["sessions"].as_array().cloned().unwrap_or_default();
    let session = sessions
        .iter()
        .find(|s| s["ticket"] == "tk-task-1")
        .expect("session row");
    assert_eq!(session["ctx_percent"], 31, "the second round's depth");
    assert_eq!(session["state"], "idle", "the turn that finished is idle");
    assert_eq!(
        sessions
            .iter()
            .filter(|s| s["ticket"] == "tk-task-1")
            .count(),
        1,
        "one ticket is one session row"
    );
    let row = view["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|row| row["id"] == "tk-task-1")
        .expect("ticket");
    assert!(
        row["stage"]
            .as_str()
            .unwrap_or_default()
            .starts_with("Person"),
        "finished-but-unaccepted work waits for review: {row}"
    );

    // Accepting ends it, as it does from the panel, and the session row goes.
    let accepted = client.call("Accept", serde_json::json!({ "ticket": "tk-task-1" }));
    assert_eq!(accepted["ok"], "Yes", "accept refused: {accepted}");
    let view = client.call("View", serde_json::Value::Null)["payload"].clone();
    let row = view["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|row| row["id"] == "tk-task-1")
        .expect("ticket");
    assert_eq!(row["stage"], "Ended");
    // Accepting retires the session: the daemon may still append an idle
    // placeholder row so the ticket stays selectable, but it must never claim
    // the worker is running or waiting, and it must not carry a tool call or an
    // approval from the finished turn.
    for session in view["sessions"].as_array().cloned().unwrap_or_default() {
        if session["ticket"] != "tk-task-1" {
            continue;
        }
        let state = session["state"].as_str().unwrap_or_default();
        assert!(
            state == "idle",
            "an accepted ticket's session must be idle, not {state}: {session}"
        );
        assert_eq!(
            session["tools"].as_array().map(|tools| tools.len()),
            Some(0),
            "a retired session keeps no tool calls: {session}"
        );
        assert!(
            session["approval"].is_null(),
            "a retired session has no open approval: {session}"
        );
    }
}

#[test]
fn a_script_that_runs_out_of_turns_fails_the_ticket_instead_of_hanging() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // One turn, but the ticket gets two: the second must report a failure rather
    // than leaving the board spinning forever.
    let scripted = ScriptedDaemon::start(
        "scriptend",
        "{\"report\":\"waiting\",\"question\":\"go on?\"}\n",
    );
    let mut client = scripted.daemon.client();
    client.delegate("task-1", "start", "sess-1");
    assert!(wait_for(
        || {
            let mut c = scripted.daemon.client();
            let view = c.call("View", serde_json::Value::Null)["payload"].clone();
            view["rows"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .any(|row| row["id"] == "tk-task-1" && row["question"].as_str().is_some())
        },
        Duration::from_secs(20),
    ));
    client.call(
        "Answer",
        serde_json::json!({ "ticket": "tk-task-1", "text": "yes" }),
    );
    // A worker that reports `Failed` hands the ticket to a person: it stops
    // running, which is the property under test. It is not "Ended" — the
    // failure may still be retried, and the board must show it as needing
    // attention rather than as finished.
    let failed = wait_for(
        || {
            let mut c = scripted.daemon.client();
            let view = c.call("View", serde_json::Value::Null)["payload"].clone();
            view["rows"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .any(|row| row["id"] == "tk-task-1" && row["stage"] == "Person(Failed)")
        },
        Duration::from_secs(20),
    );
    assert!(
        failed,
        "an exhausted script must stop the ticket for a person, not leave it working forever"
    );
    // The row must carry the failure's own words, and it must be retryable:
    // a `Failed` row with an empty detail tells a person nothing about what
    // went wrong, and one that is not retryable leaves the work stuck.
    let mut c = scripted.daemon.client();
    let row = c
        .view_rows()
        .into_iter()
        .find(|row| row["id"] == "tk-task-1")
        .expect("ticket row");
    assert!(
        row["retryable"].as_bool().unwrap_or(false),
        "a failed ticket is retryable: {row}"
    );
    assert!(
        row["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("ran out of turns"),
        "the worker's reason is the row's detail: {row}"
    );
    // The daemon must stay responsive after a turn that produced nothing:
    // the pass loop is still dispatching, `View` still answers, and a person
    // can still stop the ticket.
    let mut c = scripted.daemon.client();
    assert!(c.ping(), "the daemon must still answer after a dead turn");
    let stopped = c.call("Stop", serde_json::json!({ "ticket": "tk-task-1" }));
    assert_eq!(
        stopped["ok"], "Yes",
        "a person can still stop it: {stopped}"
    );
    let view = c.call("View", serde_json::Value::Null)["payload"].clone();
    let row = view["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|row| row["id"] == "tk-task-1")
        .expect("ticket");
    assert_eq!(row["stage"], "Ended", "stopping ends it: {row}");

    // Generation fence, through the real socket: the turn that was running when
    // the ticket was stopped must not publish a session row afterwards. The
    // daemon may keep an idle placeholder so the ticket stays selectable, but it
    // must carry no tool call and no open approval from the retired turn.
    let settled = wait_for(
        || {
            let mut c = scripted.daemon.client();
            let payload = c.call("View", serde_json::Value::Null)["payload"].clone();
            payload["sessions"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter(|session| session["ticket"] == "tk-task-1")
                .all(|session| {
                    session["state"] == "idle"
                        && session["tools"]
                            .as_array()
                            .is_none_or(|tools| tools.is_empty())
                        && session["approval"].is_null()
                })
        },
        Duration::from_secs(10),
    );
    assert!(
        settled,
        "a stopped ticket's session must settle to an empty idle row, not keep the retired turn's work"
    );
}

#[test]
fn a_bad_script_line_stops_the_daemon_at_startup_with_its_number() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = fresh_sandbox("badscript");
    let script = root.join("turns.jsonl");
    std::fs::write(&script, "{\"report\":\"ready\"}\n{\"report\":\"bogus\"}\n").expect("script");
    let output = daemon_command(
        &root,
        &[
            std::ffi::OsStr::new("--supervisor-script"),
            script.as_os_str(),
        ],
    )
    .stderr(Stdio::piped())
    .output()
    .expect("spawn");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(2),
        "a bad script is a startup failure: {stderr}"
    );
    assert!(
        stderr.contains("line 2"),
        "the error must name the offending line: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A helper: the row for `ticket`, or `None`.
fn row_of(daemon: &Daemon, ticket: &str) -> Option<serde_json::Value> {
    daemon
        .client()
        .view_rows()
        .into_iter()
        .find(|row| row["id"] == ticket)
}

/// The M1 closure, with no board open: a worker reports `ready`, and the daemon
/// reviews its own card and ends the ticket.
///
/// This is the reported defect end to end. The review round used to live in the
/// panel's idle tick, so a finished ticket stayed on `Person(Review)` forever
/// unless somebody had the board open — 2 s of work followed by a permanent
/// wait. The daemon is the process that owns the tickets, so it has to read the
/// card: this asserts the *real* daemon (socket, store, pass loop, a loopback
/// model) takes the verdict and ends the work without any client asking.
#[test]
fn the_daemon_reviews_a_ready_card_and_ends_the_ticket_with_no_board_open() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // The review's answer: accept the work, no criteria listed, no follow-ups.
    let provider = ReviewProvider::start(vec![
        r#"{"message":"the probe finished cleanly","accept":true,"acceptance":[],"steps":[]}"#
            .to_string(),
    ]);
    let scripted = ScriptedDaemon::start_with(
        "autoreview-accept",
        "{\"report\":\"ready\",\"summary\":\"checked memory: 3.1 GiB available\"}\n",
        Some(&provider),
        "",
    );
    let mut client = scripted.daemon.client();
    client.delegate("task-1", "check available memory", "sess-1");

    // The worker's card has to land first, and the row is briefly on review.
    assert!(
        wait_for(
            || {
                row_of(&scripted.daemon, "tk-task-1")
                    .is_some_and(|row| row["stage"] == "Person(Review)")
            },
            Duration::from_secs(20)
        ) || row_of(&scripted.daemon, "tk-task-1").is_some_and(|row| row["stage"] == "Ended"),
        "the worker's ready card must reach the board; row={:?}; log={}",
        row_of(&scripted.daemon, "tk-task-1"),
        std::fs::read_to_string(scripted.daemon.root.join("daemon.log")).unwrap_or_default()
    );

    // The daemon reviews it on its own — no client, no board — and accepts.
    let ended = wait_for(
        || row_of(&scripted.daemon, "tk-task-1").is_some_and(|row| row["stage"] == "Ended"),
        Duration::from_secs(30),
    );
    assert!(
        ended,
        "the daemon must review its own ready card and end the ticket; row={:?}; log={}",
        row_of(&scripted.daemon, "tk-task-1"),
        std::fs::read_to_string(scripted.daemon.root.join("daemon.log")).unwrap_or_default()
    );

    // The review really happened: the provider saw one completion, and the
    // prompt carried the worker's own card, so the verdict was not a guess.
    let bodies = provider.bodies();
    assert_eq!(bodies.len(), 1, "one review round: {bodies:?}");
    assert!(
        bodies[0].contains("3.1 GiB available"),
        "the review prompt must carry the worker's card: {}",
        bodies[0]
    );
    assert!(
        bodies[0].contains("review_reply"),
        "a review round offers only its control-plane tool: {}",
        bodies[0]
    );
    assert!(
        !bodies[0].contains("bash_exec"),
        "a review round must offer no executor tools: {}",
        bodies[0]
    );

    // CHAT carries the verdict as the supervisor's own line, so the person
    // knows the work ended without them.
    let payload = client.call("View", serde_json::Value::Null)["payload"].clone();
    let said = payload["notices"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .any(|notice| {
            notice["text"]
                .as_str()
                .is_some_and(|text| text.contains("完成"))
        });
    assert!(said, "accepting must speak in CHAT: {payload:?}");
}

/// A refused card goes back to the same session with the reviewer's words, and
/// the ticket does not end.
///
/// The other half of the round: work that is not accepted is handed back as a
/// new input on the same ticket (`Supervisor::say`), so the next turn answers
/// the previous report instead of starting from nothing. The assertion is the
/// input existing and the ticket staying open — "refused" must not read as
/// "done".
#[test]
fn a_refused_card_is_handed_back_and_the_ticket_stays_open() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = ReviewProvider::start(vec![
        r#"{"message":"the report names no path and no line count","accept":false,"acceptance":[],"steps":[]}"#
            .to_string(),
        // A second verdict, in case the daemon hands the work back and the
        // scripted worker's next turn reports ready again: refusing again is
        // fine, but the ticket must not end.
        r#"{"message":"still missing evidence","accept":false,"acceptance":[],"steps":[]}"#
            .to_string(),
    ]);
    // Turn one is the run-out-of-turns card (`scripted` can only report
    // ready/waiting/failed, so a `failed` summary carrying the shared
    // `out of turn budget` tag is the same card the board sees from a real
    // budget-exhausted worker). Turn two is the hand-back running again; it
    // stops on a question so the ticket settles in a stable, observable state
    // instead of racing the scripted queue.
    let scripted = ScriptedDaemon::start_with(
        "autoreview-refuse",
        "{\"report\":\"failed\",\"summary\":\"out of turn budget (the 3-turn budget): the work is incomplete\"}\n\
         {\"report\":\"waiting\",\"question\":\"which route should I use?\"}\n",
        Some(&provider),
        "",
    );
    let mut client = scripted.daemon.client();
    client.delegate("task-1", "check available memory", "sess-1");

    // The hand-back is an input on the same ticket, so the scripted worker's
    // second turn runs — and that turn asks a question, which is observable.
    // Waiting on that is race-free: the intermediate `Person(Failed)` stage is
    // transient (the reviewer may act before a poll sees it), while a second
    // turn can only run if the reviewer handed the work back.
    let handed_back = wait_for(
        || {
            row_of(&scripted.daemon, "tk-task-1").is_some_and(|row| {
                row["question"]
                    .as_str()
                    .is_some_and(|question| question.contains("which route"))
            })
        },
        Duration::from_secs(30),
    );
    let row = row_of(&scripted.daemon, "tk-task-1").expect("row");
    assert!(
        handed_back,
        "a refused card must be handed back to the same session; row={row:?}; log={}",
        std::fs::read_to_string(scripted.daemon.root.join("daemon.log")).unwrap_or_default()
    );
    assert_ne!(
        row["stage"], "Ended",
        "a refusal must not end the ticket: {row:?}"
    );
    assert!(
        !provider.bodies().is_empty(),
        "the daemon must have run the review round"
    );
    // The hand-back line is in CHAT: a refusal the person cannot see is a
    // ticket that silently stopped.
    let payload = client.call("View", serde_json::Value::Null)["payload"].clone();
    let said = payload["notices"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .any(|notice| {
            notice["text"].as_str().is_some_and(|text| {
                text.contains("继续") || text.contains("复盘") || text.contains("验收")
            })
        });
    assert!(said, "the hand-back must speak in CHAT: {payload:?}");
}

/// With the allowance spent and a card still waiting, the daemon delivers it
/// instead of nagging.
///
/// The budget is the panel's own (`MAX_ROUNDS_PER_SESSION`); the daemon honors
/// the same numbers. Each finished ticket costs one round, so eight accepted
/// cards exhaust the session allowance; the ninth card must not buy a round. It
/// also must not sit on the board behind a "留给你确认" reminder: the worker
/// produced a result, so the daemon accepts the ticket and CHAT says what came
/// back. The person asked for the work, not for a second reading of it.
#[test]
fn a_spent_review_allowance_delivers_the_waiting_card_instead_of_nagging() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Every reply accepts, so each reviewed ticket ends and the allowance is
    // spent cleanly. Past the eighth, the provider must not be called again.
    let provider = ReviewProvider::start(vec![
        r#"{"message":"done","accept":true,"acceptance":[],"steps":[]}"#.to_string();
        8
    ]);
    // Nine tickets on nine threads: a second request on the same thread is a
    // follow-up on the existing ticket, which would test the per-ticket cap
    // instead of the session one.
    let script = (1..=9)
        .map(|n| format!("{{\"report\":\"ready\",\"summary\":\"task {n} finished\"}}\n"))
        .collect::<String>();
    let scripted = ScriptedDaemon::start_with("autoreview-budget", &script, Some(&provider), "");
    let mut client = scripted.daemon.client();
    for n in 1..=9 {
        client.delegate(
            &format!("task-{n}"),
            &format!("task number {n}"),
            &format!("sess-{n}"),
        );
    }

    // Eight rounds run, one per ticket: every accepted card charges one.
    let spent = wait_for(|| provider.bodies().len() >= 8, Duration::from_secs(60));
    assert!(
        spent,
        "the daemon must spend its review allowance; rounds={}; rows={:?}; log={}",
        provider.bodies().len(),
        scripted.daemon.client().view_rows(),
        std::fs::read_to_string(scripted.daemon.root.join("daemon.log")).unwrap_or_default()
    );
    // Give a few ticks for a would-be ninth round to be attempted.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        provider.bodies().len(),
        8,
        "a spent allowance must stop the rounds at the session cap"
    );

    // The ninth card is delivered: the ticket ends without a review round, and
    // CHAT carries the result summary rather than a reminder to go read it.
    let ended = wait_for(
        || row_of(&scripted.daemon, "tk-task-9").is_some_and(|row| row["stage"] == "Ended"),
        Duration::from_secs(20),
    );
    assert!(
        ended,
        "the waiting card must be delivered once the allowance is spent; row={:?}; log={}",
        row_of(&scripted.daemon, "tk-task-9"),
        std::fs::read_to_string(scripted.daemon.root.join("daemon.log")).unwrap_or_default()
    );

    // A fresh connection: the daemon closes an idle one after its read timeout,
    // and this test waits out the whole review allowance.
    let payload = scripted
        .daemon
        .client()
        .call("View", serde_json::Value::Null)["payload"]
        .clone();
    let texts: Vec<String> = payload["notices"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|notice| notice["text"].as_str().map(str::to_string))
        .collect();
    // Filter on the delivery marker, not on the card's text: the scripted
    // worker echoes the next task's name, so ticket 8's completion line can
    // quote "task 9 finished" too (observed on the arm64 runner).
    let delivered: Vec<&String> = texts
        .iter()
        .filter(|text| text.contains("已交付（未复核）"))
        .collect();
    assert_eq!(
        delivered.len(),
        1,
        "the delivered card is reported exactly once: {texts:?}"
    );
    assert!(
        delivered[0].contains("task number 9"),
        "the line names the ticket whose allowance ran out: {delivered:?}"
    );
    let summaries: Vec<&String> = texts
        .iter()
        .filter(|text| text.contains("已交付 1 项"))
        .collect();
    assert_eq!(
        summaries.len(),
        1,
        "the pass closes with one summary line: {texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("留给你确认")),
        "the board must stop asking for a second reading: {texts:?}"
    );
}

/// Accepting a card names the paths its tools produced.
///
/// "Done" alone leaves the person to open the card to find out *what* was
/// produced. The acceptance line therefore appends the artifact paths the
/// session row recorded, so the result is readable in CHAT.
#[test]
fn an_accepted_card_names_its_artifact_paths_in_chat() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = ReviewProvider::start(vec![
        r#"{"message":"the parser change is in","accept":true,"acceptance":[],"steps":[]}"#
            .to_string(),
    ]);
    let scripted = ScriptedDaemon::start_with(
        "autoreview-artifacts",
        "{\"report\":\"ready\",\"summary\":\"rewrote the parser\",\
         \"tools\":[{\"name\":\"write_file\",\"target\":\"src/parse.rs\",\"ok\":true}]}\n",
        Some(&provider),
        "",
    );
    let mut client = scripted.daemon.client();
    client.delegate("task-1", "rewrite the parser", "sess-1");

    let ended = wait_for(
        || row_of(&scripted.daemon, "tk-task-1").is_some_and(|row| row["stage"] == "Ended"),
        Duration::from_secs(30),
    );
    assert!(
        ended,
        "the daemon must review and accept the card; row={:?}; log={}",
        row_of(&scripted.daemon, "tk-task-1"),
        std::fs::read_to_string(scripted.daemon.root.join("daemon.log")).unwrap_or_default()
    );

    let payload = client.call("View", serde_json::Value::Null)["payload"].clone();
    let accepted = payload["notices"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|notice| notice["text"].as_str().map(str::to_string))
        .find(|text| text.contains("完成"))
        .unwrap_or_else(|| panic!("the acceptance must speak in CHAT: {payload:?}"));
    assert!(
        accepted.contains("src/parse.rs"),
        "the acceptance line must name the artifact: {accepted}"
    );
    assert!(
        accepted.contains("rewrote the parser"),
        "the acceptance line must carry the result summary: {accepted}"
    );
}

/// Accepting during review releases the dependents, so a plan does not stall on
/// a person's acknowledgement.
///
/// A two-step plan runs its root, which the daemon reviews and accepts; that
/// acceptance must be what starts the dependent. Without the release the board
/// would hold the downstream ticket forever, which is the same "work done, work
/// never followed" stall as the original defect, one level down.
#[test]
fn auto_accepting_a_root_releases_its_dependent() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = ReviewProvider::start(vec![
        r#"{"message":"root done","accept":true,"acceptance":[],"steps":[]}"#.to_string(),
        // The dependent's own card, if it reaches review before the assertion.
        r#"{"message":"dependent done","accept":true,"acceptance":[],"steps":[]}"#.to_string(),
    ]);
    let scripted = ScriptedDaemon::start_with(
        "autoreview-dependent",
        "{\"report\":\"ready\",\"summary\":\"backed up the release\"}\n\
         {\"report\":\"ready\",\"summary\":\"rotated the token\"}\n",
        Some(&provider),
        "",
    );
    let mut client = scripted.daemon.client();
    let steps = serde_json::json!([
        {
            "id": "backup", "title": "back up the release",
            "prompt": "back up the release directory",
            "depends_on": [], "priority": 0, "acceptance": []
        },
        {
            "id": "rotate", "title": "rotate the token",
            "prompt": "rotate the staging token",
            "depends_on": ["backup"], "priority": 0, "acceptance": []
        }
    ]);
    let response = client.call(
        "AcceptPlan",
        serde_json::json!({ "thread": "thread-plan", "goal": "ship the release", "steps": steps }),
    );
    assert_eq!(response["ok"], "Yes", "AcceptPlan refused: {response}");

    // The dependent really ran: its own report ("rotated the token") is only
    // produced by the dependent's worker turn, and that turn can only be
    // dispatched once the root was accepted. The row's card persists after the
    // ticket ends, so the assertion holds whether the daemon reviewed the
    // dependent already or it is still on the board.
    let dependent_ran = wait_for(
        || {
            let payload = scripted
                .daemon
                .client()
                .call("View", serde_json::Value::Null)["payload"]
                .clone();
            let rows = payload["rows"].as_array().cloned().unwrap_or_default();
            rows.iter().any(|row| {
                row["title"] == "rotate the token"
                    && row["detail"]
                        .as_str()
                        .is_some_and(|detail| detail.contains("rotated the token"))
            })
        },
        Duration::from_secs(40),
    );
    assert!(
        dependent_ran,
        "an auto-accepted root must release its dependent; rows={:?}; log={}",
        scripted.daemon.client().view_rows(),
        std::fs::read_to_string(scripted.daemon.root.join("daemon.log")).unwrap_or_default()
    );
}

/// `supervisor.auto_review: false` restores "finished work waits for me".
///
/// The switch is what an operator who wants to read every verdict sets; it must
/// turn the round off entirely, not slow it down. The card stays on review and
/// the model is never called.
#[test]
fn auto_review_off_leaves_the_card_for_the_person() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = ReviewProvider::start(vec![
        r#"{"message":"should not be asked","accept":true,"acceptance":[],"steps":[]}"#.to_string(),
    ]);
    let scripted = ScriptedDaemon::start_with(
        "autoreview-off",
        "{\"report\":\"ready\",\"summary\":\"checked memory: 3.1 GiB available\"}\n",
        Some(&provider),
        "supervisor:\n  auto_review: false\n",
    );
    let mut client = scripted.daemon.client();
    client.delegate("task-1", "check available memory", "sess-1");

    assert!(
        wait_for(
            || {
                row_of(&scripted.daemon, "tk-task-1")
                    .is_some_and(|row| row["stage"] == "Person(Review)")
            },
            Duration::from_secs(20)
        ),
        "the ready card must land on review; log={}",
        std::fs::read_to_string(scripted.daemon.root.join("daemon.log")).unwrap_or_default()
    );
    std::thread::sleep(Duration::from_secs(3));
    let row = row_of(&scripted.daemon, "tk-task-1").expect("row");
    assert_eq!(
        row["stage"], "Person(Review)",
        "with auto_review off the card waits for the person: {row:?}"
    );
    assert!(
        provider.bodies().is_empty(),
        "with auto_review off no review round may run"
    );
}

/// F8.2: `Say` must travel the wire like any other request: a person's follow-up
/// on a live ticket reaches the worker's next turn instead of being refused or
/// dropped at the protocol arm.
#[test]
fn a_say_request_reaches_the_ticket_and_feeds_the_next_turn() {
    // Turn two carries the said words back as its prompt, so the wire arm is
    // proven by the worker's own report.
    let script = concat!(
        r#"{"report":"waiting","question":"what now?"}"#,
        "\n",
        r#"{"report":"ready","summary":"followed the person's instruction"}"#,
        "\n",
    );
    let scripted = ScriptedDaemon::start("say-arm", script);
    let mut client = scripted.daemon.client();
    client.delegate("task-1", "start the work", "sess-1");
    assert!(
        wait_for(
            || {
                row_of(&scripted.daemon, "tk-task-1")
                    .is_some_and(|row| row["question"].as_str().is_some())
            },
            Duration::from_secs(20)
        ),
        "the first round must stop and ask"
    );

    // The answer releases the ticket; the follow-up says something that turn
    // two must see in its own prompt (an input with a `say-` trigger id).
    client.call(
        "Answer",
        serde_json::json!({ "ticket": "tk-task-1", "text": "go on" }),
    );
    let said = client.call(
        "Say",
        serde_json::json!({ "ticket": "tk-task-1", "text": "mention the follow-up" }),
    );
    assert_eq!(said["ok"], "Yes", "say refused: {said}");

    let ready = wait_for(
        || {
            row_of(&scripted.daemon, "tk-task-1")
                .is_some_and(|row| row["stage"] == "Person(Review)" || row["stage"] == "Ended")
        },
        Duration::from_secs(20),
    );
    assert!(
        ready,
        "the said turn must run and report; row={:?}; log={}",
        row_of(&scripted.daemon, "tk-task-1"),
        std::fs::read_to_string(scripted.daemon.root.join("daemon.log")).unwrap_or_default()
    );
}

/// F8.2: `Retry` over the wire brings a failed ticket back as a fresh turn.
/// Only a person-stuck ticket is retryable, so the script fails first.
#[test]
fn a_retry_request_reruns_a_failed_ticket_over_the_wire() {
    let script = concat!(
        r#"{"report":"failed","summary":"the first attempt broke"}"#,
        "\n",
        r#"{"report":"ready","summary":"the retry finished the work"}"#,
        "\n",
    );
    let scripted = ScriptedDaemon::start("retry-arm", script);
    let mut client = scripted.daemon.client();
    client.delegate("task-1", "do the work", "sess-1");
    let failed = wait_for(
        || {
            row_of(&scripted.daemon, "tk-task-1")
                .is_some_and(|row| row["stage"] == "Person(Failed)" && row["retryable"] == true)
        },
        Duration::from_secs(20),
    );
    assert!(
        failed,
        "the failed ticket must be retryable; row={:?}",
        row_of(&scripted.daemon, "tk-task-1")
    );

    let retried = client.call("Retry", serde_json::json!({ "ticket": "tk-task-1" }));
    assert_eq!(retried["ok"], "Yes", "retry refused: {retried}");

    let rerun = wait_for(
        || {
            row_of(&scripted.daemon, "tk-task-1").is_some_and(|row| {
                row["stage"] == "Person(Review)"
                    || row["stage"] == "Ended"
                    || row["stage"] == "Person(Failed)"
            })
        },
        Duration::from_secs(20),
    );
    assert!(
        rerun,
        "the retry must start a second turn; row={:?}; log={}",
        row_of(&scripted.daemon, "tk-task-1"),
        std::fs::read_to_string(scripted.daemon.root.join("daemon.log")).unwrap_or_default()
    );
}

/// F8.2: two clients on the wire at once. Every response must echo the id of
/// its own request — that is the whole guard against interleaved streams, and
/// the daemon serves one thread per connection, so a shared-id regression is
/// what this catches.
#[test]
fn two_concurrent_clients_never_cross_their_ids() {
    let scripted = ScriptedDaemon::start(
        "concurrent-ids",
        r#"{"report":"waiting","question":"holding the ticket open"}"#,
    );
    let mut first = scripted.daemon.client();
    let mut second = scripted.daemon.client();
    assert!(first.ping() && second.ping(), "both clients are live");

    // A few interleaved exchanges; each side checks its own response id.
    let mut first_ids = Vec::new();
    let mut second_ids = Vec::new();
    for round in 0..8u32 {
        let (owner, id) = if round % 2 == 0 {
            (&mut first, format!("first-{round}"))
        } else {
            (&mut second, format!("second-{round}"))
        };
        let request = serde_json::json!({ "id": id, "req": { "op": "Ping" } });
        owner
            .stream
            .write_all(format!("{request}\n").as_bytes())
            .expect("write");
        owner.stream.flush().ok();
        let mut reader = std::io::BufReader::new(owner.stream.try_clone().expect("clone"));
        let mut line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut line).expect("read");
        let response: serde_json::Value = serde_json::from_str(line.trim_end()).expect("json");
        assert_eq!(
            response["id"], id,
            "a response must echo its own request's id, round {round}: {response}"
        );
        if round % 2 == 0 {
            first_ids.push(id);
        } else {
            second_ids.push(id);
        }
    }
    assert_eq!(first_ids.len(), 4);
    assert_eq!(second_ids.len(), 4);
}

// ---------------------------------------------------------------------------
// Regression: the "用 omp 打印 hello" incident.
//
// A finished ticket was followed by a crashed (interrupted, unreported) turn.
// The crashed row hid the ready result behind it, so the ticket never reached
// the review stage, `accept` refused it forever, and the person saw a card they
// could not judge. These two tests drive the real daemon through the shape the
// live store showed: `[ended/ready, interrupted/no-report]`.
// ---------------------------------------------------------------------------

/// A ready card with a crashed tail is still reviewable: the daemon reviews it
/// and ends the ticket without a board open.
#[test]
fn a_ready_result_with_a_crashed_tail_is_still_reviewed_and_ended() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = ReviewProvider::start(vec![
        r#"{"message":"evidence is sufficient","accept":true,"acceptance":[],"steps":[]}"#
            .to_string(),
    ]);
    // One ready turn, then the follow-up the review sends back never answers —
    // the harness ends the worker's script, which is exactly the crashed shape.
    let scripted = ScriptedDaemon::start_with(
        "crashed-tail",
        "{\"report\":\"ready\",\"summary\":\"printed hello and the time; see report.md\"}\n",
        Some(&provider),
        "",
    );
    let mut client = scripted.daemon.client();
    client.delegate("task-1", "print hello and the time with omp", "sess-1");

    assert!(
        wait_for(
            || row_of(&scripted.daemon, "tk-task-1").is_some_and(|row| row["stage"] == "Ended"),
            Duration::from_secs(30)
        ),
        "a ready card must be reviewable even when a later turn crashed; row={:?}; log={}",
        row_of(&scripted.daemon, "tk-task-1"),
        std::fs::read_to_string(scripted.daemon.root.join("daemon.log")).unwrap_or_default()
    );
}

/// The review prompt the shipped daemon sends carries the rules the incident
/// needed: saved-artifact evidence is enough, verification is not the reviewer's
/// job, and the round budget is stated.
#[test]
fn the_shipped_review_prompt_carries_the_incident_rules() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = ReviewProvider::start(vec![r#"{"message":"no work","steps":[]}"#.to_string()]);
    let scripted = ScriptedDaemon::start_with(
        "planner-rules",
        "{\"report\":\"ready\",\"summary\":\"done\"}\n",
        Some(&provider),
        "",
    );
    let mut client = scripted.daemon.client();
    client.delegate("task-1", "用 omp 打印 hello 和当前时间", "sess-1");

    // The daemon's own review prompt is the same session the planner uses, so
    // any captured body proves the shipped prompt text. Give it a moment to
    // reach the provider.
    let _ = wait_for(|| !provider.bodies().is_empty(), Duration::from_secs(20));
    let bodies = provider.bodies();
    assert!(
        !bodies.is_empty(),
        "the daemon must call the model at least once"
    );
    let all = bodies.join("\n");
    for needle in ["report.md", "Review round"] {
        assert!(
            all.contains(needle),
            "the shipped prompt must carry {needle:?}; captured bodies: {}",
            &all[..all.len().min(4000)]
        );
    }
}
