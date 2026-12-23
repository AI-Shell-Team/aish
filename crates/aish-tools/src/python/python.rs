use std::future::Future;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use aish_i18n;
use aish_llm::{CancellationToken, LlmSession, Tool, ToolResult};
use futures::future::FutureExt;

use super::prompt;

/// Maximum output length (matches main branch's 1000 chars).
const MAX_OUTPUT_CHARS: usize = 1000;

/// Maximum bytes retained from each child pipe. Output beyond this budget is
/// read and discarded so a chatty child can neither fill the pipe (deadlock)
/// nor exhaust parent memory before the result is truncated (issue #694).
const MAX_CAPTURED_OUTPUT_BYTES: usize = 64 * 1024;

/// Default wall-clock budget for one snippet when the model omits
/// `timeout`. Mirrors oh-my-pi's per-tool timeout policy: a default that
/// bounds a stuck turn, a hard ceiling, and `0` = disabled (the model may
/// opt out for legitimately long tasks).
const DEFAULT_PYTHON_TIMEOUT: Duration = Duration::from_secs(120);

/// Hard ceiling for an explicitly requested timeout, matching the bash
/// tool's range so a long task never outlives the bash escape hatch.
const MAX_PYTHON_TIMEOUT: Duration = Duration::from_secs(3600);

/// How often the wait loop polls the child and the cancel token.
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Resolved timeout policy for one call.
#[derive(Debug, Clone, Copy)]
struct TimeoutPolicy {
    /// `None` = no deadline (`timeout: 0`).
    deadline: Option<Duration>,
}

impl TimeoutPolicy {
    /// Resolve from the optional `timeout` argument (seconds).
    /// - absent → [`DEFAULT_PYTHON_TIMEOUT`]
    /// - `0` → no deadline
    /// - negative / non-integer → error
    /// - positive → clamped to [`MAX_PYTHON_TIMEOUT`]
    fn resolve(args: &serde_json::Value) -> Result<Self, ToolResult> {
        let Some(raw) = args.get("timeout") else {
            return Ok(Self {
                deadline: Some(DEFAULT_PYTHON_TIMEOUT),
            });
        };
        // serde_json: integers above i64::MAX parse as PosInt(u64) and
        // as_i64() returns None for them — so check negatives via as_i64()
        // first, then read the value as u64 so huge timeouts are clamped
        // rather than rejected (issue #551 review round 3).
        if raw.as_i64().is_some_and(|v| v < 0) {
            return Err(ToolResult::error(aish_i18n::t(
                "tools.python.invalid_timeout",
            )));
        }
        let Some(secs) = raw.as_u64() else {
            return Err(ToolResult::error(aish_i18n::t(
                "tools.python.invalid_timeout",
            )));
        };
        if secs == 0 {
            return Ok(Self { deadline: None });
        }
        let clamped = secs.min(MAX_PYTHON_TIMEOUT.as_secs());
        Ok(Self {
            deadline: Some(Duration::from_secs(clamped)),
        })
    }
}

/// Tool for executing Python code.
pub struct PythonTool {
    /// Whether a call must be confirmed before it runs.
    ///
    /// The interactive shell keeps the historical behaviour (`Allow`): a person
    /// typing a python snippet is right there and can stop it. A supervisor
    /// worker has nobody at the terminal, so the worker profile registers the
    /// gated form and every call becomes a question. The gate lives on the tool
    /// rather than in `preflight_with_context` because the profile is known
    /// when the set is built, not when the call arrives.
    gate: bool,
    /// Per-session working directory for shared-process executors.
    working_dir: Option<PathBuf>,
}

impl Default for PythonTool {
    fn default() -> Self {
        Self::new()
    }
}

impl PythonTool {
    /// The interactive shell's tool: no confirmation step.
    pub fn new() -> Self {
        Self {
            gate: false,
            working_dir: None,
        }
    }

    /// The worker's tool: every call needs a decision.
    pub fn gated() -> Self {
        Self {
            gate: true,
            working_dir: None,
        }
    }

    pub fn with_working_dir(mut self, working_dir: Option<PathBuf>) -> Self {
        self.working_dir = working_dir;
        self
    }
}

/// Outcome of the supervised child run.
struct ChildOutcome {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    /// Process exit code, or None when killed by cancel/timeout.
    exit_code: Option<i32>,
    /// User cancelled the session while the child ran.
    cancelled: bool,
    /// The wall-clock budget elapsed while the child ran.
    timed_out: bool,
    /// How long the child ran before it was stopped or exited.
    elapsed: Duration,
}

