use super::*;

/// `d` and `x` do not arm a delete or a stop from inside a dialog.
///
/// A dialog is where a person reads and types; a stray letter there used to
/// arm the destruction of the session being read.
#[test]
fn a_dialog_does_not_arm_a_delete_or_a_stop() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Char('t'), &mut panel, &mut hooks);
    press(Key::Remove, &mut panel, &mut hooks);
    press(Key::Stop, &mut panel, &mut hooks);
    let hub = panel.hub.as_ref().expect("the dialog is open");
    assert!(
        hub.confirm_delete.is_none(),
        "a dialog must not arm a delete: {:?}",
        hub.confirm_delete
    );
    assert!(
        hub.confirm_stop.is_none(),
        "a dialog must not arm a stop: {:?}",
        hub.confirm_stop
    );
    // The roster still arms both, so the guard is scoped to the dialog.
    press(Key::Cancel, &mut panel, &mut hooks);
    press(Key::Cancel, &mut panel, &mut hooks);
    while panel.hub.is_some() {
        press(Key::Cancel, &mut panel, &mut hooks);
    }
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Remove, &mut panel, &mut hooks);
    assert!(
        panel.hub.as_ref().unwrap().confirm_delete.is_some(),
        "the roster still arms a delete"
    );
}

/// A word whose first letter is a command key opens the composer and keeps
/// that letter.
///
/// `a` arrives as `Key::Answer`, not `Key::Char('a')`, so a branch that
/// matched only `Key::Char` opened the composer through another path and
/// dropped the first letter — "append" typed as "ppend".
#[test]
fn typing_a_word_that_starts_with_a_command_key_keeps_its_first_letter() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    for row in &mut panel.snapshot.sessions {
        row.state = SessionState::Listening;
    }
    press(Key::Char('t'), &mut panel, &mut hooks);
    for key in [
        Key::Answer,
        Key::Char('p'),
        Key::Char('p'),
        Key::Char('e'),
        Key::Char('n'),
        Key::Char('d'),
    ] {
        press(key, &mut panel, &mut hooks);
    }
    assert!(panel.conversing.is_some(), "the composer is open");
    assert_eq!(panel.draft, "append", "no letter is lost on the way in");
}

/// `Y` is the ticket-scoped approval, and still a capital Y in a draft.
#[test]
fn shift_y_approves_for_the_rest_of_the_ticket() {
    let event = KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::NONE);
    assert_eq!(Key::from_key_event(event), Key::ApproveTicket);
    assert_eq!(typed_char(Key::ApproveTicket), Some('Y'));
}

/// `y`, `n`, `a`, `x`, `d`, `?`, `[` and `]` are all characters in a draft.
#[test]
fn every_command_key_is_a_character_in_a_draft() {
    for (key, ch) in [
        (Key::Approve, 'y'),
        (Key::ApproveTicket, 'Y'),
        (Key::Deny, 'n'),
        (Key::Answer, 'a'),
        (Key::Stop, 'x'),
        (Key::Remove, 'd'),
        (Key::Help, '?'),
        (Key::PrevCard, '['),
        (Key::NextCard, ']'),
    ] {
        assert_eq!(typed_char(key), Some(ch), "{key:?} types {ch:?}");
    }
    // And the keys that are not characters stay out of a draft.
    assert_eq!(typed_char(Key::Submit), None);
    assert_eq!(typed_char(Key::Cancel), None);
    assert_eq!(typed_char(Key::Up), None);
}

/// A dialog opens at its newest row, following it.
///
/// `scroll = 0` is the *top* of the transcript. A conversation that has been
/// going for a while would open on its first lines, with the reply the
/// person is waiting for below the frame.
#[test]
fn a_dialog_opens_at_the_newest_row_and_follows_it() {
    let mut hooks = roster();
    hooks.blocks = (0..40)
        .map(|n| aish_core::OutputBlock {
            kind: aish_core::BlockKind::Text,
            text: format!("line {n}"),
            tool: String::new(),
            ok: None,
            at: 0,

            ..Default::default()
        })
        .collect();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Char('t'), &mut panel, &mut hooks);
    let hub = panel.hub.as_ref().expect("the dialog is open");
    assert!(hub.following, "a dialog follows its newest row");
    assert!(
        hub.scroll > 0,
        "and opens at the bottom, not the top: {}",
        hub.scroll
    );
}

/// Scrolling back stops following; `End` takes it up again.
///
/// A line being read must not slide away as the worker keeps talking.
#[test]
fn scrolling_back_stops_following_and_end_resumes_it() {
    let mut hooks = roster();
    hooks.blocks = (0..40)
        .map(|n| aish_core::OutputBlock {
            kind: aish_core::BlockKind::Text,
            text: format!("line {n}"),
            tool: String::new(),
            ok: None,
            at: 0,

            ..Default::default()
        })
        .collect();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Char('t'), &mut panel, &mut hooks);
    press(Key::Up, &mut panel, &mut hooks);
    assert!(
        !panel.hub.as_ref().unwrap().following,
        "reading back is a decision to stop following"
    );
    press(Key::End, &mut panel, &mut hooks);
    assert!(
        panel.hub.as_ref().unwrap().following,
        "End returns to the newest row and follows it"
    );
}

/// A composer can type the letters the board uses as keys.
///
/// `from_key_event` turns `y`, `n`, `a`, `x`, `d` and `?` into commands, so a
/// composer that matched only `Key::Char` silently dropped them — the most
/// ordinary letters in a sentence.
#[test]
fn the_composer_types_the_board_s_command_keys() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Char('t'), &mut panel, &mut hooks);
    press(Key::Char('i'), &mut panel, &mut hooks);
    for key in [
        Key::Approve,
        Key::Deny,
        Key::Answer,
        Key::Stop,
        Key::Remove,
        Key::Help,
    ] {
        press(key, &mut panel, &mut hooks);
    }
    assert_eq!(
        panel.draft, "ynaxd?",
        "each command key types its own character in the composer"
    );
}

/// Typing in a live dialog opens the composer, so `i` is not a mode to learn.
#[test]
fn typing_in_a_live_dialog_opens_the_composer() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    // A listening row is the one that can take a message.
    for row in &mut panel.snapshot.sessions {
        row.state = SessionState::Listening;
    }
    press(Key::Char('t'), &mut panel, &mut hooks);
    assert!(
        panel.conversing.is_none(),
        "opening the dialog is not typing"
    );
    press(Key::Char('h'), &mut panel, &mut hooks);
    assert!(
        panel.conversing.is_some(),
        "the first character opens the composer"
    );
    assert_eq!(panel.draft, "h", "and it lands in it");
}

/// The scroll keys keep scrolling a live dialog instead of typing.
#[test]
fn j_and_k_still_scroll_a_live_dialog() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    for row in &mut panel.snapshot.sessions {
        row.state = SessionState::Listening;
    }
    press(Key::Char('t'), &mut panel, &mut hooks);
    press(Key::Char('j'), &mut panel, &mut hooks);
    assert!(
        panel.conversing.is_none(),
        "scrolling must not open the composer"
    );
    assert!(panel.draft.is_empty(), "and must not type");
}
