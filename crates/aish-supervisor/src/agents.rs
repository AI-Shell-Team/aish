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
//!
//! Three things this module refuses to guess:
//!
//! 1. **Where an agent is.** A daemon does not inherit a login shell's `PATH`
//!    (see [`fallback_dirs`]), so "not installed" was the answer for tools the
//!    person uses every day.
//! 2. **Whether it can actually run.** A file with an execute bit is not an
//!    agent: an unauthenticated `codex` exits non-zero, a `omp` built against a
//!    dead provider answers with an error. [`preflight`] runs each binary once
//!    with a harmless prompt and remembers what happened, so a broken agent is
//!    discovered in seconds instead of after a 600 s ticket.
//! 3. **What it is allowed to do.** These tools have no channel back to the
//!    approval gate, so the policy has to be decided in argv before the process
//!    starts — that is [`Consent`], derived from `supervisor.autonomy`.

use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::LazyLock;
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
        // A test binary is not aish: pinning the path lets the last rung be
        // exercised end to end without spawning the real product, and lets a
        // packaged install point at the binary that owns `--exec`.
        if let Some(pinned) = std::env::var_os("AISH_EXEC_PATH") {
            let path = PathBuf::from(pinned);
            if path.is_file() {
                return Some(path);
            }
            tracing::warn!(
                path = %path.display(),
                "AISH_EXEC_PATH does not name a file; falling back to this executable"
            );
        }
        std::env::current_exe().ok()
    }

    /// The argv that asks this agent to do `prompt` in `dir`, headless.
    ///
    /// Every agent has a different spelling of "run this and exit"; the shapes
    /// were taken from each program's own `--help`, not guessed. Where an agent
    /// has no directory flag the caller sets the child's working directory
    /// instead (see [`invoke_program`]).
    ///
    /// The permission flags are part of the argv, not a preference: these
    /// processes have no channel back to [`crate::decision::ApprovalSink`], so
    /// anything the person would have had to approve has to be denied before
    /// the child starts. `consent` is what says how much of that policy to
    /// encode; [`Agent::support`] says whether this agent can encode it at all.
    pub fn argv(self, prompt: &str, dir: &Path, consent: Consent) -> Vec<String> {
        let prompt = prompt.to_string();
        match self {
            // Never invoked as a subprocess; the caller runs its own loop.
            Agent::Aish => Vec::new(),
            // `--exec=<prompt>` rather than `--exec <prompt>`: a ticket prompt
            // may begin with `-`, and clap would read that as another flag.
            Agent::AishExec => vec![
                format!("--exec={prompt}"),
                "--exec-cwd".into(),
                dir.display().to_string(),
            ],
            // `--permission-mode plan` is Claude Code's read-only mode and
            // `acceptEdits` is "read and write files, do not run commands".
            // `--` ends option parsing: a prompt that starts with `-` is text,
            // not another flag (omp refuses such a prompt outright).
            Agent::Claude => vec![
                "-p".into(),
                "--permission-mode".into(),
                match consent {
                    Consent::ReadOnly => "plan",
                    Consent::Workspace => "acceptEdits",
                    Consent::Exec => "bypassPermissions",
                }
                .into(),
                "--".into(),
                prompt,
            ],
            // `codex exec` never prompts: its sandbox is the whole policy, so
            // the sandbox mode carries the consent.
            Agent::Codex => vec![
                "exec".into(),
                "--skip-git-repo-check".into(),
                "-C".into(),
                dir.display().to_string(),
                "-s".into(),
                match consent {
                    Consent::ReadOnly => "read-only",
                    Consent::Workspace => "workspace-write",
                    Consent::Exec => "danger-full-access",
                }
                .into(),
                "--".into(),
                prompt,
            ],
            // Verified against omp v18.8: `always-ask` auto-approves reads and
            // refuses write/exec in print mode (there is nobody to prompt),
            // `write` allows writes inside the workspace and still refuses
            // exec. `--no-session` keeps one ticket from writing session files.
            Agent::Omp => {
                let mut argv = vec!["-p".into()];
                argv.push("--cwd".into());
                argv.push(dir.display().to_string());
                argv.push("--no-session".into());
                // omp otherwise relocates out of `~` into a temp dir, which
                // would move the ticket's work away from the ticket.
                if dir.starts_with(home_dir()) {
                    argv.push("--allow-home".into());
                }
                argv.push("--approval-mode".into());
                argv.push(
                    match consent {
                        Consent::ReadOnly => "always-ask",
                        Consent::Workspace => "write",
                        Consent::Exec => "yolo",
                    }
                    .into(),
                );
                // `--` ends option parsing: without it omp answers
                // `unknown flag: …` for a prompt that starts with `-`, and a
                // ticket prompt quoting a command often does.
                argv.push("--".into());
                argv.push(prompt);
                argv
            }
            // No verified permission flag for print mode, so `support` keeps
            // this rung out of dispatch; the argv is still the documented
            // one-shot form, because a person may pin it by hand.
            Agent::Pi => vec!["-p".into(), "--".into(), prompt],
            Agent::Opencode => vec!["run".into(), "--".into(), prompt],
        }
    }

    /// The argv that asks this agent for a *machine-readable* transcript, if it
    /// has one.
    ///
    /// [`argv`](Self::argv) is the text-mode form and stays the fallback: a
    /// stream mode drops a CLI's human progress output, so the flag is only
    /// added when this build can parse what comes back
    /// ([`crate::agent_stream::parse_line`]). Everything else about the
    /// invocation — the ticket directory, the consent policy, where the
    /// options end — is identical to the text form, so a streaming run can
    /// never grant more authority than the one that would have run anyway.
    ///
    /// `None` means "no event stream this build parses": the caller then runs
    /// the text form and reads the answer the old way. That is the case for
    /// every agent without a JSON mode, and the reason the fallback path stays
    /// in place rather than being deleted.
    pub fn stream_argv(self, prompt: &str, dir: &Path, consent: Consent) -> Option<Vec<String>> {
        let mut argv = self.argv(prompt, dir, consent);
        match self {
            // `--mode json` turns `omp -p` into a JSONL transcript: thinking,
            // tool calls with their arguments, tool results, usage. Verified
            // against omp v18.8.3; every other flag is the text-mode one.
            Agent::Omp => {
                // `--mode` has no documented position constraint, but it is an
                // option, so it must sit before the `--` that ends parsing.
                let at = argv
                    .iter()
                    .position(|arg| arg == "--")
                    .unwrap_or(argv.len());
                argv.splice(at..at, ["--mode".to_string(), "json".to_string()]);
                Some(argv)
            }
            // `codex exec --json` prints one JSON object per line. The rest of
            // the argv is the text-mode form (`-C`, `-s`, `--`), so the consent
            // level still decides the sandbox.
            Agent::Codex => {
                let at = argv.iter().position(|arg| arg == "exec")? + 1;
                argv.insert(at, "--json".to_string());
                Some(argv)
            }
            // `[INFERENCE]` claude was not installed on the machine this was
            // written on, so its stream mode comes from the official docs and
            // not from a recording: `-p --output-format stream-json --verbose
            // --permission-mode <mode> -- <prompt>`. The parser is a stub that
            // keeps every line verbatim until a real run calibrates the
            // envelope, and the answer falls back to the documented `result`
            // envelope (see [`crate::agent_stream::raw_answer`]). If a build of
            // claude rejects the flag, the run fails visibly and the text form
            // stays available — no answer is silently lost.
            Agent::Claude => {
                let mut stream = vec!["-p".to_string()];
                stream.push("--output-format".into());
                stream.push("stream-json".into());
                // Streaming JSON without `--verbose` is refused by claude.
                stream.push("--verbose".into());
                // Everything from `--permission-mode` on is the text-mode argv
                // verbatim, so the policy is expressed once, in `argv`.
                let at = argv
                    .iter()
                    .position(|arg| arg == "--permission-mode")
                    .unwrap_or(argv.len());
                stream.extend(argv.drain(at..));
                Some(stream)
            }
            // No JSON mode that this build parses.
            Agent::Aish | Agent::AishExec | Agent::Opencode | Agent::Pi => None,
        }
    }

    /// The argv that asks this agent for a *live ACP session*, if it has one.
    ///
    /// ACP is a different shape from [`Self::stream_argv`]: the child stays up
    /// and its stdin is the protocol, so a turn is a `session/prompt` request
    /// rather than a process launch. That is what lets the same worker answer a
    /// follow-up — [`Self::stream_argv`]'s one-shot forms cannot, because their
    /// stdin is closed and the prompt is an argv.
    ///
    /// `None` means this build has no ACP client path for the agent, and the
    /// caller falls back to the stream or text form.
    pub fn acp_argv(self, consent: Consent) -> Option<Vec<String>> {
        match self {
            // `omp acp` is a subcommand, not a mode: it takes no prompt on argv
            // (the prompt is the first `session/prompt`) and no `--no-session`
            // (a live session is the point). Verified against omp v19.4.1.
            //
            // The consent level rides in `--approval-mode` as it does in the
            // text form, so an ACP run never grants more authority than the one
            // that would have run anyway.
            Agent::Omp => {
                let mut argv = vec!["acp".to_string()];
                argv.push("--approval-mode".into());
                argv.push(
                    match consent {
                        Consent::ReadOnly => "always-ask",
                        Consent::Workspace => "write",
                        Consent::Exec => "yolo",
                    }
                    .into(),
                );
                Some(argv)
            }
            // `opencode acp` takes no permission flag at all: its tools ask over
            // the protocol, which is the channel `crate::acp` answers. Verified
            // against opencode 1.17.18 — the handshake and `session/new` work;
            // its prompt path needs 1.18.0+ on a free tier, so a run can fail
            // with the agent's own refusal rather than a protocol error.
            //
            // Unlike omp there is no argv consent to honour or ignore, so the
            // detector's "ran without approval" line is the only thing that can
            // report a tool that skipped asking.
            Agent::Opencode => Some(vec!["acp".to_string()]),
            Agent::Aish | Agent::AishExec | Agent::Claude | Agent::Codex | Agent::Pi => None,
        }
    }

    /// Whether this agent can be run headless under `consent`.
    ///
    /// `false` is not "it is missing": it means the tool has no non-interactive
    /// way to express that permission level, so dispatching it would either run
    /// with more authority than the policy grants or block on a prompt nobody
    /// can answer. Such an agent stays visible in the roster and is never
    /// chosen.
    pub fn support(self, _consent: Consent) -> bool {
        match self {
            Agent::Aish | Agent::AishExec => true,
            // Documented permission modes cover all three levels, so the level
            // does not change the answer for these three: `acceptEdits` /
            // `workspace-write` / `write` for workspaces, and `bypassPermissions`
            // / `danger-full-access` / `yolo` for exec.
            Agent::Claude | Agent::Codex | Agent::Omp => true,
            // `opencode run` has no read-only switch, and its only
            // non-interactive permission flag (`--auto`) is documented as
            // "dangerous": neither level can be expressed truthfully.
            //
            Agent::Opencode => false,
            // `pi -p` has no documented non-interactive permission flag either,
            // so dispatching it would run with its own default authority.
            Agent::Pi => false,
        }
    }

    /// Any reason this agent cannot be used under `consent`, for a panel line.
    ///
    /// `opencode` is usable only as a session: `opencode run` has no permission
    /// flag, while `opencode acp` takes none *because* its tools ask over the
    /// protocol — a channel this build answers. So the reason it cannot be used
    /// depends on how it would be driven, which is what [`Self::acp_argv`]
    /// decides.
    pub fn unsupported_reason(self, consent: Consent) -> Option<&'static str> {
        match self {
            Agent::Opencode if self.acp_argv(consent).is_some() => None,
            Agent::Opencode => Some("no non-interactive permission mode"),
            Agent::Pi => Some("no non-interactive permission mode"),
            _ if self.support(consent) => None,
            _ => Some("no headless mode for this policy"),
        }
    }
}

