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

/// Validate one proactive reply.
///
/// Prose is not a decision and is refused. The parser bounds every field and
/// enforces the shape rules the policy relies on: evidence for action, a
/// message for notify, and a task plus acceptance criteria for ask/act.
pub fn parse_reply(raw: &str) -> Result<ProactiveReply, String> {
    let Some(body) = crate::board_brain::response_json_body(raw)? else {
        return Err("proactive planner reply has no JSON object".into());
    };
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|err| format!("proactive reply JSON: {err}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "proactive reply must be a JSON object".to_string())?;

    let decision = required_string(object, "decision")?;
    let verdict = match decision.trim().to_ascii_lowercase().as_str() {
        "silent" => ProactiveVerdict::Silent,
        "wait" => ProactiveVerdict::Wait,
        "act" => ProactiveVerdict::Act,
        other => return Err(format!("unknown proactive decision: {other}")),
    };
    let depth_text = required_string(object, "depth")?;
    let depth: ProactiveDepth = depth_text
        .trim()
        .parse()
        .map_err(|err: String| format!("invalid proactive depth: {err}"))?;
    let rationale = flatten_control(&bounded_required(object, "rationale", 1, MAX_RATIONALE)?);

    let mut evidence = Vec::new();
    match object.get("evidence") {
        None => {}
        Some(value) => {
            let items = value
                .as_array()
                .ok_or_else(|| "proactive evidence must be an array of strings".to_string())?;
            if items.len() > MAX_EVIDENCE_ITEMS {
                return Err(format!(
                    "proactive evidence has {} items (max {MAX_EVIDENCE_ITEMS})",
                    items.len()
                ));
            }
            for item in items {
                let text = item
                    .as_str()
                    .ok_or_else(|| "proactive evidence entries must be strings".to_string())?
                    .trim();
                if text.is_empty() {
                    continue;
                }
                if text.chars().count() > MAX_EVIDENCE_CHARS {
                    return Err("proactive evidence line is too long".into());
                }
                evidence.push(text.to_string());
            }
        }
    }

    let message = optional_string(object, "message", MAX_MESSAGE)?;
    let task = match object.get("task") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => {
            let text = value
                .as_str()
                .ok_or_else(|| "proactive task must be a string or null".to_string())?
                .trim();
            if text.is_empty() {
                None
            } else {
                if text.chars().count() > MAX_TASK {
                    return Err("proactive task is too long".into());
                }
                Some(text.to_string())
            }
        }
    };

    let mut acceptance = Vec::new();
    match object.get("acceptance") {
        None => {}
        Some(value) => {
            let items = value
                .as_array()
                .ok_or_else(|| "proactive acceptance must be an array".to_string())?;
            if items.len() > MAX_ACCEPTANCE {
                return Err(format!(
                    "proactive acceptance has {} items (max {MAX_ACCEPTANCE})",
                    items.len()
                ));
            }
            for item in items {
                let text = item
                    .as_str()
                    .ok_or_else(|| "proactive acceptance entries must be strings".to_string())?
                    .trim();
                if text.is_empty() {
                    return Err("proactive acceptance entries must not be empty".into());
                }
                if text.chars().count() > MAX_ACCEPTANCE_CHARS {
                    return Err("proactive acceptance entry is too long".into());
                }
                acceptance.push(text.to_string());
            }
        }
    }

    let next_check_at = optional_u64(object, "next_check_at")?;
    let expires_at = optional_u64(object, "expires_at")?;
    let remember = match object.get("remember") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(value) => {
            let drafts: Vec<aish_supervisor::memory::MemoryDraft> =
                serde_json::from_value(value.clone())
                    .map_err(|err| format!("proactive remember: {err}"))?;
            aish_supervisor::memory::validated_drafts(drafts)?
        }
    };
    let watch = match object.get("watch") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => {
            let proposal: aish_supervisor::watch::WatchProposal =
                serde_json::from_value(value.clone())
                    .map_err(|err| format!("proactive watch: {err}"))?;
            proposal.validate()?;
            Some(proposal)
        }
    };
    let command = optional_string(object, "command", aish_supervisor::watch::MAX_COMMAND_CHARS)?;
    let command = (!command.is_empty()).then_some(command);
    if command
        .as_deref()
        .is_some_and(|text| text.contains('\0') || text.contains(['\n', '\r', '\t']))
    {
        return Err("proactive command must be one line without control whitespace".to_string());
    }
    let action_count =
        usize::from(task.is_some()) + usize::from(watch.is_some()) + usize::from(command.is_some());
    if action_count > 1 {
        return Err("proactive reply may include only one of task, watch or command".to_string());
    }
    if (watch.is_some() || command.is_some())
        && (verdict != ProactiveVerdict::Act || depth < ProactiveDepth::Ask)
    {
        return Err("proactive watch/command requires act at ask or act depth".to_string());
    }

    if verdict == ProactiveVerdict::Act {
        if evidence.is_empty() {
            return Err("proactive act requires at least one evidence line".into());
        }
        match depth {
            ProactiveDepth::Observe => {}
            ProactiveDepth::Notify => {
                if message.trim().is_empty() {
                    return Err("proactive notify requires a message".into());
                }
            }
            ProactiveDepth::Ask | ProactiveDepth::Act => {
                if task.is_none() && watch.is_none() && command.is_none() {
                    return Err("proactive ask/act requires a task, watch or command".into());
                }
                if task.is_some() && acceptance.is_empty() {
                    return Err(
                        "proactive ask/act requires at least one acceptance criterion".into(),
                    );
                }
            }
        }
    }

    Ok(ProactiveReply {
        verdict,
        depth,
        rationale,
        evidence,
        message,
        task,
        acceptance,
        remember,
        watch,
        command,
        next_check_at,
        expires_at,
    })
}

