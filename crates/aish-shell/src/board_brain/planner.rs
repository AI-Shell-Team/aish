use super::*;

/// One supervisor planner round.
///
/// `history` is [`Conversation::history_messages`] taken *before* the current
/// request was recorded, so the model reads each turn once, in its own role.
/// The per-turn `<state>` snapshot and the request ride together in the last
/// user turn: state is volatile and must stay after the stable prefix.
/// `backends` is the dispatch ladder as the host knows it — the daemon's own
/// chain in daemon mode, the local probe otherwise — so a step prompt names an
/// agent that can actually be launched. `timers` is the live schedule: the
/// model can only cancel a task whose id it can read.
pub async fn respond(
    base: &LlmSession,
    text: &str,
    history: &[ChatMessage],
    view: &View,
    watches: &[WatchItem],
    sessions: &[aish_supervisor::hub::HubSession],
    timers: &[ScheduledRow],
    backends: &str,
    memory: &str,
) -> Result<Reply, String> {
    let state = planner_state(view, watches, sessions, timers, backends, memory);
    let user = planner_user_message(text, &state);
    respond_messages(base, user, history, view, timers)
        .await
        .map(|planned| planned.reply)
}

/// One planner round: the decision plus the canonical tool-call/result
/// messages the next turn must replay.
#[derive(Debug, Clone)]
pub struct PlannedReply {
    pub reply: Reply,
    /// Assistant tool calls and `tool` results, in the order they were sent.
    /// Empty for a prose answer.
    pub transcript: Vec<ChatMessage>,
    /// The successful call, when the answer came from `supervisor_reply`.
    /// The shell replaces the last generic tool result with the application
    /// outcome before recording the transcript.
    pub tool_call: Option<ToolCall>,
}

/// The planner round over an already-assembled user turn.
///
/// The shell records the user request before this call and replays only that
/// request from history; the live `<state>` observation is part of this turn
/// alone. The returned transcript is what makes the next turn a standard ReAct
/// trace: assistant tool calls plus their `tool` results.
pub async fn respond_messages(
    base: &LlmSession,
    user: ChatMessage,
    history: &[ChatMessage],
    view: &View,
    timers: &[ScheduledRow],
) -> Result<PlannedReply, String> {
    let messages = planner_messages(history, user);
    tracing::debug!(
        messages = messages.len(),
        history_messages = history.len(),
        "supervisor planner context built"
    );
    let session = base.create_subsession();
    if !session.tool_specs().is_empty() {
        return Err("supervisor session unexpectedly has registered tools".into());
    }
    ask_planner(&session, messages, view, timers).await
}

/// The user turn sent for one planner round: the live state and the request as
/// two text parts of one message.
pub(crate) fn planner_user_message(text: &str, state: &str) -> ChatMessage {
    ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::Blocks(vec![
            ContentBlock::Text {
                text: format!("<state>\n{state}\n</state>"),
            },
            ContentBlock::Text {
                text: format!("<request>\n{}\n</request>", bounded(text, MAX_INPUT)),
            },
        ])),
        tool_calls: None,
        tool_call_id: None,
        name: None,
        reasoning_content: None,
        cache_control: None,
    }
}

/// One model round of the supervisor control plane.
pub(crate) struct ModelTurn {
    pub text: Option<String>,
    pub tool_calls: Vec<ToolCall>,
}

/// Sampling for one control-plane completion.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ControlSampling {
    pub temperature: f64,
    pub max_tokens: u32,
}

impl ControlSampling {
    /// Validate sampling values configured for a control-plane role.
    ///
    /// Temperature uses the same `0.0..=2.0` range the settings panel accepts,
    /// and max_tokens must be positive: zero means "no cap" to the providers and
    /// would let a control-plane decision run without its finite output bound.
    /// The high end is capped at the supervisor's ceiling.
    pub(crate) fn bounded(temperature: f64, max_tokens: u32) -> Result<Self, String> {
        if !temperature.is_finite() || !(0.0..=2.0).contains(&temperature) {
            return Err(format!(
                "control-plane temperature must be between 0.0 and 2.0, got {temperature}"
            ));
        }
        if max_tokens == 0 {
            return Err("control-plane max_tokens must be greater than 0".into());
        }
        Ok(Self {
            temperature,
            max_tokens: max_tokens.min(SUPERVISOR_MAX_TOKENS),
        })
    }
}

