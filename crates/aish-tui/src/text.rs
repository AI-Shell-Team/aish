//! The console's own words: key hints, confirmations and refusal lines.
//!
//! Every user-visible string the panel prints without asking the shell goes
//! through here, so one locale file holds them all (`shell.board.*`) and a
//! missing translation falls back to en-US instead of showing a dotted key.
//!
//! Two rules:
//!
//! 1. **Keys, not sentences, at the call site.** A handler asks for
//!    [`confirm_delete`] and gets whatever the person's locale says; nothing in
//!    this crate hard-codes a sentence that a locale cannot change.
//! 2. **Data stays data.** An id, a count or an error reason is substituted
//!    into the template, never concatenated around it, because word order is
//!    part of the translation.

use std::collections::HashMap;

use crate::state::{ProactiveDecision, ProactiveFeedbackKind, ProactiveView};

/// One translated line, with `{name}` placeholders substituted.
fn line(key: &str, args: &[(&str, &str)]) -> String {
    if args.is_empty() {
        return aish_i18n::t(key);
    }
    let mut map = HashMap::with_capacity(args.len());
    for (name, value) in args {
        map.insert((*name).to_string(), (*value).to_string());
    }
    aish_i18n::t_with_args(key, &map)
}

/// Whether `x` is armed: `停止 s1？ x 确认   Esc 取消`.
pub fn confirm_stop(id: &str) -> String {
    line("shell.board.confirm_stop", &[("id", id)])
}

/// Whether `d` is armed. Says "for good", because that is the decision.
pub fn confirm_delete(id: &str) -> String {
    line("shell.board.confirm_delete", &[("id", id)])
}

/// The hint row for the focused pane.
///
/// Only this pane's own keys: the two chords that work from everywhere — the hub
/// and the exit — live in the fixed right-hand block of the hint row, because
/// `hint_chat` already fills the 100-column budget in the narrowest supported
/// terminal and appending to it would truncate a real key.
pub fn hint(focus: crate::state::Focus) -> String {
    use crate::state::Focus;
    let key = match focus {
        Focus::Input => "shell.board.hint_input",
        Focus::Chat => "shell.board.hint_chat",
        Focus::Side => "shell.board.hint_side",
    };
    aish_i18n::t(key)
}

/// The narrow-terminal hint row: the same keys, shortened to fit 80 columns.
pub fn hint_narrow(focus: crate::state::Focus) -> String {
    use crate::state::Focus;
    let key = match focus {
        Focus::Input => "shell.board.hint_input_narrow",
        Focus::Chat => "shell.board.hint_chat_narrow",
        Focus::Side => "shell.board.hint_side_narrow",
    };
    aish_i18n::t(key)
}

/// CHAT's standing "someone needs you" notice.
pub fn chat_pending() -> String {
    aish_i18n::t("shell.board.chat_pending")
}

/// The CHAT tail when the waiting card is a watch proposal.
pub fn chat_watch_pending() -> String {
    aish_i18n::t("shell.board.chat_watch_pending")
}

/// A card the person answered while the shell has not reported the verdict yet.
///
/// Deliberately not a verdict: the next snapshot replaces the card, and until
/// then the row may only say the decision is in flight.
pub fn card_submitted() -> String {
    aish_i18n::t("shell.board.card_submitted")
}

/// The `^S`/`Alt+A` chord that opens the Agent Hub, for the hint row.
///
/// The hub is reachable from every pane but appeared in no hint or help line, so
/// a person had to know it was there to find it.
pub fn hub_chord() -> String {
    aish_i18n::t("shell.board.hub_chord")
}

/// The proactive-panel chord and label for the fixed right-hand hint block.
pub fn proactive_chord() -> String {
    aish_i18n::t("shell.board.proactive_chord")
}

/// Friendly title/hints for an empty supervisor board.
pub fn empty_chat_title() -> String {
    aish_i18n::t("shell.board.empty_chat_title")
}

pub fn empty_chat_hint() -> String {
    aish_i18n::t("shell.board.empty_chat_hint")
}

pub fn empty_chat_proactive() -> String {
    aish_i18n::t("shell.board.empty_chat_proactive")
}

pub fn empty_chat_keys() -> String {
    aish_i18n::t("shell.board.empty_chat_keys")
}

pub fn empty_auto() -> String {
    aish_i18n::t("shell.board.empty_auto")
}

pub fn empty_agenda() -> String {
    aish_i18n::t("shell.board.empty_agenda")
}

pub fn empty_sessions() -> String {
    aish_i18n::t("shell.board.empty_sessions")
}

pub fn empty_watch() -> String {
    aish_i18n::t("shell.board.empty_watch")
}