fn required_string<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<&'a str, String> {
    object
        .get(key)
        .and_then(|value| value.as_str())
        .ok_or_else(|| format!("proactive reply is missing string field `{key}`"))
}

fn bounded_required(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    min_chars: usize,
    max_chars: usize,
) -> Result<String, String> {
    let text = required_string(object, key)?.trim();
    let chars = text.chars().count();
    if chars < min_chars {
        return Err(format!("proactive field `{key}` must not be empty"));
    }
    if chars > max_chars {
        return Err(format!(
            "proactive field `{key}` exceeds {max_chars} characters"
        ));
    }
    Ok(text.to_string())
}

fn optional_string(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    max_chars: usize,
) -> Result<String, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(String::new()),
        Some(value) => {
            let text = value
                .as_str()
                .ok_or_else(|| format!("proactive field `{key}` must be a string"))?
                .trim();
            if text.chars().count() > max_chars {
                return Err(format!(
                    "proactive field `{key}` exceeds {max_chars} characters"
                ));
            }
            Ok(text.to_string())
        }
    }
}

fn optional_u64(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<u64, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(0),
        Some(value) => value
            .as_u64()
            .ok_or_else(|| format!("proactive field `{key}` must be a non-negative integer")),
    }
}

/// Validate that an `act` reply's evidence is grounded in the supplied state
/// or signal packet, and that its action comes from a person-authorized
/// binding.
fn validate_evidence_grounding(
    reply: &ProactiveReply,
    grounding: &str,
    watch_subject: Option<&str>,
) -> Result<(), String> {
    if reply.verdict != ProactiveVerdict::Act {
        return Ok(());
    }
    if reply.evidence.is_empty() {
        return Err("proactive act requires grounded evidence".into());
    }
    for line in &reply.evidence {
        if !evidence_line_grounded(line, grounding) {
            return Err(format!(
                "proactive evidence is not grounded in the supplied state or signal: `{line}`"
            ));
        }
    }
    let command = reply
        .command
        .as_deref()
        .map(str::trim)
        .filter(|command| !command.is_empty());
    if let Some(subject) = watch_subject {
        if reply.depth == ProactiveDepth::Act
            && !grounding
                .lines()
                .any(|line| person_binding_line(line, Some(subject), None))
        {
            return Err(format!(
                "proactive act for watch `{subject}` requires a user-authorized memory binding naming that watch"
            ));
        }
        if let Some(command) = command {
            if !command_grounded(command, grounding) {
                return Err(format!(
                    "proactive command is not grounded in the supplied state or signal: `{command}`"
                ));
            }
            if !grounding
                .lines()
                .any(|line| person_binding_line(line, Some(subject), Some(command)))
            {
                return Err(format!(
                    "proactive command for watch `{subject}` requires a user-authorized memory binding naming that watch and the exact command"
                ));
            }
        }
    } else if let Some(command) = command {
        if !command_grounded(command, grounding) {
            return Err(format!(
                "proactive command is not grounded in the supplied state or signal: `{command}`"
            ));
        }
    }
    Ok(())
}

