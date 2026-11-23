//! External coding agents the supervisor can dispatch a ticket to.
//!
//! The supervisor does not do the work itself: it decides *what* must happen
//! and then hands the ticket to a worker. The cheapest worker is aish's own
//! model loop; when a ticket is too large for that, or when aish's loop fails,
//! the ticket escalates to a coding agent already installed on this machine.
//!
//! Only agents that can run headless are listed. An interactive TUI cannot be
//! driven by a supervisor: it would take the terminal over, which is exactly
//! what the fullscreen panel must never allow.
//!
//! Everything here is a plain `Command` against the filesystem, so a test can
//! point `PATH` at a stub and observe the argv an agent would receive.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A coding agent that can be driven without a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Agent {
    /// aish's own model loop. Always available: it needs no binary.
    Aish,
    /// `claude -p` (Claude Code).
    Claude,
    /// `codex exec` (OpenAI Codex CLI).
    Codex,
    /// `omp -p` (oh-my-pi).
    Omp,
    /// `opencode run`.
    Opencode,
    /// `pi -p`.
    Pi,
    /// `aish --exec`: this program, run as a child process.
    ///
    /// Not in [`Agent::EXTERNAL`]: it needs no probe, because it is always
    /// present. It is the fallback that makes a fresh machine — nothing but
    /// aish installed — still supervisable.
    AishExec,
}

impl Agent {
    /// Every agent, cheapest first. This is the escalation order.
    ///
    /// Ends with [`Agent::AishExec`] so the ladder always has a rung a fresh
    /// machine can stand on.
    pub const ALL: [Agent; 7] = [
        Agent::Aish,
        Agent::Claude,
        Agent::Codex,
        Agent::Omp,
        Agent::Opencode,
        Agent::Pi,
        Agent::AishExec,
    ];

    /// The external agents, in escalation order. [`Agent::Aish`] and
    /// [`Agent::AishExec`] are excluded: neither is discovered on `PATH`.
    pub const EXTERNAL: [Agent; 5] = [
        Agent::Claude,
        Agent::Codex,
        Agent::Omp,
        Agent::Opencode,
        Agent::Pi,
    ];

    /// The program to look for on `PATH`.
    ///
    /// `None` for [`Agent::Aish`], which is this process.
    pub fn binary(self) -> Option<&'static str> {
        match self {
            Agent::Aish | Agent::AishExec => None,
            Agent::Claude => Some("claude"),
            Agent::Codex => Some("codex"),
            Agent::Omp => Some("omp"),
            Agent::Opencode => Some("opencode"),
            Agent::Pi => Some("pi"),
        }
    }

    /// The name shown on the panel.
    pub fn label(self) -> &'static str {
        match self {
            Agent::Aish => "aish",
            Agent::AishExec => "aish-exec",
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Omp => "omp",
            Agent::Opencode => "opencode",
            Agent::Pi => "pi",
        }
    }

    /// Whether this agent is aish itself, run as a subprocess.
    ///
    /// A supervisor can always dispatch to `aish --exec`: it is the binary that
    /// is already running, and on a fresh machine it is the only coding agent
    /// there is. It is not listed in [`Agent::EXTERNAL`] because it needs no
    /// probe — but unlike [`Agent::Aish`] it does run as a child process, which
    /// is what makes it usable from a pass that cannot borrow the shell's
    /// session.
    pub fn self_executable() -> Option<PathBuf> {
        std::env::current_exe().ok()
    }

    /// The argv that asks this agent to do `prompt` in `dir`, headless.
    ///
    /// Every agent has a different spelling of "run this and exit"; the shapes
    /// were taken from each program's own `--help`, not guessed. Where an agent
    /// has no directory flag the caller sets the child's working directory
    /// instead (see [`invoke`]).
    pub fn argv(self, prompt: &str, dir: &Path) -> Vec<String> {
        let prompt = prompt.to_string();
        match self {
            // Never invoked as a subprocess; the caller runs its own loop.
            Agent::Aish => Vec::new(),
            Agent::AishExec => vec![
                "--exec".into(),
                prompt,
                "--exec-cwd".into(),
                dir.display().to_string(),
            ],
            Agent::Claude => vec!["-p".into(), prompt],
            Agent::Codex => vec![
                "exec".into(),
                "--skip-git-repo-check".into(),
                "-C".into(),
                dir.display().to_string(),
                prompt,
            ],
            Agent::Omp => vec![
                "-p".into(),
                "--cwd".into(),
                dir.display().to_string(),
                prompt,
            ],
            Agent::Opencode => vec!["run".into(), prompt],
            Agent::Pi => vec!["-p".into(), prompt],
        }
    }
}