/// CHAT's off-bottom navigation signal: how many rows newer than the window,
/// and the key that returns to the newest one.
///
/// The key is named per focus, because it is not the same key everywhere:
/// `End`/`G` in CHAT, but in INPUT the arrows scroll CHAT only while the draft
/// is empty and `End` moves the draft cursor instead. Naming the wrong key
/// would send a person to a key that does something else.
pub fn chat_newer(focus: crate::state::Focus, rows: u16) -> String {
    use crate::state::Focus;
    let key = match focus {
        Focus::Input => "shell.board.chat_newer_input",
        Focus::Chat => "shell.board.chat_newer_chat",
        Focus::Side => "shell.board.chat_newer_side",
    };
    line(key, &[("rows", &rows.to_string())])
}

/// The hub's `?` line: every key the roster and the inspector answer.
pub fn hub_help() -> String {
    aish_i18n::t("shell.board.hub_help")
}

/// The roster's empty state, and the "no row selected" refusal under it.
pub fn no_agent() -> String {
    aish_i18n::t("shell.board.no_agent")
}

/// A dialog message that could not be delivered to `id`.
///
/// Names the agent, because the person has to know which one did not take it —
/// the words are still in the composer, and the next thing they do is either
/// retry or fall back to a new ticket.
/// Where stop and delete are, when they are pressed on a screen that has neither.
pub fn session_actions_live_in_roster() -> String {
    line("shell.board.session_actions_live_in_roster", &[])
}

pub fn cannot_converse(id: &str) -> String {
    line("shell.board.cannot_converse", &[("id", id)])
}

/// A key pressed with no SIDE row selected.
pub fn no_side_row() -> String {
    aish_i18n::t("shell.board.not_in_side")
}

/// `d` on a row that is not a session.
pub fn delete_only_sessions() -> String {
    aish_i18n::t("shell.board.delete_only_sessions")
}

/// `d` on a scheduled task: the key that cancels a timer is `x`.
///
/// `d` deletes a session, which is permanent; a timer is cancelled and can be
/// registered again, so the two are different promises and the panel says which
/// one this row has.
pub fn delete_only_timer() -> String {
    aish_i18n::t("shell.board.delete_only_timer")
}

/// `x` on a row that is neither a session nor a timer.
pub fn stop_only_schedule_or_session() -> String {
    aish_i18n::t("shell.board.stop_only_schedule_or_session")
}

/// `x` on a row that is not a session at all.
pub fn stop_only_sessions() -> String {
    aish_i18n::t("shell.board.stop_only_sessions")
}

/// `x` on a SESSIONS row that is already idle.
pub fn idle_nothing_to_stop(id: &str) -> String {
    line("shell.board.idle_no_stop", &[("id", id)])
}

/// Arming `x` on a scheduled task.
pub fn confirm_unschedule(id: &str) -> String {
    line("shell.board.unschedule_confirm", &[("id", id)])
}

/// `y`/`n` pressed in SIDE, where no card can be answered.
pub fn approvals_live_in_chat() -> String {
    aish_i18n::t("shell.board.approve_in_chat")
}

/// `a` on a row that is not a session: answering needs a session row.
pub fn answer_only_sessions() -> String {
    aish_i18n::t("shell.board.answer_only_sessions")
}

/// The answer composer opened for `id`.
pub fn answering_prompt(id: &str) -> String {
    line("shell.board.answering_prompt", &[("id", id)])
}

/// `Esc` on the answer composer: the answer was dropped, the session still waits.
pub fn answer_abandoned(id: &str) -> String {
    line("shell.board.answer_abandoned", &[("id", id)])
}

/// `Tab` while an answer is being composed: the composer keeps the keyboard.
pub fn answer_owns_the_keyboard() -> String {
    aish_i18n::t("shell.board.answer_owns_the_keyboard")
}

/// Enter on the answer composer with nothing typed.
pub fn empty_answer(id: &str) -> String {
    line("shell.board.empty_answer", &[("id", id)])
}

/// `a` on a session that is not waiting on a question or review.
pub fn answer_needs_wait_row(id: &str) -> String {
    line("shell.board.answer_needs_wait_row", &[("id", id)])
}

/// `y`/`n`/`⏎` in CHAT with no pending card selected.
pub fn no_card_selected() -> String {
    aish_i18n::t("shell.board.no_card")
}

/// `y`/`n` on a card that was off screen: the selection was scrolled to it,
/// so the second press decides instead of appearing to do nothing.
pub fn card_out_of_view() -> String {
    aish_i18n::t("shell.board.card_out_of_view")
}

/// `x` outside SIDE.
pub fn stop_only_side() -> String {
    aish_i18n::t("shell.board.stop_only_side")
}

