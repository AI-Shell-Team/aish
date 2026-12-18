//! End-to-end proactive supervisor scenarios against a real daemon socket.
//!
//! Each test owns an isolated sandbox (XDG dirs, store, socket) and, where a
//! model is needed, a loopback OpenAI-compatible provider. The daemon runs the
//! shipped binary, the real policy gate, the real slow judge, and scripted
//! workers where a ticket must be created.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const READY_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const SETTLE_TIMEOUT: Duration = Duration::from_secs(20);

/// Serializes the daemon tests: each owns a real process group and socket.
static SERIAL: Mutex<()> = Mutex::new(());

struct Provider {
    url: String,
    bodies: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Provider {
    fn new<F>(handler: F) -> Self
    where
        F: Fn(&str) -> String + Send + Sync + 'static,
    {
        use std::io::Read as _;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback provider");
        let port = listener.local_addr().expect("provider address").port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking provider");
        let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let captured = Arc::clone(&bodies);
        let stop = Arc::clone(&shutdown);
        let handler = Arc::new(handler);
        let thread = std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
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
                        let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
                        captured
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(body.clone());
                        let content = handler(&body);
                        let payload = serde_json::json!({
                            "id": "chatcmpl-proactive",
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
            thread: Some(thread),
        }
    }

    fn url(&self) -> &str {
        &self.url
    }

    fn bodies(&self) -> Vec<String> {
        self.bodies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Daemon {
    child: Child,
    socket: PathBuf,
    root: PathBuf,
    alive: bool,
}

impl Daemon {
    fn start(
        case: &str,
        api_base: &str,
        supervisor_yaml: &str,
        worker_script: Option<&str>,
    ) -> Self {
        let root =
            std::env::temp_dir().join(format!("aish-proactive-{}-{case}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = root.join("config/aish");
        let run = root.join("run");
        for dir in [
            &config,
            &run,
            &root.join("data"),
            &root.join("state"),
            &root.join("cache"),
            &root.join("work"),
        ] {
            std::fs::create_dir_all(dir).expect("sandbox dirs");
        }
        std::fs::set_permissions(&run, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("run perms");
        std::fs::write(
            config.join("config.yaml"),
            format!(
                "model: probe-model\napi_key: probe-key\napi_base: {api_base}\n\
                 check_update_on_startup: false\nsupervisor:\n{supervisor_yaml}"
            ),
        )
        .expect("config");
        let script_path = worker_script.map(|script| {
            let path = root.join("turns.jsonl");
            std::fs::write(&path, script).expect("worker script");
            path
        });
        let socket = run.join("supervisor.sock");
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("daemon.log"))
            .expect("log");
        let mut command = Command::new(aish_binary());
        command
            .arg("--supervisor-daemon")
            .arg("--supervisor-socket")
            .arg(&socket);
        if let Some(path) = script_path.as_deref() {
            command.arg("--supervisor-script").arg(path);
        }
        command
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", &root)
            .env("SHELL", "/bin/bash")
            .env("AISH_CONFIG_DIR", config)
            .env("AISH_SUPERVISOR_WORK_ROOT", root.join("work"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", &run)
            .env("RUST_LOG", "off")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .current_dir(&root)
            .process_group(0);
        let child = command.spawn().expect("spawn daemon");
        let daemon = Self {
            child,
            socket,
            root,
            alive: true,
        };
        daemon.wait_ready();
        daemon
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + READY_TIMEOUT;
        while Instant::now() < deadline {
            if let Ok(mut client) = Client::connect(&self.socket) {
                if client.ping() {
                    return;
                }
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
        Client::connect(&self.socket).expect("connect daemon")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.alive {
            if let Ok(mut client) = Client::connect(&self.socket) {
                client.shutdown();
            }
            // SAFETY: the daemon was spawned in its own process group; the child
            // has not been reaped yet, so the group id cannot be reused.
            unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
            let _ = self.child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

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
        let req = if args.is_null() {
            serde_json::json!({ "op": op })
        } else {
            serde_json::json!({ "op": op, "args": args })
        };
        let request = serde_json::json!({ "id": "t", "req": req });
        self.stream
            .write_all(format!("{request}\n").as_bytes())
            .expect("write request");
        let _ = self.stream.flush();
        let mut reader = BufReader::new(self.stream.try_clone().expect("clone stream"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read response");
        serde_json::from_str(line.trim_end()).expect("valid response JSON")
    }

    fn ping(&mut self) -> bool {
        self.call("Ping", serde_json::Value::Null)["ok"] == "Yes"
    }

    fn view(&mut self) -> serde_json::Value {
        self.call("View", serde_json::Value::Null)["payload"].clone()
    }

    fn delegate(&mut self, id: &str, text: &str, thread: &str) {
        let trigger = serde_json::json!({
            "id": id, "kind": "UserAsk", "actor": "User",
            "text": text, "thread": thread, "at": 0,
        });
        let response = self.call("Delegate", serde_json::json!({ "trigger": trigger }));
        assert_eq!(response["ok"], "Yes", "delegate refused: {response}");
    }

    fn simulate_signal(&mut self, signal: serde_json::Value) -> serde_json::Value {
        self.call(
            "SimulateProactiveSignal",
            serde_json::json!({ "signal": signal }),
        )
    }

    fn record_command(&mut self, ok: bool) {
        let response = self.call("RecordCommand", serde_json::json!({ "ok": ok }));
        assert_eq!(response["ok"], "Yes", "RecordCommand refused: {response}");
    }

    fn feedback(&mut self, signal: &str, kind: &str) {
        let response = self.call(
            "ProactiveFeedback",
            serde_json::json!({ "signal": signal, "kind": kind }),
        );
        assert_eq!(
            response["ok"], "Yes",
            "ProactiveFeedback refused: {response}"
        );
    }

    fn decide(&mut self, decision: &str, approve: bool) {
        let response = self.call(
            "Decide",
            serde_json::json!({ "decision": decision, "approve": approve }),
        );
        assert_eq!(response["ok"], "Yes", "Decide refused: {response}");
    }

    fn shutdown(&mut self) {
        self.call("Shutdown", serde_json::Value::Null);
    }
}

fn aish_binary() -> PathBuf {
    if let Ok(explicit) = std::env::var("AISH_TEST_BIN") {
        return PathBuf::from(explicit);
    }
    PathBuf::from(env!("CARGO_BIN_EXE_aish"))
}

fn wait_for(mut predicate: impl FnMut() -> bool, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    predicate()
}

fn timer_signal(id: &str, subject: &str, failures: u32) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "category": "timer",
        "subject": subject,
        "observed_at": 0,
        "evidence": {
            "type": "timer",
            "timer_id": subject,
            "failures": failures,
            "muted": false
        }
    })
}

fn recent_log(view: &serde_json::Value) -> Vec<serde_json::Value> {
    view["proactive"]["recent_log"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn pending_cards(view: &serde_json::Value) -> Vec<serde_json::Value> {
    view["decisions"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|card| card["state"] == "pending")
        .collect()
}

fn notices(view: &serde_json::Value) -> Vec<serde_json::Value> {
    view["notices"].as_array().cloned().unwrap_or_default()
}

fn timeline(view: &serde_json::Value) -> Vec<serde_json::Value> {
    view["proactive"]["timeline"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn timeline_entry(view: &serde_json::Value, signal_id: &str) -> serde_json::Value {
    timeline(view)
        .into_iter()
        .find(|entry| entry["signal_id"] == signal_id)
        .unwrap_or_else(|| panic!("timeline entry for {signal_id}: {:?}", timeline(view)))
}

#[test]
fn review_proactive_signal_reaches_the_audit_log() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|_| {
        r#"{"message":"evidence is sufficient","accept":true,"acceptance":[],"steps":[]}"#
            .to_string()
    });
    let daemon = Daemon::start(
        "review-log",
        provider.url(),
        "  auto_review: true\n  proactive:\n    mode: active\n    slow_judge:\n      enabled: false\n    categories:\n      watch:\n        enabled: false\n      review:\n        enabled: true\n        max_depth: observe\n",
        Some("{\"report\":\"ready\",\"summary\":\"proactive review done\"}\n"),
    );
    let mut client = daemon.client();
    client.delegate(
        "review-1",
        "run proactive review",
        "proactive-review-thread",
    );
    assert!(
        wait_for(
            || {
                daemon.client().view()["rows"]
                    .as_array()
                    .is_some_and(|rows| {
                        rows.iter()
                            .any(|row| row["id"] == "tk-review-1" && row["stage"] == "Ended")
                    })
            },
            SETTLE_TIMEOUT
        ),
        "the daemon must finish and review the scripted ticket"
    );
    assert!(
        wait_for(
            || recent_log(&daemon.client().view())
                .iter()
                .any(|entry| entry["category"] == "review"
                    && entry["decision"]["depth"] == "observe"),
            SETTLE_TIMEOUT
        ),
        "the review verdict must reach the proactive audit log: {:?}",
        recent_log(&daemon.client().view())
    );
    let view = daemon.client().view();
    let entry = recent_log(&view)
        .into_iter()
        .find(|entry| entry["category"] == "review")
        .expect("review audit row");
    assert_eq!(entry["decision"]["verdict"], "act");
    assert_eq!(entry["decision"]["depth"], "observe");
    assert_eq!(entry["outcome"], "logged");
    let bodies = provider.bodies();
    assert!(!bodies.is_empty(), "review must call the provider");
    assert!(
        bodies
            .iter()
            .any(|body| body.contains("review_reply") && !body.contains("bash_exec")),
        "review request must stay tool-less: {bodies:?}"
    );
}

#[test]
fn explore_card_approval_installs_the_proposed_watch() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start(
        "explore-approve",
        "http://127.0.0.1:9/v1",
        "  explore: {enabled: true, interval_secs: 0, recurrences: 1, margin_percent: 10}\n  watch:\n    items:\n      - {id: disk, enabled: false}\n      - {id: load, enabled: false}\n      - {id: mem, enabled: false}\n      - {id: units, enabled: false}\n      - {id: workdisk, enabled: false}\n  proactive:\n    mode: active\n    slow_judge:\n      enabled: false\n    categories:\n      watch:\n        enabled: false\n      explore:\n        enabled: true\n        max_depth: ask\n",
        None,
    );
    let mut client = daemon.client();
    for ok in [
        false, true, false, true, false, true, false, true, true, true,
    ] {
        client.record_command(ok);
    }
    assert!(
        wait_for(
            || !pending_cards(&daemon.client().view()).is_empty(),
            SETTLE_TIMEOUT
        ),
        "exploration must raise a pending proposed_watch card"
    );
    let view = daemon.client().view();
    let card = pending_cards(&view)
        .into_iter()
        .find(|card| card["kind"] == "proposed_watch")
        .expect("proposed_watch card");
    assert_eq!(card["watch"]["id"], "cmdfail-early-40");
    assert_eq!(card["watch"]["kind"], "command_failures");
    assert_eq!(card["watch"]["limit"], 40.0);
    let decision_id = card["id"].as_str().expect("card id").to_string();
    assert!(
        recent_log(&view).iter().any(|entry| {
            entry["category"] == "explore"
                && entry["decision"]["verdict"] == "act"
                && entry["decision"]["depth"] == "ask"
                && entry["outcome"]["card"] == decision_id
        }),
        "active exploration must log its ask card: {:?}",
        recent_log(&view)
    );
    client.decide(&decision_id, true);
    assert!(
        wait_for(
            || {
                daemon.client().view()["watch"]
                    .as_array()
                    .is_some_and(|watches| {
                        watches.iter().any(|watch| {
                            watch["id"] == "cmdfail-early-40"
                                && watch["origin"] == "proposed"
                                && watch["limit"] == 40.0
                        })
                    })
            },
            SETTLE_TIMEOUT
        ),
        "approval must install the proposed watch"
    );
    assert!(pending_cards(&daemon.client().view()).is_empty());
}

#[test]
fn auto_ticket_act_opens_completes_and_reviews_a_proactive_ticket() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|body| {
        if body.contains("proactive_reply") {
            serde_json::json!({
                "decision": "act",
                "depth": "act",
                "rationale": "timer failed repeatedly; create a ticket",
                "evidence": ["timer tmux-auto: failures=5, muted=false"],
                "task": "write tmux-active-ticket.txt with proactive ticket proof",
                "acceptance": ["tmux-active-ticket.txt exists"]
            })
            .to_string()
        } else {
            r#"{"message":"evidence is sufficient","accept":true,"acceptance":[],"steps":[]}"#
                .to_string()
        }
    });
    let daemon = Daemon::start(
        "auto-ticket",
        provider.url(),
        "  auto_review: true\n  proactive:\n    mode: active\n    slow_judge:\n      enabled: true\n      temperature: 0.25\n      max_tokens: 768\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: act\n        allow_auto_ticket: true\n",
        Some("{\"report\":\"ready\",\"summary\":\"proactive ticket worker completed\"}\n"),
    );
    let mut client = daemon.client();
    let response = client.simulate_signal(timer_signal("ps-auto-1", "tmux-auto", 5));
    assert_eq!(response["ok"], "Yes", "signal refused: {response}");
    assert_eq!(response["payload"]["decision"]["verdict"], "act");
    assert!(
        wait_for(
            || {
                daemon.client().view()["rows"]
                    .as_array()
                    .is_some_and(|rows| {
                        rows.iter().any(|row| {
                            row["id"] == "tk-proactive-ps-auto-1" && row["stage"] == "Ended"
                        })
                    })
            },
            SETTLE_TIMEOUT
        ),
        "the auto ticket must dispatch, finish, and be reviewed"
    );
    assert!(
        wait_for(
            || {
                recent_log(&daemon.client().view()).iter().any(|entry| {
                    entry["category"] == "timer"
                        && entry["decision"]["depth"] == "act"
                        && entry["outcome"]["ticket"] == "tk-proactive-ps-auto-1"
                })
            },
            SETTLE_TIMEOUT
        ),
        "the proactive audit log must carry the created ticket: {:?}",
        recent_log(&daemon.client().view())
    );
    assert!(
        wait_for(
            || {
                recent_log(&daemon.client().view())
                    .iter()
                    .any(|entry| entry["category"] == "review")
            },
            SETTLE_TIMEOUT
        ),
        "the finished proactive ticket must be reviewed"
    );
    let bodies = provider.bodies();
    let proactive = bodies
        .iter()
        .find(|body| body.contains("proactive_reply"))
        .expect("slow judge request");
    assert!(proactive.contains("<state>") && proactive.contains("<signal>"));
    assert!(proactive.contains("Recent proactive decisions"));
    assert!(proactive.contains("\"temperature\":0.25"));
    assert!(!proactive.contains("bash_exec"));
    let review = bodies
        .iter()
        .find(|body| body.contains("review_reply"))
        .expect("review request");
    assert!(!review.contains("bash_exec"));
}

#[test]
fn ask_card_denial_and_approval_control_ticket_creation() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|body| {
        let subject = if body.contains("tmux-ask-2") {
            "tmux-ask-2"
        } else {
            "tmux-ask"
        };
        serde_json::json!({
            "decision": "act",
            "depth": "ask",
            "rationale": "timer failed repeatedly; ask before opening work",
            "evidence": [format!("timer {subject}: failures=6, muted=false")],
            "task": "write tmux-ask-ticket.txt from approved proactive card",
            "acceptance": ["tmux-ask-ticket.txt exists"]
        })
        .to_string()
    });
    let daemon = Daemon::start(
        "ask-card",
        provider.url(),
        "  auto_review: false\n  proactive:\n    mode: active\n    slow_judge:\n      enabled: true\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: ask\n        allow_auto_ticket: false\n",
        Some("{\"report\":\"ready\",\"summary\":\"approved ask worker completed\"}\n"),
    );
    let mut client = daemon.client();
    client.simulate_signal(timer_signal("ps-ask-1", "tmux-ask", 6));
    assert!(
        wait_for(
            || {
                pending_cards(&daemon.client().view())
                    .iter()
                    .any(|card| card["kind"] == "proactive_action")
            },
            SETTLE_TIMEOUT
        ),
        "ask depth must create a pending proactive_action card"
    );
    let first_card = pending_cards(&daemon.client().view())
        .into_iter()
        .find(|card| card["kind"] == "proactive_action")
        .expect("ask card");
    let first_id = first_card["id"].as_str().expect("card id").to_string();
    assert!(
        daemon.client().view()["rows"]
            .as_array()
            .is_none_or(|rows| rows.is_empty()),
        "an unanswered ask card must not create a ticket"
    );
    client.decide(&first_id, false);
    assert!(
        wait_for(
            || pending_cards(&daemon.client().view()).is_empty(),
            SETTLE_TIMEOUT
        ),
        "denying the ask card must clear it"
    );
    assert!(
        daemon.client().view()["rows"]
            .as_array()
            .is_none_or(|rows| rows.is_empty()),
        "a denied ask card must not create a ticket"
    );

    client.simulate_signal(timer_signal("ps-ask-2", "tmux-ask-2", 6));
    assert!(
        wait_for(
            || {
                pending_cards(&daemon.client().view())
                    .iter()
                    .any(|card| card["kind"] == "proactive_action")
            },
            SETTLE_TIMEOUT
        ),
        "the second ask signal must raise a fresh card"
    );
    let second_card = pending_cards(&daemon.client().view())
        .into_iter()
        .find(|card| card["kind"] == "proactive_action")
        .expect("second ask card");
    let second_id = second_card["id"].as_str().expect("card id").to_string();
    client.decide(&second_id, true);
    assert!(
        wait_for(
            || {
                daemon.client().view()["rows"]
                    .as_array()
                    .is_some_and(|rows| {
                        rows.iter().any(|row| {
                            row["id"] == "tk-proactive-ps-ask-2"
                                && row["stage"]
                                    .as_str()
                                    .is_some_and(|stage| stage.contains("Review"))
                        })
                    })
            },
            SETTLE_TIMEOUT
        ),
        "approving the ask card must create the proactive ticket: {:?}",
        daemon.client().view()["rows"]
    );
    assert!(pending_cards(&daemon.client().view()).is_empty());
    assert!(
        !daemon.client().view()["rows"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["id"] == "tk-proactive-ps-ask-1")),
        "the denied signal must never create a ticket"
    );
}

#[test]
fn muted_feedback_suppresses_later_slow_judge_act() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|_| {
        serde_json::json!({
            "decision": "act",
            "depth": "notify",
            "rationale": "timer keeps failing",
            "evidence": ["timer tmux-mute: failures=1, muted=false"],
            "message": "timer notice"
        })
        .to_string()
    });
    let daemon = Daemon::start(
        "mute-feedback",
        provider.url(),
        "  proactive:\n    mode: active\n    slow_judge:\n      enabled: true\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: notify\n        cooldown_secs: 0\n        hourly_cap: 10\n        daily_cap: 100\n",
        None,
    );
    let mut client = daemon.client();
    client.simulate_signal(timer_signal("ps-mute-1", "tmux-mute", 1));
    assert!(
        wait_for(
            || {
                notices(&daemon.client().view())
                    .iter()
                    .any(|notice| notice.to_string().contains("timer notice"))
            },
            SETTLE_TIMEOUT
        ),
        "the first act notice must land"
    );
    let provider_before = provider.bodies().len();
    let notice_count = notices(&daemon.client().view()).len();
    client.feedback("ps-mute-1", "mute_category");
    let response = client.simulate_signal(timer_signal("ps-mute-2", "tmux-mute", 2));
    assert_eq!(response["ok"], "Yes");
    assert_eq!(response["payload"]["decision"]["verdict"], "silent");
    assert_eq!(
        response["payload"]["decision"]["suppressed_by"],
        "category_muted"
    );
    assert_eq!(
        provider.bodies().len(),
        provider_before,
        "a muted category must not call the slow judge"
    );
    assert_eq!(notices(&daemon.client().view()).len(), notice_count);

    client.feedback("ps-mute-1", "unmute_category");
    client.simulate_signal(timer_signal("ps-mute-3", "tmux-mute", 3));
    assert!(
        wait_for(|| provider.bodies().len() > provider_before, SETTLE_TIMEOUT),
        "unmuting must let the slow judge run again"
    );
    assert!(
        wait_for(
            || notices(&daemon.client().view()).len() > notice_count,
            SETTLE_TIMEOUT
        ),
        "the unmuted signal must post a new notice"
    );
}

#[test]
fn quiet_hours_suppress_timer_notify_before_slow_judge() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|_| {
        panic!("quiet hours must suppress the signal before the slow judge is called")
    });
    let now_minute = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 60
        % 1440) as u16;
    let start = now_minute.saturating_sub(2);
    let end = (now_minute + 3) % 1440;
    let minute = |value: u16| format!("{:02}:{:02}", value / 60, value % 60);
    let daemon = Daemon::start(
        "quiet-hours",
        provider.url(),
        &format!(
            "  proactive:\n    mode: active\n    quiet_hours:\n      start: \"{}\"\n      end: \"{}\"\n      timezone: UTC\n    slow_judge:\n      enabled: true\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: notify\n",
            minute(start),
            minute(end)
        ),
        None,
    );
    let mut client = daemon.client();
    let response = client.simulate_signal(timer_signal("ps-quiet-1", "tmux-quiet", 2));
    assert_eq!(response["ok"], "Yes");
    assert_eq!(response["payload"]["decision"]["verdict"], "silent");
    assert_eq!(
        response["payload"]["decision"]["suppressed_by"],
        "quiet_hours"
    );
    assert!(provider.bodies().is_empty());
    assert!(notices(&daemon.client().view()).is_empty());
}

#[test]
fn legacy_mode_never_calls_slow_judge_or_logs() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|_| panic!("legacy mode must not call the slow judge"));
    let daemon = Daemon::start(
        "legacy-noop",
        provider.url(),
        "  watch:\n    items:\n      - {id: disk, enabled: false}\n      - {id: load, enabled: false}\n      - {id: mem, enabled: false}\n      - {id: units, enabled: false}\n      - {id: workdisk, enabled: false}\n  proactive:\n    mode: legacy\n    slow_judge:\n      enabled: true\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: notify\n",
        None,
    );
    let mut client = daemon.client();
    let response = client.simulate_signal(timer_signal("ps-legacy-1", "tmux-legacy", 2));
    assert_eq!(response["ok"], "Yes");
    assert!(response["payload"]["decision"].is_null());
    assert!(provider.bodies().is_empty());
    let view = daemon.client().view();
    assert!(recent_log(&view).is_empty());
    assert!(notices(&view).is_empty());
}

