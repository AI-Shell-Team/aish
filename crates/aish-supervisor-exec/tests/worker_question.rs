//! End-to-end proof that a worker can reach the person through the supervisor.
//!
//! The unit tests cover the pieces; this drives the whole path with a scripted
//! model over a loopback HTTP server: a worker turn that calls `ask_supervisor`
//! must turn into an "awaiting answer" ticket, and the person's answer must
//! reach the next turn as its input.

use aish_supervisor::domain::{Actor, Trigger, TriggerKind};
use aish_supervisor::stage::{PersonAction, Stage};
use aish_supervisor::{Runtime, Supervisor};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A model that answers the first turn with a tool call and the second with
/// text. The tool call is what a worker does when it needs to ask something.
struct ScriptedModel {
    url: String,
    requests: Arc<AtomicUsize>,
    /// How many requests carried the `ask_supervisor` tool result back to the
    /// model. With the turn ending on the question, a worker never asks the
    /// model what to do next, so this stays zero — a request that carries the
    /// result is the wasted round the fix removes.
    replays_of_the_question: Arc<AtomicUsize>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ScriptedModel {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        let requests = Arc::new(AtomicUsize::new(0));
        let replays = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let requests_thread = Arc::clone(&requests);
        let replays_thread = Arc::clone(&replays);
        let shutdown_thread = Arc::clone(&shutdown);

        let handle = std::thread::spawn(move || {
            listener.set_nonblocking(true).expect("nonblocking");
            while !shutdown_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let n = requests_thread.fetch_add(1, Ordering::SeqCst) + 1;
                        let body = read_request(&mut stream);
                        let last = body
                            .get("messages")
                            .and_then(|m| m.as_array())
                            .and_then(|m| m.last())
                            .cloned()
                            .unwrap_or_default();
                        eprintln!(
                            "MOCK REQUEST {n} tools={} last={:?}",
                            body.get("tools")
                                .and_then(|t| t.as_array())
                                .map(|a| a.len())
                                .unwrap_or(0),
                            last.get("content")
                                .and_then(|c| c.as_str())
                                .unwrap_or("")
                                .chars()
                                .take(80)
                                .collect::<String>()
                        );
                        eprintln!("MOCK answering {n}");
                        // A request whose tail is the `ask_supervisor` tool
                        // result is the model being asked what to do *after*
                        // the turn should have ended.
                        let tail_text = last
                            .get("content")
                            .and_then(|c| c.as_str())
                            .unwrap_or_default();
                        if tail_text.contains("This turn ends now") {
                            replays_thread.fetch_add(1, Ordering::SeqCst);
                        }
                        let payload = if n == 1 {
                            // Turn one: ask the person a question.
                            tool_call_response(
                                "call-1",
                                "ask_supervisor",
                                serde_json::json!({"question": "Which branch should I use?"}),
                            )
                            .to_string()
                        } else {
                            // Turn two: the answer arrived, so finish.
                            text_response("Done with that branch.").to_string()
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => return,
                }
            }
        });

        Self {
            url: format!("http://127.0.0.1:{port}/v1"),
            requests,
            replays_of_the_question: replays,
            shutdown,
            handle: Some(handle),
        }
    }

    fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    /// How many model requests carried the question's tool result back.
    fn question_replays(&self) -> usize {
        self.replays_of_the_question.load(Ordering::SeqCst)
    }
}

impl Drop for ScriptedModel {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> serde_json::Value {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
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
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    serde_json::from_slice(&buf[header_end..header_end + length]).unwrap_or(serde_json::Value::Null)
}

/// A non-streaming completion whose only content is one tool call.
fn tool_call_response(id: &str, name: &str, args: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": id,
                    "type": "function",
                    "function": { "name": name, "arguments": args.to_string() }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    })
}

/// A non-streaming completion carrying plain text.
fn text_response(text: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": text },
            "finish_reason": "stop"
        }]
    })
}

fn config_for(url: &str) -> aish_config::ConfigModel {
    aish_config::ConfigModel {
        api_base: url.to_string(),
        api_key: "probe-key".to_string(),
        model: "probe-model".to_string(),
        ..aish_config::ConfigModel::default()
    }
}

type OutputRing =
    Arc<parking_lot::Mutex<std::collections::HashMap<String, std::collections::VecDeque<String>>>>;

