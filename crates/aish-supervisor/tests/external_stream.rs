//! The external agents' streaming path, end to end against stubs.
//!
//! These tests exist because the defect they guard against is *invisible in the
//! answer*: an `omp` run that prints nothing until it exits still returns the
//! right text, so every assertion about the final answer passed while the board
//! showed a frozen line for ten minutes. The only way to catch that is to look
//! at the transcript **while the child is still running**, which is what the
//! first test does.
//!
//! Everything here is a stub on an explicit path: no test reads the machine's
//! real agents, and none spends model quota.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aish_core::{BlockKind, WorkerBlocks};
use aish_supervisor::agents::{self, Readiness};
use aish_supervisor::escalate::EscalatingExecutor;
use aish_supervisor::{Agent, Availability, Consent, Failure};

/// The recorded omp tool run, shipped as a fixture.
const OMP_TOOL: &str = include_str!("fixtures/omp_tool.jsonl");

/// Write an executable stub and return its path.
fn stub(dir: &Path, name: &str, body: &str) -> PathBuf {
    // Staged and renamed: writing straight to the target can race another
    // test's still-executing child and fail with ETXTBSY.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let staged = dir.join(format!(
        "{name}.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::write(&staged, body).unwrap();
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = dir.join(name);
    std::fs::rename(&staged, &path).unwrap();
    path
}

/// An executor whose only rung is `program`, working under `work`.
fn executor_over(program: &Path, work: &Path, budget: Duration) -> EscalatingExecutor {
    EscalatingExecutor::with_installed(
        vec![Availability {
            agent: Agent::Omp,
            path: Some(program.to_path_buf()),
            readiness: Readiness::Verified,
        }],
        Some(work.to_path_buf()),
    )
    .with_budget(budget)
}

/// A stub that prints one recorded event per line, then keeps running.
///
/// `cat` of the fixture is deliberately *not* one write: the point is that the
/// blocks appear before the process exits, and a single write would make that
/// indistinguishable from the old read-after-exit behaviour.
fn streaming_stub(fixture: &Path) -> String {
    format!(
        "#!/bin/sh\n\
         while IFS= read -r line; do\n\
           printf '%s\\n' \"$line\"\n\
           sleep 0.01\n\
         done < '{fixture}'\n\
         sleep 60\n",
        fixture = fixture.display()
    )
}

#[test]
fn blocks_arrive_while_the_agent_is_still_running() {
    let tmp = tempfile::tempdir().unwrap();
    let fixture = tmp.path().join("omp.jsonl");
    std::fs::write(&fixture, OMP_TOOL).unwrap();
    let program = stub(tmp.path(), "omp", &streaming_stub(&fixture));
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    // A long enough budget that only the person's stop can end it.
    let blocks: WorkerBlocks = Arc::new(parking_lot::Mutex::new(Default::default()));
    let lines: aish_core::WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    let executor = executor_over(&program, &work, Duration::from_secs(120))
        .with_blocks(Arc::clone(&blocks))
        .with_output(Arc::clone(&lines))
        .with_consent(Consent::Workspace);

    let cancel = aish_supervisor::runtime::CancelToken::new();
    let runner = {
        let executor = Arc::new(executor);
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            executor.run_external_cancellable(Agent::Omp, "tk-live", "do it", Some(&cancel))
        })
    };

    // Wait for the recorded stream to have been consumed. The stub sleeps 60 s
    // afterwards, so anything observed here was observed mid-run.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        {
            let guard = blocks.lock();
            seen = guard
                .get("tk-live")
                .map(|ring| ring.iter().cloned().collect::<Vec<_>>())
                .unwrap_or_default();
        }
        if seen.iter().any(|block| block.kind == BlockKind::Text) {
            break;
        }
        // The stub is definitely still alive if the run has not returned.
        assert!(
            !runner.is_finished(),
            "the runner returned before the stub could be observed mid-run"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let kinds: Vec<BlockKind> = seen.iter().map(|block| block.kind).collect();
    assert!(
        seen.iter().any(|block| block.kind == BlockKind::ToolCall),
        "a tool call must be visible while the agent runs: {kinds:?}"
    );
    assert!(
        seen.iter().any(|block| block.kind == BlockKind::ToolResult),
        "a tool result must be visible while the agent runs: {kinds:?}"
    );
    assert!(
        seen.iter().any(|block| block.kind == BlockKind::Text),
        "the answer must be visible while the agent runs: {kinds:?}"
    );
    let read = seen
        .iter()
        .find(|block| block.kind == BlockKind::ToolCall && block.tool == "read")
        .expect("the recorded read call");
    // The card names the argument and the agent's own one-line reason.
    assert_eq!(read.text, "target.txt · Reading target.txt to count lines");
    let read_result = seen
        .iter()
        .find(|block| {
            block.kind == BlockKind::ToolResult && block.tool == "read" && block.ok == Some(true)
        })
        .expect("the recorded read result");
    assert_eq!(read_result.text, "hello\nworld");

    // The HUD line ring was written from the same events.
    {
        let guard = lines.lock();
        let ring = guard.get("tk-live").expect("hud lines");
        assert!(
            ring.iter().any(|line| line.starts_with("→ read")),
            "{ring:?}"
        );
        assert!(
            ring.iter().any(|line| line.starts_with("✓ read")),
            "{ring:?}"
        );
    }

    // Stop the still-running stub: the transcript arriving early must not have
    // changed how a stop ends the turn.
    cancel.cancel();
    let report = runner.join().unwrap();
    assert_eq!(
        report.state,
        aish_supervisor::domain::ReportState::Failed,
        "{}",
        report.summary
    );
    assert!(
        report.summary.contains("stopped by the person"),
        "{}",
        report.summary
    );
}

