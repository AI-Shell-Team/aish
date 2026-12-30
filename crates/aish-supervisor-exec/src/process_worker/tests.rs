use super::*;
use aish_config::ConfigModel;
use aish_llm::Tool;
use aish_supervisor::decision::{ApprovalOutcome, ApprovalRequest, RiskTier};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::WorkerOutput;

fn stub_program(dir: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("aish-stub");
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// A table plus an open turn for `ticket`, the pair every session write in
/// a turn needs.
fn turn_for(
    table: &aish_supervisor::session::SessionTable,
    ticket: &str,
) -> aish_supervisor::session::TurnToken {
    let generations = aish_supervisor::session::new_generations();
    aish_supervisor::session::turn(&generations, table, ticket)
}

fn gate_for(turn: aish_supervisor::session::TurnToken) -> Arc<crate::ApprovalGate> {
    Arc::new(crate::ApprovalGate::new(
        turn,
        None,
        aish_supervisor::decision::AutonomyMode::Ask,
        None,
        None,
    ))
}

fn wait_for_exit(worker: &ExecWorker, budget: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if let Some(child) = worker.child.lock().as_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                return Some(status);
            }
        } else {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

/// Wait for a file the child writes, so a test can observe that it got far
/// enough to act on what it was sent.
fn wait_for_file(path: impl AsRef<Path>, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if path.as_ref().exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// A temp config tree with the environment pointed at it.
///
/// `worker_tool_slots` reads the security policy and opens `MEMORY.md` at
/// paths resolved from the environment, so a test that ran against the
/// developer's real profile would seed it. The guard restores the previous
/// values on drop; the lock is process-global because the environment is.
struct ConfigSandbox {
    root: tempfile::TempDir,
    previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl ConfigSandbox {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let config_dir = root.path().join("config/aish");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        let previous = ["AISH_CONFIG_DIR", "XDG_CONFIG_HOME", "HOME"]
            .into_iter()
            .map(|key| (key, std::env::var_os(key)))
            .collect();
        std::env::set_var("AISH_CONFIG_DIR", &config_dir);
        std::env::set_var("XDG_CONFIG_HOME", root.path().join("config"));
        std::env::set_var("HOME", root.path());
        Self { root, previous }
    }

    fn config_dir(&self) -> PathBuf {
        self.root.path().join("config/aish")
    }
}

impl Drop for ConfigSandbox {
    fn drop(&mut self) {
        for (key, value) in self.previous.drain(..) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// Serializes tests that mutate the process-global environment.
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Restores one environment variable when the test ends.
struct EnvVarGuard {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, previous }
    }

    fn remove(key: &'static str) -> Self {
        let previous = std::env::var_os(key);
        std::env::remove_var(key);
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

#[test]
fn worker_user_message_separates_environment_and_task() {
    let message = crate::worker_user_message("do it", Some(std::path::Path::new("/tmp/work")));
    let parts = match message.content.as_ref().expect("content") {
        aish_llm::MessageContent::Blocks(parts) => parts,
        other => panic!("expected parts, got {other:?}"),
    };
    assert_eq!(parts.len(), 2, "environment and task are distinct parts");
    let environment = match &parts[0] {
        aish_llm::ContentBlock::Text { text } => text,
        other => panic!("expected text environment, got {other:?}"),
    };
    let task = match &parts[1] {
        aish_llm::ContentBlock::Text { text } => text,
        other => panic!("expected text task, got {other:?}"),
    };
    assert!(environment.contains("/tmp/work"), "{environment}");
    assert!(task.contains("do it"), "{task}");

    let message = crate::worker_user_message("do it", None);
    let parts = match message.content.as_ref().expect("content") {
        aish_llm::MessageContent::Blocks(parts) => parts,
        other => panic!("expected parts, got {other:?}"),
    };
    assert_eq!(parts.len(), 1, "no directory means no environment part");
}

/// A `--exec` child is a supervisor worker with no terminal: it must get the
/// memory tool (records and recalls through the same `MEMORY.md` the shell
/// uses) and must not get the terminal question box.
#[test]
fn exec_worker_slots_wire_memory_and_skip_the_terminal_question_box() {
    let _guard = env_lock();
    let sandbox = ConfigSandbox::new();
    let config = aish_config::ConfigModel::default();
    let slots = worker_tool_slots();
    let tools =
        aish_tools::build::build_tools(&config, &slots, aish_tools::build::ToolProfile::Worker);
    let names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();
    assert!(
        names.contains(&"memory"),
        "an exec worker must be able to record and recall memory: {names:?}"
    );
    assert!(
        !names.contains(&"ask_user"),
        "a worker has no terminal: {names:?}"
    );
    // Opening the manager creates the file with just a header. Its presence
    // under the sandbox proves the path came from `AISH_CONFIG_DIR` and
    // that the wiring did open a store rather than silently degrade.
    assert!(
        sandbox.config_dir().join("MEMORY.md").is_file(),
        "memory must resolve inside the configured directory"
    );
}

/// The wiring is not just a name: a stored fact round-trips through the
/// same store the shell writes, which is what makes a worker's memory
/// durable across tickets.
#[test]
fn exec_worker_memory_round_trips_through_the_shared_store() {
    let _guard = env_lock();
    let _sandbox = ConfigSandbox::new();
    let slots = worker_tool_slots();
    let wiring = slots.memory.expect("memory slot is wired");
    let tool = aish_tools::MemoryTool::wire(wiring);
    let stored = tool.execute(serde_json::json!({
        "action": "store",
        "content": "deploys go through the staging pipeline",
    }));
    assert!(stored.ok, "{}", stored.output);

    let found = tool.execute(serde_json::json!({
        "action": "search",
        "query": "staging",
    }));
    assert!(found.ok);
    assert!(
        found
            .output
            .contains("deploys go through the staging pipeline"),
        "{}",
        found.output
    );
}

#[test]
fn the_child_receives_its_ticket_and_a_live_channel() {
    // A stub worker proves the contract the real binary is written against:
    // the channel path and the ticket are in the environment, its working
    // directory is the ticket's, and the ticket is *not* on argv (an extra
    // flag is one more thing a repackaged binary can reject with a clap
    // error, and the environment already carries it).
    let tmp = tempfile::tempdir().unwrap();
    let program = stub_program(
        tmp.path(),
        // Absolute paths: the stub is shell, so a relative redirect would
        // depend on the child's working directory being the temp dir.
        &format!(
            "#!/bin/sh\n\
                 printf '%s' \"$AISH_WORKER_CHANNEL\" > '{}/channel.txt'\n\
                 printf '%s' \"$AISH_WORKER_TICKET\" > '{}/ticket.txt'\n\
                 printf '%s' \"$*\" > '{}/argv.txt'\n\
                 pwd -P > '{}/cwd.txt'\n\
                 exit 0\n",
            tmp.path().display(),
            tmp.path().display(),
            tmp.path().display(),
            tmp.path().display()
        ),
    );
    let (worker, channel) = spawn_exec_worker(
        &program,
        "tk-1",
        "do it",
        tmp.path(),
        None,
        crate::WORKER_MAX_TURNS,
        false,
    )
    .unwrap();
    assert!(
        wait_for_exit(&worker, Duration::from_secs(10)).is_some(),
        "the stub exits"
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("channel.txt")).unwrap(),
        channel.path().display().to_string()
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("ticket.txt")).unwrap(),
        "tk-1"
    );
    let cwd = std::fs::read_to_string(tmp.path().join("cwd.txt")).unwrap();
    assert_eq!(
        std::fs::canonicalize(cwd.trim()).unwrap(),
        std::fs::canonicalize(tmp.path()).unwrap(),
        "without a named workdir the child runs in its scratch directory"
    );
    let argv = std::fs::read_to_string(tmp.path().join("argv.txt")).unwrap();
    assert!(argv.contains("--exec"), "{argv}");
    let expected_cwd = std::fs::canonicalize(tmp.path()).unwrap();
    assert!(
        argv.contains(&format!("--exec-cwd {}", expected_cwd.display())),
        "the fallback cwd is forwarded as an absolute --exec-cwd: {argv}"
    );
    // The turn budget is forwarded: the child is a separate process, so
    // `supervisor.max_turns` only reaches it as argv.
    assert!(
        argv.contains(&format!("--exec-turns {}", crate::WORKER_MAX_TURNS)),
        "the budget must ride on argv: {argv}"
    );
    assert!(
        !argv.contains(TICKET_FLAG),
        "the ticket must not ride on argv: {argv}"
    );
    assert!(
        !argv.contains("tk-1"),
        "the ticket must not ride on argv: {argv}"
    );
    channel.close();
}

#[test]
fn a_named_workdir_is_the_childs_cwd_while_the_log_stays_in_scratch() {
    let tmp = tempfile::tempdir().unwrap();
    let scratch = tmp.path().join("scratch");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let cwd_file = tmp.path().join("cwd.txt");
    let argv_file = tmp.path().join("argv.txt");
    let program = stub_program(
        tmp.path(),
        &format!(
            "#!/bin/sh\n\
                 pwd -P > '{}'\n\
                 printf '%s' \"$*\" > '{}'\n\
                 exit 0\n",
            cwd_file.display(),
            argv_file.display()
        ),
    );
    let (worker, channel) = spawn_exec_worker(
        &program,
        "tk-1",
        "do it",
        &scratch,
        Some(&project),
        crate::WORKER_MAX_TURNS,
        false,
    )
    .unwrap();
    assert!(
        wait_for_exit(&worker, Duration::from_secs(10)).is_some(),
        "the stub exits"
    );
    let cwd = std::fs::read_to_string(&cwd_file).unwrap();
    assert_eq!(
        std::fs::canonicalize(cwd.trim()).unwrap(),
        std::fs::canonicalize(&project).unwrap(),
        "the child runs in the named project directory"
    );
    let argv = std::fs::read_to_string(&argv_file).unwrap();
    let expected_project = std::fs::canonicalize(&project).unwrap();
    assert!(
        argv.contains(&format!("--exec-cwd {}", expected_project.display())),
        "the effective project directory is forwarded as an absolute --exec-cwd: {argv}"
    );
    assert!(
        scratch.join(".aish-worker.log").exists(),
        "the worker log stays in the ticket scratch directory"
    );
    assert!(
        !project.join(".aish-worker.log").exists(),
        "the project directory must not receive worker bookkeeping"
    );
    channel.close();
}

#[test]
fn a_process_turn_reports_the_childs_text_and_strips_its_log() {
    let tmp = tempfile::tempdir().unwrap();
    // A worker that speaks the protocol: it connects, says finished, exits.
    let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(b'{\"kind\":\"tool_start\",\"name\":\"bash\",\"target\":\"ls\",\"at\":1}\\n')\n\
             s.sendall(b'{\"kind\":\"tool_end\",\"name\":\"bash\",\"ok\":true}\\n')\n\
             s.sendall(b'{\"kind\":\"context\",\"percent\":12}\\n')\n\
             s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"all done\"}).encode()+b'\\n')\n\
             sys.exit(0)\n",
        );
    let sessions = aish_supervisor::session::new_table();
    let token = turn_for(&sessions, "tk-1");
    let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    let outcome = run_process_turn(ProcessTurn {
        program: &program,
        ticket: "tk-1",
        prompt: "do it",
        dir: tmp.path(),
        work_dir: None,
        max_turns: crate::WORKER_MAX_TURNS,
        gate: gate_for(token.clone()),
        token,
        output: Arc::clone(&output),
        blocks: None,
        cancel: &aish_supervisor::runtime::CancelToken::new(),
        on_spawn: None,
        converse: false,
    })
    .expect("turn runs");
    assert_eq!(outcome.failure, None);
    assert_eq!(outcome.text, "all done");
    assert!(!tmp.path().join(".aish-worker.log").exists());
    let row = sessions.lock().get("tk-1").cloned().expect("row");
    assert_eq!(row.ctx_percent, 12);
    assert_eq!(row.tools.last().map(|t| t.name.as_str()), Some("bash"));
    assert_eq!(row.tools.last().and_then(|t| t.ok), Some(true));
    assert!(output.lock().get("tk-1").is_some());
}

#[test]
fn a_process_turn_runs_in_the_named_workdir_and_cleans_the_scratch_log() {
    let tmp = tempfile::tempdir().unwrap();
    let scratch = tmp.path().join("scratch");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let cwd_file = tmp.path().join("cwd.txt");
    let log_file = tmp.path().join("log.txt");
    let scratch_log = scratch.join(".aish-worker.log");
    let program = stub_program(
            tmp.path(),
            &format!(
                "#!/usr/bin/env python3\n\
                 import json, os, socket, sys\n\
                 open({cwd:?}, 'w').write(os.getcwd())\n\
                 open({log:?}, 'w').write('yes' if os.path.exists({scratch_log:?}) else 'no')\n\
                 s = socket.socket(socket.AF_UNIX)\n\
                 s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
                 s.sendall(b'{{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}}\\n')\n\
                 s.sendall(json.dumps({{\"kind\":\"finished\",\"ok\":True,\"text\":\"project done\"}}).encode()+b'\\n')\n\
                 sys.exit(0)\n",
                cwd = cwd_file.display().to_string(),
                log = log_file.display().to_string(),
                scratch_log = scratch_log.display().to_string(),
            ),
        );
    let sessions = aish_supervisor::session::new_table();
    let token = turn_for(&sessions, "tk-1");
    let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    let outcome = run_process_turn(ProcessTurn {
        program: &program,
        ticket: "tk-1",
        prompt: "do it",
        dir: &scratch,
        work_dir: Some(&project),
        max_turns: crate::WORKER_MAX_TURNS,
        gate: gate_for(token.clone()),
        token,
        output: Arc::clone(&output),
        blocks: None,
        cancel: &aish_supervisor::runtime::CancelToken::new(),
        on_spawn: None,
        converse: false,
    })
    .expect("turn runs");
    assert_eq!(outcome.text, "project done");
    let cwd = std::fs::read_to_string(&cwd_file).unwrap();
    assert_eq!(
        std::fs::canonicalize(cwd.trim()).unwrap(),
        std::fs::canonicalize(&project).unwrap(),
        "the child runs in the named project directory"
    );
    assert_eq!(
        std::fs::read_to_string(&log_file).unwrap(),
        "yes",
        "the worker log is created in the ticket scratch directory while the child runs"
    );
    assert!(
        !scratch_log.exists(),
        "the scratch log is cleaned up once the turn ends"
    );
    assert!(
        !project.join(".aish-worker.log").exists(),
        "the project directory must not receive worker bookkeeping"
    );
}

/// A conversing child answers, waits, and answers again in the same session.
///
/// The stub speaks the protocol the way a real child does: report a turn,
/// read a `prompt` command off the socket, report the next turn. That second
/// report is the point — a one-shot child would have exited after the first,
/// and the hub's dialog would be a transcript.
///
/// The follow-up goes through the handle the outcome hands back, which is
/// the path the panel uses: the caller owns the conversation, not this
/// function.
#[test]
fn a_conversing_child_answers_a_follow_up_in_the_same_session() {
    let tmp = tempfile::tempdir().unwrap();
    let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             f = s.makefile('rwb')\n\
             f.write(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             f.write(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"first\"}).encode()+b'\\n')\n\
             f.flush()\n\
             # Wait for the person's follow-up, then answer it.\n\
             cmd = json.loads(f.readline())\n\
             assert cmd['kind'] == 'prompt', cmd\n\
             open(os.path.join(os.getcwd(), 'saw.txt'), 'w').write(cmd['text'])\n\
             f.write(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"second\"}).encode()+b'\\n')\n\
             f.flush()\n\
             sys.exit(0)\n",
        );
    let sessions = aish_supervisor::session::new_table();
    let token = turn_for(&sessions, "tk-1");
    let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    let outcome = run_process_turn(ProcessTurn {
        program: &program,
        ticket: "tk-1",
        prompt: "do it",
        dir: tmp.path(),
        work_dir: None,
        max_turns: crate::WORKER_MAX_TURNS,
        gate: gate_for(token.clone()),
        token,
        output: Arc::clone(&output),
        blocks: None,
        cancel: &aish_supervisor::runtime::CancelToken::new(),
        on_spawn: None,
        converse: true,
    })
    .expect("turn runs");
    assert_eq!(outcome.text, "first", "the first turn's answer");
    let conversation = outcome
        .conversation
        .expect("a conversing child hands its handle back");

    // The first turn is reported; now say something more.
    assert!(
        conversation.prompt("and now this"),
        "the follow-up reached the child"
    );
    // The child answers the follow-up in the same session.
    assert!(
        wait_for_file(tmp.path().join("saw.txt"), Duration::from_secs(10)),
        "the child read the follow-up"
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("saw.txt")).unwrap(),
        "and now this",
        "the child read the follow-up verbatim"
    );
    conversation.cancel();
}

/// A one-shot child does not wait: the default is still one turn and exit.
#[test]
fn a_one_shot_child_exits_without_waiting_for_a_follow_up() {
    let tmp = tempfile::tempdir().unwrap();
    // The stub would block forever on a `prompt` read; a one-shot child must
    // exit before it ever gets there, so this test finishing is the proof.
    let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             f = s.makefile('rwb')\n\
             f.write(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             f.write(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"done\"}).encode()+b'\\n')\n\
             f.flush()\n\
             f.readline()\n\
             sys.exit(0)\n",
        );
    let sessions = aish_supervisor::session::new_table();
    let token = turn_for(&sessions, "tk-1");
    let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    let outcome = run_process_turn(ProcessTurn {
        program: &program,
        ticket: "tk-1",
        prompt: "do it",
        dir: tmp.path(),
        work_dir: None,
        max_turns: crate::WORKER_MAX_TURNS,
        gate: gate_for(token.clone()),
        token,
        output: Arc::clone(&output),
        blocks: None,
        cancel: &aish_supervisor::runtime::CancelToken::new(),
        on_spawn: None,
        converse: false,
    })
    .expect("turn runs");
    assert_eq!(outcome.text, "done");
}

#[test]
fn a_childs_block_and_delta_lines_land_in_the_shared_ring() {
    // The host half of the block channel: what the child sends as `block`
    // and `delta` must end up in the ticket's transcript, with the delta's
    // `replace` extending the last block instead of appending.
    let tmp = tempfile::tempdir().unwrap();
    let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(b'{\"kind\":\"delta\",\"block_kind\":{\"kind\":\"thinking\"},\"replace\":false,\"text\":\"hmm\"}\\n')\n\
             s.sendall(b'{\"kind\":\"delta\",\"block_kind\":{\"kind\":\"thinking\"},\"replace\":true,\"text\":\"hmm, more\"}\\n')\n\
             s.sendall(b'{\"kind\":\"block\",\"block\":{\"kind\":\"tool_call\",\"tool\":\"bash\",\"text\":\"ls -la\"}}\\n')\n\
             s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":True,\"text\":\"all done\"}).encode()+b'\\n')\n\
             sys.exit(0)\n",
        );
    let sessions = aish_supervisor::session::new_table();
    let token = turn_for(&sessions, "tk-1");
    let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    let blocks: aish_core::WorkerBlocks = Arc::new(parking_lot::Mutex::new(Default::default()));
    let outcome = run_process_turn(ProcessTurn {
        program: &program,
        ticket: "tk-1",
        prompt: "do it",
        dir: tmp.path(),
        work_dir: None,
        max_turns: crate::WORKER_MAX_TURNS,
        gate: gate_for(token.clone()),
        token,
        output: Arc::clone(&output),
        blocks: Some(Arc::clone(&blocks)),
        cancel: &aish_supervisor::runtime::CancelToken::new(),
        on_spawn: None,
        converse: false,
    })
    .expect("turn runs");
    assert_eq!(outcome.text, "all done");
    let guard = blocks.lock();
    let ring = guard.get("tk-1").expect("the ticket has a transcript");
    assert_eq!(ring.len(), 2, "{ring:?}");
    assert_eq!(ring[0].kind, aish_core::BlockKind::Thinking);
    assert_eq!(ring[0].text, "hmm, more", "replace extends in place");
    assert_eq!(ring[1].kind, aish_core::BlockKind::ToolCall);
    assert_eq!(ring[1].tool, "bash");
    assert_eq!(ring[1].text, "ls -la");
}

#[test]
fn a_child_that_exhausted_its_turn_budget_reports_incomplete_not_done() {
    // The reported defect: a worker that ran out of model turns printed its
    // last progress line and was recorded as a finished answer, so a
    // half-done ticket reached the board marked `ready`. The host must see
    // the ending as unfinished, with the child's own words as the reason.
    let tmp = tempfile::tempdir().unwrap();
    let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":False,\"incomplete\":True,\"text\":\"[incomplete: max turns reached]\\nresult: crate 3 ported\\nopen: docs update\"}).encode()+b'\\n')\n\
             sys.exit(5)\n",
        );
    let sessions = aish_supervisor::session::new_table();
    let token = turn_for(&sessions, "tk-1");
    let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    let outcome = run_process_turn(ProcessTurn {
        program: &program,
        ticket: "tk-1",
        prompt: "do it",
        dir: tmp.path(),
        work_dir: None,
        max_turns: crate::WORKER_MAX_TURNS,
        gate: gate_for(token.clone()),
        token,
        output: Arc::clone(&output),
        blocks: None,
        cancel: &aish_supervisor::runtime::CancelToken::new(),
        on_spawn: None,
        converse: false,
    })
    .expect("turn runs");
    assert_eq!(
        outcome.failure, None,
        "an exhausted budget is not a failure"
    );
    assert!(
        outcome.text.contains("crate 3 ported") && outcome.text.contains("docs update"),
        "the full closing report must survive for the result card: {outcome:?}"
    );
    let reason = outcome.incomplete.expect("reported as incomplete");
    assert!(aish_llm::is_incomplete_summary(&reason), "{reason}");
    assert!(reason.contains("crate 3"), "{reason}");
    assert!(
        !reason.contains('\n'),
        "the board summary is one line: {reason}"
    );
    // The window still shows what the worker said, for the person reading it.
    let window = output.lock();
    let lines = window.get("tk-1").cloned().unwrap_or_default();
    assert!(
        lines.iter().any(|line| line.contains("crate 3")),
        "{lines:?}"
    );
}

#[test]
fn a_finished_line_without_the_flag_is_still_a_result() {
    // Older children do not send `incomplete`; the field defaults to false,
    // so a repackaged or downgraded binary keeps working.
    let tmp = tempfile::tempdir().unwrap();
    let program = stub_program(
        tmp.path(),
        "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(b'{\"kind\":\"finished\",\"ok\":true,\"text\":\"legacy answer\"}\\n')\n\
             sys.exit(0)\n",
    );
    let sessions = aish_supervisor::session::new_table();
    let token = turn_for(&sessions, "tk-1");
    let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    let outcome = run_process_turn(ProcessTurn {
        program: &program,
        ticket: "tk-1",
        prompt: "do it",
        dir: tmp.path(),
        work_dir: None,
        max_turns: crate::WORKER_MAX_TURNS,
        gate: gate_for(token.clone()),
        token,
        output,
        blocks: None,
        cancel: &aish_supervisor::runtime::CancelToken::new(),
        on_spawn: None,
        converse: false,
    })
    .expect("turn runs");
    assert_eq!(outcome.text, "legacy answer");
    assert!(outcome.incomplete.is_none(), "{outcome:?}");
}

#[test]
fn an_approval_request_from_the_child_is_answered_by_the_host_policy() {
    // The child asks over the channel; with no sink and autonomy `ask`, the
    // gate refuses. This is the path that keeps a daemon worker from
    // running HIGH commands with nobody at the keyboard.
    let tmp = tempfile::tempdir().unwrap();
    let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys, time\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(b'{\"kind\":\"approval\",\"id\":1,\"tool\":\"bash\",\"args_summary\":\"rm -rf /etc/x\",\"risk\":\"high\",\"why\":\"destructive\"}\\n')\n\
             f = s.makefile('r')\n\
             line = f.readline()\n\
             verdict = json.loads(line)['approve']\n\
             s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":verdict,\"text\":\"approve\" if verdict else \"denied\"}).encode()+b'\\n')\n\
             # The exit code agrees with the frame: a refused turn is a failed\n\
             # one, and the two must not disagree about it.\n\
             sys.exit(0 if verdict else 1)\n",
        );
    let sessions = aish_supervisor::session::new_table();
    let token = turn_for(&sessions, "tk-1");
    let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    let outcome = run_process_turn(ProcessTurn {
        program: &program,
        ticket: "tk-1",
        prompt: "do it",
        dir: tmp.path(),
        work_dir: None,
        max_turns: crate::WORKER_MAX_TURNS,
        gate: gate_for(token.clone()),
        token,
        output: Arc::clone(&output),
        blocks: None,
        cancel: &aish_supervisor::runtime::CancelToken::new(),
        on_spawn: None,
        converse: false,
    })
    .expect("turn runs");
    // The child's verdict is the turn's verdict: it reported `ok: false`
    // with the word "denied", so the turn failed with that word as its
    // reason. Reading success off the exit path instead (the old shape) let
    // a `finished{ok:false}` frame travel as a delivered answer.
    let failure = outcome.failure.as_deref().unwrap_or_default();
    assert!(
        failure.contains("denied"),
        "no sink means every confirmation is refused, and the child's own \
             word for it is the reason: {outcome:?}"
    );
    assert!(
        outcome.text.is_empty(),
        "a refused turn must not deliver text: {outcome:?}"
    );
}

#[test]
fn a_child_explicit_confirmation_is_refused_under_auto_without_a_sink() {
    let tmp = tempfile::tempdir().unwrap();
    let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(b'{\"kind\":\"approval\",\"id\":1,\"tool\":\"bash\",\"args_summary\":\"sudo id\",\"risk\":\"medium\",\"why\":\"sudo confirmation\",\"requires_explicit_confirmation\":true}\\n')\n\
             f = s.makefile('r')\n\
             verdict = json.loads(f.readline())['approve']\n\
             s.sendall(json.dumps({\"kind\":\"finished\",\"ok\":verdict,\"text\":\"approve\" if verdict else \"denied\"}).encode()+b'\\n')\n\
             sys.exit(0 if verdict else 1)\n",
        );
    let sessions = aish_supervisor::session::new_table();
    let token = turn_for(&sessions, "tk-1");
    let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    let gate = Arc::new(crate::ApprovalGate::new(
        token.clone(),
        None,
        aish_supervisor::decision::AutonomyMode::Auto,
        None,
        None,
    ));
    let outcome = run_process_turn(ProcessTurn {
        program: &program,
        ticket: "tk-1",
        prompt: "do it",
        dir: tmp.path(),
        work_dir: None,
        max_turns: crate::WORKER_MAX_TURNS,
        gate,
        token,
        output,
        blocks: None,
        cancel: &aish_supervisor::runtime::CancelToken::new(),
        on_spawn: None,
        converse: false,
    })
    .expect("turn runs");

    let failure = outcome.failure.as_deref().unwrap_or_default();
    assert!(
        failure.contains("denied"),
        "an explicit confirmation must not be auto-approved for a child worker: {outcome:?}"
    );
    assert!(
        outcome.text.is_empty(),
        "a refused explicit confirmation must not deliver text: {outcome:?}"
    );
}

#[test]
fn cancellation_reaches_the_child_and_ends_the_turn_promptly() {
    let tmp = tempfile::tempdir().unwrap();
    // A child that connects and then waits forever.
    let program = stub_program(
        tmp.path(),
        "#!/usr/bin/env python3\n\
             import os, socket, time\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             time.sleep(120)\n",
    );
    let sessions = aish_supervisor::session::new_table();
    let turn_token = turn_for(&sessions, "tk-1");
    let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    let cancel = aish_supervisor::runtime::CancelToken::new();
    let stopper = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        stopper.cancel();
    });
    let started = Instant::now();
    let outcome = run_process_turn(ProcessTurn {
        program: &program,
        ticket: "tk-1",
        prompt: "do it",
        dir: tmp.path(),
        work_dir: None,
        max_turns: crate::WORKER_MAX_TURNS,
        gate: gate_for(turn_token.clone()),
        token: turn_token,
        output: Arc::clone(&output),
        blocks: None,
        cancel: &cancel,
        on_spawn: None,
        converse: false,
    })
    .expect("turn runs");
    assert!(outcome.cancelled, "{outcome:?}");
    assert!(outcome.failure.is_none());
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "cancel must not wait for the child's own timeout: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_child_that_dies_without_reporting_is_a_failure_with_its_last_line() {
    let tmp = tempfile::tempdir().unwrap();
    let program = stub_program(
        tmp.path(),
        "#!/bin/sh\necho 'boom: provider rejected the key' >&2\nexit 3\n",
    );
    let sessions = aish_supervisor::session::new_table();
    let token = turn_for(&sessions, "tk-1");
    let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    let outcome = run_process_turn(ProcessTurn {
        program: &program,
        ticket: "tk-1",
        prompt: "do it",
        dir: tmp.path(),
        work_dir: None,
        max_turns: crate::WORKER_MAX_TURNS,
        gate: gate_for(token.clone()),
        token,
        output,
        blocks: None,
        cancel: &aish_supervisor::runtime::CancelToken::new(),
        on_spawn: None,
        converse: false,
    })
    .expect("turn runs");
    let failure = outcome.failure.expect("failed");
    assert!(failure.contains("exited"), "{failure}");
    assert!(failure.contains("provider rejected"), "{failure}");
}

#[test]
fn a_question_is_reported_instead_of_a_result() {
    let tmp = tempfile::tempdir().unwrap();
    let program = stub_program(
            tmp.path(),
            "#!/usr/bin/env python3\n\
             import json, os, socket, sys\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(os.environ['AISH_WORKER_CHANNEL'])\n\
             s.sendall(b'{\"kind\":\"ready\",\"ticket\":\"tk-1\",\"pid\":1}\\n')\n\
             s.sendall(json.dumps({\"kind\":\"question\",\"id\":2,\"text\":\"which branch?\"}).encode()+b'\\n')\n\
             sys.exit(0)\n",
        );
    let sessions = aish_supervisor::session::new_table();
    let token = turn_for(&sessions, "tk-1");
    let output: WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    let outcome = run_process_turn(ProcessTurn {
        program: &program,
        ticket: "tk-1",
        prompt: "do it",
        dir: tmp.path(),
        work_dir: None,
        max_turns: crate::WORKER_MAX_TURNS,
        gate: gate_for(token.clone()),
        token,
        output,
        blocks: None,
        cancel: &aish_supervisor::runtime::CancelToken::new(),
        on_spawn: None,
        converse: false,
    })
    .expect("turn runs");
    assert_eq!(outcome.question.as_deref(), Some("which branch?"));
    assert_eq!(outcome.text, "");
}

#[test]
fn the_gate_refuses_high_risk_without_a_sink_and_never_calls_it_a_judgement() {
    let table = aish_supervisor::session::new_table();
    let gate = gate_for(turn_for(&table, "tk-1"));
    let outcome = gate.decide(ApprovalRequest {
        ticket: "tk-1".to_string(),
        tool: "bash".to_string(),
        args_summary: "rm -rf /etc".to_string(),
        target: "rm -rf /etc".to_string(),
        risk: RiskTier::High,
        why: "destructive".to_string(),
        requires_explicit_confirmation: false,
    });
    assert_eq!(outcome, ApprovalOutcome::Denied);
}

#[test]
fn autonomy_off_refuses_medium_without_asking_anyone() {
    let table = aish_supervisor::session::new_table();
    let gate = Arc::new(crate::ApprovalGate::new(
        turn_for(&table, "tk-1"),
        None,
        aish_supervisor::decision::AutonomyMode::Off,
        None,
        None,
    ));
    let outcome = gate.decide(ApprovalRequest {
        ticket: "tk-1".to_string(),
        tool: "write_file".to_string(),
        args_summary: "src/a.rs".to_string(),
        target: "src/a.rs".to_string(),
        risk: RiskTier::Medium,
        why: "writes".to_string(),
        requires_explicit_confirmation: false,
    });
    assert_eq!(outcome, ApprovalOutcome::Denied);
}

/// The `--exec` child must send the shared worker contract as its system
/// message.
///
/// The defect this pins: the child's system prompt was the memory block,
/// which is `""` on a machine with no standing rules — so the worker got no
/// system prompt at all and ended its turn with an ack the bounded card
/// could not turn into a judgement.
#[test]
fn the_exec_child_sends_the_shared_contract_as_its_system_message() {
    let _guard = env_lock();
    let sandbox = ConfigSandbox::new();
    let state = tempfile::tempdir().expect("state dir");
    let _state_env = EnvVarGuard::set(WORKER_STATE_DIR_ENV, state.path());
    // A provider that answers one completion and records the request body.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind provider");
    let port = listener.local_addr().expect("addr").port();
    let captured: std::sync::Arc<parking_lot::Mutex<Vec<String>>> =
        std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let collected = std::sync::Arc::clone(&captured);
    let handle = std::thread::spawn(move || {
        use std::io::{Read, Write};
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let header_end = loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break None,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(pos + 4);
                        }
                    }
                }
            };
            if let Some(header_end) = header_end {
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
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                collected
                    .lock()
                    .push(String::from_utf8_lossy(&buf[header_end..]).to_string());
            }
            let payload = serde_json::json!({
                "id": "chatcmpl-child",
                "object": "chat.completion",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "all probes finished" },
                    "finish_reason": "stop"
                }]
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });

    // The channel is bound here; the child connects to it.
    let dir = tempfile::tempdir().expect("work dir");
    let channel = std::sync::Arc::new(
        aish_supervisor::worker_channel::WorkerChannel::bind_at(&dir.path().join("w.sock"))
            .expect("bind channel"),
    );
    channel.serve(std::sync::Arc::new(NullHost));

    let config = ConfigModel {
        api_base: format!("http://127.0.0.1:{port}/v1"),
        api_key: "key".to_string(),
        model: "model".to_string(),
        ..ConfigModel::default()
    };
    let ended = run_child_turn(
        &config,
        "probe the workspace",
        dir.path(),
        1,
        channel.path(),
        "tk-child",
    );
    assert!(
        matches!(ended, ChildEnd::Done(_) | ChildEnd::Incomplete(_)),
        "the child must reach the provider: {ended:?}"
    );
    handle.join().expect("provider thread");

    let bodies = captured.lock().clone();
    let request = bodies.first().expect("the child reached the provider");
    let parsed: serde_json::Value = serde_json::from_str(request).expect("request JSON");
    let system = parsed["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "system")
        .and_then(|message| message["content"].as_str())
        .expect("a system turn reaches the worker");
    let head: String = aish_supervisor::card::WORKER_SYSTEM
        .chars()
        .take(40)
        .collect();
    assert!(
        system.contains(&head),
        "the worker contract must be the system prompt: {system}"
    );
    channel.close();
    drop(sandbox);
}

