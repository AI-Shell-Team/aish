use super::*;

/// Accept bare JSON or one explicitly labelled JSON block with optional prose.
///
/// `Ok(None)` is a reply that carries no object at all: prose. Whether prose
/// answers the turn is the caller's decision — a conversational turn's answer
/// *is* words (`parse_reply`), while a review's answer is a decision and
/// therefore still requires the object
/// ([`parse_review`](crate::board_review::parse_review)) — but every
/// *malformed* attempt at an object is an error here, because guessing which of
/// two blocks the model meant is how a plan gets silently dropped.
///
/// Only a `json` fence is structure. A reply that quotes a config in a `yaml`
/// or unlabelled block is prose: it is a conversational answer that happens to
/// contain a fence, and refusing it would lose the answer over its formatting.
/// Prose that *wraps* an action object is refused later, by
/// [`parse_reply_allowing`] — not here, because this function's job is to find
/// the body, not to judge the turn.
pub(crate) fn response_json_body(raw: &str) -> Result<Option<&str>, String> {
    let raw = raw.trim();
    // A reply that opens `{` has promised the reply object, so it is parsed
    // strictly: a malformed one is reported (`invalid supervisor object`)
    // instead of being shown to the person as chat prose. Nothing else is
    // structure — not a leading `[` (`"[1/3] s1 done"` is a sentence), and not
    // a fence labelled anything but `json`.
    if raw.starts_with('{') {
        return Ok(Some(raw));
    }
    let Some((prefix, fenced)) = raw.split_once("```json") else {
        return Ok(None);
    };
    let close = fenced
        .find("```")
        .ok_or("supervisor JSON block is incomplete")?;
    let suffix = fenced[close + 3..].trim();
    if prefix.contains("```") || suffix.contains("```") {
        return Err("supervisor response contains multiple code blocks".into());
    }
    let body = fenced[..close].trim();
    if body.is_empty() {
        return Err("supervisor JSON block is empty".into());
    }
    Ok(Some(body))
}

/// Whether `text` carries an action-shaped JSON object somewhere inside it.
///
/// The reply shape is the whole object, one `json` fence, or words. An object
/// embedded mid-sentence is none of those, and it is detected only in order to
/// refuse the turn: showing it as prose would put a plan in CHAT that the board
/// never ran, and pulling it out would be the extraction this module promises
/// never to do. Only action keys count, so a sentence that quotes unrelated
/// JSON — or a `yaml` fence — stays prose.
pub(crate) fn embeds_action(text: &str) -> bool {
    const ACTION_KEYS: [&str; 7] = [
        "steps",
        "sessions",
        "watches",
        "watch",
        "remember",
        "schedule",
        "unschedule",
    ];
    // Cheap reject first: a sentence that never names one of the action keys
    // cannot wrap an action, so the parser below never runs on ordinary prose
    // that happens to contain braces.
    if !ACTION_KEYS.iter().any(|key| text.contains(*key)) {
        return false;
    }
    // `serde_json`'s streaming reader is what makes the brace scan correct: it
    // skips braces inside strings (`{"prompt":"use { here"}`) and stops at the
    // end of the first value, so no hand-written depth counter has to agree
    // with the JSON grammar.
    for (start, _) in text.match_indices('{') {
        let mut values =
            serde_json::Deserializer::from_str(&text[start..]).into_iter::<serde_json::Value>();
        let Some(Ok(serde_json::Value::Object(fields))) = values.next() else {
            continue;
        };
        if ACTION_KEYS.iter().any(|key| fields.contains_key(*key)) {
            return true;
        }
    }
    false
}

