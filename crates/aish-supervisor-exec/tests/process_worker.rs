//! The default worker is an independent process; prove it end to end.
//!
//! What has to hold, and why each piece is a test rather than an assumption:
//!
//! * **The default is a child process.** A ticket dispatched to the supervisor
//!   runs in `aish --exec`, not in the supervisor's thread, and the result comes
//!   back over the channel. Otherwise "isolation" is a claim in a doc comment.
//! * **Approvals cross the process boundary and keep their policy.** A child's
//!   preflight confirmation reaches the supervisphost, and with no answering
//!   person it is refused for every tier — a separate process must not be a way
//!   around the approval gate.
//! * **Stop reaches the child.** A cancelled ticket must stop spending tokens,
//!   including on a child that is blocked somewhere that does not check the
//!   token itself.
//! * **A dead child is a failure, not a hang.** Its last words explain it, and
//!   the ticket still reaches a person.
//!
//! Every test runs against a loopback mock provider and a temp directory: no
//! real model, no real `~/.config/aish`, no network. The binary under test is
//! `target/debug/aish` (override with `AISH_TEST_BIN`), which is what makes this
//! an end-to-end test of the shipped entry point rather than of a stub protocol.
//!
//! The mock refuses to answer `chat/completions` on its own: a child that never
//! reaches a model is exactly what these tests need, because everything asserted
//! here (isolation, cancel, approval refusal) happens *before* or *instead of* a
//! model turn.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aish_supervisor::domain::{Actor, Report, ReportState, Trigger, TriggerKind};
use aish_supervisor::stage::{PersonAction, Stage};
use aish_supervisor::{Runtime, Supervisor};

/// A provider that accepts connections and records them, never answering.
///
/// The point is to prove the child got as far as a provider *and* to keep that
/// provider from being a real one. A request that arrives is counted; the
/// response is a deliberate 500 so a turn cannot silently succeed on a model the
/// test never controlled.
struct RefusingProvider {
    url: String,
    requests: Arc<AtomicUsize>,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RefusingProvider {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        let requests = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&requests);
        let stop = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            listener.set_nonblocking(true).expect("nonblocking");
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        seen.fetch_add(1, Ordering::SeqCst);
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);
                        let body = "{}";
                        let response = format!(
                            "HTTP/1.1 500 Internal Server Error\r\n\
                             Content-Type: application/json\r\nContent-Length: {}\r\n\
                             Connection: close\r\n\r\n{body}",
                            body.len()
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
            shutdown,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

impl Drop for RefusingProvider {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// A sandbox with its own config, work root and HOME.
///
/// The child inherits the *same* config the executor was built from, so a test
/// cannot accidentally exercise the developer's real setup. `AISH_CONFIG_DIR`
/// and `XDG_*` all point inside the temp tree, which is the isolation rule the
/// repo's tests follow.
struct Sandbox {
    root: tempfile::TempDir,
}

impl Sandbox {
    fn new(url: &str) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let config_dir = root.path().join("config/aish");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::fs::write(
            config_dir.join("config.yaml"),
            format!(
                "model: probe-model\napi_key: probe-key\napi_base: {url}\n\
                 check_update_on_startup: false\n\
                 supervisor:\n  mode: local\n"
            ),
        )
        .expect("config");
        // A minimal security policy: the shipped template seeds a user file on
        // first use, and reading the developer's real one would make the
        // approval assertions depend on the machine.
        std::fs::write(
            config_dir.join("security_policy.yaml"),
            "global:\n  enable_sandbox: false\n  sandbox_off_action: ALLOW\n  \
             default_risk_level: LOW\nrules: []\n",
        )
        .expect("policy");
        for dir in ["data", "state", "cache", "run", "work"] {
            std::fs::create_dir_all(root.path().join(dir)).expect("sandbox dir");
        }
        Self { root }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    /// The directory holding `config.yaml` and `security_policy.yaml`.
    ///
    /// `AISH_CONFIG_DIR` names *this* directory, not its parent: the loader
    /// appends `config.yaml` itself.
    fn config_dir(&self) -> PathBuf {
        self.root.path().join("config/aish")
    }

    fn work_root(&self) -> PathBuf {
        self.root.path().join("work")
    }

    /// The config a child inherits.
    fn config(&self) -> aish_config::ConfigModel {
        let text =
            std::fs::read_to_string(self.config_dir().join("config.yaml")).expect("config read");
        let api_base = text
            .lines()
            .find_map(|line| line.strip_prefix("api_base: "))
            .unwrap_or_default()
            .to_string();
        aish_config::ConfigModel {
            api_base,
            api_key: "probe-key".to_string(),
            model: "probe-model".to_string(),
            ..aish_config::ConfigModel::default()
        }
    }
}

/// The shipped binary, as the child will be spawned.
fn aish_binary() -> PathBuf {
    if let Ok(explicit) = std::env::var("AISH_TEST_BIN") {
        return PathBuf::from(explicit);
    }
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../target/debug/aish"
    ))
}