/// Relative scratch and work directories must be resolved against the
/// supervisor before the spawn: the child reinterprets relative paths from
/// its own cwd, so an unabsolutized state directory would lose the dialog
/// and an unabsolutized `--exec-cwd` would fail to start.
#[test]
fn relative_directories_are_absolutized_before_the_child_spawns() {
    let cwd = std::env::current_dir().expect("cwd");
    let root = tempfile::Builder::new()
        .prefix(".aish-rel-test-")
        .tempdir_in(&cwd)
        .expect("tempdir in cwd");
    let root_rel = root
        .path()
        .strip_prefix(&cwd)
        .expect("relative fixture root")
        .to_path_buf();
    assert!(!root_rel.is_absolute(), "fixture is relative: {root_rel:?}");
    let scratch_rel = root_rel.join("scratch");
    let cwd_file = root.path().join("cwd.txt");
    let argv_file = root.path().join("argv.txt");
    let state_file = root.path().join("state.txt");
    let program = stub_program(
        root.path(),
        &format!(
            "#!/bin/sh\n\
                 pwd -P > '{}'\n\
                 printf '%s' \"$*\" > '{}'\n\
                 printf '%s' \"$AISH_WORKER_STATE_DIR\" > '{}'\n\
                 exit 0\n",
            cwd_file.display(),
            argv_file.display(),
            state_file.display()
        ),
    );
    let (worker, channel) = spawn_exec_worker(
        &program,
        "tk-rel",
        "do it",
        &scratch_rel,
        None,
        crate::WORKER_MAX_TURNS,
        false,
    )
    .unwrap();
    assert!(
        wait_for_exit(&worker, Duration::from_secs(10)).is_some(),
        "the stub exits"
    );
    let expected_scratch = std::fs::canonicalize(root.path().join("scratch")).unwrap();
    let child_cwd = std::fs::read_to_string(&cwd_file).unwrap();
    assert_eq!(
        std::fs::canonicalize(child_cwd.trim()).unwrap(),
        expected_scratch,
        "without a named workdir the child runs in its absolutized scratch directory"
    );
    let argv = std::fs::read_to_string(&argv_file).unwrap();
    assert!(
        argv.contains(&format!("--exec-cwd {}", expected_scratch.display())),
        "the relative scratch directory is forwarded as an absolute --exec-cwd: {argv}"
    );
    let state = std::fs::read_to_string(&state_file).unwrap();
    assert_eq!(
        PathBuf::from(state.trim()),
        expected_scratch,
        "the state directory is absolute before the spawn"
    );
    assert!(expected_scratch.join(".aish-worker.log").exists());
    channel.close();
}