/// Whether `line` is a person-sourced focus binding that names `subject`
/// (optionally ending with `command`).
///
/// Model-written drafts (source `planner`, `event`, `worker`) never authorize
/// an action, so self-written memory cannot bootstrap a direct command. The
/// source marker is rendered by [`aish_supervisor::memory::MemoryEntry::line`].
fn person_binding_line(line: &str, subject: Option<&str>, command: Option<&str>) -> bool {
    let trimmed = line.trim_start();
    let Some(body) = trimmed.strip_prefix("- [focus] (person) ") else {
        return false;
    };
    if let Some(subject) = subject {
        if !contains_token(body, subject) {
            return false;
        }
    }
    if let Some(command) = command {
        if !line_ends_with_command(trimmed, command) {
            return false;
        }
    }
    true
}

/// Whether `token` appears in `text` bounded by characters that cannot be part
/// of a watch id or command token.
fn contains_token(text: &str, token: &str) -> bool {
    let token = token.trim();
    if token.is_empty() {
        return false;
    }
    text.match_indices(token).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + token.len()..].chars().next();
        let boundary = |ch: Option<char>| {
            ch.is_none_or(|ch| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/')))
        };
        boundary(before) && boundary(after)
    })
}

/// Whether `command` is a complete trailing command on one of `text`'s lines.
///
/// Matching must reach the end of the line: a shorter prefix of a bound
/// command (`stop.sh` for `stop.sh --dry-run`) is a different command and is
/// rejected, and a quoted fragment inside a larger line never matches because
/// the line ends with the closing quote.
fn command_grounded(command: &str, text: &str) -> bool {
    let command = command.trim();
    if command.is_empty() {
        return true;
    }
    text.lines()
        .any(|line| line_ends_with_command(line, command))
}

fn line_ends_with_command(line: &str, command: &str) -> bool {
    let line = line.trim_end();
    let Some(start) = line.len().checked_sub(command.len()) else {
        return false;
    };
    if !line.is_char_boundary(start) || &line[start..] != command {
        return false;
    }
    let before = line[..start].chars().next_back();
    before.is_none_or(|ch| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/')))
}

/// One line's comparison tokens: ASCII word/number tokens and CJK bigrams.
struct FactTokens {
    all: Vec<String>,
    key: Vec<String>,
    cjk: Vec<String>,
}

fn fact_tokens(text: &str) -> FactTokens {
    let lower = text.to_lowercase();
    let mut all = Vec::new();
    let mut current = String::new();
    let push = |token: &mut String, all: &mut Vec<String>| {
        if !token.is_empty() {
            all.push(std::mem::take(token));
        }
    };
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '%' | '_' | '-' | '.') {
            current.push(ch);
        } else {
            push(&mut current, &mut all);
        }
    }
    push(&mut current, &mut all);
    let key: Vec<String> = all
        .iter()
        .filter(|token| token.chars().any(|ch| ch.is_ascii_digit()) || token.chars().count() >= 3)
        .cloned()
        .collect();
    let mut cjk = Vec::new();
    let mut run: Vec<char> = Vec::new();
    for ch in lower.chars() {
        if !ch.is_ascii() && ch.is_alphanumeric() {
            run.push(ch);
        } else {
            for pair in run.windows(2) {
                cjk.push(pair.iter().collect::<String>());
            }
            run.clear();
        }
    }
    for pair in run.windows(2) {
        cjk.push(pair.iter().collect::<String>());
    }
    FactTokens { all, key, cjk }
}

/// Whether an evidence line repeats only facts that exist on one grounding
/// line.
///
/// Every key token (any number, or an ASCII token of at least three
/// characters) must match a whole token on that same line, so `5%` cannot hide
/// inside `95%` and "disk usage has recovered" cannot borrow unrelated words.
fn evidence_line_grounded(line: &str, grounding: &str) -> bool {
    let evidence = fact_tokens(line);
    if evidence.key.is_empty() && evidence.cjk.is_empty() {
        return false;
    }
    grounding.lines().any(|ground| {
        let facts = fact_tokens(ground);
        if !evidence.key.iter().all(|token| facts.all.contains(token)) {
            return false;
        }
        if evidence.key.is_empty() {
            evidence.cjk.iter().any(|pair| facts.cjk.contains(pair))
        } else {
            evidence.cjk.is_empty() || evidence.cjk.iter().any(|pair| facts.cjk.contains(pair))
        }
    })
}

