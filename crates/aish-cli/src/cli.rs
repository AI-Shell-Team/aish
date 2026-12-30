//! Clap definitions for the `aish` command line.

use clap::{Parser, Subcommand};

use crate::{agent_cmd, models_auth};

/// AI Shell - A shell with built-in LLM capabilities
#[derive(Parser)]
#[command(
    name = "aish",
    version,
    about = "AI Shell - A shell with built-in LLM capabilities"
)]
pub(crate) struct Cli {
    /// LLM model to use
    #[arg(long, short = 'm')]
    pub(crate) model: Option<String>,

    /// API key for the LLM provider
    #[arg(long)]
    pub(crate) api_key: Option<String>,

    /// API base URL for the LLM provider
    #[arg(long)]
    pub(crate) api_base: Option<String>,

    /// Wire protocol: auto, openai-completions, openai-responses,
    /// anthropic-messages, or google-generative-ai
    #[arg(long)]
    pub(crate) api: Option<String>,

    /// Path to configuration file
    #[arg(long)]
    pub(crate) config: Option<String>,

    /// Continue: attach to an existing live session or pick from a list
    #[arg(short = 'c', long = "continue")]
    pub(crate) continue_session: bool,

    #[arg(long, hide = true)]
    pub(crate) sandbox_daemon: bool,

    #[arg(long, hide = true)]
    pub(crate) sandbox_socket: Option<String>,

    #[arg(long, hide = true)]
    pub(crate) sandbox_worker: bool,

    // Hidden entry point: run as PTY daemon holding a bash session.
    #[arg(long, hide = true)]
    pub(crate) pty_daemon: bool,

    // Unix socket path for the PTY daemon to listen on.
    #[arg(long, hide = true)]
    pub(crate) pty_socket: Option<String>,

    // Session UUID the PTY daemon is bound to.
    #[arg(long, hide = true)]
    pub(crate) pty_session: Option<String>,

    // Kill every active PTY daemon session and exit.
    #[arg(long, hide = true)]
    pub(crate) kill_pty_session: bool,

    // Attach to an existing PTY daemon via socket path (raw terminal passthrough).
    #[arg(long, hide = true)]
    pub(crate) pty_attach: Option<String>,

    // Hidden entry point: run as the shared AI agent daemon.
    #[arg(long, hide = true)]
    pub(crate) agent_daemon: bool,

    // Unix socket path for the agent daemon to listen on.
    #[arg(long, hide = true)]
    pub(crate) agent_socket: Option<String>,

    // Hidden entry point: run as the resident supervisor daemon.
    #[arg(long, hide = true)]
    pub(crate) supervisor_daemon: bool,

    // Unix socket path for the supervisor daemon to listen on.
    #[arg(long, hide = true)]
    pub(crate) supervisor_socket: Option<String>,

    // Path to a scripted worker script (JSON lines of turns) for the supervisor
    // daemon. Test-only: it replaces the model-backed worker with a deterministic
    // one while every other part of the daemon stays the real thing.
    #[arg(long, hide = true)]
    pub(crate) supervisor_script: Option<String>,

    // --- Remote C/S extensions (issues #586/#587/#588), agent side ---
    // List local PTY sessions as JSON lines (remote discovery helper).
    #[arg(long, hide = true)]
    pub(crate) remote_sessions: bool,

    // Attach to a local PTY session and pipe the frame protocol on stdio
    // (remote attach transport helper).
    #[arg(long, hide = true)]
    pub(crate) remote_attach: Option<String>,

    // Report the installed remote policy as JSON ('remote policy show').
    #[arg(long, hide = true)]
    pub(crate) remote_policy_show: bool,

    // Install a policy envelope passed as an argument; prints a JSON verdict.
    #[arg(long, hide = true)]
    pub(crate) remote_policy_install: Option<String>,

    // Install a policy envelope read from stdin (used by `remote policy-push`
    // to avoid ssh argument-joining issues); prints a JSON verdict.
    #[arg(long, hide = true)]
    pub(crate) remote_policy_install_stdin: bool,

    // Rename a remote-visible session: "<session-id> <new-name>".
    #[arg(long, hide = true)]
    pub(crate) remote_session_rename: Option<String>,

    // Kill a remote-visible session by UUID.
    #[arg(long, hide = true)]
    pub(crate) remote_session_kill: Option<String>,

    // Stream a session's recorded terminal output ("<id> [--tail N]").
    #[arg(long, hide = true)]
    pub(crate) remote_session_replay: Option<String>,

