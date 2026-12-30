use super::*;

/// Name of the control-plane tool the reviewer calls.
pub(crate) const REVIEW_TOOL: &str = "review_reply";

/// The review control-plane tool: one verdict object, the same fields the JSON
/// fallback accepts. `sessions` is deliberately absent — an autonomous review
/// manages no sessions, and the schema is the first place to say so.
pub(crate) fn review_tool() -> ToolSpec {
    let step = serde_json::json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "description": "Stable short id, unique in this reply."},
            "title": {"type": "string", "description": "One line shown on the board."},
            "prompt": {"type": "string", "description": "Self-contained worker instructions."},
            "depends_on": {"type": "array", "items": {"type": "string"}, "description": "Step ids in this same reply."},
            "priority": {"type": "integer", "minimum": 0, "maximum": 255},
            "acceptance": {"type": "array", "items": {"type": "string"}, "description": "Verifiable outcomes; each must be evidenced by the result card or a saved artifact."}
        },
        "required": ["id", "title", "prompt"]
    });
    let parameters = serde_json::json!({
        "type": "object",
        "properties": {
            "message": {"type": "string", "description": "One or two sentences of verdict; may be empty when accepting."},
            "accept": {"type": "boolean", "description": "True only when the report evidences the goal and every criterion."},
            "acceptance": {
                "type": "array",
                "maxItems": MAX_CRITERIA,
                "items": {
                    "type": "object",
                    "properties": {
                        "criterion": {"type": "string", "description": "The ticket's criterion, quoted verbatim."},
                        "met": {"type": "boolean"},
                        "evidence": {"type": "string", "description": "Concrete report evidence for this criterion."}
                    },
                    "required": ["criterion", "met"]
                }
            },
            "steps": {"type": "array", "maxItems": MAX_STEPS, "items": step}
        },
        "required": ["accept"]
    });
    ToolSpec {
        r#type: "function".into(),
        function: FunctionSpec {
            name: REVIEW_TOOL.into(),
            description: "Submit the single review verdict for this round. Call it once per review; do not also write the decision as prose.".into(),
            parameters,
        },
    }
}

/// Run one review round.
///
/// `history` is [`crate::board_brain::Conversation::history_messages`] taken
/// before the round's own line is recorded, so each turn keeps its speaker and
/// a compressed summary arrives as a versioned system message. The worker's
/// execution is not part of that history: the only material about the ticket is
/// `event.card`, and the only material about other work is the bounded result
/// card each [`aish_supervisor::hub::HubSession`] carries.
pub async fn review(
    base: &LlmSession,
    event: &ReviewEvent,
    history: &[ChatMessage],
    view: &View,
    watches: &[WatchItem],
    sessions: &[aish_supervisor::hub::HubSession],
    memory: &str,
) -> Result<ReviewReply, String> {
    let session = base.create_subsession();
    // A reviewer with tools would be a second worker nobody approved. The only
    // spec this round passes is the per-call control-plane verdict tool.
    if !session.tool_specs().is_empty() {
        return Err("review session unexpectedly has tools".into());
    }
    let messages = review_messages(event, history, view, watches, sessions, memory);
    let tool = review_tool();
    crate::board_brain::run_control_plane_tool(
        &session,
        messages,
        &tool,
        REVIEW_TOOL,
        "review",
        "verdict",
        None,
        parse_review,
    )
    .await
}

