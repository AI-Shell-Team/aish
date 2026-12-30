use crate::state::{AutoRow, Focus, Panel, Section, SessionState};

use super::runtime::say;
use super::{AppHooks, Key};

/// SIDE's keys (§3).
pub(super) fn side_key<H: AppHooks>(key: Key, panel: &mut Panel, hooks: &mut H) {
    // An open answer composer is answered first: Enter sends it, Esc closes
    // it, anything else keeps typing into it. The composer owns the keyboard
    // for as long as it is open, which is what keeps a later `a` on another
    // row from repointing the answer mid-sentence.
    if let Some(armed) = panel.answering.clone() {
        match key {
            Key::Submit => {
                let answer = panel.take_answer();
                panel.close_answer();
                match answer {
                    Some(text) => {
                        let reply = hooks.answer_session(&armed, &text);
                        say(panel, &reply);
                    }
                    None => say(panel, &crate::text::empty_answer(&armed)),
                }
                return;
            }
            Key::Cancel => {
                // Abandon the answer, not the conversation: `close_answer` drops
                // the answer words and restores the parked conversation draft.
                panel.close_answer();
                say(panel, &crate::text::answer_abandoned(&armed));
                return;
            }
            Key::Close => return,
            _ => {
                // Typing, backspace, motion: the composer is an INPUT editor
                // parked on the SIDE focus.
                panel.insert_or_edit(key);
                return;
            }
        }
    }
    // An armed stop is answered first: `x` confirms, anything else disarms.
    if let Some(armed) = panel.confirm_stop.clone() {
        if key == Key::Stop {
            let reply = hooks.stop_session(&armed);
            panel.confirm_stop = None;
            say(panel, &reply);
            return;
        }
        panel.confirm_stop = None;
        if key == Key::Cancel {
            return;
        }
    }
    // The unschedule confirmation follows the same rule, and is checked
    // separately so a stop can never be confirmed by a schedule row.
    if let Some(armed) = panel.confirm_unschedule.clone() {
        if key == Key::Stop {
            let reply = hooks.unschedule(&armed);
            panel.confirm_unschedule = None;
            say(panel, &reply);
            return;
        }
        panel.confirm_unschedule = None;
        if key == Key::Cancel {
            return;
        }
    }
    // A hard delete is answered by `d` and nothing else: `x` confirms a stop,
    // which is a different promise (the session comes back with a resume), so
    // arming one must never let the other fire.
    if let Some(armed) = panel.confirm_delete.clone() {
        if key == Key::Remove {
            let reply = hooks.delete_session(&armed);
            panel.confirm_delete = None;
            say(panel, &reply);
            return;
        }
        panel.confirm_delete = None;
        if key == Key::Cancel {
            return;
        }
    }
    match key {
        Key::Up | Key::Char('k') => panel.step_side(-1),
        Key::Down | Key::Char('j') => panel.step_side(1),
        Key::PageUp => panel.step_side_section(-1),
        Key::PageDown => panel.step_side_section(1),
        Key::Stop => {
            let Some(item) = panel.selected_side() else {
                say(panel, &crate::text::no_side_row());
                return;
            };
            // A scheduled task is removed by `x` too: it is the one row whose
            // whole purpose is to run later, so stopping it is the action its
            // selection implies. A session is the other.
            if item.section == Section::Auto {
                let id = item.id.clone();
                let scheduled = panel
                    .snapshot
                    .auto
                    .iter()
                    .any(|row| matches!(row, AutoRow::Schedule(timer) if timer.id == id));
                if !scheduled {
                    say(panel, &crate::text::stop_only_schedule_or_session());
                    return;
                }
                panel.confirm_unschedule = Some(id.clone());
                say(panel, &crate::text::confirm_unschedule(&id));
                return;
            }
            if item.section != Section::Sessions {
                say(panel, &crate::text::stop_only_sessions());
                return;
            }
            let id = item.id.clone();
            let idle = panel
                .snapshot
                .sessions
                .iter()
                .any(|row| row.id == id && row.state == SessionState::Idle);
            if idle {
                say(panel, &crate::text::idle_nothing_to_stop(&id));
                return;
            }
            panel.confirm_stop = Some(id.clone());
            say(panel, &crate::text::confirm_stop(&id));
        }
        // `d` removes a session for good, and only a SESSIONS row can be one.
        // An AGENDA row is a ticket in the agenda, not a session object; a
        // timer is scheduled work. Neither has a session to delete, so each
        // says why instead of arming a confirmation that could only fail later.
        Key::Remove => {
            let Some(item) = panel.selected_side() else {
                say(panel, &crate::text::no_side_row());
                return;
            };
            if item.section == Section::Auto {
                say(panel, &crate::text::delete_only_timer());
                return;
            }
            if item.section != Section::Sessions {
                say(panel, &crate::text::delete_only_sessions());
                return;
            }
            let id = item.id.clone();
            // A deleted session cannot be resumed, so the row says that once
            // before arming: the second press is the person agreeing to lose
            // it, not discovering it.
            panel.confirm_delete = Some(id.clone());
            say(panel, &crate::hub::delete_question(&id));
        }
        Key::Submit => {
            let Some(item) = panel.selected_side() else {
                say(panel, &crate::text::no_side_row());
                return;
            };
            let id = item.id.clone();
            // A scheduled task is one line on the column; the overlay is the
            // only place its full text is readable. The data is already in the
            // snapshot, so this is a projection, not another read.
            if item.section == Section::Auto {
                let detail = panel.snapshot.auto.iter().find_map(|row| match row {
                    AutoRow::Schedule(row) if row.id == id => {
                        Some(crate::text::schedule_detail(row))
                    }
                    _ => None,
                });
                match detail {
                    Some(detail) => {
                        panel.detail = Some(detail);
                        panel.detail_scroll = 0;
                    }
                    None => say(panel, &crate::text::no_detail(&id)),
                }
                return;
            }
            // An agent row opens the Agent Hub's full-screen detail: the small
            // overlay cannot show a worker's live output, and the hub is where
            // the same row is read in full.
            // A SESSIONS row is already a session label; an AGENDA row is a
            // ticket id whose `session` column names the agent working it.
            // Every other section keeps the overlay.
            let agent = match item.section {
                Section::Sessions => panel.snapshot.sessions.iter().any(|row| row.id == id),
                Section::Agenda => panel
                    .snapshot
                    .agenda
                    .iter()
                    .any(|row| row.id == id && !row.session.is_empty()),
                _ => false,
            };
            if agent {
                let mut hub = crate::hub::Hub::open(&panel.snapshot, Some(&id));
                hub.screen = crate::hub::HubScreen::Detail;
                hub.output = hub
                    .selected
                    .as_deref()
                    .map(|session| hooks.output_tail(session))
                    .unwrap_or_default();
                hub.blocks = hub
                    .selected
                    .as_deref()
                    .map(|session| hooks.output_blocks(session))
                    .unwrap_or_default();
                hub.output_id = hub.selected.clone();
                panel.hub = Some(hub);
                return;
            }
            match hooks.open_detail(&id) {
                Some(detail) => {
                    panel.detail = Some(detail);
                    panel.detail_scroll = 0;
                }
                None => say(panel, &crate::text::no_detail(&id)),
            }
        }
        Key::Approve | Key::Deny => say(panel, &crate::text::approvals_live_in_chat()),
        Key::Answer => {
            // `a` means two different acts, decided by the row the person is
            // on: a `◆ 等回答` session is answered (composer opens), a
            // `◆ 待验收` session's finished work is accepted. Any other row
            // has no answer to give, and says so instead of opening a
            // composer that could only be refused later.
            let Some(item) = panel.selected_side() else {
                say(panel, &crate::text::no_side_row());
                return;
            };
            if item.section != Section::Sessions {
                say(panel, &crate::text::answer_only_sessions());
                return;
            }
            let id = item.id.clone();
            let state = panel
                .snapshot
                .sessions
                .iter()
                .find(|row| row.id == id)
                .map(|row| row.state);
            match state {
                Some(SessionState::Answer) => {
                    panel.open_answer(&id);
                    // Focus stays on SIDE: the answering block at the top of
                    // this handler owns every key while the composer is open
                    // and forwards typing to the draft, so Enter can never be
                    // mistaken for an ordinary conversation submit. The
                    // conversation's own draft is parked by `open_answer`, so
                    // neither `Tab` nor an INPUT `Esc` can destroy either one.
                    say(panel, &crate::text::answering_prompt(&id));
                }
                Some(SessionState::Review) => {
                    // Accepting finished work is the one press that ends the
                    // ticket, so the line names the work and how many criteria
                    // were promised: "accept the job" without saying what is
                    // being accepted is what left the board silent. The shell's
                    // own confirmation is spoken first, then this line, because
                    // a durable note in CHAT is not on screen while the panel
                    // owns it — and a cleared hint would say nothing at all.
                    let row = panel.snapshot.sessions.iter().find(|row| row.id == id);
                    let work = match row.map(|row| row.task.trim()).filter(|t| !t.is_empty()) {
                        Some(task) => format!("{id} · {task}"),
                        None => id.clone(),
                    };
                    let promise = match hooks.review_criteria(&id) {
                        Some(count) => crate::text::accept_criteria(&work, count),
                        None => crate::text::accept_criteria_unknown(&work),
                    };
                    let reply = hooks.accept_session(&id);
                    // A refusal is the more important line: it says the work
                    // was not accepted, and dropping it for the criteria count
                    // would report an acceptance that did not happen. The shell
                    // prefixes every refusal with `▲`.
                    let refused = reply.trim_start().starts_with('▲');
                    say(panel, &reply);
                    if !refused {
                        say(panel, &promise);
                    }
                }
                _ => say(panel, &crate::text::answer_needs_wait_row(&id)),
            }
        }
        Key::Help => panel.help = true,
        Key::Char('p') => panel.open_proactive(),
        Key::PrevCard | Key::NextCard => {
            // `[`/`]` are text here: pull the keyboard back to INPUT.
            panel.focus = Focus::Input;
            panel.insert_char(if key == Key::PrevCard { '[' } else { ']' });
        }
        Key::Char(ch) => {
            panel.focus = Focus::Input;
            panel.insert_char(ch);
        }
        _ => {}
    }
}