    // Tail count for --remote-session-replay.
    #[arg(long, hide = true)]
    pub(crate) replay_tail: Option<usize>,

    // Print audit events since --since as JSON lines.
    #[arg(long, hide = true)]
    pub(crate) remote_audit_events: bool,

    // Run whitelisted read-only diagnostics; prints JSON lines.
    #[arg(long, hide = true)]
    pub(crate) remote_diagnose: bool,

    // Checks list for --remote-diagnose.
    #[arg(long, hide = true)]
    pub(crate) checks: Option<String>,

    // Read-only enforcement flag for --remote-diagnose (read-only is
    // structural via the whitelist; this flag is accepted for symmetry).
    #[arg(long, hide = true)]
    pub(crate) enforce_read_only: bool,

    // Since timestamp (RFC 3339) for --remote-audit-events.
    #[arg(long, hide = true)]
    pub(crate) since: Option<String>,

    /// Non-interactive: run one prompt, print the answer, exit.
    ///
    /// This is the shape an outer agent uses to call aish as a worker, and the
    /// reason a machine with nothing else installed can still be supervised:
    /// the supervisor dispatches to `aish exec` when no coding agent exists.
    #[arg(long)]
    pub(crate) exec: Option<String>,

    /// Working directory for `--exec`.
    #[arg(long)]
    pub(crate) exec_cwd: Option<String>,

    /// Turn budget for `--exec` (default: `supervisor.max_turns`, else the
    /// shared worker budget).
    ///
    /// The fallback is `worker_turns_from_config`: `supervisor.max_turns` from
    /// the config, i.e. [`aish_supervisor_exec::DEFAULT_WORKER_TURNS`] when the
    /// key is absent. One number for every worker rung — a worker dispatched as
    /// `aish --exec` must get the budget the supervisor's ladder promises, not
    /// a second number that drifts from it. The supervisor passes this flag
    /// explicitly when it spawns a child, so the child inherits the config's
    /// value without reading the config itself.
    #[arg(long)]
    pub(crate) exec_turns: Option<u32>,

    /// Ticket this process is working on, when the supervisor started it.
    ///
    /// Reported over the worker channel so the board can match the child to
    /// its row even if the environment was sanitised on the way in. Hidden:
    /// the supervisor passes it, a person never types it.
    #[arg(long, hide = true)]
    pub(crate) exec_ticket: Option<String>,

    #[command(subcommand)]
    pub(crate) command: Option<Commands>,
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Run the AI Shell — creates a new PTY session by default.
    /// Use --continue/-c to attach to an existing live session.
    Run,

    /// Kill PTY session(s) by ID prefix. Supports multiple IDs and `all`.
    Kill {
        /// Session ID(s) to kill (prefix match). Use `all` to kill every session.
        ids: Vec<String>,
    },

    /// Kill all PTY sessions
    KillAll,

    /// Resume a previous AI Shell session
    Resume {
        /// Session UUID to resume
        session_id: String,
    },

    /// Show information about AI Shell
    Info,

    /// Run interactive setup
    Setup,

    /// Show model usage status
    ModelsUsage,

    /// Check tool calling support for a model
    CheckToolSupport {
        /// Model name to check
        #[arg(long)]
        model: Option<String>,

        /// API base URL
        #[arg(long)]
        api_base: Option<String>,

        /// API key
        #[arg(long)]
        api_key: Option<String>,
    },

    /// Check Langfuse observability connectivity
    CheckLangfuse {
        /// Langfuse public key
        #[arg(long)]
        public_key: Option<String>,

        /// Langfuse secret key
        #[arg(long)]
        secret_key: Option<String>,

        /// Langfuse host URL
        #[arg(long)]
        host: Option<String>,
    },

    /// Update aish to the latest version
    Update {
        #[arg(long)]
        check_only: bool,
        #[arg(long, short = 'p')]
        pre_release: bool,
    },

    /// Uninstall aish
    Uninstall {
        #[arg(long)]
        purge: bool,
    },

    /// Manage provider authentication
    ModelsAuth {
        #[arg(long)]
        provider: Option<String>,
        #[arg(long, default_value = "")]
        model: String,
        #[arg(long, default_value = "true")]
        set_default: bool,
        #[arg(long, default_value = "browser")]
        auth_flow: models_auth::AuthFlow,
        #[arg(long, default_value = "false")]
        force: bool,
        #[arg(long, default_value = "true")]
        open_browser: bool,
        #[arg(long, default_value_t = 8402)]
        callback_port: u16,
        #[arg(long)]
        config: Option<String>,
    },