#[test]
fn a_relative_named_workdir_is_created_and_absolutized_before_the_spawn() {
    let cwd = std::env::current_dir().expect("cwd");
    let root = tempfile::Builder::new()
        .prefix(".aish-rel-test-")
        .tempdir_in(&cwd)
        .expect("tempdir in cwd");
    let root_rel = root
        .path()
        .strip_prefix(&cwd)
        .expect("relative fixture root")
        .to_path_buf();
    let scratch_rel = root_rel.join("scratch");
    let project_rel = root_rel.join("project");
    assert!(!project_rel.exists(), "the named workdir starts absent");
    let cwd_file = root.path().join("cwd.txt");
    let argv_file = root.path().join("argv.txt");
    let state_file = root.path().join("state.txt");
    let program = stub_program(
        root.path(),
        &format!(
            "#!/bin/sh\n\
                 pwd -P > '{}'\n\
                 printf '%s' \"$*\" > '{}'\n\
                 printf '%s' \"$AISH_WORKER_STATE_DIR\" > '{}'\n\
                 exit 0\n",
            cwd_file.display(),
            argv_file.display(),
            state_file.display()
        ),
    );
    let (worker, channel) = spawn_exec_worker(
        &program,
        "tk-rel-project",
        "do it",
        &scratch_rel,
        Some(&project_rel),
        crate::WORKER_MAX_TURNS,
        false,
    )
    .unwrap();
    assert!(
        wait_for_exit(&worker, Duration::from_secs(10)).is_some(),
        "the stub exits"
    );
    let expected_project = std::fs::canonicalize(root.path().join("project")).unwrap();
    let expected_scratch = std::fs::canonicalize(root.path().join("scratch")).unwrap();
    let child_cwd = std::fs::read_to_string(&cwd_file).unwrap();
    assert_eq!(
        std::fs::canonicalize(child_cwd.trim()).unwrap(),
        expected_project,
        "the child runs in the named relative workdir"
    );
    let argv = std::fs::read_to_string(&argv_file).unwrap();
    assert!(
        argv.contains(&format!("--exec-cwd {}", expected_project.display())),
        "the named workdir is forwarded as an absolute --exec-cwd: {argv}"
    );
    let state = std::fs::read_to_string(&state_file).unwrap();
    assert_eq!(
        PathBuf::from(state.trim()),
        expected_scratch,
        "the state directory stays in the absolutized scratch tree"
    );
    assert!(
        expected_scratch.join(".aish-worker.log").exists(),
        "the log stays in the scratch tree"
    );
    assert!(
        !expected_project.join(".aish-worker.log").exists(),
        "the project directory must not receive worker bookkeeping"
    );
    channel.close();
}