#[test]
fn cooldown_and_hourly_cap_suppress_fast_path_notices() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start(
        "cooldown",
        "http://127.0.0.1:9/v1",
        "  proactive:\n    mode: active\n    slow_judge:\n      enabled: false\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: notify\n        cooldown_secs: 300\n        hourly_cap: 10\n        daily_cap: 100\n",
        None,
    );
    let mut client = daemon.client();
    let first = client.simulate_signal(timer_signal("ps-cap-1", "tmux-cap", 2));
    assert_eq!(first["payload"]["decision"]["verdict"], "act");
    let second = client.simulate_signal(timer_signal("ps-cap-2", "tmux-cap", 3));
    assert_eq!(second["payload"]["decision"]["verdict"], "silent");
    assert_eq!(second["payload"]["decision"]["suppressed_by"], "cooldown");
    assert_eq!(notices(&daemon.client().view()).len(), 1);

    let hourly = Daemon::start(
        "hourly-cap",
        "http://127.0.0.1:9/v1",
        "  proactive:\n    mode: active\n    slow_judge:\n      enabled: false\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: notify\n        cooldown_secs: 0\n        hourly_cap: 1\n        daily_cap: 100\n",
        None,
    );
    let mut client = hourly.client();
    let first = client.simulate_signal(timer_signal("ps-hourly-1", "tmux-hourly-1", 2));
    assert_eq!(first["payload"]["decision"]["verdict"], "act");
    let second = client.simulate_signal(timer_signal("ps-hourly-2", "tmux-hourly-2", 2));
    assert_eq!(second["payload"]["decision"]["verdict"], "silent");
    assert_eq!(second["payload"]["decision"]["suppressed_by"], "hourly_cap");
    assert_eq!(notices(&hourly.client().view()).len(), 1);
}

