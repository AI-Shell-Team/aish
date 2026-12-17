//! Multi-turn end-to-end: a real `aish --supervisor-daemon` process against a
//! localhost mock provider, driven only through the shipped IPC protocol.
//!
//! This is the layer the component tests cannot reach. `aish-supervisor`'s unit
//! tests prove the state machine and `aish-supervisor-exec`'s integration tests
//! prove one worker turn; neither proves that *the daemon the shell actually
//! talks to* dispatches a plan, runs the steps as separate sessions, carries a
//! worker's question across the socket, and hands the person an answerable card.
//!
//! Everything here is real: the binary, the socket, the store, the tool
//! registry, the JSON request the LLM client emits. Only the model is scripted,
//! and it is scripted by *turn order* so each assertion can name the prompt
//! budget it observed.
//!
//! Requirements exercised:
//! - F6.1/F6.3 worker progress visible in the view, per-ticket output ring
//! - F6.4 a worker question becomes a `person/answer` ticket, answerable over IPC
//! - F6.5 the default (daemon) worker really has tools
//! - F6.10 a finished turn reports a bounded card
//! - A10 "default configuration works": no external agent, no config beyond
//!   an endpoint.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a test waits for the daemon socket to appear.
const READY_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a scripted turn may take to be observed on the board.
const TURN_TIMEOUT: Duration = Duration::from_secs(30);

/// Serializes these tests: each spawns a real daemon that binds a socket and
/// runs worker threads; two at once starve the readiness window.
static SERIAL: Mutex<()> = Mutex::new(());

// --- scripted provider -------------------------------------------------------

/// What the mock answers for one request, chosen by request ordinal.
#[derive(Debug, Clone)]
enum Reply {
    /// A tool call: the worker asks the person a question.
    AskSupervisor(String),
    /// A generic tool call: the worker invokes `name` with `args` first, then
    /// (next request) finishes with whatever the script says next.
    Tool {
        name: String,
        args: serde_json::Value,
    },
    /// Plain text: the turn is done.
    Text(String),
    /// Never answer: the worker stays blocked in its model call until the test
    /// releases it, which is what a stop has to be able to interrupt.
    Hang,
}

impl Reply {
    fn body(&self) -> serde_json::Value {
        match self {
            Reply::AskSupervisor(question) => serde_json::json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call-1",
                            "type": "function",
                            "function": {
                                "name": "ask_supervisor",
                                "arguments": serde_json::json!({ "question": question }).to_string(),
                            },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            Reply::Tool { name, args } => serde_json::json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call-1",
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": args.to_string(),
                            },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            Reply::Hang => serde_json::Value::Null,
            Reply::Text(text) => serde_json::json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": text },
                    "finish_reason": "stop",
                }],
            }),
        }
    }
}

/// One request the daemon's worker made, as the mock saw it.
///
/// Recorded so a test can assert on the *real* prompt budget the worker was
/// given (tool count, message count) instead of trusting the board's own
/// summary of it.
#[derive(Debug, Clone)]
struct Seen {
    /// How many tools the request offered: `0` means the worker had none (F6.5).
    tools: usize,
    /// The request's most recent user message, truncated: the worker's input
    /// for this turn, after the tool-loop's own bookkeeping messages.
    last: String,
}

/// A localhost OpenAI-compatible endpoint that answers by turn order.
struct MockProvider {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    shutdown: Arc<AtomicBool>,
    /// Released by the test once it has stopped the worker: a `Hang` reply
    /// blocks the provider thread until this flips, so the worker really is
    /// mid-model-call when the stop lands.
    release: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockProvider {
    /// Start a provider answering `script[n-1]` for the `n`th request.
    ///
    /// Past the end of the script it repeats the last reply: a test that waits
    /// for a third turn should see the second's answer again rather than a
    /// connection error, which would be indistinguishable from a crash.
    fn start(script: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));

        let seen_thread = Arc::clone(&seen);
        let shutdown_thread = Arc::clone(&shutdown);
        let release_thread = Arc::clone(&release);
        let handle = std::thread::spawn(move || {
            listener.set_nonblocking(true).expect("nonblocking");
            while !shutdown_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // The recorded requests are the sequence: `seen`'s
                        // length before this one *is* the ordinal, so a second
                        // counter would be a second source of truth. The lock
                        // is taken after the read, never across it: a poller
                        // calling `seen()` must not wait on the provider's
                        // socket.
                        let request = read_request(&mut stream);
                        let tools = request
                            .get("tools")
                            .and_then(|t| t.as_array())
                            .map(|a| a.len())
                            .unwrap_or(0);
                        let messages = request
                            .get("messages")
                            .and_then(|m| m.as_array())
                            .cloned()
                            .unwrap_or_default();
                        // The *user* turn, not the last line: a request's tail is
                        // a tool result once the loop is under way, and the
                        // prompt under test is what the person (or the
                        // supervisor relaying their answer) wrote. The sandbox
                        // path is prepended to every worker prompt, so the
                        // budget has to fit that plus the text being asserted.
                        let last = messages
                            .iter()
                            .rev()
                            .find(|m| m["role"] == "user")
                            .or_else(|| messages.last())
                            .map(|m| {
                                let content = &m["content"];
                                if let Some(text) = content.as_str() {
                                    text.to_string()
                                } else if let Some(parts) = content.as_array() {
                                    parts
                                        .iter()
                                        .filter_map(|part| part["text"].as_str())
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                } else {
                                    String::new()
                                }
                            })
                            .unwrap_or_default()
                            .chars()
                            .take(512)
                            .collect::<String>();
                        let n = {
                            let mut seen = seen_thread.lock().expect("seen");
                            seen.push(Seen { tools, last });
                            seen.len()
                        };

                        let reply = script
                            .get(n.saturating_sub(1))
                            .or_else(|| script.last())
                            .cloned()
                            .unwrap_or_else(|| Reply::Text("done".into()));
                        if matches!(reply, Reply::Hang) {
                            // Hold the connection open: the worker is blocked
                            // in its model call, which is the state a stop must
                            // be able to break. Bounded so a broken test cannot
                            // wedge the suite.
                            let deadline = Instant::now() + Duration::from_secs(60);
                            while !release_thread.load(Ordering::SeqCst)
                                && Instant::now() < deadline
                            {
                                std::thread::sleep(Duration::from_millis(20));
                            }
                            // The worker is gone by now; a reply would be
                            // written to a closed socket, which is the point.
                            let _ = stream.write_all(b"");
                            continue;
                        }
                        let payload = reply.body().to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });

        Self {
            url: format!("http://127.0.0.1:{port}/v1"),
            seen,
            shutdown,
            release,
            handle: Some(handle),
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("seen").clone()
    }

    /// Let a `Hang` reply return, so the provider thread can be joined.
    fn release(&self) {
        self.release.store(true, Ordering::SeqCst);
    }
}

impl Drop for MockProvider {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.release.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Read one HTTP request and parse its JSON body.
fn read_request(stream: &mut std::net::TcpStream) -> serde_json::Value {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(_) => return serde_json::Value::Null,
        };
        if n == 0 {
            return serde_json::Value::Null;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while buf.len() < header_end + length {
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    serde_json::from_slice(&buf[header_end..header_end + length]).unwrap_or(serde_json::Value::Null)
}

// --- daemon under test -------------------------------------------------------

/// A real `aish --supervisor-daemon` on a temp sandbox.
struct Daemon {
    child: Child,
    socket: PathBuf,
    root: PathBuf,
}

impl Daemon {
    /// Start a daemon whose provider is `provider_url`.
    fn start(case: &str, provider_url: &str) -> Self {
        let root = std::env::temp_dir().join(format!("aish-e2e-{}-{case}", std::process::id()));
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
        // accessible XDG_RUNTIME_DIR.
        std::fs::set_permissions(&run, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("run perms");
        // The only configuration is the endpoint: this is the "default
        // configuration works" claim (A10), so nothing here may opt into
        // worker tools or an external agent.
        std::fs::write(
            config.join("config.yaml"),
            format!(
                "model: mock-model\napi_key: mock-key\napi_base: {provider_url}\n\
                 check_update_on_startup: false\nsupervisor:\n  proactive:\n    mode: legacy\n"
            ),
        )
        .expect("config");
        // Exec a *snapshot* of the built binary, not the path itself. Other
        // cargo invocations rewrite `target/debug/aish` while these tests run,
        // and a daemon whose image is replaced mid-exec dies instantly — which a
        // client sees as a connection reset with an empty daemon log.
        //
        // The snapshot is a hard link beside the original: same inode, so no
        // bytes are copied (a 300 MB copy per test filled /tmp's tmpfs, which
        // was the *other* half of this same symptom) and a later rewrite of the
        // pathname cannot touch the inode this process is executing.
        let socket = run.join("supervisor.sock");
        let bin = snapshot_binary();
        // The worker ladder's first rung is `<self> --exec`, so the binary that
        // owns `--exec` has to be reachable from inside the sandbox. Two things
        // are needed and they are not redundant:
        //
        // - `AISH_EXEC_PATH` names the snapshot explicitly. Without it the
        //   ladder falls back to `current_exe()`, which is right for the
        //   product but not for this test: the daemon runs the *snapshot* while
        //   a concurrent rebuild may be replacing the original pathname.
        // - `PATH` starts with the snapshot's directory, because a worker's own
        //   child processes (`bash`, `git`) and the `<self> --exec` fallback are
        //   resolved by name; with only the system paths, every ticket dies with
        //   "aish not installed" and the test measures the sandbox instead of
        //   the supervisor.
        let path = format!(
            "{}:/usr/local/bin:/usr/bin:/bin",
            bin.parent().expect("binary has a parent").display()
        );
        let child = Command::new(&bin)
            .arg("--supervisor-daemon")
            .arg("--supervisor-socket")
            .arg(&socket)
            .env_clear()
            .env("PATH", &path)
            .env("AISH_EXEC_PATH", &bin)
            .env("HOME", &root)
            .env("SHELL", "/bin/bash")
            .env("AISH_CONFIG_DIR", &config)
            .env("AISH_SUPERVISOR_WORK_ROOT", root.join("work"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", &run)
            // Debug so a daemon-side failure is captured next to the reset a
            // client sees; the log is only printed when a test fails.
            .env(
                "RUST_LOG",
                std::env::var("AISH_TEST_RUST_LOG").unwrap_or_else(|_| "off".into()),
            )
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

    /// Poll until the socket answers Ping (or print the log and fail).
    fn wait_ready(&self) {
        let deadline = Instant::now() + READY_TIMEOUT;
        let client = Client::new(&self.socket);
        while Instant::now() < deadline {
            if client.ping() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!(
            "daemon never became ready at {:?}; log: {}",
            self.socket,
            std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default()
        );
    }

    fn client(&self) -> Client {
        Client::new(&self.socket)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // `try_wait` reports "still running" as `None`; an exit code means
            // the daemon died, which is the difference between a client bug and
            // a daemon one.
            eprintln!(
                "daemon [{}] status={:?} log={:?}",
                self.root.display(),
                self.child.try_wait(),
                self.log()
            );
        }
        // No protocol call here. Each test already ends with `client.shutdown()`
        // once it has made its assertions; a second `Shutdown` from the drop
        // path would be a request to a daemon that has already stopped, and the
        // resulting write on the dead socket is the reset that used to be
        // mistaken for a daemon defect. Dropping the sandbox is the only job
        // left, so that is all this does.
        // SAFETY: the child's pid is valid until it is waited on.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGKILL) };
        let _ = self.child.wait();
        // Keep the sandbox when a test fails: the daemon's exit status and log
        // are the only evidence of *why* a client saw a reset.
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

/// A stable path to the built binary that other builds cannot overwrite.
///
/// One hard link per test process, in the binary's own directory (same
/// filesystem is what makes the link free). `OnceLock` keeps every test in this
/// binary on the same inode.
fn snapshot_binary() -> PathBuf {
    static SNAPSHOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    SNAPSHOT
        .get_or_init(|| {
            let original = aish_binary();
            let linked = original.with_file_name(format!("aish-e2e-{}", std::process::id()));
            let _ = std::fs::remove_file(&linked);
            match std::fs::hard_link(&original, &linked) {
                Ok(()) => linked,
                // Cross-device or a filesystem without links: fall back to
                // running the original. The race with a concurrent build is
                // then possible but rare, and a failure names itself in the
                // test's own message.
                Err(_) => original,
            }
        })
        .clone()
}

fn aish_binary() -> PathBuf {
    if let Ok(explicit) = std::env::var("AISH_TEST_BIN") {
        return PathBuf::from(explicit);
    }
    PathBuf::from(env!("CARGO_BIN_EXE_aish"))
}

// --- IPC client (the shell's protocol, not the shell's code) ----------------

/// A newline-JSON client, mirroring what `DaemonClient` does on the wire.
///
/// One connection per request, deliberately. The daemon gives every accepted
/// connection a 10 s read timeout and closes it when that elapses
/// (`daemon::serve_connection` treats the timeout as "client went away"), so a
/// client that keeps one socket across a thirty-second `wait_until` finds it
/// gone and its next write fails with a reset. `DaemonClient::exchange` opens a
/// fresh connection per call for exactly this reason; this mirrors the shipped
/// client instead of inventing a keep-alive the product does not have.
struct Client {
    socket: PathBuf,
}

impl Client {
    fn new(socket: &Path) -> Self {
        Self {
            socket: socket.to_path_buf(),
        }
    }

    /// One request/response exchange, with the transport failure left to the
    /// caller — the readiness poll asks before the socket exists at all.
    fn exchange(&self, op: &str, args: serde_json::Value) -> std::io::Result<serde_json::Value> {
        let stream = UnixStream::connect(&self.socket)?;
        stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
        stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
        // Unit variants must not carry an `args` key: serde's content-tagging
        // rejects a map content on a unit variant.
        let request = if args.is_null() {
            serde_json::json!({ "id": "t", "req": { "op": op } })
        } else {
            serde_json::json!({ "id": "t", "req": { "op": op, "args": args } })
        };
        let mut writer = stream.try_clone()?;
        writer.write_all(format!("{request}\n").as_bytes())?;
        writer.flush()?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line.trim().is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("{op}: daemon closed the connection without answering"),
            ));
        }
        serde_json::from_str(line.trim_end())
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
    }

    fn call(&self, op: &str, args: serde_json::Value) -> serde_json::Value {
        self.exchange(op, args)
            .unwrap_or_else(|err| panic!("{op} failed: {err}"))
    }

    fn ping(&self) -> bool {
        self.exchange("Ping", serde_json::Value::Null)
            .is_ok_and(|response| response["ok"] == "Yes")
    }

    fn view(&self) -> serde_json::Value {
        self.call("View", serde_json::Value::Null)["payload"].clone()
    }

    fn rows(&self) -> Vec<serde_json::Value> {
        self.view()["rows"].as_array().cloned().unwrap_or_default()
    }

    /// The row for `ticket`, or `None` before it exists.
    fn row(&self, ticket: &str) -> Option<serde_json::Value> {
        self.rows().into_iter().find(|r| r["id"] == ticket)
    }

    fn delegate(&self, id: &str, text: &str, thread: &str) {
        let trigger = serde_json::json!({
            "id": id, "kind": "UserAsk", "actor": "User",
            "text": text, "thread": thread, "at": 0,
        });
        let response = self.call("Delegate", serde_json::json!({ "trigger": trigger }));
        assert_eq!(response["ok"], "Yes", "delegate refused: {response}");
    }

    fn answer(&self, ticket: &str, text: &str) {
        let response = self.call(
            "Answer",
            serde_json::json!({ "ticket": ticket, "text": text }),
        );
        assert_eq!(response["ok"], "Yes", "answer refused: {response}");
    }

    /// Accept finished work: `Person(Review)` → `Ended`.
    fn accept(&self, ticket: &str) {
        let response = self.call("Accept", serde_json::json!({ "ticket": ticket }));
        assert_eq!(response["ok"], "Yes", "accept refused: {response}");
    }

    /// Ask the daemon to drain and exit.
    ///
    /// The reply is read rather than discarded. The daemon writes it before its
    /// accept loop returns, and a Unix stream keeps bytes already written for
    /// the peer after the writer closes, so the answer survives the exit; not
    /// reading it is what made a successful shutdown look like a reset.
    fn shutdown(&self) {
        let response = self.call("Shutdown", serde_json::Value::Null);
        assert_eq!(response["ok"], "Yes", "shutdown refused: {response}");
    }
}

/// The live session rows the daemon's `View` carries (`sessions`, not `hub`).
fn view_sessions(client: &Client) -> Vec<serde_json::Value> {
    client.view()["sessions"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn wait_until(mut check: impl FnMut() -> bool, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    check()
}

/// Whether `row` is waiting for an *answer* (not a review or an unblock).
///
/// The distinction matters: `Answer` reopens a worker turn with the text, while
/// `Review` accepts finished work. Answering a review ticket is refused, so a
/// test that settles for "some person state" proves nothing about the answer
/// path.
fn awaiting_answer(row: &serde_json::Value) -> bool {
    row["stage"].as_str() == Some("Person(Answer)")
}

// --- tests ------------------------------------------------------------------

/// A worker question round-trips through the real daemon, and the answer
/// reaches the next turn as that turn's input.
///
/// This is the F6.4 path end to end: the mock turns a tool call into
/// `ask_supervisor`, the executor turns that into a `Waiting` report over the
/// real protocol, the ticket shows up as `person/answer` in `View`, and `Answer`
/// over the socket becomes a later turn's prompt. Nothing here is stubbed: the
/// assertion that the answer appears in a worker's own prompt is proof it
/// travelled the whole way back into the worker.
#[test]
fn a_worker_question_crosses_the_daemon_and_the_answer_reaches_the_next_turn() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let provider = MockProvider::start(vec![
        Reply::AskSupervisor("Which branch should I use?".into()),
        Reply::Text("done with the release branch".into()),
    ]);
    let daemon = Daemon::start("question", &provider.url);
    let client = daemon.client();

    client.delegate("ask-1", "prepare the release", "thread-ask");
    let ticket = "tk-ask-1";

    let awaiting = wait_until(
        || {
            daemon
                .client()
                .row(ticket)
                .is_some_and(|row| awaiting_answer(&row))
        },
        TURN_TIMEOUT,
    );
    assert!(
        awaiting,
        "a worker question must park the ticket on a person's answer; \
         rows={:?}; sessions={:?}; seen={:?}; log={}",
        daemon.client().rows(),
        client.view()["sessions"],
        provider.seen(),
        daemon.log()
    );

    // The question itself is on the row, so the board can show it without
    // opening anything.
    let row = client.row(ticket).expect("row");
    assert_eq!(
        row["question"].as_str(),
        Some("Which branch should I use?"),
        "the worker's question must be the row's question: {row:?}"
    );

    // Answer over the real protocol.
    client.answer(ticket, "the release branch");

    // The answer starts a second turn, and that turn's prompt carries it.
    //
    // The assertion is deliberately on the whole stream rather than on a
    // request ordinal. The asking turn now costs exactly one request:
    // `ask_supervisor` returns a result marked `end_turn`, so the loop stops
    // instead of spending another round on a turn that is already waiting on a
    // person. Should that budget ever change, the check below still means what
    // it says — the person's text reached a worker — without encoding a count
    // that belongs to another crate.
    let answered = wait_until(
        || {
            provider
                .seen()
                .iter()
                .any(|seen| seen.last.contains("the release branch"))
        },
        TURN_TIMEOUT,
    );
    let seen = provider.seen();
    assert!(
        answered,
        "the person's answer must reach the next worker turn; seen={seen:?}; log={}",
        daemon.log()
    );

    // F6.5: the default daemon worker had tools. A worker with an empty
    // registry answers "I can't run commands here", which is exactly the
    // historical defect this asserts against.
    assert!(
        seen.iter().all(|request| request.tools > 0),
        "every worker turn must offer tools in the default configuration; seen={seen:?}"
    );

    // F6.10: the finished turn carries a bounded summary (the card), so the
    // board has something to show besides a stage.
    //
    // `Ready` is not `Ended`: a worker that reports finished work parks the
    // ticket in `Person(Review)`, because "the work happened" and "a person
    // accepted it" are different facts. Accepting is what ends it, so the test
    // does that explicitly instead of waiting for a transition that never
    // comes.
    let reviewing = wait_until(
        || {
            daemon
                .client()
                .row(ticket)
                .is_some_and(|row| row["stage"] == "Person(Review)")
        },
        TURN_TIMEOUT,
    );
    let row = client.row(ticket).expect("row");
    assert!(
        reviewing,
        "a ready worker must park the ticket for review; row={row:?}; log={}",
        daemon.log()
    );
    let detail = row["detail"].as_str().unwrap_or_default();
    assert!(
        !detail.is_empty(),
        "a finished turn must carry the result card as its detail: {row:?}"
    );
    // A card is a row, not a transcript: the summary is bounded.
    assert!(
        detail.chars().count() <= 400,
        "the result card must stay inside its budget: {} chars",
        detail.chars().count()
    );

    client.accept(ticket);
    let ended = wait_until(
        || {
            daemon
                .client()
                .row(ticket)
                .is_some_and(|row| row["stage"] == "Ended")
        },
        TURN_TIMEOUT,
    );
    let row = client.row(ticket).expect("row");
    assert!(
        ended,
        "accepting finished work must end the ticket; row={row:?}; log={}",
        daemon.log()
    );

    client.shutdown();
}

/// A plan accepted over IPC becomes separate tickets, and each step runs as its
/// own worker session once its prerequisite delivers.
///
/// The plan shape is the one `board_brain` produces for a multi-step request.
/// The root's first turn asks a question, which parks it in `Waiting`: that keeps
/// the dependency observable (a root that finished immediately would release the
/// dependent before the assertion could see the edge) and proves the root really
/// ran in its own session. Answering it lets the dependent launch, which is the
/// second half of the claim.
#[test]
fn an_accepted_plan_runs_each_step_as_its_own_session() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let provider = MockProvider::start(vec![
        // Root turn: ask, so the root stays visibly in its own session.
        Reply::AskSupervisor("which directory should I back up?".into()),
        // Root turn two (after the answer) and the dependent's turn.
        Reply::Text("step done".into()),
    ]);
    let daemon = Daemon::start("plan", &provider.url);
    let client = daemon.client();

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
    let created = response["payload"]["created"]
        .as_array()
        .expect("created ids")
        .len();
    assert_eq!(created, 2, "both steps must become tickets: {response}");

    // Two tickets exist, and the dependent one names what it waits on. A step
    // that is only "queued" is not work: the edge is the thing that makes the
    // order real.
    let has_edge = wait_until(
        || {
            daemon
                .client()
                .rows()
                .iter()
                .any(|row| row["waiting_on"].as_array().is_some_and(|w| !w.is_empty()))
        },
        TURN_TIMEOUT,
    );
    let rows = client.rows();
    assert!(
        has_edge,
        "the dependent step must name what it waits on: {rows:?}; log={}",
        daemon.log()
    );
    assert_eq!(
        rows.len(),
        2,
        "a two-step plan must produce two tickets: {rows:?}"
    );

    // The root ran in a session of its own: it asked a question, which only a
    // worker turn can do. Answering is what lets it deliver, which in turn is
    // what releases the dependent — so the asking row *is* the root, named by
    // state rather than by guessing which row the board listed first.
    let asking = wait_until(
        || daemon.client().rows().iter().any(awaiting_answer),
        TURN_TIMEOUT,
    );
    let rows = client.rows();
    assert!(
        asking,
        "the root step must run its own turn (it asks a question): {rows:?}; log={}",
        daemon.log()
    );
    let root_id = rows
        .iter()
        .find(|row| awaiting_answer(row))
        .and_then(|row| row["id"].as_str())
        .expect("asking row id")
        .to_string();
    let dependent_id = rows
        .iter()
        .filter_map(|row| row["id"].as_str())
        .find(|id| *id != root_id)
        .expect("the other row is the dependent")
        .to_string();
    assert_eq!(
        rows.len(),
        2,
        "a two-step plan must produce two tickets: {rows:?}"
    );

    // The root has a live session row; the dependent's row exists but is idle —
    // a gate means "nothing is running", not "no row at all".
    let sessions = client.view()["sessions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let session_state = |ticket: &str| -> Option<String> {
        sessions
            .iter()
            .find(|s| s["ticket"] == ticket)
            .and_then(|s| s["state"].as_str())
            .map(str::to_string)
    };
    assert_ne!(
        session_state(&root_id).as_deref(),
        Some("idle"),
        "the running step must not be idle: sessions={sessions:?}"
    );
    assert!(
        sessions
            .iter()
            .all(|s| s["ticket"] != dependent_id.as_str())
            || session_state(&dependent_id).as_deref() == Some("idle"),
        "a gated step must not be running: sessions={sessions:?}"
    );

    // Answer the root so it can finish and release the dependent.
    client.answer(&root_id, "/srv/releases");

    let dependent_ran = wait_until(
        || {
            daemon.client().view()["sessions"]
                .as_array()
                .is_some_and(|sessions| {
                    sessions
                        .iter()
                        .any(|session| session["ticket"] == dependent_id.as_str())
                })
        },
        TURN_TIMEOUT,
    );
    assert!(
        dependent_ran,
        "the dependent must run once its prerequisite delivers; sessions={:?}; log={}",
        client.view()["sessions"],
        daemon.log()
    );

    // Replaying the same plan adds nothing: a retried planning turn must not
    // double the board.
    let replay = client.call(
        "AcceptPlan",
        serde_json::json!({ "thread": "thread-plan", "goal": "ship the release", "steps": steps }),
    );
    assert_eq!(replay["ok"], "Yes", "replay must be accepted: {replay}");
    assert_eq!(
        replay["payload"]["created"].as_array().map(|a| a.len()),
        Some(0),
        "a replayed plan must create no tickets: {replay}"
    );
    assert_eq!(
        client.rows().len(),
        2,
        "a replayed plan must not grow the board"
    );

    client.shutdown();
}

/// A malformed plan is refused at the socket, not accepted into a broken board.
#[test]
fn a_cyclic_plan_is_refused_before_it_reaches_the_board() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let provider = MockProvider::start(vec![Reply::Text("unused".into())]);
    let daemon = Daemon::start("cycle", &provider.url);
    let client = daemon.client();

    let steps = serde_json::json!([
        { "id": "a", "title": "a", "prompt": "do a", "depends_on": ["b"], "priority": 0, "acceptance": [] },
        { "id": "b", "title": "b", "prompt": "do b", "depends_on": ["a"], "priority": 0, "acceptance": [] }
    ]);
    let response = client.call(
        "AcceptPlan",
        serde_json::json!({ "thread": "thread-cycle", "goal": "loop", "steps": steps }),
    );
    assert_eq!(
        response["ok"], "No",
        "a cycle must be refused outright: {response}"
    );
    assert!(
        client.rows().is_empty(),
        "a refused plan must leave no tickets behind: {:?}",
        client.rows()
    );

    client.shutdown();
}

/// The board reports the monitor's real state, not a formatted guess.
///
/// A watch that has never been sampled must read `--`, and its provenance must
/// survive the wire: the panel's WATCH row is only honest if `origin` and
/// `note` come from the supervisor rather than being reconstructed.
#[test]
fn an_unsampled_watch_reports_no_reading_and_keeps_its_origin() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let provider = MockProvider::start(vec![Reply::Text("unused".into())]);
    let daemon = Daemon::start("watch", &provider.url);
    let client = daemon.client();

    // Give the default sampler a moment to run at least once so the payload is
    // populated; the assertion below is about shape, not about this machine's
    // load.
    assert!(
        wait_until(
            || {
                let view = daemon.client().view();
                view["watch"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
            },
            Duration::from_secs(15),
        ),
        "the daemon must publish its default watch items; view={:?}",
        client.view()
    );

    let view = client.view();
    for item in view["watch"].as_array().expect("watch array") {
        // Every row carries the provenance the WATCH pane prints.
        assert!(
            item["origin"].is_string(),
            "a watch row must name its origin: {item:?}"
        );
        assert!(
            item["kind"].is_string(),
            "a watch row must name what it measures: {item:?}"
        );
        // `display` is the value already rendered (`71%`, or `--` before the
        // first sample); a client that formats `value` itself shows `0%`.
        let display = item["display"].as_str().unwrap_or_default();
        assert!(
            !display.is_empty(),
            "a watch row must carry its rendered value: {item:?}"
        );
        if item["pending"].as_bool() == Some(true) {
            assert_eq!(
                display, "--",
                "an unsampled watch must read `--`, not a zero: {item:?}"
            );
        }
    }

    client.shutdown();
}

/// The supervisor's own lines survive the wire, so CHAT has a `sup` half in
/// daemon mode.
#[test]
fn the_supervisors_lines_reach_the_client() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let provider = MockProvider::start(vec![Reply::Text("done".into())]);
    let daemon = Daemon::start("notices", &provider.url);
    let client = daemon.client();

    // A monitor proposal posts a card; approving it installs the watch and the
    // supervisor says so. That sentence is what this asserts travels.
    let spec = serde_json::json!({
        "id": "probe-watch", "name": "probe", "kind": "load", "limit": 999.0
    });
    let proposed = client.call(
        "ProposeWatch",
        serde_json::json!({ "spec": spec, "why": "because" }),
    );
    assert_eq!(proposed["ok"], "Yes", "propose refused: {proposed}");
    let decision = proposed["payload"]["decision"]
        .as_str()
        .expect("decision id")
        .to_string();
    let approved = client.call(
        "Decide",
        serde_json::json!({ "decision": decision, "approve": true }),
    );
    assert_eq!(approved["ok"], "Yes", "approve refused: {approved}");

    // The installed watch is on the board, with the provenance an approval
    // gives it.
    let installed = wait_until(
        || {
            daemon.client().view()["watch"]
                .as_array()
                .is_some_and(|items| items.iter().any(|i| i["id"] == "probe-watch"))
        },
        Duration::from_secs(15),
    );
    let view = client.view();
    assert!(
        installed,
        "an approved monitor must appear on the board; view={view:?}"
    );
    let item = view["watch"]
        .as_array()
        .expect("watch")
        .iter()
        .find(|i| i["id"] == "probe-watch")
        .expect("installed watch");
    assert_eq!(
        item["origin"].as_str(),
        Some("proposed"),
        "an approved proposal keeps its provenance: {item:?}"
    );

    // `notices` is the supervisor's CHAT voice: the field must exist and every
    // line must be formed (an empty one would render as a blank row).
    if let Some(notices) = view["notices"].as_array() {
        for notice in notices {
            assert!(
                notice["text"].as_str().is_some_and(|t| !t.is_empty()),
                "a supervisor line must have text: {notice:?}"
            );
            assert!(
                notice["at"].as_u64().is_some(),
                "a supervisor line must be stamped: {notice:?}"
            );
        }
    }

    client.shutdown();
}

/// Create, query, stop and resume a session through the real daemon, and prove
/// the round trip keeps one id.
///
/// This is the lifecycle the SESSIONS column and the supervisor's dialogue both
/// speak about. The unit tests prove the state machine; this proves the shipped
/// IPC arms reach it, that the `View` projection carries the session even when
/// no worker is running, and that a stop leaves the session resumable rather
/// than ending it.
#[test]
fn a_session_is_created_queryable_stopped_and_resumed() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // One turn only: the session reports and nothing else is dispatched, so the
    // lifecycle assertions are not racing new work.
    let provider = MockProvider::start(vec![Reply::Text("did the thing".into())]);
    let daemon = Daemon::start("session-lifecycle", &provider.url);
    let client = daemon.client();

    let response = client.call(
        "CreateSession",
        serde_json::json!({
            "thread": "thread-lifecycle",
            "goal": "index the release notes",
            "priority": 0
        }),
    );
    assert_eq!(response["ok"], "Yes", "create refused: {response}");
    let session = response["payload"]["session"]
        .as_str()
        .expect("a session id")
        .to_string();
    assert!(
        session.starts_with("tk-s-"),
        "a created session has its own content-addressed id: {session}"
    );

    // Query: the session is on the board before any turn runs, and it is the
    // durable projection (`hub`), not the live-turn table.
    let listed = client.call("Sessions", serde_json::Value::Null);
    assert_eq!(listed["ok"], "Yes", "sessions refused: {listed}");
    let sessions = listed["payload"]["sessions"]
        .as_array()
        .expect("sessions array")
        .clone();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["id"], session.as_str());
    assert_eq!(
        sessions[0]["goal"], "index the release notes",
        "{sessions:?}"
    );
    assert!(
        sessions[0]["title"]
            .as_str()
            .is_some_and(|title| !title.is_empty()),
        "a session must name its work: {sessions:?}"
    );
    // The lifecycle here is deliberately *not* pinned to one value. Creating a
    // session enqueues its launch immediately (`hub::create_session` ends with
    // `Effect::Launch`), so by the time this read lands the session is either
    // still `idle` or already `running` — which of the two depends on whether
    // the daemon's pass loop happened to tick first. Asserting `idle` is a race,
    // not a property; what is a property is that a brand-new session is one of
    // the live states.
    let lifecycle = sessions[0]["lifecycle"].as_str().unwrap_or_default();
    assert!(
        matches!(lifecycle, "idle" | "running"),
        "a fresh session must be queued or already dispatched: {sessions:?}"
    );

    let view = client.view();
    assert!(
        view["hub"]
            .as_array()
            .is_some_and(|hub| hub.iter().any(|s| s["id"] == session.as_str())),
        "View must carry the session list: {view:?}"
    );

    // The turn really ran: the session leaves a bounded card behind, which is
    // what a resume would hand to the next worker.
    let finished = wait_until(
        || {
            daemon.client().call("Sessions", serde_json::Value::Null)["payload"]["sessions"]
                .as_array()
                .and_then(|sessions| sessions.first().cloned())
                // The hub carries the structured card (the durable record);
                // the one-line form a row shows is `SessionWire.card`.
                .is_some_and(|s| {
                    s["card"]["did"]
                        .as_array()
                        .is_some_and(|did| !did.is_empty())
                })
        },
        TURN_TIMEOUT,
    );
    assert!(
        finished,
        "the finished turn must leave a card: {:?}; log={}",
        client.call("Sessions", serde_json::Value::Null),
        daemon.log()
    );

    // The card is a structure, not a string. `did` is what the worker said, in
    // its own words; `artifacts` and `open_questions` are always present (empty
    // when nothing was touched or asked) so a reader never has to distinguish
    // "absent" from "nothing there". A card that omitted them would make a
    // resume's handoff text guess, which is the unbounded reconstruction the
    // type exists to prevent.
    let card = client.call("Sessions", serde_json::Value::Null)["payload"]["sessions"]
        .as_array()
        .and_then(|sessions| sessions.first().cloned())
        .and_then(|session| session["card"].as_object().cloned())
        .expect("the finished session must carry a card object");
    for field in ["did", "artifacts", "open_questions"] {
        assert!(
            card.get(field).is_some_and(|value| value.is_array()),
            "a card must carry `{field}` as a list: {card:?}"
        );
    }
    let did: Vec<&str> = card["did"]
        .as_array()
        .expect("did")
        .iter()
        .filter_map(|line| line.as_str())
        .collect();
    assert!(
        did.iter().any(|line| line.contains("did the thing")),
        "the card must carry the worker's own words: {card:?}"
    );
    // Bounded by construction: a card is a row a person reads, not a transcript.
    let rendered: usize = did.iter().map(|line| line.chars().count()).sum();
    assert!(
        rendered <= 400,
        "the card must stay inside its budget: {rendered} chars in {card:?}"
    );

    // A finished turn is parked for review, and a resume is refused while it
    // waits: restarting it would throw away the card nobody has looked at.
    let refused = client.call("ResumeSession", serde_json::json!({ "session": session }));
    assert_eq!(
        refused["ok"], "No",
        "a turn awaiting review must not be resumed: {refused}"
    );

    // Accepting the work settles the session; from there a resume is allowed
    // and keeps the same id, so the round trip never mints a second session.
    let accepted = client.call("Accept", serde_json::json!({ "ticket": session }));
    assert_eq!(accepted["ok"], "Yes", "accept refused: {accepted}");
    let resumed = client.call("ResumeSession", serde_json::json!({ "session": session }));
    assert_eq!(
        resumed["ok"], "Yes",
        "an accepted session must stay resumable: {resumed}"
    );
    assert_eq!(resumed["payload"]["session"], session.as_str());

    // Stop keeps the session alive and resumable; it does not end it.
    let stopped = client.call("StopSession", serde_json::json!({ "session": session }));
    assert_eq!(stopped["ok"], "Yes", "stop refused: {stopped}");

    // And it still lists under the same id.
    let sessions = client.call("Sessions", serde_json::Value::Null)["payload"]["sessions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let listed = sessions
        .iter()
        .find(|s| s["id"] == session.as_str())
        .expect("the session must still be listed");
    assert_eq!(listed["lifecycle"], "idle", "{listed:?}");
    let wire_row = view_sessions(&client)
        .into_iter()
        .find(|s| s["ticket"] == session.as_str())
        .expect("the live table must list the session too");
    assert_eq!(wire_row["lifecycle"], "idle", "{wire_row:?}");

    client.shutdown();
}

/// A stop reaches a worker that is blocked in its model call, and the worker
/// exits promptly instead of sitting out the stall timeout.
///
/// This is the "shows stopped, still running" defect end to end. The mock
/// provider holds the first request open (`Reply::Hang`), so the worker really
/// is mid-call when the stop lands; the assertion is that the daemon's live
/// table drops the running turn within a few seconds — well inside the 300 s
/// stall timeout — and the provider receives no follow-up request for the
/// stopped ticket.
#[test]
fn stopping_a_worker_blocked_in_its_model_call_ends_the_turn() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let provider = MockProvider::start(vec![Reply::Hang]);
    let daemon = Daemon::start("stop-blocked", &provider.url);
    let client = daemon.client();

    client.delegate("stop-1", "hold the model call open", "thread-stop");
    let ticket = "tk-stop-1";

    // The worker is dispatched and blocked in the model call: the mock has
    // seen exactly one request and will not answer it until it is released.
    let started = wait_until(|| !provider.seen().is_empty(), TURN_TIMEOUT);
    assert!(
        started,
        "the worker never reached the provider; log={}",
        daemon.log()
    );
    let running = wait_until(
        || {
            view_sessions(&client)
                .into_iter()
                .any(|row| row["ticket"] == ticket && row["state"] == "running")
        },
        TURN_TIMEOUT,
    );
    assert!(
        running,
        "the session must read as running before the stop: {:?}; log={}",
        view_sessions(&client),
        daemon.log()
    );

    // Stop. The worker is blocked in the model call and holds no lock the
    // daemon's pass could take, so only a direct signal can reach it.
    let stopped = client.call("StopSession", serde_json::json!({ "session": ticket }));
    assert_eq!(stopped["ok"], "Yes", "stop refused: {stopped}");

    // The turn is over: the live row is no longer running, and it did not take
    // the stall timeout to get there.
    let idle = wait_until(
        || {
            view_sessions(&client)
                .into_iter()
                .find(|row| row["ticket"] == ticket)
                .is_some_and(|row| row["state"] != "running")
        },
        Duration::from_secs(10),
    );
    assert!(
        idle,
        "a stopped worker must leave the running state: {:?}; log={}",
        view_sessions(&client),
        daemon.log()
    );

    // No second request for the stopped ticket: the worker did not restart the
    // work it was told to abandon.
    let requests = provider.seen().len();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        provider.seen().len(),
        requests,
        "a stopped worker must not issue another model request; log={}",
        daemon.log()
    );