#[test]
fn a_stopped_streaming_agent_reports_the_stop_not_a_crash() {
    let tmp = tempfile::tempdir().unwrap();
    let program = stub(
        tmp.path(),
        "omp",
        "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"session\"}'\nsleep 120\n",
    );
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let executor = executor_over(&program, &work, Duration::from_secs(120));
    let blocks: WorkerBlocks = Arc::new(parking_lot::Mutex::new(Default::default()));
    let executor = executor.with_blocks(blocks);

    let cancel = aish_supervisor::runtime::CancelToken::new();
    let stopper = cancel.clone();
    let watchdog = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        stopper.cancel();
    });
    let started = Instant::now();
    let report = executor.run_external_cancellable(Agent::Omp, "tk-stop", "do it", Some(&cancel));
    watchdog.join().unwrap();

    assert!(
        started.elapsed() < Duration::from_secs(10),
        "a stop must not wait out the budget: {:?}",
        started.elapsed()
    );
    assert!(
        report.summary.contains("stopped by the person"),
        "{}",
        report.summary
    );
}

#[test]
fn a_streaming_agent_that_wedges_is_killed_at_the_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let program = stub(
        tmp.path(),
        "omp",
        "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"session\"}'\nsleep 120\n",
    );
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let executor = executor_over(&program, &work, Duration::from_millis(500));

    let started = Instant::now();
    let report = executor.run_external_cancellable(Agent::Omp, "tk-timeout", "do it", None);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "killed promptly: {:?}",
        started.elapsed()
    );
    assert!(
        report.summary.contains("no answer within"),
        "{}",
        report.summary
    );
}

#[test]
fn an_agent_that_prints_plain_text_reports_exactly_as_before() {
    // The fallback contract: a stub that ignores `--mode json` must produce the
    // same answer through the streaming path as through the old one. Anything
    // else would mean the transcript feature changed what a ticket reports.
    let tmp = tempfile::tempdir().unwrap();
    let body = "#!/bin/sh\nprintf 'Working...\\n'\nprintf 'EXTAGENT\\n'\n";
    let program = stub(tmp.path(), "omp", body);
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    let old = agents::invoke_program(
        &program,
        Agent::Omp,
        "do it",
        &work,
        Duration::from_secs(10),
        Consent::Workspace,
    )
    .expect("the text path answers");

    let executor = executor_over(&program, &work, Duration::from_secs(10));
    let blocks: WorkerBlocks = Arc::new(parking_lot::Mutex::new(Default::default()));
    let report =
        executor
            .with_blocks(blocks)
            .run_external_cancellable(Agent::Omp, "tk-text", "do it", None);

    assert_eq!(
        report.state,
        aish_supervisor::domain::ReportState::Ready,
        "{}",
        report.summary
    );
    assert_eq!(report.summary, old, "the answer must not change");
    assert_eq!(old, "EXTAGENT");
}