/// The conversation one review round sends.
///
/// Role separation is the point: the system prompt, then the dialogue exactly
/// as [`crate::board_brain::Conversation::history_messages`] produced it (its
/// rolling summary is a versioned system message, its turns are `user`/
/// `assistant`), then one final user turn whose two text blocks keep the
/// volatile `<state>` snapshot and the immutable `<review>` packet apart.
pub(crate) fn review_messages(
    event: &ReviewEvent,
    history: &[ChatMessage],
    view: &View,
    watches: &[WatchItem],
    sessions: &[aish_supervisor::hub::HubSession],
    memory: &str,
) -> Vec<ChatMessage> {
    let mut messages = Vec::with_capacity(history.len() + 2);
    messages.push(ChatMessage::system(REVIEW_SYSTEM));
    messages.extend_from_slice(history);
    let state = review_state(view, watches, sessions, memory);
    messages.push(ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::Blocks(vec![
            ContentBlock::Text {
                text: format!("<state>\n{state}\n</state>"),
            },
            ContentBlock::Text {
                text: format!("<review>\n{}\n</review>", review_packet(event)),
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

/// The per-turn live state: durable memory, the Agenda, the sessions and the
/// monitors, each under its own budget.
///
/// Degradation is deliberate and ordered: monitors are read-only context, then
/// the session list (which a review can only manage through the conversational
/// path anyway), then the Agenda rows lose their detail. Memory and the review
/// packet are never dropped — the packet is the question being answered.
pub(crate) fn review_state(
    view: &View,
    watches: &[WatchItem],
    sessions: &[aish_supervisor::hub::HubSession],
    memory: &str,
) -> String {
    let memory_body = crate::board_brain::memory_section(memory);
    let agenda_body = format!("Agenda and result summaries:\n{}", agenda(view));
    let sessions_body = format!(
        "Sessions (id, lifecycle, result card):\n{}",
        session_list(sessions)
    );
    let monitors_body = format!("Active monitors:\n{}", monitor_list(watches));
    degrade_review_state(view, memory_body, agenda_body, sessions_body, monitors_body)
}

/// Assemble the state blocks, dropping the least decision-relevant section
/// first until the whole block fits [`MAX_STATE`].
pub(crate) fn degrade_review_state(
    view: &View,
    memory_body: String,
    mut agenda_body: String,
    mut sessions_body: String,
    mut monitors_body: String,
) -> String {
    let mut total =
        memory_body.len() + agenda_body.len() + sessions_body.len() + monitors_body.len();

    if total > MAX_STATE {
        tracing::warn!(
            section = "monitors",
            dropped_bytes = monitors_body.len(),
            "review state section dropped to fit the prompt budget"
        );
        total = total.saturating_sub(monitors_body.len());
        monitors_body.clear();
    }
    if total > MAX_STATE {
        tracing::warn!(
            section = "sessions",
            dropped_bytes = sessions_body.len(),
            "review state section dropped to fit the prompt budget"
        );
        total = total.saturating_sub(sessions_body.len());
        sessions_body.clear();
    }
    if total > MAX_STATE {
        let brief = agenda_brief(view);
        if brief.len() < agenda_body.len() {
            tracing::warn!(
                section = "agenda detail",
                dropped_bytes = agenda_body.len() - brief.len(),
                "review state section dropped to fit the prompt budget"
            );
            agenda_body = brief;
        }
    }

    let mut out = String::new();
    for body in [&memory_body, &agenda_body, &sessions_body, &monitors_body] {
        if body.trim().is_empty() {
            continue;
        }
        out.push_str(body);
        if !body.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// The Agenda without result details, used only after the state overflows.
pub(crate) fn agenda_brief(view: &View) -> String {
    let mut out = String::from("Agenda and result summaries:\n");
    for row in view.rows().iter().take(32) {
        let line = format!(
            "{} [{}] {}\n",
            bounded(&row.id, 64),
            row.stage.label(),
            bounded(&row.title, 160),
        );
        if out.len() + line.len() > MAX_AGENDA {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// The review packet: the ticket's goal, its numbered criteria, the round and
/// the bounded result card. This is the one section never degraded.
pub(crate) fn review_packet(event: &ReviewEvent) -> String {
    let acceptance = event
        .acceptance
        .iter()
        .enumerate()
        .map(|(index, item)| format!("{}. {}", index + 1, bounded(item, 500)))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Autonomous review of {kind} work (nobody is typing).\n\
         Ticket: {ticket} — {title}\n\
         Goal it was given: {goal}\n\
         Acceptance criteria (each must be supported by the report):\n{acceptance}\n\
         Kind: {kind_label}\n\
         Review round: {round}/{max_rounds} for this ticket{last_round}\n\
         Bounded worker final report (not tool output):\n{card}\n\
         Decide whether the goal and every criterion are evidenced. If any criterion lacks concrete report evidence, reject and state which evidence is absent.{budget}",
        kind = event.kind.as_str(),
        kind_label = event.kind.label(),
        ticket = bounded(&event.ticket, 64),
        title = bounded(&event.title, MAX_TITLE),
        goal = bounded(&event.goal, MAX_CARD),
        // The round is the caller's own cap, included so the reviewer can read
        // how much patience is left instead of inferring it. The last round is
        // named explicitly: a handback there would leave the card on the board
        // with no round left to judge its next report.
        round = event.round.max(1),
        max_rounds = event.max_rounds.max(1),
        last_round = if event.is_last_round() {
            " — this is the LAST round for this ticket"
        } else {
            ""
        },
        card = bounded(&event.card, MAX_CARD),
        // A budget-exhausted card is not a failed result: the worker stopped
        // because it had no turns left, so the round is told to judge the
        // partial evidence and narrow the handback instead of demanding a
        // rerun. Appended only for that shape, so an ordinary review is
        // byte-identical to a build without this clause.
        budget = if event.card_is_budget_notice() {
            format!("\n{BUDGET_DEFERRAL}")
        } else {
            String::new()
        },
    )
}

/// The agenda section: open rows plus the finished ones, oldest first.
pub(crate) fn agenda(view: &View) -> String {
    let mut out = String::new();
    for row in view.rows().iter().take(32) {
        let line = format!(
            "{} [{}] {} — {}\n",
            bounded(&row.id, 64),
            row.stage.label(),
            bounded(&row.title, 160),
            bounded(&row.detail, 300)
        );
        if out.len() + line.len() > MAX_AGENDA {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// The monitor section: name and current reading, nothing else.
pub(crate) fn monitor_list(watches: &[WatchItem]) -> String {
    let mut out = String::new();
    for watch in watches.iter().take(32) {
        let line = format!(
            "{} = {}{}\n",
            bounded(&watch.name, 100),
            watch.display_value(),
            if watch.is_bad() { " (over limit)" } else { "" }
        );
        if out.len() + line.len() > MAX_WATCH {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// The session section: id, lifecycle and the card's own one-line summary.
///
/// A review that wants to resume or stop work has to name a session that
/// exists, and the card is the only account of what each one produced. The
/// row's live half (tools, context) is deliberately absent: it is execution,
/// not a result.
pub(crate) fn session_list(sessions: &[aish_supervisor::hub::HubSession]) -> String {
    let mut out = String::new();
    for session in sessions.iter().take(MAX_SESSION_ROWS) {
        let summary = session.summary_line();
        let line = format!(
            "{} [{}]{}{}\n",
            bounded(&session.id, 128),
            session.lifecycle.as_str(),
            if session.title.is_empty() {
                String::new()
            } else {
                format!(" {}", bounded(&session.title, 120))
            },
            if summary.is_empty() {
                String::new()
            } else {
                format!(" — {summary}")
            },
        );
        if out.len() + line.len() > MAX_SESSIONS {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// How much of a review's own words reach the verdict line.
///
/// The verdict is a CHAT line, and a line that wraps five times pushes the rest
/// of the round off screen. The card holds the evidence; this keeps only the
/// conclusion's first sentence or so.
/// How much of a ticket's title a CHAT line repeats.
///
/// The title is the person's own request, often a whole sentence. A line that
/// repeats all of it leaves no room for the result it is reporting.
pub(crate) const MAX_TITLE_IN_LINE: usize = 60;

pub(crate) const MAX_VERDICT_MESSAGE: usize = 200;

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

/// [`bounded`] with an ellipsis, for text a person reads.
///
/// A hard cut reads as corruption rather than as a choice: a live board showed
/// `…创建一个 Python 脚本 sta` where the ticket said `stats.py`, and the missing
/// letters looked like a rendering fault. `bounded` stays for fields whose
/// length nobody sees (a card body fed to a model); anything painted in CHAT or
/// on the board uses this one.
pub(crate) fn bounded_display(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}