fn local_datetime(now: u64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(now as i64, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S %:z").to_string())
        .unwrap_or_else(|| now.to_string())
}

fn quiet_hours_label(policy: &ProactivePolicy) -> String {
    let Some(quiet) = policy.quiet_hours else {
        return "none".to_string();
    };
    let minute = |value: u16| format!("{:02}:{:02}", value / 60, value % 60);
    let zone = match quiet.offset_minutes {
        None => "local".to_string(),
        Some(0) => "UTC".to_string(),
        Some(offset) => {
            let sign = if offset < 0 { '-' } else { '+' };
            format!("UTC{sign}{:02}:{:02}", offset.abs() / 60, offset.abs() % 60)
        }
    };
    format!(
        "{}-{} {}",
        minute(quiet.start_minute),
        minute(quiet.end_minute),
        zone
    )
}

/// The messages one proactive planner round sends.
fn proactive_messages(state: &str, signal_text: &str, history: &[ChatMessage]) -> Vec<ChatMessage> {
    let mut messages = Vec::with_capacity(history.len() + 2);
    messages.push(ChatMessage::system(PROACTIVE_SYSTEM));
    messages.extend_from_slice(history);
    messages.push(ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::Blocks(vec![
            ContentBlock::Text {
                text: format!("<state>\n{state}\n</state>"),
            },
            ContentBlock::Text {
                text: format!("<signal>\n{signal_text}\n</signal>"),
            },
        ])),
        tool_calls: None,
        tool_call_id: None,
        name: None,
        reasoning_content: None,
        cache_control: None,
    });
    messages
}

/// The volatile state block: policy, attention budget, recent decisions,
/// feedback, memory, Agenda, monitors and sessions. Assembly always enforces
/// `MAX_STATE` by truncating the lowest-priority tail on a UTF-8 boundary.
fn proactive_state(
    signal: &ProactiveSignal,
    policy: &ProactivePolicy,
    context: &ProactiveHostContext,
    view: &View,
    watches: &[WatchItem],
    sessions: &[HubSession],
    memory: &str,
) -> String {
    let policy_body = policy_section(policy, signal.category, context.now);
    let attention_body = attention_section(signal, policy, context);
    let recent_body = recent_decisions_section(&context.recent_log, signal.id.as_str());
    let feedback_body = feedback_section(context);
    let memory_body = crate::board_brain::memory_section(memory);
    let agenda_body = agenda_section(view);
    let monitors_body = monitor_section(watches);
    let sessions_body = session_section(sessions);

    let mut out = String::new();
    for body in [
        &policy_body,
        &attention_body,
        &recent_body,
        &feedback_body,
        &memory_body,
        &agenda_body,
        &monitors_body,
        &sessions_body,
    ] {
        append_bounded(&mut out, body, MAX_STATE);
    }
    out
}

fn append_bounded(out: &mut String, body: &str, max: usize) {
    if body.trim().is_empty() || out.len() >= max {
        return;
    }
    let remaining = max - out.len();
    if body.len() <= remaining {
        out.push_str(body);
        return;
    }
    let mut cut = remaining;
    while cut > 0 && !body.is_char_boundary(cut) {
        cut -= 1;
    }
    out.push_str(&body[..cut]);
}

fn policy_section(
    policy: &ProactivePolicy,
    category: aish_supervisor::proactive::ProactiveCategory,
    now: u64,
) -> String {
    let category_policy = policy.category(category);
    format!(
        "Proactive policy:\n- mode: {}\n- signal category: {}\n- category enabled: {}\n- max depth: {}\n- allow_auto_ticket: {}\n- cooldown_secs: {}\n- hourly_cap: {}\n- daily_cap: {}\n- max_open_cards: {}\n- digest_window_secs: {}\n- digest_max_items: {}\n- quiet hours: {}\n- current local time: {}\n- slow judge enabled: {}\n- slow judge budget/hour: {}\n",
        policy.mode.as_str(),
        category.as_str(),
        category_policy.enabled,
        category_policy.max_depth.as_str(),
        category_policy.allow_auto_ticket,
        category_policy.cooldown_secs,
        category_policy.hourly_cap,
        category_policy.daily_cap,
        policy.max_open_cards,
        policy.digest_window_secs,
        policy.digest_max_items,
        quiet_hours_label(policy),
        local_datetime(now),
        policy.slow_judge.enabled,
        policy.slow_judge.budget_per_hour,
    )
}