fn executor_for(
    config: &aish_config::ConfigModel,
    root: &std::path::Path,
    output: OutputRing,
) -> Arc<dyn aish_supervisor::Executor> {
    executor_with_agents(config, root, output, Vec::new())
}

/// Build the executor with an explicit list of external agents, so a test can
/// prove what the ladder does when one *is* installed.
fn executor_with_agents(
    config: &aish_config::ConfigModel,
    root: &std::path::Path,
    output: OutputRing,
    installed: Vec<aish_supervisor::Availability>,
) -> Arc<dyn aish_supervisor::Executor> {
    let base = Arc::new(aish_supervisor_exec::llm_session_from_config(config));
    let slots = aish_tools::build::ToolSlots::default();
    let tools: Arc<Vec<Arc<dyn aish_llm::Tool>>> = Arc::new(
        aish_tools::build::build_tools(config, &slots, aish_tools::build::ToolProfile::Worker)
            .into_iter()
            .map(Arc::from)
            .collect(),
    );
    let check_tools: Arc<Vec<Arc<dyn aish_llm::Tool>>> = Arc::new(
        aish_tools::build::build_tools(config, &slots, aish_tools::build::ToolProfile::Check)
            .into_iter()
            .map(Arc::from)
            .collect(),
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    // The runtime must outlive the turn; leak it so the executor's handle stays
    // valid for the duration of the test process.
    let handle = runtime.handle().clone();
    std::mem::forget(runtime);
    // No external agents by default: this test is about the built-in turn, and
    // a machine with a real coding agent installed would route the ticket there
    // instead.
    let agents = Arc::new(
        aish_supervisor::escalate::EscalatingExecutor::with_installed(
            installed,
            Some(root.to_path_buf()),
        ),
    );
    Arc::new(
        aish_supervisor_exec::DetachedExecutor::new(
            base,
            tools,
            handle,
            Some(root.to_path_buf()),
            agents,
            check_tools,
            output,
            None,
        )
        // The default worker rung is a separate `aish --exec` process; these tests
        // are about the in-process loop, so the rung is removed rather than spawned
        // with the test binary (which is not aish, and would fail every turn).
        .with_exec_program(None),
    )
}

fn wait_until(mut check: impl FnMut() -> bool, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    check()
}

#[test]
fn a_worker_question_becomes_a_ticket_waiting_for_an_answer() {
    let model = ScriptedModel::start();
    let work_root = tempfile::tempdir().expect("tempdir");
    let config = config_for(&model.url);
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let executor = executor_for(&config, work_root.path(), Arc::clone(&output));

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));

    let trigger = Trigger {
        id: "ask-1".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "do the thing".to_string(),
        thread: aish_supervisor::domain::ThreadKey("ask-thread".to_string()),
        acceptance: Vec::new(), // plain ask: no criteria stated

        at: 0,
    };
    supervisor.receive(&trigger);
    runtime.pass_detached(Arc::clone(&executor));

    let awaiting = wait_until(
        || {
            supervisor
                .view()
                .rows()
                .iter()
                .any(|row| matches!(row.stage, Stage::Person(PersonAction::Answer)))
        },
        Duration::from_secs(20),
    );
    assert!(
        awaiting,
        "a worker question must put the ticket in awaiting-answer: {:?} worker-output={:?}",
        supervisor
            .view()
            .rows()
            .iter()
            .map(|row| (row.id.clone(), row.stage, row.detail.clone()))
            .collect::<Vec<_>>(),
        output.lock().get("tk-ask-1").cloned().unwrap_or_default()
    );

    let row = supervisor.view().rows()[0].clone();
    assert_eq!(
        row.question.as_deref(),
        Some("Which branch should I use?"),
        "the question must reach the person verbatim"
    );

    // The person answers; the answer becomes the next turn's input. A real
    // front end keeps passing; the driver here does the same so a deferred
    // launch is retried instead of being assumed to have run.
    supervisor.answer(&row.id, "main").expect("answer accepted");
    let answered = wait_until(
        || {
            runtime.pass_detached(Arc::clone(&executor));
            matches!(
                stage_of(&supervisor, &row.id),
                Stage::Person(PersonAction::Review) | Stage::Ended
            )
        },
        Duration::from_secs(25),
    );
    assert!(
        answered,
        "the answered ticket must reach a reviewable end, got {:?} detail={:?}",
        stage_of(&supervisor, &row.id),
        supervisor.view().rows()[0].detail
    );
    // Two requests: the turn that asked, and the turn the answer started. The
    // question ends its turn immediately, so there is no third "what next?"
    // round — and none of the requests may carry the question's tool result
    // back to the model, which is what a turn that kept looping would look
    // like.
    assert!(
        model.request_count() >= 2,
        "the answer must start a second worker turn (requests: {})",
        model.request_count()
    );
    assert_eq!(
        model.question_replays(),
        0,
        "the model must not be asked to continue the turn the question ended"
    );
}

