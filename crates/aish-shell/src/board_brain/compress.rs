use super::*;

/// One compression round: merge the summary so far with the turns that no
/// longer fit.
///
/// A plain completion, not a tool loop: a summary that could run something
/// would be a second, unapproved worker.
pub async fn compress(base: &LlmSession, previous: &str, turns: &str) -> Result<String, String> {
    let previous = bounded(previous, MAX_SUMMARY);
    let turns = bounded(turns, MAX_RECENT_TURNS);
    let prompt = format!(
        "Rolling summary so far (may be empty):\n{previous}\n\nTurns to fold in (oldest first):\n{turns}"
    );
    if prompt.len() > MAX_CONTEXT {
        return Err("supervisor compression input exceeds its safety limit".into());
    }
    let session = base.create_subsession();
    if !session.tool_specs().is_empty() {
        return Err("supervisor session unexpectedly has tools".into());
    }
    let raw = session
        .completion(&prompt, Some(COMPRESS_SYSTEM), false)
        .await
        .map_err(|error| error.to_string())?;
    checked_summary(&raw)
}

/// The context one planner round reads, assembled under every budget.
///
/// Split out so the assembly — request once, agenda, sessions, scheduled tasks
/// and monitors capped independently — is testable without a model.
#[cfg(test)]
pub(crate) fn planner_context(
    text: &str,
    recent: &str,
    view: &View,
    watches: &[WatchItem],
    sessions: &[aish_supervisor::hub::HubSession],
    timers: &[ScheduledRow],
    backends: &str,
    memory: &str,
) -> Result<String, String> {
    let text = bounded(text, MAX_INPUT);
    // `recent` is already bounded by its own section budgets; truncating it
    // again would cut the newest turns, which are the ones worth keeping.
    let recent = strip_current_request(recent, text);
    // The memory section sits between the dialogue and the agenda, and is
    // omitted whole when empty: a store with no entries must leave the prompt
    // byte-identical to one from a build without this section.
    let memory = memory_section(memory);
    let backends = backends_section(backends);
    // The schedule section is omitted whole when empty for the same reason: a
    // heading over nothing reads as a failed load, and a board with no timers
    // must leave the prompt byte-identical to one from before the section
    // existed.
    let schedule = schedule_section(timers);
    let context = format!(
        "Recent supervisor conversation (may be empty):\n{recent}\n{memory}Agenda and result summaries:\n{}\nSessions (id, lifecycle, result card):\n{}\n{schedule}Active monitors:\n{}\n{backends}\nUser request:\n{text}",
        agenda(view),
        session_list(sessions),
        monitor_list(watches),
    );
    if context.len() > MAX_CONTEXT {
        return Err("supervisor context exceeds its safety limit".into());
    }
    Ok(context)
}

