//! Worker execution for the aish supervisor.
//!
//! The supervisor crate decides *who* runs a ticket ([`aish_supervisor::plan`]);
//! this crate is *how* a worker actually runs. [`DetachedExecutor`] implements
//! [`aish_supervisor::Executor`]: each ticket gets its own sub-session, its own
//! working directory and (for the bash tool) its own PTY, runs to completion on
//! one thread, and reports back through a [`aish_supervisor::Delivery`].
//!
//! Everything here is process-agnostic: it borrows a [`aish_llm::LlmSession`]
//! and a tool list, never a shell. That is what lets the same executor run
//! inside the REPL process (in-process supervisor) and inside the resident
//! supervisor daemon.
//!
//! # Tool appendix caveat
//!
//! `aish_llm::spawn` with a `None` system message leaves the sub-session
//! without the tool appendix, and the model then answers with tool-call *text*
//! instead of calling anything. Workers therefore pass an empty system message
//! (`Some(String::new())`), which keeps the appendix.

use aish_config::ConfigModel;
use aish_llm::LlmSession;
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

/// How many lines of a ticket's window are retained per ticket.
pub const WORKER_OUTPUT_LINES: usize = 200;

/// Recent worker output per ticket, newest last. Written by worker threads and
/// read by the fullscreen panel; a bounded ring keeps a long task from growing
/// without bound.
pub type WorkerOutput = Arc<Mutex<HashMap<String, VecDeque<String>>>>;

/// Build the LLM session every worker sub-session derives from.
///
/// Shared by the shell and the supervisor daemon so both sides build the same
/// rotation pool, the same model and the same context window from one config.
pub fn llm_session_from_config(config: &ConfigModel) -> LlmSession {
    let mut session = LlmSession::with_context(
        stream_context_from_config(config),
        Some(config.temperature),
        config.max_tokens,
    );

    // Multi-account quota rotation + model fallback. The top-level api_key is
    // account #0 (the primary); configured api_accounts extend the pool.
    let accounts = rotation_accounts_from_config(config);
    if !config.fallback_models.is_empty() || accounts.len() > 1 {
        let policy = aish_llm::RetryPolicy {
            revert_on_cooldown: config.fallback_revert_on_cooldown,
            ..aish_llm::RetryPolicy::default()
        };
        let state = aish_llm::RotationState::new(
            config.model.clone(),
            accounts,
            config.fallback_models.clone(),
            policy,
        );
        if state.is_active() {
            session.set_rotation(state);
        }
    }
    session
}

/// Build the stream context from config (api base, key, model, codex auth).
pub fn stream_context_from_config(config: &ConfigModel) -> aish_llm::StreamContext {
    aish_llm::StreamContext::new(
        &config.api_base,
        &config.api_key,
        &config.model,
        config.codex_auth_path.as_ref().map(PathBuf::from),
    )
}

const PRIMARY_ACCOUNT_NAME: &str = "primary";

/// Build the rotation account pool from config. The primary `api_key` is always
/// index 0; each entry in `config.api_accounts` follows. Disabled when the key
/// is empty so rotation skips it instead of wasting an attempt.
fn rotation_accounts_from_config(config: &ConfigModel) -> Vec<aish_llm::ApiAccount> {
    let mut accounts = vec![aish_llm::ApiAccount {
        name: PRIMARY_ACCOUNT_NAME.to_string(),
        api_key: config.api_key.clone(),
        api_base: None,
        model: None,
        weight: 1,
        disabled: config.api_key.trim().is_empty(),
    }];
    for acct in &config.api_accounts {
        accounts.push(aish_llm::ApiAccount {
            name: acct.name.clone(),
            api_key: acct.api_key.clone(),
            api_base: acct.api_base.clone(),
            model: acct.model.clone(),
            weight: acct.weight,
            disabled: acct.disabled,
        });
    }
    accounts
}

/// Append `text` to a ticket's window buffer, stripping ANSI and blank lines.
pub fn record_output(out: &WorkerOutput, ticket: &str, text: &str) {
    let mut guard = out.lock();
    let buf = guard.entry(ticket.to_string()).or_default();
    for line in text.split('\n') {
        let clean = strip_ansi(line).trim_end().to_string();
        if clean.is_empty() {
            continue;
        }
        buf.push_back(clean);
        while buf.len() > WORKER_OUTPUT_LINES {
            buf.pop_front();
        }
    }
}