fn attention_section(
    signal: &ProactiveSignal,
    policy: &ProactivePolicy,
    context: &ProactiveHostContext,
) -> String {
    let category = signal.category;
    let category_policy = policy.category(category);
    let view = aish_supervisor::proactive::attention_view(
        &context.state,
        category,
        &category_policy,
        context.now,
    );
    // The gate enforces cooldown per dedupe key, not per category, so report
    // this signal's own remaining cooldown instead of the category maximum.
    let streak = context
        .state
        .feedback_streaks
        .get(category.as_str())
        .copied()
        .unwrap_or(0)
        .min(3);
    let cooldown = category_policy
        .cooldown_secs
        .saturating_mul(1 + u64::from(streak));
    let current_cooldown = context
        .state
        .last_action_at
        .get(&signal.dedupe_key())
        .map(|last| cooldown.saturating_sub(context.now.saturating_sub(*last)))
        .unwrap_or(0);
    format!(
        "Attention usage ({}):\n- hourly: {}/{}\n- daily: {}/{}\n- cooldown remaining: {}s (configured {}s; category max {}s)\n- pending slow/digest/followups: {}/{}/{}\n",
        view.category,
        view.hourly_used,
        view.hourly_cap,
        view.daily_used,
        view.daily_cap,
        current_cooldown,
        view.cooldown_secs,
        view.cooldown_remaining_secs,
        context.state.pending_slow.len(),
        context.state.pending_digest.len(),
        context.state.followups.len(),
    )
}

fn recent_decisions_section(log: &[ProactiveLogEntry], current_signal_id: &str) -> String {
    let visible: Vec<&ProactiveLogEntry> = log
        .iter()
        .filter(|entry| {
            entry.signal_id != current_signal_id
                && !matches!(entry.outcome, ProactiveOutcome::Queued)
        })
        .collect();
    if visible.is_empty() {
        return String::new();
    }
    let mut out = String::from("Recent proactive decisions (oldest first):\n");
    let start = visible.len().saturating_sub(5);
    for entry in &visible[start..] {
        let line = format!(
            "- #{} {} {:?}/{:?} outcome={:?} suppressed={:?} reason={} at={}\n",
            entry.seq,
            entry.category.as_str(),
            entry.decision.verdict,
            entry.decision.depth,
            entry.outcome,
            entry.decision.suppressed_by,
            flat_bounded(&entry.decision.reason, 120),
            entry.created_at,
        );
        out.push_str(&line);
    }
    out
}