/// Run one non-streaming completion with optional tools and normalize the
/// response through [`StreamParser`], so every dialect (OpenAI, Anthropic,
/// Responses, Gemini) yields the same text/tool/usage shape.
pub(crate) async fn one_shot(
    session: &LlmSession,
    messages: &[ChatMessage],
    tools: Option<&[ToolSpec]>,
) -> Result<ModelTurn, String> {
    // Respect a smaller configured budget; 8192 is the control-plane ceiling,
    // not a request to exceed the person's own cap.
    let max_tokens = session
        .max_tokens()
        .unwrap_or(SUPERVISOR_MAX_TOKENS)
        .min(SUPERVISOR_MAX_TOKENS);
    let sampling = ControlSampling {
        temperature: SUPERVISOR_TEMPERATURE,
        max_tokens,
    };
    one_shot_with_sampling(session, messages, tools, sampling).await
}

/// Run one control-plane completion with explicit, already-bounded sampling.
pub(crate) async fn one_shot_with_sampling(
    session: &LlmSession,
    messages: &[ChatMessage],
    tools: Option<&[ToolSpec]>,
    sampling: ControlSampling,
) -> Result<ModelTurn, String> {
    let response = session
        .chat_completion_raw(
            messages,
            tools,
            false,
            Some(sampling.temperature),
            Some(sampling.max_tokens),
        )
        .await
        .map_err(|error| error.to_string())?;
    let json = match response {
        LlmResponse::Json(json) => json,
        LlmResponse::Stream(_) => {
            return Err("supervisor model returned a stream for a non-streaming request".into())
        }
    };
    let (text, _reasoning, tool_calls, usage) = StreamParser::parse_response(&json);
    if let Some(usage) = &usage {
        session.record_usage_public(usage.clone());
        tracing::debug!(
            prompt_tokens = usage.prompt_tokens,
            cached_tokens = usage.cached_tokens,
            completion_tokens = usage.completion_tokens,
            "supervisor model usage"
        );
    }
    Ok(ModelTurn { text, tool_calls })
}

/// The conversation as chat messages, with the request as the newest turn.
///
/// The state block and the request are separate text parts of one user turn:
/// the model sees a boundary, and a changing state value never moves the
/// historical prefix.
pub(crate) fn planner_messages(history: &[ChatMessage], user: ChatMessage) -> Vec<ChatMessage> {
    let mut messages = Vec::with_capacity(history.len() + 2);
    messages.push(ChatMessage::system(SYSTEM));
    messages.extend_from_slice(history);
    messages.push(user);
    messages
}

/// The per-turn live state, with sections dropped lowest-priority first when
/// the whole block would exceed [`MAX_STATE`].
///
/// Priority is deliberate: durable memory and the Agenda drive decisions; the
/// session list supports explicit operations; timers and monitors are
/// read-only context; the dispatch ladder is a single line and is never worth
/// dropping before a monitor.
pub(crate) fn planner_state(
    view: &View,
    watches: &[WatchItem],
    sessions: &[aish_supervisor::hub::HubSession],
    timers: &[ScheduledRow],
    backends: &str,
    memory: &str,
) -> String {
    let sections: [(&str, String, u8); 6] = [
        ("Supervisor memory", memory_section(memory), 5),
        (
            "Agenda and result summaries",
            format!("Agenda and result summaries:\n{}", agenda(view)),
            5,
        ),
        (
            "Sessions",
            format!(
                "Sessions (id, lifecycle, result card):\n{}",
                session_list(sessions)
            ),
            4,
        ),
        ("Scheduled tasks", schedule_section(timers), 3),
        (
            "Active monitors",
            format!("Active monitors:\n{}", monitor_list(watches)),
            2,
        ),
        ("Coding agents", backends_section(backends), 1),
    ];

    let keep = fit_sections(&sections, MAX_STATE);
    let mut out = String::new();
    for (index, (_, body, _)) in sections.iter().enumerate() {
        if keep[index] && !body.trim().is_empty() {
            out.push_str(body);
            if !body.ends_with('\n') {
                out.push('\n');
            }
        }
    }
    out
}

