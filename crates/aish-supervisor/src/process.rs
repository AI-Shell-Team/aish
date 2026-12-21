//! Signalling a worker's whole process group and running bounded shell probes.
//!
//! A worker is spawned in a group of its own (`Command::process_group(0)`), so
//! its pid is also its pgid. Killing the pid alone is not enough: a worker that
//! runs a shell command, a `node` shim or an agent launcher leaves children
//! behind, and those grandchildren keep spending tokens while the board says the
//! ticket is stopped. Observed exactly that way: the direct child died, the
//! `sleep` underneath it did not, and a stop looked like a no-op.
//!
//! One function, one rule: the group is what a stop signals.
//!
//! Every worker in this workspace is spawned with `.process_group(0)`, so `pid`
//! is both the child and its group. That is what makes this safe to call from
//! the supervisor: the group contains the worker and nothing else.

/// Kill the process group whose id is `pid`.
///
/// Best effort by design: `ESRCH` means the group is already gone, which is the
/// state the caller wanted. `pid == 0` (our own group) and our own pid are
/// refused, because a caller that passed the wrong number would otherwise take
/// the supervisor down with the worker.
pub fn kill_group(pid: u32) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    // SAFETY: `killpg` looks a group up by id and sends a signal; it has no
    // memory safety surface, and a group that no longer exists is an error we
    // deliberately ignore.
    unsafe {
        libc::killpg(pid as libc::pid_t, libc::SIGKILL);
    }
}

/// Why a bounded shell command stopped before exiting on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellAbort {
    Cancelled,
    TimedOut,
}

/// Result of one bounded `/bin/sh -c` execution.
#[derive(Debug)]
pub struct ShellRun {
    pub status: Option<std::process::ExitStatus>,
    pub stdout: String,
    pub stderr: String,
    pub aborted: Option<ShellAbort>,
    /// Whether stdout produced bytes beyond `max_output` that were discarded.
    pub stdout_truncated: bool,
}

/// Run one literal shell command in its own process group, with a deadline,
/// optional cancellation and bounded retained output (per stream).
///
/// Both direct-command tickets and custom watch probes share this runner so
/// process-group cleanup, pipe draining and timeout semantics cannot drift.
pub fn run_shell_command(
    command: &str,
    cwd: &std::path::Path,
    timeout: std::time::Duration,
    max_output: usize,
    capture_stderr: bool,
    cancelled: impl Fn() -> bool,
) -> std::io::Result<ShellRun> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn drain<R: Read + Send + 'static>(
        mut reader: R,
        max_output: usize,
    ) -> mpsc::Receiver<(String, bool)> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let mut truncated = false;
            let mut chunk = [0u8; 1024];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let room = max_output.saturating_sub(out.len());
                        if room > 0 {
                            out.extend_from_slice(&chunk[..room.min(n)]);
                        }
                        if n > room {
                            truncated = true;
                        }
                    }
                }
            }
            let _ = tx.send((String::from_utf8_lossy(&out).trim().to_string(), truncated));
        });
        rx
    }
    fn finish(rx: Option<mpsc::Receiver<(String, bool)>>) -> (String, bool) {
        rx.and_then(|rx| rx.recv_timeout(Duration::from_millis(250)).ok())
            .unwrap_or_default()
    }

    if cancelled() {
        return Ok(ShellRun {
            status: None,
            stdout: String::new(),
            stderr: String::new(),
            aborted: Some(ShellAbort::Cancelled),
            stdout_truncated: false,
        });
    }

    let mut command_builder = std::process::Command::new("/bin/sh");
    command_builder
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if capture_stderr {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .process_group(0)
        .current_dir(cwd);
    let mut child = command_builder.spawn()?;
    let stdout = child.stdout.take().map(|pipe| drain(pipe, max_output));
    let stderr = child.stderr.take().map(|pipe| drain(pipe, max_output));

    let deadline = Instant::now() + timeout;
    let mut aborted = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // The shell may have left background children holding the
                // stdout pipe open; close the group before draining so probes
                // get their output and no descendants survive the run.
                kill_group(child.id());
                break Some(status);
            }
            Ok(None) if cancelled() => {
                kill_group(child.id());
                let _ = child.wait();
                aborted = Some(ShellAbort::Cancelled);
                break None;
            }
            Ok(None) if Instant::now() >= deadline => {
                kill_group(child.id());
                let _ = child.wait();
                aborted = Some(ShellAbort::TimedOut);
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                kill_group(child.id());
                let _ = child.wait();
                return Err(error);
            }
        }
    };
    let (stdout, stdout_truncated) = finish(stdout);
    let (stderr, _) = finish(stderr);
    Ok(ShellRun {
        status,
        stdout,
        stderr,
        aborted,
        stdout_truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn run(command: &str, max_output: usize) -> ShellRun {
        run_shell_command(
            command,
            std::path::Path::new("/"),
            Duration::from_secs(5),
            max_output,
            false,
            || false,
        )
        .expect("shell runs")
    }

    #[test]
    fn stdout_truncation_is_reported_only_when_bytes_are_dropped() {
        let exact = run("printf '1234'", 4);
        assert_eq!(exact.stdout, "1234");
        assert!(
            !exact.stdout_truncated,
            "output at the cap is not truncated"
        );

        let over = run("printf '1234567890'", 4);
        assert_eq!(over.stdout, "1234");
        assert!(over.stdout_truncated, "output past the cap is truncated");

        let empty_cap = run("printf 'x'", 0);
        assert!(empty_cap.stdout.is_empty());
        assert!(empty_cap.stdout_truncated);
    }
}