/// How much an external agent may do without asking a person.
///
/// Derived from `supervisor.autonomy` plus `supervisor.worker_exec`, because
/// the two must mean the same thing: a worker started by a run that
/// auto-approves LOW/MEDIUM may act on its own, and one started by `ask` or
/// `off` may not. An external CLI has no channel back to the approval gate, so
/// its level is decided in argv before the process starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Consent {
    /// Look, do not touch: reads are approved, writes and commands are refused.
    ReadOnly,
    /// Read and write inside the ticket directory; commands still refuse.
    Workspace,
    /// Read, write and run the agent's executable tools (`task`, `bash`,
    /// `eval`). The agent's own subagents inherit the same freedom, so allowing
    /// `task` is this level by proxy: there is no per-call gate behind it.
    Exec,
}

impl Consent {
    /// The consent `supervisor.autonomy` grants an external worker.
    ///
    /// `worker_exec` is what separates "a crippled worker that cannot run the
    /// tool its own prompt asks for" from "a worker as capable as one a person
    /// opens in a terminal". Only `auto` consults it: `ask` and `off` never
    /// grant commands, because nobody agreed to them.
    pub fn from_autonomy(mode: crate::decision::AutonomyMode, worker_exec: bool) -> Self {
        match (mode, worker_exec) {
            (crate::decision::AutonomyMode::Auto, true) => Consent::Exec,
            (crate::decision::AutonomyMode::Auto, false) => Consent::Workspace,
            (crate::decision::AutonomyMode::Ask | crate::decision::AutonomyMode::Off, _) => {
                Consent::ReadOnly
            }
        }
    }
}

/// The person's home directory, or `/` when there is none.
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// What the first run of an agent found.
///
/// Discovery alone answers "is there a file"; it cannot answer "does this thing
/// work here". A CLI that needs a login, a model that no longer exists, a
/// wrapper whose interpreter is missing — all of them are executable files that
/// fail a hundred milliseconds in. Running the agent once with a harmless
/// prompt is the only honest test, so the result is recorded and reused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// Not run: a path-only probe, or a machine that opted out of preflight.
    Unknown,
    /// Ran headless and answered. The answer itself is not kept: only the fact.
    Verified,
    /// Ran and refused. The reason is what the agent said, bounded.
    Refused(String),
}

impl Readiness {
    /// Whether the agent can be dispatched.
    pub fn is_usable(&self) -> bool {
        !matches!(self, Readiness::Refused(_))
    }

    /// One word for the roster line.
    pub fn label(&self) -> &'static str {
        match self {
            Readiness::Unknown => "unchecked",
            Readiness::Verified => "ready",
            Readiness::Refused(_) => "unusable",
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
    /// Whether the program actually answered when it was started once.
    pub readiness: Readiness,
}

impl Availability {
    /// Whether the agent was found on disk.
    ///
    /// Not the same as [`Self::usable`]: a binary that refuses every request is
    /// present and useless, and dispatching to it spends a ticket budget to
    /// learn that.
    pub fn available(&self) -> bool {
        self.path.is_some()
    }

    /// Whether the agent can be dispatched right now.
    pub fn usable(&self) -> bool {
        self.path.is_some() && self.readiness.is_usable()
    }
}

/// Find an executable by name on `PATH`, then in the usual install spots.
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    which_in(name, &path).or_else(|| {
        fallback_dirs()
            .iter()
            .find_map(|dir| which_in(name, dir.as_os_str()))
    })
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

/// The directories to search after `PATH`.
///
/// A supervisor daemon is started by a shell, but not by a *login* shell: its
/// `PATH` is whatever `systemd`/the launcher inherited, which on a desktop
/// typically lacks `~/.local/bin` — the very place `omp`, `opencode` and
/// friends are installed by their own installers. A ticket then reported
/// "no coding agent installed" on a machine where the person runs one all day.
///
/// Only standard install locations are added, and they come after `PATH` so an
/// explicit ordering still wins. `AISH_AGENT_PATH` (colon-separated) prepends
/// entries for a host that keeps agents somewhere else.
fn fallback_dirs() -> &'static [PathBuf] {
    static DIRS: LazyLock<Vec<PathBuf>> = LazyLock::new(|| {
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Some(extra) = std::env::var_os("AISH_AGENT_PATH") {
            dirs.extend(std::env::split_paths(&extra).filter(|d| !d.as_os_str().is_empty()));
        }
        let home = home_dir();
        // Order matters: the per-user prefixes first, because that is where the
        // installers of these CLIs put them.
        for dir in [
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
            home.join(".local/bin"),
            home.join(".npm-global/bin"),
            home.join(".bun/bin"),
            home.join(".cargo/bin"),
            home.join(".local/share/nodejs/bin"),
        ] {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        dirs
    });
    &DIRS
}

/// Probe every external agent once on `PATH` (plus [`fallback_dirs`]).
///
/// The result is path-only: [`Readiness::Unknown`] for everything, which is the
/// cheap answer a caller that only wants to draw a roster can use. Use
/// [`probe_ready`] when the result decides what to dispatch to.
pub fn probe() -> Vec<Availability> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    probe_in(&path)
}

/// Probe every external agent in an explicit search path.
///
/// Returned in escalation order, so the caller can take the first available.
/// `path` is searched first; [`fallback_dirs`] are searched after it, which is
/// what makes a daemon-started probe find a user-installed agent.
pub fn probe_in(path: &std::ffi::OsStr) -> Vec<Availability> {
    Agent::EXTERNAL
        .iter()
        .map(|&agent| Availability {
            agent,
            path: agent.binary().and_then(|name| {
                which_in(name, path).or_else(|| {
                    fallback_dirs()
                        .iter()
                        .find_map(|dir| which_in(name, dir.as_os_str()))
                })
            }),
            readiness: Readiness::Unknown,
        })
        .collect()
}

/// Probe one explicit search path and nothing else.
///
/// The difference from [`probe_in`] is the fallback directories: this variant
/// looks only where it is told, which is what a test needs (the developer's own
/// `~/.local/bin` must not leak into it) and what a caller that wants to honour
/// a deliberately narrow `PATH` needs.
pub fn probe_exact_in(path: &std::ffi::OsStr) -> Vec<Availability> {
    Agent::EXTERNAL
        .iter()
        .map(|&agent| Availability {
            agent,
            path: agent.binary().and_then(|name| which_in(name, path)),
            readiness: Readiness::Unknown,
        })
        .collect()
}