/// Which state sections survive a byte budget, dropping the lowest priority
/// first. Kept out of [`planner_state`] so the policy is testable without
/// fabricating a board large enough to trip it.
pub(crate) fn fit_sections(sections: &[(&str, String, u8)], max: usize) -> Vec<bool> {
    let mut keep = vec![true; sections.len()];
    let mut remaining: usize = sections.iter().map(|(_, body, _)| body.len()).sum();
    let mut order: Vec<usize> = (0..sections.len()).collect();
    order.sort_by_key(|&index| sections[index].2);
    for &index in &order {
        if remaining <= max {
            break;
        }
        if sections[index].1.trim().is_empty() {
            continue;
        }
        remaining = remaining.saturating_sub(sections[index].1.len());
        keep[index] = false;
        tracing::warn!(
            section = sections[index].0,
            dropped_bytes = sections[index].1.len(),
            "supervisor state section dropped to fit the prompt budget"
        );
    }
    keep
}

/// Return the JSON object string a control-plane tool call supplied.
///
/// Providers normally send `function.arguments` as one object string, but some
/// wrap the object in a second JSON string. Accept that one unambiguous layer
/// and report why any other payload was refused, so the repair prompt and the
/// eventual notice name what the model actually sent instead of a bare "not a
/// JSON object".
pub(crate) fn tool_arguments_object(raw: &str) -> Result<Cow<'_, str>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("arguments were empty".into());
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).map_err(|err| {
        format!(
            "arguments were not valid JSON ({} at line {}, column {})",
            err,
            err.line(),
            err.column()
        )
    })?;
    if let serde_json::Value::String(inner) = &value {
        let inner = inner.trim();
        if inner.starts_with('{') {
            let parsed: serde_json::Value = serde_json::from_str(inner).map_err(|err| {
                format!(
                    "arguments were a JSON string wrapping invalid JSON ({} at line {}, column {})",
                    err,
                    err.line(),
                    err.column()
                )
            })?;
            if parsed.is_object() {
                return Ok(Cow::Owned(inner.to_string()));
            }
        }
        return Err("arguments were a JSON string, not an object".into());
    }
    if value.is_object() {
        return Ok(Cow::Borrowed(trimmed));
    }
    let kind = match value {
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Null => "null",
        serde_json::Value::String(_) | serde_json::Value::Object(_) => unreachable!(),
    };
    Err(format!("arguments were a JSON {kind}, not an object"))
}