#[test]
fn act_policy_clamps_to_ask_when_auto_ticket_is_disabled() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|_| {
        serde_json::json!({
            "decision": "act",
            "depth": "act",
            "rationale": "timer failed repeatedly; policy must clamp auto ticket",
            "evidence": ["timer tmux-clamp: failures=4, muted=false"],
            "task": "write tmux-clamp.txt",
            "acceptance": ["tmux-clamp.txt exists"]
        })
        .to_string()
    });
    let daemon = Daemon::start(
        "clamp-ask",
        provider.url(),
        "  auto_review: false\n  proactive:\n    mode: active\n    slow_judge:\n      enabled: true\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: act\n        allow_auto_ticket: false\n        cooldown_secs: 0\n",
        None,
    );
    let mut client = daemon.client();
    client.simulate_signal(timer_signal("ps-clamp-1", "tmux-clamp", 4));
    assert!(
        wait_for(
            || {
                pending_cards(&daemon.client().view())
                    .iter()
                    .any(|card| card["kind"] == "proactive_action")
            },
            SETTLE_TIMEOUT
        ),
        "an act reply must clamp to an ask card when auto-ticket is disabled"
    );
    let view = daemon.client().view();
    assert!(
        view["rows"].as_array().is_none_or(|rows| rows.is_empty()),
        "clamped ask must not create a ticket before approval: {:?}",
        view["rows"]
    );
    assert!(
        recent_log(&view).iter().any(|entry| {
            entry["category"] == "timer"
                && entry["decision"]["depth"] == "ask"
                && entry["outcome"]["card"].is_string()
        }),
        "the clamped decision must be logged as an ask card: {:?}",
        recent_log(&view)
    );
}