/// Probe and, only when explicitly enabled, prove: every agent found is run once.
///
/// Discovery answers "is there a file". It cannot answer "does this thing work
/// on this machine" — a logged-out CLI is a perfectly executable file. Running
/// the agent once is the only honest test, but it costs a model request per
/// agent, so it is **off by default**: a supervisor must not spend the person's
/// quota to draw a roster, and it must certainly not do so before every
/// dispatch. [`probe`] (path-only, [`Readiness::Unknown`], treated as usable) is
/// the shipped behaviour.
///
/// Opt in with `AISH_AGENT_PREFLIGHT=1` (or `true`/`yes`) for a host that wants
/// a broken agent discovered up front instead of after a failed ticket. The
/// verdict is cached per process, so the spend happens once at most, and a
/// refusal discovered this way is remembered until restart.
pub fn probe_ready() -> Vec<Availability> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    probe_ready_in(&path)
}

/// [`probe_ready`] with an explicit search path.
///
/// Without the opt-in this is exactly [`probe_in`]: the same paths, no process
/// started. The env var is read here rather than at construction so a caller
/// can flip it for one probe in a test.
pub fn probe_ready_in(path: &std::ffi::OsStr) -> Vec<Availability> {
    let found = probe_in(path);
    if !preflight_enabled() {
        return found;
    }
    found
        .into_iter()
        .map(|mut one| {
            if let Some(program) = one.path.clone() {
                one.readiness = preflight(&program, one.agent);
            }
            one
        })
        .collect()
}

/// Whether the operator asked for the (billable) preflight run.
pub fn preflight_enabled() -> bool {
    match std::env::var("AISH_AGENT_PREFLIGHT") {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    }
}

/// The prompt a preflight run sends. Read-only by construction: it names no
/// file and asks for the tool's own name.
const PREFLIGHT_PROMPT: &str = "Reply with the single word READY. Do not run commands, \
                                do not read files, do not write anything.";

/// How long a preflight run may take.
///
/// A cold CLI start plus one small completion is a few seconds; a minute covers
/// a slow network and still leaves the daemon responsive. A tool that cannot
/// answer inside this is not worth a 600 s ticket.
pub const PREFLIGHT_BUDGET: Duration = Duration::from_secs(60);

/// Run one agent once, harmlessly, and report whether it answered.
///
/// The verdict is sticky per `(program, kind)` for the life of the process: a
/// probe is not repeated for every pass, and two callers that find the same
/// agent share the answer. A refusal is therefore remembered until restart —
/// which is the right scope, because a login does not happen mid-pass.
pub fn preflight(program: &Path, agent: Agent) -> Readiness {
    static CACHE: LazyLock<std::sync::Mutex<HashMap<(PathBuf, Agent), Readiness>>> =
        LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
    let key = (program.to_path_buf(), agent);
    if let Some(known) = CACHE.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return known;
    }
    let outcome = preflight_uncached(program, agent);
    if let Ok(mut cache) = CACHE.lock() {
        cache.insert(key, outcome.clone());
    }
    outcome
}

/// The uncached body of [`preflight`], so a test can observe one run exactly.
fn preflight_uncached(program: &Path, agent: Agent) -> Readiness {
    // A temp dir, not the person's home: the probe must leave nothing behind in
    // a place they would notice.
    let Ok(dir) = temp_probe_dir(agent) else {
        return Readiness::Unknown;
    };
    let outcome = invoke_program_with(
        program,
        agent,
        PREFLIGHT_PROMPT,
        &dir,
        PREFLIGHT_BUDGET,
        Consent::ReadOnly,
    );
    let _ = std::fs::remove_dir_all(&dir);
    match outcome {
        Ok(answer) if !answer.trim().is_empty() => Readiness::Verified,
        Ok(_) => Readiness::Refused("answered with nothing".to_string()),
        Err(failure) => Readiness::Refused(bounded_reason(&failure.to_string())),
    }
}

/// A directory that exists only for one preflight run.
fn temp_probe_dir(agent: Agent) -> std::io::Result<PathBuf> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    // A process-wide sequence, not the clock: two threads can call this inside
    // the same nanosecond, and a shared probe dir would race the log file
    // (`invoke_program_with` writes `.aish-<agent>.log` into it) and the stub
    // execution itself.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = base.join(format!("aish-preflight-{}-{pid}-{seq}", agent.label()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// A refusal reason small enough for a panel line or a report summary.
fn bounded_reason(text: &str) -> String {
    let one = text.replace('\n', " ");
    let one = one.trim();
    if one.chars().count() <= 200 {
        return one.to_string();
    }
    one.chars().take(200).collect::<String>()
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
    /// It was not started: the configured policy cannot be expressed in this
    /// agent's non-interactive flags, so running it would grant more authority
    /// than the person allowed.
    Policy(String),
    /// The person stopped the ticket, and the agent was killed for it.
    ///
    /// A separate variant because it is not a failure *of the agent*: escalating
    /// to the next rung after a stop would run work nobody asked for any more.
    Cancelled,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::NotInstalled => write!(f, "not installed"),
            Failure::Spawn(err) => write!(f, "could not start: {err}"),
            Failure::Timeout(budget) => write!(f, "no answer within {}s", budget.as_secs()),
            Failure::Exited { code, stderr } => {
                // `Some(7)` is a Debug rendering of an `Option`, not a fact a
                // person can read: the number is the whole message, and a
                // signal death has no number at all.
                match code {
                    Some(code) => write!(f, "exited with code {code}")?,
                    None => write!(f, "was killed by a signal")?,
                }
                if !stderr.is_empty() {
                    write!(f, ": {stderr}")?;
                }
                Ok(())
            }
            Failure::Empty => write!(f, "exited without an answer"),
            Failure::Policy(reason) => write!(f, "refused by policy: {reason}"),
            Failure::Cancelled => write!(f, "stopped by the person"),
        }
    }
}

/// Run one external agent headless and return its answer.
///
/// The caller passes the program the probe resolved (or a stub); the name is not
/// looked up on `PATH` again, because `PATH` is process-global and could have
/// changed since the probe.
///
/// Output goes to a file rather than to an undrained pipe: these tools can print
/// megabytes of progress, and a pipe nobody reads would block the child forever.
/// The streaming path below reads the pipe continuously *and* tees every line
/// into the same file, so the fallback still has the whole transcript.
///
/// This is the read-write shape used by the dispatcher; `consent` still governs
/// what the agent may do, so it is not a way to grant more authority.
pub fn invoke_program(
    program: &Path,
    agent: Agent,
    prompt: &str,
    dir: &Path,
    budget: Duration,
    consent: Consent,
) -> Result<String, Failure> {
    invoke_program_with(program, agent, prompt, dir, budget, consent)
}

/// [`invoke_program`] with the consent named separately, so a preflight run can
/// be explicit about asking for read-only behaviour.
pub fn invoke_program_with(
    program: &Path,
    agent: Agent,
    prompt: &str,
    dir: &Path,
    budget: Duration,
    consent: Consent,
) -> Result<String, Failure> {
    invoke_cancellable(program, agent, prompt, dir, budget, consent, None)
}

/// [`invoke_program_with`], stoppable by the supervisor.
///
/// An external agent runs for up to [`DEFAULT_BUDGET`](crate::escalate::DEFAULT_BUDGET)
/// and has no channel back, so the only way a person's stop reaches it is this
/// poll. Without it, "stop" left `claude -p` running for the rest of its
/// ten-minute budget while the board showed an idle session — the same defect
/// the process worker had, on the rung that has no channel to send a cancel on.
///
/// The agent is spawned in its own process group so the kill reaches the
/// grandchildren a launcher leaves behind (`node` shims, shell wrappers). A
/// killed pid with a live `sleep` underneath is a stopped ticket that is still
/// running.
pub fn invoke_cancellable(
    program: &Path,
    agent: Agent,
    prompt: &str,
    dir: &Path,
    budget: Duration,
    consent: Consent,
    cancel: Option<&crate::runtime::CancelToken>,
) -> Result<String, Failure> {
    // The plain entry point has no transcript to feed: the answer is the only
    // thing it returns, and every event is dropped on the floor.
    invoke_streaming(
        program,
        agent,
        prompt,
        dir,
        budget,
        consent,
        &StreamSink {
            cancel,
            ..StreamSink::default()
        },
    )
}

/// Where a streaming run's observations go.
///
/// Grouped rather than passed as three more parameters: the spawn function
/// already takes the program, its identity, its arguments, its directory, its
/// policy and its clock, and a signature nobody can read at the call site is
/// how the wrong ring ends up being written.
impl Default for StreamSink<'_> {
    /// A sink that reports nothing: the plain answer path.
    fn default() -> Self {
        Self {
            cancel: None,
            keep_line: Arc::new(|_: &str| false),
            on_event: &|_| {},
            log_dir: None,
        }
    }
}

pub struct StreamSink<'a> {
    /// The person's stop, if this run is stoppable.
    pub cancel: Option<&'a crate::runtime::CancelToken>,
    /// Which raw stdout lines also belong in the HUD's line ring.
    ///
    /// `Arc` because the reader thread owns it: an `&dyn Fn` cannot outlive the
    /// call that spawned the thread.
    pub keep_line: std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// Called once per parsed event, on the caller's thread.
    pub on_event: &'a dyn Fn(crate::agent_stream::AgentEvent),
    /// Where the transient `.aish-<agent>.log` capture is written.
    ///
    /// `None` keeps it beside the child's cwd (the old behaviour). A project
    /// directory named by the task must not get aish's hidden capture file
    /// while the worker runs, so callers pass the ticket workspace here.
    pub log_dir: Option<&'a Path>,
}