#[test]
fn a_child_without_a_state_dir_refuses_to_write_the_dialog_into_the_project() {
    let _guard = env_lock();
    let _env = EnvVarGuard::remove(WORKER_STATE_DIR_ENV);
    let project = tempfile::tempdir().unwrap();
    let ended = run_child_turn_with(
        &ConfigModel::default(),
        "probe",
        project.path(),
        1,
        Path::new("/nonexistent-aish-channel.sock"),
        "tk-no-state",
        false,
    );
    assert!(
        matches!(ended, ChildEnd::Failed(ref why) if why.contains(WORKER_STATE_DIR_ENV)),
        "missing state dir is an explicit failure: {ended:?}"
    );
    assert!(
        !project.path().join(crate::dialog::DIALOG_FILE).exists(),
        "the dialog must never fall back into the project directory"
    );
}

#[test]
fn a_process_worker_needs_both_a_program_and_a_work_root() {
    let tmp = tempfile::tempdir().unwrap();
    let program = stub_program(tmp.path(), "#!/bin/sh\nexit 0\n");
    assert!(process_worker_available(Some(&program), Some(tmp.path())));
    assert!(!process_worker_available(Some(&program), None));
    assert!(!process_worker_available(None, Some(tmp.path())));
    assert!(!process_worker_available(
        Some(&tmp.path().join("nope")),
        Some(tmp.path())
    ));
}
