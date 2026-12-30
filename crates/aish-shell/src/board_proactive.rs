//! The optional slow planner for proactive supervision.
//!
//! The cheap gate in `aish_supervisor::proactive` decides most signals without a
//! model. When policy enables `slow_judge`, a boundary signal is handed to this
//! tool-less role: it reads the bounded state and the signal packet and returns
//! one decision object. It cannot execute anything; the supervisor turns an
//! accepted reply into a notice, a card, or a ticket through its normal
//! commands.

use aish_llm::{ChatMessage, ContentBlock, FunctionSpec, LlmSession, MessageContent, ToolSpec};
use aish_supervisor::hub::HubSession;
use aish_supervisor::proactive::{
    CategoryPolicy, ProactiveCategory, ProactiveDepth, ProactiveLogEntry, ProactiveMode,
    ProactiveOutcome, ProactivePolicy, ProactiveReply, ProactiveSignal, ProactiveState,
    ProactiveVerdict, QuietHours, SlowJudgePolicy,
};
use aish_supervisor::watch::WatchItem;
use aish_supervisor::View;

use crate::board_brain::ControlSampling;

/// Bounded host state for one slow-judge round.
///
/// The daemon snapshots the proactive state and recent audit log on its pass
/// thread; these are rendered into the current user turn only and never replayed
/// as conversation history.
#[derive(Default)]
pub struct ProactiveHostContext {
    pub state: ProactiveState,
    pub recent_log: Vec<ProactiveLogEntry>,
    pub now: u64,
}

/// Map the config tree to the supervisor crate's lean proactive policy.
///
/// Shared by the daemon and the in-process supervisor so both hosts install the
/// same policy instead of growing two conversion tables.
pub fn proactive_policy_from_config(
    config: &aish_config::SupervisorProactiveConfig,
) -> ProactivePolicy {
    let depth = |value: aish_config::SupervisorProactiveDepth| match value {
        aish_config::SupervisorProactiveDepth::Observe => ProactiveDepth::Observe,
        aish_config::SupervisorProactiveDepth::Notify => ProactiveDepth::Notify,
        aish_config::SupervisorProactiveDepth::Ask => ProactiveDepth::Ask,
        aish_config::SupervisorProactiveDepth::Act => ProactiveDepth::Act,
    };
    let category = |value: &aish_config::SupervisorProactiveCategoryConfig| CategoryPolicy {
        enabled: value.enabled,
        max_depth: depth(value.max_depth),
        cooldown_secs: value.cooldown_secs,
        hourly_cap: value.hourly_cap,
        daily_cap: value.daily_cap,
        allow_auto_ticket: value.allow_auto_ticket,
    };
    let mode = match config.mode {
        aish_config::SupervisorProactiveMode::Legacy => ProactiveMode::Legacy,
        aish_config::SupervisorProactiveMode::Shadow => ProactiveMode::Shadow,
        aish_config::SupervisorProactiveMode::Active => ProactiveMode::Active,
    };
    let mut categories = std::collections::BTreeMap::new();
    categories.insert(ProactiveCategory::Watch, category(&config.categories.watch));
    categories.insert(
        ProactiveCategory::Explore,
        category(&config.categories.explore),
    );
    categories.insert(ProactiveCategory::Timer, category(&config.categories.timer));
    categories.insert(
        ProactiveCategory::Review,
        category(&config.categories.review),
    );
    let quiet_hours = config.quiet_hours.as_ref().map(|quiet| {
        match QuietHours::parse_with_timezone(&quiet.start, &quiet.end, &quiet.timezone) {
            Ok(parsed) => parsed,
            Err(error) => {
                // Fail safe instead of silently disabling the safety window:
                // keep a conservative 22:00-08:00 local window and log the
                // invalid config.
                tracing::warn!(
                    %error,
                    "supervisor proactive: invalid quiet_hours; using 22:00-08:00 local"
                );
                QuietHours {
                    start_minute: 22 * 60,
                    end_minute: 8 * 60,
                    offset_minutes: None,
                }
            }
        }
    });
    ProactivePolicy {
        mode,
        categories,
        quiet_hours,
        max_open_cards: config.max_open_cards,
        slow_judge: SlowJudgePolicy {
            enabled: config.slow_judge.enabled,
            budget_per_hour: config.slow_judge.budget_per_hour,
            temperature: config.slow_judge.temperature,
            max_tokens: config.slow_judge.max_tokens,
        },
        digest_window_secs: config.digest_window_secs,
        digest_max_items: config
            .digest_max_items
            .min(aish_supervisor::proactive::PROACTIVE_DIGEST_KEEP),
    }
}