/// What a probe found for one agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Availability {
    /// Which agent.
    pub agent: Agent,
    /// The resolved program, when it was found.
    pub path: Option<PathBuf>,
}

impl Availability {
    /// Whether the agent can be invoked.
    pub fn available(&self) -> bool {
        self.path.is_some()
    }
}

/// Find an executable by name on `PATH`.
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    which_in(name, &path)
}

/// Find an executable by name in an explicit search path.
///
/// Takes the path as an argument rather than reading the environment so that a
/// test can look in a temporary directory without mutating global state — two
/// tests setting `PATH` at once would see each other's directories.
///
/// A file is executable if any execute bit is set. Symlinks are followed, which
/// matters because package managers install agents as symlinks.
pub fn which_in(name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    for dir in std::env::split_paths(path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    // `metadata` follows symlinks, so a link to a real binary counts.
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// Probe every external agent once on `PATH`.
pub fn probe() -> Vec<Availability> {
    match std::env::var_os("PATH") {
        Some(path) => probe_in(&path),
        None => probe_in(std::ffi::OsStr::new("")),
    }
}

/// Probe every external agent in an explicit search path.
///
/// Returned in escalation order, so the caller can take the first available.
pub fn probe_in(path: &std::ffi::OsStr) -> Vec<Availability> {
    Agent::EXTERNAL
        .iter()
        .map(|&agent| Availability {
            agent,
            path: agent.binary().and_then(|name| which_in(name, path)),
        })
        .collect()
}

/// The first external agent that is installed, if any.
pub fn first_available() -> Option<Availability> {
    probe().into_iter().find(Availability::available)
}

/// Why an external agent produced no usable answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// No such binary on `PATH` (it went away after the probe).
    NotInstalled,
    /// The program could not be started at all.
    Spawn(String),
    /// It ran longer than the budget and was killed.
    Timeout(Duration),
    /// It exited non-zero.
    Exited {
        /// The exit code, or `None` when a signal killed it.
        code: Option<i32>,
        /// The tail of its stderr, which is where these tools explain refusal.
        stderr: String,
    },
    /// It exited cleanly but said nothing.
    Empty,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::NotInstalled => write!(f, "not installed"),
            Failure::Spawn(err) => write!(f, "could not start: {err}"),
            Failure::Timeout(budget) => write!(f, "no answer within {}s", budget.as_secs()),
            Failure::Exited { code, stderr } => {
                write!(f, "exited {code:?}")?;
                if !stderr.is_empty() {
                    write!(f, ": {stderr}")?;
                }
                Ok(())
            }
            Failure::Empty => write!(f, "exited without an answer"),
        }
    }
}

/// Run one external agent headless and return its answer.
///
/// The caller passes the program the probe resolved (or a stub); the name is not
/// looked up on `PATH` again, because `PATH` is process-global and could have
/// changed since the probe.
///
/// Output goes to a file rather than a pipe: these tools can print megabytes of
/// progress, and a pipe nobody drains would block the child forever.
pub fn invoke_program(
    program: &Path,
    agent: Agent,
    prompt: &str,
    dir: &Path,
    budget: Duration,
) -> Result<String, Failure> {
    let argv = agent.argv(prompt, dir);
    let log_path = dir.join(format!(".aish-{}.log", agent.label()));
    let log = std::fs::File::create(&log_path).map_err(|err| Failure::Spawn(err.to_string()))?;
    let log_err = log
        .try_clone()
        .map_err(|err| Failure::Spawn(err.to_string()))?;

    let mut child = Command::new(program)
        .args(&argv)
        .current_dir(dir)
        // The agent must not inherit aish's own environment markers; a nested
        // agent that thinks it is inside itself may refuse to start.
        .env_remove("AISH_SUPERVISOR_WORK_ROOT")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .spawn()
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => Failure::NotInstalled,
            _ => Failure::Spawn(err.to_string()),
        })?;

    let deadline = Instant::now() + budget;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Failure::Timeout(budget));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => return Err(Failure::Spawn(err.to_string())),
        }
    };

    let raw = std::fs::read_to_string(&log_path).unwrap_or_default();
    let _ = std::fs::remove_file(&log_path);
    if !status.success() {
        return Err(Failure::Exited {
            code: status.code(),
            // Both streams land in one file, and these tools echo the prompt
            // they were given. A diagnostic built from the whole file would
            // quote the ticket back at the person instead of saying what went
            // wrong, so the error lines are picked out.
            stderr: diagnostic(&clean(&raw), prompt),
        });
    }
    let answer = answer_of(&raw);
    if answer.is_empty() {
        return Err(Failure::Empty);
    }
    Ok(answer)
}