/// How much of an unparsed line is kept for display.
///
/// A progress line or an answer is a few hundred characters; a megabyte of raw
/// bytes is a truncated JSON event, not something a person reads. The cap is on
/// characters rather than bytes so a CJK line is not cut mid-sequence.
const MAX_RAW_LINE_CHARS: usize = 2000;

/// Cut `text` to at most `max` characters, marking the cut.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max).collect();
    format!("{kept}…")
}

/// The longest stdout line kept, in bytes.
///
/// These CLIs emit one JSON object per line, so a normal line is a few hundred
/// bytes; a megabyte is three orders of magnitude of slack for a tool result
/// embedded in an event. `BufRead::lines()` grows without bound, which turns a
/// pathological line into an allocation a ticket can trigger.
const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Whether this build should drive `agent` as a live ACP session.
///
/// The gate is deliberately narrower than "the agent has an ACP mode": it also
/// asks whether the environment asked for it. Measured against omp v19.4.1, an
/// ACP session ignores `--approval-mode` entirely — it never sends a permission
/// request, so a `bash` call that writes outside the ticket's tree runs to
/// completion with nothing to refuse. The one-shot form has no such hole: print
/// mode has nobody to ask and denies on its own.
///
/// Turning ACP on by default would therefore hand every omp ticket write and
/// execute authority no person chose, and would break every stub and wrapper
/// that is not an ACP server. `AISH_AGENT_ACP=1` opts in. An agent that opts in
/// and then fails the handshake falls back to the one-shot form, which every
/// wrapper and older build still answers — the session is an upgrade, not a
/// replacement.
pub fn acp_capable(agent: Agent) -> bool {
    acp_capable_with(agent, acp_opted_in())
}

/// [`acp_capable`] with the environment taken as an argument, so both branches
/// are testable without mutating the process environment.
fn acp_capable_with(agent: Agent, opted_in: bool) -> bool {
    opted_in && agent.acp_argv(Consent::Workspace).is_some()
}

/// Whether the person opted this process into ACP sessions.
fn acp_opted_in() -> bool {
    std::env::var("AISH_AGENT_ACP").is_ok_and(|value| value == "1")
}

/// [`invoke_streaming`], for an agent that speaks ACP.
///
/// The child stays up for the whole call and its stdin carries the protocol, so
/// this returns the session's first answer and leaves the process running for a
/// follow-up — [`crate::acp::AcpSession::prompt`] is what continues it.
///
/// # Approval — measured, not assumed
///
/// `session/request_permission` is answered `cancelled` here: an agent that asks
/// a process nobody is watching must not be told yes.
///
/// **That refusal is not a safety net.** Measured against omp v19.4.1, an ACP
/// session never sends a permission request at all — `--approval-mode
/// always-ask` and `write` behave identically, and a `bash` call that wrote a
/// file outside the ticket's own tree ran to `completed` with no request to
/// refuse. The consent flag rides in argv and omp ignores it in this mode.
///
/// So an ACP run can write and execute with no gate, which is why
/// [`acp_capable`] requires an explicit `AISH_AGENT_ACP=1`. The one-shot path
/// keeps its protection because print mode has nobody to ask and denies on its
/// own. Wiring `session/request_permission` to the board's approval cards — and
/// making an agent that skips the request visible rather than silently
/// authoritative — is the remaining work.
#[allow(clippy::too_many_arguments)]
pub fn invoke_acp(
    program: &Path,
    agent: Agent,
    prompt: &str,
    dir: &Path,
    budget: Duration,
    consent: Consent,
    cancel: Option<&crate::runtime::CancelToken>,
    on_event: &dyn Fn(crate::agent_stream::AgentEvent),
) -> Result<AcpOutcome, Failure> {
    let Some(argv) = agent.acp_argv(consent) else {
        return Ok(AcpOutcome::Unsupported);
    };
    if cancel.is_some_and(crate::runtime::CancelToken::is_cancelled) {
        return Err(Failure::Cancelled);
    }
    // The argv is built for the *protocol*, not for a prompt: ACP takes the
    // prompt as a `session/prompt` request, so a program wrapper that forwards
    // argv verbatim still gets a well-formed command.
    // A handshake that fails is `Unsupported`, not an error: the binary may be
    // a wrapper script, an older build without the subcommand, or an agent this
    // build cannot speak to. The caller then runs the one-shot form, which every
    // one of those still answers — failing the ticket instead would make an
    // agent that works perfectly unusable because a newer transport did not.
    let session = match crate::acp::AcpSession::start(program, &argv, dir) {
        Ok(session) => session,
        Err(_) => return Ok(AcpOutcome::Unsupported),
    };
    // Shared before the first turn, so the session that answers it is the one
    // the caller keeps for the next message. Dropping it here is what made the
    // hub's dialog a transcript: there was nothing left to send a follow-up on.
    let shared = crate::acp::SharedSession::new(session);
    if let Some(cancel) = cancel {
        // The listener goes through the session rather than signalling the group
        // itself: `stop` kills the group *and* raises the flag a poll loop waits
        // on, so a handshake still inside its budget ends at once instead of
        // holding the agent's process — and its children — until the budget runs
        // out. Signalling the group alone left exactly that gap.
        let session = Arc::clone(&shared);
        cancel.on_cancel(Arc::new(move || session.stop()));
    }
    match shared.prompt(prompt, budget, on_event) {
        crate::acp::AcpEnd::Answered(text) => Ok(AcpOutcome::Answered {
            text,
            session: shared,
        }),
        // The session was established, so the transport works; a turn that
        // stopped is the agent's own answer about the turn, not a reason to run
        // the whole thing again in another shape.
        //
        // A stop is not the agent's answer: the process is already gone, and
        // reporting it as a spawn failure would put a failed card on the board
        // for a ticket the person closed.
        crate::acp::AcpEnd::Stopped(why) => Err(stopped_or(cancel, Failure::Spawn(why))),
        crate::acp::AcpEnd::Closed => Err(stopped_or(
            cancel,
            Failure::Spawn("the agent closed its ACP session".to_string()),
        )),
    }
}

/// [`Failure::Cancelled`] when the person stopped the ticket, `failure` otherwise.
fn stopped_or(cancel: Option<&crate::runtime::CancelToken>, failure: Failure) -> Failure {
    if cancel.is_some_and(crate::runtime::CancelToken::is_cancelled) {
        Failure::Cancelled
    } else {
        failure
    }
}

/// What one ACP attempt produced.
///
/// `Debug`, `Clone`, `PartialEq` and `Eq` are written by hand: the session is a
/// live process and a protocol channel, so deriving them would mean either
/// comparing two sessions for equality (meaningless) or printing a handle's
/// internals. The answer text is the only part worth comparing, and a test that
/// asserts on an outcome wants to say what the agent said.
#[derive(Clone)]
pub enum AcpOutcome {
    /// The agent answered, and its session is still up for another message.
    Answered {
        /// What the agent said.
        text: String,
        /// The live session, so the caller can register it as the ticket's
        /// conversation handle instead of dropping it.
        session: Arc<crate::acp::SharedSession>,
    },
    /// This binary cannot be driven as a session — no ACP subcommand, a wrapper
    /// script, or a handshake it did not answer. The caller falls back to the
    /// one-shot form.
    Unsupported,
}

impl std::fmt::Debug for AcpOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Answered { text, session } => f
                .debug_struct("Answered")
                .field("text", text)
                .field("session", &session.session_id())
                .finish(),
            Self::Unsupported => f.write_str("Unsupported"),
        }
    }
}

impl PartialEq for AcpOutcome {
    /// Only the answer is compared: a test says what the agent said, and two
    /// sessions that said the same thing are the same outcome.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Answered { text: a, .. }, Self::Answered { text: b, .. }) => a == b,
            (Self::Unsupported, Self::Unsupported) => true,
            _ => false,
        }
    }
}

impl Eq for AcpOutcome {}