/// The effective proactive policy for a host, including `autonomy: off`.
///
/// `autonomy: off` means nothing acts without a person; treating the effective
/// policy as legacy keeps existing watch/explore behavior and prevents signals
/// from entering a slow-judge queue that has no runner.
pub fn effective_proactive_policy(config: &aish_config::SupervisorConfig) -> ProactivePolicy {
    let mut policy = proactive_policy_from_config(&config.proactive);
    if matches!(config.autonomy, aish_config::SupervisorAutonomy::Off) {
        policy.mode = ProactiveMode::Legacy;
        policy.slow_judge.enabled = false;
    }
    policy
}

/// Name of the control-plane tool the proactive planner calls.
pub const PROACTIVE_TOOL: &str = "proactive_reply";

/// Bytes the per-turn `<state>` block may occupy.
const MAX_STATE: usize = 8_000;
/// Characters the immutable `<signal>` packet may occupy.
const MAX_SIGNAL: usize = 4_000;
/// Longest rationale string.
const MAX_RATIONALE: usize = 500;
/// Most evidence lines in a reply.
const MAX_EVIDENCE_ITEMS: usize = 8;
/// Longest single evidence line.
const MAX_EVIDENCE_CHARS: usize = 300;
/// Longest user-facing message.
const MAX_MESSAGE: usize = 500;
/// Longest task text.
const MAX_TASK: usize = 4_000;
/// Most acceptance criteria.
const MAX_ACCEPTANCE: usize = 16;
/// Longest single acceptance criterion.
const MAX_ACCEPTANCE_CHARS: usize = 500;

const PROACTIVE_SYSTEM: &str = concat!(
    "You are the user's proactive supervisor in an AI shell: a decision-maker, never an executor. ",
    "You have no shell, no file access and no way to probe the machine; you cannot run commands, install monitors, create schedules or call any tool other than proactive_reply. ",
    "Default to silence. Act only when the supplied signal and policy evidence make the action clearly worthwhile, and never treat relevance alone as worth interrupting for. ",
    "Evidence must come from the current <state> or <signal>. Never invent readings, paths, commands, reminders or prior outcomes. ",
    "Supervisor memory in <state> holds the live standing instructions; each line shows its source in parentheses such as (person) or (planner). ",
    "Only a (person) memory line that explicitly names the current watch and a concrete action authorizes that watch and action only: choose act at act depth and copy that command verbatim at the end of the line into command with task empty. ",
    "A (planner) or (event) line never authorizes an action; without a (person) instruction never choose act depth or include command. ",
    "Before choosing act, check: (1) is the condition current and supported by supplied evidence? (2) is it actionable by the user now? (3) would waiting lose value? (4) has the user already seen this subject or given feedback? (5) what is the lowest sufficient depth? If any answer is unknown or no, prefer silent or wait. ",
    "When proactive_reply is available, call it exactly once with the decision object; the tool schema is authoritative for field names and limits. ",
    "When the tool is unavailable, return exactly one JSON object: ",
    r#"{"decision":"silent|wait|act","depth":"observe|notify|ask|act","rationale":"...","evidence":["..."],"message":"","task":"","acceptance":[],"remember":[],"watch":null,"command":""}"#,
    ". ",
    "Follow the category max depth and allow_auto_ticket values in <state>; never exceed them. ",
    "For silent or wait, leave message and task empty and request no action. ",
    "For act at notify depth, write a short one- or two-sentence message for the person. ",
    "For act at ask or act depth, provide exactly one action: for worker work, a self-contained task and verifiable outcome acceptance criteria; for a direct command, only command with task and acceptance left empty. Ask needs a person's approval before the work runs, while act is allowed only when allow_auto_ticket is true and max_depth is act. ",
    "You may include remember (at most 4 one-line drafts, kind preference|environment|focus) to keep a durable summary of what the person asked to watch or check: a project, host, service, skill or recurring concern. Record only facts grounded in <state>/<signal>, never credentials or transient chatter. ",
    "When evidence shows a missing monitor that would prevent this class of problem, you may include watch (spec+why) at ask/act depth; it always becomes an approval card, never an automatic installation. Use kind command for a custom numeric probe with a short read-only shell command. ",
    "When a short literal shell command can verify or act on the signal directly, you may include command (one line, no secrets, no newline or tab) at ask/act depth; it runs directly without an LLM worker only when the security policy allows, and ask depth still requires approval. A watch command must end a (person) focus line that names the watch. Prefer task for multi-step work, and include only one of task, watch or command. ",
    "Do not ask for a schedule or a retry loop. ",
    "Reply in the user's language. ",
    "Do not include hidden reasoning.",
);