/// The first line of a prompt, trimmed, for the window's start marker.
pub fn first_line_of(text: &str) -> &str {
    text.lines().next().unwrap_or("").trim()
}

/// Whether a worker's answer is really an unexecuted tool call.
///
/// Some models occasionally answer with the call as text (`<bash>ls</bash>`)
/// instead of invoking the tool. Treating that as a successful result would
/// claim work that never happened, so it is detected and fails the turn.
pub fn looks_like_unescaped_tool_call(text: &str) -> bool {
    let trimmed = text.trim_start();
    // Named tools written as XML-ish tag text.
    const MARKERS: [&str; 5] = ["<bash>", "<grep", "<read_file", "<edit_file", "<agent>"];
    if MARKERS.iter().any(|marker| trimmed.starts_with(marker)) && !trimmed.contains("```") {
        return true;
    }
    // Wrapper formats some models emit when they cannot reach the tool API:
    // `<function_calls>`/`<invoke name=...>` and DeepSeek's `<｜｜DSML｜｜…>`
    // envelope. These carry a call that never ran, so they must not be reported
    // as an answer. Matched anywhere, not only at the start: the envelope is
    // usually preceded by a sentence.
    const ENVELOPES: [&str; 5] = [
        "<function_calls>",
        "<tool_calls>",
        "<invoke name=",
        // DeepSeek's call envelope, in either the ASCII or the full-width form.
        "DSML",
        "<｜｜DSML",
    ];
    ENVELOPES.iter().any(|marker| text.contains(marker))
}

/// Keep a failing report readable in one card row.
pub fn truncate_for_report(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = one_line.chars().take(160).collect();
    if one_line.chars().count() > 160 {
        out.push('…');
    }
    out
}

/// Make a ticket id safe as a single path component.
pub fn sanitize_ticket(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "ticket".to_string()
    } else {
        trimmed
    }
}

/// Which tool a worker should run with, given its own PTY.
///
/// Split out from the executor so the decision is testable without starting a
/// real bash process: a `bash` tool must be rebound to the worker's PTY,
/// everything else keeps whatever the parent allowed.
pub fn needs_own_pty(tool_name: &str, has_worker_pty: bool) -> bool {
    has_worker_pty && tool_name == "bash"
}

/// Strip ANSI escape sequences (CSI/OSC/two-byte forms), keeping all other
/// bytes. The window is a plain-text log; a worker's colour and cursor moves
/// must not reach it.
fn strip_ansi(line: &str) -> String {
    if !line.as_bytes().contains(&0x1b) {
        return line.to_string();
    }
    strip_rest(line)
}

/// Remove every escape run in `line`.
fn strip_rest(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            // CSI: parameters then a final byte in @-~.
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else if i < bytes.len() && bytes[i] == b']' {
                // OSC: terminated by BEL or ST (ESC \).
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            } else if i < bytes.len() {
                // Two-byte escapes (ESC K, ESC (B …): drop the introducer and
                // one following byte for the intermediate forms.
                i += if bytes[i] == b'(' || bytes[i] == b')' {
                    2
                } else {
                    1
                };
            }
        } else {
            // Copy one UTF-8 character whole.
            let ch_len = utf8_len(bytes[i]);
            out.push_str(&line[i..i + ch_len]);
            i += ch_len;
        }
    }
    out
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

/// Runs detached workers: each call gets its own session, on its own thread.
///
/// Built once per daemon (or per panel session). `tools` is the main session's
/// tool set captured up front, because `create_subsession` yields an empty
/// registry; a worker without tools can only talk, which is not what a
/// delegated task means.
pub struct DetachedExecutor {
    base: Arc<LlmSession>,
    tools: Arc<Vec<Arc<dyn aish_llm::Tool>>>,
    runtime: tokio::runtime::Handle,
    work_root: Option<PathBuf>,
    /// The external agents this machine has, in escalation order.
    ///
    /// Probed once when the executor is built: an agent appearing mid-session
    /// is not worth a `PATH` scan on every pass.
    agents: Arc<aish_supervisor::escalate::EscalatingExecutor>,
    /// Agents each ticket has already used, so escalation never repeats one.
    attempted: Arc<Mutex<HashMap<String, Vec<aish_supervisor::Agent>>>>,
    /// The tools a check may use: read-only, so a check cannot become a repair.
    check_tools: Arc<Vec<Arc<dyn aish_llm::Tool>>>,
    /// Recent output per ticket, shown by the fullscreen window. Shared with
    /// the front end so a window opened later still sees what a worker already
    /// printed.
    output: WorkerOutput,
}