/// Validate a planner or review reply before dispatching any action.
///
/// Every field is checked before anything runs, and the checks are all
/// *recoverable or whole*: a plan is refused whole (a truncated dependency
/// graph is a different plan), a session batch is refused whole and reported,
/// and prose is bounded rather than treated as a defect. What is never done is
/// executing part of a batch and quietly dropping the rest — the person would
/// have no way to tell which operations took effect.
///
/// A conversational turn may answer in plain prose: a status question ("what is
/// running?") has a sentence for an answer, and refusing it made the supervisor
/// report "规划失败" for a turn that had nothing to plan. Prose is accepted
/// **only** as a message — it can carry no step, session operation, watch or
/// schedule, so a plain-text answer cannot execute anything. Anything that
/// *looks* like structure (a reply that opens `{`, or a `json` fence) is still
/// parsed and validated strictly; a malformed object is an error, never
/// silently demoted to prose. A sentence that quotes *unrelated* JSON keeps its
/// words, while a sentence — or a JSON array — that wraps an action object (one
/// with `steps` / `sessions` / `watch` / `schedule` / `unschedule`) is refused
/// rather than shown as chat prose the board never acted on: see
/// [`embeds_action`].
///
/// `extra_structure` says the caller's own field carries what this turn does.
///
/// A review carries `accept`, which is a decision even when there is no
/// narration and no plan; that is how the review check reaches the message
/// check without this module having to know about reviews.
pub(crate) fn parse_reply_allowing(raw: &str, extra_structure: bool) -> Result<Reply, String> {
    parse_reply_core(raw, extra_structure, None, None)
}

/// The strict parser with no extra structure and no Agenda ids.
///
/// Only the tests use this shape: the planner path goes through
/// [`parse_reply_with_board`], and a review goes through
/// [`parse_reply_allowing`] with its own `accept` bit.
#[cfg(test)]
pub(crate) fn parse_reply(raw: &str) -> Result<Reply, String> {
    parse_reply_allowing(raw, false)
}

/// The planner path's parser: a plan may also wait on tickets already on the
/// Agenda, and may cancel a timer that is actually on the board.
///
/// `depends_on` has two legal id spaces — the steps of this same reply and the
/// tickets listed under Agenda. The parser in `aish-supervisor` sees only the
/// reply, so the board's ids are supplied here, from `view`; session ids are
/// excluded because a session is independent work, not a prerequisite a new
/// step can wait on.
///
/// A reference to neither space is **filtered out and reported**, not refused:
/// one bad edge used to fail the whole plan with a message that named no id, so
/// the model could only repeat the same mistake. The step keeps its remaining
/// edges (or becomes a root) and reaches the person again through
/// [`Reply::ignored_deps`]. Everything else — a duplicated id, a cycle, a
/// missing id — is still refused whole.
///
/// `timers` is the same rule for `unschedule`: an id on this list is applied,
/// an id that is not is reported through [`Reply::refused`] and the rest of the
/// turn still runs.
pub(crate) fn parse_reply_with_board(
    raw: &str,
    view: &View,
    timers: &[ScheduledRow],
) -> Result<Reply, String> {
    let known = agenda_ids(view);
    parse_reply_core(raw, false, Some(&known), Some(timers))
}

/// The ids a `depends_on` entry may name besides this reply's own steps.
///
/// Sessions share the ticket space (`aish_supervisor::hub::SESSION_ID_PREFIX`),
/// and a session row is a ticket with its own lifecycle, but a new step waiting
/// on one is a request the person did not make: the prompt lists sessions in
/// their own section for lifecycle operations, never as prerequisites.
pub(crate) fn agenda_ids(view: &View) -> Vec<String> {
    view.rows()
        .iter()
        .filter(|row| !row.id.starts_with(aish_supervisor::hub::SESSION_ID_PREFIX))
        .map(|row| row.id.clone())
        .collect()
}

/// Drop `depends_on` entries that name neither a step of this reply nor an
/// Agenda ticket, collecting one `step "b" → "ghost"` line per dropped edge.
///
/// Both wire spellings are filtered (`depends_on` and its `prereqs` /
/// `dependsOn` aliases) because the supervisor parser accepts either.
pub(crate) fn filter_unknown_deps(
    steps: &mut [serde_json::Value],
    agenda: &[String],
) -> Vec<String> {
    const EDGE_KEYS: [&str; 3] = ["depends_on", "prereqs", "dependsOn"];
    let mut legal: std::collections::HashSet<String> = agenda.iter().cloned().collect();
    for step in steps.iter() {
        if let Some(id) = step.get("id").and_then(|value| value.as_str()) {
            legal.insert(id.trim().to_string());
        }
    }
    let mut ignored = Vec::new();
    for step in steps.iter_mut() {
        let Some(fields) = step.as_object_mut() else {
            continue;
        };
        let label = fields
            .get("id")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        for key in EDGE_KEYS {
            let Some(list) = fields.get_mut(key).and_then(|value| value.as_array_mut()) else {
                continue;
            };
            list.retain(|dep| {
                // A non-string entry is a malformed reply, not an unknown id:
                // it is left in place so the plan parser refuses the turn by
                // name instead of this filter silently deleting it.
                let Some(target) = dep.as_str().map(str::trim) else {
                    return true;
                };
                let keep = legal.contains(target);
                if !keep {
                    ignored.push(format!("step \"{label}\" → \"{target}\""));
                }
                keep
            });
        }
    }
    ignored
}