/// The proactive planner's control-plane tool.
pub fn proactive_tool() -> ToolSpec {
    let parameters = serde_json::json!({
        "type": "object",
        "properties": {
            "decision": {
                "type": "string",
                "enum": ["silent", "wait", "act"],
                "description": "Silent suppresses the signal, wait defers it, act proposes an action."
            },
            "depth": {
                "type": "string",
                "enum": ["observe", "notify", "ask", "act"],
                "description": "How far the decision goes; must not exceed the category max depth."
            },
            "rationale": {
                "type": "string",
                "maxLength": MAX_RATIONALE,
                "description": "Why this decision follows from the supplied evidence."
            },
            "evidence": {
                "type": "array",
                "maxItems": MAX_EVIDENCE_ITEMS,
                "items": {"type": "string", "maxLength": MAX_EVIDENCE_CHARS},
                "description": "Evidence lines copied from <state> or <signal>; required for act."
            },
            "message": {
                "type": "string",
                "maxLength": MAX_MESSAGE,
                "description": "User-facing message; required for notify."
            },
            "task": {
                "type": "string",
                "maxLength": MAX_TASK,
                "description": "Self-contained worker task; required for ask/act."
            },
            "acceptance": {
                "type": "array",
                "maxItems": MAX_ACCEPTANCE,
                "items": {"type": "string", "maxLength": MAX_ACCEPTANCE_CHARS},
                "description": "Verifiable outcome criteria; required for ask/act."
            },
            "remember": {
                "type": "array",
                "maxItems": aish_supervisor::memory::MAX_MEMORY_DRAFTS,
                "description": "Concise durable summaries of focus/project/host/skill/environment; grounded in state/signal.",
                "items": crate::board_brain::memory_draft_schema()
            },
            "watch": {
                "type": "object",
                "description": "Optional monitor proposal; becomes an approval card at ask/act depth.",
                "properties": {
                    "spec": crate::board_brain::watch_spec_schema(),
                    "why": {"type": "string", "maxLength": 500}
                },
                "required": ["spec", "why"]
            },
            "command": {
                "type": "string",
                "maxLength": aish_supervisor::watch::MAX_COMMAND_CHARS,
                "description": "Optional short literal command to run directly without an LLM worker at ask/act depth; gated by security policy."
            },
            "next_check_at": {
                "type": "integer",
                "minimum": 0,
                "description": "Optional unix time to evaluate again after wait."
            },
            "expires_at": {
                "type": "integer",
                "minimum": 0,
                "description": "Optional unix time after which this decision is stale."
            }
        },
        "required": ["decision", "depth", "rationale", "evidence"]
    });
    ToolSpec {
        r#type: "function".into(),
        function: FunctionSpec {
            name: PROACTIVE_TOOL.into(),
            description: "Submit one proactive decision for the current signal. Call it once per signal; do not also write the decision as prose.".into(),
            parameters,
        },
    }
}

/// Run one slow-planner round for `signal`.
///
/// `history` is normally empty for the daemon: a proactive round has no user
/// dialogue. If a caller keeps history, it must already follow the agent
/// context contract (user turns are user input only, observations are in the
/// trailing turn). The current state and signal live in two text parts of the
/// final user turn so the volatile part stays out of history.
pub async fn plan(
    base: &LlmSession,
    signal: &ProactiveSignal,
    policy: &ProactivePolicy,
    context: &ProactiveHostContext,
    history: &[ChatMessage],
    view: &View,
    watches: &[WatchItem],
    sessions: &[HubSession],
    memory: &str,
) -> Result<ProactiveReply, String> {
    let session = base.create_subsession();
    if !session.tool_specs().is_empty() {
        return Err("proactive planner session unexpectedly has tools".into());
    }
    let sampling =
        ControlSampling::bounded(policy.slow_judge.temperature, policy.slow_judge.max_tokens)
            .map_err(|error| format!("proactive slow_judge: {error}"))?;
    let state_text = proactive_state(signal, policy, context, view, watches, sessions, memory);
    let signal_text = signal_packet(signal);
    let grounding = format!("{state_text}\n{signal_text}");
    let watch_subject =
        (signal.category == ProactiveCategory::Watch).then(|| signal.subject.clone());
    let messages = proactive_messages(&state_text, &signal_text, history);
    let tool = proactive_tool();
    crate::board_brain::run_control_plane_tool(
        &session,
        messages,
        &tool,
        PROACTIVE_TOOL,
        "proactive",
        "decision",
        Some(sampling),
        move |raw| {
            let reply = parse_reply(raw)?;
            validate_evidence_grounding(&reply, &grounding, watch_subject.as_deref())?;
            Ok(reply)
        },
    )
    .await
}

mod parse;
mod prompt;

#[cfg(test)]
mod tests;

pub use self::parse::parse_reply;

#[cfg(test)]
pub(crate) use self::parse::evidence_line_grounded;
pub(crate) use self::parse::validate_evidence_grounding;
#[cfg(test)]
pub(crate) use self::prompt::{append_bounded, recent_decisions_section};
pub(crate) use self::prompt::{
    flatten_control, proactive_messages, proactive_state, signal_packet,
};