/// `d` outside SIDE.
pub fn delete_only_side() -> String {
    aish_i18n::t("shell.board.remove_only_side")
}

/// `⏎` on a row the shell has no overlay for.
pub fn no_detail(id: &str) -> String {
    line("shell.board.no_detail", &[("id", id)])
}

/// `⏎` on an AUTO schedule row: task, period, due-in and thread.
///
/// Built here rather than asked of the shell because the row already carries
/// every field: a timer is future work, and what a person needs is exactly the
/// text that got truncated to fit the column plus when it fires and where.
pub fn schedule_detail(row: &crate::state::ScheduleRow) -> crate::state::Detail {
    let due = if row.due_in == 0 {
        aish_i18n::t("shell.board.due_now")
    } else {
        row.countdown()
    };
    let session = if row.session.is_empty() {
        aish_i18n::t("shell.board.no_session")
    } else {
        row.session.clone()
    };
    crate::state::Detail::new(
        aish_i18n::t("shell.board.detail_schedule"),
        vec![
            (
                aish_i18n::t("shell.board.field_task"),
                row.task.clone(),
                false,
            ),
            (
                aish_i18n::t("shell.board.field_kind"),
                row.kind.label().to_string(),
                false,
            ),
            (
                aish_i18n::t("shell.board.field_period"),
                row.period.clone(),
                false,
            ),
            (aish_i18n::t("shell.board.field_due"), due, false),
            (aish_i18n::t("shell.board.field_thread"), session, false),
        ],
    )
}

/// The line `a` writes when the host could not report a criterion count.
pub fn accept_criteria_unknown(work: &str) -> String {
    line("shell.board.accept_criteria_unknown", &[("work", work)])
}

/// The line `a` writes before accepting `work`, naming the criterion count.
pub fn accept_criteria(work: &str, count: usize) -> String {
    line(
        "shell.board.accept_criteria",
        &[("work", work), ("count", &count.to_string())],
    )
}

/// Bound a user-visible detail without cutting a UTF-8 scalar.
fn bounded_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn proactive_map(raw: &str, key: &str) -> String {
    if raw.trim().is_empty() {
        return proactive_none();
    }
    let translated = aish_i18n::t(key);
    if translated == key {
        raw.to_string()
    } else {
        translated
    }
}

/// Panel and title-bar translation keys for a proactive mode.
fn proactive_mode_keys(mode: &str) -> Option<(&'static str, &'static str)> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "active" => Some((
            "shell.board.proactive_mode_active",
            "shell.board.header_proactive_active",
        )),
        "shadow" => Some((
            "shell.board.proactive_mode_shadow",
            "shell.board.header_proactive_shadow",
        )),
        "legacy" => Some((
            "shell.board.proactive_mode_legacy",
            "shell.board.header_proactive_legacy",
        )),
        _ => None,
    }
}

/// Friendly mode label shown in the proactive panel.
pub fn proactive_mode_label(mode: &str) -> String {
    match proactive_mode_keys(mode) {
        Some((panel_key, _)) => proactive_map(mode, panel_key),
        None => mode.to_string(),
    }
}

/// Friendly label for the title-bar proactive status.
pub fn proactive_header_label(mode: &str) -> String {
    match proactive_mode_keys(mode) {
        Some((_, header_key)) => aish_i18n::t(header_key),
        None => format!("proactive {mode}"),
    }
}

/// Friendly category label used by summaries, attention rows and decisions.
pub fn proactive_category_label(category: &str) -> String {
    let key = match category.trim().to_ascii_lowercase().as_str() {
        "watch" => "shell.board.proactive_category_watch",
        "explore" => "shell.board.proactive_category_explore",
        "review" => "shell.board.proactive_category_review",
        "timer" => "shell.board.proactive_category_timer",
        _ => return category.to_string(),
    };
    proactive_map(category, key)
}

fn proactive_outcome_label(outcome: &str) -> String {
    let text = outcome.trim();
    if text.starts_with("notice: ") {
        return aish_i18n::t("shell.board.proactive_outcome_notice");
    }
    if text.starts_with("card: ") {
        return aish_i18n::t("shell.board.proactive_outcome_card");
    }
    if text.starts_with("ticket: ") {
        return aish_i18n::t("shell.board.proactive_outcome_ticket");
    }
    if let Some(detail) = text.strip_prefix("applied: ") {
        let detail = bounded_chars(detail, 60);
        return line(
            "shell.board.proactive_outcome_applied",
            &[("detail", &detail)],
        );
    }
    if let Some(detail) = text.strip_prefix("refused: ") {
        let detail = match detail.trim() {
            "slow_judge_budget" => aish_i18n::t("shell.board.proactive_suppressed_hourly_cap"),
            "slow_judge_queue_full" => aish_i18n::t("shell.board.proactive_pending"),
            other => bounded_chars(other, 60),
        };
        return line(
            "shell.board.proactive_outcome_refused",
            &[("detail", &detail)],
        );
    }
    match text {
        "logged" => aish_i18n::t("shell.board.proactive_outcome_logged"),
        "queued" => aish_i18n::t("shell.board.proactive_outcome_queued"),
        "digest" => aish_i18n::t("shell.board.proactive_outcome_digest"),
        other => bounded_chars(other, 120),
    }
}

