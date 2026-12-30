use crate::state::{Focus, Panel};

use super::runtime::say;
use super::{AppHooks, Key};

/// CHAT's keys (§3).
pub(super) fn chat_key<H: AppHooks>(key: Key, panel: &mut Panel, hooks: &mut H) {
    // A selected proactive card owns its feedback keys inline. With no selected
    // proactive card the keys fall through to the existing pane behaviour
    // (typing in INPUT, or card deny for `n`).
    if let Some(kind) = inline_feedback_kind(key) {
        if let Some(signal) = panel
            .selected_card()
            .and_then(|card| card.proactive_signal.clone())
        {
            if panel.card_hidden {
                panel.card_pin = true;
                panel.free_scroll = false;
                say(panel, &crate::text::card_out_of_view());
                return;
            }
            let reply = hooks.proactive_feedback(&signal, kind);
            say(panel, &reply);
            return;
        }
    }
    match key {
        Key::Up | Key::Char('k') => panel.scroll_chat(1),
        Key::Down | Key::Char('j') => panel.scroll_chat(-1),
        Key::PageUp => panel.scroll_chat(10),
        Key::PageDown => panel.scroll_chat(-10),
        Key::End | Key::Char('G') => panel.follow_chat(),
        Key::PrevCard => panel.step_card(-1),
        Key::NextCard => panel.step_card(1),
        Key::Approve | Key::ApproveTicket | Key::Deny => {
            let Some(card) = panel.selected_card() else {
                say(panel, &crate::text::no_card_selected());
                return;
            };
            // `y`/`n` must never decide a card the person cannot see. The
            // selection can point at a card that a hand scroll pushed off
            // screen; approving it blind would answer a question that was never
            // read. Bring it into view instead and say so, so the second press
            // decides what is now on screen.
            if panel.card_hidden {
                panel.card_pin = true;
                panel.free_scroll = false;
                say(panel, &crate::text::card_out_of_view());
                return;
            }
            let id = card.id.clone();
            let approve = key != Key::Deny;
            let scope = if key == Key::ApproveTicket {
                aish_core::ApprovalScope::Ticket
            } else {
                aish_core::ApprovalScope::Once
            };
            let reply = hooks.decide_scoped(&id, approve, scope);
            // Adopt the decision locally before re-anchoring. `reanchor_cards`
            // reads `self.snapshot`, which still lists this card as pending
            // until the next slow tick, so without this the selection stayed on
            // it and a second `y`/`n` inside 500 ms answered the same card
            // twice. Marking it `Submitted` drops it out of `pending()`, so the
            // re-anchor hands the cursor to the next card that still needs an
            // answer — and the card can never be decided a second time, because
            // `selected_card` no longer returns it.
            panel.mark_submitted(&id);
            panel.reanchor();
            // A decision can select an older pending card while the shell
            // appends the result at the timeline's end. Keep that new result
            // visible instead of letting the old card's pin hide it.
            panel.follow_chat();
            say(panel, &reply);
        }
        Key::Submit => {
            let Some(card) = panel.selected_card() else {
                say(panel, &crate::text::no_card_selected());
                return;
            };
            let id = card.id.clone();
            match hooks.open_detail(&id) {
                Some(detail) => {
                    panel.detail = Some(detail);
                    panel.detail_scroll = 0;
                }
                // A silent Enter reads as a broken key: say why nothing opened.
                None => say(panel, &crate::text::no_detail(&id)),
            }
        }
        Key::Stop => say(panel, &crate::text::stop_only_side()),
        Key::Remove => say(panel, &crate::text::delete_only_side()),
        Key::Help => panel.help = true,
        Key::Char('p') => panel.open_proactive(),
        // A printable character pulls the keyboard back to INPUT and types
        // there, so typing never dead-ends in a scrollable pane. The action
        // keys above are matched first, which is what keeps `y`/`n`/`u`/`x`
        // out of the draft when they mean something here.
        Key::Char(ch) => {
            panel.focus = Focus::Input;
            panel.insert_char(ch);
        }
        _ => {}
    }
}

/// The inline proactive-feedback action a CHAT key means, if any.
fn inline_feedback_kind(key: Key) -> Option<crate::state::ProactiveFeedbackKind> {
    use crate::state::ProactiveFeedbackKind;
    match key {
        Key::Char('u') => Some(ProactiveFeedbackKind::Useful),
        Key::Char('N') => Some(ProactiveFeedbackKind::NotUseful),
        Key::Char('s') => Some(ProactiveFeedbackKind::NotNow),
        Key::Char('m') => Some(ProactiveFeedbackKind::MuteCategory),
        Key::Char('M') => Some(ProactiveFeedbackKind::UnmuteCategory),
        _ => None,
    }
}