fn feedback_section(context: &ProactiveHostContext) -> String {
    let state = &context.state;
    if state.feedback.is_empty()
        && state.muted_categories.is_empty()
        && state.snooze_until.is_empty()
    {
        return String::new();
    }
    let mut counts: std::collections::BTreeMap<&'static str, u32> =
        std::collections::BTreeMap::new();
    for row in &state.feedback {
        *counts.entry(row.kind.as_str()).or_insert(0) += 1;
    }
    let mut out = String::from("User feedback summary:\n");
    if !counts.is_empty() {
        out.push_str(
            &counts
                .iter()
                .map(|(kind, count)| format!("- {kind}: {count}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        out.push('\n');
    }
    let muted = if state.muted_categories.is_empty() {
        "none".to_string()
    } else {
        state
            .muted_categories
            .iter()
            .map(|category| category.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    out.push_str(&format!("- muted categories: {muted}\n"));
    let snoozed = if state.snooze_until.is_empty() {
        "none".to_string()
    } else {
        state
            .snooze_until
            .iter()
            .take(5)
            .map(|(key, until)| {
                let remaining = until.saturating_sub(context.now);
                format!("{key} ({remaining}s remaining)")
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    out.push_str(&format!("- snoozed: {snoozed}\n"));
    if !state.feedback.is_empty() {
        let start = state.feedback.len().saturating_sub(5);
        for row in &state.feedback[start..] {
            let age = context.now.saturating_sub(row.at);
            out.push_str(&format!(
                "- {} {} {} {} ({}s ago)\n",
                row.category.as_str(),
                flat_bounded(&row.subject, 80),
                row.kind.as_str(),
                row.signal_id,
                age
            ));
        }
    }
    out
}

fn agenda_section(view: &View) -> String {
    let mut out = String::from("Agenda (id, stage, title, detail):\n");
    for row in view.rows().iter().take(16) {
        let line = format!(
            "{} [{}] {} — {}\n",
            flat_bounded(&row.id, 64),
            row.stage.label(),
            flat_bounded(&row.title, 160),
            flat_bounded(&row.detail, 200),
        );
        if out.len() + line.len() > MAX_STATE {
            break;
        }
        out.push_str(&line);
    }
    out
}

fn monitor_section(watches: &[WatchItem]) -> String {
    let mut out = String::from("Active monitors (id, name, value, limit, note):\n");
    for item in watches.iter().take(16) {
        let line = format!(
            "{} {} = {} (limit {}) {}\n",
            flat_bounded(&item.id, 64),
            flat_bounded(&item.name, 80),
            flat_bounded(&item.display_value(), 40),
            flat_bounded(&item.display_limit(), 40),
            flat_bounded(&item.note, 120),
        );
        if out.len() + line.len() > MAX_STATE {
            break;
        }
        out.push_str(&line);
    }
    out
}

fn session_section(sessions: &[HubSession]) -> String {
    let mut out = String::from("Sessions (id, lifecycle, title):\n");
    for session in sessions.iter().take(8) {
        let line = format!(
            "{} [{:?}] {}\n",
            flat_bounded(&session.id, 64),
            session.lifecycle,
            flat_bounded(&session.title, 160),
        );
        if out.len() + line.len() > MAX_STATE {
            break;
        }
        out.push_str(&line);
    }
    out
}

fn signal_packet(signal: &ProactiveSignal) -> String {
    let evidence = signal
        .evidence
        .summary()
        .into_iter()
        .map(|line| format!("- {}", flat_bounded(&line, MAX_EVIDENCE_CHARS)))
        .collect::<Vec<_>>()
        .join("\n");
    let out = format!(
        "Category: {}\nSignal id: {}\nSubject: {}\nDedupe key: {}\nObserved at (unix): {}\nEvidence:\n{}",
        signal.category.as_str(),
        flat_bounded(&signal.id, 120),
        flat_bounded(&signal.subject, 160),
        flat_bounded(&signal.dedupe_key(), 160),
        signal.observed_at,
        evidence,
    );
    bounded(&out, MAX_SIGNAL)
}

fn bounded(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// Replace control whitespace so a rendered state field cannot forge a new
/// state line (for example a fake `- [focus] (person)` binding).
fn flatten_control(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if matches!(ch, '\n' | '\r' | '\t') {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

fn flat_bounded(text: &str, max_chars: usize) -> String {
    bounded(&flatten_control(text), max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_valid_notify_reply_parses() {
        let raw = r#"{
            "decision": "act",
            "depth": "notify",
            "rationale": "disk is above its line",
            "evidence": ["watch disk: 95% >= 90%"],
            "message": "disk is at 95%"
        }"#;
        let reply = parse_reply(raw).expect("parses");
        assert_eq!(reply.verdict, ProactiveVerdict::Act);
        assert_eq!(reply.depth, ProactiveDepth::Notify);
        assert_eq!(reply.message, "disk is at 95%");
    }

    #[test]
    fn an_ask_reply_requires_task_and_acceptance() {
        let base = r#"{
            "decision": "act",
            "depth": "ask",
            "rationale": "disk is filling",
            "evidence": ["watch disk: 95% >= 90%"]
        }"#;
        assert!(parse_reply(base).is_err());

        let raw = r#"{
            "decision": "act",
            "depth": "ask",
            "rationale": "disk is filling",
            "evidence": ["watch disk: 95% >= 90%"],
            "task": "clean old build artifacts",
            "acceptance": ["disk usage is below 80%"]
        }"#;
        let reply = parse_reply(raw).expect("parses with task");
        assert_eq!(reply.task.as_deref(), Some("clean old build artifacts"));
        assert_eq!(reply.acceptance.len(), 1);
    }

    #[test]
    fn a_proactive_reply_can_propose_a_watch_and_remember_focus() {
        let raw = r#"{
            "decision": "act",
            "depth": "ask",
            "rationale": "api health probe is missing",
            "evidence": ["watch disk: 95% >= 90%"],
            "watch": {
                "spec": {"id":"api-http","name":"api http","kind":"command","command":"printf 200","limit":500},
                "why": "would catch a failing api endpoint"
            },
            "remember": [{"kind":"focus","text":"watch api health on prod host"}]
        }"#;
        let reply = parse_reply(raw).expect("parses watch proposal");
        let watch = reply.watch.expect("watch proposal");
        assert_eq!(watch.spec.id, "api-http");
        assert_eq!(reply.remember.len(), 1);
        assert_eq!(
            reply.remember[0].kind,
            aish_supervisor::memory::MemoryKind::Focus
        );
        let bad = r#"{
            "decision": "act",
            "depth": "ask",
            "rationale": "x",
            "evidence": ["x"],
            "watch": {"spec":{"id":"x","name":"x","kind":"command","limit":1},"why":"x"}
        }"#;
        assert!(parse_reply(bad).is_err(), "command watch needs command");

        let command = r#"{
            "decision": "act",
            "depth": "ask",
            "rationale": "verify directly",
            "evidence": ["timer: failed"],
            "command": "echo check-42"
        }"#;
        let reply = parse_reply(command).expect("command-only ask parses");
        assert_eq!(reply.command.as_deref(), Some("echo check-42"));
        assert!(reply.task.is_none());
        let too_long = format!(
            r#"{{"decision":"act","depth":"ask","rationale":"x","evidence":["x"],"command":"{}"}}"#,
            "x".repeat(aish_supervisor::watch::MAX_COMMAND_CHARS + 1)
        );
        assert!(parse_reply(&too_long).is_err());
        let mixed = r#"{
            "decision": "act",
            "depth": "ask",
            "rationale": "x",
            "evidence": ["x"],
            "command": "echo one",
            "task": "do another thing",
            "acceptance": ["done"]
        }"#;
        assert!(
            parse_reply(mixed).is_err(),
            "one proactive action at a time"
        );
        let shallow = r#"{
            "decision": "act",
            "depth": "notify",
            "rationale": "x",
            "evidence": ["x"],
            "command": "echo nope"
        }"#;
        assert!(
            parse_reply(shallow).is_err(),
            "command requires ask/act depth"
        );
    }

    #[test]
    fn prose_and_out_of_range_values_are_rejected() {
        assert!(parse_reply("I think we should wait").is_err());
        let raw = r#"{
            "decision": "act",
            "depth": "notify",
            "rationale": "ok",
            "evidence": ["x"],
            "message": "ok",
            "next_check_at": -1
        }"#;
        assert!(parse_reply(raw).is_err());
    }

    #[test]
    fn effective_policy_maps_config_and_autonomy() {
        let mut config = aish_config::SupervisorConfig::default();
        fail_quiet(&mut config, "UTC");
        let policy = effective_proactive_policy(&config);
        assert_eq!(policy.mode, ProactiveMode::Active);
        assert!(policy.category(ProactiveCategory::Watch).enabled);
        assert!(policy.slow_judge.enabled);
        assert_eq!(policy.quiet_hours.and_then(|q| q.offset_minutes), Some(0));

        config.autonomy = aish_config::SupervisorAutonomy::Off;
        let policy = effective_proactive_policy(&config);
        assert_eq!(policy.mode, ProactiveMode::Legacy);
        assert!(!policy.slow_judge.enabled);
    }

    #[test]
    fn invalid_quiet_hours_fall_back_to_a_safe_window() {
        let mut config = aish_config::SupervisorConfig::default();
        fail_quiet(&mut config, "Not/AZone");
        let policy = proactive_policy_from_config(&config.proactive);
        let quiet = policy.quiet_hours.expect("quiet hours kept");
        assert_eq!(quiet.start_minute, 22 * 60);
        assert_eq!(quiet.end_minute, 8 * 60);
        assert_eq!(quiet.offset_minutes, None);
    }

    #[test]
    fn bounded_append_never_splits_utf8_or_exceeds_limit() {
        let mut out = String::new();
        append_bounded(&mut out, &"é".repeat(100), 11);
        assert!(out.len() <= 11);
        assert!(out.is_char_boundary(out.len()));
    }

    #[test]
    fn evidence_grounding_rejects_fabricated_readings() {
        let packet = "monitor disk = 95% (limit 90%)\nwatch disk (disk usage): 95% >= 90%";
        assert!(evidence_line_grounded("disk usage 95% >= 90%", packet));
        assert!(!evidence_line_grounded("disk usage 12%", packet));
        assert!(!evidence_line_grounded("disk is fine", packet));
        // A substring number must not borrow a larger reading's digits.
        assert!(!evidence_line_grounded("disk usage 5% >= 90%", packet));
        assert!(!evidence_line_grounded("disk usage has recovered", packet));
    }

    #[test]
    fn proactive_commands_must_come_from_state_or_signal() {
        let command = "/tmp/httpd-watch/stop-httpd.sh --apply";
        let packet = format!(
            "Supervisor memory:\n- [focus] (person) watch:httpd-130-running trigger -> {command}\nSignal: watch httpd-130-running = 1 (limit 0.5)"
        );
        let mut reply = parse_reply(&format!(
            r#"{{"decision":"act","depth":"act","rationale":"user instruction matches the triggered watch","evidence":["watch httpd-130-running = 1 (limit 0.5)","watch:httpd-130-running trigger -> {command}"],"command":"{command}"}}"#
        ))
        .expect("valid act reply");
        assert!(validate_evidence_grounding(&reply, &packet, Some("httpd-130-running")).is_ok());

        reply.command = Some("rm -rf /tmp/httpd-watch".to_string());
        let error =
            validate_evidence_grounding(&reply, &packet, Some("httpd-130-running")).unwrap_err();
        assert!(error.contains("not grounded"), "{error}");

        // A command mentioned for a different watch is not a binding for this one.
        let other = format!(
            "Supervisor memory:\n- [focus] (person) watch:other-watch trigger -> {command}\nSignal: watch httpd-130-running = 1 (limit 0.5)"
        );
        let original = parse_reply(&format!(
            r#"{{"decision":"act","depth":"act","rationale":"x","evidence":["watch httpd-130-running = 1 (limit 0.5)"],"command":"{command}"}}"#
        ))
        .expect("valid act reply");
        assert!(validate_evidence_grounding(&original, &other, Some("httpd-130-running")).is_err());

        // A model-written (planner) binding never authorizes an action.
        let planner = format!(
            "Supervisor memory:\n- [focus] (planner) watch:httpd-130-running trigger -> {command}\nSignal: watch httpd-130-running = 1 (limit 0.5)"
        );
        assert!(
            validate_evidence_grounding(&original, &planner, Some("httpd-130-running")).is_err()
        );

        // A shorter prefix or a quoted fragment of the bound command is not the bound command.
        let longer = command.replace(" --apply", " --apply --dry-run");
        let truncated = parse_reply(&format!(
            r#"{{"decision":"act","depth":"act","rationale":"x","evidence":["watch httpd-130-running = 1 (limit 0.5)"],"command":"{command}"}}"#
        ))
        .expect("valid act reply");
        let bound_longer = format!(
            "Supervisor memory:\n- [focus] (person) watch:httpd-130-running trigger -> {longer}\nSignal: watch httpd-130-running = 1 (limit 0.5)"
        );
        assert!(
            validate_evidence_grounding(&truncated, &bound_longer, Some("httpd-130-running"))
                .is_err()
        );
    }

    #[test]
    fn recent_decisions_omit_the_current_signal_and_queued_placeholders() {
        let entry = |seq: u64, signal_id: &str, reason: &str, outcome: ProactiveOutcome| {
            ProactiveLogEntry {
                seq,
                signal_id: signal_id.to_string(),
                category: ProactiveCategory::Watch,
                decision: aish_supervisor::proactive::ProactiveDecision {
                    signal_id: signal_id.to_string(),
                    category: ProactiveCategory::Watch,
                    verdict: ProactiveVerdict::Act,
                    depth: ProactiveDepth::Notify,
                    reason: reason.to_string(),
                    evidence: Vec::new(),
                    dedupe_key: "watch:disk".to_string(),
                    suppressed_by: None,
                    evaluated_at: 10,
                    next_check_at: 0,
                    expires_at: 0,
                },
                action: None,
                outcome,
                created_at: 10,
            }
        };
        let log = vec![
            entry(
                1,
                "ps-old",
                "kept prior decision",
                ProactiveOutcome::Notice("n1".into()),
            ),
            entry(
                2,
                "ps-current",
                "current queued policy allows",
                ProactiveOutcome::Queued,
            ),
            entry(
                3,
                "ps-other-queued",
                "other queued placeholder",
                ProactiveOutcome::Queued,
            ),
        ];
        let text = recent_decisions_section(&log, "ps-current");
        assert!(text.contains("kept prior decision"), "{text}");
        assert!(!text.contains("current queued"), "{text}");
        assert!(!text.contains("other queued"), "{text}");
        assert!(!text.contains("Queued"), "{text}");
    }

    fn fail_quiet(config: &mut aish_config::SupervisorConfig, timezone: &str) {
        config.proactive.quiet_hours = Some(aish_config::SupervisorQuietHours {
            start: "22:00".to_string(),
            end: "08:00".to_string(),
            timezone: timezone.to_string(),
        });
    }
}
