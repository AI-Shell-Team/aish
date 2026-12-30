use crate::state::{Focus, Panel};

use super::chat_key::chat_key;
use super::hub_keys::{hub_key, sync_hub_output};
use super::input_key::input_key;
use super::proactive_key::proactive_key;
use super::runtime::{refresh, say};
use super::side_key::side_key;
use super::{AppHooks, Key};

/// Apply one key. Returns the outcome the loop acts on.
pub(super) fn apply_key<H: AppHooks>(
    key: Key,
    panel: &mut Panel,
    hooks: &mut H,
    width: u16,
    height: u16,
) -> Outcome {
    if key == Key::Close {
        return Outcome::Close;
    }

    // The hub owns the whole keyboard while it is open: it is a screen, not a
    // pane, so nothing behind it may act on a key.
    if panel.hub.is_some() {
        hub_key(key, panel, hooks, width, height);
        return Outcome::Continue;
    }

    // The hub's open key works from any pane: it is a screen over the console,
    // not a fourth focus, so a person never has to walk to a particular pane
    // first.
    if key == Key::OpenHub {
        let mut hub = crate::hub::Hub::open(&panel.snapshot, panel.side_sel.as_deref());
        // A hub that opens with no transcript shows `Output —` in the column
        // the split view exists to fill, and nothing in `hub_key` runs for
        // this key to correct it.
        sync_hub_output(&mut hub, &panel.snapshot, hooks);
        panel.hub = Some(hub);
        return Outcome::Continue;
    }

    // The proactive panel owns the keyboard while it is open: its keys must
    // never decide a card or move the focus behind it.
    if panel.proactive_panel.is_some() {
        proactive_key(key, panel, hooks);
        refresh(panel, width, height);
        return Outcome::Continue;
    }

    // Ctrl+P opens the proactive panel from any pane, closing any smaller
    // overlay first rather than stacking two overlays.
    if key == Key::OpenProactive {
        panel.open_proactive();
        return Outcome::Continue;
    }

    // An overlay owns the keyboard until it closes (§3): every other key is
    // swallowed, so a stray `y` can never decide a card behind it.
    if panel.overlay_open() {
        match key {
            Key::Cancel | Key::Submit | Key::Help | Key::Char('q') => panel.close_overlays(),
            // Long content scrolls: a full command with its rationale does not
            // fit 60% of any screen, and a detail that cannot be read to the end
            // is a detail that hides the thing the user pressed Enter for.
            Key::Up | Key::Char('k') => {
                panel.detail_scroll = panel.detail_scroll.saturating_sub(1);
            }
            Key::Down | Key::Char('j') => {
                panel.detail_scroll = panel.detail_scroll.saturating_add(1);
            }
            Key::PageUp => {
                panel.detail_scroll = panel.detail_scroll.saturating_sub(10);
            }
            Key::PageDown => {
                panel.detail_scroll = panel.detail_scroll.saturating_add(10);
            }
            _ => {}
        }
        return Outcome::Continue;
    }

    match key {
        Key::Next | Key::Previous => {
            // An open answer composer owns the keyboard: `Tab` used to walk the
            // focus away mid-answer, leaving the half-typed words in a buffer
            // the INPUT pane then owned — where an `Esc` cleared them and a
            // later Enter in SIDE sent whatever had been typed since as the
            // answer. The composer now has its own buffer, and `Tab` says so
            // instead of silently moving the focus.
            if panel.answering.is_some() {
                say(panel, &crate::text::answer_owns_the_keyboard());
                return Outcome::Continue;
            }
            let focus = if key == Key::Next {
                panel.focus.next()
            } else {
                panel.focus.previous()
            };
            enter_focus(panel, focus, width, height);
            return Outcome::Continue;
        }
        Key::Cancel => {
            if panel.confirm_stop.take().is_some() {
                return Outcome::Continue;
            }
            if panel.confirm_unschedule.take().is_some() {
                return Outcome::Continue;
            }
            if panel.confirm_delete.take().is_some() {
                return Outcome::Continue;
            }
            // An open answer composer is dismissed by Esc before the focus rule
            // runs: Esc must mean "abandon this answer", never "move the
            // keyboard" while a question's reply is half-typed. `close_answer`
            // drops the answer words and restores the parked conversation
            // draft, so abandoning an answer never costs a half-typed message.
            if panel.answering.is_some() {
                let id = panel.answering.clone().unwrap_or_default();
                panel.close_answer();
                say(panel, &crate::text::answer_abandoned(&id));
                return Outcome::Continue;
            }
            panel.focus = Focus::Input;
            return Outcome::Continue;
        }
        _ => {}
    }

    match panel.focus {
        Focus::Input => input_key(key, panel, hooks),
        Focus::Chat => chat_key(key, panel, hooks),
        Focus::Side => side_key(key, panel, hooks),
    }
    // One refresh for every key: a key can move the selection, append a line or
    // change what the hook returned, and the geometry keys read (SIDE rows, the
    // CHAT scroll bound) must describe the frame the *next* key acts on.
    refresh(panel, width, height);
    Outcome::Continue
}

/// Move focus, applying the per-pane entry rules (§3): CHAT lands on the oldest
/// pending card, and any focus change disarms a pending stop.
fn enter_focus(panel: &mut Panel, focus: Focus, width: u16, height: u16) {
    panel.confirm_stop = None;
    panel.confirm_unschedule = None;
    panel.confirm_delete = None;
    match focus {
        Focus::Chat => {
            panel.focus_chat();
            // The selection may have moved to a card above the fold; refresh so
            // the scroll bound matches the frame the next key will act on.
            refresh(panel, width, height);
        }
        other => {
            panel.focus = other;
            refresh(panel, width, height);
        }
    }
}

/// What one key means for the loop.
pub(super) enum Outcome {
    /// Keep going.
    Continue,
    /// Leave the panel.
    Close,
}