fn proactive_suppressed_label(reason: &str) -> String {
    let key = match reason.trim().to_ascii_lowercase().as_str() {
        "mode_legacy" => "shell.board.proactive_suppressed_mode_legacy",
        "category_disabled" => "shell.board.proactive_suppressed_category_disabled",
        "duplicate_signal" => "shell.board.proactive_suppressed_duplicate_signal",
        "cooldown" => "shell.board.proactive_suppressed_cooldown",
        "hourly_cap" => "shell.board.proactive_suppressed_hourly_cap",
        "daily_cap" => "shell.board.proactive_suppressed_daily_cap",
        "quiet_hours" => "shell.board.proactive_suppressed_quiet_hours",
        "max_open_cards" => "shell.board.proactive_suppressed_max_open_cards",
        "depth_cap" => "shell.board.proactive_suppressed_depth_cap",
        "no_evidence" => "shell.board.proactive_suppressed_no_evidence",
        "category_muted" => "shell.board.proactive_suppressed_category_muted",
        "snoozed" => "shell.board.proactive_suppressed_snoozed",
        "open_ticket" => "shell.board.proactive_suppressed_open_ticket",
        _ => return reason.to_string(),
    };
    proactive_map(reason, key)
}

/// Short explanation shown at the top of a roomy proactive panel.
pub fn proactive_intro() -> String {
    aish_i18n::t("shell.board.proactive_intro")
}

/// What signals will appear in the panel before any decision exists.
pub fn proactive_empty_hint() -> String {
    aish_i18n::t("shell.board.proactive_empty_hint")
}

/// The proactive panel's title.
pub fn proactive_title() -> String {
    aish_i18n::t("shell.board.proactive_title")
}

/// The mode field label.
pub fn proactive_mode() -> String {
    aish_i18n::t("shell.board.proactive_mode")
}

/// The enabled-categories field label.
pub fn proactive_enabled_categories() -> String {
    aish_i18n::t("shell.board.proactive_enabled_categories")
}

/// The muted-categories field label.
pub fn proactive_muted_categories() -> String {
    aish_i18n::t("shell.board.proactive_muted_categories")
}

/// The pending-work field label.
pub fn proactive_pending() -> String {
    aish_i18n::t("shell.board.proactive_pending")
}

/// The recent-decisions section heading.
pub fn proactive_recent() -> String {
    aish_i18n::t("shell.board.proactive_recent")
}

/// The placeholder used when a proactive list or field is empty.
pub fn proactive_none() -> String {
    aish_i18n::t("shell.board.proactive_none")
}

/// The empty recent-decisions row.
pub fn proactive_no_decisions() -> String {
    aish_i18n::t("shell.board.proactive_no_decisions")
}

/// The panel's key hint.
pub fn proactive_hint() -> String {
    aish_i18n::t("shell.board.proactive_hint")
}

/// A feedback key pressed with no proactive decision selected.
pub fn proactive_no_decision_selected() -> String {
    aish_i18n::t("shell.board.proactive_no_decision_selected")
}

/// A host without proactive feedback support.
pub fn proactive_unavailable() -> String {
    aish_i18n::t("shell.board.proactive_unavailable")
}

/// The label for one proactive feedback action.
pub fn proactive_feedback_label(kind: ProactiveFeedbackKind) -> String {
    let key = match kind {
        ProactiveFeedbackKind::Useful => "shell.board.proactive_feedback_useful",
        ProactiveFeedbackKind::NotUseful => "shell.board.proactive_feedback_not_useful",
        ProactiveFeedbackKind::NotNow => "shell.board.proactive_feedback_not_now",
        ProactiveFeedbackKind::MuteCategory => "shell.board.proactive_feedback_mute",
        ProactiveFeedbackKind::UnmuteCategory => "shell.board.proactive_feedback_unmute",
    };
    aish_i18n::t(key)
}

/// The pending-work summary line's value.
pub fn proactive_pending_value(view: &ProactiveView) -> String {
    line(
        "shell.board.proactive_pending_value",
        &[
            ("pending_slow", &view.pending_slow.to_string()),
            ("pending_digest", &view.pending_digest.to_string()),
            ("followups", &view.followups.to_string()),
        ],
    )
}

