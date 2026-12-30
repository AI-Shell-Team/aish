use aish_config::ConfigModel;
use aish_llm::LlmSession;
use std::path::PathBuf;
use std::sync::Arc;

use crate::approvals::LlmJudge;
use crate::executor::DetachedExecutor;

/// The shipped default for how many model turns one worker turn may spend
/// before it is reported as incomplete.
///
/// The number itself lives in `aish-config` (`DEFAULT_SUPERVISOR_MAX_TURNS`)
/// because `supervisor.max_turns` is what configures it, and the executor reads
/// that key. This name stays as the published constant — it is what the CLI's
/// `--exec` help text and the docs point at — and it is the fallback for a
/// config that leaves the key out.
///
/// A worker runs unattended, so its budget is the only thing between a task and
/// an unbounded token bill. It used to be a bare `20` written into three
/// separate call sites — the CLI's `--exec` default, the in-process loop here,
/// and the `aish --exec` child — which meant a change to one of them silently
/// desynchronised the other two: `--exec` stopped at twenty rounds while the
/// supervisor's own default claimed a different number of rounds for the same
/// ticket depending on which rung ran it.
///
/// The number is deliberately larger than the old twenty. Twenty model turns is
/// roughly ten tool calls, which a real multi-file task exhausts routinely, and
/// the reported failure was exactly that: work that was still making progress
/// stopped mid-task with `[incomplete: max turns reached]`. This budget is the
/// stopping point for a *runaway* loop, not a target, so the cheaper-safety
/// trade goes the other way — the watchdog, the wall-clock `TURN_BUDGET` and
/// cancellation are what bound a genuinely stuck turn.
pub const WORKER_MAX_TURNS: u32 = aish_config::DEFAULT_SUPERVISOR_MAX_TURNS;

/// The turn budget a supervised or standalone `aish --exec` run uses when the
/// caller did not pass `--exec-turns`.
///
/// One definition for every entry point: [`WORKER_MAX_TURNS`] is what the CLI
/// falls back to, and the constant exists so the fallback can be named once
/// instead of restated at each call site.
pub const DEFAULT_WORKER_TURNS: u32 = WORKER_MAX_TURNS;

/// The smallest budget that still leaves one tool step before the closing one.
///
/// The loop reserves its last request for the turn's closing report (tools
/// off), so a budget of one would spend the whole turn saying what it did not
/// do. One tool step plus the report is the floor that still means "work".
pub const MIN_WORKER_TURNS: u32 = 2;

/// Raise an explicit turn budget to the smallest one that can still do work.
///
/// The closing report consumes the last request, so a budget of one would spend
/// the whole turn saying what it did not do. Applies to `--exec-turns` as well
/// as to the config: the flag is the same number by another name.
pub fn clamp_worker_turns(turns: u32) -> u32 {
    turns.max(MIN_WORKER_TURNS)
}

/// The turn budget this config asks for.
///
/// `supervisor.max_turns` is the single number every worker rung reads, so a
/// person who raises it gets the same budget in a `aish --exec` child, the
/// in-process loop and the CLI's `--exec` default. A configured `0` falls back
/// to [`WORKER_MAX_TURNS`]: a zero-turn worker could never run, which is not a
/// policy anyone means, and refusing the whole turn would be worse than
/// ignoring a nonsense number. A configured `1` is raised to
/// [`MIN_WORKER_TURNS`] for the same reason: the closing request would leave
/// no step in which the worker could use a tool.
pub fn worker_turns_from_config(config: &ConfigModel) -> u32 {
    match config.supervisor.max_turns {
        0 => WORKER_MAX_TURNS,
        turns => clamp_worker_turns(turns),
    }
}