/// [`invoke_cancellable`], reporting the agent's event stream as it arrives.
///
/// The child's stdout is a pipe read line by line by a reader thread, and every
/// line is both written to the capture file (so the text fallback still has the
/// whole transcript) and handed to [`crate::agent_stream::parse_line`]. The
/// parsed events are the same kind of information an in-process worker streams,
/// which is what lets an external agent's thinking and tool calls show up while
/// it runs instead of after it exits.
///
/// `on_event` runs on the calling thread, once per drained event, at the poll
/// cadence below — a callback that writes to a shared ring therefore cannot
/// block the reader or race a transcript writer.
///
/// `keep_line` decides which raw stdout lines are additionally reported to the
/// caller's line sink. It is separate from `on_event` because the two rings
/// have different jobs: blocks are the transcript, lines are the HUD, and a
/// line is worth keeping only when it says something the HUD shows.
pub fn invoke_streaming(
    program: &Path,
    agent: Agent,
    prompt: &str,
    dir: &Path,
    budget: Duration,
    consent: Consent,
    sink: &StreamSink<'_>,
) -> Result<String, Failure> {
    let StreamSink {
        cancel,
        keep_line,
        on_event,
        log_dir,
    } = sink;
    let cancel: Option<&crate::runtime::CancelToken> = *cancel;
    if cancel.is_some_and(crate::runtime::CancelToken::is_cancelled) {
        return Err(Failure::Cancelled);
    }
    // The structured mode when the agent has one this build understands; the
    // text form otherwise. Both are the same policy expressed the same way —
    // only the output format differs.
    let stream_argv = agent.stream_argv(prompt, dir, consent);
    let structured = stream_argv.is_some();
    let argv = stream_argv.unwrap_or_else(|| agent.argv(prompt, dir, consent));
    let log_path = log_dir
        .unwrap_or(dir)
        .join(format!(".aish-{}.log", agent.label()));
    let log = std::fs::File::create(&log_path).map_err(|err| Failure::Spawn(err.to_string()))?;
    let log_err = log
        .try_clone()
        .map_err(|err| Failure::Spawn(err.to_string()))?;
    let tee = Arc::new(parking_lot::Mutex::new(log));

    let mut child = Command::new(program)
        .args(&argv)
        .current_dir(dir)
        // The agent must not inherit aish's own environment markers; a nested
        // agent that thinks it is inside itself may refuse to start.
        .env_remove("AISH_SUPERVISOR_WORK_ROOT")
        // The agent is a child of a long-lived daemon: give it a PATH that
        // includes the directories discovery had to search, so a wrapper script
        // (`codex` is a `node` shim here) can find its interpreter.
        .env("PATH", effective_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log_err))
        // Its own group: a stop must kill what the agent started, not only the
        // launcher. `killpg` is what makes the difference observable.
        .process_group(0)
        .spawn()
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => Failure::NotInstalled,
            _ => Failure::Spawn(err.to_string()),
        })?;
    let pid = child.id();
    let stdout = child.stdout.take();

    // The reader owns the pipe, the tee file and the channel to this thread. A
    // channel (rather than calling `on_event` here) keeps the callback on the
    // caller's thread: the transcript writer is then never invoked from a
    // thread the caller cannot stop, and a burst of lines is delivered in the
    // same order the agent printed them.
    let tee_writer = Arc::clone(&tee);
    let (events_tx, events_rx) = std::sync::mpsc::channel::<crate::agent_stream::AgentEvent>();
    let keep_line = std::sync::Arc::clone(keep_line);
    let reader = stdout.map(|stdout| {
        // The pipe is closed when the child exits, which ends this thread on
        // the normal path. It is deliberately detached rather than joined: a
        // grandchild can inherit the write end and keep it open after the agent
        // itself is gone, and waiting for that would turn a finished ticket
        // into a hung one.
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            let mut buf: Vec<u8> = Vec::new();
            loop {
                match read_capped_line(&mut reader, &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
                let line = String::from_utf8_lossy(&buf);
                {
                    use std::io::Write;
                    // stderr already goes to this file through a second
                    // descriptor; stdout is teed here so the capture still
                    // holds the whole transcript for the fallback path.
                    let mut file = tee_writer.lock();
                    let _ = file.write_all(line.as_bytes());
                    let _ = file.write_all(b"\n");
                }
                let event = match crate::agent_stream::parse_line(agent, &line) {
                    Some(event) => event,
                    // A JSON object the parser recognized as structural
                    // (`turn_start`, a message record) is not news: it must not
                    // come back as a raw Status block, or the transcript fills
                    // with envelopes around every event it already shows.
                    None if structured && line.trim_start().starts_with('{') => continue,
                    // Anything else the parser does not model (a text-mode
                    // line, a non-JSON banner a CLI prints beside its events)
                    // still belongs in the HUD when the caller wants raw lines.
                    None if keep_line(line.trim_end()) => crate::agent_stream::AgentEvent::Raw(
                        // A line the cap truncated is up to a megabyte of
                        // text with no newline in it; showing all of it would
                        // spend the whole transcript budget on one entry.
                        truncate_chars(line.trim_end(), MAX_RAW_LINE_CHARS),
                    ),
                    None => continue,
                };
                if events_tx.send(event).is_err() {
                    // The receiver is gone: the caller stopped waiting, so
                    // there is nobody left to tell. Draining the pipe is still
                    // what keeps the child from blocking on a full one.
                    continue;
                }
            }
        })
    });
    // The child stays un-reaped until this turn ends, and a pid is not reused
    // while its process is a zombie. Holding the handle is therefore what makes
    // the stop listener safe: it can only ever signal *our* group, never a pid
    // that has since been recycled. Shared, because both the listener and this
    // loop must reap it exactly once.
    let child = Arc::new(parking_lot::Mutex::new(Some(child)));
    // The kill is wired to the stop itself, not left to this loop's poll: a
    // listener runs on the stopping thread, so the process is signalled the
    // instant the person presses stop instead of up to 50 ms later, and a turn
    // blocked inside a syscall cannot delay it.
    if let Some(cancel) = cancel {
        let child = Arc::clone(&child);
        cancel.on_cancel(Arc::new(move || {
            let mut guard = child.lock();
            let Some(process) = guard.as_mut() else {
                return;
            };
            crate::process::kill_group(pid);
            let _ = process.kill();
        }));
    }

    let deadline = Instant::now() + budget;
    // Every event seen, capped: only the tail matters for the final answer
    // (`final_text` looks back from the end), and a long run's full transcript
    // is already in the capture file.
    let mut accumulated: Vec<crate::agent_stream::AgentEvent> = Vec::new();
    let drain = |events_rx: &std::sync::mpsc::Receiver<crate::agent_stream::AgentEvent>,
                 accumulated: &mut Vec<crate::agent_stream::AgentEvent>| {
        for event in events_rx.try_iter() {
            on_event(event.clone());
            accumulated.push(event);
            if accumulated.len() > MAX_KEPT_EVENTS {
                let excess = accumulated.len() - MAX_KEPT_EVENTS;
                accumulated.drain(..excess);
            }
        }
    };
    let status = loop {
        // Delivered on every tick, so a long turn's thinking and tool calls
        // reach the transcript while the agent is still working.
        drain(&events_rx, &mut accumulated);
        let mut guard = child.lock();
        let Some(process) = guard.as_mut() else {
            break None;
        };
        match process.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                // Covers the stop that landed before the listener existed: the
                // listener only fires on a stop that arrives after it is
                // registered.
                if cancel.is_some_and(crate::runtime::CancelToken::is_cancelled) {
                    crate::process::kill_group(pid);
                    let _ = process.kill();
                    let _ = process.wait();
                    guard.take();
                    break None;
                }
                if Instant::now() >= deadline {
                    crate::process::kill_group(pid);
                    let _ = process.kill();
                    let _ = process.wait();
                    guard.take();
                    drop(guard);
                    let _ = std::fs::remove_file(&log_path);
                    return Err(Failure::Timeout(budget));
                }
            }
            Err(err) => return Err(Failure::Spawn(err.to_string())),
        }
        drop(guard);
        std::thread::sleep(Duration::from_millis(50));
    };
    // Reaped here so a caller that ignores the outcome leaves nothing behind.
    if let Some(mut process) = child.lock().take() {
        let _ = process.wait();
    }
    // The child is gone but its pipe may still hold bytes the reader has not
    // delivered. A short grace window collects them; the reader is not joined,
    // because a grandchild that inherited the pipe (a launcher's `sleep`) can
    // keep it open long after the agent itself exited.
    let grace = Instant::now() + Duration::from_millis(500);
    while Instant::now() < grace {
        match events_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(event) => {
                on_event(event.clone());
                accumulated.push(event);
                if accumulated.len() > MAX_KEPT_EVENTS {
                    let excess = accumulated.len() - MAX_KEPT_EVENTS;
                    accumulated.drain(..excess);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
        }
    }
    drain(&events_rx, &mut accumulated);
    if let Some(handle) = reader {
        // See the reader's own comment: it ends by itself once every writer is
        // gone, and joining would wait on a survivor.
        drop(handle);
    }

    let raw = {
        // Holding the tee lock keeps the capture stable while it is read: the
        // reader thread may still be draining a survivor's output.
        let mut file = tee.lock();
        {
            use std::io::Write;
            let _ = file.flush();
        }
        std::fs::read_to_string(&log_path).unwrap_or_default()
    };
    let _ = std::fs::remove_file(&log_path);
    // Checked before the status: a killed agent exits by signal, which would
    // otherwise be reported as a crash rather than as the person's stop.
    let stopped = cancel.is_some_and(crate::runtime::CancelToken::is_cancelled);
    if stopped {
        return Err(Failure::Cancelled);
    }
    let Some(status) = status else {
        return Err(Failure::Cancelled);
    };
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
    // The adapter's own answer when it recognized prose in the stream; the text
    // heuristic when it did not. A run that produced no events at all (an agent
    // in text mode, or one that ignored the JSON flag) must still report what
    // it printed, which is why the file is kept until here — and an agent whose
    // JSON carried only structural events (a stub echoing text under a
    // streaming argv) is the same case.
    let answer = crate::agent_stream::final_text(agent, &accumulated)
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| crate::agent_stream::raw_answer(agent, &raw));
    if answer.trim().is_empty() {
        return Err(Failure::Empty);
    }
    Ok(answer)
}

/// How many parsed events are kept for the final answer.
///
/// Well past any single turn's worth of events, so the answer window is never
/// truncated in practice; the cap exists so a marathon run cannot pin an
/// unbounded vector for the length of a ticket.
const MAX_KEPT_EVENTS: usize = 4096;