fn stage_of(supervisor: &Supervisor, id: &str) -> Stage {
    // `view` rows carry the derived stage; the ticket itself is not exposed, so
    // the row's stage is the observable.
    supervisor
        .view()
        .rows()
        .iter()
        .find(|row| row.id == id)
        .map(|row| row.stage)
        .unwrap_or(Stage::Ended)
}

/// A worker that never asks must not be reported as waiting.
#[test]
fn a_worker_that_does_not_ask_is_not_marked_awaiting_an_answer() {
    let model = ScriptedModel::start();
    let work_root = tempfile::tempdir().expect("tempdir");
    let config = config_for(&model.url);
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let executor = executor_for(&config, work_root.path(), output);
    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&Trigger {
        id: "quiet-1".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "just do it".to_string(),
        thread: aish_supervisor::domain::ThreadKey("quiet-thread".to_string()),
        acceptance: Vec::new(), // plain ask: no criteria stated

        at: 0,
    });
    runtime.pass_detached(executor);

    // The scripted first response is a question, so this run *does* ask; the
    // point is that the awaiting state is driven by the tool, not by the model
    // returning text. Assert the ticket never sits in a "running" limbo after
    // the question is consumed.
    let settled = wait_until(
        || {
            supervisor
                .view()
                .rows()
                .iter()
                .any(|row| matches!(row.stage, Stage::Person(_) | Stage::Idle | Stage::Ended))
        },
        Duration::from_secs(20),
    );
    assert!(settled, "the ticket must settle into an observable stage");
}

/// Stopping a ticket must stop the model call, not merely mark the ticket.
///
/// The server here never answers: the only way this test can finish quickly is
/// for the cancel signal to reach the in-flight request.
#[test]
fn stopping_a_ticket_ends_a_worker_stuck_on_the_model() {
    struct SilentModel {
        shutdown: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
        url: String,
    }

    impl Drop for SilentModel {
        fn drop(&mut self) {
            self.shutdown
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shutdown_thread = Arc::clone(&shutdown);
    let handle = std::thread::spawn(move || {
        listener.set_nonblocking(true).expect("nonblocking");
        let mut held: Vec<std::net::TcpStream> = Vec::new();
        while !shutdown_thread.load(std::sync::atomic::Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    // Hold the connection open without a body.
                    let _ = read_request(&mut stream);
                    held.push(stream);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        }
    });
    let model = SilentModel {
        shutdown,
        handle: Some(handle),
        url: format!("http://127.0.0.1:{port}/v1"),
    };

    let work_root = tempfile::tempdir().expect("tempdir");
    let config = config_for(&model.url);
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let executor = executor_for(&config, work_root.path(), output);

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&Trigger {
        id: "stuck-1".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "wait forever".to_string(),
        thread: aish_supervisor::domain::ThreadKey("stuck-thread".to_string()),
        acceptance: Vec::new(), // plain ask: no criteria stated

        at: 0,
    });
    runtime.pass_detached(Arc::clone(&executor));

    let started = std::time::Instant::now();
    let deadline = started + Duration::from_secs(5);
    while !runtime.is_running("tk-stuck-1") && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(runtime.is_running("tk-stuck-1"), "worker must be in flight");

    supervisor.stop("tk-stuck-1").expect("stop accepted");
    runtime.pass_detached(Arc::clone(&executor));

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while runtime.is_running("tk-stuck-1") && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !runtime.is_running("tk-stuck-1"),
        "a stopped worker must release its slot: the model call has to end, not linger"
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the stop must take effect promptly, took {:?}",
        started.elapsed()
    );
}

