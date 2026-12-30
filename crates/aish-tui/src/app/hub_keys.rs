use crate::state::{Panel, SessionState, Snapshot};

use super::input_key::typed_char;
use super::runtime::say;
use super::{AppHooks, Key};

/// The largest meaningful inspector scroll for the selected agent.
///
/// A free function rather than a closure: the key handler mutates the hub's
/// scroll in the same arm that reads this bound, and a closure would hold the
/// hub borrowed across the write.
pub(super) fn hub_scroll_max(
    hub: &crate::hub::Hub,
    snapshot: &Snapshot,
    text_width: u16,
    body_rows: u16,
) -> u16 {
    let showing_selected = hub.output_id.as_deref() == hub.selected.as_deref();
    let output: &[String] = if showing_selected { &hub.output } else { &[] };
    let blocks: &[aish_core::OutputBlock] = if showing_selected { &hub.blocks } else { &[] };
    // The dialog drops the metadata sections, so its row count differs from
    // the inspector's even at the same width: measuring the bound with the
    // inspector's rows would let `PgDn` bank rows the painter never draws.
    let rows = if hub.screen == crate::hub::HubScreen::Dialog {
        crate::hub::dialog(
            hub.selected(snapshot),
            blocks,
            output,
            text_width,
            &hub.expanded,
        )
    } else {
        crate::hub::inspector(
            hub.selected(snapshot),
            blocks,
            output,
            text_width,
            &hub.expanded,
            hub.result.as_ref(),
        )
    };
    crate::hub::max_scroll(&rows, text_width, body_rows)
}

/// Whether the open inspector is watching an agent that is running right now.
///
/// Only a running agent produces new transcript, and only an open inspector
/// with a resolved id reads one; every other frame can wait for the slow tick.
pub(super) fn hub_live(panel: &Panel) -> bool {
    let Some(hub) = panel.hub.as_ref() else {
        return false;
    };
    if hub.output_id.is_none() {
        return false;
    }
    // `Listening` as well as `Running`: an ACP worker (omp, opencode) stays
    // resident between turns, and its transcript keeps growing while the person
    // reads it — a follow-up prompt's tool calls arrive with no state change to
    // announce them. Gating the fast tick on `Running` alone left an omp dialog
    // frozen at whatever the last snapshot happened to carry.
    hub.selected(&panel.snapshot)
        .is_some_and(|row| matches!(row.state, SessionState::Running | SessionState::Listening))
}

/// Re-read the selected agent's live transcript on the fast tick.
///
/// The inspector shows a worker's output, which is not part of the snapshot: it
/// is a pair of rings the shell keeps appending to (structured blocks when the
/// worker has them, plain lines otherwise). The read is a mutex + slice copy,
/// so it cannot stall the frame loop. Returns whether anything changed.
pub(super) fn refresh_hub_output<H: AppHooks>(panel: &mut Panel, hooks: &H) -> bool {
    let Some(hub) = panel.hub.as_mut() else {
        return false;
    };
    let Some(id) = hub.output_id.clone() else {
        return false;
    };
    let blocks = hooks.output_blocks(&id);
    let tail = hooks.output_tail(&id);
    let result = hooks.output_result(&id);
    let changed = blocks != hub.blocks || tail != hub.output || result != hub.result;
    if changed {
        hub.blocks = blocks;
        hub.output = tail;
        hub.result = result;
    }
    changed
}

/// Move a following dialog to its newest row.
///
/// Called after the transcript grows: the reply arrives at the bottom, and a
/// dialog that stays where it was shows the person the top of a conversation
/// while the answer they are waiting for is painted below the frame. The bound
/// depends on the terminal, so it is computed here rather than stored: a resize
/// changes it.
pub(super) fn follow_hub_tail(panel: &mut Panel, width: u16, height: u16) {
    let Some(hub) = panel.hub.as_mut() else {
        return;
    };
    if !hub.following || hub.screen != crate::hub::HubScreen::Dialog {
        return;
    }
    let snapshot = panel.snapshot.clone();
    let text_width = crate::hub::dialog_text_width(width);
    // The same body height `hub_key` measures its scroll bound against.
    let body_rows = height.saturating_sub(3);
    hub.scroll = hub_scroll_max(hub, &snapshot, text_width, body_rows);
}