/// The worker's user turn: the working directory and the task as separate text
/// parts.
///
/// The system prompt and tool schemas are the stable prefix; this is the one
/// observation (where the worker is) plus the task it was handed. Keeping them
/// as parts instead of one concatenated string is the same structure the
/// supervisor uses, and it leaves the boundary visible to the model.
pub fn worker_user_message(prompt: &str, dir: Option<&std::path::Path>) -> aish_llm::ChatMessage {
    use aish_llm::{ChatMessage, ContentBlock, MessageContent};

    let mut parts = Vec::with_capacity(2);
    if let Some(dir) = dir {
        parts.push(ContentBlock::Text {
            text: format!(
                "<environment>\nworking directory: {}\n</environment>",
                dir.display()
            ),
        });
    }
    parts.push(ContentBlock::Text {
        text: format!("<task>\n{prompt}\n</task>"),
    });
    ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::Blocks(parts)),
        tool_calls: None,
        tool_call_id: None,
        name: None,
        reasoning_content: None,
        cache_control: None,
    }
}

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
    let policy = aish_security::load_policy(None);
    session.set_tool_output_scanner(aish_security::secret::SecretScanner::new(
        &policy.secret_patterns,
    ));
    // The context window is what the SESSIONS meter and the 70% relay are
    // measured against. Leaving the default in place made both read a worker's
    // real usage against a placeholder window, so a session at 90% of its real
    // budget showed a small percentage and never handed off.
    session.set_context_budget_policy(aish_llm::context_budget_policy_from_config(config));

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

/// The autonomy mode a config names.
///
/// `aish-config` must not depend on `aish-supervisor` (it would be a cycle), so
/// the two enums are joined by their shared string names instead of a `From`
/// impl: both spell the settings `auto|ask|off`, and the parser is the same one
/// the daemon uses for the wire. An unknown value falls back to the default
/// (`auto`) rather than panicking, because a typo in a config file must not take
/// the supervisor down.
pub fn autonomy_mode_from_config(config: &ConfigModel) -> aish_supervisor::decision::AutonomyMode {
    config
        .supervisor
        .autonomy
        .as_str()
        .parse()
        .unwrap_or_default()
}

/// Apply the configured autonomy policy to an executor, with the judge it needs.
///
/// This is the one place `supervisor.autonomy` takes effect. Before it existed,
/// the key was read by nobody: the executor defaulted to `Auto`, so a person who
/// switched to `ask` or `off` still had LOW/MEDIUM approved behind their back.
///
/// A judge is built only for `Auto`, the only mode that consults one — `ask`
/// defers every tier to a person and `off` refuses outright, so a judge there
/// would be a model call with no effect. The judge shares the worker's provider
/// and runs under the stall timeout, because the preflight callback is
/// synchronous: a wedged provider must not hold a worker thread.
pub fn apply_autonomy(
    executor: DetachedExecutor,
    config: &ConfigModel,
    base: Arc<LlmSession>,
    runtime: tokio::runtime::Handle,
) -> DetachedExecutor {
    use aish_supervisor::decision::AutonomyMode;
    let mode = autonomy_mode_from_config(config);
    let judge: Option<Arc<dyn aish_supervisor::judge::AiJudge>> = match mode {
        AutonomyMode::Auto => Some(Arc::new(LlmJudge::new(
            base,
            runtime,
            config.supervisor.stall_timeout(),
        ))),
        AutonomyMode::Ask | AutonomyMode::Off => None,
    };
    // The worker turn budget travels the same way, so every construction site
    // that applies this config (the daemon and the in-process panel) gets it
    // without restating the number: `supervisor.max_turns` is resolved once,
    // here.
    executor
        .with_autonomy(mode, judge)
        .with_max_turns(worker_turns_from_config(config))
}

/// Apply the configured autonomy policy to the *external* agents too.
///
/// A detached worker can ask through the approval gate; an external CLI cannot,
/// so its permission level has to be decided before it starts. Both derive from
/// the same `supervisor.autonomy`, which is the point: one setting must not mean
/// "aish asks before writing" inside the process and "omp writes freely" one
/// rung later. `supervisor.worker_exec` decides whether that level includes the
/// agent's own exec tools (`task`, `bash`, `eval`); it defaults on so a
/// dispatched worker can finish what its prompt asks instead of reporting that
/// the tool was refused.
pub fn apply_agent_consent(
    agents: &aish_supervisor::escalate::EscalatingExecutor,
    config: &ConfigModel,
) {
    agents.set_consent(aish_supervisor::Consent::from_autonomy(
        autonomy_mode_from_config(config),
        config.supervisor.worker_exec,
    ));
}