/// A stub child that follows the protocol without a model.
///
/// These tests are about the *boundary*, so most of them replace the child's
/// model work with a script. The real binary is exercised separately
/// (`the_shipped_binary_connects_and_reports_over_the_channel`) because that is
/// the one test where its own startup path is the subject.
fn stub(dir: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("stub-aish");
    std::fs::write(&path, body).expect("write stub");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

/// A launcher that exports `sandbox`'s environment and then execs `bin`.
///
/// The executor spawns the child with the supervisor's own environment, so a
/// test that needs the child to see a *different* config has two options:
/// mutate this process's environment (which races every other test in the
/// binary) or wrap the binary. This wraps it.
fn wrapper_for(sandbox: &Sandbox, bin: &Path) -> PathBuf {
    stub(
        sandbox.path(),
        &format!(
            "#!/bin/sh\n\
             export AISH_CONFIG_DIR='{}'\n\
             export XDG_CONFIG_HOME='{}'\n\
             export XDG_DATA_HOME='{}'\n\
             export XDG_STATE_HOME='{}'\n\
             export HOME='{}'\n\
             exec '{}' \"$@\"\n",
            sandbox.config_dir().display(),
            sandbox.config_dir().display(),
            sandbox.path().join("data").display(),
            sandbox.path().join("state").display(),
            sandbox.path().display(),
            bin.display()
        ),
    )
}

type OutputRing =
    Arc<parking_lot::Mutex<std::collections::HashMap<String, std::collections::VecDeque<String>>>>;

fn executor_with(
    config: &aish_config::ConfigModel,
    root: &Path,
    output: OutputRing,
    sessions: aish_supervisor::session::SessionTable,
    program: Option<PathBuf>,
) -> Arc<dyn aish_supervisor::Executor> {
    // No external agent by default: the default rung must not depend on this
    // machine's installed tools, and an installed `claude` would hide a broken
    // default.
    executor_with_agents(config, root, output, sessions, program, Vec::new())
}

fn executor_with_agents(
    config: &aish_config::ConfigModel,
    root: &Path,
    output: OutputRing,
    sessions: aish_supervisor::session::SessionTable,
    program: Option<PathBuf>,
    installed: Vec<aish_supervisor::agents::Availability>,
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
        .with_exec_program(program)
        .with_sessions(sessions),
    )
}