/// The one reply parser; `agenda` decides how unknown edges are treated and
/// `timers` how unknown cancellations are.
///
/// `None` is the strict path (a review, or a caller with no board): an edge to
/// an id outside the reply is a refusal, and no timer may be cancelled. `Some`
/// is the planner path: the ids are legal targets, anything else is filtered
/// and reported.
pub(crate) fn parse_reply_core(
    raw: &str,
    extra_structure: bool,
    agenda: Option<&[String]>,
    timers: Option<&[ScheduledRow]>,
) -> Result<Reply, String> {
    let Some(body) = response_json_body(raw)? else {
        // No object at all: the reply is prose. It answers the turn as a
        // message and nothing else — the empty structure below is what makes
        // that a guarantee rather than a convention.
        //
        // Structure that arrived as part of a sentence is a different thing.
        // Reading it as prose would show a plan in CHAT that the board never
        // ran, and extracting it would be guessing structure out of arbitrary
        // text — so the reply is reported with the fix ("as the whole reply or
        // inside one ```json block") instead of being either executed or
        // silently displayed.
        if embeds_action(raw) {
            return Err(
                "supervisor response embeds a JSON action outside a json fence; return it as the whole reply or inside one ```json block, or send words only"
                    .into(),
            );
        }
        return Ok(Reply {
            message: reply_message(raw.trim(), extra_structure)?,
            steps: Vec::new(),
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: aish_supervisor::hub::SessionBatch::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        });
    };
    let parsed: ModelReply = serde_json::from_str(body).map_err(|err| {
        format!(
            "invalid supervisor object at line {}, column {}",
            err.line(),
            err.column()
        )
    })?;
    if parsed.steps.len() > MAX_STEPS {
        return Err(format!(
            "supervisor plan has too many steps (max {MAX_STEPS})"
        ));
    }
    let mut ignored_deps = Vec::new();
    let mut raw_steps = parsed.steps;
    let steps = if raw_steps.is_empty() {
        Vec::new()
    } else {
        // Only the planner path may repair edges: it has the board, so an id
        // outside the reply can be told apart from a hallucinated one. The
        // strict path (`agenda == None`) parses the reply untouched and refuses
        // the whole plan, which is what a review needs.
        let known: &[String] = match agenda {
            Some(agenda) => {
                ignored_deps = filter_unknown_deps(&mut raw_steps, agenda);
                agenda
            }
            None => &[],
        };
        let encoded = serde_json::to_string(&raw_steps).map_err(|error| error.to_string())?;
        aish_supervisor::parse_plan_with_known(&encoded, known)
            .map_err(|error| format!("supervisor plan rejected: {}", error.reason()))?
    };
    if steps.iter().any(|step| {
        step.id.chars().count() > 64
            || step.title.chars().count() > 200
            || step.prompt.trim().is_empty()
            || step.prompt.chars().count() > MAX_PROMPT
            || step.depends_on.len() > MAX_STEPS
            || step.acceptance.len() > 16
            || step
                .acceptance
                .iter()
                .any(|line| line.chars().count() > 500)
    }) {
        return Err("supervisor plan exceeds its safety limits".into());
    }
    if parsed.watches.len() > MAX_WATCH_PROPOSALS {
        return Err(format!(
            "too many monitor proposals (max {MAX_WATCH_PROPOSALS})"
        ));
    }
    for watch in &parsed.watches {
        // The kind enum is enforced by `WatchKind`'s serde implementation;
        // `validate` covers the spec, and the justification is checked here
        // because a card with no reason asks a person to approve a mystery.
        watch.validate()?;
    }
    let remember = aish_supervisor::memory::validated_drafts(parsed.remember)
        .map_err(|error| format!("invalid memory draft: {error}"))?;
    // Session operations are validated by shape and budget here; whether the
    // named session exists or may be resumed belongs to the supervisor command
    // the operation becomes, which is the only place with the live state. An
    // unusable batch comes back *refused* rather than as an error, so the plan
    // and the message of the same turn are not thrown away with it.
    let sessions = aish_supervisor::hub::parse_session_actions(&parsed.sessions);
    let mut refused = Vec::new();
    // A cancellation is filtered against the live schedule for the same reason
    // an edge is filtered against the Agenda: the model can only know an id it
    // was shown, and one it invented must be reported instead of failing the
    // plan or silently pretending the job is gone. Only the planner path has a
    // schedule to check, so the strict path fills nothing here.
    let unschedule = match timers {
        Some(timers) => filter_unschedule(parsed.unschedule, timers, &mut refused),
        None => Vec::new(),
    };
    // Monitor removal is planner-only, like timer cancellation. The active
    // watch list is validated at apply time through `remove_watch`, which has
    // the live state; the strict review path ignores the field entirely.
    let unwatch = match timers {
        Some(_) => filter_unwatch(parsed.unwatch),
        None => Vec::new(),
    };
    let structured = extra_structure
        || !steps.is_empty()
        || !sessions.is_empty()
        || !parsed.watches.is_empty()
        || (agenda.is_some() && !remember.is_empty())
        || parsed.schedule.is_some()
        || !unschedule.is_empty()
        || !unwatch.is_empty();
    let message = reply_message(parsed.message.trim(), structured)?;
    // A schedule is the one reply field that outlives the turn, so it is
    // validated against the person's own words rather than trusted: a model
    // that could turn any request into a repeating job would bill forever from
    // a single sentence. The intent check reads the *unclipped* message so a
    // long reply cannot lose the "every …" that justified the timer.
    //
    // A refusal drops the timer and keeps the turn. Both halves matter: the
    // guard's whole job is to *not* register the job, and reporting why is what
    // stops a reply that said "check the CI hourly" from being read as though
    // the timer exists. The message and plan beside it are unaffected, because
    // neither of them is the recurring job the guard just refused.
    let schedule = match parsed.schedule {
        Some(schedule) => match parse_schedule_request(&schedule, parsed.message.trim()) {
            Ok(request) => Some(request),
            Err(reason) => {
                refused.push(format!("▲ 未注册定时任务：{reason}"));
                None
            }
        },
        None => None,
    };
    Ok(Reply {
        message,
        steps,
        watches: parsed.watches,
        remember,
        sessions,
        schedule,
        unschedule,
        unwatch,
        refused,
        ignored_deps,
    })
}