impl DetachedExecutor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        base: Arc<LlmSession>,
        tools: Arc<Vec<Arc<dyn aish_llm::Tool>>>,
        runtime: tokio::runtime::Handle,
        work_root: Option<PathBuf>,
        agents: Arc<aish_supervisor::escalate::EscalatingExecutor>,
        check_tools: Arc<Vec<Arc<dyn aish_llm::Tool>>>,
        output: WorkerOutput,
    ) -> Self {
        Self {
            base,
            tools,
            runtime,
            work_root,
            agents,
            attempted: Arc::new(Mutex::new(HashMap::new())),
            check_tools,
            output,
        }
    }

    /// The shared window buffer, for the front end that displays it.
    pub fn output(&self) -> &WorkerOutput {
        &self.output
    }

    /// A PTY rooted at this ticket's directory.
    ///
    /// A worker must not inherit the front end's PTY: sharing one means its
    /// `cd` moves the user's prompt and its relative paths land in the user's
    /// cwd (observed: `touch RELATIVE.txt` created the file in both places).
    fn worker_pty(&self, dir: Option<&std::path::Path>) -> Option<aish_tools::bash::PtySlot> {
        let dir = dir?;
        let pty = aish_pty::PersistentPty::start(&dir.to_string_lossy(), 24, 80).ok()?;
        Some(Arc::new(std::sync::Mutex::new(Some(Arc::new(
            std::sync::Mutex::new(pty),
        )))))
    }
}