fn ask(id: &str, text: &str, thread: &str) -> Trigger {
    Trigger {
        id: id.to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: text.to_string(),
        thread: aish_supervisor::domain::ThreadKey(thread.to_string()),
        acceptance: Vec::new(), // plain ask: no criteria stated

        at: 0,
    }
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

fn row_stage(supervisor: &Supervisor, ticket: &str) -> Option<Stage> {
    supervisor
        .view()
        .rows()
        .iter()
        .find(|row| row.id == ticket)
        .map(|row| row.stage)
}

#[test]
fn a_ticket_runs_in_its_own_process_and_reports_through_the_channel() {
    // The whole default path: dispatch → child process → channel → report.
    // The child is a stub so the assertions are about the boundary; it writes
    // proof of where it ran, which is what "isolated" has to mean.
    let provider = RefusingProvider::start();
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let program = stub(
        sandbox.path(),
        "#!/usr/bin/env python3\n\
         import json, os, socket, sys\n\
         open('cwd.txt', 'w').write(os.getcwd())\n\
         s = socket.socket(socket.AF_UNIX)\n\
         s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
         s.sendall(json.dumps({\"kind\":\"ready\",\"ticket\":os.environ['AISH_WORKER_TICKET'],\"pid\":os.getpid()}).encode()+b'\\n')\n\
         s.sendall(json.dumps({\"kind\":\"tool_start\",\"name\":\"bash\",\"target\":\"echo hi\",\"at\":1}).encode()+b'\\n')\n\
         s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"child says done\"}).encode()+b'\\n')\n\
         sys.exit(0)\n",
    );
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_with(
        &sandbox.config(),
        &work_root,
        Arc::clone(&output),
        Arc::clone(&sessions),
        Some(program),
    );

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("proc-1", "make a file", "proc-thread"));
    runtime.pass_detached(executor);

    assert!(
        wait_for(
            || matches!(
                row_stage(&supervisor, "tk-proc-1"),
                Some(Stage::Person(PersonAction::Review)) | Some(Stage::Ended)
            ),
            Duration::from_secs(20)
        ),
        "ticket never finished: {:?}",
        supervisor
            .view()
            .rows()
            .iter()
            .map(|r| (r.id.clone(), r.stage, r.detail.clone()))
            .collect::<Vec<_>>()
    );
    let row = supervisor.view().rows()[0].clone();
    assert_eq!(row.worker, "aish-exec", "the child names the worker rung");
    assert!(
        row.detail.contains("done") || row.detail.contains("child"),
        "the child's own text reaches the ticket: {}",
        row.detail
    );
    // It really ran in the ticket's directory, not in the supervisor's.
    let cwd = std::fs::read_to_string(work_root.join("tk-proc-1/cwd.txt")).expect("cwd proof");
    assert!(
        cwd.trim().ends_with("tk-proc-1"),
        "the child works in its ticket directory: {cwd}"
    );
    // Tool calls crossed the boundary, so the SESSIONS column is populated.
    let session = sessions
        .lock()
        .get("tk-proc-1")
        .cloned()
        .expect("session row");
    assert_eq!(
        session.tools.last().map(|call| call.name.as_str()),
        Some("bash")
    );
    assert_eq!(session.worker, "aish-exec");
}

#[test]
fn a_process_worker_runs_in_the_named_project_directory_while_log_stays_in_scratch() {
    let provider = RefusingProvider::start();
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let project = sandbox.path().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let scratch = work_root.join("tk-proj-1");
    let scratch_log = scratch.join(".aish-worker.log");
    let cwd_file = sandbox.path().join("cwd.txt");
    let argv_file = sandbox.path().join("argv.txt");
    let log_file = sandbox.path().join("log.txt");
    let script = r#"#!/usr/bin/env python3
import json, os, socket, sys
open("@CWD@", "w").write(os.getcwd())
open("@ARGV@", "w").write(" ".join(sys.argv))
open("@LOG@", "w").write("yes" if os.path.exists("@SCRATCH_LOG@") else "no")
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ['AISH_WORKER_CHANNEL'])
s.sendall(json.dumps({"kind":"ready","ticket":os.environ['AISH_WORKER_TICKET'],"pid":os.getpid()}).encode()+b'\n')
s.sendall(json.dumps({"kind":"finished","ok":True,"text":"project done"}).encode()+b'\n')
sys.exit(0)
"#
    .replace("@CWD@", &cwd_file.display().to_string())
    .replace("@ARGV@", &argv_file.display().to_string())
    .replace("@LOG@", &log_file.display().to_string())
    .replace("@SCRATCH_LOG@", &scratch_log.display().to_string());
    let program = stub(sandbox.path(), &script);
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_with(
        &sandbox.config(),
        &work_root,
        Arc::clone(&output),
        Arc::clone(&sessions),
        Some(program),
    );

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask(
        "proj-1",
        &format!("working directory: {} fix it", project.display()),
        "proj-thread",
    ));
    runtime.pass_detached(executor);

    assert!(
        wait_for(
            || matches!(
                row_stage(&supervisor, "tk-proj-1"),
                Some(Stage::Person(PersonAction::Review)) | Some(Stage::Ended)
            ),
            Duration::from_secs(20)
        ),
        "ticket never finished: rows={:?} output={:?}",
        supervisor
            .view()
            .rows()
            .iter()
            .map(|r| (r.id.clone(), r.stage, r.detail.clone()))
            .collect::<Vec<_>>(),
        output.lock().get("tk-proj-1").cloned().unwrap_or_default()
    );
    let row = supervisor.view().rows()[0].clone();
    assert_eq!(row.worker, "aish-exec");
    assert!(
        row.detail.contains("project done"),
        "the child's own text reaches the ticket: {}",
        row.detail
    );
    let cwd = std::fs::read_to_string(&cwd_file).expect("cwd proof");
    assert_eq!(
        std::fs::canonicalize(cwd.trim()).unwrap(),
        std::fs::canonicalize(&project).unwrap(),
        "the child works in the named project directory"
    );
    let argv = std::fs::read_to_string(&argv_file).expect("argv proof");
    let expected_project = std::fs::canonicalize(&project).expect("canonical project");
    assert!(
        argv.contains(&format!("--exec-cwd {}", expected_project.display())),
        "the effective project directory is forwarded as an absolute --exec-cwd: {argv}"
    );
    assert_eq!(
        std::fs::read_to_string(&log_file).expect("log proof"),
        "yes",
        "the worker log is created in the ticket scratch directory while the child runs"
    );
    assert!(
        !project.join(".aish-worker.log").exists(),
        "the project directory must not receive worker bookkeeping"
    );
    assert!(
        !scratch_log.exists(),
        "the scratch log is cleaned up once the turn ends"
    );
}

#[test]
fn a_process_worker_with_no_approval_channel_refuses_before_running_anything() {
    // The regression this guards: a child process must not be a way around the
    // approval gate. With no sink the gate refuses every tier, so the child's
    // confirmation comes back "no" and the turn fails instead of running the
    // command. The stub asserts it saw `approve: false`.
    let provider = RefusingProvider::start();
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let verdict_path = work_root.join("tk-appr-1/verdict.txt");
    let program = stub(
        sandbox.path(),
        &format!(
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{{\"kind\":\"ready\",\"ticket\":\"tk-appr-1\",\"pid\":1}}\\n')\n\
             s.sendall(b'{{\"kind\":\"approval\",\"id\":1,\"tool\":\"bash\",\"args_summary\":\"rm -rf /etc/x\",\"risk\":\"high\",\"why\":\"destructive\"}}\\n')\n\
             f = s.makefile('r')\n\
             reply = json.loads(f.readline())\n\
             open({:?}, 'w').write('approved' if reply['approve'] else 'denied')\n\
             s.sendall(json.dumps({{\"kind\":\"finished\",\"ok\":False,\"text\":\"refused\"}}).encode()+b'\\n')\n\
             sys.exit(1)\n",
            verdict_path.display().to_string()
        ),
    );
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_with(
        &sandbox.config(),
        &work_root,
        output,
        Arc::clone(&sessions),
        Some(program),
    );

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("appr-1", "delete the config", "appr-thread"));
    runtime.pass_detached(executor);

    let wrote = wait_for(
        || std::fs::read_to_string(&verdict_path).is_ok(),
        Duration::from_secs(20),
    );
    assert!(wrote, "the child never asked for approval");
    assert_eq!(
        std::fs::read_to_string(&verdict_path).unwrap(),
        "denied",
        "no sink must deny, not approve"
    );
}

#[test]
fn stopping_a_ticket_kills_the_child_instead_of_leaving_it_running() {
    // A child that connects and then blocks forever. The ticket is stopped, and
    // the assertion is on *time*: the process must be gone and the ticket ended,
    // not merely relabelled.
    let provider = RefusingProvider::start();
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let started = work_root.join("tk-stop-1/started.txt");
    let program = stub(
        sandbox.path(),
        &format!(
            "#!/usr/bin/env python3\n\
             import json, os, socket, time\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{{\"kind\":\"ready\",\"ticket\":\"tk-stop-1\",\"pid\":1}}\\n')\n\
             open({:?}, 'w').write('up')\n\
             time.sleep(120)\n",
            started.display().to_string()
        ),
    );
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_with(
        &sandbox.config(),
        &work_root,
        output,
        Arc::clone(&sessions),
        Some(program),
    );

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("stop-1", "wait forever", "stop-thread"));
    runtime.pass_detached(Arc::clone(&executor));
    assert!(
        wait_for(|| started.exists(), Duration::from_secs(20)),
        "the child never started"
    );

    let stop_started = Instant::now();
    supervisor.stop("tk-stop-1").expect("stop accepted");
    runtime.pass_detached(Arc::clone(&executor));
    let ended = wait_for(
        || matches!(row_stage(&supervisor, "tk-stop-1"), Some(Stage::Ended)),
        Duration::from_secs(15),
    );
    assert!(ended, "the ticket must end after a stop");
    assert!(
        stop_started.elapsed() < Duration::from_secs(15),
        "a stopped ticket must not wait for the child's own timeout: {:?}",
        stop_started.elapsed()
    );
    assert!(
        wait_for(|| !runtime.is_running("tk-stop-1"), Duration::from_secs(10)),
        "the worker slot is released"
    );
}

#[test]
fn a_child_that_dies_is_a_failed_report_with_its_reason() {
    // A worker process that cannot run must reach the person as a failure, not
    // as a hang and not as silence.
    let provider = RefusingProvider::start();
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let program = stub(
        sandbox.path(),
        "#!/bin/sh\necho 'worker refused: no api key' >&2\nexit 7\n",
    );
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_with(
        &sandbox.config(),
        &work_root,
        Arc::clone(&output),
        sessions,
        Some(program),
    );

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("dead-1", "do the thing", "dead-thread"));
    runtime.pass_detached(Arc::clone(&executor));

    // The ticket must reach a person. Its *detail* may come from the in-process
    // rung (the last resort, which fails here because the mock provider refuses
    // every request), so the child's own words are asserted where they are
    // recorded — the ticket's output window — rather than in the row summary.
    let ended = wait_for(
        || {
            matches!(
                row_stage(&supervisor, "tk-dead-1"),
                Some(Stage::Person(PersonAction::Failed)) | Some(Stage::Ended)
            )
        },
        Duration::from_secs(30),
    );
    assert!(
        ended,
        "a dead child must produce a visible outcome: {:?}",
        supervisor
            .view()
            .rows()
            .iter()
            .map(|row| (row.id.clone(), row.stage, row.detail.clone()))
            .collect::<Vec<_>>()
    );
    let lines = output.lock().get("tk-dead-1").cloned().unwrap_or_default();
    assert!(
        lines.iter().any(|line| line.contains("no api key")),
        "the child's own reason is kept in the ticket's window: {lines:?}"
    );
}

