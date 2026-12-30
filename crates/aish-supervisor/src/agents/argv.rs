use std::path::{Path, PathBuf};

use super::model::{Agent, Consent};
use super::probe::home_dir;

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