impl aish_supervisor::Executor for DetachedExecutor {
    fn run(&self, ticket_id: &str, prompt: &str) -> Result<aish_supervisor::Delivery, String> {
        use aish_llm::PromptContext;

        // Seed the window with what the ticket is about, then record how the
        // turn ended. `spawn` exposes no per-token events, so the window
        // updates per turn rather than per token.
        record_output(
            &self.output,
            ticket_id,
            &format!("[worker] start: {}", first_line_of(prompt)),
        );

        // The ticket's directory, created before anything runs: both the
        // worker and the check that inspects the worker need it, and a check on
        // a directory that does not exist yet would refute everything.
        let dir = match self.work_root.as_ref() {
            Some(root) => {
                let dir = root.join(sanitize_ticket(ticket_id));
                let _ = std::fs::create_dir_all(&dir);
                Some(dir)
            }
            None => None,
        };

        // The supervisor dispatches; it does not do the work. Which worker
        // gets this ticket is decided here, from the ticket text and what the
        // ticket has already tried.
        let attempted = self
            .attempted
            .lock()
            .get(ticket_id)
            .cloned()
            .unwrap_or_default();
        match aish_supervisor::plan(prompt, &attempted, self.agents.installed()) {
            aish_supervisor::Plan::External(first) => {
                // Walk the ladder here rather than returning on the first
                // refusal: `claude` may be logged out while `omp` on the same
                // machine works, and making a person press retry to discover
                // that is not dispatch, it is bookkeeping.
                let mut tried = attempted;
                let mut current = Some(first);
                let mut failures = Vec::new();
                while let Some(agent) = current {
                    tried.push(agent);
                    self.attempted
                        .lock()
                        .insert(ticket_id.to_string(), tried.clone());
                    let report = self.agents.run_external(agent, ticket_id, prompt);
                    if report.state == aish_supervisor::domain::ReportState::Failed {
                        failures.push(format!("{}: {}", agent.label(), report.summary));
                    } else if aish_supervisor::trust(agent.label())
                        == aish_supervisor::Trust::Accepted
                    {
                        record_output(&self.output, ticket_id, &report.summary);
                        return Ok(aish_supervisor::Delivery {
                            report,
                            worker: agent.label().to_string(),
                        });
                    } else {
                        // An external agent hands back prose, so "done" is a
                        // claim rather than a record. Ask a separate read-only
                        // turn to confirm it before the ticket is reported to
                        // the person as finished.
                        let verdict = self.check(ticket_id, &report.summary, dir.as_deref());
                        if verdict.is_confirmed() {
                            record_output(&self.output, ticket_id, &report.summary);
                            return Ok(aish_supervisor::Delivery {
                                report,
                                worker: agent.label().to_string(),
                            });
                        }
                        let why = verdict
                            .reason()
                            .unwrap_or_else(|| "the check did not confirm it".to_string());
                        failures.push(format!("{}: unconfirmed ({why})", agent.label()));
                    }
                    current = aish_supervisor::escalate(agent, &tried, self.agents.installed())
                        .map(|choice| choice.agent);
                }
                let reason = failures.join(" | ");
                record_output(&self.output, ticket_id, &reason);
                return Err(reason);
            }
            aish_supervisor::Plan::GiveUp(reason) => {
                record_output(&self.output, ticket_id, &reason);
                return Err(reason);
            }
            aish_supervisor::Plan::BuiltIn => {}
        }

        // State the directory in the prompt: a session has no working
        // directory of its own, the shell tool does.
        let full_prompt = match &dir {
            Some(dir) => format!("Work in this directory only: {}\n\n{prompt}", dir.display()),
            None => prompt.to_string(),
        };

        // `spawn` is the supported path: it builds the sub-session, installs
        // the tool set the parent allows, wires the cancellation cascade and
        // the event proxy. Driving `run_tool_loop_until_done` directly skipped
        // that setup, and the model answered with raw tool-call text instead of
        // executing anything.
        let config = aish_llm::SpawnConfig {
            max_turns: 20,
            // A `None` system message leaves the worker without the tool
            // appendix, and the model then answers with tool-call *text*
            // instead of calling anything. `spawn` normally supplies an agent
            // prompt; a supervisor worker uses the main chat one.
            system_message: Some(String::new()),
            prompt_context: PromptContext::MainChat,
            context_messages: Vec::new(),
        };
        let tools = Arc::clone(&self.tools);
        let worker_pty = self.worker_pty(dir.as_deref());
        // Recorded before the turn so a failure can escalate next time.
        self.attempted
            .lock()
            .entry(ticket_id.to_string())
            .or_default()
            .push(aish_supervisor::Agent::Aish);
        let outcome = self.runtime.block_on(async {
            aish_llm::spawn(&self.base, &full_prompt, config, |sub| {
                for tool in tools.iter() {
                    let registered = match (
                        &worker_pty,
                        needs_own_pty(tool.name(), worker_pty.is_some()),
                    ) {
                        (Some(slot), true) => {
                            let mut fresh = aish_tools::bash::BashTool::new();
                            fresh.set_pty_slot(Arc::clone(slot));
                            std::sync::Arc::new(fresh) as std::sync::Arc<dyn aish_llm::Tool>
                        }
                        _ => tool
                            .for_sub_session(sub)
                            .unwrap_or_else(|| Arc::clone(tool)),
                    };
                    sub.register_shared_tool(registered);
                }
            })
            .await
        });
        // A model that emits its tool call as text (`<bash>...</bash>`) did not
        // execute anything. Reporting that as `ready` would tell the person the
        // work is done when it never ran, so it is a failure the operator can
        // retry.
        //
        // The turn text is the only output `spawn` yields, so it is recorded
        // here before validation: a rejection below still leaves what the
        // worker actually said in the window.
        record_output(&self.output, ticket_id, &outcome.text);
        if looks_like_unescaped_tool_call(&outcome.text) {
            let reason = format!(
                "the worker returned an unexecuted tool call instead of running it: {}",
                truncate_for_report(&outcome.text)
            );
            record_output(&self.output, ticket_id, &reason);
            return Err(reason);
        }
        if outcome.text.trim().is_empty() {
            let reason = format!("worker ended with {:?}", outcome.status);
            record_output(&self.output, ticket_id, &reason);
            return Err(reason);
        }
        Ok(aish_supervisor::Delivery::built_in(
            aish_supervisor::domain::Report {
                state: aish_supervisor::domain::ReportState::Ready,
                summary: outcome.text,
                question: None,
            },
        ))
    }
}