impl Tool for PythonTool {
    fn name(&self) -> &str {
        "python_exec"
    }

    /// A gated call asks before it runs.
    ///
    /// `python_exec` takes a program, not a command or a path, so the security
    /// analyzer has nothing to inspect; the worker marks it High so the
    /// supervisor's autonomy policy can decide it instead of forcing every
    /// worker program through a person. The target still carries the full
    /// program, so a judge or an approving person can read exactly what runs.
    ///
    /// The program itself travels as the panel's target, so the card names what
    /// is about to run instead of every call looking identical. The row shows
    /// the first line of it (the card is one row by design); the full text is
    /// in the worker transcript behind the same card.
    fn preflight(&self, args: &serde_json::Value) -> aish_llm::PreflightResult {
        if !self.gate {
            return aish_llm::PreflightResult::Allow;
        }
        let program = args
            .get("code")
            .and_then(|code| code.as_str())
            .unwrap_or_default();
        let message = match program.lines().next() {
            Some(first) if !first.trim().is_empty() => {
                format!("worker wants to run a python program: {}", first.trim())
            }
            _ => "worker wants to run a python program".to_string(),
        };
        aish_llm::PreflightResult::Confirm {
            message: message.clone(),
            security: Some(aish_llm::PreflightSecurityContext {
                tool_name: "python_exec".to_string(),
                target: (!program.is_empty()).then(|| program.to_string()),
                message,
                mode: aish_llm::SecurityPanelMode::Confirm,
                decision: Some(aish_security::SecurityDecision::confirm(
                    aish_security::RiskLevel::High,
                    aish_security::SecurityAnalysis::default(),
                )),
            }),
        }
    }

    fn description(&self) -> &str {
        prompt::DESCRIPTION
    }

    fn parameters(&self) -> serde_json::Value {
        prompt::parameters()
    }

    fn prompt(&self) -> &str {
        prompt::PROMPT
    }

    fn execute(&self, args: serde_json::Value) -> ToolResult {
        run_python_in(&args, None, self.working_dir.as_deref())
    }

    /// Runs the blocking child wait on a dedicated thread so a stuck python
    /// process cannot freeze the async runtime, and kills the child's process
    /// group when the session is cancelled (issue #547).
    fn execute_async_in_session<'a>(
        &'a self,
        args: serde_json::Value,
        session: &'a LlmSession,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let token = session.cancellation_token_arc();
        let working_dir = self.working_dir.clone();
        async move {
            let res = tokio::task::spawn_blocking(move || {
                run_python_in(&args, Some(&token), working_dir.as_deref())
            })
            .await;
            match res {
                Ok(r) => r,
                Err(e) => ToolResult::error(format!("Error: python task failed: {e}")),
            }
        }
        .boxed()
    }
}
#[cfg(test)]
fn run_python(args: &serde_json::Value, cancel: Option<&CancellationToken>) -> ToolResult {
    run_python_in(args, cancel, None)
}

fn run_python_in(
    args: &serde_json::Value,
    cancel: Option<&CancellationToken>,
    working_dir: Option<&Path>,
) -> ToolResult {
    let code = match args.get("code").and_then(|c| c.as_str()) {
        Some(c) => c,
        None => return ToolResult::error(aish_i18n::t("tools.python.missing_code")),
    };
    let policy = match TimeoutPolicy::resolve(args) {
        Ok(p) => p,
        Err(err) => return err,
    };

    let cwd = working_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("/"));

    // Spawn python3 with cwd set via Command::current_dir so non-UTF-8
    // paths are handled correctly (no lossy string conversion needed).
    let indented_code = indent_each_line(code, " ");
    let wrapper = format!(
        "import sys\ntry:\n{indented_code}\nexcept Exception as e:\n print(f'Error: {{e}}',file=sys.stderr)\n sys.exit(1)",
    );

    let mut cmd = Command::new("python3");
    cmd.current_dir(&cwd)
        .arg("-c")
        .arg(&wrapper)
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Own process group: killpg() can then reap the whole tree (imports that
    // spawn helpers) without touching aish or unrelated processes.
    cmd.process_group(0);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return ToolResult::error(aish_i18n::t("tools.python.not_installed"))
        }
        Err(e) => {
            let mut args_map = std::collections::HashMap::new();
            args_map.insert("error".to_string(), e.to_string());
            return ToolResult::error(aish_i18n::t_with_args(
                "tools.python.execute_failed",
                &args_map,
            ));
        }
    };

    let outcome = wait_with_cancel(&mut child, cancel, policy);
    finish_result(child, outcome)
}