#[test]
fn slow_judge_budget_exhaustion_refuses_without_a_second_call() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|body| {
        let subject = if body.contains("tmux-budget-2") {
            "tmux-budget-2"
        } else {
            "tmux-budget"
        };
        serde_json::json!({
            "decision": "act",
            "depth": "notify",
            "rationale": "budget test",
            "evidence": [format!("timer {subject}: failures=2, muted=false")],
            "message": "budget notice"
        })
        .to_string()
    });
    let daemon = Daemon::start(
        "slow-budget",
        provider.url(),
        "  proactive:\n    mode: active\n    slow_judge:\n      enabled: true\n      budget_per_hour: 1\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: notify\n        cooldown_secs: 0\n",
        None,
    );
    let mut client = daemon.client();
    client.simulate_signal(timer_signal("ps-budget-1", "tmux-budget", 2));
    assert!(
        wait_for(
            || !notices(&daemon.client().view()).is_empty(),
            SETTLE_TIMEOUT
        ),
        "the first signal must consume the slow-judge budget"
    );
    assert_eq!(provider.bodies().len(), 1);
    let second = client.simulate_signal(timer_signal("ps-budget-2", "tmux-budget-2", 2));
    assert_eq!(second["ok"], "Yes");
    assert!(
        wait_for(
            || recent_log(&daemon.client().view()).iter().any(|entry| {
                entry["category"] == "timer" && entry["outcome"]["refused"] == "slow_judge_budget"
            }),
            SETTLE_TIMEOUT
        ),
        "the second signal must be refused by the slow-judge budget"
    );
    assert_eq!(
        provider.bodies().len(),
        1,
        "an exhausted budget must not make a second model call"
    );
    assert_eq!(notices(&daemon.client().view()).len(), 1);
}