/// One recent proactive decision in user-facing terms. Technical signal ids,
/// verdict/depth pairs and raw outcome details stay out of the primary row.
pub fn proactive_decision_line(decision: &ProactiveDecision) -> String {
    let category = proactive_category_label(&decision.category);
    let mut outcome = proactive_outcome_label(&decision.outcome);
    if !decision.suppressed_by.is_empty() {
        let reason = proactive_suppressed_label(&decision.suppressed_by);
        outcome = format!("{outcome} · {reason}");
    }
    line(
        "shell.board.proactive_decision_line",
        &[
            ("category", &category),
            ("outcome", &outcome),
            ("created_at", &decision.created_at),
        ],
    )
}

/// Why one proactive decision was taken, when the host reported it.
///
/// Long provider errors are bounded here: a URL that wraps over three rows
/// crowds out the decision list without telling the person anything more. The
/// supervisor still emits a few fixed Chinese prefix/fallback strings in older
/// data; strip the prefix and replace a bare fallback with a locale key so a
/// non-Chinese board never displays a hard-coded Chinese sentence.
pub fn proactive_why(decision: &ProactiveDecision) -> String {
    let raw = decision.why.trim();
    let raw = [
        "提醒：",
        "沉默：",
        "等待：",
        "记录：",
        "建议：",
        "自动处理：",
    ]
    .iter()
    .find_map(|prefix| raw.strip_prefix(prefix))
    .unwrap_or(raw)
    .trim();
    let fallback = match decision.verdict.as_str() {
        "silent" => raw.is_empty() || raw == "未触发",
        "wait" => raw.is_empty() || raw == "等待后续评估",
        "act" => raw.is_empty() || raw == "已评估",
        _ => raw.is_empty(),
    };
    let why = if fallback {
        proactive_why_fallback(decision)
    } else {
        bounded_chars(raw, 180)
    };
    line("shell.board.proactive_why", &[("why", &why)])
}

/// Locale wording for a decision whose host rationale is absent or only a
/// fixed placeholder: the key is chosen from the verdict and, for an action,
/// the depth so the row still says how far the decision went.
fn proactive_why_fallback(decision: &ProactiveDecision) -> String {
    let key = match decision.verdict.as_str() {
        "silent" => "shell.board.proactive_why_silent",
        "wait" => "shell.board.proactive_why_wait",
        "act" => match decision.depth.as_str() {
            "observe" => "shell.board.proactive_why_act_observe",
            "notify" => "shell.board.proactive_why_act_notify",
            "ask" => "shell.board.proactive_why_act_ask",
            "act" => "shell.board.proactive_why_act_act",
            _ => "shell.board.proactive_why_unknown",
        },
        _ => "shell.board.proactive_why_unknown",
    };
    aish_i18n::t(key)
}

/// Confirmation line after proactive feedback was recorded.
pub fn proactive_feedback_ok(kind: ProactiveFeedbackKind) -> String {
    line(
        "shell.board.proactive_feedback_ok",
        &[("kind", &proactive_feedback_label(kind))],
    )
}