/// Whether an error means the provider rejected the tool declaration, so the
/// same conversation can be retried with the JSON fallback.
/// Run one control-plane tool loop: offer the decision tool, fall back to the
/// JSON protocol if the provider rejects tools, and return one repaired answer.
///
/// The caller owns the prompt, the parser, and the sampling override; this
/// helper owns the loop shape shared by review and proactive planners.
pub(crate) async fn run_control_plane_tool<T, P>(
    session: &LlmSession,
    mut messages: Vec<ChatMessage>,
    tool: &ToolSpec,
    tool_name: &str,
    role: &str,
    fields_hint: &str,
    sampling: Option<ControlSampling>,
    mut parse: P,
) -> Result<T, String>
where
    P: FnMut(&str) -> Result<T, String>,
{
    let mut with_tools = true;
    let mut tool_fallback_used = false;
    let mut repairs = 0usize;
    loop {
        let tools = if with_tools {
            Some(std::slice::from_ref(tool) as &[ToolSpec])
        } else {
            None
        };
        let turn = match sampling {
            Some(sampling) => one_shot_with_sampling(session, &messages, tools, sampling).await,
            None => one_shot(session, &messages, tools).await,
        };
        let turn = match turn {
            Ok(turn) => turn,
            Err(error) if with_tools && !tool_fallback_used && is_tool_rejection(&error) => {
                tracing::warn!(%error, role, "control-plane provider rejected tools; retrying with the JSON fallback");
                with_tools = false;
                tool_fallback_used = true;
                continue;
            }
            Err(error) => return Err(error),
        };

        let Some(call) = turn
            .tool_calls
            .iter()
            .find(|call| call.name == tool_name)
            .cloned()
        else {
            return parse(&turn.text.unwrap_or_default());
        };

        let arguments = match tool_arguments_object(&call.arguments) {
            Ok(arguments) => arguments,
            Err(reason) => {
                let error = format!(
                    "{role} tool arguments must be one JSON object with the {fields_hint} fields ({reason})"
                );
                if repairs < MAX_TOOL_REPAIRS {
                    repairs += 1;
                    messages.push(assistant_tool_message(&call));
                    messages.push(tool_error_message(&call, &error));
                    continue;
                }
                return Err(error);
            }
        };

        match parse(&arguments) {
            Ok(reply) => return Ok(reply),
            Err(error) if repairs < MAX_TOOL_REPAIRS => {
                tracing::warn!(%error, role, "control-plane reply rejected; asking for a repair");
                repairs += 1;
                messages.push(assistant_tool_message(&call));
                messages.push(tool_error_message(&call, &error));
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn is_tool_rejection(error: &str) -> bool {
    let text = error.to_ascii_lowercase();
    let bad_request = text.contains("400")
        || text.contains("422")
        || text.contains("bad request")
        || text.contains("invalid request");
    bad_request
        && (text.contains("tool")
            || text.contains("function")
            || text.contains("unknown field")
            || text.contains("additional properties"))
}

/// The assistant turn that asked for a tool, replayed before its result.
pub(crate) fn assistant_tool_message(call: &ToolCall) -> ChatMessage {
    ChatMessage {
        role: "assistant".into(),
        content: None,
        tool_calls: Some(vec![call.clone()]),
        tool_call_id: None,
        name: None,
        reasoning_content: None,
        cache_control: None,
    }
}

/// A structured tool error the model can repair against in the same round.
pub(crate) fn tool_error_message(call: &ToolCall, error: &str) -> ChatMessage {
    ChatMessage::tool_result(
        call.id.clone(),
        serde_json::json!({"ok": false, "error": error}).to_string(),
    )
}

/// The host's acknowledgement of an accepted decision. Recorded as the `tool`
/// result beside the assistant's call, so the next turn replays a standard
/// ReAct trace instead of a prose paraphrase of it.
pub(crate) fn tool_success_message(call: &ToolCall, reply: &Reply) -> ChatMessage {
    // The host has not applied the decision yet; the application outcome
    // replaces this placeholder with the actual saved count before it is
    // replayed. Reporting zero here keeps an unapplied draft from reading as a
    // stored memory.
    ChatMessage::tool_result(
        call.id.clone(),
        planner_tool_result(reply, &[], &[], 0, &[]),
    )
}

/// The `tool` result the shell records after applying a planner decision.
///
/// `results` are the host's own outcome lines (created tickets, session
/// operations, registration failures), `created` is the ids `accept_plan`
/// returned, `remembered` is how many memory drafts were actually saved, and
/// `remember_errors` names the drafts that could not be. The result is built
/// after application, so `ok` describes what happened rather than what the
/// model asked for.
pub(crate) fn planner_tool_result(
    reply: &Reply,
    results: &[String],
    created: &[String],
    remembered: usize,
    remember_errors: &[String],
) -> String {
    let ok = remember_errors.is_empty()
        && !results.iter().any(|line| {
            line.contains("失败")
                || line.contains("未注册")
                || line.contains("无法")
                || line.contains("没有")
        });
    serde_json::json!({
        "ok": ok,
        "results": results,
        "created": created,
        "steps": reply.steps.len(),
        "sessions": reply.sessions.actions.len(),
        "watches": reply.watches.len(),
        "remember": remembered,
        "errors": remember_errors,
        "schedule": reply.schedule.is_some(),
        "unschedule": reply.unschedule.len(),
        "unwatch": reply.unwatch.len(),
        "refused": reply.refused,
        "ignored_deps": reply.ignored_deps,
    })
    .to_string()
}

/// Maximum number of monitor proposals in one planner reply.
pub(crate) const MAX_WATCH_PROPOSALS: usize = 6;

/// The JSON schema of one monitor spec, shared by planner and slow judge.
pub(crate) fn watch_spec_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "id": {"type": "string"},
            "name": {"type": "string"},
            "kind": {"type": "string", "enum": ["disk", "load", "memory", "failed_units", "command_failures", "work_disk", "command"]},
            "unit": {"type": "string"},
            "limit": {"type": "number"},
            "above_is_bad": {"type": "boolean"},
            "command": {"type": "string", "description": "Required for kind=command: a read-only shell probe whose stdout starts with one finite number."},
            "interval_secs": {"type": "integer", "minimum": aish_supervisor::watch::MIN_COMMAND_INTERVAL_SECS, "maximum": aish_supervisor::watch::MAX_COMMAND_INTERVAL_SECS, "description": "Seconds between samples for kind=command; default 30."},
            "priority": {"type": "integer", "minimum": -100, "maximum": 100, "description": "Panel ordering weight; higher appears first."}
        },
        "required": ["id", "name", "kind", "limit"]
    })
}