/// Keep the timer ids this reply may cancel, reporting the rest.
///
/// Order and dedup are part of the promise: two ids that name the same timer
/// must produce one cancellation and one CHAT line, not two. A refused id is
/// reported once as well, so a model that repeats a hallucinated id does not
/// flood CHAT.
pub(crate) fn filter_unschedule(
    ids: Vec<String>,
    timers: &[ScheduledRow],
    refused: &mut Vec<String>,
) -> Vec<String> {
    let known: std::collections::HashSet<&str> =
        timers.iter().map(|timer| timer.id.as_str()).collect();
    let mut accepted = Vec::new();
    for id in dedup_trimmed_ids(ids, None, None) {
        if !known.contains(id.as_str()) {
            refused.push(format!(
                "· 没有 {id} 这个定时任务（现有 {} 个）",
                timers.len()
            ));
            continue;
        }
        accepted.push(id);
    }
    accepted
}

/// Trim, drop empties, dedupe in order, and apply optional per-id and count caps.
pub(crate) fn dedup_trimmed_ids(
    ids: Vec<String>,
    max_chars: Option<usize>,
    max_count: Option<usize>,
) -> Vec<String> {
    let mut accepted = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in ids {
        let id = raw.trim();
        if id.is_empty()
            || max_chars.is_some_and(|max| id.chars().count() > max)
            || !seen.insert(id.to_string())
        {
            continue;
        }
        accepted.push(id.to_string());
        if max_count.is_some_and(|max| accepted.len() >= max) {
            break;
        }
    }
    accepted
}