/// Poll the child every [`WAIT_POLL_INTERVAL`], forwarding stdout/stderr so
/// pipes never fill up, until it exits, the cancel token fires, or the
/// timeout policy's budget elapses. Always reaps the child.
fn wait_with_cancel(
    child: &mut Child,
    cancel: Option<&CancellationToken>,
    policy: TimeoutPolicy,
) -> ChildOutcome {
    let started = Instant::now();
    let deadline = policy.deadline.map(|d| started + d);

    // Reader threads keep the pipes drained; the wait loop owns the deadline.
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_jh = std::thread::spawn(move || {
        if let Some(p) = stdout_pipe.as_mut() {
            drain_to(p, &out_tx, MAX_CAPTURED_OUTPUT_BYTES);
        }
    });
    let err_jh = std::thread::spawn(move || {
        if let Some(p) = stderr_pipe.as_mut() {
            drain_to(p, &err_tx, MAX_CAPTURED_OUTPUT_BYTES);
        }
    });
    let mut cancelled = false;
    let mut timed_out = false;
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                let cancelled_now = cancel.is_some_and(|t| t.is_cancelled());
                let expired = deadline.is_some_and(|d| Instant::now() >= d);
                if cancelled_now || expired {
                    kill_process_group(child.id());
                    cancelled = cancelled_now;
                    timed_out = expired && !cancelled_now;
                    // Give the group a moment to die, then force-kill.
                    std::thread::sleep(Duration::from_millis(100));
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(WAIT_POLL_INTERVAL);
            }
            Err(_) => break None,
        }
    };
    out_jh.join().ok();
    err_jh.join().ok();

    let stdout: Vec<u8> = out_rx.into_iter().flatten().collect();
    let stderr: Vec<u8> = err_rx.into_iter().flatten().collect();

    ChildOutcome {
        stdout,
        stderr,
        exit_code: exit_status.and_then(|s| s.code()),
        cancelled,
        timed_out,
        elapsed: started.elapsed(),
    }
}

/// Drain one pipe in small chunks so a chatty child cannot fill the 64 KiB
/// pipe buffer and deadlock while we wait. At most `limit` bytes are kept;
/// the rest of the stream is still consumed so the child never blocks on a
/// full pipe.
fn drain_to(reader: &mut dyn Read, tx: &mpsc::Sender<Vec<u8>>, limit: usize) {
    let mut buf = [0u8; 4096];
    let mut retained = 0usize;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if retained >= limit {
                    continue;
                }
                let take = n.min(limit - retained);
                if tx.send(buf[..take].to_vec()).is_err() {
                    break;
                }
                retained += take;
            }
            Err(_) => break,
        }
    }
}

/// SIGTERM the child's process group, escalating to SIGKILL after a grace
/// period. The child was spawned with `process_group(0)`, so `-pid` targets
/// exactly its tree — never aish itself.
fn kill_process_group(pid: u32) {
    let pgid = -(pid as i32);
    unsafe {
        libc::kill(pgid, libc::SIGTERM);
    }
    std::thread::sleep(Duration::from_millis(50));
    unsafe {
        libc::kill(pgid, libc::SIGKILL);
    }
}

/// Map the child outcome to the tool result, mirroring the previous output
/// shape and adding explicit cancelled/timed_out wording (issue #547).
fn finish_result(_child: Child, outcome: ChildOutcome) -> ToolResult {
    let stdout = String::from_utf8_lossy(&outcome.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&outcome.stderr).into_owned();

    // Truncate stdout like the main branch (1000 chars).
    let stdout = if let Some((end, _)) = stdout.char_indices().nth(MAX_OUTPUT_CHARS) {
        let mut s = stdout[..end].to_string();
        s.push_str("\n[Output truncated due to length]");
        s
    } else {
        stdout
    };

    if outcome.cancelled {
        // Success with a note, like glob: an error would make the agent
        // retry, and the retry gets cancelled again.
        let mut text = if stdout.is_empty() {
            aish_i18n::t("tools.python.no_output")
        } else {
            stdout.clone()
        };
        text.push_str(&format!(
            "\n(cancelled after {:.1}s)",
            outcome.elapsed.as_secs_f64()
        ));
        return ToolResult::success(text);
    }
    if outcome.timed_out {
        let mut text = if stdout.is_empty() {
            aish_i18n::t("tools.python.no_output")
        } else {
            stdout.clone()
        };
        if !stderr.is_empty() {
            text.push('\n');
            text.push_str(&stderr);
        }
        text.push_str(&format!(
            "\n(timed out after {:.0}s, process terminated — pass a larger `timeout` or `timeout: 0` to disable, or run it in the background via the bash tool)",
            outcome.elapsed.as_secs_f64()
        ));
        return ToolResult {
            ok: false,
            output: text,
            meta: Some(serde_json::json!({"timed_out": true})),
        };
    }

    let exit_code = outcome.exit_code.unwrap_or(-1);
    if exit_code == 0 && stdout.is_empty() {
        return ToolResult::success(aish_i18n::t("tools.python.no_output"));
    }
    if exit_code == 0 {
        return ToolResult::success(stdout);
    }

    let mut result_text = stdout;
    if !stderr.is_empty() {
        if !result_text.is_empty() {
            result_text.push('\n');
        }
        result_text.push_str(&stderr);
    }
    ToolResult {
        ok: false,
        output: result_text,
        meta: Some(serde_json::json!({"exit_code": exit_code})),
    }
}