#[test]
fn slow_judge_invalid_reply_fails_closed_to_silent() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|_| "I think we should wait, but not as JSON".to_string());
    let daemon = Daemon::start(
        "slow-failure",
        provider.url(),
        "  proactive:\n    mode: active\n    slow_judge:\n      enabled: true\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: notify\n        cooldown_secs: 0\n",
        None,
    );
    let mut client = daemon.client();
    client.simulate_signal(timer_signal("ps-fail-1", "tmux-fail", 3));
    assert!(
        wait_for(
            || recent_log(&daemon.client().view()).iter().any(|entry| {
                entry["category"] == "timer"
                    && entry["outcome"]["refused"]
                        .as_str()
                        .is_some_and(|reason| reason.contains("no JSON object"))
            }),
            SETTLE_TIMEOUT
        ),
        "an invalid slow-judge reply must be logged as refused"
    );
    let view = daemon.client().view();
    let failure = recent_log(&view)
        .into_iter()
        .find(|entry| entry["outcome"]["refused"].is_string())
        .expect("failure log row");
    assert_eq!(failure["decision"]["verdict"], "silent");
    assert_eq!(failure["decision"]["depth"], "observe");
    assert!(
        failure["decision"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("slow judge failed")),
        "failure reason must be explicit: {failure}"
    );
    assert!(notices(&view).is_empty());
    assert_eq!(view["proactive"]["pending_slow"], 0);
    assert_eq!(provider.bodies().len(), 1);
}

#[test]
fn digest_window_aggregates_notice_after_the_window() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|_| {
        serde_json::json!({
            "decision": "act",
            "depth": "notify",
            "rationale": "digest test",
            "evidence": ["timer tmux-digest: failures=2, muted=false"],
            "message": "digest item one"
        })
        .to_string()
    });
    let daemon = Daemon::start(
        "digest-window",
        provider.url(),
        "  proactive:\n    mode: active\n    digest_window_secs: 1\n    digest_max_items: 8\n    slow_judge:\n      enabled: true\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: notify\n        cooldown_secs: 0\n",
        None,
    );
    let mut client = daemon.client();
    client.simulate_signal(timer_signal("ps-digest-1", "tmux-digest", 2));
    assert!(
        wait_for(
            || recent_log(&daemon.client().view())
                .iter()
                .any(|entry| { entry["category"] == "timer" && entry["outcome"] == "digest" }),
            SETTLE_TIMEOUT
        ),
        "the notify must enter the digest window first"
    );
    assert!(
        wait_for(
            || {
                notices(&daemon.client().view()).iter().any(|notice| {
                    notice.to_string().contains("主动摘要")
                        && notice.to_string().contains("digest item one")
                })
            },
            SETTLE_TIMEOUT
        ),
        "the digest window must flush one aggregated notice"
    );
    let view = daemon.client().view();
    assert_eq!(view["proactive"]["pending_digest"], 0);
    assert_eq!(provider.bodies().len(), 1);
}

#[test]
fn timeline_aggregates_queued_and_digest_events_for_one_signal() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|_| {
        serde_json::json!({
            "decision": "act",
            "depth": "notify",
            "rationale": "timeline digest test",
            "evidence": ["timer tmux-tl-digest: failures=2, muted=false"],
            "message": "timeline digest item"
        })
        .to_string()
    });
    let daemon = Daemon::start(
        "timeline-digest",
        provider.url(),
        "  proactive:\n    mode: active\n    digest_window_secs: 1\n    digest_max_items: 8\n    slow_judge:\n      enabled: true\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: notify\n        cooldown_secs: 0\n",
        None,
    );
    let mut client = daemon.client();
    client.simulate_signal(timer_signal("ps-tl-digest-1", "tmux-tl-digest", 2));
    assert!(
        wait_for(
            || {
                let view = daemon.client().view();
                timeline(&view).iter().any(|entry| {
                    entry["signal_id"] == "ps-tl-digest-1"
                        && entry["events"]
                            .as_array()
                            .is_some_and(|events| events.len() >= 2)
                        && notices(&view)
                            .iter()
                            .any(|notice| notice.to_string().contains("timeline digest item"))
                })
            },
            SETTLE_TIMEOUT
        ),
        "timeline must aggregate the queued and digest events: {:?}",
        timeline(&daemon.client().view())
    );
    let view = daemon.client().view();
    let entries: Vec<_> = timeline(&view)
        .into_iter()
        .filter(|entry| entry["signal_id"] == "ps-tl-digest-1")
        .collect();
    assert_eq!(entries.len(), 1, "one signal id must be one timeline row");
    let entry = &entries[0];
    assert_eq!(entry["category"], "timer");
    assert_eq!(entry["verdict"], "act");
    assert_eq!(entry["silent"], serde_json::json!(false));
    assert_eq!(entry["depth"], "notify");
    assert_eq!(entry["outcome"], "digest");
    assert_eq!(entry["suppressed_by"], "");
    let why = entry["why"].as_str().expect("timeline why");
    assert!(
        why.contains("提醒"),
        "a notify decision must explain itself as a reminder: {why:?}"
    );
    let events = entry["events"].as_array().expect("timeline events");
    assert_eq!(events.first().unwrap()["outcome"], "queued");
    assert_eq!(events.last().unwrap()["outcome"], "digest");
    assert_eq!(
        events.last().unwrap()["outcome"],
        entry["outcome"],
        "entry outcome must mirror the latest event"
    );
    assert!(
        events
            .iter()
            .all(|event| event["why"].as_str().is_some_and(|why| !why.is_empty())),
        "every timeline event needs a structured why: {events:?}"
    );
    assert_eq!(entry["created_at"], events.first().unwrap()["created_at"]);
    assert_eq!(entry["updated_at"], events.last().unwrap()["created_at"]);
    let raw = recent_log(&view);
    assert!(
        raw.iter()
            .filter(|row| row["signal_id"] == "ps-tl-digest-1")
            .count()
            >= 2,
        "the raw audit log must stay append-only: {raw:?}"
    );
}

