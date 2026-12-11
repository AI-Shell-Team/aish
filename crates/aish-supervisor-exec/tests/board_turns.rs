//! The board's real multi-turn flow, over a loopback mock provider.
//!
//! The other integration test proves the question path. This one drives what the
//! console actually does: a person asks the supervisor for something, the
//! supervisor's planning turn returns a dependency graph, the graph becomes real
//! tickets, their workers run against the same mock provider, and the results
//! come back as bounded cards. Everything observed here is the product's own
//! machinery — `Supervisor::accept_plan`, `Runtime::pass_detached`,
//! `DetachedExecutor`, `aish_supervisor::card` — with only the model replaced by
//! a scripted HTTP server.
//!
//! What each turn is observed through, and why:
//!
//! - **prompt budgets**: every request the mock receives is recorded with its
//!   estimated prompt tokens, so "the worker was handed the dependency card" and
//!   "the successor session got the handoff" are assertions on real bytes.
//! - **cards**: `row.detail` must be a bounded rendering, never the worker's raw
//!   prose.
//! - **ticket ids**: plan steps are content-addressed, so the ids the assertions
//!   use are the ones the board would show.

use aish_supervisor::domain::{Actor, Trigger, TriggerKind};
use aish_supervisor::stage::PersonAction;
use aish_supervisor::{PlanStep, Runtime, Supervisor};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// One request the mock provider answered, as the test observes it.
#[derive(Debug, Clone)]
struct Seen {
    /// The prompt's last message, i.e. what the worker was asked.
    prompt: String,
    /// Rough prompt size in tokens (4 bytes/token), for the budget assertions.
    prompt_tokens: usize,
    /// How many tools the request offered.
    tools: usize,
}

/// A provider that answers with scripted text, recording every request.
///
/// The answer is chosen by `reply`, so a test says what each turn means instead
/// of depending on request order alone.
struct MockProvider {
    url: String,
    seen: Arc<parking_lot::Mutex<Vec<Seen>>>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockProvider {
    fn start(reply: impl Fn(usize, &str) -> String + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen_thread = Arc::clone(&seen);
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
                                    .rev()
                                    .find(|message| {
                                        message.get("role").and_then(|r| r.as_str()) == Some("user")
                                    })
                                    .and_then(|message| message.get("content"))
                                    .and_then(|content| content.as_str())
                                    .unwrap_or("")
                                    .to_string()
                            })
                            .unwrap_or_default();
                        let tools = body
                            .get("tools")
                            .and_then(|t| t.as_array())
                            .map(|tools| tools.len())
                            .unwrap_or(0);
                        // The wire bytes are what the provider bills for, so the
                        // budget is measured on the serialized request.
                        let bytes = serde_json::to_string(&body).map(|s| s.len()).unwrap_or(0);
                        let index = {
                            let mut seen = seen_thread.lock();
                            seen.push(Seen {
                                prompt: prompt.clone(),
                                prompt_tokens: bytes.div_ceil(4),
                                tools,
                            });
                            seen.len()
                        };
                        let payload = text_response(&reply(index, &prompt)).to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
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
            seen,
            shutdown,
            handle: Some(handle),
        }
    }

    /// Every request received so far, oldest first.
    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().clone()
    }

    /// The prompt of the request that mentioned `needle`, if any.
    fn prompt_containing(&self, needle: &str) -> Option<String> {
        self.requests()
            .into_iter()
            .find(|seen| seen.prompt.contains(needle))
            .map(|seen| seen.prompt)
    }
}

impl Drop for MockProvider {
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

fn text_response(text: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "chatcmpl-mock",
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
    sessions: aish_supervisor::session::SessionTable,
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
    let handle = runtime.handle().clone();
    std::mem::forget(runtime);
    // No external agent: this test is about the built-in turn, and a machine
    // with a real coding agent installed would route the ticket there instead.
    let agents = Arc::new(
        aish_supervisor::escalate::EscalatingExecutor::with_installed(
            Vec::new(),
            Some(root.to_path_buf()),
        ),
    );
    // No `--exec` worker: the ladder's default rung is a separate process, and
    // this test is about the in-process loop. Removing the program makes the
    // plan skip that rung explicitly instead of spawning a binary that is not
    // there (which would report a failure the test never asked about).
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
        .with_exec_program(None)
        .with_sessions(sessions),
    )
}

fn wait_for(mut check: impl FnMut() -> bool, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    check()
}

fn step(id: &str, prompt: &str, depends_on: &[&str]) -> PlanStep {
    PlanStep {
        id: id.to_string(),
        title: format!("step {id}"),
        prompt: prompt.to_string(),
        depends_on: depends_on.iter().map(|dep| dep.to_string()).collect(),
        priority: 0,
        acceptance: Vec::new(),
    }
}