/// Reduce a captured stream to the text the operator would have seen.
///
/// These tools believe they are writing to a terminal: they colour their output,
/// redraw progress lines with `\r`, and erase those lines with `ESC[K`. A naive
/// "delete every escape and every `\r`" mangles the result — it keeps the stale
/// text a redraw was meant to replace. So the few sequences with a visible
/// effect are simulated on a line buffer instead: `\r` returns to column 0,
/// `ESC[K` clears from the cursor to the end of the line.
pub fn clean(raw: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    // Where the next character goes. Kept equal to `line.chars().count()`
    // unless a `\r` moved it back.
    let mut cursor = 0usize;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.next() {
                Some('[') => {
                    let mut params = String::new();
                    let mut final_byte = None;
                    for inner in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&inner) {
                            final_byte = Some(inner);
                            break;
                        }
                        params.push(inner);
                    }
                    // `ESC[K`, `ESC[0K`, `ESC[2K`: erase from the cursor on.
                    if final_byte == Some('K') && matches!(params.trim_start_matches('0'), "" | "2")
                    {
                        let keep: String = line.chars().take(cursor).collect();
                        line = keep;
                    }
                }
                // OSC: a title or hyperlink, terminated by BEL or ST.
                Some(']') => {
                    while let Some(inner) = chars.next() {
                        if inner == '\x07' {
                            break;
                        }
                        if inner == '\x1b' {
                            chars.next();
                            break;
                        }
                    }
                }
                // Any other two-byte escape carries no text.
                Some(_) | None => {}
            },
            '\r' => cursor = 0,
            '\n' => {
                lines.push(std::mem::take(&mut line));
                cursor = 0;
            }
            _ => {
                let mut collected: Vec<char> = line.chars().collect();
                if cursor < collected.len() {
                    collected[cursor] = ch;
                } else {
                    while collected.len() < cursor {
                        collected.push(' ');
                    }
                    collected.push(ch);
                }
                cursor += 1;
                line = collected.into_iter().collect();
            }
        }
    }
    lines.push(line);
    lines
        .into_iter()
        .map(|one| one.trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// The lines of a failed run that explain the failure.
///
/// Tools like `codex` echo `user <prompt>` and then a warning or an error. The
/// prompt echo is dropped (the person already knows what they asked), warnings
/// are dropped (they are about model metadata, not about this run), and the
/// remaining lines are joined. Empty when nothing explains it, which the
/// caller shows as a bare exit code.
pub fn diagnostic(text: &str, prompt: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("user ") && line.contains(prompt.trim()) {
            continue;
        }
        if lower.starts_with("warning:") {
            continue;
        }
        kept.push(line);
    }
    if kept.is_empty() {
        return String::new();
    }
    // Prefer the line that reads like an error; fall back to the last one.
    let errorish = kept.iter().rev().find(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("error")
            || lower.contains("denied")
            || lower.contains("not logged in")
            || lower.contains("unauthorized")
            || lower.contains("failed")
            || lower.contains("refused")
    });
    let chosen = errorish
        .copied()
        .unwrap_or_else(|| *kept.last().unwrap_or(&""));
    tail(chosen, 300)
}