#[test]
fn timeline_approval_turns_card_into_ticket_and_denial_keeps_none() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|body| {
        let subject = if body.contains("tmux-tl-ask-2") {
            "tmux-tl-ask-2"
        } else {
            "tmux-tl-ask-1"
        };
        serde_json::json!({
            "decision": "act",
            "depth": "ask",
            "rationale": "timer failed repeatedly; ask before opening work",
            "evidence": [format!("timer {subject}: failures=6, muted=false")],
            "task": "write tmux-tl-ask-ticket.txt from approved proactive card",
            "acceptance": ["tmux-tl-ask-ticket.txt exists"]
        })
        .to_string()
    });
    let daemon = Daemon::start(
        "timeline-ask-card",
        provider.url(),
        "  auto_review: false\n  proactive:\n    mode: active\n    slow_judge:\n      enabled: true\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: ask\n        allow_auto_ticket: false\n",
        Some("{\"report\":\"ready\",\"summary\":\"timeline ask worker completed\"}\n"),
    );
    let mut client = daemon.client();
    client.simulate_signal(timer_signal("ps-tl-ask-1", "tmux-tl-ask-1", 6));
    assert!(
        wait_for(
            || {
                let view = daemon.client().view();
                pending_cards(&view)
                    .iter()
                    .any(|card| card["kind"] == "proactive_action")
                    && timeline(&view)
                        .iter()
                        .any(|entry| entry["signal_id"] == "ps-tl-ask-1")
            },
            SETTLE_TIMEOUT
        ),
        "ask depth must create a pending proactive_action card in the timeline"
    );
    let first_view = daemon.client().view();
    let first_id = pending_cards(&first_view)
        .into_iter()
        .find(|card| card["kind"] == "proactive_action")
        .and_then(|card| card["id"].as_str().map(str::to_string))
        .expect("first ask card id");
    let first_entry = timeline_entry(&first_view, "ps-tl-ask-1");
    assert_eq!(first_entry["outcome"], format!("card: {first_id}"));
    assert_eq!(first_entry["depth"], "ask");
    assert_eq!(first_entry["silent"], serde_json::json!(false));
    let first_events = first_entry["events"].as_array().expect("first ask events");
    assert_eq!(first_events.len(), 2, "queued then card: {first_entry:?}");
    assert_eq!(first_events[0]["outcome"], "queued");
    assert_eq!(first_events[1]["outcome"], format!("card: {first_id}"));
    assert!(
        first_entry["why"]
            .as_str()
            .is_some_and(|why| why.contains("建议")),
        "an ask card should explain itself as a suggestion: {first_entry:?}"
    );
    assert!(
        first_view["rows"]
            .as_array()
            .is_none_or(|rows| rows.is_empty()),
        "an unanswered ask card must not create a ticket"
    );

    client.decide(&first_id, false);
    assert!(
        wait_for(
            || pending_cards(&daemon.client().view()).is_empty(),
            SETTLE_TIMEOUT
        ),
        "denying the ask card must clear it"
    );
    let denied_view = daemon.client().view();
    let denied_entry = timeline_entry(&denied_view, "ps-tl-ask-1");
    assert_eq!(
        denied_entry["events"].as_array().map(Vec::len),
        Some(2),
        "a denial must not append a ticket event: {denied_entry:?}"
    );
    assert_eq!(denied_entry["outcome"], format!("card: {first_id}"));
    assert!(
        denied_view["rows"].as_array().is_none_or(|rows| rows
            .iter()
            .all(|row| row["id"] != "tk-proactive-ps-tl-ask-1")),
        "the denied signal must never create a ticket: {:?}",
        denied_view["rows"]
    );

    client.simulate_signal(timer_signal("ps-tl-ask-2", "tmux-tl-ask-2", 6));
    assert!(
        wait_for(
            || {
                let view = daemon.client().view();
                pending_cards(&view)
                    .iter()
                    .any(|card| card["kind"] == "proactive_action")
                    && timeline(&view)
                        .iter()
                        .any(|entry| entry["signal_id"] == "ps-tl-ask-2")
            },
            SETTLE_TIMEOUT
        ),
        "the second ask signal must raise a fresh card in the timeline"
    );
    let second_view = daemon.client().view();
    let second_id = pending_cards(&second_view)
        .into_iter()
        .find(|card| card["kind"] == "proactive_action")
        .and_then(|card| card["id"].as_str().map(str::to_string))
        .expect("second ask card id");
    client.decide(&second_id, true);
    assert!(
        wait_for(
            || {
                let view = daemon.client().view();
                timeline(&view).iter().any(|entry| {
                    entry["signal_id"] == "ps-tl-ask-2"
                        && entry["events"]
                            .as_array()
                            .is_some_and(|events| events.len() >= 2)
                        && entry["outcome"] == "ticket: tk-proactive-ps-tl-ask-2"
                })
            },
            SETTLE_TIMEOUT
        ),
        "approval must append a ticket event to the timeline: {:?}",
        timeline(&daemon.client().view())
    );
    let approved_view = daemon.client().view();
    let approved_entry = timeline_entry(&approved_view, "ps-tl-ask-2");
    assert_eq!(approved_entry["verdict"], "act");
    assert_eq!(approved_entry["silent"], serde_json::json!(false));
    assert_eq!(
        approved_entry["outcome"],
        "ticket: tk-proactive-ps-tl-ask-2"
    );
    let events = approved_entry["events"]
        .as_array()
        .expect("approved timeline events");
    assert_eq!(
        events.len(),
        3,
        "queued, card, then ticket: {approved_entry:?}"
    );
    assert_eq!(events[0]["outcome"], "queued");
    assert_eq!(events[1]["outcome"], format!("card: {second_id}"));
    assert_eq!(
        events.last().unwrap()["outcome"],
        "ticket: tk-proactive-ps-tl-ask-2"
    );
    assert!(
        approved_entry["why"]
            .as_str()
            .is_some_and(|why| !why.is_empty()),
        "the approved entry must retain a non-empty why"
    );
    assert!(
        approved_entry["updated_at"]
            .as_u64()
            .zip(approved_entry["created_at"].as_u64())
            .is_some_and(|(updated, created)| updated >= created),
        "updated_at must not precede created_at: {approved_entry:?}"
    );
    assert!(
        approved_view["rows"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "tk-proactive-ps-tl-ask-2")
        }),
        "approval must create the proactive ticket: {:?}",
        approved_view["rows"]
    );
    assert!(
        recent_log(&approved_view)
            .iter()
            .filter(|row| row["signal_id"] == "ps-tl-ask-2")
            .count()
            >= 2,
        "the raw audit log must keep both the card and ticket rows: {:?}",
        recent_log(&approved_view)
    );
}