/// The JSON schema of one planner/slow-judge memory summary.
pub(crate) fn memory_draft_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "kind": {"type": "string", "enum": ["preference", "environment", "focus"], "description": "Use focus for what the person asked the supervisor to watch or check (project, host, service, skill)."},
            "text": {"type": "string", "minLength": 4, "maxLength": aish_supervisor::memory::MAX_ENTRY_CHARS}
        },
        "required": ["kind", "text"]
    })
}

/// The control-plane tool: one decision object, the same fields the JSON
/// fallback accepts. The schema — not a prose paragraph — owns field names,
/// enumerations and array caps.
pub(crate) fn supervisor_tool() -> ToolSpec {
    let step = serde_json::json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "description": "Stable short id, unique in this reply."},
            "title": {"type": "string", "description": "One line shown on the board."},
            "prompt": {"type": "string", "description": "Self-contained worker instructions."},
            "depends_on": {"type": "array", "items": {"type": "string"}, "description": "Step ids in this reply or Agenda ticket ids."},
            "priority": {"type": "integer", "minimum": 0, "maximum": 255},
            "acceptance": {"type": "array", "items": {"type": "string"}, "description": "Verifiable outcomes; each must be evidenced by the result card or a saved artifact."}
        },
        "required": ["id", "title", "prompt"]
    });
    let parameters = serde_json::json!({
        "type": "object",
        "properties": {
            "message": {"type": "string", "description": "One or two sentences the person reads in chat; may be empty for an action-only reply."},
            "steps": {"type": "array", "maxItems": MAX_STEPS, "items": step},
            "sessions": {
                "type": "array",
                "maxItems": 8,
                "items": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["create", "resume", "stop", "delete", "query"]},
                        "id": {"type": "string", "description": "Required for every action except create."},
                        "goal": {"type": "string", "description": "Required for create."}
                    },
                    "required": ["action"]
                }
            },
            "watches": {
                "type": "array",
                "maxItems": MAX_WATCH_PROPOSALS,
                "description": "Ordered monitor proposals; each still requires approval before installation.",
                "items": {
                    "type": "object",
                    "properties": {
                        "spec": watch_spec_schema(),
                        "why": {"type": "string", "maxLength": 500}
                    },
                    "required": ["spec", "why"]
                }
            },
            "remember": {
                "type": "array",
                "maxItems": aish_supervisor::memory::MAX_MEMORY_DRAFTS,
                "description": "Durable one-line summaries: standing preference, environment fact, or focus summary of what to watch/check.",
                "items": memory_draft_schema()
            },
            "schedule": {
                "type": "object",
                "properties": {
                    "every": {"type": "string", "description": "Period such as 30m; use this or at, never both."},
                    "at": {"type": "string", "description": "Local clock time such as 17:00 for a one-shot."},
                    "kind": {"type": "string", "enum": ["command", "goal"]},
                    "task": {"type": "string"},
                    "acceptance": {"type": "array", "items": {"type": "string"}, "description": "Verifiable outcomes; each must be evidenced by the result card or a saved artifact."}
                },
                "required": ["task"]
            },
            "unschedule": {"type": "array", "items": {"type": "string"}},
            "unwatch": {"type": "array", "maxItems": 32, "items": {"type": "string"}, "description": "Active monitor ids to remove; use only ids listed under Active monitors."}
        }
    });
    ToolSpec {
        r#type: "function".into(),
        function: FunctionSpec {
            name: SUPERVISOR_TOOL.into(),
            description: "Submit the single supervisor decision for this turn. Call once for any turn that asks for work or changes the board; do not also write the decision as prose.".into(),
            parameters,
        },
    }
}