/// Read one `\n`-terminated line into `buf`, refusing to grow past
/// [`MAX_LINE_BYTES`].
///
/// Returns the number of bytes copied. A line longer than the cap is truncated
/// and the rest of it is discarded up to the next newline, so the stream stays
/// aligned instead of turning one oversized event into a corrupt next one.
/// `BufRead::lines()` has no such bound: a single pathological line would be
/// an unbounded allocation.
fn read_capped_line<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<usize> {
    buf.clear();
    let mut skipping = false;
    loop {
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if chunk.is_empty() {
            return Ok(buf.len());
        }
        match chunk.iter().position(|byte| *byte == b'\n') {
            Some(at) => {
                let take = at;
                if !skipping {
                    let room = MAX_LINE_BYTES.saturating_sub(buf.len());
                    let n = take.min(room);
                    buf.extend_from_slice(&chunk[..n]);
                }
                reader.consume(at + 1);
                return Ok(buf.len());
            }
            None => {
                let len = chunk.len();
                if !skipping {
                    let room = MAX_LINE_BYTES.saturating_sub(buf.len());
                    if room == 0 {
                        skipping = true;
                    } else {
                        let n = len.min(room);
                        buf.extend_from_slice(&chunk[..n]);
                        if n < len {
                            skipping = true;
                        }
                    }
                }
                reader.consume(len);
            }
        }
    }
}