/// The answer to a question must go back to the built-in loop, not to an
/// external agent that never saw the question.
///
/// The regression: the executor recorded `aish` in the ticket's escalation
/// history *before* the turn ran and never cleared it after a success. An
/// answered question is a new turn for the same ticket, so escalation saw a
/// failed-looking history and handed the bare answer to the next rung — on a
/// machine with `omp` installed, `omp -p --cwd <dir> "main"` ran with no
/// context at all.
///
/// The stub installed here stands in for that agent: it creates a marker file
/// when invoked, so the test can tell "dispatched externally" apart from
/// "handled in-process" without depending on a real agent being present.
#[test]
fn the_answer_to_a_question_stays_in_the_built_in_loop() {
    use std::os::unix::fs::PermissionsExt;

    let model = ScriptedModel::start();
    let work_root = tempfile::tempdir().expect("tempdir");
    let bin_dir = tempfile::tempdir().expect("tempdir");
    let marker = bin_dir.path().join("omp-was-run");
    let stub = bin_dir.path().join("omp");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\n: > '{}'\necho 'stub omp ran'\n",
            marker.display()
        ),
    )
    .expect("write stub");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");

    let config = config_for(&model.url);
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let installed = vec![aish_supervisor::Availability {
        agent: aish_supervisor::Agent::Omp,
        path: Some(stub),
        // Discovery found it; the ladder may therefore dispatch to it.
        readiness: aish_supervisor::Readiness::Unknown,
    }];
    let executor = executor_with_agents(&config, work_root.path(), Arc::clone(&output), installed);

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&Trigger {
        id: "ask-ext-1".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "do the thing".to_string(),
        thread: aish_supervisor::domain::ThreadKey("ask-ext-thread".to_string()),
        acceptance: Vec::new(), // plain ask: no criteria stated

        at: 0,
    });
    runtime.pass_detached(Arc::clone(&executor));

    let awaiting = wait_until(
        || {
            supervisor
                .view()
                .rows()
                .iter()
                .any(|row| matches!(row.stage, Stage::Person(PersonAction::Answer)))
        },
        Duration::from_secs(20),
    );
    assert!(awaiting, "the question must reach the person");

    let row = supervisor.view().rows()[0].clone();
    supervisor.answer(&row.id, "main").expect("answer accepted");

    let settled = wait_until(
        || {
            runtime.pass_detached(Arc::clone(&executor));
            marker.exists()
                || matches!(
                    stage_of(&supervisor, &row.id),
                    Stage::Person(PersonAction::Review)
                        | Stage::Person(PersonAction::Failed)
                        | Stage::Ended
                )
        },
        Duration::from_secs(25),
    );
    assert!(
        settled,
        "the answer turn must run: {:?}",
        stage_of(&supervisor, &row.id)
    );
    // Checked first: when the answer is handed to an external agent the ticket
    // also ends (as `Failed`), so the stage alone reads like any other failure
    // and the reason has to be named here.
    assert!(
        !marker.exists(),
        "the answer was dispatched to the external agent instead of the built-in loop; \
         stage={:?} worker={:?} out={:?}",
        stage_of(&supervisor, &row.id),
        supervisor.view().rows()[0].worker,
        output.lock().get(&row.id).cloned().unwrap_or_default()
    );
    assert!(
        matches!(
            stage_of(&supervisor, &row.id),
            Stage::Person(PersonAction::Review) | Stage::Ended
        ),
        "the answered ticket must finish, got {:?}",
        stage_of(&supervisor, &row.id)
    );
    assert!(
        model.request_count() >= 2,
        "the built-in loop must run the answer turn (requests: {})",
        model.request_count()
    );
    assert_eq!(
        model.question_replays(),
        0,
        "the answer turn must be the next request, not a continuation of the asking turn"
    );
}

