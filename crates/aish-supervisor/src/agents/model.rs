use std::path::PathBuf;
use std::time::Duration;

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