/// The `PATH` a spawned agent gets: the caller's, plus the fallback dirs.
///
/// Appending rather than replacing keeps an explicit ordering intact while
/// making a wrapper's own lookups (`#!/usr/bin/env node`) work on a daemon whose
/// `PATH` predates the user's installers.
fn effective_path() -> std::ffi::OsString {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    for dir in fallback_dirs() {
        if !dirs.contains(dir) {
            dirs.push(dir.clone());
        }
    }
    std::env::join_paths(dirs).unwrap_or_else(|_| std::ffi::OsString::new())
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

    /// Which agents this build drives as a live session.
    ///
    /// A session is tried first and a binary that cannot be driven as one falls
    /// back to the one-shot form, so a wrapper script or an older build still
    /// works. `codex` stays one-shot: its `app-server` is not ACP.
    #[test]
    fn the_session_capable_agents_are_the_ones_with_an_acp_mode() {
        assert!(acp_capable_with(Agent::Omp, true), "omp has `omp acp`");
        assert!(
            acp_capable_with(Agent::Opencode, true),
            "opencode has `opencode acp`"
        );
        for agent in [
            Agent::Aish,
            Agent::AishExec,
            Agent::Claude,
            Agent::Codex,
            Agent::Pi,
        ] {
            assert!(
                !acp_capable_with(agent, true),
                "{agent:?} has no ACP mode this build drives"
            );
        }
    }

    /// ACP is opt-in: the environment is what opens the gate, not the agent.
    ///
    /// An ACP session ignores `--approval-mode`, so driving one without an
    /// explicit choice would grant write and execute authority that the
    /// one-shot form denies.
    #[test]
    fn a_session_needs_the_environment_to_opt_in() {
        assert!(!acp_capable_with(Agent::Omp, false));
        assert!(!acp_capable_with(Agent::Opencode, false));
    }

    /// An agent's ACP argv carries no prompt: it is a `session/prompt` request.
    #[test]
    fn the_acp_argv_carries_the_consent_and_no_prompt() {
        for (consent, expected) in [
            (Consent::ReadOnly, "always-ask"),
            (Consent::Workspace, "write"),
            (Consent::Exec, "yolo"),
        ] {
            let argv = Agent::Omp.acp_argv(consent).expect("omp has an ACP mode");
            assert_eq!(argv[0], "acp", "it is a subcommand: {argv:?}");
            assert!(
                argv.windows(2)
                    .any(|pair| pair[0] == "--approval-mode" && pair[1] == expected),
                "the consent rides in argv: {argv:?}"
            );
            assert!(
                !argv.iter().any(|arg| arg == "--no-session"),
                "a live session is the point: {argv:?}"
            );
            assert!(
                !argv.iter().any(|arg| arg == "-p" || arg == "--mode"),
                "the prompt is a request, not a flag: {argv:?}"
            );
        }
        // opencode's ACP takes no permission flag at all: its tools ask over the
        // protocol, which is the channel `crate::acp` answers.
        let opencode = Agent::Opencode
            .acp_argv(Consent::Workspace)
            .expect("opencode has an ACP mode");
        assert_eq!(opencode, vec!["acp".to_string()], "{opencode:?}");
        assert!(
            Agent::Codex.acp_argv(Consent::Workspace).is_none(),
            "no ACP client path for codex in this build"
        );
    }

    fn stub(dir: &Path, name: &str, body: &str) -> PathBuf {
        // Write-through a unique staged name and rename into place: writing
        // straight to `path` can race on the same inode when a prior child
        // from another test is still executing it, which Linux reports as
        // ETXTBSY ("Text file busy").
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

    #[test]
    fn aish_has_no_binary_and_no_argv() {
        // aish is this process: dispatching "to aish" must never spawn anything.
        assert!(Agent::Aish.binary().is_none());
        assert!(Agent::Aish
            .argv("do it", Path::new("/tmp"), Consent::Workspace)
            .is_empty());
    }

    #[test]
    fn every_external_agent_runs_headless() {
        // The regression this guards: an interactive invocation would take the
        // terminal from the panel. Each of these must ask for a one-shot run.
        let dir = Path::new("/work");
        let consent = Consent::Workspace;
        assert!(Agent::Claude
            .argv("p", dir, consent)
            .contains(&"-p".to_string()));
        assert_eq!(Agent::Codex.argv("p", dir, consent)[0], "exec");
        assert!(Agent::Omp
            .argv("p", dir, consent)
            .contains(&"-p".to_string()));
        assert_eq!(Agent::Opencode.argv("p", dir, consent)[0], "run");
        assert!(Agent::Pi
            .argv("p", dir, consent)
            .contains(&"-p".to_string()));
        for agent in Agent::EXTERNAL {
            assert!(
                agent.argv("p", dir, consent).iter().any(|arg| arg == "p"),
                "{agent:?} must carry the prompt"
            );
        }
    }

    #[test]
    fn the_permission_flags_follow_the_configured_consent() {
        // The permission a worker runs with is decided before it starts: these
        // processes cannot ask the gate, so an argv without the mode would run
        // with the agent's own default (for omp, that is provider-dependent).
        let dir = Path::new("/work/tk");
        let flags = |agent: Agent, consent: Consent| agent.argv("p", dir, consent);

        // Read-only is a real level, not a missing flag.
        assert!(flags(Agent::Claude, Consent::ReadOnly).contains(&"plan".to_string()));
        assert!(flags(Agent::Codex, Consent::ReadOnly).contains(&"read-only".to_string()));
        assert!(flags(Agent::Omp, Consent::ReadOnly).contains(&"always-ask".to_string()));
        // The workspace level writes but never executes.
        assert!(flags(Agent::Claude, Consent::Workspace).contains(&"acceptEdits".to_string()));
        assert!(flags(Agent::Codex, Consent::Workspace).contains(&"workspace-write".to_string()));
        assert!(flags(Agent::Omp, Consent::Workspace).contains(&"write".to_string()));
        // The exec level is the one a supervisor dispatch uses by default: the
        // worker gets the same tools a person would by opening the agent.
        assert!(flags(Agent::Claude, Consent::Exec).contains(&"bypassPermissions".to_string()));
        assert!(flags(Agent::Codex, Consent::Exec).contains(&"danger-full-access".to_string()));
        assert!(flags(Agent::Omp, Consent::Exec).contains(&"yolo".to_string()));
        // Only the exec level may say yolo; read/write tickets stay gated.
        for consent in [Consent::ReadOnly, Consent::Workspace] {
            for agent in Agent::EXTERNAL {
                assert!(
                    !agent.argv("p", dir, consent).iter().any(|a| a == "yolo"),
                    "{agent:?} must not run in yolo at {consent:?}"
                );
            }
        }
        // And an agent that cannot express either level in the *one-shot* form
        // says so instead of silently accepting the flag set it happens to
        // have. Over ACP it is usable: `opencode acp` takes no permission flag
        // because its tools ask over the protocol, which this build answers.
        assert!(!Agent::Opencode.support(Consent::ReadOnly));
        assert_eq!(
            Agent::Opencode.unsupported_reason(Consent::Workspace),
            None,
            "opencode is dispatchable as a session"
        );
        assert!(
            Agent::Pi.unsupported_reason(Consent::Workspace).is_some(),
            "pi has no ACP mode and no permission flag"
        );
    }

    #[test]
    fn a_daemon_finds_an_agent_installed_in_the_user_prefix() {
        // The regression: a supervisor daemon started from a session whose PATH
        // predates the user's installers (`~/.local/bin`) reported "no coding
        // agent installed" on a machine where `omp` runs all day.
        let dirs = fallback_dirs();
        assert!(
            dirs.iter().any(|dir| dir.ends_with(".local/bin")),
            "the per-user prefix must be searched: {dirs:?}"
        );
        // PATH wins when it can answer: the fallback is a fallback.
        let tmp = tempfile::tempdir().unwrap();
        stub(tmp.path(), "omp", "#!/bin/sh\necho hi\n");
        let found = probe_in(tmp.path().as_os_str());
        let omp = found.iter().find(|one| one.agent == Agent::Omp).unwrap();
        assert_eq!(omp.path.as_deref(), Some(tmp.path().join("omp").as_path()));
        // …and the strict variant does not consult them at all, so a test can
        // assert "nothing installed" on a machine that has agents.
        let exact = probe_exact_in(std::ffi::OsStr::new(""));
        assert!(exact.iter().all(|one| !one.available()), "{exact:?}");
    }

    #[test]
    fn an_agent_that_refuses_its_first_run_is_not_usable() {
        // A file with an execute bit is not an agent. Discovery says "present";
        // the preflight is what says whether dispatching is worth a ticket.
        let tmp = tempfile::tempdir().unwrap();
        let program = stub(
            tmp.path(),
            "omp",
            "#!/bin/sh\necho 'not logged in' >&2\nexit 7\n",
        );
        let readiness = preflight(&program, Agent::Omp);
        match &readiness {
            Readiness::Refused(reason) => assert!(
                reason.contains("not logged in"),
                "the refusal must carry the agent's own words: {reason}"
            ),
            other => panic!("expected a refusal, got {other:?}"),
        }
        let one = Availability {
            agent: Agent::Omp,
            path: Some(program.clone()),
            readiness,
        };
        assert!(one.available(), "the file is still there");
        assert!(!one.usable(), "but it must not be dispatched to");
    }

    #[test]
    fn a_path_only_probe_starts_nothing_and_is_still_usable() {
        // The shipped behaviour: discovery must not spend the person's model
        // quota. `Unknown` means "present, not proven", and dispatch accepts it
        // — a broken agent then fails one ticket instead of costing a request
        // per roster.
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("ran");
        stub(
            tmp.path(),
            "omp",
            &format!("#!/bin/sh\n: > '{}'\necho READY\n", marker.display()),
        );
        let found = probe_in(tmp.path().as_os_str());
        let omp = found.iter().find(|one| one.agent == Agent::Omp).unwrap();
        assert_eq!(omp.readiness, Readiness::Unknown);
        assert!(omp.usable(), "unknown readiness is not a refusal");
        assert!(!marker.exists(), "the probe must not start the agent");
    }

    #[test]
    fn a_preflight_that_answers_marks_the_agent_usable() {
        let tmp = tempfile::tempdir().unwrap();
        // The stub ignores its arguments and answers; a real one takes a few
        // seconds, which is why `PREFLIGHT_BUDGET` is generous.
        let program = stub(tmp.path(), "claude", "#!/bin/sh\necho READY\n");
        assert_eq!(preflight(&program, Agent::Claude), Readiness::Verified);
        let one = Availability {
            agent: Agent::Claude,
            path: Some(program),
            readiness: Readiness::Verified,
        };
        assert!(one.usable());
    }

    #[test]
    fn a_prompt_that_starts_with_a_dash_is_never_read_as_a_flag() {
        // A ticket prompt quoting a command ("-p is how you…") made omp answer
        // `unknown flag: -p …` and exit 2 — the agent never saw the task, and
        // the ticket reported a refusal that looked like a missing login.
        let dir = Path::new("/work/tk");
        let prompt = "--help me fix the parser";
        for agent in Agent::EXTERNAL {
            let argv = agent.argv(prompt, dir, Consent::Workspace);
            let at = argv
                .iter()
                .position(|arg| arg == prompt)
                .unwrap_or_else(|| panic!("{agent:?} must carry the prompt: {argv:?}"));
            assert!(
                argv[..at].iter().any(|arg| arg == "--") || argv.join(" ").contains("=--help"),
                "{agent:?} must stop option parsing before the prompt: {argv:?}"
            );
        }
        // `aish --exec` takes the prompt as a value, so it needs `=` instead.
        let exec = Agent::AishExec.argv(prompt, dir, Consent::Workspace);
        assert_eq!(exec[0], format!("--exec={prompt}"));
    }

    #[test]
    fn agents_with_a_directory_flag_receive_the_ticket_directory() {
        let dir = Path::new("/work/tk-1");
        let consent = Consent::Workspace;
        assert!(Agent::Codex
            .argv("p", dir, consent)
            .contains(&"/work/tk-1".to_string()));
        assert!(Agent::Omp
            .argv("p", dir, consent)
            .contains(&"/work/tk-1".to_string()));
        // Agents without one rely on the child's cwd, set by `invoke_program`.
        assert!(!Agent::Claude
            .argv("p", dir, consent)
            .iter()
            .any(|a| a.contains("/work")));
    }

    #[test]
    fn a_ticket_under_home_is_not_relocated_by_omp() {
        // omp moves out of `~` into a temp dir unless told otherwise; a ticket
        // directory lives under the data dir, so without the flag the work would
        // land somewhere else than the ticket.
        let home = home_dir();
        let under_home = home.join(".local/share/aish/work/tk-1");
        assert!(Agent::Omp
            .argv("p", &under_home, Consent::Workspace)
            .contains(&"--allow-home".to_string()));
        // Outside home the flag is pointless noise, so it is not passed.
        let outside = Path::new("/tmp/tk-1");
        assert!(!Agent::Omp
            .argv("p", outside, Consent::Workspace)
            .contains(&"--allow-home".to_string()));
    }

    #[test]
    fn the_streaming_argv_differs_from_the_text_argv_only_by_its_output_flags() {
        let dir = Path::new("/work/tk-1");
        let consent = Consent::Workspace;
        for agent in [Agent::Omp, Agent::Codex, Agent::Claude] {
            let text = agent.argv("do it", dir, consent);
            let stream = agent
                .stream_argv("do it", dir, consent)
                .unwrap_or_else(|| panic!("{agent:?} has a stream mode here"));
            // The prompt is carried identically, and so is every policy flag:
            // the streaming form must not be a way to run with other authority.
            assert!(
                stream.iter().any(|arg| arg == "do it"),
                "{agent:?} must carry the prompt: {stream:?}"
            );
            assert!(
                text.iter()
                    .filter(|arg| *arg != "-p" && **arg != "--")
                    .all(|arg| { stream.iter().any(|candidate| candidate == arg) }),
                "{agent:?} dropped a text-mode argument: {text:?} -> {stream:?}"
            );
        }

        // omp: `--mode json`, before the `--` that ends option parsing.
        let omp = Agent::Omp
            .stream_argv("do it", dir, Consent::Workspace)
            .expect("omp streams");
        let mode = omp.iter().position(|arg| arg == "--mode").expect("--mode");
        assert_eq!(omp.get(mode + 1).map(String::as_str), Some("json"));
        let dash = omp.iter().position(|arg| arg == "--").expect("--");
        assert!(mode < dash, "{omp:?}");
        assert_eq!(omp.last().map(String::as_str), Some("do it"));

        // codex: `--json` right after the subcommand.
        let codex = Agent::Codex
            .stream_argv("do it", dir, Consent::Workspace)
            .expect("codex streams");
        assert_eq!(codex.first().map(String::as_str), Some("exec"));
        assert_eq!(codex.get(1).map(String::as_str), Some("--json"));
        assert!(codex.contains(&"-C".to_string()), "{codex:?}");
        assert!(codex.contains(&"workspace-write".to_string()), "{codex:?}");

        // `[INFERENCE]` claude: documented stream flags, text-mode policy tail.
        let claude = Agent::Claude
            .stream_argv("do it", dir, Consent::Workspace)
            .expect("claude streams");
        assert_eq!(claude.first().map(String::as_str), Some("-p"));
        assert!(claude.contains(&"stream-json".to_string()), "{claude:?}");
        assert!(claude.contains(&"--verbose".to_string()), "{claude:?}");
        assert!(
            claude.contains(&"--permission-mode".to_string())
                && claude.contains(&"acceptEdits".to_string()),
            "{claude:?}"
        );

        // The read-only policy reaches the stream argv too.
        let read_only = Agent::Omp
            .stream_argv("do it", dir, Consent::ReadOnly)
            .expect("omp streams");
        assert!(
            read_only.contains(&"always-ask".to_string()),
            "{read_only:?}"
        );

        // No JSON mode: the text form is what runs.
        for agent in [Agent::Aish, Agent::AishExec, Agent::Opencode, Agent::Pi] {
            assert!(agent
                .stream_argv("do it", dir, Consent::Workspace)
                .is_none());
        }
    }

    #[test]
    fn a_prompt_that_starts_with_a_dash_stays_a_prompt_in_stream_mode() {
        let prompt = "--help me fix the parser";
        for agent in [Agent::Omp, Agent::Codex, Agent::Claude] {
            let argv = agent
                .stream_argv(prompt, Path::new("/work/tk"), Consent::Workspace)
                .unwrap_or_else(|| panic!("{agent:?} streams"));
            let at = argv
                .iter()
                .position(|arg| arg == prompt)
                .unwrap_or_else(|| panic!("{agent:?} must carry the prompt: {argv:?}"));
            assert!(
                argv[..at].iter().any(|arg| arg == "--"),
                "{agent:?} must stop option parsing before the prompt: {argv:?}"
            );
        }
    }

    #[test]
    fn probe_reports_what_is_installed() {
        let tmp = tempfile::tempdir().unwrap();
        stub(tmp.path(), "codex", "#!/bin/sh\nexit 0\n");
        let found = probe_exact_in(tmp.path().as_os_str());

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
            Consent::Workspace,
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
        let raw =
            "stub-session -------- user refactor the whole module and migrate every call site \
warning: Model metadata for `example-model` not found. Defaulting to fallback metadata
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
            Consent::ReadOnly,
        ) {
            Err(Failure::Exited { code, stderr }) => {
                assert_eq!(code, Some(3));
                assert!(stderr.contains("not logged in"), "{stderr}");
            }
            other => panic!("expected Exited, got {other:?}"),
        }
    }

    #[test]
    fn a_failure_reason_reads_as_a_sentence_not_a_debug_dump() {
        // Observed on the shipped binary through a real daemon: a logged-out
        // CLI's refusal reached the board as `codex exited Some(7): access
        // denied: not logged in` — the number a person needs was wrapped in a
        // Rust `Option` rendering. A signal death is the other half: there is
        // no code, and `None` is not a fact either.
        let refused = Failure::Exited {
            code: Some(7),
            stderr: "access denied: not logged in".to_string(),
        };
        assert_eq!(
            refused.to_string(),
            "exited with code 7: access denied: not logged in"
        );
        assert!(!refused.to_string().contains("Some("), "{refused}");

        let signalled = Failure::Exited {
            code: None,
            stderr: String::new(),
        };
        assert_eq!(signalled.to_string(), "was killed by a signal");
        assert!(!signalled.to_string().contains("None"), "{signalled}");
    }

    #[test]
    fn an_oversized_stdout_line_is_capped_and_the_next_line_still_parses() {
        // The reader's contract: a line longer than the cap is truncated and
        // the rest is skipped up to the next newline, so the following event is
        // not glued onto the tail of the long one.
        let mut raw: Vec<u8> = vec![b'x'; MAX_LINE_BYTES + 500];
        raw.push(b'\n');
        raw.extend_from_slice(b"next\n");
        let mut reader = std::io::BufReader::new(&raw[..]);
        let mut buf: Vec<u8> = Vec::new();
        assert_eq!(
            read_capped_line(&mut reader, &mut buf).unwrap(),
            MAX_LINE_BYTES
        );
        assert_eq!(buf.len(), MAX_LINE_BYTES);
        assert_eq!(read_capped_line(&mut reader, &mut buf).unwrap(), 4);
        assert_eq!(buf, b"next");
        // End of input is a zero-byte read, not an error.
        assert_eq!(read_capped_line(&mut reader, &mut buf).unwrap(), 0);
    }

    #[test]
    fn a_raw_line_is_truncated_for_display() {
        let long = "y".repeat(MAX_RAW_LINE_CHARS + 10);
        let short = truncate_chars(&long, MAX_RAW_LINE_CHARS);
        assert_eq!(short.chars().count(), MAX_RAW_LINE_CHARS + 1);
        assert!(short.ends_with('…'));
        // Text under the cap is untouched, CJK characters included.
        let cjk = "中文提示";
        assert_eq!(truncate_chars(cjk, MAX_RAW_LINE_CHARS), cjk);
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
            Consent::ReadOnly,
        );

        assert!(matches!(outcome, Err(Failure::Timeout(_))), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "killed promptly"
        );
    }

    #[test]
    fn a_stopped_agent_is_killed_with_its_whole_process_group() {
        // An external agent has no channel back, so a stop can only reach it by
        // killing it. The grandchild is the assertion: killing the pid alone
        // leaves whatever the launcher started running, and that is the process
        // a person sees still burning time after the board says "idle".
        let tmp = tempfile::tempdir().unwrap();
        let proof = tmp.path().join("sleeping.pid");
        let program = stub(
            tmp.path(),
            "omp",
            &format!(
                "#!/bin/sh\n\
                 sleep 120 &\n\
                 echo $! > '{}'\n\
                 wait\n",
                proof.display()
            ),
        );
        let cancel = crate::runtime::CancelToken::new();
        let stopper = cancel.clone();
        let watchdog = std::thread::spawn(move || {
            // Give the child time to start its own child, then stop the turn.
            std::thread::sleep(Duration::from_millis(700));
            stopper.cancel();
        });
        let started = Instant::now();
        let outcome = invoke_cancellable(
            &program,
            Agent::Omp,
            "x",
            tmp.path(),
            Duration::from_secs(120),
            Consent::Workspace,
            Some(&cancel),
        );
        watchdog.join().unwrap();

        assert_eq!(outcome, Err(Failure::Cancelled), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "a stop must not wait out the budget: {:?}",
            started.elapsed()
        );

        // The grandchild must be gone too. A zombie still answers `kill(pid,0)`,
        // so the state is read from `/proc` and the check waits for the signal
        // to land and for the reaper to run.
        let grandchild: u32 = std::fs::read_to_string(&proof)
            .expect("the launcher wrote its child's pid")
            .trim()
            .parse()
            .expect("pid");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut alive = true;
        while Instant::now() < deadline {
            alive = std::fs::read_to_string(format!("/proc/{grandchild}/stat"))
                .ok()
                .and_then(|stat| {
                    stat.rsplit_once(") ")
                        .map(|(_, rest)| !rest.starts_with('Z'))
                })
                .unwrap_or(false);
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !alive,
            "the agent's group must be killed, not only its pid ({grandchild} still ran)"
        );
    }

    #[test]
    fn a_missing_binary_is_an_error_not_a_panic() {
        // An empty search path: whatever is installed on this machine, a probe
        // here finds nothing, and that must be a clean error.
        let found = probe_exact_in(std::ffi::OsStr::new(""));
        assert!(found.iter().all(|one| !one.available()), "{found:?}");
    }

    #[test]
    fn an_agent_that_says_nothing_is_not_an_answer() {
        let tmp = tempfile::tempdir().unwrap();
        // A dedicated stub name: sibling tests spawn agents in their own
        // tempdirs, but `invoke_program_with` writes its log into `dir`, and
        // two concurrent tests that shared a dir would race the file. A unique
        // program name keeps this test's dir self-contained.
        let program = stub(tmp.path(), "opencode-quiet", "#!/bin/sh\nexit 0\n");
        let outcome = invoke_program(
            &program,
            Agent::Opencode,
            "x",
            tmp.path(),
            Duration::from_secs(10),
            Consent::Workspace,
        );
        assert_eq!(outcome, Err(Failure::Empty));
    }

    #[test]
    fn the_first_directory_on_path_wins_when_two_agents_shadow_each_other() {
        // A person with two `omp` installs — a stale shim earlier on `PATH` and
        // the working one later — must get the first, because `PATH` is an
        // explicit ordering. Resolving to the last would run a binary the
        // person had deliberately overridden.
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let shadowed = stub(first.path(), "omp", "#!/bin/sh\necho first\n");
        let later = stub(second.path(), "omp", "#!/bin/sh\necho second\n");
        let path = std::env::join_paths([first.path(), second.path()]).unwrap();
        let found = probe_exact_in(path.as_os_str());

        let omp = found.iter().find(|one| one.agent == Agent::Omp).unwrap();
        assert_eq!(
            omp.path.as_deref(),
            Some(shadowed.as_path()),
            "the earlier directory must shadow the later one"
        );
        assert_ne!(omp.path.as_deref(), Some(later.as_path()));
        // …and only one entry exists per agent: a shadowed copy is not a second
        // rung, so the ladder cannot try the same tool twice.
        assert_eq!(
            found.iter().filter(|one| one.agent == Agent::Omp).count(),
            1
        );
        // A non-executable file in the earlier directory is not a shadow: the
        // search skips it and keeps looking rather than reporting "installed".
        let shadow = tempfile::tempdir().unwrap();
        std::fs::write(shadow.path().join("codex"), "not a program").unwrap();
        let path = std::env::join_paths([shadow.path(), second.path()]).unwrap();
        let with_codex = stub(second.path(), "codex", "#!/bin/sh\necho second\n");
        let found = probe_exact_in(path.as_os_str());
        let codex = found.iter().find(|one| one.agent == Agent::Codex).unwrap();
        assert_eq!(codex.path.as_deref(), Some(with_codex.as_path()));
    }

    #[test]
    fn an_agent_that_cannot_run_headless_is_visible_but_never_dispatched() {
        // The roster answers "what exists"; dispatch answers "what may run".
        // `opencode` and `pi` are real programs with no non-interactive
        // permission flag, so they are found, listed, and refused — showing
        // them as runnable would send a ticket to a tool that cannot obey the
        // policy.
        let tmp = tempfile::tempdir().unwrap();
        stub(tmp.path(), "opencode", "#!/bin/sh\necho hi\n");
        stub(tmp.path(), "pi", "#!/bin/sh\necho hi\n");
        let found = probe_exact_in(tmp.path().as_os_str());
        for agent in [Agent::Opencode, Agent::Pi] {
            let one = found.iter().find(|entry| entry.agent == agent).unwrap();
            assert!(one.available(), "{agent:?} is installed");
            assert!(
                one.usable(),
                "{agent:?} was found and did not refuse a probe"
            );
            for consent in [Consent::ReadOnly, Consent::Workspace] {
                assert!(
                    !agent.support(consent),
                    "{agent:?} cannot honour {consent:?} in the one-shot form"
                );
                // opencode is usable as a session (`opencode acp` asks over the
                // protocol); pi has neither form.
                let session_capable = agent.acp_argv(consent).is_some();
                assert_eq!(
                    agent.unsupported_reason(consent).is_none(),
                    session_capable,
                    "{agent:?}: a session mode is the only thing that makes it usable"
                );
            }
        }
        // The rest of the roster is not implied: a stub for one agent does not
        // make the others appear.
        for agent in [Agent::Claude, Agent::Codex] {
            let one = found.iter().find(|entry| entry.agent == agent).unwrap();
            assert!(!one.available(), "{agent:?} is not installed here");
            assert!(!one.usable());
        }
    }
}