#[test]
fn timeline_records_muted_and_quiet_hours_signals_as_silent() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|_| {
        serde_json::json!({
            "decision": "act",
            "depth": "notify",
            "rationale": "timer keeps failing",
            "evidence": ["timer tmux-tl-mute: failures=1, muted=false"],
            "message": "timeline mute notice"
        })
        .to_string()
    });
    let daemon = Daemon::start(
        "timeline-muted",
        provider.url(),
        "  proactive:\n    mode: active\n    slow_judge:\n      enabled: true\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: notify\n        cooldown_secs: 0\n        hourly_cap: 10\n        daily_cap: 100\n",
        None,
    );
    let mut client = daemon.client();
    client.simulate_signal(timer_signal("ps-tl-mute-1", "tmux-tl-mute", 1));
    assert!(
        wait_for(
            || {
                let view = daemon.client().view();
                notices(&view)
                    .iter()
                    .any(|notice| notice.to_string().contains("timeline mute notice"))
                    && timeline(&view)
                        .iter()
                        .any(|entry| entry["signal_id"] == "ps-tl-mute-1")
            },
            SETTLE_TIMEOUT
        ),
        "the first act notice must land in the timeline"
    );
    let act_entry = timeline_entry(&daemon.client().view(), "ps-tl-mute-1");
    assert_eq!(act_entry["verdict"], "act");
    assert_eq!(act_entry["silent"], serde_json::json!(false));
    assert_eq!(act_entry["outcome"], "notice: n-proactive-ps-tl-mute-1");
    assert!(
        act_entry["why"]
            .as_str()
            .is_some_and(|why| why.contains("提醒")),
        "a notify outcome must say it is a reminder: {act_entry:?}"
    );

    client.feedback("ps-tl-mute-1", "mute_category");
    let response = client.simulate_signal(timer_signal("ps-tl-mute-2", "tmux-tl-mute", 2));
    assert_eq!(response["ok"], "Yes");
    assert_eq!(response["payload"]["decision"]["verdict"], "silent");
    assert_eq!(
        response["payload"]["decision"]["suppressed_by"],
        "category_muted"
    );
    let muted_view = daemon.client().view();
    let muted_entry = timeline_entry(&muted_view, "ps-tl-mute-2");
    assert_eq!(muted_entry["verdict"], "silent");
    assert_eq!(muted_entry["silent"], serde_json::json!(true));
    assert_eq!(muted_entry["suppressed_by"], "category_muted");
    assert_eq!(muted_entry["outcome"], "logged");
    assert!(
        muted_entry["why"]
            .as_str()
            .is_some_and(|why| why.contains("沉默") && why.contains("静音")),
        "a muted signal must explain its silence: {muted_entry:?}"
    );
    let muted_events = muted_entry["events"]
        .as_array()
        .expect("muted timeline events");
    assert_eq!(muted_events.len(), 1);
    assert_eq!(muted_events[0]["verdict"], "silent");
    assert_eq!(muted_events[0]["suppressed_by"], "category_muted");
    assert_eq!(muted_events[0]["why"], muted_entry["why"]);

    let quiet_provider =
        Provider::new(|_| panic!("quiet hours must suppress the signal before the slow judge"));
    let now_minute = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 60
        % 1440) as u16;
    let start = now_minute.saturating_sub(2);
    let end = (now_minute + 3) % 1440;
    let minute = |value: u16| format!("{:02}:{:02}", value / 60, value % 60);
    let quiet = Daemon::start(
        "timeline-quiet-hours",
        quiet_provider.url(),
        &format!(
            "  proactive:\n    mode: active\n    quiet_hours:\n      start: \"{}\"\n      end: \"{}\"\n      timezone: UTC\n    slow_judge:\n      enabled: true\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: notify\n",
            minute(start),
            minute(end)
        ),
        None,
    );
    let mut quiet_client = quiet.client();
    let response = quiet_client.simulate_signal(timer_signal("ps-tl-quiet-1", "tmux-tl-quiet", 2));
    assert_eq!(response["ok"], "Yes");
    assert_eq!(response["payload"]["decision"]["verdict"], "silent");
    assert_eq!(
        response["payload"]["decision"]["suppressed_by"],
        "quiet_hours"
    );
    let quiet_view = quiet.client().view();
    let quiet_entry = timeline_entry(&quiet_view, "ps-tl-quiet-1");
    assert_eq!(quiet_entry["verdict"], "silent");
    assert_eq!(quiet_entry["silent"], serde_json::json!(true));
    assert_eq!(quiet_entry["suppressed_by"], "quiet_hours");
    assert_eq!(quiet_entry["outcome"], "logged");
    assert!(
        quiet_entry["why"]
            .as_str()
            .is_some_and(|why| why.contains("沉默") && why.contains("静默时段")),
        "quiet hours must explain its silence: {quiet_entry:?}"
    );
    assert!(
        quiet_entry["events"]
            .as_array()
            .is_some_and(|events| events.len() == 1 && events[0]["suppressed_by"] == "quiet_hours"),
        "quiet hours must record one silent event: {quiet_entry:?}"
    );
    assert!(notices(&quiet_view).is_empty());
    assert!(quiet_provider.bodies().is_empty());
}