/// Ask the planner once, repairing an invalid tool payload through a tool
/// result instead of failing the whole turn.
pub(crate) async fn ask_planner(
    session: &LlmSession,
    messages: Vec<ChatMessage>,
    view: &View,
    timers: &[ScheduledRow],
) -> Result<PlannedReply, String> {
    let tool = supervisor_tool();
    let mut messages = messages;
    let mut transcript: Vec<ChatMessage> = Vec::new();
    let mut with_tools = true;
    let mut tool_fallback_used = false;
    let mut repairs = 0usize;
    let mut empty_retries = 0u8;

    loop {
        let tools = if with_tools {
            Some(std::slice::from_ref(&tool) as &[ToolSpec])
        } else {
            None
        };
        let turn = match one_shot(session, &messages, tools).await {
            Ok(turn) => turn,
            Err(error) if with_tools && !tool_fallback_used && is_tool_rejection(&error) => {
                tracing::warn!(%error, "supervisor provider rejected tools; retrying with the JSON fallback");
                with_tools = false;
                tool_fallback_used = true;
                continue;
            }
            Err(error) => return Err(error),
        };

        let Some(call) = turn
            .tool_calls
            .iter()
            .find(|call| call.name == SUPERVISOR_TOOL)
            .cloned()
        else {
            // A provider can hallucinate a tool name outside the one we
            // offered. Giving it a tool error to repair against is better than
            // reading an empty content field as "no answer".
            if let Some(other) = turn.tool_calls.first().cloned() {
                if repairs < MAX_TOOL_REPAIRS {
                    repairs += 1;
                    let assistant = assistant_tool_message(&other);
                    let error = tool_error_message(
                        &other,
                        &format!(
                            "unknown tool `{}`; call `{}` with one JSON decision object",
                            other.name, SUPERVISOR_TOOL
                        ),
                    );
                    messages.push(assistant.clone());
                    messages.push(error.clone());
                    transcript.push(assistant);
                    transcript.push(error);
                    continue;
                }
                return Err(format!(
                    "supervisor called unknown tool `{}` instead of `{}`",
                    other.name, SUPERVISOR_TOOL
                ));
            }
            let raw = turn.text.unwrap_or_default();
            if raw.trim().is_empty() {
                if empty_retries == 0 {
                    empty_retries = 1;
                    tracing::warn!(
                        "supervisor returned an empty response; retrying the planning round once"
                    );
                    continue;
                }
                return Err("supervisor returned no answer".into());
            }
            // The fallback protocol and a plain conversational answer both
            // arrive as content; the shared parser decides which it is.
            return parse_reply_with_board(&raw, view, timers).map(|reply| PlannedReply {
                reply,
                transcript,
                tool_call: None,
            });
        };

        let arguments = match tool_arguments_object(&call.arguments) {
            Ok(arguments) => arguments,
            Err(reason) => {
                if repairs < MAX_TOOL_REPAIRS {
                    repairs += 1;
                    let assistant = assistant_tool_message(&call);
                    let error = tool_error_message(
                        &call,
                        &format!(
                            "arguments must be one JSON object with the decision fields ({reason})"
                        ),
                    );
                    messages.push(assistant.clone());
                    messages.push(error.clone());
                    transcript.push(assistant);
                    transcript.push(error);
                    continue;
                }
                return Err(format!(
                    "supervisor tool arguments are not a JSON object ({reason})"
                ));
            }
        };

        match parse_reply_with_board(&arguments, view, timers) {
            Ok(reply) => {
                transcript.push(assistant_tool_message(&call));
                transcript.push(tool_success_message(&call, &reply));
                return Ok(PlannedReply {
                    reply,
                    transcript,
                    tool_call: Some(call),
                });
            }
            Err(error) if repairs < MAX_TOOL_REPAIRS => {
                tracing::warn!(%error, "supervisor tool reply rejected; asking for a repair");
                repairs += 1;
                let assistant = assistant_tool_message(&call);
                let error = tool_error_message(&call, &error);
                messages.push(assistant.clone());
                messages.push(error.clone());
                transcript.push(assistant);
                transcript.push(error);
            }
            Err(error) => return Err(error),
        }
    }
}
