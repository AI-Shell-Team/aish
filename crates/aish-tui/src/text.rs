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
    /// The layout draws one row with 100 columns at its floor (§2), and the
    /// focus tag plus the exit hint take a fixed bite out of it. A translation
    /// that overran that budget would be silently truncated mid-key — which
    /// reads as a key that does not exist — so the widths are asserted here
    /// rather than discovered on a narrow screen in German.
    #[test]
    fn every_hint_fits_the_narrowest_layout() {
        use crate::render::visible_width;
        for locale in ["en-US", "zh-CN", "ja-JP", "de-DE", "es-ES", "fr-FR"] {
            aish_i18n::set_locale(locale);
            let exit = aish_i18n::t("shell.board.exit_hint");
            for (tag, key) in [
                ("[INPUT]", "shell.board.hint_input"),
                ("[CHAT]", "shell.board.hint_chat"),
                ("[SIDE]", "shell.board.hint_side"),
            ] {
                let budget =
                    crate::view::MIN_WIDTH - visible_width(&exit) - visible_width(tag) - 4 - 2;
                let text = aish_i18n::t(key);
                assert!(
                    visible_width(&text) <= budget,
                    "{locale} {key} is {} cells, budget {budget}: {text:?}",
                    visible_width(&text)
                );
            }
        }
        aish_i18n::set_locale("en-US");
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