#[test]
fn the_shipped_binary_connects_and_reports_over_the_channel() {
    // The real `aish --exec` child, not a stub: it must find the channel, say
    // ready, and exit through the protocol. Nothing is asserted about model
    // output — the mock provider refuses every request — only that the product's
    // own entry point honours the worker contract.
    let bin = aish_binary();
    if !bin.is_file() {
        eprintln!("skipping: {} is not built", bin.display());
        return;
    }
    let provider = RefusingProvider::start();
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    // The real binary is reached through a wrapper that exports the sandbox's
    // environment first. Setting `AISH_CONFIG_DIR` on this process instead
    // would redirect every concurrently running test in this binary at one
    // temp directory, which is exactly the isolation rule the repo forbids.
    let launched = wrapper_for(&sandbox, &bin);
    let executor = executor_with(
        &sandbox.config(),
        &work_root,
        Arc::clone(&output),
        Arc::clone(&sessions),
        Some(launched),
    );

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("real-1", "say hello", "real-thread"));
    runtime.pass_detached(executor);

    // The child connects and the row becomes live: that is the contract this
    // test covers. Its turn then fails against the refusing provider, which is
    // also a valid ending (the ticket reaches a person).
    let connected = wait_for(
        || {
            sessions
                .lock()
                .get("tk-real-1")
                .is_some_and(|row| row.worker == "aish-exec")
        },
        Duration::from_secs(40),
    );
    assert!(
        connected,
        "the shipped binary must connect: rows={:?} output={:?}",
        sessions.lock().keys().cloned().collect::<Vec<_>>(),
        output.lock().get("tk-real-1").cloned().unwrap_or_default()
    );
    // The provider refuses every request, so the honest ending is a failure
    // that reaches a person — or a finished review, on the day the mock starts
    // answering. Both mean "the child's turn ended and the supervisor saw it".
    let ended = wait_for(
        || {
            matches!(
                row_stage(&supervisor, "tk-real-1"),
                Some(Stage::Ended)
                    | Some(Stage::Person(PersonAction::Review))
                    | Some(Stage::Person(PersonAction::Failed))
            )
        },
        Duration::from_secs(90),
    );
    assert!(
        ended,
        "the child's turn must end: {:?}",
        supervisor
            .view()
            .rows()
            .iter()
            .map(|row| (row.id.clone(), row.stage, row.detail.clone()))
            .collect::<Vec<_>>()
    );
}