/// The scheduled tasks the planner reads: id, period and the person's words.
///
/// The id leads because it is the only thing an `unschedule` may name; the
/// task follows verbatim because it is what the person recognizes. Empty when
/// there are no timers, so the section disappears rather than naming nothing.
pub(crate) fn schedule_section(timers: &[ScheduledRow]) -> String {
    if timers.is_empty() {
        return String::new();
    }
    let mut out = String::from("Scheduled tasks (id · every period · task):\n");
    for timer in timers {
        let line = format!("{} · every {} · {}\n", timer.id, timer.period, timer.task);
        if out.len() + line.len() > MAX_SCHEDULE {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// The dispatch-ladder section, always present.
///
/// The planner can only route a ticket to an external agent by naming it in
/// the step's prompt, and [`aish_supervisor::escalate::requested_agent`] only
/// honours a name it can match against a cue. Listing the ladder the shell
/// actually has — the local probe in local mode, the daemon's own chain in
/// daemon mode — is what stops the model from naming `omp` on a machine where
/// only `claude` is installed, and the empty case says so rather than printing
/// a blank list the model would read as "anything goes".
pub(crate) fn backends_section(backends: &str) -> String {
    let list = bounded(backends.trim(), MAX_BACKENDS);
    let body = if list.is_empty() {
        "(none — use the built-in worker)"
    } else {
        list
    };
    format!(
        "Coding agents available for dispatch (name them in step prompts to route work):\n{body}\n"
    )
}

/// The durable-memory section, or `""` when the store had nothing to say.
///
/// The block is built by [`aish_supervisor::memory::SupervisorMemory`], which
/// already applies its own byte budget and redaction; this adds the one line
/// naming the section and bounds the result again, because `MAX_CONTEXT` is a
/// hard error rather than a truncation. A char-boundary cut is the only safe
/// one: the facts are written in the person's own language.
pub(crate) fn memory_section(block: &str) -> String {
    let block = block.trim();
    if block.is_empty() {
        return String::new();
    }
    let block = bounded(block, aish_supervisor::memory::CONTEXT_BLOCK_BYTES);
    format!("\n{}\n{block}\n", aish_supervisor::memory::SECTION_HEADER)
}

/// Drop the current request from the tail of `recent` when the caller
/// recorded it before reading.
///
/// The planner prompt names the request once, in its own section; a second
/// copy in the dialogue history reads as two identical asks, which is how a
/// model ends up planning the same work twice.
#[cfg(test)]
pub(crate) fn strip_current_request<'a>(recent: &'a str, text: &str) -> &'a str {
    let mut tail = String::with_capacity(text.len() + 6);
    tail.push_str("you: ");
    tail.push_str(text);
    tail.push('\n');
    recent.strip_suffix(&tail).unwrap_or(recent)
}

/// A compression result, checked against the summary budget.
///
/// The summary is the only durable account of the turns it replaced, so an
/// empty or oversized one is refused here rather than installed: a summary
/// that cannot be read next round would take the folded turns with it.
pub fn checked_summary(raw: &str) -> Result<String, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("compression summary is empty".to_string());
    }
    if text.len() > MAX_SUMMARY {
        return Err("compression summary is too long".to_string());
    }
    Ok(text.to_string())
}

pub(crate) fn bounded(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(crate) fn agenda(view: &View) -> String {
    let mut out = String::new();
    for row in view.rows().iter().take(32) {
        let criteria = if row.acceptance.is_empty() {
            String::new()
        } else {
            format!(" [acceptance: {}]", row.acceptance.join("; "))
        };
        let line = format!(
            "{} [{}] {} — {}{}\n",
            bounded(&row.id, 64),
            row.stage.label(),
            bounded(&row.title, 160),
            bounded(&row.detail, 400),
            bounded(&criteria, 800)
        );
        if out.len() + line.len() > MAX_AGENDA {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// The session list the planner reads: id, lifecycle, and the card's own
/// one-line summary, so a resume/stop/delete action names a session that
/// exists instead of a hallucinated id.
pub(crate) fn session_list(sessions: &[aish_supervisor::hub::HubSession]) -> String {
    let mut out = String::new();
    for session in sessions.iter().take(MAX_SESSION_ROWS) {
        let line = format!(
            "{} [{}]{}\n",
            bounded(&session.id, 128),
            session.lifecycle.as_str(),
            if session.title.is_empty() {
                String::new()
            } else {
                format!(" {}", bounded(&session.title, 120))
            },
        );
        if out.len() + line.len() > MAX_SESSIONS {
            break;
        }
        out.push_str(&line);
    }
    out
}

pub(crate) fn monitor_list(watches: &[WatchItem]) -> String {
    let mut out = String::new();
    for watch in watches.iter().take(32) {
        let line = format!(
            "{} ({}) = {}\n",
            bounded(&watch.id, 80),
            bounded(&watch.name, 100),
            watch.display_value()
        );
        if out.len() + line.len() > MAX_WATCH {
            break;
        }
        out.push_str(&line);
    }
    out
}