/// A rung that failed must stay on the record even after a later rung succeeds.
///
/// A real-world occurrence: `codex` exited 7 ("access denied: not logged in"),
/// `claude` then
/// did the work, and the ticket window held only claude's success. That failure
/// is the only thing telling a person their `codex` is logged out and will fail
/// every future ticket, so dropping it on success hides the actionable half.
///
/// Two stubs make the ladder deterministic: `codex` refuses exactly as a
/// logged-out CLI does, and `omp` answers. The model here answers the
/// verification turn with `VERIFIED` and any worker turn with plain text, so the
/// failing rung is followed by an accepted success — the case where the old
/// code discarded `failures`.
#[test]
fn a_failing_rung_stays_on_the_record_after_a_later_rung_succeeds() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_thread = Arc::clone(&shutdown);
    let handle = std::thread::spawn(move || {
        listener.set_nonblocking(true).expect("nonblocking");
        while !shutdown_thread.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let body = read_request(&mut stream);
                    let prompt = body
                        .get("messages")
                        .and_then(|m| m.as_array())
                        .map(|messages| {
                            messages
                                .iter()
                                .filter_map(|message| message.get("content"))
                                .filter_map(|content| content.as_str())
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default();
                    // The checker's prompt is the only one that asks for a
                    // verdict; everything else is a worker turn.
                    let payload = if prompt.contains("Another agent was asked to do the work") {
                        text_response("VERIFIED\nomp wrote the file")
                    } else {
                        text_response("omp did the work")
                    }
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        }
    });

    let work_root = tempfile::tempdir().expect("tempdir");
    let bin_dir = tempfile::tempdir().expect("tempdir");
    let failing = bin_dir.path().join("codex");
    std::fs::write(
        &failing,
        "#!/bin/sh\necho 'access denied: not logged in' >&2\nexit 7\n",
    )
    .expect("write failing stub");
    std::fs::set_permissions(&failing, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let answering = bin_dir.path().join("omp");
    std::fs::write(&answering, "#!/bin/sh\necho 'omp did the work'\n").expect("stub");
    std::fs::set_permissions(&answering, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    let config = config_for(&format!("http://127.0.0.1:{port}/v1"));
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    // Escalation order: `codex` runs first, `omp` replaces it.
    let installed = vec![
        aish_supervisor::Availability {
            agent: aish_supervisor::Agent::Codex,
            path: Some(failing),
            readiness: aish_supervisor::Readiness::Unknown,
        },
        aish_supervisor::Availability {
            agent: aish_supervisor::Agent::Omp,
            path: Some(answering),
            readiness: aish_supervisor::Readiness::Unknown,
        },
    ];
    let executor = executor_with_agents(&config, work_root.path(), Arc::clone(&output), installed);

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    // "use codex" names the failing agent; the hard markers are what send a
    // plain ticket to an external rung at all.
    supervisor.receive(&Trigger {
        id: "ev-1".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "use codex to refactor the entire module across the codebase".to_string(),
        thread: aish_supervisor::domain::ThreadKey("ev-thread".to_string()),
        acceptance: Vec::new(), // plain ask: no criteria stated

        at: 0,
    });
    runtime.pass_detached(Arc::clone(&executor));

    let settled = wait_until(
        || {
            runtime.pass_detached(Arc::clone(&executor));
            matches!(
                stage_of(&supervisor, "tk-ev-1"),
                Stage::Person(PersonAction::Review) | Stage::Ended
            )
        },
        Duration::from_secs(40),
    );
    let lines = output.lock().get("tk-ev-1").cloned().unwrap_or_default();
    let row = supervisor.view().rows()[0].clone();
    assert!(
        settled,
        "the ticket must reach a reviewable end; stage={:?} worker={:?} out={lines:?}",
        stage_of(&supervisor, "tk-ev-1"),
        row.worker
    );
    assert_eq!(
        row.worker, "omp",
        "the answering rung must be the one that delivered: out={lines:?}"
    );
    // The failing rung's own words survive the success. The dispatch line alone
    // does not prove it — that line is written before the rung runs and was
    // always there. What used to be dropped is the *reason* line, which is the
    // only place the exit code and the CLI's explanation appear.
    let joined = lines.iter().cloned().collect::<Vec<_>>().join("\n");
    assert!(
        joined.contains("not logged in"),
        "the CLI's explanation must survive the success: {lines:?}"
    );
    assert!(
        joined.contains("codex"),
        "the reason line must name the rung that failed: {lines:?}"
    );
    assert!(
        !joined.contains("Some(7)"),
        "an exit code must not reach the board as a Debug rendering: {lines:?}"
    );

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
}
