use std::io::{self, BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Environment variable overriding the remote aish binary path.
const REMOTE_BIN_ENV: &str = "AISH_REMOTE_BIN";

/// Candidate paths probed on the remote host when `AISH_REMOTE_BIN` is unset.
const REMOTE_BIN_CANDIDATES: &[&str] = &["/usr/local/bin/aish", "/usr/bin/aish"];

/// POSIX-shell quote a single argument (single-quote wrapping, with the
/// classic embedded-quote dance). Keeps arguments with spaces, quotes or
/// `$` expansions intact across the ssh boundary.
/// OpenSSH >= 7.6 only. Old clients (e.g. UOS with OpenSSH 7.4) reject
/// `-o StrictHostKeyChecking=accept-new` outright, breaking every call.
/// Probe once and cache.
pub(super) trait CommandWhen {
    fn when(&mut self, cond: bool, f: impl FnOnce(&mut Self) -> &mut Self) -> &mut Self;
}
impl CommandWhen for std::process::Command {
    fn when(&mut self, cond: bool, f: impl FnOnce(&mut Self) -> &mut Self) -> &mut Self {
        if cond {
            f(self);
        }
        self
    }
}

pub(super) fn accept_new_supported() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        std::process::Command::new("ssh")
            .args(["-G", "-o", "StrictHostKeyChecking=accept-new", "probe"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

pub(super) fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_alphanumeric() || "-_./=:,@+".contains(c))
    {
        return arg.to_string(); // safe to pass through bare
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// A live ssh child process whose stdin/stdout carry the frame stream.
pub struct SshChannel {
    child: Child,
}

impl SshChannel {
    /// Spawn `ssh <host> -- <remote aish invocation>` with piped stdio.
    /// stderr is inherited so ssh errors stay visible.
    pub fn spawn(host: &str, remote_args: &[String]) -> Result<Self, String> {
        Self::spawn_with_password(host, remote_args, crate::remote_hosts::env_password())
    }

    /// Same as `spawn`, but with an explicit per-call password (diagnosis
    /// fan-out passes each host's own credential; avoids the shared process
    /// env when workers run concurrently).
    pub fn spawn_with_password(
        host: &str,
        remote_args: &[String],
        password: Option<String>,
    ) -> Result<Self, String> {
        // Password auth: when a password is available, wrap the ssh
        // invocation in sshpass so the connection completes without keys and
        // without an interactive prompt. BatchMode stays on inside sshpass
        // so a wrong password fails fast instead of hanging.
        let mut cmd = match &password {
            Some(_) => Command::new("sshpass"),
            None => Command::new("ssh"),
        };
        if password.is_some() {
            cmd.arg("-e").arg("ssh"); // -e: read password from SSHPASS env
        }
        // Auth policy per credential type (review fix: BatchMode=yes is
        // incompatible with sshpass — BatchMode suppresses the password
        // prompt, so sshpass has nothing to inject and password-only hosts
        // always fail with "Permission denied").
        //
        // - key path (no password): BatchMode=yes fails fast instead of
        //   prompting when no usable key exists.
        // - password path: cap the prompt count at 1 so a wrong password
        //   fails quickly; the remote command still runs without a TTY,
        //   keeping stdio a clean frame channel. ServerAliveInterval
        //   detects dead peers quickly.
        match &password {
            None => {
                cmd.arg("-o").arg("BatchMode=yes");
            }
            Some(_) => {
                cmd.arg("-o").arg("NumberOfPasswordPrompts=1");
                cmd.arg("-o").arg("ConnectTimeout=5");
            }
        }
        cmd.when(accept_new_supported(), |c| {
            c.arg("-o").arg("StrictHostKeyChecking=accept-new")
        })
        .arg("-o")
        .arg("ServerAliveInterval=10")
        .arg("-o")
        .arg("ServerAliveCountMax=3")
        .arg("--")
        .arg(host)
        // ssh joins remote_args with spaces into one remote shell string,
        // so any argument containing spaces must be shell-quoted here.
        .args(remote_args.iter().map(|a| shell_quote(a)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

        // sshpass -e reads the password from SSHPASS in the child env.
        if let Some(pw) = password {
            cmd.env("SSHPASS", pw);
        }
        let child = cmd.spawn().map_err(|e| format!("ssh spawn failed: {e}"))?;
        Ok(Self { child })
    }

    /// Split the channel into buffered stdout reader + stdin handle for
    /// concurrent frame read/write.
    pub fn split(
        &mut self,
    ) -> Result<
        (
            BufReader<std::process::ChildStdout>,
            std::process::ChildStdin,
        ),
        String,
    > {
        let stdout = self
            .child
            .stdout
            .take()
            .ok_or_else(|| "ssh stdout not piped".to_string())?;
        let stdin = self
            .child
            .stdin
            .take()
            .ok_or_else(|| "ssh stdin not piped".to_string())?;
        Ok((BufReader::new(stdout), stdin))
    }

    /// Wait for the ssh process to exit, returning its status code.
    /// Exit code 255 is ssh's own error (auth failure, unreachable host,
    /// refused connection) — never a remote command outcome.
    pub fn wait(&mut self) -> Result<Option<i32>, String> {
        match self.child.wait() {
            Ok(status) => Ok(status.code()),
            Err(e) => Err(format!("ssh wait failed: {e}")),
        }
    }

    /// Wait for exit and map failure to an error. Exit code 255 means ssh
    /// itself failed (bad credentials, unreachable host); the remote command
    /// cannot have produced valid output in that case. Non-255 nonzero codes
    /// come from the remote command and are reported verbatim.
    pub fn wait_ok(&mut self) -> Result<(), String> {
        match self.wait()? {
            None => Err("ssh terminated by signal".to_string()),
            Some(255) => Err(
                "ssh connection failed (exit 255: authentication error, host unreachable, or connection refused)"
                    .to_string(),
            ),
            Some(code) if code != 0 => Err(format!("ssh remote command exited with {code}")),
            Some(_) => Ok(()),
        }
    }

    /// Kill the ssh child process (used on timeout).
    pub fn kill(&mut self) {
        let _ = self.child.kill();
    }
}

/// Run a remote aish subcommand and collect its stdout lines as JSON values.
/// Used by list-style remote queries (sessions, events, diagnose results).
/// When `timeout` is set, the ssh child is killed if it outlives the budget.
/// Map the first `--remote-*` flag in remote args to its canonical action
/// name (must stay in sync with `agent_action_name`).
pub fn agent_action_from_args(remote_args: &[String]) -> &'static str {
    for a in remote_args {
        match a.as_str() {
            "--remote-sessions" => return "sessions.list",
            "--remote-attach" => return "session.attach",
            "--remote-policy-show" => return "policy.show",
            "--remote-policy-install" | "--remote-policy-install-stdin" => return "policy.install",
            "--remote-session-rename" => return "session.rename",
            "--remote-session-kill" => return "session.kill",
            "--remote-session-replay" => return "session.replay",
            "--remote-audit-events" => return "audit.events",
            "--remote-diagnose" => return "diagnose.run",
            _ => {}
        }
    }
    "unknown"
}

pub(crate) fn ssh_json_lines(
    host: &str,
    remote_args: &[String],
    timeout: Option<Duration>,
) -> Result<Vec<serde_json::Value>, String> {
    ssh_json_lines_with_password(
        host,
        remote_args,
        timeout,
        crate::remote_hosts::env_password(),
    )
    .map_err(|err| err.to_string())
}

/// `ssh_json_lines` with an explicit per-call password (diagnosis fan-out
/// passes each host's own credential instead of the shared process env).
pub(crate) fn ssh_json_lines_with_password(
    host: &str,
    remote_args: &[String],
    timeout: Option<Duration>,
    password: Option<String>,
) -> io::Result<Vec<serde_json::Value>> {
    let mut ch =
        SshChannel::spawn_with_password(host, remote_args, password).map_err(io::Error::other)?;
    let (reader, mut stdin) = ch.split().map_err(io::Error::other)?;
    // Operator identity: when the target enforces trust, the first stdin
    // line is the signed challenge response. Harmless in open mode.
    let action = agent_action_from_args(remote_args);
    if action != "unknown" {
        match crate::remote_identity::identity_request_json(action) {
            Ok(identity) => {
                use std::io::Write;
                if let Err(e) = writeln!(stdin, "{identity}") {
                    eprintln!("[identity] write to ssh stdin failed: {e}");
                }
                let _ = stdin.flush();
            }
            Err(e) => eprintln!("[identity] cannot sign challenge: {e}"),
        }
    }
    drop(stdin); // signal EOF so the remote command finishes

    // Parse lines on a detached thread that owns the reader; the parent
    // polls with a deadline and kills the ssh child on timeout, which
    // unblocks the blocking read. The thread must not be joined on the
    // timeout path: the remote side may keep stdout open past the kill.
    let host_owned = host.to_string();
    let deadline = timeout.map(|d| Instant::now() + d);
    let mut timed_out = false;
    let values = {
        let worker = std::thread::spawn(move || -> Vec<serde_json::Value> {
            let mut values = Vec::new();
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<serde_json::Value>(trimmed) {
                    Ok(v) => values.push(v),
                    // Non-JSON lines (banner, warnings) are surfaced verbatim.
                    Err(_) => eprintln!("[remote {}] {}", host_owned, line),
                }
            }
            values
        });
        loop {
            if worker.is_finished() {
                break worker.join().unwrap_or_default();
            }
            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    timed_out = true;
                    break Vec::new();
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    if timed_out {
        ch.kill();
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("ssh timed out after {:?}", timeout.unwrap_or_default()),
        ));
    }
    // An empty stdout with a failed ssh (auth rejection, unreachable host)
    // must surface as an error, not as "no sessions".
    ch.wait_ok().map_err(io::Error::other)?;
    Ok(values)
}

/// Probe that the remote host has a usable aish binary. Returns the resolved
/// path on success. `AISH_REMOTE_BIN` (if set) wins without probing.
pub(crate) fn probe_remote_bin(host: &str) -> Result<String, String> {
    probe_remote_bin_with_override(host, None)
}

/// `override_bin`（来自 host alias 配置）优先于环境变量与候选路径探测。
pub(crate) fn probe_remote_bin_with_override(
    host: &str,
    override_bin: Option<&str>,
) -> Result<String, String> {
    probe_remote_bin_full(host, override_bin, crate::remote_hosts::env_password())
}

/// Password-aware variant: a password-only host with no binary override
/// still needs working ssh credentials for the probe calls themselves.
pub(crate) fn probe_remote_bin_full(
    host: &str,
    override_bin: Option<&str>,
    password: Option<String>,
) -> Result<String, String> {
    if let Some(bin) = override_bin {
        if !bin.is_empty() {
            return Ok(bin.to_string());
        }
    }
    if let Ok(path) = std::env::var(REMOTE_BIN_ENV) {
        if !path.is_empty() {
            return Ok(path);
        }
    }
    // Try each candidate path; the first that exists and is executable wins.
    // The caller's per-host password wins; env is the fallback. Resolved
    // once here (not per-iteration) and borrowed for the whole loop.
    let password = password.or_else(crate::remote_hosts::env_password);
    for candidate in REMOTE_BIN_CANDIDATES {
        // sshpass wrapper when a password is configured (same policy as
        // SshChannel::spawn).
        let mut probe_cmd = match &password {
            Some(_) => Command::new("sshpass"),
            None => Command::new("ssh"),
        };
        if password.is_some() {
            probe_cmd.arg("-e").arg("ssh");
        }
        // Same auth policy as SshChannel::spawn (review fix): BatchMode
        // suppresses the password prompt sshpass needs to inject into, so
        // password hosts use a capped prompt count instead.
        match &password {
            None => {
                probe_cmd.arg("-o").arg("BatchMode=yes");
            }
            Some(_) => {
                probe_cmd.arg("-o").arg("NumberOfPasswordPrompts=1");
            }
        }
        let output = probe_cmd
            .when(accept_new_supported(), |c| {
                c.arg("-o").arg("StrictHostKeyChecking=accept-new")
            })
            .arg("-o")
            .arg("ConnectTimeout=5")
            .arg("--")
            .arg(host)
            .arg("test")
            .arg("-x")
            .arg(candidate);
        let output = if let Some(pw) = &password {
            output.env("SSHPASS", pw).output()
        } else {
            output.output()
        };
        if let Ok(out) = output {
            if out.status.success() {
                return Ok(candidate.to_string());
            }
        }
    }
    Err(format!(
        "no usable aish binary found on {host} (checked {}).\n\
         Fix: install aish on {host} into one of those paths, or set\n\
         {REMOTE_BIN_ENV}=<remote path>, or add the host with\n\
         'aish remote host add <alias> {host} --remote-bin <path>'",
        REMOTE_BIN_CANDIDATES.join(", ")
    ))
}

/// Run a remote command and collect plain stdout lines (no JSON parsing).
pub(super) fn ssh_raw_lines(host: &str, remote_args: &[String]) -> Result<Vec<String>, String> {
    let mut ch = SshChannel::spawn(host, remote_args)?;
    let (reader, stdin) = ch.split()?;
    drop(stdin);
    let lines = reader
        .lines()
        .collect::<Result<Vec<String>, _>>()
        .map_err(|e| format!("ssh read failed: {e}"))?;
    ch.wait_ok()?;
    Ok(lines)
}

#[cfg(test)]
mod shell_quote_tests {
    use super::shell_quote;

    #[test]
    fn bare_tokens_pass_through() {
        assert_eq!(shell_quote("/usr/local/bin/aish"), "/usr/local/bin/aish");
        assert_eq!(shell_quote("--remote-sessions"), "--remote-sessions");
        assert_eq!(shell_quote("user@host"), "user@host");
    }

    #[test]
    fn spaces_are_quoted() {
        let q = shell_quote("uuid-1 web-1");
        assert_eq!(q, "'uuid-1 web-1'");
        // And the quoted form round-trips through a split on spaces when the
        // remote shell parses it back as one word.
        assert!(q.contains(' '));
        assert!(q.starts_with('\''));
    }

    #[test]
    fn embedded_quotes_are_escaped() {
        let q = shell_quote("it's");
        assert_eq!(q, "'it'\\''s'");
    }

    #[test]
    fn dollar_and_semicolon_are_quoted() {
        assert!(shell_quote("$HOME").starts_with('\''));
        assert!(shell_quote("a;b").starts_with('\''));
    }
}