impl DetachedExecutor {
    /// Ask an independent read-only turn whether `claim` is true of `dir`.
    ///
    /// This is the supervisor's other job. An external agent answers in prose,
    /// and prose cannot be told apart from an accurate report by reading it, so
    /// the claim is checked against the directory by a turn that cannot change
    /// anything. Only the read-only tools are offered: a checker that could
    /// write would repair the gap it found, and a repaired gap is no longer
    /// evidence that the worker did the work.
    ///
    /// No directory means nothing to check against, which is reported as
    /// unconfirmed rather than assumed true.
    fn check(
        &self,
        ticket_id: &str,
        claim: &str,
        dir: Option<&std::path::Path>,
    ) -> aish_supervisor::Verdict {
        let Some(dir) = dir else {
            return aish_supervisor::Verdict::Unreadable("no ticket directory".to_string());
        };
        let tools = Arc::clone(&self.check_tools);
        let prompt = aish_supervisor::verify::prompt(claim, dir);
        let config = aish_llm::SpawnConfig {
            max_turns: 8,
            system_message: Some(String::new()),
            prompt_context: aish_llm::PromptContext::MainChat,
            context_messages: Vec::new(),
        };
        let outcome = self.runtime.block_on(async {
            aish_llm::spawn(&self.base, &prompt, config, |sub| {
                for tool in tools.iter() {
                    let registered = tool
                        .for_sub_session(sub)
                        .unwrap_or_else(|| Arc::clone(tool));
                    sub.register_shared_tool(registered);
                }
            })
            .await
        });
        let _ = ticket_id;
        aish_supervisor::parse_verdict(&outcome.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_ticket_keeps_path_safe_ids() {
        assert_eq!(sanitize_ticket("tk-abc-1"), "tk-abc-1");
        assert_eq!(sanitize_ticket("a/b\\c:d"), "a-b-c-d");
        assert_eq!(sanitize_ticket("---"), "ticket");
        assert_eq!(sanitize_ticket(".."), "ticket");
        assert_eq!(sanitize_ticket(""), "ticket");
    }

    #[test]
    fn unescaped_tool_calls_are_caught_in_both_shapes() {
        assert!(looks_like_unescaped_tool_call("<bash>ls</bash>"));
        assert!(looks_like_unescaped_tool_call(
            "I tried: <function_calls>{}</function_calls>"
        ));
        assert!(looks_like_unescaped_tool_call("some text <｜｜DSML｜｜x>"));
        // A fenced code block discussing the tag is prose, not a call.
        assert!(!looks_like_unescaped_tool_call("```xml\n<bash>\n```"));
        assert!(!looks_like_unescaped_tool_call("The task is done."));
    }

    #[test]
    fn only_bash_needs_the_worker_pty() {
        assert!(needs_own_pty("bash", true));
        assert!(!needs_own_pty("bash", false));
        assert!(!needs_own_pty("read_file", true));
    }

    #[test]
    fn report_truncation_stays_on_one_line() {
        let long = "a b\n c ".repeat(80);
        let cut = truncate_for_report(&long);
        assert!(!cut.contains('\n'));
        assert!(cut.chars().count() <= 161);
    }

    #[test]
    fn record_output_strips_ansi_and_blank_lines() {
        let out: WorkerOutput = Arc::new(Mutex::new(HashMap::new()));
        record_output(&out, "t", "\x1b[31mred\x1b[0m\n\nplain");
        let buf = out.lock().get("t").cloned().unwrap();
        assert_eq!(buf, vec!["red", "plain"]);
    }

    #[test]
    fn record_output_keeps_the_ring_bounded() {
        let out: WorkerOutput = Arc::new(Mutex::new(HashMap::new()));
        for i in 0..(WORKER_OUTPUT_LINES + 50) {
            record_output(&out, "t", &format!("line {i}"));
        }
        let buf = out.lock().get("t").cloned().unwrap();
        assert_eq!(buf.len(), WORKER_OUTPUT_LINES);
        assert_eq!(
            buf.back().unwrap(),
            &format!("line {}", WORKER_OUTPUT_LINES + 49)
        );
    }

    #[test]
    fn strip_ansi_keeps_cjk_and_emoji() {
        assert_eq!(strip_ansi("\x1b[1m你好\x1b[0m世界"), "你好世界");
        assert_eq!(strip_ansi("\x1b]8;;http://x\x07link\x1b]8;;\x07"), "link");
        assert_eq!(strip_ansi("no escapes"), "no escapes");
    }
}