/// A plan becomes real tickets; each root runs; the dependent one receives the
/// upstream result card in its prompt; a long answer comes back bounded.
#[test]
fn a_plan_runs_step_by_step_and_the_dependent_sees_the_upstream_card() {
    let model = MockProvider::start(|_, prompt| {
        if prompt.contains("list every crate") {
            format!(
                "Scanned the tree.\nFound 21 crates.\n{}",
                "All of them build. ".repeat(200)
            )
        } else if prompt.contains("fix the failing crates") {
            "Fixed the two broken crates; tests pass.".to_string()
        } else {
            "ack".to_string()
        }
    });
    let work_root = tempfile::tempdir().expect("tempdir");
    let config = config_for(&model.url);
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_for(&config, work_root.path(), output, Arc::clone(&sessions));

    let supervisor = Arc::new(Supervisor::new());
    supervisor.set_sessions(Arc::clone(&sessions));
    let runtime = Runtime::new(Arc::clone(&supervisor));

    let thread = aish_supervisor::domain::ThreadKey("board-thread".to_string());
    let steps = vec![
        step("scan", "list every crate in the workspace", &[]),
        step("fix", "fix the failing crates", &["scan"]),
    ];
    let ids = supervisor.accept_plan(&thread, "clean up the workspace", &steps);
    assert_eq!(ids.len(), 2, "one ticket per step");
    let scan = ids[0].clone();
    let fix = ids[1].clone();
    assert!(scan.starts_with("tk-plan-"), "content-addressed id: {scan}");

    // Only the root is runnable: the dependent is held by its edge, which is
    // visible without consuming the queued launch (taking it here would strand
    // it, since this test drives dispatch through the runtime, not by hand).
    assert_eq!(
        supervisor.open_prereqs(&fix),
        vec![scan.clone()],
        "the dependent step waits on the root"
    );
    assert!(
        supervisor.open_prereqs(&scan).is_empty(),
        "the root waits on nothing"
    );

    // Drive the board until both tickets are reviewable, passing like a real
    // daemon would.
    let finished = wait_for(
        || {
            runtime.pass_detached(Arc::clone(&executor));
            let rows = supervisor.view().rows().to_vec();
            rows.len() == 2
                && rows
                    .iter()
                    .all(|row| matches!(row.stage, aish_supervisor::stage::Stage::Person(_)))
        },
        Duration::from_secs(40),
    );
    assert!(
        finished,
        "both plan steps must finish: {:?}",
        supervisor
            .view()
            .rows()
            .iter()
            .map(|row| (row.id.clone(), row.stage, row.detail.clone()))
            .collect::<Vec<_>>()
    );

    // The dependent's prompt carries the upstream card, not its raw prose: the
    // scan step answered with a 4000-character paragraph, and what the fix step
    // was handed must be the bounded result.
    let fix_prompt = model
        .prompt_containing("fix the failing crates")
        .expect("the dependent step ran");
    assert!(
        fix_prompt.contains("Completed prerequisite results"),
        "the dependent must receive the upstream card: {fix_prompt}"
    );
    assert!(
        fix_prompt.contains("Found 21 crates"),
        "the card keeps the worker's own lines: {fix_prompt}"
    );
    assert!(
        fix_prompt.len() < 4_000,
        "the dependency card is bounded, not the raw answer: {} bytes",
        fix_prompt.len()
    );

    // Every finished ticket's detail is a bounded rendering, never raw prose.
    for row in supervisor.view().rows() {
        assert!(
            row.detail.len() <= 1_600,
            "ticket {} detail is not bounded: {} bytes",
            row.id,
            row.detail.len()
        );
    }

    // The graph is real edges, not an inferred order: once the upstream step
    // succeeded, the dependent has nothing left to wait for.
    assert_eq!(
        supervisor.open_prereqs(&fix),
        Vec::<String>::new(),
        "the upstream step delivered, so the edge is satisfied"
    );
}

/// A user ask through the real trigger path becomes one ticket, runs, and its
/// session row disappears once a person accepts the result.
#[test]
fn an_accepted_ticket_runs_and_its_session_row_is_forgotten() {
    let model =
        MockProvider::start(|_, _| "Rotated the token and updated deploy.yaml.".to_string());
    let work_root = tempfile::tempdir().expect("tempdir");
    let config = config_for(&model.url);
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_for(&config, work_root.path(), output, Arc::clone(&sessions));

    let supervisor = Arc::new(Supervisor::new());
    supervisor.set_sessions(Arc::clone(&sessions));
    let runtime = Runtime::new(Arc::clone(&supervisor));

    supervisor.receive(&Trigger {
        id: "rotate-1".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "rotate the staging token".to_string(),
        thread: aish_supervisor::domain::ThreadKey("op-thread".to_string()),
        acceptance: Vec::new(), // plain ask: no criteria stated

        at: 0,
    });
    let settled =
        wait_for(
            || {
                runtime.pass_detached(Arc::clone(&executor));
                supervisor.view().rows().iter().any(|row| {
                    row.stage == aish_supervisor::stage::Stage::Person(PersonAction::Review)
                })
            },
            Duration::from_secs(30),
        );
    assert!(settled, "the ask must reach a reviewable result");
    let row = supervisor.view().rows()[0].clone();
    assert!(
        row.detail.contains("Rotated the token"),
        "the detail is the worker's own line: {}",
        row.detail
    );

    // A worker turn leaves a session row; accepting the work retires the ticket,
    // and its session must go with it.
    assert_eq!(supervisor.session_rows().len(), 1, "the turn had a session");
    supervisor.accept(&row.id).expect("accepted");
    assert!(
        supervisor.session_rows().is_empty(),
        "an accepted ticket keeps no session row"
    );

    // The prompt the worker received was a real worker prompt: it offered tools.
    let seen = model.requests();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].tools > 0, "a worker must be offered real tools");
    assert!(seen[0].prompt_tokens > 0);
}
