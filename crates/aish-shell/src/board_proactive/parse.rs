use super::*;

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

pub(crate) fn required_string<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<&'a str, String> {
    object
        .get(key)
        .and_then(|value| value.as_str())
        .ok_or_else(|| format!("proactive reply is missing string field `{key}`"))
}

pub(crate) fn bounded_required(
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

pub(crate) fn optional_string(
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

pub(crate) fn optional_u64(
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
pub(crate) fn validate_evidence_grounding(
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
pub(crate) fn person_binding_line(
    line: &str,
    subject: Option<&str>,
    command: Option<&str>,
) -> bool {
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
pub(crate) fn contains_token(text: &str, token: &str) -> bool {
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
pub(crate) fn command_grounded(command: &str, text: &str) -> bool {
    let command = command.trim();
    if command.is_empty() {
        return true;
    }
    text.lines()
        .any(|line| line_ends_with_command(line, command))
}

pub(crate) fn line_ends_with_command(line: &str, command: &str) -> bool {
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
pub(crate) struct FactTokens {
    all: Vec<String>,
    key: Vec<String>,
    cjk: Vec<String>,
}

pub(crate) fn fact_tokens(text: &str) -> FactTokens {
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
pub(crate) fn evidence_line_grounded(line: &str, grounding: &str) -> bool {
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
