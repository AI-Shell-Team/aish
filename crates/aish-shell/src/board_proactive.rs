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
    CategoryPolicy, ProactiveCategory, ProactiveDepth, ProactiveMode, ProactivePolicy,
    ProactiveReply, ProactiveSignal, ProactiveVerdict, QuietHours, SlowJudgePolicy,
};
use aish_supervisor::watch::WatchItem;
use aish_supervisor::View;

use crate::board_brain::{
    assistant_tool_message, is_tool_rejection, one_shot_with_sampling, tool_error_message,
    ControlSampling,
};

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
/// Bytes the immutable `<signal>` packet may occupy.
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
/// Longest dedupe key.
const MAX_DEDUPE_KEY: usize = 160;
/// One repair round after an invalid tool payload.
const MAX_REPAIRS: usize = 1;

const PROACTIVE_SYSTEM: &str = concat!(
    "You are the user's proactive supervisor in an AI shell: a decision-maker, never an executor. ",
    "You have no shell, no file access and no way to probe the machine; you cannot run commands, install monitors, create schedules or call any tool other than proactive_reply. ",
    "Default to silence. Act only when the supplied signal and policy evidence make the action clearly worthwhile, and never treat relevance alone as worth interrupting for. ",
    "Evidence must come from the current <state> or <signal>. Never invent readings, paths, commands, reminders or prior outcomes. ",
    "When proactive_reply is available, call it exactly once with the decision object; the tool schema is authoritative for field names and limits. ",
    "When the tool is unavailable, return exactly one JSON object: ",
    r#"{"decision":"silent|wait|act","depth":"observe|notify|ask|act","rationale":"...","evidence":["..."],"dedupe_key":"...","message":"","task":"","acceptance":[]}"#,
    ". ",
    "Follow the category max depth and allow_auto_ticket values in <state>; never exceed them. ",
    "For silent or wait, leave message and task empty and request no action. ",
    "For act at notify depth, write a short one- or two-sentence message for the person. ",
    "For act at ask or act depth, provide a self-contained task and verifiable outcome acceptance criteria; ask needs a person's approval before the work runs, while act is allowed only when allow_auto_ticket is true and max_depth is act. ",
    "Do not ask for a schedule, a new monitor, a shell command or a retry loop. ",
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
            "dedupe_key": {
                "type": "string",
                "maxLength": MAX_DEDUPE_KEY,
                "description": "Stable key for this subject so repeats can be suppressed."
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
    let mut messages = proactive_messages(signal, policy, history, view, watches, sessions, memory);
    let tool = proactive_tool();
    let mut with_tools = true;
    let mut tool_fallback_used = false;
    let mut repairs = 0usize;

    loop {
        let tools = if with_tools {
            Some(std::slice::from_ref(&tool) as &[ToolSpec])
        } else {
            None
        };
        let turn = match one_shot_with_sampling(&session, &messages, tools, sampling).await {
            Ok(turn) => turn,
            Err(error) if with_tools && !tool_fallback_used && is_tool_rejection(&error) => {
                tracing::warn!(%error, "proactive provider rejected tools; retrying with the JSON fallback");
                with_tools = false;
                tool_fallback_used = true;
                continue;
            }
            Err(error) => return Err(error),
        };

        let Some(call) = turn
            .tool_calls
            .iter()
            .find(|call| call.name == PROACTIVE_TOOL)
            .cloned()
        else {
            return parse_reply(&turn.text.unwrap_or_default());
        };

        let arguments_are_object = serde_json::from_str::<serde_json::Value>(&call.arguments)
            .ok()
            .is_some_and(|value| value.is_object());
        if !arguments_are_object {
            let error = "proactive tool arguments must be one JSON object with the decision fields";
            if repairs < MAX_REPAIRS {
                repairs += 1;
                messages.push(assistant_tool_message(&call));
                messages.push(tool_error_message(&call, error));
                continue;
            }
            return Err(error.into());
        }

        match parse_reply(&call.arguments) {
            Ok(reply) => return Ok(reply),
            Err(error) if repairs < MAX_REPAIRS => {
                tracing::warn!(%error, "proactive reply rejected; asking for a repair");
                repairs += 1;
                messages.push(assistant_tool_message(&call));
                messages.push(tool_error_message(&call, &error));
            }
            Err(error) => return Err(error),
        }
    }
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
    let rationale = bounded_required(object, "rationale", 1, MAX_RATIONALE)?;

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

    let dedupe_key = optional_string(object, "dedupe_key", MAX_DEDUPE_KEY)?;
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
                if task.is_none() {
                    return Err("proactive ask/act requires a task".into());
                }
                if acceptance.is_empty() {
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
        dedupe_key,
        message,
        task,
        acceptance,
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

/// The messages one proactive planner round sends.
fn proactive_messages(
    signal: &ProactiveSignal,
    policy: &ProactivePolicy,
    history: &[ChatMessage],
    view: &View,
    watches: &[WatchItem],
    sessions: &[HubSession],
    memory: &str,
) -> Vec<ChatMessage> {
    let state = proactive_state(signal, policy, view, watches, sessions, memory);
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
                text: format!("<signal>\n{}\n</signal>", signal_packet(signal)),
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

/// The volatile state block: policy, memory, Agenda, monitors and sessions.
///
/// Degradation drops sessions first, then monitors, then Agenda rows; the
/// policy and memory survive because the signal cannot be judged without them.
fn proactive_state(
    signal: &ProactiveSignal,
    policy: &ProactivePolicy,
    view: &View,
    watches: &[WatchItem],
    sessions: &[HubSession],
    memory: &str,
) -> String {
    let category = policy.category(signal.category);
    let policy_body = policy_section(signal.category, policy.mode, category);
    let memory_body = crate::board_brain::memory_section(memory);
    let agenda_body = agenda_section(view);
    let monitors_body = monitor_section(watches);
    let sessions_body = session_section(sessions);

    let mut total = policy_body.len()
        + memory_body.len()
        + agenda_body.len()
        + monitors_body.len()
        + sessions_body.len();
    let mut agenda_body = agenda_body;
    let mut monitors_body = monitors_body;
    let mut sessions_body = sessions_body;
    if total > MAX_STATE {
        total = total.saturating_sub(sessions_body.len());
        sessions_body.clear();
    }
    if total > MAX_STATE {
        total = total.saturating_sub(monitors_body.len());
        monitors_body.clear();
    }
    if total > MAX_STATE {
        let brief = agenda_brief(view);
        if brief.len() < agenda_body.len() {
            total = total.saturating_sub(agenda_body.len() - brief.len());
            agenda_body = brief;
        }
        let _ = total;
    }

    let mut out = String::new();
    for body in [
        &policy_body,
        &memory_body,
        &agenda_body,
        &monitors_body,
        &sessions_body,
    ] {
        if body.trim().is_empty() {
            continue;
        }
        out.push_str(body);
        if !body.ends_with('\n') {
            out.push('\n');
        }
    }
    if out.len() <= MAX_STATE {
        return out;
    }
    let mut bounded = String::new();
    for body in [
        &policy_body,
        &memory_body,
        &agenda_body,
        &monitors_body,
        &sessions_body,
    ] {
        append_bounded(&mut bounded, body, MAX_STATE);
    }
    bounded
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
    category: aish_supervisor::proactive::ProactiveCategory,
    mode: aish_supervisor::proactive::ProactiveMode,
    policy: CategoryPolicy,
) -> String {
    format!(
        "Proactive policy:\n- mode: {}\n- signal category: {}\n- category enabled: {}\n- max depth: {}\n- allow_auto_ticket: {}\n- cooldown_secs: {}\n- hourly_cap: {}\n- daily_cap: {}\n",
        mode.as_str(),
        category.as_str(),
        policy.enabled,
        policy.max_depth.as_str(),
        policy.allow_auto_ticket,
        policy.cooldown_secs,
        policy.hourly_cap,
        policy.daily_cap,
    )
}

fn agenda_section(view: &View) -> String {
    let mut out = String::from("Agenda (id, stage, title, detail):\n");
    for row in view.rows().iter().take(16) {
        let line = format!(
            "{} [{}] {} — {}\n",
            bounded(&row.id, 64),
            row.stage.label(),
            bounded(&row.title, 160),
            bounded(&row.detail, 200),
        );
        if out.len() + line.len() > MAX_STATE {
            break;
        }
        out.push_str(&line);
    }
    out
}

fn agenda_brief(view: &View) -> String {
    let mut out = String::from("Agenda (id, stage, title):\n");
    for row in view.rows().iter().take(16) {
        let line = format!(
            "{} [{}] {}\n",
            bounded(&row.id, 64),
            row.stage.label(),
            bounded(&row.title, 160),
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
            bounded(&item.id, 64),
            bounded(&item.name, 80),
            bounded(&item.display_value(), 40),
            bounded(&item.display_limit(), 40),
            bounded(&item.note, 120),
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
            bounded(&session.id, 64),
            session.lifecycle,
            bounded(&session.title, 160),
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
        .map(|line| format!("- {}", bounded(&line, MAX_EVIDENCE_CHARS)))
        .collect::<Vec<_>>()
        .join("\n");
    let out = format!(
        "Category: {}\nSignal id: {}\nSubject: {}\nObserved at (unix): {}\nEvidence:\n{}",
        signal.category.as_str(),
        bounded(&signal.id, 120),
        bounded(&signal.subject, 160),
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
            "dedupe_key": "watch:disk",
            "message": "disk is at 95%"
        }"#;
        let reply = parse_reply(raw).expect("parses");
        assert_eq!(reply.verdict, ProactiveVerdict::Act);
        assert_eq!(reply.depth, ProactiveDepth::Notify);
        assert_eq!(reply.message, "disk is at 95%");
        assert_eq!(reply.dedupe_key, "watch:disk");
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

    fn fail_quiet(config: &mut aish_config::SupervisorConfig, timezone: &str) {
        config.proactive.quiet_hours = Some(aish_config::SupervisorQuietHours {
            start: "22:00".to_string(),
            end: "08:00".to_string(),
            timezone: timezone.to_string(),
        });
    }
}