/// Indent each line for embedding inside a try block (1 space, matching the
/// single-space indentation used in the wrapper format string).
fn indent_each_line(code: &str, indent: &str) -> String {
    let mut out = String::with_capacity(code.len());
    for line in code.lines() {
        if line.is_empty() {
            out.push('\n');
        } else {
            out.push_str(indent);
            out.push_str(line);
            out.push('\n');
        }
    }
    // Strip the trailing newline added above to match the previous format!
    // behavior, which joined lines with \n without a trailing one.
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn missing_code_errors() {
        let r = run_python(&json!({}), None);
        assert!(!r.ok);
    }

    #[test]
    fn quick_snippet_returns_output() {
        let r = run_python(&json!({"code": "print(1+1)"}), None);
        assert!(r.ok, "out: {}", r.output);
        assert_eq!(r.output.trim(), "2");
    }

    #[test]
    fn drain_to_retains_only_the_capture_budget() {
        // Issue #694: the pipe reader must keep draining (so the child never
        // blocks) while retaining no more than the capture budget.
        let mut reader = std::io::Cursor::new(vec![b'x'; 1024 * 1024]);
        let (tx, rx) = mpsc::channel();
        drain_to(&mut reader, &tx, 8 * 1024);
        drop(tx);
        let kept: Vec<u8> = rx.into_iter().flatten().collect();
        assert_eq!(kept.len(), 8 * 1024);
        assert_eq!(
            reader.position(),
            1024 * 1024,
            "the source must still be drained completely"
        );
    }

    #[test]
    fn large_python_output_is_truncated_within_budget() {
        let r = run_python(&json!({"code": "print('x' * 200000)"}), None);
        assert!(r.ok, "out: {}", r.output);
        assert!(
            r.output.contains("Output truncated due to length"),
            "expected truncation notice, got {} bytes",
            r.output.len()
        );
        assert!(
            r.output.len() < MAX_OUTPUT_CHARS + 100,
            "output should stay bounded, got {} bytes",
            r.output.len()
        );
    }

    #[test]
    fn cancel_kills_child_and_descendants_quickly() {
        // Issue #547 regression, strengthened per #551 review: the snippet
        // forks a descendant that STAYS in the child's process group (no
        // setsid — a detached daemon would be outside killpg's reach by
        // POSIX contract). The liveness assert below would fail if the
        // implementation killed only the direct child instead of the
        // whole group.
        let marker = format!("aish_descendant_{}", std::process::id());
        let code = format!(
            "import os, time, sys\n\
             pid = os.fork()\n\
             if pid == 0:\n\
             \x20   with open('/tmp/{marker}', 'w') as f:\n\
             \x20       f.write(str(os.getpid()))\n\
             \x20   time.sleep(60)\n\
             \x20   os._exit(0)\n\
             time.sleep(60)\n\
             print('done')"
        );
        let _ = std::fs::remove_file(format!("/tmp/{marker}"));

        let token = std::sync::Arc::new(CancellationToken::new());
        let marker_path = std::path::PathBuf::from(format!("/tmp/{marker}"));

        let jh = {
            let token = std::sync::Arc::clone(&token);
            let marker_path = marker_path.clone();
            std::thread::spawn(move || {
                // Bound the race: cancel only after the descendant has
                // actually written its PID marker, otherwise the liveness
                // check below would vacuously pass on a missing marker
                // (issue #551 review round 2). Fail fast if the snippet
                // never even forked.
                let deadline = Instant::now() + Duration::from_secs(10);
                while !marker_path.exists() {
                    assert!(
                        Instant::now() < deadline,
                        "descendant never wrote its PID marker"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
                std::thread::sleep(Duration::from_millis(300));
                token.cancel();
            })
        };
        let started = Instant::now();
        let r = run_python(&json!({"code": code}), Some(&token));
        jh.join().unwrap();
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(5), "took {elapsed:.1?}");
        assert!(r.ok);
        assert!(r.output.contains("cancelled"), "out: {}", r.output);
        // The group member forked by the child must be gone too. Pure Rust
        // liveness probe (no shell): `kill -0 <pid>` succeeds only while
        // the process still exists.
        std::thread::sleep(Duration::from_millis(200));
        let pid_str = std::fs::read_to_string(&marker_path).unwrap_or_default();
        let descendant_alive = !pid_str.trim().is_empty()
            && std::process::Command::new("kill")
                .arg("-0")
                .arg(pid_str.trim())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        let _ = std::fs::remove_file(&marker_path);
        assert!(
            !descendant_alive,
            "group-member descendant survived cancellation — killpg must reap the whole group"
        );
    }

    #[test]
    fn long_snippet_times_out() {
        // The timeout branch formats the real elapsed time and points the
        // model at the escape hatches (issue #547; semantics per oh-my-pi's
        // timeout policy).
        let outcome = ChildOutcome {
            stdout: b"partial".to_vec(),
            stderr: Vec::new(),
            exit_code: None,
            cancelled: false,
            timed_out: true,
            elapsed: Duration::from_secs(120),
        };
        let r = finish_result(unused_child(), outcome);
        assert!(!r.ok);
        assert!(
            r.output.contains("timed out after 120s"),
            "out: {}",
            r.output
        );
        assert!(r.output.contains("timeout: 0"), "out: {}", r.output);
    }

    #[test]
    fn timeout_policy_resolution() {
        // Absent → default budget. `0` disables. Positive clamps to the
        // ceiling. Negative / non-integer error.
        let p = TimeoutPolicy::resolve(&json!({"code": "x"})).unwrap();
        assert_eq!(p.deadline, Some(Duration::from_secs(120)));

        let p = TimeoutPolicy::resolve(&json!({"timeout": 0})).unwrap();
        assert_eq!(p.deadline, None);

        let p = TimeoutPolicy::resolve(&json!({"timeout": 600})).unwrap();
        assert_eq!(p.deadline, Some(Duration::from_secs(600)));

        let p = TimeoutPolicy::resolve(&json!({"timeout": 999_999})).unwrap();
        assert_eq!(p.deadline, Some(Duration::from_secs(3600)));

        // Above i64::MAX the JSON number is a PosInt(u64): as_i64() misses
        // it, so it must still clamp (issue #551 review round 3) instead
        // of erroring.
        let p = TimeoutPolicy::resolve(&json!({"timeout": 18_446_744_073_709_551_615u64})).unwrap();
        assert_eq!(p.deadline, Some(Duration::from_secs(3600)));

        assert!(TimeoutPolicy::resolve(&json!({"timeout": -1})).is_err());
        assert!(TimeoutPolicy::resolve(&json!({"timeout": "x"})).is_err());
    }

    #[test]
    fn disabled_deadline_lets_long_sleep_complete() {
        // timeout: 0 must not kill a long task — the whole point of the
        // escape hatch. A 3s sleep finishes well within the test budget.
        let r = run_python(
            &json!({"code": "import time; time.sleep(3); print('done')", "timeout": 0}),
            None,
        );
        assert!(r.ok, "out: {}", r.output);
        assert_eq!(r.output.trim(), "done");
    }

    #[test]
    fn explicit_timeout_terminates_long_snippet() {
        // A 60s snippet with timeout: 1 must die at ~1s, not run to
        // completion (default-budget path exercised via explicit value).
        let started = Instant::now();
        let r = run_python(
            &json!({"code": "import time; time.sleep(60); print('done')", "timeout": 1}),
            None,
        );
        let elapsed = started.elapsed();
        assert!(!r.ok);
        assert!(elapsed < Duration::from_secs(10), "took {elapsed:.1?}");
        assert!(r.output.contains("timed out after 1s"), "out: {}", r.output);
    }

    /// A finished `sleep 0` child for finish_result tests.
    fn unused_child() -> Child {
        Command::new("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn true")
    }
}
