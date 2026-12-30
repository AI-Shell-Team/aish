use super::*;

pub(crate) fn local_datetime(now: u64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(now as i64, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S %:z").to_string())
        .unwrap_or_else(|| now.to_string())
}

pub(crate) fn quiet_hours_label(policy: &ProactivePolicy) -> String {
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
pub(crate) fn proactive_messages(
    state: &str,
    signal_text: &str,
    history: &[ChatMessage],
) -> Vec<ChatMessage> {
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
pub(crate) fn proactive_state(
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

pub(crate) fn append_bounded(out: &mut String, body: &str, max: usize) {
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

pub(crate) fn policy_section(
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

pub(crate) fn attention_section(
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

pub(crate) fn recent_decisions_section(
    log: &[ProactiveLogEntry],
    current_signal_id: &str,
) -> String {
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

pub(crate) fn feedback_section(context: &ProactiveHostContext) -> String {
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

pub(crate) fn agenda_section(view: &View) -> String {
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

pub(crate) fn monitor_section(watches: &[WatchItem]) -> String {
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

pub(crate) fn session_section(sessions: &[HubSession]) -> String {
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

pub(crate) fn signal_packet(signal: &ProactiveSignal) -> String {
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

pub(crate) fn bounded(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// Replace control whitespace so a rendered state field cannot forge a new
/// state line (for example a fake `- [focus] (person)` binding).
pub(crate) fn flatten_control(text: &str) -> String {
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

pub(crate) fn flat_bounded(text: &str, max_chars: usize) -> String {
    bounded(&flatten_control(text), max_chars)
}
