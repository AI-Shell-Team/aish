use crate::state::Panel;

use super::runtime::say;
use super::{AppHooks, Key, Submission};

/// INPUT's keys (§3).
pub(super) fn input_key<H: AppHooks>(key: Key, panel: &mut Panel, hooks: &mut H) {
    match key {
        Key::Char(ch) => panel.insert_char(ch),
        Key::Left => panel.move_cursor(-1),
        Key::Right => panel.move_cursor(1),
        Key::Home => panel.jump_cursor(false),
        Key::End => panel.jump_cursor(true),
        Key::Backspace => panel.backspace(),
        Key::Delete => panel.delete_forward(),
        Key::KillToStart => panel.kill_to_start(),
        Key::KillWord => panel.kill_word(),
        Key::Up => {
            if panel.draft.is_empty() {
                panel.scroll_chat(1);
            }
        }
        Key::Down => {
            if panel.draft.is_empty() {
                panel.scroll_chat(-1);
            }
        }
        Key::PageUp => {
            if panel.draft.is_empty() {
                panel.scroll_chat(10);
            }
        }
        Key::PageDown => {
            if panel.draft.is_empty() {
                panel.scroll_chat(-10);
            }
        }
        // A `?` in a message is a question mark, not a request for help.
        Key::Help => {
            if panel.draft.is_empty() {
                panel.help = true;
            } else {
                panel.insert_char('?');
            }
        }
        Key::Submit => {
            // A blank Enter never reaches the supervisor; it only tidies the
            // composer, because whitespace is not a message.
            if panel.draft.trim().is_empty() {
                let _ = panel.take_draft();
            } else {
                // Nothing has happened yet: the draft is the first task, not a
                // reply to a supervisor that has not spoken.
                let cold = !panel.has_conversation();
                let outcome = if cold {
                    hooks.new_task(&panel.draft)
                } else {
                    hooks.submit(&panel.draft)
                };
                // The person's own line is the shell's to record: it keeps the
                // dialogue the planner reads, so echoing it here as well showed
                // the same sentence twice as soon as the next snapshot merged
                // both copies. Re-reading the snapshot is what makes the line
                // appear at once instead of on the next slow tick.
                //
                // The draft is consumed only after the shell has taken it: a
                // refused line (a planner round still in flight, a guard
                // block) stays in the composer, so the person can send it
                // again instead of retyping it — and a refusal is never
                // painted in the success style, because the snapshot has no
                // such message.
                panel.apply_snapshot(hooks.snapshot());
                match outcome {
                    Submission::Accepted(reply) => {
                        let _ = panel.take_draft();
                        say(panel, &reply);
                        panel.follow_chat();
                    }
                    Submission::Rejected(notice) => {
                        // An empty notice means the shell already said why in
                        // CHAT (a durable note), so there is nothing to add —
                        // and clearing the hint here would erase an unrelated
                        // line the person is still reading.
                        if !notice.is_empty() {
                            say(panel, &notice);
                        }
                    }
                }
            }
        }
        // `[` and `]` are ordinary characters here.
        Key::PrevCard => panel.insert_char('['),
        Key::NextCard => panel.insert_char(']'),
        // Everything else types its own character.
        other => {
            if let Some(ch) = text_of(other) {
                panel.insert_char(ch);
            }
        }
    }
}

/// The character a key contributes to a draft, if it is one.
///
/// `from_key_event` turns `y`, `n`, `a`, `x`, `d`, `?`, `[` and `]` into
/// commands, so a draft cannot ask "is this a `Key::Char`" — "append" would
/// arrive as `Char('p')`, `Answer`, `Char('p')`… and the `a` would be lost.
pub(super) fn typed_char(key: Key) -> Option<char> {
    match key {
        Key::Char(ch) => Some(ch),
        Key::PrevCard => Some('['),
        Key::NextCard => Some(']'),
        other => text_of(other),
    }
}

/// The character a bare letter key contributes when the pane has no command
/// for it.
fn text_of(key: Key) -> Option<char> {
    Some(match key {
        Key::Approve => 'y',
        Key::ApproveTicket => 'Y',
        Key::Deny => 'n',
        Key::Stop => 'x',
        Key::Answer => 'a',
        Key::Remove => 'd',
        // `?` asks for help on a pane with nothing typed; in a draft it is a
        // question mark, which is what a question to a worker is full of.
        Key::Help => '?',
        _ => return None,
    })
}