#[test]
fn timeline_groups_multiple_decisions_per_signal_chronologically() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let daemon = Daemon::start(
        "timeline-order",
        "http://127.0.0.1:9/v1",
        "  proactive:\n    mode: active\n    slow_judge:\n      enabled: false\n    categories:\n      watch:\n        enabled: false\n      timer:\n        enabled: true\n        max_depth: notify\n        cooldown_secs: 300\n        hourly_cap: 10\n        daily_cap: 100\n",
        None,
    );
    let mut client = daemon.client();
    let first = client.simulate_signal(timer_signal("ps-tl-order-1", "tmux-tl-order-1", 2));
    assert_eq!(first["payload"]["decision"]["verdict"], "act");
    let duplicate = client.simulate_signal(timer_signal("ps-tl-order-1", "tmux-tl-order-1", 3));
    assert_eq!(duplicate["payload"]["decision"]["verdict"], "silent");
    assert_eq!(
        duplicate["payload"]["decision"]["suppressed_by"],
        "duplicate_signal"
    );
    let second = client.simulate_signal(timer_signal("ps-tl-order-2", "tmux-tl-order-2", 2));
    assert_eq!(second["payload"]["decision"]["verdict"], "act");

    let view = daemon.client().view();
    let entries = timeline(&view);
    let ours: Vec<_> = entries
        .iter()
        .filter(|entry| {
            entry["signal_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("ps-tl-order-"))
        })
        .collect();
    let ids: Vec<_> = ours
        .iter()
        .filter_map(|entry| entry["signal_id"].as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["ps-tl-order-1", "ps-tl-order-2"],
        "timeline rows must group by signal id in chronological order"
    );
    let grouped = ours[0];
    assert_eq!(grouped["verdict"], "silent");
    assert_eq!(grouped["silent"], serde_json::json!(true));
    assert_eq!(grouped["suppressed_by"], "duplicate_signal");
    assert_eq!(grouped["outcome"], "logged");
    assert!(
        grouped["why"]
            .as_str()
            .is_some_and(|why| why.contains("沉默") && why.contains("重复信号")),
        "the latest grouped decision must explain its silence: {grouped:?}"
    );
    let events = grouped["events"].as_array().expect("grouped events");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["verdict"], "act");
    assert_eq!(events[0]["outcome"], "notice: n-proactive-ps-tl-order-1");
    assert_eq!(events[1]["verdict"], "silent");
    assert_eq!(events[1]["suppressed_by"], "duplicate_signal");
    assert!(
        events[0]["seq"].as_u64() < events[1]["seq"].as_u64(),
        "events must stay in audit order: {events:?}"
    );
    assert_eq!(grouped["created_at"], events[0]["created_at"]);
    assert_eq!(grouped["updated_at"], events[1]["created_at"]);
    assert!(
        ours[0]["updated_at"].as_u64() <= ours[1]["updated_at"].as_u64(),
        "timeline rows must be ordered by latest update: {ours:?}"
    );
    assert_eq!(ours[1]["verdict"], "act");
    assert_eq!(ours[1]["outcome"], "notice: n-proactive-ps-tl-order-2");
    assert_eq!(
        recent_log(&view)
            .iter()
            .filter(|row| row["signal_id"] == "ps-tl-order-1")
            .count(),
        2,
        "raw audit rows must remain separate"
    );
}

#[test]
fn real_cmdfail_watch_breach_reaches_slow_judge_and_timeline() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = Provider::new(|_| {
        serde_json::json!({
            "decision": "act",
            "depth": "notify",
            "rationale": "recent shell commands failed above the cmdfail threshold",
            "evidence": ["watch cmd fail (cmdfail): 60% >= 60%"],
            "message": "real cmdfail breach notice"
        })
        .to_string()
    });
    let daemon = Daemon::start(
        "real-cmdfail-watch",
        provider.url(),
        "  auto_review: false\n  explore:\n    enabled: false\n  watch:\n    items:\n      - {id: disk, enabled: false}\n      - {id: load, enabled: false}\n      - {id: mem, enabled: false}\n      - {id: units, enabled: false}\n      - {id: workdisk, enabled: false}\n      - {id: cmdfail, limit: 60}\n  proactive:\n    mode: active\n    slow_judge:\n      enabled: true\n    categories:\n      watch:\n        enabled: true\n        max_depth: notify\n        allow_auto_ticket: false\n        cooldown_secs: 0\n",
        None,
    );
    let mut client = daemon.client();
    assert!(
        wait_for(
            || {
                daemon.client().view()["watch"]
                    .as_array()
                    .is_some_and(|rows| {
                        rows.iter().any(|watch| {
                            watch["id"] == "cmdfail" && !watch["pending"].as_bool().unwrap_or(true)
                        })
                    })
            },
            SETTLE_TIMEOUT
        ),
        "the daemon must take its initial watch sample before outcomes are recorded"
    );

    // 10 outcomes with 6 failures: 60%, the configured 60% cmdfail line.
    // Only the final outcome crosses the threshold, so an earlier sample
    // cannot change the evidence this test asserts.
    for ok in [
        true, true, true, true, false, false, false, false, false, false,
    ] {
        client.record_command(ok);
    }

    assert!(
        wait_for(
            || {
                let view = daemon.client().view();
                notices(&view)
                    .iter()
                    .any(|notice| notice.to_string().contains("real cmdfail breach notice"))
                    && timeline(&view).iter().any(|entry| {
                        entry["category"] == "watch"
                            && entry["outcome"]
                                .as_str()
                                .is_some_and(|outcome| outcome.starts_with("notice: n-proactive-ps-"))
                    })
            },
            SETTLE_TIMEOUT
        ),
        "a real watch sample must trigger the slow judge and post a notice: timeline={:?} notices={:?}",
        timeline(&daemon.client().view()),
        notices(&daemon.client().view())
    );

    let view = daemon.client().view();
    let watch_entry = timeline(&view)
        .into_iter()
        .find(|entry| entry["category"] == "watch")
        .expect("watch timeline entry");
    assert_eq!(watch_entry["verdict"], "act");
    assert_eq!(watch_entry["silent"], serde_json::json!(false));
    assert_eq!(watch_entry["depth"], "notify");
    assert_eq!(watch_entry["suppressed_by"], "");
    assert!(
        watch_entry["why"]
            .as_str()
            .is_some_and(|why| why.contains("提醒")),
        "the watch notice must explain itself as a reminder: {watch_entry:?}"
    );
    let events = watch_entry["events"].as_array().expect("watch events");
    assert_eq!(events.len(), 2, "queued then notice: {watch_entry:?}");
    assert_eq!(events[0]["outcome"], "queued");
    assert_eq!(events.last().unwrap()["outcome"], watch_entry["outcome"]);
    assert!(
        events
            .iter()
            .all(|event| event["why"].as_str().is_some_and(|why| !why.is_empty())),
        "every watch event needs a structured why: {events:?}"
    );
    let signal_id = watch_entry["signal_id"].as_str().expect("watch signal id");
    assert!(
        recent_log(&view)
            .iter()
            .filter(|row| row["signal_id"] == signal_id)
            .count()
            >= 2,
        "raw audit rows must remain under the grouped watch signal: {view:?}"
    );

    let bodies = provider.bodies();
    assert_eq!(
        bodies.len(),
        1,
        "one watch breach must call the slow judge exactly once: {bodies:?}"
    );
    let request = &bodies[0];
    assert!(request.contains("Category: watch"), "request: {request}");
    assert!(
        request.contains("watch cmd fail (cmdfail): 60% >= 60%"),
        "the slow judge must receive the real watch breach evidence: {request}"
    );
    assert!(
        request.contains("<signal>") && request.contains(signal_id),
        "the slow judge packet must carry the real signal id: {request}"
    );
}