/// Refusal line when proactive feedback could not be recorded.
pub fn proactive_feedback_failed(error: &str) -> String {
    let error = bounded_chars(error, 120);
    line(
        "shell.board.proactive_feedback_failed",
        &[("error", &error)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every key this module asks for must exist in every embedded locale:
    /// a missing one renders as `shell.board.…` in the middle of the hint row,
    /// which is exactly the line a person is reading to learn the keys.
    #[test]
    fn every_board_key_resolves_in_every_locale() {
        let keys = [
            "shell.board.confirm_stop",
            "shell.board.confirm_delete",
            "shell.board.hint_input",
            "shell.board.hint_chat",
            "shell.board.hint_side",
            "shell.board.hint_input_narrow",
            "shell.board.hint_chat_narrow",
            "shell.board.hint_side_narrow",
            "shell.board.chat_pending",
            "shell.board.chat_newer_input",
            "shell.board.chat_newer_chat",
            "shell.board.chat_newer_side",
            "shell.board.card_out_of_view",
            "shell.board.hub_help",
            "shell.board.no_agent",
            "shell.board.not_in_side",
            "shell.board.delete_only_sessions",
            "shell.board.delete_only_timer",
            "shell.board.stop_only_sessions",
            "shell.board.stop_only_schedule_or_session",
            "shell.board.remove_only_side",
            "shell.board.approve_in_chat",
            "shell.board.no_card",
            "shell.board.stop_only_side",
            "shell.board.idle_no_stop",
            "shell.board.unschedule_confirm",
            "shell.board.no_detail",
            // Printed by the shell's `AppHooks` implementation, not here, but
            // the same catalogue: a missing one would put a dotted key in CHAT.
            "shell.board.action_stopped",
            "shell.board.action_revived",
            "shell.board.action_answered",
            "shell.board.action_accepted",
            "shell.board.answer_failed",
            "shell.board.accept_failed",
            "shell.board.stop_failed",
            "shell.board.revive_failed",
            "shell.board.deleted_ok",
            "shell.board.deleted_fail",
            // The hub's own strings.
            "shell.board.hub_hint_detail",
            "shell.board.hub_hint_roster_split",
            "shell.board.hub_hint_narrow_detail",
            "shell.board.hub_hint_narrow_roster",
            "shell.board.no_agent_selected",
            "shell.board.pick_agent",
            "shell.board.no_agents_yet",
            "shell.board.no_agents_match",
            "shell.board.sec_task",
            "shell.board.sec_current",
            "shell.board.sec_tools",
            "shell.board.sec_output",
            "shell.board.sec_actions",
            "shell.board.act_revive",
            "shell.board.act_stop",
            "shell.board.act_delete",
            "shell.board.help_title",
            "shell.board.help_tab",
            "shell.board.help_input",
            "shell.board.help_chat",
            "shell.board.help_side",
            "shell.board.help_overlay",
            "shell.board.help_any",
            "shell.board.help_key_tab",
            "shell.board.help_key_input",
            "shell.board.help_key_chat",
            "shell.board.help_key_side",
            "shell.board.help_key_overlay",
            "shell.board.help_key_any",
            "shell.board.exit_hint",
            "shell.board.cannot_delete",
            "shell.board.cannot_revive",
            "shell.board.cannot_answer",
            "shell.board.cannot_accept",
            "shell.board.answer_only_sessions",
            "shell.board.answering_prompt",
            "shell.board.empty_answer",
            "shell.board.answer_needs_wait_row",
            // The proactive panel's labels, placeholders and feedback lines.
            "shell.board.proactive_title",
            "shell.board.proactive_mode",
            "shell.board.proactive_enabled_categories",
            "shell.board.proactive_muted_categories",
            "shell.board.proactive_pending",
            "shell.board.proactive_pending_value",
            "shell.board.proactive_recent",
            "shell.board.proactive_no_decisions",
            "shell.board.proactive_no_decision_selected",
            "shell.board.proactive_decision_line",
            "shell.board.proactive_why",
            "shell.board.proactive_why_silent",
            "shell.board.proactive_why_wait",
            "shell.board.proactive_why_act_observe",
            "shell.board.proactive_why_act_notify",
            "shell.board.proactive_why_act_ask",
            "shell.board.proactive_why_act_act",
            "shell.board.proactive_why_unknown",
            "shell.board.card_keys_dangerous",
            "shell.board.card_keys_watch",
            "shell.board.card_keys_proactive",
            "shell.board.card_proactive_label",
            "shell.board.card_verdict_approved",
            "shell.board.card_verdict_denied",
            "shell.board.card_verdict_enabled",
            "shell.board.card_verdict_ignored",
            "shell.board.proactive_none",
            "shell.board.proactive_hint",
            "shell.board.proactive_feedback_useful",
            "shell.board.proactive_feedback_not_useful",
            "shell.board.proactive_feedback_not_now",
            "shell.board.proactive_feedback_mute",
            "shell.board.proactive_feedback_unmute",
            "shell.board.proactive_feedback_ok",
            "shell.board.proactive_feedback_failed",
            "shell.board.proactive_unavailable",
            "shell.board.proactive_help_key",
            "shell.board.proactive_help",
            "shell.board.proactive_chord",
            "shell.board.proactive_intro",
            "shell.board.proactive_empty_hint",
            "shell.board.proactive_mode_active",
            "shell.board.proactive_mode_shadow",
            "shell.board.proactive_mode_legacy",
            "shell.board.proactive_category_watch",
            "shell.board.proactive_category_explore",
            "shell.board.proactive_category_review",
            "shell.board.proactive_category_timer",
            "shell.board.proactive_outcome_logged",
            "shell.board.proactive_outcome_queued",
            "shell.board.proactive_outcome_digest",
            "shell.board.proactive_outcome_notice",
            "shell.board.proactive_outcome_card",
            "shell.board.proactive_outcome_ticket",
            "shell.board.proactive_outcome_applied",
            "shell.board.proactive_outcome_refused",
            "shell.board.proactive_suppressed_mode_legacy",
            "shell.board.proactive_suppressed_category_disabled",
            "shell.board.proactive_suppressed_duplicate_signal",
            "shell.board.proactive_suppressed_cooldown",
            "shell.board.proactive_suppressed_hourly_cap",
            "shell.board.proactive_suppressed_daily_cap",
            "shell.board.proactive_suppressed_quiet_hours",
            "shell.board.proactive_suppressed_max_open_cards",
            "shell.board.proactive_suppressed_depth_cap",
            "shell.board.proactive_suppressed_no_evidence",
            "shell.board.proactive_suppressed_category_muted",
            "shell.board.proactive_suppressed_snoozed",
            "shell.board.proactive_suppressed_open_ticket",
            "shell.board.header_proactive_active",
            "shell.board.header_proactive_shadow",
            "shell.board.header_proactive_legacy",
            "shell.board.empty_chat_title",
            "shell.board.empty_chat_hint",
            "shell.board.empty_chat_proactive",
            "shell.board.empty_chat_keys",
            "shell.board.empty_auto",
            "shell.board.empty_agenda",
            "shell.board.empty_sessions",
            "shell.board.empty_watch",
            "shell.slash.proactive",
        ];
        for locale in ["en-US", "zh-CN", "ja-JP", "de-DE", "es-ES", "fr-FR"] {
            aish_i18n::set_locale(locale);
            for key in keys {
                let text = aish_i18n::t(key);
                assert_ne!(text, key, "{locale} is missing {key}");
                assert!(!text.is_empty(), "{locale} has an empty {key}");
            }
        }
        aish_i18n::set_locale("en-US");
    }

    /// Every hint must fit the narrowest supported terminal.
    ///
    /// Full hints are drawn from 100 columns up; below that the compact hints
    /// are used, and they must fit the 80-column floor. The focus tag plus the
    /// exit hint take a fixed bite out of the row. A translation that overran
    /// its budget would be silently truncated mid-key — which reads as a key
    /// that does not exist — so the widths are asserted here rather than
    /// discovered on a narrow screen in German.
    #[test]
    fn every_hint_fits_the_narrowest_layout() {
        use crate::render::visible_width;
        const WIDE_MIN_WIDTH: u16 = 100;
        for locale in ["en-US", "zh-CN", "ja-JP", "de-DE", "es-ES", "fr-FR"] {
            aish_i18n::set_locale(locale);
            let exit = aish_i18n::t("shell.board.exit_hint");
            for (tag, wide_key, narrow_key) in [
                (
                    "[INPUT]",
                    "shell.board.hint_input",
                    "shell.board.hint_input_narrow",
                ),
                (
                    "[CHAT]",
                    "shell.board.hint_chat",
                    "shell.board.hint_chat_narrow",
                ),
                (
                    "[SIDE]",
                    "shell.board.hint_side",
                    "shell.board.hint_side_narrow",
                ),
            ] {
                let fixed = visible_width(&exit) + visible_width(tag) + 4 + 2;
                let wide_budget = WIDE_MIN_WIDTH.saturating_sub(fixed);
                let wide = aish_i18n::t(wide_key);
                assert!(
                    visible_width(&wide) <= wide_budget,
                    "{locale} {wide_key} is {} cells, budget {wide_budget}: {wide:?}",
                    visible_width(&wide)
                );
                let hub = visible_width(&hub_chord());
                let narrow_fixed = visible_width(&exit) + visible_width(tag) + hub + 8;
                let narrow_budget = crate::view::MIN_WIDTH.saturating_sub(narrow_fixed);
                let narrow = aish_i18n::t(narrow_key);
                assert!(
                    visible_width(&narrow) <= narrow_budget,
                    "{locale} {narrow_key} is {} cells, budget {narrow_budget}: {narrow:?}",
                    visible_width(&narrow)
                );
            }
        }
        aish_i18n::set_locale("en-US");
    }

    #[test]
    fn proactive_why_fallbacks_follow_the_locale() {
        aish_i18n::set_locale("en-US");
        let base = ProactiveDecision {
            signal_id: "sig-1".to_string(),
            category: "watch".to_string(),
            verdict: "act".to_string(),
            silent: false,
            depth: "notify".to_string(),
            outcome: "logged".to_string(),
            suppressed_by: String::new(),
            why: String::new(),
            created_at: "12-17 16:28".to_string(),
        };
        let is_han = |ch: char| matches!(ch as u32, 0x3400..=0x9fff | 0xf900..=0xfaff);
        let cases = [
            (
                "silent",
                "observe",
                "沉默：未触发",
                "shell.board.proactive_why_silent",
            ),
            (
                "silent",
                "observe",
                "沉默：",
                "shell.board.proactive_why_silent",
            ),
            (
                "wait",
                "observe",
                "等待后续评估",
                "shell.board.proactive_why_wait",
            ),
            (
                "wait",
                "observe",
                "等待：",
                "shell.board.proactive_why_wait",
            ),
            (
                "act",
                "observe",
                "记录：已评估",
                "shell.board.proactive_why_act_observe",
            ),
            (
                "act",
                "notify",
                "提醒：已评估",
                "shell.board.proactive_why_act_notify",
            ),
            (
                "act",
                "ask",
                "建议：已评估",
                "shell.board.proactive_why_act_ask",
            ),
            (
                "act",
                "act",
                "自动处理：已评估",
                "shell.board.proactive_why_act_act",
            ),
            ("act", "ask", "", "shell.board.proactive_why_act_ask"),
            (
                "unknown",
                "observe",
                "",
                "shell.board.proactive_why_unknown",
            ),
        ];
        for (verdict, depth, why, key) in cases {
            let decision = ProactiveDecision {
                verdict: verdict.to_string(),
                depth: depth.to_string(),
                why: why.to_string(),
                ..base.clone()
            };
            let rendered = proactive_why(&decision);
            let expected = line("shell.board.proactive_why", &[("why", &aish_i18n::t(key))]);
            assert_eq!(rendered, expected, "case {verdict}/{depth} {why:?}");
            assert!(
                !rendered.chars().any(is_han),
                "a non-Chinese locale must not inherit a Chinese fallback: {rendered:?}"
            );
        }
        let observe = proactive_why(&ProactiveDecision {
            verdict: "act".to_string(),
            depth: "observe".to_string(),
            why: "记录：已评估".to_string(),
            ..base.clone()
        });
        let notify = proactive_why(&ProactiveDecision {
            depth: "notify".to_string(),
            why: "提醒：已评估".to_string(),
            ..base
        });
        assert_ne!(observe, notify, "act depth must stay distinguishable");
        aish_i18n::set_locale("en-US");
    }

    #[test]
    fn proactive_labels_are_friendly_and_bound_long_errors() {
        aish_i18n::set_locale("zh-CN");
        let decision = ProactiveDecision {
            signal_id: "sig-1".to_string(),
            category: "watch".to_string(),
            verdict: "silent".to_string(),
            silent: true,
            depth: "observe".to_string(),
            outcome: "logged".to_string(),
            suppressed_by: "quiet_hours".to_string(),
            why: "z".repeat(300),
            created_at: "12-17 16:28".to_string(),
        };
        let row = proactive_decision_line(&decision);
        assert!(row.contains("监控项"), "{row}");
        assert!(row.contains("未打扰"), "{row}");
        assert!(row.contains("静默时段"), "{row}");
        assert!(
            !row.contains("sig-1") && !row.contains("保持沉默"),
            "technical ids and verdict/depth stay out of the primary row: {row}"
        );
        let why = proactive_why(&decision);
        assert!(
            why.chars().count() < 220,
            "long rationale must be bounded: {why}"
        );
        let mut long = decision.clone();
        long.outcome = "refused: LLM error: ".to_string() + &"x".repeat(300);
        long.suppressed_by.clear();
        let long_row = proactive_decision_line(&long);
        assert!(long_row.contains("本次未处理"), "{long_row}");
        assert!(
            long_row.chars().count() < 200,
            "long error must be bounded: {long_row}"
        );
        let mut clean = decision.clone();
        clean.suppressed_by.clear();
        assert!(!proactive_decision_line(&clean).contains("静默时段"));
    }

    /// The placeholders are the contract: a template that dropped `{id}` would
    /// ask "delete for good?" without saying which session.
    #[test]
    fn the_templates_substitute_their_arguments() {
        aish_i18n::set_locale("en-US");
        let ask = confirm_delete("s3");
        assert!(ask.contains("s3"), "{ask:?}");
        assert!(!ask.contains('{'), "unsubstituted placeholder: {ask:?}");
        let stop = confirm_stop("s3");
        assert!(stop.contains("s3") && stop.contains('x'), "{stop:?}");
        // The armed line and the refusal line carry their data through the
        // template rather than around it, so word order stays the locale's.
        assert!(
            crate::hub::delete_question("s3").contains("s3"),
            "the delete question names the session"
        );
        let idle = idle_nothing_to_stop("s3");
        assert!(idle.contains("s3"), "{idle:?}");
        assert!(!idle.contains('{'), "unsubstituted placeholder: {idle:?}");
        // The confirmation names the key that completes it, in every locale.
        for locale in ["en-US", "zh-CN", "ja-JP", "de-DE", "es-ES", "fr-FR"] {
            aish_i18n::set_locale(locale);
            assert!(
                confirm_delete("s3").contains('d'),
                "{locale} must name the confirming key"
            );
        }
        aish_i18n::set_locale("en-US");
    }
}