/// The hub's keys. Every key the hub does not name is swallowed: the screen
/// behind it must never act on a keystroke meant for the roster.
///
/// `Esc` walks back one screen at a time — filter, then detail, then the
/// console — so the selection (the hub's id anchor) survives every step.
pub(super) fn hub_key<H: AppHooks>(
    key: Key,
    panel: &mut Panel,
    hooks: &mut H,
    width: u16,
    height: u16,
) {
    let Some(mut hub) = panel.hub.take() else {
        return;
    };
    let snapshot = panel.snapshot.clone();
    let split = crate::hub::split(width);
    let text_width = if hub.screen == crate::hub::HubScreen::Dialog {
        crate::hub::dialog_text_width(width)
    } else {
        crate::hub::inspector_text_width(width)
    };
    let body_rows = height.saturating_sub(3);
    // Feedback the hub writes back to CHAT, applied after the hub is restored
    // (the panel owns the hint row, the hub owns the screen).
    let mut note: Option<String> = None;
    let mut close = false;

    // A filter being typed owns printable keys: `/` is what starts it, and
    // every other key would otherwise be a command the person cannot see.
    if hub.filtering {
        match key {
            Key::Char(ch) => hub.filter_push(ch, &snapshot),
            Key::Backspace => hub.filter_backspace(&snapshot),
            Key::Submit => hub.filtering = false,
            Key::Cancel => hub.filter_clear(&snapshot),
            _ => {}
        }
        panel.hub = Some(hub);
        return;
    }

    // A dialog message being composed owns the keyboard: the screen behind it
    // must never act on a keystroke meant for the worker.
    if let Some(id) = panel.conversing.clone() {
        match key {
            Key::Char(ch) => panel.insert_char(ch),
            // `from_key_event` turns `y`, `n`, `a`, `x`, `d` and `?` into
            // commands, so a composer that matched only `Key::Char` could not
            // type them — the most ordinary letters in a sentence. The INPUT
            // pane already types them through `text_of`; this is the same rule.
            other if typed_char(other).is_some() => {
                if let Some(ch) = typed_char(other) {
                    panel.insert_char(ch);
                }
            }
            Key::Backspace => panel.backspace(),
            Key::Delete => panel.delete_forward(),
            Key::Left => panel.move_cursor(-1),
            Key::Right => panel.move_cursor(1),
            Key::Home => panel.jump_cursor(false),
            Key::End => panel.jump_cursor(true),
            Key::KillToStart => panel.kill_to_start(),
            Key::KillWord => panel.kill_word(),
            Key::Submit => {
                let Some(text) = panel.take_converse() else {
                    // An empty Enter must not reach the worker; the composer
                    // stays open so the person can type something.
                    panel.hub = Some(hub);
                    return;
                };
                if hooks.converse_session(&id, &text) {
                    panel.close_converse();
                    // The answer is about to arrive below; be there when it
                    // does. Sending is a deliberate act, so following resumes
                    // even if the person had scrolled back to read something.
                    hub.following = true;
                } else {
                    // The worker cannot take a follow-up. Say so and put the
                    // words back: reporting a message as sent when it was not
                    // reads as a worker that ignored the person.
                    panel.draft = text;
                    panel.cursor = panel.draft.chars().count();
                    note = Some(crate::text::cannot_converse(&id));
                }
            }
            Key::Cancel => panel.close_converse(),
            _ => {}
        }
        panel.hub = Some(hub);
        if let Some(text) = note {
            say(panel, &text);
        }
        return;
    }

    // An armed `x` is answered first: the same key confirms, anything else
    // disarms and falls through to the normal handler.
    if let Some(armed) = hub.confirm_stop.take() {
        if key == Key::Stop {
            note = Some(hooks.stop_session(&armed));
            panel.hub = Some(hub);
            say(panel, &note.unwrap_or_default());
            return;
        }
        if key == Key::Cancel {
            panel.hub = Some(hub);
            return;
        }
    }
    // An armed `d` follows the same rule and is checked on its own: the two
    // ask for different things, so only `d` may confirm a delete and only `x`
    // a stop.
    if let Some(armed) = hub.confirm_delete.take() {
        if key == Key::Remove {
            note = Some(hooks.delete_session(&armed));
            panel.hub = Some(hub);
            say(panel, &note.unwrap_or_default());
            return;
        }
        if key == Key::Cancel {
            panel.hub = Some(hub);
            return;
        }
    }

    // The inspector scrolls; the roster moves the cursor. A narrow screen in
    // inspector mode scrolls, because the roster is not on screen.
    let scrolling = matches!(
        hub.screen,
        crate::hub::HubScreen::Detail | crate::hub::HubScreen::Dialog
    ) || (!split && hub.narrow_detail);

    match key {
        Key::Cancel => match hub.screen {
            // Back one screen, cursor intact: the dialog returns to the
            // detail it was opened from, not to the roster, so `Esc` still
            // means "undo the step I just took".
            crate::hub::HubScreen::Dialog => {
                hub.screen = crate::hub::HubScreen::Detail;
                hub.scroll = 0;
            }
            crate::hub::HubScreen::Detail => {
                // Back to the roster, cursor intact.
                hub.screen = crate::hub::HubScreen::Roster;
                hub.scroll = 0;
            }
            crate::hub::HubScreen::Roster if !split && hub.narrow_detail => {
                hub.narrow_detail = false;
            }
            crate::hub::HubScreen::Roster if !hub.filter.is_empty() => {
                hub.filter_clear(&snapshot);
            }
            crate::hub::HubScreen::Roster => close = true,
        },
        // `Tab` is the narrow-screen swap; on a wide screen both columns are
        // already up, so it has nothing to do.
        Key::Next | Key::Previous if !split && hub.screen == crate::hub::HubScreen::Roster => {
            hub.narrow_detail = !hub.narrow_detail;
        }
        Key::Next | Key::Previous => {}
        Key::Up | Key::Char('k') => {
            if scrolling {
                hub.scroll = hub.scroll.saturating_sub(1);
                // Reading back through a transcript is a decision to stop
                // following it: a line being read must not slide away as the
                // worker keeps talking.
                hub.following = false;
            } else {
                hub.step(&snapshot, -1);
            }
        }
        Key::Down | Key::Char('j') => {
            if scrolling {
                let max = hub_scroll_max(&hub, &snapshot, text_width, body_rows);
                hub.scroll = hub.scroll.saturating_add(1).min(max);
                // Reaching the bottom is the same as asking to follow.
                hub.following = hub.scroll >= max;
            } else {
                hub.step(&snapshot, 1);
            }
        }
        Key::PageUp => {
            if scrolling {
                hub.scroll = hub.scroll.saturating_sub(10);
                hub.following = false;
            } else {
                hub.step(&snapshot, -crate::hub::page_step());
            }
        }
        Key::PageDown => {
            if scrolling {
                let max = hub_scroll_max(&hub, &snapshot, text_width, body_rows);
                hub.scroll = hub.scroll.saturating_add(10).min(max);
                hub.following = hub.scroll >= max;
            } else {
                hub.step(&snapshot, crate::hub::page_step());
            }
        }
        Key::Home => {
            if scrolling {
                hub.scroll = 0;
                hub.following = false;
            } else {
                hub.jump(&snapshot, false);
            }
        }
        Key::End => {
            if scrolling {
                hub.scroll = hub_scroll_max(&hub, &snapshot, text_width, body_rows);
                // Back at the newest row: follow it again, so the reply that
                // arrives next is on screen without another key.
                hub.following = true;
            } else {
                hub.jump(&snapshot, true);
            }
        }
        Key::Submit => match hub.screen {
            // The dialog is the conversation with nothing else on screen, so
            // from the detail the same key that opened it goes one step
            // further in; from the roster it stays the detail.
            crate::hub::HubScreen::Detail => {
                hub.screen = crate::hub::HubScreen::Dialog;
                sync_hub_output(&mut hub, &snapshot, hooks);
                hub.scroll = hub_scroll_max(&hub, &snapshot, text_width, body_rows);
                hub.following = true;
            }
            // Opening the detail is the hub's own screen change; the transcript
            // buffers follow the cursor via `sync_hub_output`, so this arm only
            // has to say which screen is up.
            crate::hub::HubScreen::Roster if hub.selected(&snapshot).is_some() => {
                hub.screen = crate::hub::HubScreen::Detail;
            }
            // Re-entering the dialog must not rewind: the buffers already hold
            // this agent and the scroll position is the reader's place.
            crate::hub::HubScreen::Dialog => {}
            _ => note = Some(crate::text::no_agent()),
        },
        // `t` reaches the conversation in one step from the roster, for a
        // person who wants to read rather than to inspect.
        Key::Char('t') if hub.screen == crate::hub::HubScreen::Roster => {
            if hub.selected(&snapshot).is_some() {
                hub.screen = crate::hub::HubScreen::Dialog;
                // Point the transcript buffers at this agent *before* measuring
                // the bottom: `sync_hub_output` runs again at the end of this
                // function and resets `scroll`, so a bound computed here would
                // be measured against whatever the previous selection held.
                sync_hub_output(&mut hub, &snapshot, hooks);
                // At the newest row, following it. `scroll = 0` is the *top* of
                // the transcript, which for a conversation that has been going
                // for a while is not where the person wants to be.
                hub.scroll = hub_scroll_max(&hub, &snapshot, text_width, body_rows);
                hub.following = true;
            } else {
                note = Some(crate::text::no_agent());
            }
        }
        // Typing in a live dialog starts the message. `i` used to be the only
        // way in, which is a mode a person has to already know about — and the
        // hint line was the only place that said so. The scroll keys keep their
        // meaning because scrolling a transcript is the other thing a dialog is
        // for; every other key is a character the composer opens for.
        other
            if hub.screen == crate::hub::HubScreen::Dialog
                && hub
                    .selected(&snapshot)
                    .is_some_and(|row| row.state == SessionState::Listening)
                && typed_char(other).is_some() =>
        {
            if let Some(id) = hub.selected(&snapshot).map(|row| row.id.clone()) {
                let ch = typed_char(other).unwrap_or_default();
                panel.open_converse(&id);
                panel.insert_char(ch);
                panel.hub = Some(hub);
                return;
            }
        }
        // `e` or `Ctrl+O` unfolds the tool results on screen, or folds them
        // again.
        Key::Char('e') | Key::Expand => {
            let blocks = std::mem::take(&mut hub.blocks);
            hub.toggle_expanded(&blocks);
            hub.blocks = blocks;
        }
        // `y`/`n` decide a card, and a hub screen has no card to decide. The
        // keys were swallowed silently, which reads as a broken keyboard rather
        // than as a screen with nothing to approve.
        Key::Approve | Key::ApproveTicket | Key::Deny
            if hub.screen == crate::hub::HubScreen::Dialog =>
        {
            note = Some(crate::text::approvals_live_in_chat());
        }
        // `i` opens the dialog composer: type another message for this agent.
        Key::Char('i') if hub.screen == crate::hub::HubScreen::Dialog => {
            match hub.selected(&snapshot) {
                Some(row) => {
                    let id = row.id.clone();
                    panel.open_converse(&id);
                }
                None => note = Some(crate::text::no_agent()),
            }
        }
        Key::Char('/') if hub.screen == crate::hub::HubScreen::Roster => {
            hub.filtering = true;
        }
        Key::Char('/') => {}
        Key::Char('r') => match hub.selected(&snapshot) {
            Some(row) if crate::hub::can_revive(row.state) => {
                let id = row.id.clone();
                note = Some(hooks.revive_session(&id));
            }
            Some(row) => note = Some(crate::hub::revive_refusal(row.state).to_string()),
            None => note = Some(crate::text::no_agent()),
        },
        // A dialog is a conversation, not a roster. `d` and `x` armed a delete
        // and a stop from there too, so a stray letter while reading could
        // destroy the session being read. They belong to the screens that list
        // sessions, where the thing to be destroyed is visible. This arm has to
        // come first: the two below it match every `Key::Stop` / `Key::Remove`.
        Key::Remove | Key::Stop if hub.screen == crate::hub::HubScreen::Dialog => {
            note = Some(crate::text::session_actions_live_in_roster());
        }
        Key::Stop => match hub.selected(&snapshot) {
            Some(row) if crate::hub::can_stop(row.state) => {
                let id = row.id.clone();
                hub.confirm_stop = Some(id.clone());
                note = Some(crate::text::confirm_stop(&id));
            }
            Some(row) => note = Some(crate::hub::stop_refusal(row.state).to_string()),
            None => note = Some(crate::text::no_agent()),
        },
        Key::Remove => match hub.selected(&snapshot) {
            // Deleting a running agent is allowed: the supervisor cancels the
            // turn before it drops the rows, so the refusal a stop has for a
            // settled row has no counterpart here.
            Some(row) => {
                let id = row.id.clone();
                hub.confirm_delete = Some(id.clone());
                note = Some(crate::hub::delete_question(&id));
            }
            None => note = Some(crate::text::no_agent()),
        },
        Key::Help => note = Some(crate::text::hub_help()),
        _ => {}
    }

    // The inspector paints the transcript only for the agent `output_id` names,
    // so a cursor that moved without this leaves the column reading `Output —`
    // while the roster is being browsed: the one thing the split view exists to
    // show would need a trip through the detail screen to appear at all.
    if !close {
        sync_hub_output(&mut hub, &snapshot, hooks);
        panel.hub = Some(hub);
    }
    if let Some(text) = note {
        say(panel, &text);
    }
}

/// Point the hub's transcript buffers at the selected agent.
///
/// A no-op when they already belong to it, so a key that does not move the
/// cursor costs nothing; `refresh_hub_output` keeps the same pair current on
/// the fast tick for an agent that is still running.
pub(super) fn sync_hub_output<H: AppHooks>(
    hub: &mut crate::hub::Hub,
    snapshot: &Snapshot,
    hooks: &H,
) {
    let selected = hub.selected(snapshot).map(|row| row.id.clone());
    if hub.output_id == selected {
        return;
    }
    hub.output_id = selected.clone();
    hub.scroll = 0;
    // Indices into the previous agent's blocks mean nothing here: the same
    // index in a different transcript is a different result, so a card that
    // was unfolded would unfold an unrelated one.
    hub.expanded.clear();
    match selected {
        Some(id) => {
            hub.output = hooks.output_tail(&id);
            hub.blocks = hooks.output_blocks(&id);
            hub.result = hooks.output_result(&id);
        }
        None => {
            hub.output.clear();
            hub.blocks.clear();
            hub.result = None;
        }
    }
}