    /// Run system diagnostics
    Doctor {
        /// Attempt to auto-fix issues
        #[arg(long)]
        fix: bool,
        /// Output results as machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Search, install, and manage skills
    Skill {
        #[command(subcommand)]
        action: SkillSubcommand,
    },

    /// Hidden advanced/debug/automation client for the shared AI agent daemon
    #[command(hide = true)]
    Agent {
        #[command(subcommand)]
        action: agent_cmd::AgentAction,
    },

    /// Remote C/S extensions: take over sessions, distribute policy,
    /// collect audit, run fleet diagnostics over SSH
    #[command(after_help = "Quick start:
  aish remote host add prod-1 root@10.10.17.130
  aish remote session list --host prod-1
  aish remote session attach --host prod-1")]
    Remote {
        #[command(subcommand)]
        action: RemoteSubcommand,
    },
}

/// Subcommands for `aish remote`.
#[derive(Subcommand)]
pub(crate) enum RemoteSubcommand {
    /// Manage known remote hosts
    Host {
        #[command(subcommand)]
        action: RemoteHostAction,
    },
    /// Inspect and take over shell sessions on a remote host
    Session {
        #[command(subcommand)]
        action: RemoteSessionAction,
    },
    /// Inspect and distribute security policies
    Policy {
        #[command(subcommand)]
        action: RemotePolicyAction,
    },
    /// Pull audit events from a remote host into the local audit store
    Audit {
        #[command(subcommand)]
        action: RemoteAuditAction,
    },
    /// Run whitelisted read-only diagnostics across hosts
    Diag {
        #[command(subcommand)]
        action: RemoteDiagAction,
    },
    /// Self-check the remote C/S setup on a host
    Doctor {
        /// Remote host (alias or user@host)
        #[arg(long)]
        host: String,
    },
    /// Manage the local admin keypair and policy signers
    Admin {
        #[command(subcommand)]
        action: RemoteAdminAction,
    },
}

#[derive(Subcommand)]
pub(crate) enum RemoteAdminAction {
    /// Generate the admin keypair used to sign policy envelopes
    Keygen,
    /// Show the admin public key (distribute this to target hosts)
    ShowKey,
    /// Register an admin public key on THIS host (target side)
    AddSigner {
        /// Admin public key (64 hex chars)
        public_key: String,
    },
    /// List configured policy signers on THIS host
    ListSigners,
    /// Show THIS host's operator identity public key (register on targets)
    ShowIdentity,
    /// Register a trusted operator on THIS host (target side)
    TrustOperator {
        /// Operator public key (64 hex chars)
        public_key: String,
    },
    /// List trusted operators on THIS host
    ListOperators,
    /// Remove a trusted operator from THIS host
    UntrustOperator {
        /// Operator public key (64 hex chars)
        public_key: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum RemoteHostAction {
    /// List configured remote hosts
    List,
    /// Add a remote host alias
    Add {
        /// Short alias to use with --host
        name: String,
        /// ssh target (user@host)
        target: String,
        /// Remote aish binary path if not in a standard location
        #[arg(long)]
        remote_bin: Option<String>,
        /// Group tags (repeatable). Select with --host group:<tag>
        #[arg(long = "group")]
        groups: Vec<String>,
        /// ssh password (used with sshpass). Prefer AISH_REMOTE_PASSWORD
        /// in production: it is not persisted anywhere.
        #[arg(long)]
        password: Option<String>,
    },
    /// Remove a remote host alias
    Remove { name: String },
}

#[derive(Subcommand)]
pub(crate) enum RemoteSessionAction {
    /// List sessions on a remote host with state and controller
    List {
        /// Remote host (alias or user@host)
        #[arg(long)]
        host: String,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Attach the local terminal to a remote session
    ///
    /// The session id may be a full UUID, a unique name, or a unique prefix.
    /// Omit it to pick interactively. While the session has a live
    /// controller you will join as a read-only observer.
    Attach {
        /// Remote host (alias or user@host)
        #[arg(long)]
        host: String,
        /// Session name, prefix, or UUID
        session: Option<String>,
    },
    /// Rename a remote session
    Rename {
        /// Remote host (alias or user@host)
        #[arg(long)]
        host: String,
        /// Session name, prefix, or UUID
        session: String,
        /// New name
        #[arg(long)]
        to: String,
    },
    /// Kill a remote session
    Kill {
        /// Remote host (alias or user@host)
        #[arg(long)]
        host: String,
        /// Session name, prefix, or UUID
        session: String,
    },
    /// Replay a recorded session's terminal output
    ///
    /// Prints the session's recorded terminal output (asciinema-compatible
    /// capture) to stdout. Works for live and exited sessions alike.
    Replay {
        /// Remote host (alias or user@host)
        #[arg(long)]
        host: String,
        /// Session name, prefix, or UUID
        session: String,
        /// Show only the last N lines
        #[arg(long)]
        tail: Option<usize>,
    },
}

#[derive(Subcommand)]
pub(crate) enum RemotePolicyAction {
    /// Validate and install a policy on a remote host
    ///
    /// Version is auto-incremented per host. Add --diff to preview the
    /// change against the currently installed policy before pushing.
    Push {
        /// Remote host (alias or user@host)
        #[arg(long)]
        host: String,
        /// Local policy YAML file to install
        #[arg(long)]
        policy: String,
        /// Target globs the remote host must match (empty = any host)
        #[arg(long, default_value = "*")]
        targets: String,
        /// Override the auto-incremented version
        #[arg(long)]
        version: Option<u64>,
        /// Show the diff against the installed policy and ask before pushing
        #[arg(long)]
        diff: bool,
        /// Skip the confirmation prompt (for scripts)
        #[arg(long)]
        yes: bool,
    },
    /// Show the currently effective policy on a remote host
    Show {
        /// Remote host (alias or user@host)
        #[arg(long)]
        host: String,
    },
    /// Policy drift detection across hosts
    ///
    /// Compares each host's installed policy version/issuer against the
    /// local expectation (what we last pushed) and flags hosts that are
    /// missing updates or whose policy changed outside this control host.
    /// Omit --host to scan every configured alias.
    Status {
        /// Remote hosts, comma-separated (aliases, ssh targets, group:tags);
        /// defaults to all configured aliases
        #[arg(long)]
        host: Option<String>,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum RemoteAuditAction {
    /// Pull remote audit events into the local audit store
    ///
    /// Incremental: pulls events newer than the last sync cursor for this
    /// host and merges them with deduplication. Delete the cursor file
    /// (~/.config/aish/remote-sync/<host>.ts) to re-pull everything.
    Pull {
        /// Remote host (alias or user@host)
        #[arg(long)]
        host: String,
        /// Local audit DB path (defaults to the standard session DB)
        #[arg(long)]
        db: Option<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum RemoteDiagAction {
    /// Run whitelisted read-only checks across hosts and save the task
    Run {
        /// Comma-separated hosts (aliases or user@host). Also accepts a
        /// single host, matching the rest of the CLI's --host flag.
        #[arg(long, alias = "host")]
        hosts: String,
        /// Comma-separated check names (svc, ports, logs, disk, load)
        #[arg(long)]
        checks: String,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// List saved diagnostic tasks
    List,
    /// Show a saved task's per-host status and results
    Status {
        /// Task id (from 'aish remote diag list')
        task: String,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Re-run only the hosts that failed in a saved task
    Retry {
        /// Task id (from 'aish remote diag list')
        task: String,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
}

/// Subcommands for `aish skill`.
#[derive(Subcommand)]
pub(crate) enum SkillSubcommand {
    /// Search for skills in registries
    Search {
        /// Search keywords
        query: Vec<String>,
        /// Max results
        #[arg(long, default_value = "20")]
        limit: usize,
    },
    /// Install a skill from a registry
    Install {
        /// Skill ID (e.g. "skills_sh/my-skill")
        skill_id: String,
    },
    /// Verify an installed skill
    Verify {
        /// Skill name
        name: String,
    },
    /// List installed skills
    List,
    /// Remove an installed skill
    Remove {
        /// Skill name
        name: String,
    },
    /// Mark a reviewed skill as trusted (remove quarantine)
    Trust {
        /// Skill name
        name: String,
    },
    /// Print a skill's files for manual review
    Vet {
        /// Skill name
        name: String,
    },
    /// Manage registry sources
    Registry {
        #[command(subcommand)]
        action: RegistryAction,
    },
}

/// Subcommands for `aish skill registry`.
#[derive(Subcommand)]
pub(crate) enum RegistryAction {
    /// List configured registries
    List,
    /// Add a new registry source
    Add {
        name: String,
        #[arg(long)]
        r#type: String,
        #[arg(long)]
        url: String,
    },
    /// Remove a registry source
    Remove { name: String },
}