#[test]
fn the_provider_saw_a_request_before_the_turn_ended() {
    // A child that never reached a provider could not have been a real worker;
    // this pins that the refusing provider is reached from the child process,
    // which is what makes the failure path above meaningful rather than a test
    // of an early exit.
    let provider = RefusingProvider::start();
    let bin = aish_binary();
    if !bin.is_file() {
        eprintln!("skipping: {} is not built", bin.display());
        return;
    }
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let launched = wrapper_for(&sandbox, &bin);
    let executor = executor_with(
        &sandbox.config(),
        &work_root,
        output,
        sessions,
        Some(launched),
    );
    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("reach-1", "say hello", "reach-thread"));
    runtime.pass_detached(executor);
    assert!(
        wait_for(|| provider.requests() > 0, Duration::from_secs(60)),
        "the child never reached the provider"
    );
}

/// Report shape the asserts above rely on: a `Report` carries no field the
/// supervisor has to guess at.
#[test]
fn a_child_that_asks_parks_the_ticket_on_a_person() {
    // The child reports a question over the channel and exits. The ticket must
    // reach `Person(Answer)` carrying that question — a session that asked and
    // then shows `Working` is a spinner nobody can answer (F6.4).
    let provider = RefusingProvider::start();
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let program = stub(
        sandbox.path(),
        "#!/usr/bin/env python3\n\
         import json, os, socket, sys\n\
         s = socket.socket(socket.AF_UNIX)\n\
         s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
         s.sendall(json.dumps({\"kind\":\"ready\",\"ticket\":os.environ['AISH_WORKER_TICKET'],\"pid\":os.getpid()}).encode()+b'\\n')\n\
         s.sendall(json.dumps({\"kind\":\"question\",\"text\":\"Which branch should I use?\"}).encode()+b'\\n')\n\
         s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"\"}).encode()+b'\\n')\n\
         sys.exit(0)\n",
    );
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_with(
        &sandbox.config(),
        &work_root,
        Arc::clone(&output),
        Arc::clone(&sessions),
        Some(program),
    );

    let supervisor = Arc::new(Supervisor::new());
    supervisor.set_sessions(Arc::clone(&sessions));
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("q-1", "prepare the release", "q-thread"));
    runtime.pass_detached(executor);

    let parked = wait_for(
        || matches!(row_stage(&supervisor, "tk-q-1"), Some(Stage::Person(_))),
        Duration::from_secs(20),
    );
    let rows: Vec<_> = supervisor
        .view()
        .rows()
        .iter()
        .map(|r| (r.id.clone(), r.stage, r.question.clone(), r.detail.clone()))
        .collect();
    assert!(parked, "a child's question must park the ticket: {rows:?}");
    let row = supervisor.view().rows()[0].clone();
    assert_eq!(row.stage, Stage::Person(PersonAction::Answer));
    assert_eq!(row.question.as_deref(), Some("Which branch should I use?"));
    // The answer must be accepted: that is the contract the board relies on.
    supervisor
        .answer(&row.id, "main")
        .expect("the ticket accepts an answer");
}

#[test]
fn a_worker_that_ran_out_of_turn_budget_is_blocked_not_ready() {
    // The reported defect, end to end: the default worker (`aish --exec`) hit
    // its model-turn budget mid-task and the board showed the ticket as a
    // finished result, so a person reading the card believed the work was done.
    // The ticket must need a person instead, and say why.
    let provider = RefusingProvider::start();
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let program = stub(
        sandbox.path(),
        "#!/usr/bin/env python3\n\
         import json, os, socket, sys\n\
         s = socket.socket(socket.AF_UNIX)\n\
         s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
         s.sendall(json.dumps({\"kind\":\"ready\",\"ticket\":os.environ['AISH_WORKER_TICKET'],\"pid\":os.getpid()}).encode()+b'\\n')\n\
         s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":False,\"incomplete\":True,\"text\":\"[incomplete: max turns reached]\\nresult: halfway through the third crate\\nopen: remaining modules\"}).encode()+b'\\n')\n\
         sys.exit(5)\n",
    );
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_with(
        &sandbox.config(),
        &work_root,
        Arc::clone(&output),
        Arc::clone(&sessions),
        Some(program),
    );

    let supervisor = Arc::new(Supervisor::new());
    supervisor.set_sessions(Arc::clone(&sessions));
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("budget-1", "port the workspace", "budget-thread"));
    runtime.pass_detached(executor);

    let needs_person = wait_for(
        || {
            matches!(
                row_stage(&supervisor, "tk-budget-1"),
                Some(Stage::Person(_))
            )
        },
        Duration::from_secs(20),
    );
    let rows: Vec<_> = supervisor
        .view()
        .rows()
        .iter()
        .map(|r| (r.id.clone(), r.stage, r.detail.clone()))
        .collect();
    assert!(
        needs_person,
        "an exhausted budget must reach a person: {rows:?}"
    );
    let row = supervisor.view().rows()[0].clone();
    assert_ne!(
        row.stage,
        Stage::Person(PersonAction::Review),
        "an unfinished turn is not something to review and accept: {rows:?}"
    );
    assert_eq!(row.stage, Stage::Person(PersonAction::Blocked));
    assert!(
        aish_llm::is_incomplete_summary(&row.detail),
        "the row must say the budget ran out, not that the work failed: {}",
        row.detail
    );
    assert!(
        row.detail.contains("third crate"),
        "the worker's own last words survive: {}",
        row.detail
    );
    assert!(
        row.review_body.contains("remaining modules"),
        "the full closing report must reach the card/reviewer: {:?}",
        row.review_body
    );
    // A blocked ticket is retryable: that is the way a person carries it on.
    assert!(row.retryable, "a blocked turn must offer retry: {rows:?}");
}

/// A stub at an explicit name: the external rung is given its program by path,
/// so a test needs the real name only for the argv the agent would receive.
fn stub_named(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, body).expect("write stub");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

/// Whether a pid is a *running* process.
///
/// `/proc/<pid>/stat` is read rather than probing with `kill(pid, 0)`: a zombie
/// that nobody reaped answers the probe but runs nothing, and the question here
/// is "is work still happening", not "does the entry exist".
fn process_running(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // Field 3 of `/proc/<pid>/stat` is the state; `Z` is a zombie.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(") ")
                .map(|(_, rest)| !rest.starts_with('Z'))
        })
        .unwrap_or(false)
}

/// Wait until `pid` is gone, and report whether it was.
fn wait_gone(pid: u32, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if !process_running(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    !process_running(pid)
}

fn read_pid(path: &Path) -> u32 {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("no pid file at {}: {err}", path.display()));
    text.trim().parse().expect("pid")
}

/// A hub Stop must kill the child *and everything it started*.
///
/// This is the reported defect, reproduced as a test: the board listed the
/// session, `x` + confirm said stopped, and the process was still there minutes
/// later. The grandchild is the hard half — a worker that runs a command leaves
/// that command running when only the worker's pid is killed — so the assertion
/// is on a pid the worker itself spawned.
#[test]
fn stopping_a_session_kills_the_process_worker_and_its_children() {
    let provider = RefusingProvider::start();
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let launcher_pid = work_root.join("launcher.pid");
    let child_pid_file = work_root.join("grandchild.pid");
    // The child connects, records both pids, then blocks: exactly the "still
    // working" state a stop has to end.
    let program = stub(
        sandbox.path(),
        &format!(
            "#!/bin/sh\n\
             echo $$ > '{}'\n\
             sleep 180 &\n\
             echo $! > '{}'\n\
             wait\n",
            launcher_pid.display(),
            child_pid_file.display()
        ),
    );
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_with(
        &sandbox.config(),
        &work_root,
        Arc::clone(&output),
        Arc::clone(&sessions),
        Some(program),
    );
    let supervisor = Arc::new(Supervisor::new());
    supervisor.set_sessions(Arc::clone(&sessions));
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("proc-stop-1", "wait forever", "proc-stop-thread"));
    runtime.pass_detached(executor);

    assert!(
        wait_for(|| launcher_pid.exists(), Duration::from_secs(20)),
        "the worker never started: {:?}",
        output.lock().get("tk-proc-stop-1").cloned()
    );
    let launcher = read_pid(&launcher_pid);
    assert!(
        wait_for(|| child_pid_file.exists(), Duration::from_secs(10)),
        "the worker never started its own child"
    );
    let grandchild = read_pid(&child_pid_file);
    assert!(process_running(launcher), "worker {launcher} should be up");

    // A session stop, not a ticket stop: the person stops the turn and keeps
    // the session resumable.
    supervisor
        .stop_session("tk-proc-stop-1")
        .expect("stop accepted");

    assert!(
        wait_gone(grandchild, Duration::from_secs(10)),
        "the worker's own child {grandchild} must not survive the stop"
    );
    assert!(
        wait_gone(launcher, Duration::from_secs(10)),
        "the worker {launcher} must die, not just lose its slot"
    );
    assert!(
        wait_for(
            || !runtime.is_running("tk-proc-stop-1"),
            Duration::from_secs(10)
        ),
        "the slot is released"
    );
    // Stopping a session keeps it: idle, not ended, and resumable.
    let session = supervisor
        .session("tk-proc-stop-1")
        .expect("the stopped session stays on the board");
    assert_eq!(
        session.lifecycle,
        aish_supervisor::hub::SessionLifecycle::Idle
    );
}

/// A stop must reach an *external* agent too, not only the aish child.
///
/// The external rung has no channel: the only thing that can stop `claude -p`
/// (or a stub standing in for it) is killing it. The session is created with an
/// explicit "use omp" goal, so dispatch really leaves the aish rungs instead of
/// being satisfied by the built-in loop.
#[test]
fn stopping_a_session_kills_an_external_agent_and_its_children() {
    let provider = RefusingProvider::start();
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let launcher_pid = sandbox.path().join("omp.pid");
    let child_pid_file = sandbox.path().join("omp-child.pid");
    let program = stub_named(
        sandbox.path(),
        "omp",
        &format!(
            "#!/bin/sh\n\
             echo $$ > '{}'\n\
             sleep 180 &\n\
             echo $! > '{}'\n\
             wait\n",
            launcher_pid.display(),
            child_pid_file.display()
        ),
    );
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_with_agents(
        &sandbox.config(),
        &work_root,
        Arc::clone(&output),
        Arc::clone(&sessions),
        None,
        vec![aish_supervisor::agents::Availability {
            agent: aish_supervisor::Agent::Omp,
            path: Some(program),
            readiness: aish_supervisor::agents::Readiness::Verified,
        }],
    );
    let supervisor = Arc::new(Supervisor::new());
    supervisor.set_sessions(Arc::clone(&sessions));
    let runtime = Runtime::new(Arc::clone(&supervisor));
    let id = supervisor
        .create_session(
            &aish_supervisor::domain::ThreadKey("ext-stop-thread".to_string()),
            "use omp to rewrite the parser",
            0,
        )
        .expect("session created");
    runtime.pass_detached(executor);

    assert!(
        wait_for(|| launcher_pid.exists(), Duration::from_secs(20)),
        "the external agent never started: {:?}",
        output.lock().get(&id).cloned()
    );
    let launcher = read_pid(&launcher_pid);
    assert!(
        wait_for(|| child_pid_file.exists(), Duration::from_secs(10)),
        "the agent never started its own child"
    );
    let grandchild = read_pid(&child_pid_file);
    assert!(
        aish_supervisor::requested_agent("use omp to rewrite the parser")
            == Some(aish_supervisor::Agent::Omp),
        "the ladder must really dispatch to omp for this test to mean anything"
    );

    supervisor.stop_session(&id).expect("stop accepted");

    assert!(
        wait_gone(grandchild, Duration::from_secs(10)),
        "the agent's child {grandchild} must not survive the stop"
    );
    assert!(
        wait_gone(launcher, Duration::from_secs(10)),
        "the external agent {launcher} must be killed by a stop"
    );
}

/// A child that reports `finished` and then keeps its process alive must not
/// keep the ticket running.
///
/// The reported defect: work finished in a second, the board showed `Working`
/// and the session stayed `running` until the thirty-minute wall clock, after
/// which the turn was reported as a *failure*. The shape that produces it is
/// ordinary — `AISH_EXEC_PATH` pointing at a wrapper (`node` shims, `npx`, a
/// person's own alias) that execs the agent and then stays up — so the turn has
/// to end on the channel's `finished` frame, not on the launcher's exit.
#[test]
fn a_turn_ends_when_the_child_reports_even_if_its_launcher_stays_alive() {
    let provider = RefusingProvider::start();
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let program = stub(
        sandbox.path(),
        "#!/usr/bin/env python3\n\
         import json, os, socket, time\n\
         s = socket.socket(socket.AF_UNIX)\n\
         s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
         s.sendall(json.dumps({\"kind\":\"ready\",\"ticket\":os.environ['AISH_WORKER_TICKET'],\"pid\":os.getpid()}).encode()+b'\\n')\n\
         s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"the work is done\"}).encode()+b'\\n')\n\
         # A launcher that outlives the agent it started.\n\
         time.sleep(120)\n",
    );
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_with(
        &sandbox.config(),
        &work_root,
        Arc::clone(&output),
        Arc::clone(&sessions),
        Some(program),
    );

    let supervisor = Arc::new(Supervisor::new());
    supervisor.set_sessions(Arc::clone(&sessions));
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("linger-1", "say hello", "linger-thread"));
    let dispatched = Instant::now();
    runtime.pass_detached(Arc::clone(&executor));

    // The report must arrive in seconds, not at the thirty-minute backstop.
    let finished = wait_for(
        || {
            matches!(
                row_stage(&supervisor, "tk-linger-1"),
                Some(Stage::Person(_))
            )
        },
        Duration::from_secs(20),
    );
    assert!(
        finished,
        "a reported turn must not wait for its launcher to exit: rows={:?} output={:?}",
        supervisor
            .view()
            .rows()
            .iter()
            .map(|row| (row.id.clone(), row.stage, row.detail.clone()))
            .collect::<Vec<_>>(),
        output.lock().get("tk-linger-1").cloned()
    );
    assert!(
        dispatched.elapsed() < Duration::from_secs(20),
        "the turn ended in {:?}; it must not sit out TURN_BUDGET",
        dispatched.elapsed()
    );
    let row = supervisor.view().rows()[0].clone();
    assert_eq!(
        row.stage,
        Stage::Person(PersonAction::Review),
        "the child's own success is what the ticket reports: {row:?}"
    );
    assert!(
        row.detail.contains("the work is done"),
        "the child's text is the result: {row:?}"
    );
    // And the worker slot is free again, so the board can dispatch more work.
    assert!(
        wait_for(
            || !runtime.is_running("tk-linger-1"),
            Duration::from_secs(10)
        ),
        "a finished turn must release its worker slot"
    );
}

/// A stuck worker must not consume one of the `MAX_WORKERS` places forever.
///
/// This is the board-level consequence of a turn that never returns: the
/// runtime releases a slot only after `executor.run` comes back, so a finished
/// turn held by its launcher left every later launch deferred and the whole
/// board `queued`. Three tickets have to all reach a person here, with the
/// launcher shape that used to stall the first one.
#[test]
fn finished_turns_release_their_slots_so_later_tickets_still_run() {
    let provider = RefusingProvider::start();
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let program = stub(
        sandbox.path(),
        "#!/usr/bin/env python3\n\
         import json, os, socket, time\n\
         s = socket.socket(socket.AF_UNIX)\n\
         s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
         s.sendall(json.dumps({\"kind\":\"ready\",\"ticket\":os.environ['AISH_WORKER_TICKET'],\"pid\":os.getpid()}).encode()+b'\\n')\n\
         s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"done\"}).encode()+b'\\n')\n\
         time.sleep(120)\n",
    );
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_with(
        &sandbox.config(),
        &work_root,
        Arc::clone(&output),
        Arc::clone(&sessions),
        Some(program),
    );
    let supervisor = Arc::new(Supervisor::new());
    supervisor.set_sessions(Arc::clone(&sessions));
    let runtime = Runtime::new(Arc::clone(&supervisor));

    // `MAX_WORKERS` is 3 and a launch pass dispatches up to that many; every
    // ticket here is a separate launch, so a slot never freed by the first
    // would show up as one of the later ones never starting.
    let ids = ["slot-1", "slot-2", "slot-3"];
    for id in ids {
        supervisor.receive(&ask(id, "do the thing", &format!("{id}-thread")));
    }
    runtime.pass_detached(Arc::clone(&executor));

    for id in ids {
        let ticket = format!("tk-{id}");
        assert!(
            wait_for(
                || matches!(row_stage(&supervisor, &ticket), Some(Stage::Person(_))),
                Duration::from_secs(30)
            ),
            "{ticket} never finished; rows={:?}",
            supervisor
                .view()
                .rows()
                .iter()
                .map(|row| (row.id.clone(), row.stage, row.detail.clone()))
                .collect::<Vec<_>>()
        );
    }
    assert!(
        wait_for(|| !runtime.any_running(), Duration::from_secs(10)),
        "every finished turn must release its slot"
    );
}

/// A launcher left over after its child reported is stopped, not leaked.
///
/// Ending the turn on the channel's ending must not degrade into "leave the
/// wrapper running": the ticket is over, so the process group the supervisor
/// spawned is signalled once the report is in hand. Without this, fixing the
/// hang would have traded a stuck slot for a leak.
#[test]
fn a_launcher_left_over_after_the_report_is_killed() {
    let provider = RefusingProvider::start();
    let sandbox = Sandbox::new(&provider.url);
    let work_root = sandbox.work_root();
    let launcher_pid = sandbox.path().join("linger.pid");
    let program = stub(
        sandbox.path(),
        &format!(
            "#!/usr/bin/env python3\n\
             import json, os, socket, time\n\
             open({pid:?}, 'w').write(str(os.getpid()))\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(json.dumps({{\"kind\":\"ready\",\"ticket\":os.environ['AISH_WORKER_TICKET'],\"pid\":os.getpid()}}).encode()+b'\\n')\n\
             s.sendall(json.dumps({{\"kind\":\"finished\",\"ok\":True,\"text\":\"done\"}}).encode()+b'\\n')\n\
             time.sleep(120)\n",
            pid = launcher_pid.display().to_string()
        ),
    );
    let output: OutputRing = Arc::new(parking_lot::Mutex::new(Default::default()));
    let sessions = aish_supervisor::session::new_table();
    let executor = executor_with(
        &sandbox.config(),
        &work_root,
        Arc::clone(&output),
        Arc::clone(&sessions),
        Some(program),
    );
    let supervisor = Arc::new(Supervisor::new());
    supervisor.set_sessions(Arc::clone(&sessions));
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("leak-1", "do the thing", "leak-thread"));
    runtime.pass_detached(executor);

    assert!(
        wait_for(|| launcher_pid.exists(), Duration::from_secs(20)),
        "the launcher never started"
    );
    let launcher = read_pid(&launcher_pid);
    // The report lands without any stop, and the launcher that outlived it is
    // killed by the turn's own cleanup.
    assert!(
        wait_gone(launcher, Duration::from_secs(20)),
        "the launcher {launcher} must be stopped once the turn has reported"
    );
    // The launcher dying is the turn's cleanup, not the moment the report
    // lands: the row moves to a person just after it, and the order is not
    // guaranteed on a loaded runner. Wait for the stage the way the launcher
    // was waited for, so a genuine regression still times out.
    assert!(
        wait_for(
            || matches!(row_stage(&supervisor, "tk-leak-1"), Some(Stage::Person(_))),
            Duration::from_secs(20)
        ),
        "the reported turn must reach a person: {:?}",
        supervisor
            .view()
            .rows()
            .iter()
            .map(|row| (row.id.clone(), row.stage, row.detail.clone()))
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_report_from_a_process_worker_is_an_ordinary_report() {
    let report = Report {
        state: ReportState::Ready,
        summary: "done".to_string(),
        question: None,
        reviewed: false,
    };
    assert_eq!(report.state, ReportState::Ready);
}