/// The CHAT line for a cancelled timer: its id, then the start of its task.
///
/// The id is what the panel's row and `/schedule unschedule` name, so it leads;
/// the task is what the person recognizes, so it follows. Forty characters is
/// one row's worth beside the id; the full text stays in the AUTO column and
/// its overlay.
pub fn unschedule_line(id: &str, task: &str) -> String {
    let task = task.trim();
    if task.is_empty() {
        return format!("◷ 已取消 {id}");
    }
    let head: String = task.chars().take(40).collect();
    if task.chars().count() > 40 {
        format!("◷ 已取消 {id} {head}…")
    } else {
        format!("◷ 已取消 {id} {task}")
    }
}

/// Sanitize monitor ids a planner turn asked to remove.
///
/// Empty entries are dropped and order-preserving dedup keeps one CHAT line
/// per monitor. The live set is checked at apply time through `remove_watch`,
/// which is the one place that knows which monitors exist.
pub(crate) fn filter_unwatch(ids: Vec<String>) -> Vec<String> {
    dedup_trimmed_ids(ids, Some(128), Some(32))
}

/// The CHAT line for a removed monitor: its id, then its display name.
pub fn unwatch_line(id: &str, name: &str) -> String {
    let name = name.trim();
    if name.is_empty() {
        return format!("◌ 已移除监控 {id}");
    }
    let head: String = name.chars().take(80).collect();
    if name.chars().count() > 80 {
        format!("◌ 已移除监控 {id}（{head}…）")
    } else {
        format!("◌ 已移除监控 {id}（{name}）")
    }
}

/// The reply line, or a refusal when the reply says nothing at all.
///
/// Two defects used to share one error here, and both discarded the whole
/// turn:
///
/// - **Too long** is a display problem, not a defect. The line is one CHAT
///   entry, so it is clipped at a character boundary and the turn's plan still
///   runs. Clipping prose is safe in a way clipping a worker prompt would not
///   be: nothing executes from `message`.
/// - **Empty** is only a defect when the reply carries nothing else. A model
///   that writes a plan, a session operation, a watch or a schedule and no
///   narration has said what it is doing through the structure; inventing a
///   sentence for it would put words in the supervisor's mouth, and refusing
///   the turn would throw away real work over missing prose. A question nobody
///   can answer is the one reply that must still carry words, so that case —
///   `structured == false` — stays an error.
pub(crate) fn reply_message(raw: &str, structured: bool) -> Result<String, String> {
    if raw.is_empty() {
        if !structured {
            return Err(
                "supervisor response carries nothing: no message, no plan and no session operation"
                    .into(),
            );
        }
        return Ok(String::new());
    }
    Ok(clip_chars(raw, MAX_MESSAGE))
}

/// Clip `text` to at most `max` characters, marking the cut.
///
/// Character-based on purpose: a Chinese reply is three bytes per character, so
/// a byte budget would clip it at a third of the length an English reply gets.
/// The marker is what keeps a clipped line from reading as a complete sentence.
pub(crate) fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let keep = max.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

/// The CHAT line for a session batch that was not run.
///
/// The wording lives here, not in `aish-supervisor`: that crate's errors are
/// English by contract, and this line is read by a person in the panel. What
/// both share is the fact — nothing in the batch ran — so the last clause is
/// not decoration, it is the point: a message that only described the list
/// would read as "done".
pub fn session_refusal_line(refusal: &aish_supervisor::hub::SessionRefusal) -> String {
    use aish_supervisor::hub::SessionRefusal;
    match refusal {
        SessionRefusal::TooMany { requested, limit } => format!(
            "▲ 会话操作过多（{requested} 个，单轮上限 {limit}），这一轮没有执行任何会话操作；请分批再发"
        ),
        SessionRefusal::Malformed(reason) => {
            format!("▲ 会话操作无法解析：{reason}；这一轮没有执行任何会话操作")
        }
    }
}