#[test]
fn every_plain_line_of_a_text_mode_agent_reaches_the_hud() {
    // In text mode there are no parsed events, so the lines themselves are the
    // transcript; dropping them would make the streaming path a regression for
    // an agent that has no JSON mode.
    let tmp = tempfile::tempdir().unwrap();
    let program = stub(
        tmp.path(),
        "omp",
        "#!/bin/sh\nprintf 'Working...\\nstep one\\nstep two\\n'\n",
    );
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let executor = executor_over(&program, &work, Duration::from_secs(10));
    let lines: aish_core::WorkerOutput = Arc::new(parking_lot::Mutex::new(Default::default()));
    executor
        .with_output(Arc::clone(&lines))
        .run_external_cancellable(Agent::Omp, "tk-lines", "do it", None);

    let guard = lines.lock();
    let ring = guard.get("tk-lines").expect("hud lines");
    let joined = ring.iter().cloned().collect::<Vec<_>>().join("\n");
    assert!(joined.contains("step one"), "{joined}");
    assert!(joined.contains("step two"), "{joined}");
}

#[test]
fn an_oversized_line_does_not_break_the_stream() {
    // A single line longer than the reader's cap must be skipped to the next
    // newline, not folded into the following event. 2 MiB is twice the cap.
    let tmp = tempfile::tempdir().unwrap();
    let fixture = tmp.path().join("omp.jsonl");
    std::fs::write(&fixture, OMP_TOOL).unwrap();
    let program = stub(
        tmp.path(),
        "omp",
        &format!(
            "#!/bin/sh\n\
             awk 'BEGIN {{ for (i = 0; i < 2000000; i++) printf \"x\"; printf \"\\n\" }}'\n\
             cat '{fixture}'\n\
             sleep 0.2\n",
            fixture = fixture.display()
        ),
    );
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let executor = executor_over(&program, &work, Duration::from_secs(30));
    let blocks: WorkerBlocks = Arc::new(parking_lot::Mutex::new(Default::default()));
    let report = executor
        .with_blocks(Arc::clone(&blocks))
        .run_external_cancellable(Agent::Omp, "tk-long", "do it", None);

    assert_eq!(
        report.state,
        aish_supervisor::domain::ReportState::Ready,
        "{}",
        report.summary
    );
    assert_eq!(
        report.summary,
        "target.txt has 2 lines. `echo done` output: done"
    );
    let guard = blocks.lock();
    let ring = guard.get("tk-long").expect("a transcript");
    assert!(
        ring.iter().any(|block| block.kind == BlockKind::ToolCall),
        "the stream resynchronized after the oversized line"
    );
}

#[test]
fn a_failing_streaming_agent_still_explains_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let program = stub(
        tmp.path(),
        "omp",
        "#!/bin/sh\necho 'Error: not logged in' >&2\nexit 7\n",
    );
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let executor = executor_over(&program, &work, Duration::from_secs(10));
    let report = executor.run_external_cancellable(Agent::Omp, "tk-fail", "do it", None);
    assert_eq!(report.state, aish_supervisor::domain::ReportState::Failed);
    assert!(
        report.summary.contains("not logged in"),
        "{}",
        report.summary
    );
    assert!(report.summary.contains("7"), "{}", report.summary);
}

#[test]
fn the_failure_variants_are_unchanged() {
    // A quick guard on the vocabulary other modules match on.
    assert_eq!(Failure::Cancelled.to_string(), "stopped by the person");
    assert_eq!(
        Failure::Timeout(Duration::from_secs(5)).to_string(),
        "no answer within 5s"
    );
}