/// The last non-empty line, after cleaning.
///
/// Every one of these tools streams progress before its answer, so the answer
/// is the final thing it says.
fn tail(text: &str, max: usize) -> String {
    let one = text.replace('\n', " ");
    let one = one.trim();
    if one.chars().count() <= max {
        return one.to_string();
    }
    let skipped = one.chars().count() - max;
    one.chars().skip(skipped).collect::<String>()
}

/// The answer inside a captured stream.
///
/// Agents print progress such as `Working...` first; the answer is the last
/// non-empty line. A tool that prints its answer over several lines keeps them
/// all: only leading progress is dropped.
pub fn answer_of(raw: &str) -> String {
    let cleaned = clean(raw);
    let lines: Vec<&str> = cleaned
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    // Drop known progress banners that some agents print before answering.
    let body: Vec<&&str> = lines.iter().filter(|line| !is_progress(line)).collect();
    match body.len() {
        0 => String::new(),
        1 => (*body[0]).to_string(),
        _ => body
            .iter()
            .map(|line| **line)
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// Whether a line is a progress banner rather than part of the answer.
fn is_progress(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "working..." | "working…" | "thinking..." | "thinking…" | "loading..."
    ) || lower.starts_with("working...")
        || lower.starts_with("thinking...")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn stub(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn aish_has_no_binary_and_no_argv() {
        // aish is this process: dispatching "to aish" must never spawn anything.
        assert!(Agent::Aish.binary().is_none());
        assert!(Agent::Aish.argv("do it", Path::new("/tmp")).is_empty());
    }

    #[test]
    fn every_external_agent_runs_headless() {
        // The regression this guards: an interactive invocation would take the
        // terminal from the panel. Each of these must ask for a one-shot run.
        let dir = Path::new("/work");
        assert!(Agent::Claude.argv("p", dir).contains(&"-p".to_string()));
        assert_eq!(Agent::Codex.argv("p", dir)[0], "exec");
        assert!(Agent::Omp.argv("p", dir).contains(&"-p".to_string()));
        assert_eq!(Agent::Opencode.argv("p", dir)[0], "run");
        assert!(Agent::Pi.argv("p", dir).contains(&"-p".to_string()));
        for agent in Agent::EXTERNAL {
            assert!(
                agent.argv("p", dir).iter().any(|arg| arg == "p"),
                "{agent:?} must carry the prompt"
            );
        }
    }

    #[test]
    fn agents_with_a_directory_flag_receive_the_ticket_directory() {
        let dir = Path::new("/work/tk-1");
        assert!(Agent::Codex
            .argv("p", dir)
            .contains(&"/work/tk-1".to_string()));
        assert!(Agent::Omp
            .argv("p", dir)
            .contains(&"/work/tk-1".to_string()));
        // Agents without one rely on the child's cwd, set by `invoke`.
        assert!(!Agent::Claude
            .argv("p", dir)
            .iter()
            .any(|a| a.contains("/work")));
    }

    #[test]
    fn probe_reports_what_is_installed() {
        let tmp = tempfile::tempdir().unwrap();
        stub(tmp.path(), "codex", "#!/bin/sh\nexit 0\n");
        let found = probe_in(tmp.path().as_os_str());

        let codex = found.iter().find(|one| one.agent == Agent::Codex).unwrap();
        assert!(codex.available(), "codex stub is on PATH");
        let claude = found.iter().find(|one| one.agent == Agent::Claude).unwrap();
        assert!(!claude.available(), "nothing else is on PATH");
        // Order is the escalation order, so a caller can take the first.
        assert_eq!(
            found.iter().map(|one| one.agent).collect::<Vec<_>>(),
            Agent::EXTERNAL.to_vec()
        );
    }

    #[test]
    fn a_non_executable_file_is_not_an_agent() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("claude"), "not a program").unwrap();
        // A file without an execute bit is not runnable, so it must not be
        // offered as an agent.
        assert!(which_in("claude", tmp.path().as_os_str()).is_none());
    }

    #[test]
    fn clean_simulates_redraws_instead_of_deleting_them() {
        // `\x1b[2K` erases the line, then `done` is written over it; the
        // operator only ever saw `done`.
        // `OK` with colour, then a progress line erased by `ESC[2K` and
        // rewritten as `done`: only `OK` and `done` were ever on screen.
        let raw = "\x1b[1;32mOK\x1b[0m\r\nprogress\r\x1b[2Kdone\n";
        assert_eq!(clean(raw), "OK\ndone");
    }

    #[test]
    fn answer_skips_the_progress_banner() {
        // This is what `omp -p` really prints.
        assert_eq!(answer_of("Working...\nEXTAGENT\n"), "EXTAGENT");
        assert_eq!(answer_of("thinking...\nthe answer\n"), "the answer");
    }

    #[test]
    fn answer_keeps_a_multi_line_result() {
        assert_eq!(
            answer_of("Working...\nline one\nline two\n"),
            "line one\nline two"
        );
    }

    #[test]
    fn an_invoked_agent_answers_from_its_own_directory() {
        // End to end against a stub: argv shape, cwd, capture and cleanup.
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("ticket");
        std::fs::create_dir_all(&work).unwrap();
        let program = stub(
            tmp.path(),
            "claude",
            "#!/bin/sh\nprintf 'pwd: '; pwd\nprintf 'args: %s\\n' \"$*\"\n",
        );
        let answer = invoke_program(
            &program,
            Agent::Claude,
            "do the thing",
            &work,
            Duration::from_secs(10),
        );

        let answer = answer.expect("stub answers");
        assert!(
            answer.contains(&format!("pwd: {}", work.display())),
            "{answer}"
        );
        assert!(answer.contains("do the thing"), "{answer}");
        assert!(
            !work.join(".aish-claude.log").exists(),
            "the log must not be left behind"
        );
    }

    #[test]
    fn a_diagnostic_quotes_the_error_not_the_prompt_echo() {
        // What `codex exec` really printed on a logged-out machine.
        let raw = "db2-b456 -------- user refactor the whole module and migrate every call site \
warning: Model metadata for `deepseek-v4.1-flash-1017` not found. Defaulting to fallback metadata
Error: not logged in. Run `codex login` first.";
        let prompt = "refactor the whole module and migrate every call site";
        let said = diagnostic(&clean(raw), prompt);
        assert!(said.contains("not logged in"), "{said:?}");
        assert!(!said.contains("refactor the whole module"), "{said:?}");
        assert!(!said.contains("Model metadata"), "{said:?}");
    }

    #[test]
    fn a_diagnostic_with_nothing_to_say_is_empty() {
        // An exit with no explanation must not invent one.
        assert_eq!(diagnostic("", "do it"), "");
        assert_eq!(
            diagnostic(
                "warning: something
",
                "do it"
            ),
            ""
        );
    }

    #[test]
    fn a_refusing_agent_reports_its_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let program = stub(
            tmp.path(),
            "codex",
            "#!/bin/sh\necho 'access denied: not logged in' >&2\nexit 3\n",
        );
        match invoke_program(
            &program,
            Agent::Codex,
            "x",
            tmp.path(),
            Duration::from_secs(10),
        ) {
            Err(Failure::Exited { code, stderr }) => {
                assert_eq!(code, Some(3));
                assert!(stderr.contains("not logged in"), "{stderr}");
            }
            other => panic!("expected Exited, got {other:?}"),
        }
    }

    #[test]
    fn a_hanging_agent_is_killed_at_the_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let program = stub(tmp.path(), "pi", "#!/bin/sh\nsleep 30\n");
        let started = Instant::now();
        let outcome = invoke_program(
            &program,
            Agent::Pi,
            "x",
            tmp.path(),
            Duration::from_millis(300),
        );

        assert!(matches!(outcome, Err(Failure::Timeout(_))), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "killed promptly"
        );
    }

    #[test]
    fn a_missing_binary_is_an_error_not_a_panic() {
        // An empty search path: whatever is installed on this machine, a probe
        // here finds nothing, and that must be a clean error.
        let found = probe_in(std::ffi::OsStr::new(""));
        assert!(found.iter().all(|one| !one.available()), "{found:?}");
    }

    #[test]
    fn an_agent_that_says_nothing_is_not_an_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let program = stub(tmp.path(), "opencode", "#!/bin/sh\nexit 0\n");
        let outcome = invoke_program(
            &program,
            Agent::Opencode,
            "x",
            tmp.path(),
            Duration::from_secs(10),
        );
        assert_eq!(outcome, Err(Failure::Empty));
    }
}