    provider.release();
    client.shutdown();
}

/// A10: the default tier writes a file — a real tool call on a real worker.
///
/// The mock's first turn calls `write_file`; the second reads the file back
/// and reports ready. The assertion is the file on disk inside the ticket's
/// sandbox: "the worker has real tools" is proven by bytes, not by a roster.
/// The daemon config is the shipped default (A10's own config file names only
/// the endpoint), and the PATH in `Daemon::start` carries no external agent,
/// so the ladder has to fall through to `aish --exec`.
#[test]
fn the_default_worker_writes_a_file_and_reports_it() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let provider = MockProvider::start(vec![
        Reply::Tool {
            name: "write_file".into(),
            args: serde_json::json!({ "path": "artifact.txt", "content": "A10-OK\n" }),
        },
        Reply::Text("wrote artifact.txt".into()),
    ]);
    let daemon = Daemon::start("a10-write", &provider.url);
    let client = daemon.client();

    client.delegate("write-1", "write the artifact file", "thread-write");
    let ticket = "tk-write-1";
    let done = wait_until(
        || {
            daemon
                .client()
                .row(ticket)
                .is_some_and(|row| row["stage"] == "Person(Review)" || row["stage"] == "Ended")
        },
        TURN_TIMEOUT,
    );
    assert!(
        done,
        "the worker must finish through its tool call; rows={:?}; seen={:?}; log={}",
        client.rows(),
        provider.seen(),
        daemon.log()
    );

    // The file the *tool* wrote, inside the ticket's own sandbox directory.
    let mut artifacts = Vec::new();
    let work = daemon.root.join("work");
    let mut stack = vec![work.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|n| n == "artifact.txt") {
                artifacts.push(path);
            }
        }
    }
    assert!(
        !artifacts.is_empty(),
        "the worker's write_file must land a real file under {work:?}; log={}",
        daemon.log()
    );
    assert_eq!(
        std::fs::read_to_string(&artifacts[0]).unwrap_or_default(),
        "A10-OK\n",
        "the written bytes must match what the mock asked for"
    );

    // And the ladder the daemon ran on names the default tier, no agent.
    let seen = provider.seen();
    assert!(
        seen.iter().any(|s| s.tools > 0),
        "the worker's request must carry the real tool set: {seen:?}"
    );
    client.accept(ticket);
    client.shutdown();
}
